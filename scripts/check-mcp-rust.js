"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { API_VERSION, CALL_PATH, ERRORS, HOST, PORT } = require("./fixtures/rust-parity/bot/constants");
const { PROTOCOLS, MAX_INPUT } = require("./fixtures/rust-parity/bot/mcp-client");
const { toolsFor, uuid } = require("./fixtures/rust-parity/bot/mcp-catalog");
const fixtures = require("../rust/mcp-initialize/stdio/src/fixtures.json");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const launcher = path.join(__dirname, "morrow-mcp.js");
const root = path.resolve(__dirname, "..");
const targetDir = resolveTargetDir(root, "rust/mcp-initialize/stdio");
const binary = path.resolve(process.argv[2] || path.join(targetDir, "release",
  "morrow-mcp-synthetic" + (process.platform === "win32" ? ".exe" : "")));
if (!process.argv[2] && !fs.existsSync(binary)) {
  execFileSync("cargo", ["build", "--release", "--locked", "--manifest-path",
    path.join(root, "rust/mcp-initialize/stdio/Cargo.toml"), "--target-dir", targetDir], { stdio: "inherit" });
}
const { requestId, installationId } = fixtures.describe;
const { accountId } = fixtures.health.data;
const health = "morrow_health_get";
const describe = "morrow_bridge_describe";
const toolCall = (name, args) => ({ name, arguments: args });

function normalize(response, protocol) {
  const result = response.result;
  if (!result?.content) return response;
  assert.equal(result.content.length, 1);
  assert.equal(result.content[0].type, "text");
  const value = JSON.parse(result.content[0].text);
  if (protocol === "2025-03-26") assert.equal(Object.hasOwn(result, "structuredContent"), false);
  else assert.deepEqual(result.structuredContent, value);
  if (Object.hasOwn(value, "requestId")) {
    assert.match(value.requestId, new RegExp(uuid));
    value.requestId = requestId;
    if (result.structuredContent) result.structuredContent.requestId = requestId;
  }
  result.content[0].text = value;
  return response;
}

async function exchange(command, args, dir, protocolVersion) {
  // The native executable gets no PATH, bridge location or token.
  const env = { PATH: "", ...(process.platform === "win32" ? { SystemRoot: process.env.SystemRoot } : {}) };
  const child = spawn(command, args, { cwd: dir, env, windowsHide: true });
  const closed = once(child, "close");
  const deadline = setTimeout(() => child.kill("SIGKILL"), 10000);
  const reader = createInterface({ input: child.stdout });
  const lines = reader[Symbol.asyncIterator]();
  let stderr = "";
  child.stdin.on("error", () => {}); // Report a closed pipe through exit status and stderr.
  child.stderr.on("data", chunk => { stderr += chunk; });
  async function receive() {
    const { done, value } = await lines.next();
    assert.equal(done, false, stderr);
    return JSON.parse(value);
  }
  function send(method, params, id) {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method, params, id }) + "\n");
  }
  let id = 0;
  async function request(method, params) {
    send(method, params, ++id);
    const result = await receive();
    assert.equal(result.id, id, method);
    return result;
  }

  try {
    assert.equal((await request("tools/list")).error.code, -32002);
    const init = await request("initialize", {
      protocolVersion, clientInfo: { name: "synthetic-parity", version: "1" }, capabilities: {},
    });
    const protocol = PROTOCOLS.includes(protocolVersion) ? protocolVersion : PROTOCOLS[0];
    assert.equal(init.result.protocolVersion, protocol);
    send("notifications/initialized");
    const list = await request("tools/list", { _meta: {} });
    assert.deepEqual(list.result.tools, toolsFor(fixtures.describe.data.operations));
    const results = [init, list];
    for (const [name, args, fixture] of [
      [describe, undefined, "describe"],
      [health, { accountId }, "health"],
      [health, { accountId: "ungranted" }, "forbidden"],
      [health, {}, "invalid"],
      [health, { accountId: "x".repeat(121) }, "invalid"],
      [health, { accountId: "invalid/account" }, "invalid"],
      [health, { accountId, tokenFile: "/override" }, "invalid"],
      [describe, null, "invalid"],
    ]) {
      const response = normalize(await request("tools/call", toolCall(name, args)), protocol);
      assert.equal(response.result.isError, fixture === "invalid" || fixture === "forbidden");
      const value = response.result.content[0].text;
      if (fixture === "invalid") assert.equal(value.error.code, "INVALID_REQUEST");
      else assert.deepEqual(value, fixtures[fixture]);
      results.push(response);
    }
    for (const [method, params] of [
      ["tools/call", toolCall("morrow_unknown")],
      ["tools/call", { name: 42 }],
      ["tools/list", { cursor: "unexpected" }],
    ]) {
      const response = await request(method, params);
      assert.equal(response.error.code, -32602);
      results.push(response);
    }
    for (const malformed of [
      '{"jsonrpc":"2.0","method":"ping","id":1,"id":2}\n',
      '{"jsonrpc":"2.0","method":"ping","id":1,"params":{"_meta":'
        + "[".repeat(16) + "0" + "]".repeat(16) + "}}\n",
      Buffer.from([0xff, 10]),
    ]) {
      child.stdin.write(malformed);
      const response = await receive();
      assert.equal(response.error.code, -32700);
      results.push(response);
    }
    assert.deepEqual((await request("ping")).result, {});
    child.stdin.end('{"jsonrpc":"2.0","method":"ping","id":99}'); // No delimiter, no reply.
    assert.deepEqual(await closed, [0, null], stderr);
    assert.equal(stderr, "");
    assert.equal((await lines.next()).done, true);
    return results;
  } finally {
    clearTimeout(deadline);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await closed;
    reader.close();
  }
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-mcp-stdio-"));
  const tokenFile = path.join(dir, "synthetic-token");
  const token = "mmb_v1_fixture01." + "x".repeat(40);
  const preload = path.join(dir, "redirect-fixture.cjs");
  const calls = [];
  const server = http.createServer(async (req, res) => {
    try {
      assert.equal(req.url, CALL_PATH);
      assert.equal(req.method, "POST");
      assert.equal(req.headers.authorization, "Bearer " + token);
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const call = JSON.parse(Buffer.concat(chunks));
      assert.equal(call.apiVersion, API_VERSION);
      assert.equal(call.installationId, installationId);
      assert.match(call.requestId, new RegExp(uuid));
      calls.push(call.operation);
      let fixture;
      if (call.operation === "bridge.describe") {
        assert.deepEqual(call.params, {});
        fixture = fixtures.describe;
      } else {
        assert.equal(call.operation, "health.get");
        assert.deepEqual(Object.keys(call.params), ["accountId"]);
        fixture = call.params.accountId === accountId ? fixtures.health : fixtures.forbidden;
      }
      res.writeHead(fixture.ok ? 200 : ERRORS.FORBIDDEN.status, { "content-type": "application/json" });
      res.end(JSON.stringify({ ...fixture, requestId: call.requestId }));
    } catch (error) {
      res.writeHead(500).end();
      console.error(error);
      process.exitCode = 1;
    }
  });
  try {
    server.listen(0, HOST);
    await once(server, "listening");
    fs.writeFileSync(tokenFile, token, { mode: 0o600 });
    fs.writeFileSync(preload, `
      const http = require("node:http");
      const { request } = http;
      http.request = (opts, callback) => {
        if (opts.hostname !== ${JSON.stringify(HOST)} || opts.port !== ${PORT} ||
            opts.path !== ${JSON.stringify(CALL_PATH)}) throw Error("unexpected fixture destination");
        return request({ ...opts, port: ${server.address().port} }, callback);
      };
    `);
    const nodeArgs = ["--require", preload, launcher, "--token-file", tokenFile, "--installation", installationId];
    const versions = [...PROTOCOLS, "future"];
    for (const protocol of versions) {
      const js = await exchange(process.execPath, nodeArgs, dir, protocol);
      const rust = await exchange(binary, [], dir, protocol);
      assert.deepEqual(rust, js);
    }
    assert.deepEqual(calls, versions.flatMap(() => ["bridge.describe", "bridge.describe", "health.get", "health.get"]));
    const oversized = Buffer.alloc(MAX_INPUT + 1, "x");
    for (const [command, args] of [[process.execPath, nodeArgs], [binary, []]]) {
      const child = spawn(command, args, { cwd: dir, env: {} });
      const closed = once(child, "close");
      const reader = createInterface({ input: child.stdout });
      const deadline = setTimeout(() => child.kill("SIGKILL"), 5000);
      try {
        const lines = reader[Symbol.asyncIterator]();
        child.stdin.write(oversized);
        const { value } = await lines.next();
        assert.ok(value, "Oversized input must be rejected before EOF.");
        assert.equal(JSON.parse(value).error.code, -32600);
        child.stdin.end();
        assert.deepEqual(await closed, [0, null]);
      } finally {
        child.kill();
        await closed;
        clearTimeout(deadline);
        reader.close();
      }
    }
    console.log("MCP stdio parity passed for four protocol negotiations, two synthetic tools, validation, framing and EOF.");
  } finally {
    await new Promise(resolve => server.close(resolve));
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
