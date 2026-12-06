"use strict";

const assert = require("node:assert/strict");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const { spawn, execFile, execFileSync } = require("node:child_process");

const run = require("node:util").promisify(execFile);

const root = path.resolve(__dirname, "..");
const rust = path.join(root, "rust/bot-server");
const target = path.join(rust, "target");
const { ERRORS } = require("../host/bot/constants");
const catalog = require("../host/bot/catalog");
const contract = require("../rust/bot-server/contract.json");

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
  let db;
  let legacy;
  let child;
  let exited;
  try {
    Object.assign(process.env, {
      MORROW_USER_DATA: dir, MORROW_MAIL_DIR: dir, MORROW_AI_CONFIG_DIR: dir, MORROW_MAIL_SECRETS: "memory",
    });
    // The legacy HTTP handler uses real storage and auth in plain Node.
    require.cache[require.resolve("electron")] = { exports: {
      app: null, BrowserWindow: { getAllWindows: () => [] },
    } };
    db = require("../host/mail/db");
    const auth = require("../host/bot/auth");
    const host = require("../host/bot/server");
    const { accessPath } = require("../host/bot/store");
    const { account } = require("./mail-performance-fixture");
    legacy = http.createServer({
      headersTimeout: 2000, requestTimeout: 30000, connectionsCheckingInterval: 100,
    }, (req, res) => host.handle(req, res).catch(() => res.destroy()));
    await db.open(path.join(dir, "mail.sqlite"));
    const accountId = "fixture";
    const domain = `${"a".repeat(60)}.${"b".repeat(60)}.invalid`;
    db.insertAccount({ ...account, id: accountId, email: `fixture@${domain}` });
    const { secret, grant } = auth.mint({
      label: "Loopback comparison", accountIds: [accountId], capabilities: ["draft.proposals.create", "mail.send"],
    });
    auth.setEnabledFlag(true);
    legacy.listen(0, "127.0.0.1");
    await once(legacy, "listening");
    child = spawn(path.join(target, "debug/examples", "fixture" + (process.platform === "win32" ? ".exe" : "")),
      [accessPath()], { stdio: ["pipe", "pipe", "inherit"] });
    exited = new Promise(resolve => {
      child.once("error", error => resolve({ error }));
      child.once("close", (code, signal) => resolve({ code, signal }));
    });
    const startup = AbortSignal.timeout(5000);
    const [ready] = await once(child.stdout, "data", { signal: startup });
    const rustPort = Number(ready.toString().trim());
    assert.ok(Number.isInteger(rustPort) && rustPort > 0);
    const ports = [legacy.address().port, rustPort];
    const request = {
      apiVersion: "1.0", requestId: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
      installationId: auth.view().installationId, operation: "draft.proposals.submit",
      params: { accountId, idempotencyKey: "fixture-receipt", to: ["recipient@example.invalid"],
        subject: "Synthetic proposal", bodyText: "Synthetic body" },
    };
    const headers = {
      Host: "127.0.0.1", "Content-Type": "application/json", Accept: "application/json",
      Authorization: "Bearer " + secret, "Tailscale-App-Capabilities": catalog.markerJson(),
    };
    const both = (payload, extra) => Promise.all(ports.map(port => call(port,
      typeof payload === "string" ? payload : JSON.stringify(payload), { ...headers, ...extra })));
    async function check(payload, status, code, extra) {
      const [node, native] = await both(payload, extra);
      assert.equal(node.status, status);
      assert.equal(node.body.error.code, code);
      assert.deepEqual(native, node);
      return node.body;
    }
    const receipts = [];
    for (const replay of [false, true]) {
      const pair = await both(request);
      for (const [i, result] of pair.entries()) {
        assert.equal(result.status, 200, (i === 0 ? "Node: " : "Rust: ") + JSON.stringify(result.body));
        assert.equal(result.body.requestId, request.requestId);
        const data = result.body.data;
        assert.equal(data.idempotentReplay, replay);
        assert.equal(data.sends, false);
        assert.match(data.proposalId, /^dprop-[a-f0-9]{18}$/);
        if (replay) assert.equal(data.proposalId, receipts[i]);
        else receipts.push(data.proposalId);
        for (const key of ["createdAt", "expiresAt"]) assert.ok(Number.isFinite(Date.parse(data[key])));
        for (const key of ["proposalId", "createdAt", "expiresAt"]) delete data[key];
      }
      assert.deepEqual(pair[1], pair[0]);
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
    const [deadline] = await Promise.all([call(rustPort, list(98), headers), ...ports.map(partialHeader)]);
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
    assert.equal(envelope.data.proposalId, receipts[1]);
    assert.equal(envelope.data.idempotentReplay, true);

    const send = {
      ...request, operation: "mail.send",
      params: { accountId, to: request.params.to, subject: "Synthetic send", bodyText: "Synthetic body" },
    };
    const engine = require("../host/mail/engine");
    const identity = require("../host/mail/compose-identity");
    const { submitSmtp } = engine;
    const { sendingFrom } = identity;
    let messageId;
    engine.submitSmtp = async input => {
      messageId = input.messageId;
      return { kind: "rejected" };
    };
    try {
      const node = await call(ports[0], JSON.stringify(send), headers);
      assert.equal(node.status, 400);
      assert.equal(node.body.error.code, "SEND_REJECTED");
      assert.ok(Buffer.byteLength(messageId) > 120 && messageId.endsWith(`@${domain}>`));
      assert.equal(node.body.error.messageId, messageId);
      assert.deepEqual(await call(rustPort, JSON.stringify(send), headers), node);

      identity.sendingFrom = async (...args) => {
        const from = await sendingFrom(...args);
        db.removeAccount(accountId);
        return from;
      };
      const denied = await check({ ...send, requestId: "aaaaaaaa-bbbb-4ccc-8ddd-ffffffffffff" },
        401, "UNAUTHENTICATED");
      assert.equal(denied.installationId, null);
      assert.ok(auth.authenticate(headers.Authorization));
    } finally {
      engine.submitSmtp = submitSmtp;
      identity.sendingFrom = sendingFrom;
    }
    auth.revoke(grant.clientId);
    await check(request, 401, "UNAUTHENTICATED");

    // Restore account removed by the send denial check before testing bot:* management IPC contracts.
    db.insertAccount({ ...account, id: accountId, email: `fixture@${domain}` });
    const manage = require("../host/bot/manage");
    const audit = require("../host/bot/audit");
    const settingsEvent = () => ({
      sender: { getURL: () => "morrow://local/index.html" },
      senderFrame: { url: "morrow://local/index.html" },
    });
    const badServe = await manage.answer("bot:setServeHost", { serveHost: "0.0.0.0:8443" }, settingsEvent());
    assert.equal(badServe.success, false);
    const goodServe = await manage.answer("bot:setServeHost", { serveHost: "MBA.Tailnet.ts.net:8443" }, settingsEvent());
    assert.equal(goodServe.success, true);
    assert.equal(goodServe.data.serveHost, "mba.tailnet.ts.net:8443");

    const minted = await manage.answer("bot:mintGrant", {
      label: "IPC Check Bot",
      platform: "hermes_agent",
      accountIds: [accountId],
      capabilities: ["accounts.read", "mail.headers.read", "health.read", "agent.proposals.read", "draft.proposals.create"],
    }, settingsEvent());
    assert.equal(minted.success, true);
    const cid = minted.data.grant.clientId;
    const oldToken = minted.data.secret;
    const rotated = await manage.answer("bot:rotateGrant", { clientId: cid }, settingsEvent());
    assert.equal(rotated.success, true);
    const newToken = rotated.data.secret;
    assert.notEqual(newToken, oldToken);
    assert.equal(rotated.data.grant.revision, 2);

    const oldAuth = await call(rustPort, JSON.stringify({ ...request, operation: "draft.proposals.list", params: { accountId, limit: 1 } }),
      { ...headers, Authorization: "Bearer " + oldToken });
    assert.equal(oldAuth.status, 401);
    const newAuth = await call(rustPort, JSON.stringify({ ...request, operation: "draft.proposals.list", params: { accountId, limit: 1 } }),
      { ...headers, Authorization: "Bearer " + newToken });
    assert.equal(newAuth.status, 200);

    const probed = await manage.answer("bot:probeServe", {}, settingsEvent());
    assert.equal(probed.success, true);
    const setupText = await manage.answer("bot:setupText", { clientId: cid, target: "serve" }, settingsEvent());
    assert.equal(setupText.success, true);
    assert.match(setupText.data.prompt, /Hermes Agent/);

    const seeded = await manage.answer("bot:draftComposeSeed", { proposalId: receipts[0] }, settingsEvent());
    assert.equal(seeded.success, true);
    assert.equal(seeded.data.sends, false);
    const dismissed = await manage.answer("bot:dismissDraftProposal", { proposalId: receipts[0] }, settingsEvent());
    assert.equal(dismissed.success, true);

    audit.record({ clientId: cid, operation: "accounts.list", code: "OK", auditId: "audit-check-1" });
    const postAudit = await manage.answer("bot:getAccess", {}, settingsEvent());
    assert.equal(postAudit.data.audit[0].auditId, "audit-check-1");

    await manage.answer("bot:revokeGrant", { clientId: cid }, settingsEvent());
    await manage.answer("bot:deleteGrant", { clientId: cid }, settingsEvent());

    console.log("Rust/Node loopback parity passed: grant, denial, draft receipt/replay, send errors, size and deadlines.");
  } finally {
    try {
      legacy?.closeAllConnections();
      if (legacy?.listening) await new Promise(resolve => legacy.close(resolve));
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
      await db?.close();
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }

  execFileSync("cargo", ["test", "--offline", "--locked", "--manifest-path",
    path.join(rust, "Cargo.toml"), "--target-dir", target], { stdio: "inherit" });
  execFileSync("cargo", ["clippy", "--offline", "--locked", "--manifest-path",
    path.join(rust, "Cargo.toml"), "--target-dir", target, "--all-targets", "--", "-D", "warnings"], { stdio: "inherit" });
  execFileSync("cargo", ["build", "--offline", "--locked", "--manifest-path",
    path.join(root, "rust/morrow-mcp-native/Cargo.toml"), "--target-dir", target], { stdio: "inherit" });
  execFileSync("cargo", ["check", "--offline", "--locked", "--manifest-path",
    path.join(root, "rust/desktop-runtime/Cargo.toml"), "--target-dir", target], { stdio: "inherit" });
  console.log("Rust bot-server IPC spoke (12 channels), clippy, morrow-mcp-native build, and desktop-runtime check passed.");
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
