"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { resolveTargetDir } = require("./lib/cargo-target-dir");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");

const root = path.resolve(__dirname, "..");
const BRIDGE_PORT = 47831;
const INSTALLATION_ID = "11111111-2222-4333-8444-555555555555";
const REQUEST_ID_1 = "aaaaaaaa-bbbb-4ccc-8ddd-111111111111";
const REQUEST_ID_2 = "aaaaaaaa-bbbb-4ccc-8ddd-222222222222";
const TOKEN_A = `mmb_v1_clean001.${"a".repeat(48)}`;
const TOKEN_B = `mmb_v1_clean002.${"b".repeat(48)}`;

function cleanHostEnv(homeDir, tmpDir) {
  const env = {
    HOME: homeDir,
    TMPDIR: tmpDir,
    TMP: tmpDir,
    TEMP: tmpDir,
    LANG: "C.UTF-8",
    LC_ALL: "C.UTF-8",
  };
  if (process.platform === "win32") {
    const sysRoot = process.env.SystemRoot || "C:\\Windows";
    env.PATH = `${sysRoot}\\System32;${sysRoot}`;
    env.SystemRoot = sysRoot;
  } else {
    env.PATH = "/usr/bin:/bin";
  }
  return env;
}

function sha256Hex(bytes) {
  return crypto.createHash("sha256").update(bytes).digest("hex");
}

function sha256File(filePath) {
  return sha256Hex(fs.readFileSync(filePath));
}

function tokenVerifierHex(token) {
  return crypto.createHash("sha256").update(`morrow-bot-v1\0${token}`).digest("hex");
}

function exeSuffix() {
  return process.platform === "win32" ? ".exe" : "";
}

function buildArtifacts() {
  const specs = [
    ["rust/morrow-mcp-native", ["--release"]],
    ["rust/bot-mcp-parity", ["--example", "clean_host_bridge"]],
    ["rust/startup-upgrade-fixture", ["--example", "legacy_cutover"]],
    ["rust/updater-policy", ["--example", "execution_e2e"]],
  ];
  const targetDirs = {};
  for (const [crateRel, extra] of specs) {
    const targetDir = resolveTargetDir(root, crateRel);
    targetDirs[crateRel] = targetDir;
    const res = spawnCargo(["build", "--locked", "--manifest-path", path.join(root, crateRel, "Cargo.toml"), "--target-dir", targetDir, ...extra], {
      cwd: root,
      stdio: "inherit",
    });
    assert.ifError(res.error);
    assert.equal(res.status, 0);
  }
  const suffix = exeSuffix();
  return {
    mcpNative: path.join(targetDirs["rust/morrow-mcp-native"], "release", `morrow-mcp-native${suffix}`),
    bridge: path.join(targetDirs["rust/bot-mcp-parity"], "debug/examples", `clean_host_bridge${suffix}`),
    legacyCutover: path.join(targetDirs["rust/startup-upgrade-fixture"], "debug/examples", `legacy_cutover${suffix}`),
    updaterExec: path.join(targetDirs["rust/updater-policy"], "debug/examples", `execution_e2e${suffix}`),
  };
}

function assertCleanHostHasNoNodeOrElectron(env) {
  const probe = process.platform === "win32" ? "where.exe" : "which";
  for (const runtime of ["node", "electron"]) {
    const res = spawnSync(probe, [runtime], { env, encoding: "utf8", windowsHide: true });
    assert.notEqual(res.status, 0, `Clean-host PATH must not expose ${runtime}: ${res.stdout}`);
  }
}

function spawnMcpClient(binary, args, cwd, env) {
  const child = spawn(binary, args, { cwd, env, windowsHide: true, stdio: ["pipe", "pipe", "pipe"] });
  const closed = once(child, "close");
  const reader = createInterface({ input: child.stdout });
  const lines = reader[Symbol.asyncIterator]();
  let stderr = "";
  child.stdin.on("error", () => {});
  child.stderr.on("data", chunk => { stderr += chunk.toString("utf8"); });
  const deadline = setTimeout(() => child.kill("SIGKILL"), 20_000);

  async function request(method, params, id) {
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
    const { done, value } = await lines.next();
    assert.equal(done, false, `unexpected EOF from morrow-mcp-native; stderr=${stderr}`);
    const msg = JSON.parse(value);
    assert.equal(msg.id, id);
    return msg;
  }

  function notify(method, params) {
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params })}\n`);
  }

  async function close() {
    child.stdin.end();
    const [code, signal] = await closed;
    reader.close();
    clearTimeout(deadline);
    return { code, signal, stderr };
  }

  function cleanup() {
    clearTimeout(deadline);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    reader.close();
  }

  return { request, notify, close, cleanup };
}

function parseToolEnvelope(reply) {
  assert.ok(reply.result?.content?.[0]?.text, `Expected tool result envelope, got ${JSON.stringify(reply)}`);
  return JSON.parse(reply.result.content[0].text);
}

function httpPostRaw(port, headers, bodyText) {
  return new Promise((resolve, reject) => {
    const body = Buffer.from(bodyText, "utf8");
    const req = http.request({
      host: "127.0.0.1",
      port,
      path: "/api/bot/v1/call",
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Accept: "application/json",
        "Content-Length": body.length,
        ...headers,
      },
      signal: AbortSignal.timeout(5000),
    }, res => {
      const chunks = [];
      res.on("data", chunk => chunks.push(chunk));
      res.on("end", () => {
        resolve({
          status: res.statusCode,
          body: JSON.parse(Buffer.concat(chunks).toString("utf8")),
        });
      });
    });
    req.on("error", reject);
    req.end(body);
  });
}

async function startCleanHostBridge(bridgeBin, storePath, env) {
  const child = spawn(bridgeBin, [storePath, "--port", String(BRIDGE_PORT)], {
    env,
    windowsHide: true,
    stdio: ["pipe", "pipe", "pipe"],
  });
  let stderr = "";
  child.stderr.on("data", chunk => { stderr += chunk.toString("utf8"); });
  const exited = once(child, "close");

  const port = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`Bridge startup timeout; stderr=${stderr}`)), 10_000);
    child.stdout.once("data", chunk => {
      clearTimeout(timer);
      resolve(Number(chunk.toString("utf8").trim()));
    });
    child.once("error", err => { clearTimeout(timer); reject(err); });
    child.once("close", code => { clearTimeout(timer); reject(new Error(`Bridge exited early (${code}): ${stderr}`)); });
  });
  assert.equal(port, BRIDGE_PORT);

  async function stop() {
    if (child.exitCode === null && child.signalCode === null) {
      child.stdin.end("\n");
      const outcome = await Promise.race([exited, new Promise(r => setTimeout(() => r(null), 5000))]);
      if (outcome === null) {
        child.kill("SIGKILL");
        await exited;
      }
    }
  }
  return { port, stop };
}

async function runMcpCleanHostChecks(bins, scratch, env) {
  const mcpDir = path.join(scratch, "mcp");
  fs.mkdirSync(mcpDir, { recursive: true, mode: 0o700 });
  const tokenFile = path.join(mcpDir, "bridge-token");
  fs.writeFileSync(tokenFile, TOKEN_A, { mode: 0o600 });

  // Gate 1: CLI rejects --token and remote --endpoint in isolated PATH.
  for (const badArgs of [
    ["--token", TOKEN_A, "--installation", INSTALLATION_ID],
    ["--token-file", tokenFile, "--installation", INSTALLATION_ID, "--endpoint", "https://remote.invalid/api/bot/v1/call"],
    ["--token-file", "relative-token", "--installation", INSTALLATION_ID],
  ]) {
    const res = spawnSync(bins.mcpNative, badArgs, { cwd: mcpDir, env, encoding: "utf8", windowsHide: true, timeout: 5000 });
    assert.equal(res.status, 2, `Expected exit 2 for ${JSON.stringify(badArgs)}`);
    assert.equal(res.stdout, "");
    assert.match(res.stderr, /Tokens and endpoints are not command arguments|absolute private/);
  }

  // Start real Rust morrow-bot-server loopback bridge on 127.0.0.1:47831.
  const storePath = path.join(mcpDir, "bridge-store.json");
  const writeStore = (grants) => {
    fs.writeFileSync(storePath, JSON.stringify({
      enabled: true,
      installationId: INSTALLATION_ID,
      grants,
    }, null, 2), { mode: 0o600 });
  };
  const grantA = {
    keyId: "clean001",
    clientId: "client-clean-a",
    installationId: INSTALLATION_ID,
    verifier: tokenVerifierHex(TOKEN_A),
    revision: 1,
    revokedAt: null,
    accountIds: ["synthetic-alpha"],
    capabilities: ["accounts.read", "mail.headers.read", "mail.send", "mail.archive"],
    maxWrites: 1,
  };
  writeStore([grantA]);

  const bridge = await startCleanHostBridge(bins.bridge, storePath, env);
  try {
    // Gate 3: Origin header present or non-127.0.0.1 Host returns HTTP 403 FORBIDDEN.
    const validPayload = JSON.stringify({
      apiVersion: "1.0",
      requestId: REQUEST_ID_1,
      installationId: INSTALLATION_ID,
      operation: "accounts.list",
      params: {},
    });
    const baseHeaders = {
      Host: `127.0.0.1:${BRIDGE_PORT}`,
      Authorization: `Bearer ${TOKEN_A}`,
      "Tailscale-App-Capabilities": '{"com.coke1120.morrow-mail/bot-access":[{"readBridge":true}]}',
    };
    for (const origin of ["https://evil.invalid", `http://127.0.0.1:${BRIDGE_PORT}`]) {
      const res = await httpPostRaw(BRIDGE_PORT, { ...baseHeaders, Origin: origin }, validPayload);
      assert.equal(res.status, 403, `Expected 403 for Origin=${origin}`);
      assert.equal(res.body.error.code, "FORBIDDEN");
    }
    const badHost = await httpPostRaw(BRIDGE_PORT, { ...baseHeaders, Host: `evil.invalid:${BRIDGE_PORT}` }, validPayload);
    assert.equal(badHost.status, 403);
    assert.equal(badHost.body.error.code, "FORBIDDEN");

    const client = spawnMcpClient(
      bins.mcpNative,
      ["--token-file", tokenFile, "--installation", INSTALLATION_ID],
      mcpDir,
      env,
    );
    let nextId = 1;
    try {
      const init = await client.request("initialize", {
        protocolVersion: "2025-11-25",
        capabilities: {},
        clientInfo: { name: "clean-host-cutover", version: "1.0" },
      }, nextId++);
      assert.equal(init.result.serverInfo.name, "morrow-mail");
      client.notify("notifications/initialized", {});

      const listed = await client.request("tools/list", { _meta: {} }, nextId++);
      assert.ok(listed.result.tools.some(t => t.name === "morrow_mail_send"));

      const acc1 = parseToolEnvelope(await client.request("tools/call", {
        name: "morrow_accounts_list",
        arguments: {},
      }, nextId++));
      assert.equal(acc1.ok, true);
      assert.equal(acc1.data.accounts[0].accountId, "synthetic-alpha");

      // Gate 2 (POSIX): symlink, hardlink (nlink > 1), and mode > 0600 must all be rejected.
      if (process.platform !== "win32") {
        fs.chmodSync(tokenFile, 0o644);
        const wideMode = parseToolEnvelope(await client.request("tools/call", {
          name: "morrow_accounts_list",
          arguments: {},
        }, nextId++));
        assert.equal(wideMode.ok, false);
        assert.equal(wideMode.error.code, "PRIVATE_TOKEN_FILE_REQUIRED");
        fs.chmodSync(tokenFile, 0o600);

        const hardlinkPath = path.join(mcpDir, "bridge-token-hardlink");
        fs.linkSync(tokenFile, hardlinkPath);
        const hardlinked = parseToolEnvelope(await client.request("tools/call", {
          name: "morrow_accounts_list",
          arguments: {},
        }, nextId++));
        assert.equal(hardlinked.ok, false);
        assert.equal(hardlinked.error.code, "TOKEN_FILE_UNAVAILABLE");
        fs.unlinkSync(hardlinkPath);

        const realCopy = path.join(mcpDir, "bridge-token-real");
        fs.renameSync(tokenFile, realCopy);
        fs.symlinkSync(realCopy, tokenFile);
        const symlinked = parseToolEnvelope(await client.request("tools/call", {
          name: "morrow_accounts_list",
          arguments: {},
        }, nextId++));
        assert.equal(symlinked.ok, false);
        assert.equal(symlinked.error.code, "TOKEN_FILE_UNAVAILABLE");
        fs.unlinkSync(tokenFile);
        fs.renameSync(realCopy, tokenFile);
      }

      // Gate 4a: Grant rotation (revoke A, mint B, rotate token file -> B succeeds).
      const grantB = {
        ...grantA,
        keyId: "clean002",
        clientId: "client-clean-b",
        verifier: tokenVerifierHex(TOKEN_B),
        revision: 2,
      };
      writeStore([{ ...grantA, revokedAt: "2026-12-05T19:30:00Z" }, grantB]);
      const staleAfterRotation = parseToolEnvelope(await client.request("tools/call", {
        name: "morrow_accounts_list",
        arguments: {},
      }, nextId++));
      assert.equal(staleAfterRotation.ok, false);
      assert.equal(staleAfterRotation.error.code, "UNAUTHENTICATED");

      fs.writeFileSync(tokenFile, TOKEN_B, { mode: 0o600 });
      const rotatedOk = parseToolEnvelope(await client.request("tools/call", {
        name: "morrow_accounts_list",
        arguments: {},
      }, nextId++));
      assert.equal(rotatedOk.ok, true);

      // Gate 4b: Write requestId returning `unknown` -> resend same requestId does NOT duplicate write;
      // new requestId is blocked by grant budget (maxWrites = 1).
      const sendArgs1 = {
        accountId: "synthetic-alpha",
        to: ["recipient@example.invalid"],
        subject: "Clean Host Idempotency",
        bodyText: "Synthetic write body",
        requestId: REQUEST_ID_1,
      };
      const sendUnknown1 = parseToolEnvelope(await client.request("tools/call", {
        name: "morrow_mail_send",
        arguments: sendArgs1,
      }, nextId++));
      assert.equal(sendUnknown1.ok, false);
      assert.equal(sendUnknown1.error.code, "SEND_OUTCOME_UNKNOWN");
      assert.equal(sendUnknown1.error.state, "unknown");

      const sendReplay1 = parseToolEnvelope(await client.request("tools/call", {
        name: "morrow_mail_send",
        arguments: sendArgs1,
      }, nextId++));
      assert.equal(sendReplay1.ok, false);
      assert.equal(sendReplay1.error.code, "SEND_OUTCOME_UNKNOWN");
      assert.equal(sendReplay1.error.auditId, sendUnknown1.error.auditId);

      const receiptsPath = path.join(mcpDir, "bridge-store.receipts.json");
      const receipts = JSON.parse(fs.readFileSync(receiptsPath, "utf8"));
      assert.equal(Object.keys(receipts).length, 1);
      assert.equal(receipts[REQUEST_ID_1].executionCount, 1);

      const newReqBudget = parseToolEnvelope(await client.request("tools/call", {
        name: "morrow_mail_send",
        arguments: { ...sendArgs1, requestId: REQUEST_ID_2 },
      }, nextId++));
      assert.equal(newReqBudget.ok, false);
      assert.equal(newReqBudget.error.code, "RATE_LIMITED");
      assert.equal(Object.keys(JSON.parse(fs.readFileSync(receiptsPath, "utf8"))).length, 1);

      // Gate 4c: Grant revocation blocks subsequent calls.
      writeStore([{ ...grantB, revokedAt: "2026-12-05T19:35:00Z" }]);
      const afterRevoke = parseToolEnvelope(await client.request("tools/call", {
        name: "morrow_accounts_list",
        arguments: {},
      }, nextId++));
      assert.equal(afterRevoke.ok, false);
      assert.equal(afterRevoke.error.code, "UNAUTHENTICATED");

      const closed = await client.close();
      assert.equal(closed.code, 0, closed.stderr);
    } finally {
      client.cleanup();
    }
  } finally {
    await bridge.stop();
  }
}

function runLegacyMailboxUpgradeCheck(bins, scratch, env) {
  const profileDir = path.join(scratch, "legacy-profile");
  fs.mkdirSync(profileDir, { recursive: true, mode: 0o700 });

  const seed = spawnSync(bins.legacyCutover, ["seed-legacy", profileDir], {
    env,
    encoding: "utf8",
    windowsHide: true,
    timeout: 20_000,
  });
  assert.equal(seed.status, 0, seed.stderr);
  const seedOut = JSON.parse(seed.stdout);
  assert.equal(seedOut.ok, true);

  const upgrade = spawnSync(bins.legacyCutover, ["upgrade-and-verify", profileDir], {
    env,
    encoding: "utf8",
    windowsHide: true,
    timeout: 20_000,
  });
  assert.equal(upgrade.status, 0, upgrade.stderr);
  const upgOut = JSON.parse(upgrade.stdout);
  assert.equal(upgOut.ok, true);
  assert.equal(upgOut.replayedSequence, 1);
  assert.equal(upgOut.finalSequence, 1);
  assert.ok(upgOut.journalBytesAfter < upgOut.journalBytesBefore);
  assert.equal(upgOut.totalMessages, 3);
  assert.equal(upgOut.replayedDrafts, 2);
  assert.equal(upgOut.scheduledRowsPreserved, 2);
  assert.equal(upgOut.integrity, "ok");
  assert.equal(upgOut.legacyDpapiReadOnlyPreserved, true);
  assert.notEqual(upgOut.v2CollisionFreePaths[0], upgOut.v2CollisionFreePaths[1]);

  return {
    profileDir,
    dbHash: sha256File(path.join(profileDir, "mail.sqlite")),
    journalHash: sha256File(path.join(profileDir, "mail.sqlite.journal")),
    legacySecretHash: sha256File(path.join(profileDir, "secrets", "morrow-mail_acc_gmail")),
  };
}

function crc32(buf) {
  let crc = 0xffffffff;
  for (let i = 0; i < buf.length; i += 1) {
    crc ^= buf[i];
    for (let j = 0; j < 8; j += 1) {
      const mask = -(crc & 1);
      crc = (crc >>> 1) ^ (0xedb88320 & mask);
    }
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function buildStoredZip(entries) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const { name, data, mode = 0o100644 } of entries) {
    const nameBuf = Buffer.from(name, "utf8");
    const dataBuf = Buffer.isBuffer(data) ? data : Buffer.from(data, "utf8");
    const sum = crc32(dataBuf);
    const local = Buffer.alloc(30 + nameBuf.length);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt32LE(sum, 14);
    local.writeUInt32LE(dataBuf.length, 18);
    local.writeUInt32LE(dataBuf.length, 22);
    local.writeUInt16LE(nameBuf.length, 26);
    nameBuf.copy(local, 30);

    const central = Buffer.alloc(46 + nameBuf.length);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(0x0314, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt32LE(sum, 16);
    central.writeUInt32LE(dataBuf.length, 20);
    central.writeUInt32LE(dataBuf.length, 24);
    central.writeUInt16LE(nameBuf.length, 28);
    central.writeUInt32LE((mode << 16) >>> 0, 38);
    central.writeUInt32LE(offset, 42);
    nameBuf.copy(central, 46);

    locals.push(local, dataBuf);
    centrals.push(central);
    offset += local.length + dataBuf.length;
  }
  const cdBuf = Buffer.concat(centrals);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(cdBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, cdBuf, eocd]);
}

function runUpdaterFaultInjectionAndRollback(bins, scratch, env, mailboxBaseline) {
  const updRoot = path.join(scratch, "updater");
  fs.mkdirSync(updRoot, { recursive: true, mode: 0o700 });
  const { publicKey, privateKey } = crypto.generateKeyPairSync("ed25519");
  const keyBytes = [...publicKey.export({ format: "der", type: "spki" })];
  const platform = "darwin";
  const arch = "arm64";

  const makeRelease = (version, archiveBytes) => {
    const manifestBytes = [...Buffer.from(JSON.stringify({
      schemaVersion: 1,
      version,
      platform,
      arch,
      url: `https://github.com/Coke1120/Morrow-Mail/releases/download/v${version}/Morrow-Mail-${arch}-mac.zip`,
      size: archiveBytes.length,
      sha256: sha256Hex(archiveBytes),
    }), "utf8")];
    const signature = crypto.sign(null, Buffer.from(manifestBytes), privateKey).toString("base64");
    return { manifestBytes, signature };
  };

  const runExec = (payload) => {
    const res = spawnSync(bins.updaterExec, [], {
      input: JSON.stringify(payload),
      env,
      encoding: "utf8",
      windowsHide: true,
      timeout: 20_000,
    });
    assert.equal(res.status, 0, res.stderr);
    return JSON.parse(res.stdout);
  };

  const makeTarget = (name, version) => {
    const caseDir = path.join(updRoot, name);
    const target = path.join(caseDir, "Morrow Mail.app");
    fs.mkdirSync(path.join(target, "Contents"), { recursive: true, mode: 0o700 });
    fs.writeFileSync(path.join(target, "Contents", "version.txt"), version);
    return { caseDir, target };
  };

  // Fault 1: Download truncation, SHA-256 mismatch, and tampered partial staging resume -> all rejected, target stays at v1.0.0.
  {
    const { caseDir, target } = makeTarget("fault1-sha-mismatch", "1.0.0");
    const zipBytes = buildStoredZip([{ name: "Morrow Mail.app/Contents/version.txt", data: "2.0.0" }]);
    const zipPath = path.join(caseDir, "update-2.0.0.zip");
    fs.writeFileSync(zipPath, zipBytes);
    const { manifestBytes, signature } = makeRelease("2.0.0", zipBytes);

    // 1a. Truncated download (shorter than manifest.size) -> rejected before touching target.
    const truncatedPath = path.join(caseDir, "truncated-2.0.0.zip");
    fs.writeFileSync(truncatedPath, zipBytes.subarray(0, zipBytes.length - 8));
    const truncatedRes = runExec({
      op: "execute",
      target,
      artifactSource: truncatedPath,
      manifestBytes,
      signature,
      key: keyBytes,
      platform,
      arch,
      currentVersion: "1.0.0",
      expectedVersion: null,
      highestAcceptedVersion: null,
      interruptAfterBytes: null,
      health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
    });
    assert.equal(truncatedRes.ok, false);
    assert.match(truncatedRes.error, /size mismatch/i);
    assert.equal(fs.readFileSync(path.join(target, "Contents", "version.txt"), "utf8"), "1.0.0");

    // 1b. Same-size corrupted archive (SHA-256 mismatch) -> rejected before touching target.
    const badHashPath = path.join(caseDir, "bad-hash-2.0.0.zip");
    const badHashBytes = Buffer.from(zipBytes);
    badHashBytes[badHashBytes.length - 1] ^= 0x55;
    fs.writeFileSync(badHashPath, badHashBytes);
    const badHashRes = runExec({
      op: "execute",
      target,
      artifactSource: badHashPath,
      manifestBytes,
      signature,
      key: keyBytes,
      platform,
      arch,
      currentVersion: "1.0.0",
      expectedVersion: null,
      highestAcceptedVersion: null,
      interruptAfterBytes: null,
      health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
    });
    assert.equal(badHashRes.ok, false);
    assert.match(badHashRes.error, /checksum mismatch/i);
    assert.equal(fs.readFileSync(path.join(target, "Contents", "version.txt"), "utf8"), "1.0.0");

    // 1c. Interrupted partial staging followed by corrupted artifact.part -> rejected on resume.
    const { caseDir: case1c, target: target1c } = makeTarget("fault1c-corrupt-resume", "1.0.0");
    const zipPath1c = path.join(case1c, "update-2.0.0.zip");
    fs.writeFileSync(zipPath1c, zipBytes);
    const partial = runExec({
      op: "execute",
      target: target1c,
      artifactSource: zipPath1c,
      manifestBytes,
      signature,
      key: keyBytes,
      platform,
      arch,
      currentVersion: "1.0.0",
      expectedVersion: null,
      highestAcceptedVersion: null,
      interruptAfterBytes: 32,
      health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
    });
    assert.equal(partial.ok, true, partial.error);
    assert.equal(partial.status, "interrupted-staging");

    const partPath = path.join(partial.stagingDir, "artifact.part");
    const partBuf = fs.readFileSync(partPath);
    partBuf[0] ^= 0xff;
    fs.writeFileSync(partPath, partBuf);

    const rejected = runExec({
      op: "execute",
      target: target1c,
      artifactSource: zipPath1c,
      manifestBytes,
      signature,
      key: keyBytes,
      platform,
      arch,
      currentVersion: "1.0.0",
      expectedVersion: null,
      highestAcceptedVersion: null,
      interruptAfterBytes: null,
      health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
    });
    assert.equal(rejected.ok, false);
    assert.match(rejected.error, /checksum mismatch/i);
    assert.equal(fs.readFileSync(path.join(target1c, "Contents", "version.txt"), "utf8"), "1.0.0");
  }

  // Fault 2: Mid-swap double-rename crash -> next launch runs recover_interrupted_swap -> restores previous.app.
  {
    const { caseDir, target } = makeTarget("fault2-mid-swap", "1.0.0");
    const staging = path.join(caseDir, ".morrow-update-v2.0.0");
    fs.mkdirSync(staging, { mode: 0o700 });
    fs.renameSync(target, path.join(staging, "previous.app"));
    const journalPath = path.join(staging, "journal.json");
    fs.writeFileSync(journalPath, JSON.stringify({
      state: "swapping",
      version: "2.0.0",
      target,
      sha256: "0".repeat(64),
      size: 64,
      bytesWritten: 64,
      reason: null,
      pid: process.pid,
    }), { mode: 0o600 });

    const recovered = runExec({ op: "recover", target, staging, platform });
    assert.equal(recovered.ok, true, recovered.error);
    assert.equal(recovered.status, "recovered-rollback");
    assert.equal(fs.readFileSync(path.join(target, "Contents", "version.txt"), "utf8"), "1.0.0");
    assert.equal(JSON.parse(fs.readFileSync(journalPath, "utf8")).state, "rolled-back");
  }

  // Fault 3a: Candidate startup crash -> automatic rollback to v1.0.0.
  {
    const { caseDir, target } = makeTarget("fault3a-auto-rollback", "1.0.0");
    const zipBytes = buildStoredZip([{ name: "Morrow Mail.app/Contents/version.txt", data: "2.0.0" }]);
    const zipPath = path.join(caseDir, "update-2.0.0.zip");
    fs.writeFileSync(zipPath, zipBytes);
    const { manifestBytes, signature } = makeRelease("2.0.0", zipBytes);

    const rolledBack = runExec({
      op: "execute",
      target,
      artifactSource: zipPath,
      manifestBytes,
      signature,
      key: keyBytes,
      platform,
      arch,
      currentVersion: "1.0.0",
      expectedVersion: null,
      highestAcceptedVersion: null,
      interruptAfterBytes: null,
      health: {
        healthy: false,
        reason: "candidate-boot-failed",
        verifyRelativeFile: "Contents/version.txt",
        expectedContent: "2.0.0",
      },
    });
    assert.equal(rolledBack.ok, true, rolledBack.error);
    assert.equal(rolledBack.status, "rolled-back");
    assert.equal(fs.readFileSync(path.join(target, "Contents", "version.txt"), "utf8"), "1.0.0");
    assert.equal(fs.readFileSync(path.join(rolledBack.stagingDir, "failed-candidate.app", "Contents", "version.txt"), "utf8"), "2.0.0");
  }

  // Fault 3b: Candidate alive without reporting ready (journal state == "launched", target exists)
  // -> enters recovery-required, retaining backup without overwriting live process.
  {
    const { caseDir, target } = makeTarget("fault3b-recovery-required", "2.0.0");
    const staging = path.join(caseDir, ".morrow-update-v2.0.0");
    fs.mkdirSync(staging, { mode: 0o700 });
    const backup = path.join(staging, "previous.app");
    fs.mkdirSync(path.join(backup, "Contents"), { recursive: true, mode: 0o700 });
    fs.writeFileSync(path.join(backup, "Contents", "version.txt"), "1.0.0");
    fs.writeFileSync(path.join(staging, "journal.json"), JSON.stringify({
      state: "launched",
      version: "2.0.0",
      target,
      sha256: "0".repeat(64),
      size: 64,
      bytesWritten: 64,
      reason: null,
      pid: process.pid,
    }), { mode: 0o600 });

    const recReq = runExec({ op: "recover", target, staging, platform });
    assert.equal(recReq.ok, false);
    assert.equal(recReq.code, "UPDATE_RECOVERY_REQUIRED");
    assert.equal(fs.readFileSync(path.join(target, "Contents", "version.txt"), "utf8"), "2.0.0");
    assert.equal(fs.readFileSync(path.join(backup, "Contents", "version.txt"), "utf8"), "1.0.0");

    const zipBytes = buildStoredZip([{ name: "Morrow Mail.app/Contents/version.txt", data: "2.0.0" }]);
    const zipPath = path.join(caseDir, "update-2.0.0.zip");
    fs.writeFileSync(zipPath, zipBytes);
    const { manifestBytes, signature } = makeRelease("2.0.0", zipBytes);
    const blockedInstall = runExec({
      op: "execute",
      target,
      artifactSource: zipPath,
      manifestBytes,
      signature,
      key: keyBytes,
      platform,
      arch,
      currentVersion: "1.0.0",
      expectedVersion: null,
      highestAcceptedVersion: null,
      interruptAfterBytes: null,
      health: { healthy: true, reason: null, verifyRelativeFile: null, expectedContent: null },
    });
    assert.equal(blockedInstall.ok, false);
    assert.match(blockedInstall.error, /recovery files retained/i);
    assert.equal(fs.readFileSync(path.join(target, "Contents", "version.txt"), "utf8"), "2.0.0");
    assert.equal(fs.readFileSync(path.join(backup, "Contents", "version.txt"), "utf8"), "1.0.0");
  }

  // Verify mailbox drafts, scheduled sends, and legacy DPAPI files remained 100% intact.
  assert.equal(sha256File(path.join(mailboxBaseline.profileDir, "mail.sqlite")), mailboxBaseline.dbHash);
  assert.equal(sha256File(path.join(mailboxBaseline.profileDir, "mail.sqlite.journal")), mailboxBaseline.journalHash);
  assert.equal(sha256File(path.join(mailboxBaseline.profileDir, "secrets", "morrow-mail_acc_gmail")), mailboxBaseline.legacySecretHash);
}

async function main() {
  const bins = buildArtifacts();
  const scratch = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-clean-host-")));
  const homeDir = path.join(scratch, "home");
  const tmpDir = path.join(scratch, "tmp");
  fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
  fs.mkdirSync(tmpDir, { recursive: true, mode: 0o700 });
  const env = cleanHostEnv(homeDir, tmpDir);

  try {
    assertCleanHostHasNoNodeOrElectron(env);
    await runMcpCleanHostChecks(bins, scratch, env);
    const mailboxBaseline = runLegacyMailboxUpgradeCheck(bins, scratch, env);
    runUpdaterFaultInjectionAndRollback(bins, scratch, env, mailboxBaseline);
    console.log("rust-clean-host-cutover-ok: zero-Node/Electron clean-host morrow-mcp-native grants (CLI/symlink/hardlink/0600/Origin/rotation/revocation/requestId-unknown-idempotency), v0.4.x mail.sqlite+MORROWJ1+FTS5+drafts+scheduled+DPAPI read-only upgrade, and 3-stage updater fault-injection/rollback all passed.");
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
