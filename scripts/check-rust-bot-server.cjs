"use strict";

const assert = require("node:assert/strict");
const { once } = require("node:events");
const crypto = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const { spawn, execFile, execFileSync } = require("node:child_process");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { resolveTargetDir, parseExecutableArtifacts } = require("./lib/cargo-target-dir");

const run = require("node:util").promisify(execFile);

const root = path.resolve(__dirname, "..");
const rust = path.join(root, "rust/bot-server");
const target = resolveTargetDir(root, "rust/bot-server");
const { ERRORS, PORT } = require("./fixtures/rust-parity/bot/constants");
const catalog = require("./fixtures/rust-parity/bot/catalog");
const contract = require("../rust/bot-server/contract.json");

function digestToken(token) {
  return crypto.createHash("sha256").update("morrow-bot-v1\0", "utf8").update(token, "utf8").digest("hex");
}

function makeToken(keyId, seed) {
  return `mmb_v1_${keyId}.${seed.repeat(40).slice(0, 48)}`;
}

function call(port, body, headers) {
  return new Promise((resolve, reject) => {
    const req = http.request({
      host: "127.0.0.1", port, path: "/api/bot/v1/call", method: "POST",
      headers: { "Content-Length": Buffer.byteLength(body), ...headers },
      signal: AbortSignal.timeout(8000),
    }, res => {
      res.setEncoding("utf8");
      let text = "";
      res.on("data", chunk => { text += chunk; });
      res.on("error", reject);
      res.on("end", () => {
        try {
          assert.equal(res.headers["cache-control"], "no-store");
          assert.equal(res.headers["x-content-type-options"], "nosniff");
          const data = JSON.parse(text);
          assert.ok(Number.isFinite(Date.parse(data.meta.observedAt)));
          delete data.meta.observedAt;
          resolve({ status: res.statusCode, body: data });
        } catch (error) { reject(error); }
      });
    });
    req.on("error", reject);
    req.end(body);
  });
}

function createLineReader(stream) {
  let buf = "";
  const lines = [];
  const waiters = [];
  stream.setEncoding("utf8");
  stream.on("data", chunk => {
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf("\n")) !== -1) {
      const line = buf.slice(0, idx).replace(/\r$/, "");
      buf = buf.slice(idx + 1);
      if (waiters.length > 0) waiters.shift().resolve(line);
      else lines.push(line);
    }
  });
  stream.on("close", () => {
    if (buf.length > 0) {
      const line = buf.replace(/\r$/, "");
      buf = "";
      if (waiters.length > 0) waiters.shift().resolve(line);
      else lines.push(line);
    }
    while (waiters.length > 0) {
      waiters.shift().reject(new Error("Smoke host stdout closed unexpectedly"));
    }
  });
  return () => {
    if (lines.length > 0) return Promise.resolve(lines.shift());
    return new Promise((resolve, reject) => waiters.push({ resolve, reject }));
  };
}

function assertPortRefused(port) {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, "127.0.0.1");
    socket.setTimeout(2000, () => {
      socket.destroy();
      reject(new Error(`Expected 127.0.0.1:${port} to refuse connections`));
    });
    socket.once("connect", () => {
      socket.destroy();
      reject(new Error(`Expected 127.0.0.1:${port} to be closed, but connection succeeded`));
    });
    socket.once("error", () => resolve());
  });
}

async function runListenerControllerSmoke() {
  const buildJson = execFileSync(
    "cargo",
    [
      "test",
      "--locked",
      "--no-run",
      "--message-format=json",
      "--manifest-path",
      path.join(rust, "Cargo.toml"),
      "--target-dir",
      target,
    ],
    { cwd: root, encoding: "utf8" }
  );
  const artifact = parseExecutableArtifacts(buildJson).find(
    ev => ev.profile?.test && (ev.target?.name === "morrow-bot-server" || ev.target?.name === "morrow_bot_server")
  );
  const testExe = artifact ? artifact.executable : null;
  assert.ok(testExe && fs.existsSync(testExe), "Missing morrow-bot-server test executable for controller smoke");

  const smokeDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-bot-controller-smoke-"));
  let child;
  let exited;
  try {
    child = spawn(
      testExe,
      ["--exact", "runtime_bridge::tests::listener_controller_lifecycle_and_14_ops_smoke", "--nocapture"],
      {
        cwd: root,
        env: { ...process.env, MORROW_BOT_SERVER_SMOKE_DIR: smokeDir },
        stdio: ["pipe", "pipe", "inherit"],
      }
    );
    exited = new Promise(resolve => {
      child.once("error", error => resolve({ error }));
      child.once("close", (code, signal) => resolve({ code, signal }));
    });
    const nextLine = createLineReader(child.stdout);

    const readyDeadline = Date.now() + 8000;
    let readyLine = "";
    while (readyLine !== "READY") {
      assert.ok(Date.now() < readyDeadline, "Timed out waiting for Rust smoke host READY");
      readyLine = await Promise.race([
        nextLine(),
        new Promise((_, reject) => setTimeout(() => reject(new Error("Smoke READY timeout")), 8000).unref()),
      ]);
    }

    async function ipcCall(channel, payload = null) {
      child.stdin.write(JSON.stringify({ channel, payload }) + "\n");
      const line = await Promise.race([
        nextLine(),
        new Promise((_, reject) => setTimeout(() => reject(new Error(`IPC timeout for ${channel}`)), 8000).unref()),
      ]);
      const reply = JSON.parse(line);
      assert.equal(reply?.value?.success, true, `IPC ${channel} rejected: ${line}`);
      return reply.value.data;
    }

    const initial = await ipcCall("bot:getAccess");
    assert.equal(initial.listen.listening, false);
    assert.equal(initial.mcp.mode, "node");
    assert.equal(initial.mcp.requiresNode, true);
    await assertPortRefused(PORT);

    const allCaps = [
      "accounts.read",
      "agent.proposals.read",
      "draft.proposals.create",
      "health.read",
      "mail.archive",
      "mail.attachments.read",
      "mail.bodies.read",
      "mail.headers.read",
      "mail.read_state.write",
      "mail.send",
      "mail.trash",
    ];
    const minted = await ipcCall("bot:mintGrant", {
      label: "Node Controller Smoke Bot",
      platform: "mcp_agent",
      accountIds: ["acct-1"],
      capabilities: allCaps,
      mailActionConsent: {
        accountIds: ["acct-1"],
        capabilities: ["mail.archive", "mail.read_state.write", "mail.trash"],
      },
    });
    assert.equal(minted.access.listen.listening, false);
    await assertPortRefused(PORT);

    const secret = minted.secret;
    const installationId = minted.access.installationId;
    const enabled = await ipcCall("bot:setEnabled", { enabled: true });
    assert.equal(enabled.listen.listening, true);
    assert.equal(enabled.listen.port, PORT);
    assert.equal(enabled.listen.address, "127.0.0.1");
    assert.equal(enabled.endpoints.local, `http://127.0.0.1:${PORT}/api/bot/v1/call`);

    const headers = {
      Host: "127.0.0.1",
      "Content-Type": "application/json",
      Accept: "application/json",
      Authorization: `Bearer ${secret}`,
      "Tailscale-App-Capabilities": catalog.markerJson(),
    };
    const sendHttp = async (operation, params, requestId = crypto.randomUUID()) =>
      call(PORT, JSON.stringify({ apiVersion: "1.0", requestId, installationId, operation, params }), headers);

    // Batch 1 (6 calls)
    for (const [op, params] of [
      ["bridge.describe", {}],
      ["accounts.list", {}],
      ["mail.list_cached", { accountId: "acct-1", folder: "inbox", limit: 5 }],
      ["mail.search_cached", { accountId: "acct-1", query: "Smoke", limit: 5 }],
      ["mail.get_cached", { accountId: "acct-1", messageId: "msg-1", maxBodyBytes: 1024 }],
      ["mail.attachment.get", { accountId: "acct-1", messageId: "msg-1", index: 0 }],
    ]) {
      const res = await sendHttp(op, params);
      assert.equal(res.status, 200, `${op} failed: ${JSON.stringify(res.body)}`);
      assert.equal(res.body.ok, true);
    }

    await new Promise(resolve => setTimeout(resolve, 1050));

    // Batch 2 (5 calls, including draft idempotent replay)
    for (const [op, params] of [
      ["health.get", { accountId: "acct-1" }],
      ["agent.proposals.list", { accountId: "acct-1", limit: 5 }],
    ]) {
      const res = await sendHttp(op, params);
      assert.equal(res.status, 200, `${op} failed`);
      assert.equal(res.body.ok, true);
    }
    const draftParams = {
      accountId: "acct-1",
      idempotencyKey: "node-smoke-draft-1",
      to: ["rcpt@example.invalid"],
      subject: "Node Smoke Draft",
      bodyText: "Draft body",
    };
    const draft1 = await sendHttp("draft.proposals.submit", draftParams);
    assert.equal(draft1.status, 200);
    assert.equal(draft1.body.data.idempotentReplay, false);
    const draft2 = await sendHttp("draft.proposals.submit", draftParams);
    assert.equal(draft2.status, 200);
    assert.equal(draft2.body.data.idempotentReplay, true);
    assert.equal(draft2.body.data.proposalId, draft1.body.data.proposalId);

    const draftList = await sendHttp("draft.proposals.list", { accountId: "acct-1", limit: 5 });
    assert.equal(draftList.status, 200);
    assert.equal(draftList.body.data.items.length, 1);

    await new Promise(resolve => setTimeout(resolve, 1050));

    // Batch 3 (9 calls: 4 write ops + 4 idempotent replays + 1 mismatch INVALID_REQUEST)
    const sendReqId = crypto.randomUUID();
    const sendParams = {
      accountId: "acct-1",
      to: ["rcpt@example.invalid"],
      subject: "Node Smoke Send",
      bodyText: "Send body",
    };
    const send1 = await sendHttp("mail.send", sendParams, sendReqId);
    assert.equal(send1.status, 200);
    assert.equal(send1.body.data.state, "submitted");
    assert.equal(send1.body.data.idempotentReplay, false);
    const sendReplay = await sendHttp("mail.send", sendParams, sendReqId);
    assert.equal(sendReplay.status, 200);
    assert.equal(sendReplay.body.data.idempotentReplay, true);
    assert.equal(sendReplay.body.data.auditId, send1.body.data.auditId);

    const sendMismatch = await sendHttp("mail.send", { ...sendParams, subject: "Tampered" }, sendReqId);
    assert.equal(sendMismatch.status, 400);
    assert.equal(sendMismatch.body.error.code, "INVALID_REQUEST");

    for (const [op, params] of [
      ["mail.archive", { accountId: "acct-1", messageId: "msg-1" }],
      ["mail.mark_read", { accountId: "acct-1", messageId: "msg-1", isRead: false }],
      ["mail.trash", { accountId: "acct-1", messageId: "msg-1" }],
    ]) {
      const reqId = crypto.randomUUID();
      const first = await sendHttp(op, params, reqId);
      assert.equal(first.status, 200, `${op} failed: ${JSON.stringify(first.body)}`);
      assert.equal(first.body.data.state, "completed");
      assert.equal(first.body.data.providerConfirmed, true);
      const replay = await sendHttp(op, params, reqId);
      assert.equal(replay.status, 200, `${op} replay failed`);
      assert.equal(replay.body.data.idempotentReplay, true);
    }

    const after = await ipcCall("bot:getAccess");
    assert.equal(after.sends.length, 1);
    assert.equal(after.mailActions.length, 3);
    assert.equal(after.drafts.length, 1);
    assert.equal(after.audit.length, 8);

    const auditLog = fs.readFileSync(path.join(smokeDir, "bot-audit.log"), "utf8");
    const auditLines = auditLog.trim().split(/\r?\n/).filter(Boolean);
    assert.ok(auditLines.length >= 19, `Expected >= 19 audit lines, got ${auditLines.length}`);
    assert.ok(!auditLog.includes("mmb_v1_"));
    assert.ok(!auditLog.includes("Bearer "));

    const disabled = await ipcCall("bot:setEnabled", { enabled: false });
    assert.equal(disabled.listen.listening, false);
    await assertPortRefused(PORT);

    child.stdin.write("QUIT\n");
    child.stdin.end();
    const outcome = await Promise.race([
      exited,
      new Promise(resolve => setTimeout(resolve, 5000, null).unref()),
    ]);
    assert.ok(outcome !== null, "Rust controller smoke process failed to exit cleanly");
    assert.deepEqual(outcome, { code: 0, signal: null });
    console.log("Rust ListenerController smoke passed: on-demand 127.0.0.1:47831 bind/stop, 14 HTTP ops, idempotency replay, and secret-filtered audit.");
  } finally {
    if (child && !child.killed && child.exitCode === null) {
      child.kill();
      await exited;
    }
    fs.rmSync(smokeDir, { recursive: true, force: true });
  }
}

function partialHeader(port) {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, "127.0.0.1",
      () => socket.write("POST /api/bot/v1/call HTTP/1.1\r\nHost: 127."));
    socket.setTimeout(4500, () => socket.destroy(new Error("header deadline did not close connection")));
    let response = "";
    socket.on("data", data => { response += data.toString(); });
    socket.once("error", reject);
    socket.once("close", hadError => {
      if (hadError) return;
      try {
        assert.match(response, /^(?:$|HTTP\/1\.1 408 )/);
        resolve();
      } catch (error) { reject(error); }
    });
  });
}

async function main() {
  assert.deepEqual(contract.errors, ERRORS);
  assert.deepEqual(contract.operations, Object.fromEntries(catalog.operations().map(name => {
    const { caps, params, requestBytes, responseTimeoutMs, requestId } = catalog.operation(name);
    return [name, { caps, params, requestBytes, responseTimeoutMs, requestId }];
  })));

  execFileSync("cargo", ["build", "--locked", "--example", "fixture", "--manifest-path",
    path.join(rust, "Cargo.toml"), "--target-dir", target], { stdio: "inherit" });

  execFileSync("cargo", ["build", "--locked", "--manifest-path",
    path.join(root, "rust/bot-call/Cargo.toml"), "--target-dir", target], { stdio: "inherit" });

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-bot-http-"));
  let child;
  let exited;
  try {
    const accessFile = path.join(dir, "bot-access.json");
    const receiptsFile = path.join(dir, "bot-send-receipts.json");
    const accountId = "fixture";
    const domain = `${"a".repeat(60)}.${"b".repeat(60)}.invalid`;
    const installationId = crypto.randomUUID();
    const clientId = crypto.randomUUID();
    const keyId = "fixture01";
    const secret = makeToken(keyId, "x");
    const grant = {
      clientId,
      label: "Loopback comparison",
      keyId,
      verifier: digestToken(secret),
      accountIds: [accountId],
      capabilities: ["draft.proposals.create", "mail.send"],
      installationId,
      createdAt: "2026-01-01T00:00:00.000Z",
      expiry: { kind: "never" },
      revokedAt: null,
      revision: 1,
      platform: "hermes_agent",
      proactive: null,
    };
    const store = { version: 2, enabled: true, installationId, serveHost: "", grants: [grant] };
    const writeStore = () => fs.writeFileSync(accessFile, JSON.stringify(store), { mode: 0o600 });
    writeStore();

    const messageId = `<${"m".repeat(70)}@${domain}>`;
    const sendRequestId = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    fs.writeFileSync(receiptsFile, JSON.stringify({
      receipts: [{ requestId: sendRequestId, auditId: "audit-send-1", state: "rejected", messageId }],
    }), { mode: 0o600 });

    child = spawn(path.join(target, "debug/examples", "fixture" + (process.platform === "win32" ? ".exe" : "")),
      [accessFile], { stdio: ["pipe", "pipe", "inherit"] });
    exited = new Promise(resolve => {
      child.once("error", error => resolve({ error }));
      child.once("close", (code, signal) => resolve({ code, signal }));
    });
    const startup = AbortSignal.timeout(5000);
    const [ready] = await once(child.stdout, "data", { signal: startup });
    const rustPort = Number(ready.toString().trim());
    assert.ok(Number.isInteger(rustPort) && rustPort > 0);
    const request = {
      apiVersion: "1.0", requestId: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
      installationId, operation: "draft.proposals.submit",
      params: { accountId, idempotencyKey: "fixture-receipt", to: ["recipient@example.invalid"],
        subject: "Synthetic proposal", bodyText: "Synthetic body" },
    };
    const headers = {
      Host: "127.0.0.1", "Content-Type": "application/json", Accept: "application/json",
      Authorization: "Bearer " + secret, "Tailscale-App-Capabilities": catalog.markerJson(),
    };
    async function check(payload, status, code, extra) {
      const res = await call(rustPort,
        typeof payload === "string" ? payload : JSON.stringify(payload), { ...headers, ...extra });
      assert.equal(res.status, status);
      assert.equal(res.body.error.code, code);
      return res.body;
    }
    const receipts = [];
    for (const replay of [false, true]) {
      const result = await call(rustPort, JSON.stringify(request), headers);
      assert.equal(result.status, 200, "Rust: " + JSON.stringify(result.body));
      assert.equal(result.body.requestId, request.requestId);
      const data = result.body.data;
      assert.equal(data.idempotentReplay, replay);
      assert.equal(data.sends, false);
      assert.match(data.proposalId, /^dprop-[a-f0-9]{18}$/);
      if (replay) assert.equal(data.proposalId, receipts[0]);
      else receipts.push(data.proposalId);
      for (const key of ["createdAt", "expiresAt"]) assert.ok(Number.isFinite(Date.parse(data[key])));
    }
    await check({ ...request, params: { ...request.params, subject: "Other" } }, 400, "INVALID_REQUEST");
    await check(request, 401, "UNAUTHENTICATED", { Authorization: "Bearer " + secret + "X" });
    await check(request, 403, "FORBIDDEN", { "Tailscale-App-Capabilities": "{}" });
    await check(request, 403, "FORBIDDEN", { Origin: "https://example.invalid" });
    await check({ ...request, operation: "accounts.list", params: {} }, 403, "FORBIDDEN");
    await check({ ...request, params: { ...request.params, accountId: "ungranted" } }, 403, "FORBIDDEN");
    await check(JSON.stringify(request).replace('"params":{', '"params":{"subject":"duplicate",'),
      400, "INVALID_REQUEST");
    await check({ ...request, params: { ...request.params, bodyText: "x".repeat(48 * 1024) } },
      413, "REQUEST_TOO_LARGE");
    const list = limit => JSON.stringify({ ...request, operation: "draft.proposals.list", params: { accountId, limit } });
    await check({ ...request, operation: "draft.proposals.list", params: { accountId, limit: "x".repeat(8192) } },
      413, "REQUEST_TOO_LARGE");
    const tooLarge = await call(rustPort, list(99), headers);
    assert.equal(tooLarge.status, 500);
    assert.equal(tooLarge.body.error.code, "INTERNAL");
    const [deadline] = await Promise.all([call(rustPort, list(98), headers), partialHeader(rustPort)]);
    assert.equal(deadline.status, 503);
    assert.equal(deadline.body.error.code, "HOST_NOT_READY");
    const tokenFile = path.join(dir, "fixture-token");
    const paramsFile = path.join(dir, "fixture-params.json");
    fs.writeFileSync(tokenFile, secret, { mode: 0o600 });
    fs.writeFileSync(paramsFile, JSON.stringify(request.params));
    const cli = path.join(target, "debug", "morrow-bot-call" + (process.platform === "win32" ? ".exe" : ""));
    const { stdout } = await run(cli, ["--endpoint", `http://127.0.0.1:${rustPort}/api/bot/v1/call`,
      "--token-file", tokenFile, "--installation", request.installationId, "--operation", request.operation,
      "--request-id", request.requestId, "--params-file", paramsFile], { encoding: "utf8", timeout: 7000 });
    const envelope = JSON.parse(stdout);
    assert.equal(envelope.data.proposalId, receipts[0]);
    assert.equal(envelope.data.idempotentReplay, true);

    const send = {
      ...request, operation: "mail.send",
      params: { accountId, to: request.params.to, subject: "Synthetic send", bodyText: "Synthetic body" },
    };
    const sendRes = await call(rustPort, JSON.stringify(send), headers);
    assert.equal(sendRes.status, 400);
    assert.equal(sendRes.body.error.code, "SEND_REJECTED");
    assert.ok(Buffer.byteLength(messageId) > 120 && messageId.endsWith(`@${domain}>`));
    assert.equal(sendRes.body.error.messageId, messageId);

    const denied = await check({ ...send, requestId: "aaaaaaaa-bbbb-4ccc-8ddd-ffffffffffff" },
      401, "UNAUTHENTICATED");
    assert.equal(denied.installationId, null);

    // Token rotation and revocation against bot-access.json
    const rotatedGrant = {
      ...grant,
      capabilities: [...grant.capabilities, "draft.proposals.read"],
      keyId: "fixture02",
      revision: 2,
    };
    const rotatedToken = makeToken(rotatedGrant.keyId, "y");
    rotatedGrant.verifier = digestToken(rotatedToken);
    store.grants = [rotatedGrant];
    writeStore();

    const oldAuth = await call(rustPort, JSON.stringify({ ...request, operation: "draft.proposals.list", params: { accountId, limit: 1 } }),
      { ...headers, Authorization: "Bearer " + secret });
    assert.equal(oldAuth.status, 401);
    const newAuth = await call(rustPort, JSON.stringify({ ...request, operation: "draft.proposals.list", params: { accountId, limit: 1 } }),
      { ...headers, Authorization: "Bearer " + rotatedToken });
    assert.equal(newAuth.status, 200);

    rotatedGrant.revokedAt = "2026-01-01T00:01:00.000Z";
    writeStore();
    await check(request, 401, "UNAUTHENTICATED", { Authorization: "Bearer " + rotatedToken });

    console.log("Rust loopback parity passed: grant, denial, rotation, revocation, draft receipt/replay, send errors, size and deadlines.");
  } finally {
    try {
      if (child) {
        child.stdin.end();
        const outcome = await Promise.race([exited, new Promise(resolve => setTimeout(resolve, 5000, null).unref())]);
        if (outcome === null) {
          child.kill();
          await exited;
          throw new Error("Rust fixture failed to exit normally");
        }
        assert.deepEqual(outcome, { code: 0, signal: null });
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }

  await runListenerControllerSmoke();

  for (const args of [
    ["test", "--locked", "--manifest-path", path.join(rust, "Cargo.toml"), "--target-dir", target],
    ["clippy", "--locked", "--manifest-path", path.join(rust, "Cargo.toml"), "--target-dir", target, "--all-targets", "--", "-D", "warnings"],
    ["build", "--locked", "--manifest-path", path.join(root, "rust/morrow-mcp-native/Cargo.toml"), "--target-dir", target],
    ["check", "--locked", "--manifest-path", path.join(root, "rust/desktop-runtime/Cargo.toml"), "--target-dir", target],
  ]) {
    const res = spawnCargo(args, { stdio: "inherit" });
    assert.ifError(res.error);
    assert.equal(res.status, 0);
  }
  console.log("Rust bot-server IPC spoke (12 channels), clippy, morrow-mcp-native build, and desktop-runtime check passed.");
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
