"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { API_VERSION, CALL_PATH, ERRORS, HOST, PORT, MAX_RESPONSE_BYTES } = require("./fixtures/rust-parity/bot/constants");
const catalog = require("./fixtures/rust-parity/bot/catalog");
const { PROTOCOLS, MAX_INPUT } = require("./fixtures/rust-parity/bot/mcp-client");
const { toolsFor, uuid } = require("./fixtures/rust-parity/bot/mcp-catalog");

const crateDir = path.resolve(__dirname, "../rust/morrow-mcp-native");
const launcher = path.resolve(__dirname, "morrow-mcp.js");
const binary = path.resolve(
  process.argv[2]
    || path.join(crateDir, "target/release", "morrow-mcp-native" + (process.platform === "win32" ? ".exe" : ""))
);

const INSTALLATION_ID = "11111111-2222-4333-8444-555555555555";
const UPPER_INSTALLATION = INSTALLATION_ID.toUpperCase();
const REQUEST_ID_1 = "aaaaaaaa-bbbb-4ccc-8ddd-111111111111";
const REQUEST_ID_2 = "aaaaaaaa-bbbb-4ccc-8ddd-222222222222";
const REQUEST_ID_3 = "aaaaaaaa-bbbb-4ccc-8ddd-333333333333";
const TOKEN_A = "mmb_v1_fixture01." + "x".repeat(40);
const TOKEN_B = "mmb_v1_fixture02." + "y".repeat(40);

function isolatedEnv() {
  return {
    PATH: "",
    ...(process.platform === "win32" ? { SystemRoot: process.env.SystemRoot } : {}),
  };
}

function normalizeEnvelope(response, protocol, expectUuidPlaceholder = REQUEST_ID_1) {
  const result = response.result;
  if (!result?.content) return response;
  assert.equal(result.content.length, 1);
  assert.equal(result.content[0].type, "text");
  const value = JSON.parse(result.content[0].text);
  if (protocol === "2025-03-26") {
    assert.equal(Object.hasOwn(result, "structuredContent"), false);
  } else {
    assert.deepEqual(result.structuredContent, value);
  }
  if (typeof value.requestId === "string" && new RegExp(uuid).test(value.requestId)) {
    value.requestId = expectUuidPlaceholder;
    if (result.structuredContent) result.structuredContent.requestId = expectUuidPlaceholder;
  }
  result.content[0].text = value;
  return response;
}

function spawnClient(command, args, cwd, env) {
  const child = spawn(command, args, { cwd, env, windowsHide: true, stdio: ["pipe", "pipe", "pipe"] });
  const closed = once(child, "close");
  const reader = createInterface({ input: child.stdout });
  const lines = reader[Symbol.asyncIterator]();
  let stderr = "";
  child.stdin.on("error", () => {});
  child.stderr.on("data", chunk => { stderr += chunk.toString("utf8"); });

  const deadline = setTimeout(() => child.kill("SIGKILL"), 15000);

  async function receive() {
    const { done, value } = await lines.next();
    assert.equal(done, false, `unexpected EOF; stderr=${stderr}`);
    return JSON.parse(value);
  }

  function send(method, params, id) {
    const msg = { jsonrpc: "2.0", method };
    if (params !== undefined) msg.params = params;
    if (id !== undefined) msg.id = id;
    child.stdin.write(JSON.stringify(msg) + "\n");
  }

  function sendRaw(bytes) {
    child.stdin.write(bytes);
  }

  async function request(method, params, id) {
    send(method, params, id);
    const res = await receive();
    assert.equal(res.id, id, `mismatched id for ${method}`);
    return res;
  }

  async function close(trailingBytes = null) {
    if (trailingBytes !== null) child.stdin.end(trailingBytes);
    else child.stdin.end();
    const status = await closed;
    const tail = await lines.next();
    assert.equal(tail.done, true, "expected no extra stdout lines at EOF");
    return { status, stderr };
  }

  function cleanup() {
    clearTimeout(deadline);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    reader.close();
  }

  return { child, receive, send, sendRaw, request, close, cleanup };
}

function checkCliSetupParity(dir) {
  const badArgSets = [
    [],
    ["--token", "never-echo"],
    ["--token-file", "relative", "--installation", INSTALLATION_ID],
    ["--token-file", path.join(dir, "token"), "--installation", "not-a-uuid"],
    ["--token-file", path.join(dir, "token"), "--endpoint", "http://127.0.0.1:47831/api/bot/v1/call"],
  ];
  for (const args of badArgSets) {
    const js = spawnSync(process.execPath, [launcher, ...args], {
      cwd: dir, encoding: "utf8", windowsHide: true, timeout: 5000,
    });
    const rust = spawnSync(binary, args, {
      cwd: dir, env: isolatedEnv(), encoding: "utf8", windowsHide: true, timeout: 5000,
    });
    assert.equal(js.status, 2);
    assert.equal(rust.status, js.status);
    assert.equal(rust.stdout, "");
    assert.equal(js.stdout, "");
    assert.equal(rust.stderr, js.stderr);
  }
}

async function runFullSession(command, args, env, dir, state, protocolVersion) {
  const client = spawnClient(command, args, dir, env);
  const results = [];
  let nextId = 0;
  const id = () => ++nextId;
  const normalize = res => normalizeEnvelope(res, protocolVersion);

  try {
    // 1. Pre-initialize ping and blocked tools/list
    results.push(await client.request("ping", {}, id()));
    results.push(await client.request("tools/list", {}, id()));
    results.push(await client.request("server/discover", {}, id()));

    // 2. Initialize & negotiate protocol
    const init = await client.request("initialize", {
      protocolVersion,
      capabilities: {},
      clientInfo: { name: "native-parity", version: "1" },
    }, id());
    const effective = PROTOCOLS.includes(protocolVersion) ? protocolVersion : PROTOCOLS[0];
    assert.equal(init.result.protocolVersion, effective);
    results.push(init);

    // Ping during initializing phase
    results.push(await client.request("ping", {}, id()));

    // tools/list before notifications/initialized
    results.push(await client.request("tools/list", {}, id()));

    // Complete handshake
    client.send("notifications/initialized", {});

    // Repeated initialize must fail with -32602
    results.push(await client.request("initialize", {
      protocolVersion,
      capabilities: {},
      clientInfo: { name: "native-parity", version: "1" },
    }, id()));

    // 3. tools/list parity (all 16 tools, subset, and bridge error)
    state.mode = "all-ops";
    results.push(await client.request("tools/list", { _meta: {} }, id()));
    assert.deepEqual(results.at(-1).result.tools, toolsFor(catalog.operations()));

    state.mode = "default-ops";
    results.push(await client.request("tools/list", {}, id()));
    assert.deepEqual(results.at(-1).result.tools, toolsFor(catalog.DEFAULT_CAPABILITIES));

    state.mode = "unauth-describe";
    results.push(await client.request("tools/list", {}, id()));
    assert.equal(results.at(-1).error.code, -32000);
    assert.equal(results.at(-1).error.data.code, "UNAUTHENTICATED");
    state.mode = "normal";

    results.push(await client.request("tools/list", { cursor: "unexpected" }, id()));
    results.push(await client.request("tools/call", { name: "morrow_unknown" }, id()));
    results.push(await client.request("tools/call", { name: 42 }, id()));

    // 4. Read and validation tools/call cases
    state.mode = "normal";
    results.push(normalize(await client.request("tools/call", { name: "morrow_bridge_describe" }, id())));
    results.push(normalize(await client.request("tools/call", { name: "morrow_bridge_describe", arguments: null }, id())));
    results.push(normalize(await client.request("tools/call", { name: "morrow_accounts_list", arguments: {} }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_list_cached",
      arguments: { accountId: "alpha", folder: "inbox", limit: 10 },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_search_cached",
      arguments: { accountId: "alpha", query: "😀".repeat(256) },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_search_cached",
      arguments: { accountId: "alpha", query: "😀".repeat(257) },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_get_cached",
      arguments: { accountId: "alpha", messageId: "m-1", maxBodyBytes: 4096 },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_attachment_get",
      arguments: { accountId: "alpha", messageId: "m-1", index: 0 },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_health_get",
      arguments: { accountId: "alpha" },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_health_get",
      arguments: { accountId: "beta" },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_health_get",
      arguments: { accountId: "alpha", tokenFile: "/override" },
    }, id())));

    // 5. Draft & single write operations
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_draft_proposals_submit",
      arguments: {
        accountId: "alpha",
        idempotencyKey: "draft-key-0001",
        to: ["to@example.test"],
        subject: "Subj",
        bodyText: "Body",
      },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_send",
      arguments: {
        accountId: "alpha",
        to: ["to@example.test"],
        subject: "Subj",
        bodyText: "Body",
        requestId: REQUEST_ID_1,
      },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_send",
      arguments: {
        accountId: "alpha",
        to: ["to@example.test"],
        subject: "Subj",
        bodyText: "Body",
      },
    }, id())));

    // 6. Wire-failure envelopes (redirect, bad JSON, oversized response, mismatched requestId) and install mismatch
    for (const wireFailure of ["redirect", "bad-json", "oversized-resp", "mismatch-reqid", "install-mismatch"]) {
      state.mode = wireFailure;
      results.push(normalize(await client.request("tools/call", {
        name: "morrow_mail_archive",
        arguments: { accountId: "alpha", messageId: "m-1", requestId: REQUEST_ID_2 },
      }, id())));
    }
    state.mode = "normal";
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_trash",
      arguments: { accountId: "alpha", messageId: "m-1", requestId: REQUEST_ID_3 },
    }, id())));

    // 7. Batch tools (success + scoped NOT_FOUND + duplicate UUID + RATE_LIMITED stop)
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_archive_batch",
      arguments: {
        accountId: "alpha",
        items: [
          { messageId: "m-1", requestId: REQUEST_ID_1.toUpperCase() },
          { messageId: "m-missing", requestId: REQUEST_ID_2 },
          { messageId: "m-2", requestId: REQUEST_ID_3 },
        ],
      },
    }, id())));
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_mark_read_batch",
      arguments: {
        accountId: "alpha",
        isRead: false,
        items: [
          { messageId: "m-1", requestId: REQUEST_ID_1 },
          { messageId: "m-2", requestId: REQUEST_ID_1 },
        ],
      },
    }, id())));
    state.mode = "rate-limit-second";
    state.batchCount = 0;
    results.push(normalize(await client.request("tools/call", {
      name: "morrow_mail_mark_read_batch",
      arguments: {
        accountId: "alpha",
        isRead: true,
        items: [
          { messageId: "m-1", requestId: REQUEST_ID_1 },
          { messageId: "m-2", requestId: REQUEST_ID_2 },
          { messageId: "m-3", requestId: REQUEST_ID_3 },
        ],
      },
    }, id())));
    state.mode = "normal";

    // 8. Token file permission, missing file, rotation, and symlink parity
    if (process.platform !== "win32") {
      fs.chmodSync(state.tokenFile, 0o644);
      results.push(normalize(await client.request("tools/call", { name: "morrow_accounts_list", arguments: {} }, id())));
      fs.chmodSync(state.tokenFile, 0o600);
    }
    fs.rmSync(state.tokenFile);
    results.push(await client.request("tools/list", {}, id()));
    results.push(normalize(await client.request("tools/call", { name: "morrow_accounts_list", arguments: {} }, id())));
    fs.writeFileSync(state.tokenFile, TOKEN_B + "\n", { mode: 0o600 });
    state.expectedToken = TOKEN_B;
    results.push(normalize(await client.request("tools/call", { name: "morrow_accounts_list", arguments: {} }, id())));
    fs.writeFileSync(state.tokenFile, TOKEN_A, { mode: 0o600 });
    state.expectedToken = TOKEN_A;

    // 9. Concurrency limit (MAX_ACTIVE = 2), duplicate in-flight ID, and cancellation
    state.mode = "hold";
    state.held = [];
    const slow1 = id();
    const slow2 = id();
    const busyId = id();
    client.send("tools/call", { name: "morrow_accounts_list", arguments: {} }, slow1);
    client.send("tools/call", { name: "morrow_accounts_list", arguments: {} }, slow2);
    // Wait until mock server holds both in-flight requests
    while (state.held.length < 2) await new Promise(resolve => setTimeout(resolve, 10));

    // Duplicate in-flight id -> -32600
    results.push(await client.request("tools/call", { name: "morrow_accounts_list", arguments: {} }, slow1));
    // 3rd concurrent request -> -32000
    results.push(await client.request("tools/call", { name: "morrow_accounts_list", arguments: {} }, busyId));

    // Cancel slow1; release both held responses
    client.send("notifications/cancelled", { requestId: slow1 });
    await new Promise(resolve => setTimeout(resolve, 25));
    for (const release of state.held.splice(0)) release();
    const slow2Reply = await client.receive();
    assert.equal(slow2Reply.id, slow2);
    results.push(normalize(slow2Reply));
    state.mode = "normal";

    // 10. Malformed frames & strict JSON rejections (-32700) + ping
    for (const malformed of [
      '{"jsonrpc":"2.0","method":"ping","id":1,"id":2}\n',
      '{"jsonrpc":"2.0","method":"ping","id":1,"params":{"_meta":' + "[".repeat(16) + "0" + "]".repeat(16) + "}}\n",
      Buffer.from([0xff, 10]),
    ]) {
      client.sendRaw(malformed);
      results.push(await client.receive());
    }
    results.push(await client.request("ping", { _meta: {} }, id()));

    // Incomplete trailing frame at EOF must produce no reply and clean exit [0, null]
    const closed = await client.close('{"jsonrpc":"2.0","method":"ping","id":999}');
    assert.deepEqual(closed.status, [0, null], closed.stderr);
    assert.equal(closed.stderr, "");
    return results;
  } finally {
    client.cleanup();
  }
}

async function checkOversizedInputParity(dir, tokenFile) {
  const oversized = Buffer.alloc(MAX_INPUT + 1, "x");
  const targets = [
    [process.execPath, [launcher, "--token-file", tokenFile, "--installation", INSTALLATION_ID], process.env],
    [binary, ["--token-file", tokenFile, "--installation", INSTALLATION_ID], isolatedEnv()],
  ];
  const replies = [];
  for (const [cmd, args, env] of targets) {
    const client = spawnClient(cmd, args, dir, env);
    try {
      client.sendRaw(oversized);
      const reply = await client.receive();
      assert.equal(reply.error.code, -32600);
      const closed = await client.close();
      assert.deepEqual(closed.status, [0, null], closed.stderr);
      assert.equal(closed.stderr, "");
      replies.push(reply);
    } finally {
      client.cleanup();
    }
  }
  assert.deepEqual(replies[1], replies[0]);
}

async function main() {
  if (!process.argv[2]) {
    execFileSync("cargo", ["build", "--locked", "--release", "--manifest-path", path.join(crateDir, "Cargo.toml")], {
      stdio: "inherit",
    });
  }
  assert.ok(fs.statSync(binary).isFile(), `Missing native binary: ${binary}`);

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-mcp-native-parity-"));
  const tokenFile = path.join(dir, "private-token");
  fs.writeFileSync(tokenFile, TOKEN_A, { mode: 0o600 });

  const state = {
    mode: "normal",
    tokenFile,
    expectedToken: TOKEN_A,
    batchCount: 0,
    held: [],
    calls: [],
  };

  const server = http.createServer(async (req, res) => {
    try {
      assert.equal(req.url, CALL_PATH);
      assert.equal(req.method, "POST");
      assert.equal(req.headers.authorization, "Bearer " + state.expectedToken);
      assert.equal(req.headers["tailscale-app-capabilities"], catalog.markerJson());

      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const call = JSON.parse(Buffer.concat(chunks).toString("utf8"));
      assert.equal(call.apiVersion, API_VERSION);
      assert.equal(call.installationId, INSTALLATION_ID);
      assert.match(call.requestId, new RegExp(uuid));
      state.calls.push({ operation: call.operation, params: call.params });

      const respond = (status, body, contentType = "application/json") => {
        res.writeHead(status, { "content-type": contentType });
        res.end(typeof body === "string" ? body : JSON.stringify(body));
      };

      if (state.mode === "hold") {
        await new Promise(resolve => {
          state.held.push(() => {
            respond(200, {
              apiVersion: API_VERSION,
              installationId: INSTALLATION_ID,
              requestId: call.requestId,
              ok: true,
              data: { accounts: [{ accountId: "alpha" }] },
            });
            resolve();
          });
          req.on("close", resolve);
        });
        return;
      }

      if (state.mode === "redirect") {
        res.writeHead(302, { location: "https://untrusted.invalid/secret" }).end();
        return;
      }
      if (state.mode === "bad-json") {
        respond(200, "{not-json");
        return;
      }
      if (state.mode === "oversized-resp") {
        respond(200, "x".repeat(MAX_RESPONSE_BYTES + 1));
        return;
      }
      if (state.mode === "mismatch-reqid") {
        respond(200, {
          apiVersion: API_VERSION,
          installationId: INSTALLATION_ID,
          requestId: REQUEST_ID_3,
          ok: true,
          data: {},
        });
        return;
      }
      if (state.mode === "install-mismatch") {
        respond(ERRORS.INSTALLATION_MISMATCH.status, {
          apiVersion: API_VERSION,
          installationId: REQUEST_ID_3,
          requestId: call.requestId,
          ok: false,
          error: { code: "INSTALLATION_MISMATCH", message: ERRORS.INSTALLATION_MISMATCH.message },
        });
        return;
      }

      if (call.operation === "bridge.describe") {
        if (state.mode === "unauth-describe") {
          respond(ERRORS.UNAUTHENTICATED.status, {
            apiVersion: API_VERSION,
            installationId: null,
            requestId: null,
            ok: false,
            error: { code: "UNAUTHENTICATED", message: ERRORS.UNAUTHENTICATED.message },
          });
          return;
        }
        const operations = state.mode === "default-ops" ? catalog.DEFAULT_CAPABILITIES : catalog.operations();
        respond(200, {
          apiVersion: API_VERSION,
          installationId: INSTALLATION_ID,
          requestId: call.requestId,
          ok: true,
          data: { operations },
        });
        return;
      }

      if (call.operation === "health.get" && call.params.accountId === "beta") {
        respond(ERRORS.FORBIDDEN.status, {
          apiVersion: API_VERSION,
          installationId: INSTALLATION_ID,
          requestId: call.requestId,
          ok: false,
          error: { code: "FORBIDDEN", message: ERRORS.FORBIDDEN.message },
        });
        return;
      }

      if (state.mode === "rate-limit-second") {
        state.batchCount += 1;
        if (state.batchCount === 2) {
          respond(ERRORS.RATE_LIMITED.status, {
            apiVersion: API_VERSION,
            installationId: null,
            requestId: null,
            ok: false,
            error: { code: "RATE_LIMITED", message: ERRORS.RATE_LIMITED.message },
          });
          return;
        }
      }

      if (call.operation === "mail.archive" && call.params.messageId === "m-missing") {
        respond(ERRORS.NOT_FOUND.status, {
          apiVersion: API_VERSION,
          installationId: null,
          requestId: null,
          ok: false,
          error: { code: "NOT_FOUND", message: ERRORS.NOT_FOUND.message },
        });
        return;
      }

      if (call.operation === "mail.archive" || call.operation === "mail.mark_read") {
        const completed = call.params.messageId === "m-1";
        respond(200, {
          apiVersion: API_VERSION,
          installationId: INSTALLATION_ID,
          requestId: call.requestId,
          ok: true,
          data: {
            accountId: call.params.accountId,
            messageId: call.params.messageId,
            requestId: call.requestId,
            operation: call.operation,
            receiptId: REQUEST_ID_1,
            state: completed ? "completed" : "pending",
            providerConfirmed: completed,
            ...(completed ? { undoOpId: "undo-1" } : {}),
          },
        });
        return;
      }

      respond(200, {
        apiVersion: API_VERSION,
        installationId: INSTALLATION_ID,
        requestId: call.requestId,
        ok: true,
        data: { operation: call.operation, params: call.params },
      });
    } catch (error) {
      res.writeHead(500).end();
      console.error(error);
      process.exitCode = 1;
    }
  });

  try {
    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(PORT, HOST, resolve);
    });

    checkCliSetupParity(dir);

    for (const protocol of [...PROTOCOLS, "2099-01-01"]) {
      state.calls.length = 0;
      const js = await runFullSession(
        process.execPath,
        [launcher, "--token-file", tokenFile, "--installation", UPPER_INSTALLATION],
        process.env,
        dir,
        state,
        protocol,
      );
      const jsCalls = state.calls.splice(0);

      const rust = await runFullSession(
        binary,
        ["--token-file", tokenFile, "--installation", UPPER_INSTALLATION],
        isolatedEnv(),
        dir,
        state,
        protocol,
      );
      const rustCalls = state.calls.splice(0);

      assert.deepEqual(rust, js, `stdio transcript mismatch for protocol ${protocol}`);
      assert.deepEqual(rustCalls, jsCalls, `HTTP bridge calls mismatch for protocol ${protocol}`);
    }

    await checkOversizedInputParity(dir, tokenFile);
    console.log("Rust morrow-mcp-native stdio parity passed: 4 protocols, 16 tools, loopback HTTP auth/headers, batch receipts, concurrency/cancellation, framing.");
  } finally {
    server.closeAllConnections();
    if (server.listening) await new Promise(resolve => server.close(resolve));
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
