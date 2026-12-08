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
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const run = require("node:util").promisify(execFile);

const root = path.resolve(__dirname, "..");
const rust = path.join(root, "rust/bot-server");
const target = resolveTargetDir(root, "rust/bot-server");
const { ERRORS } = require("./fixtures/rust-parity/bot/constants");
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
