"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { PassThrough } = require("node:stream");
const adapter = require("./fixtures/rust-parity/bot/mcp-client");
const { CALL_PATH, HOST, PORT, ERRORS, MAX_RESPONSE_BYTES } = require("./fixtures/rust-parity/bot/constants");
const catalog = require("./fixtures/rust-parity/bot/catalog");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const root = path.resolve(__dirname, "..");
const crate = path.join(root, "rust/bot-mcp-parity");
const target = resolveTargetDir(root, "rust/bot-mcp-parity");
const token = "mmb_v1_fixture01." + "x".repeat(40);
const installation = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const id = "aaaaaaaa-bbbb-4ccc-8ddd-ffffffffffff";
const contentType = "application/json";
const envelope = (requestId, result) => ({ apiVersion: "1.0", installationId: installation, requestId, ...result });
const comparable = value => JSON.parse(JSON.stringify(value));

function probe(rows) {
  const binary = path.join(target, "debug/examples", process.platform === "win32" ? "probe.exe" : "probe");
  return JSON.parse(execFileSync(binary, [], {
    input: JSON.stringify(rows), encoding: "utf8", timeout: 10_000,
    env: { PATH: "", ...(process.platform === "win32" ? { SystemRoot: process.env.SystemRoot } : {}) },
  }));
}

async function httpChecks() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-bot-mcp-parity-"));
  const tokenFile = path.join(dir, "synthetic-token");
  const upperInstallation = installation.toUpperCase();
  const config = adapter.configuration(["--token-file", tokenFile, "--installation", upperInstallation]);
  let next, observed;
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = Buffer.concat(chunks);
    observed = { method: req.method, path: req.url, body: JSON.parse(body),
      bytes: body.length, headers: Object.fromEntries(["authorization", "tailscale-app-capabilities",
        "content-type", "accept", "content-length"].map(key => [key, req.headers[key]])) };
    res.writeHead(next.status, { "content-type": next.type }).end(next.body);
  });
  const request = http.request;
  try {
    fs.writeFileSync(tokenFile, token, { mode: 0o600 });
    server.listen(0, HOST);
    await once(server, "listening");
    http.request = (opts, callback) => {
      assert.equal(opts.hostname, HOST);
      assert.equal(opts.port, PORT);
      return request({ ...opts, port: server.address().port }, callback);
    };
    const operation = "mail.archive";
    const make = (status, body, type = contentType, op = operation) =>
      ({ kind: "response", status, type, body: typeof body === "string" ? body : JSON.stringify(body),
        installation, id, operation: op });
    const success = envelope(id, { ok: true, data: {} });
    const rejected = envelope(null, { ok: false, installationId: null, error: { code: "UNAUTHENTICATED" } });
    const params = { accountId: "alpha", messageId: "m1" };
    const base = { kind: "request", token, installation, id, operation, params };
    const uppercase = { ...base, installation: upperInstallation };
    // Fill the wire request using multibyte characters to exercise byte counting.
    const limits = probe([{ ...base, params: { bodyText: "" } }])[0];
    const fill = catalog.requestBytes(operation) - limits.bytes;
    const atLimit = { ...base, params: { bodyText: "é".repeat(fill >> 1) + "x".repeat(fill % 2) } };
    const oversized = { ...atLimit, params: { bodyText: atLimit.params.bodyText + "x" } };
    const badToken = { ...base, token: token + "!" };
    const [prepared, exact, tooLarge, invalid] = probe([uppercase, atLimit, oversized, badToken]);
    const write = "WRITE_OUTCOME_UNCONFIRMED", read = "LOCAL_BRIDGE_UNAVAILABLE";
    const padded = JSON.stringify(success);
    const atResponseLimit = padded.padEnd(MAX_RESPONSE_BYTES);
    const cases = [
      [{ ...make(200, success), installation: upperInstallation }, { value: success }],
      [make(200, success), { value: success }],
      [make(401, rejected), { value: rejected }],
      [make(403, envelope(id, { ok: false, error: { code: "FORBIDDEN" } })), "accept"],
      [make(ERRORS.INSTALLATION_MISMATCH.status, envelope(id, { ok: false, installationId: id,
        error: { code: "INSTALLATION_MISMATCH" } })), "accept"],
      [make(200, atResponseLimit), { value: success }],
      [make(200, atResponseLimit + " "), { error: write }],
      [make(200, padded.replace('"ok":true', '"ok":true,"ok":true')), { error: write }],
      [make(200, "{oops"), { error: write }],
      [make(200, success, "text/html"), { error: write }],
      [make(302, success), { error: write }],
      [make(200, { ...success, requestId: installation }), { error: write }],
      [make(200, { ...success, installationId: id }), { error: write }],
      [make(403, rejected, contentType, "bridge.describe"), { error: read }],
      [make(401, { ...rejected, requestId: undefined }), { error: write }],
    ];
    const results = probe(cases.map(([row]) => row));
    const call = args => adapter.callBridge(config, args.operation, args.params, id);
    for (const [i, [row, expected]] of cases.entries()) {
      next = row;
      const result = await call({ ...base, operation: row.operation }).then(
        value => ({ value: comparable(value) }), error => ({ error: error.code }));
      assert.deepEqual(result, expected === "accept" ? { value: JSON.parse(row.body) } : expected);
      assert.deepEqual(results[i], result);
      if (i === 0) {
        const { timeout, ...wire } = prepared;
        assert.equal(timeout, catalog.responseTimeoutMs(operation));
        assert.deepEqual(observed, { ...wire, method: "POST", path: CALL_PATH });
      }
    }
    next = make(200, success);
    await call(atLimit);
    assert.equal(observed.bytes, catalog.requestBytes(operation));
    const { timeout, ...wire } = exact;
    assert.deepEqual(observed, { ...wire, method: "POST", path: CALL_PATH });
    assert.deepEqual(tooLarge, { error: "REQUEST_TOO_LARGE" });
    assert.throws(() => call(oversized), { code: tooLarge.error });
    fs.writeFileSync(tokenFile, badToken.token);
    assert.deepEqual(invalid, { error: "TOKEN_FILE_UNAVAILABLE" });
    assert.throws(() => call(base), { code: invalid.error });
  } finally {
    http.request = request;
    server.closeAllConnections();
    if (server.listening) await new Promise(resolve => server.close(resolve));
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function stdio(protocol, invoke) {
  const input = new PassThrough(), output = new PassThrough();
  const lines = [];
  output.on("data", bytes => { lines.push(JSON.parse(bytes)); });
  const wire = adapter.start({ input, output, config: {}, invoke });
  const send = (id, method, params) => input.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
  send(1, "initialize", { protocolVersion: protocol, capabilities: {}, clientInfo: { name: "fixture", version: "1" } });
  send(undefined, "notifications/initialized");
  lines.length = 0;
  return { input, lines, send, close() { wire.stop(); input.destroy(); output.destroy(); } };
}

function rpcChecks() {
  const ping = id => JSON.stringify({ jsonrpc: "2.0", method: "ping", id });
  const padded = ping(1).padEnd(adapter.MAX_INPUT);
  const inputs = [ping("😀".repeat(64)), ping("😀".repeat(65)), ping(2 ** 53 - 1), ping(2 ** 53), ping(null),
    '{"jsonrpc":"2.0","method":"ping","id":-0}',
    '{"jsonrpc":"2.0","method":"ping","id":1,"i\\u0064":2}',
    '{"jsonrpc":"2.0","method":"ping","id":1,"extra":true}', "{oops", Buffer.from([255]), padded, padded + " "];
  const buffers = inputs.map(value => Buffer.from(value));
  const expected = probe(buffers.map(bytes => ({ kind: "rpc", bytes: [...bytes] })));
  const node = stdio(adapter.PROTOCOLS[0], () => assert.fail("ping does not cross HTTP"));
  try {
    for (const [i, bytes] of buffers.entries()) {
      node.input.write(Buffer.concat([bytes, Buffer.from("\n")]));
      assert.deepEqual(node.lines[i], expected[i], `MCP frame ${i}`);
    }
  } finally { node.close(); }
}

async function batchChecks() {
  const operation = "mail.archive";
  const args = { accountId: "alpha",
    items: [id, installation, "aaaaaaaa-bbbb-4ccc-8ddd-0123456789ab"].map((requestId, i) =>
      ({ requestId: requestId.toUpperCase(), messageId: "m" + i })) };
  const receipt = (i, state, extra = {}) => {
    const item = args.items[i], requestId = item.requestId.toLowerCase();
    return { status: 200, body: envelope(requestId, { ok: true, data: {
      ...item, requestId, accountId: args.accountId, operation, receiptId: id, state,
      providerConfirmed: state === "completed", ...extra,
    } }) };
  };
  const error = code => ({ status: ERRORS[code].status, body: envelope(null, { ok: false, error: { code } }) });
  const first = receipt(0, "completed", { undoOpId: "undo", idempotentReplay: true });
  const last = receipt(2, "pending", { undoOpId: "ignored" });
  const duplicate = { ...args, items: [...args.items, { ...args.items[0], messageId: "distinct",
    requestId: args.items[0].requestId.toLowerCase() }] };
  const rows = [
    { args, responses: [first, error("NOT_FOUND"), last] },
    { args, responses: [first, error("UNAUTHENTICATED"), last] },
    { args, responses: [first, error("WRITE_OUTCOME_UNCONFIRMED"), last] },
    { args, responses: [error("FORBIDDEN"), last] },
    { args, responses: [first, receipt(1, "unknown"), last] },
    { args, responses: [first, receipt(1, "completed", { messageId: "other" }), last] },
    { args, responses: [first, { token: token + "y" }, last] },
    { args: duplicate, responses: [] },
  ].flatMap(row => [adapter.PROTOCOLS[0], adapter.PROTOCOLS.at(-1)].map(protocol =>
    ({ ...row, kind: "batch", protocol, id: 2, installation, operation, token })));
  const expected = probe(rows);
  for (const [i, row] of rows.entries()) {
    const calls = [];
    const node = stdio(row.protocol, async (_config, op, params, requestId, _signal, checkCredential) => {
      assert.equal(op, operation);
      const response = row.responses[calls.length];
      calls.push({ params, id: requestId });
      checkCredential(response.token ?? token);
      if (response.transport) throw Object.assign(Error(), { code: response.transport });
      return response.body;
    });
    try {
      node.send(row.id, "tools/call", { name: "morrow_mail_archive_batch", arguments: row.args });
      await new Promise(setImmediate);
      const [reply] = node.lines;
      for (const frame of [reply, expected[i].reply]) {
        frame.result.content[0].text = JSON.parse(frame.result.content[0].text);
      }
      assert.deepEqual({ calls, reply }, expected[i]);
    } finally { node.close(); }
  }
}

async function main() {
  execFileSync("cargo", ["build", "--locked", "--example", "probe", "--manifest-path",
    path.join(crate, "Cargo.toml"), "--target-dir", target], { stdio: "inherit" });
  await httpChecks();
  rpcChecks();
  await batchChecks();
  // Reuse the existing real HTTP listener and CLI comparisons for inbound requests.
  for (const check of ["check-rust-bot-server.cjs", "check-bot-call-rust.cjs"]) {
    execFileSync(process.execPath, [path.join(__dirname, check)], { stdio: "inherit" });
  }
  console.log("Rust/Node bot MCP contract parity passed: loopback headers and errors, stdio boundaries, batch receipts.");
}

main().catch(error => { console.error(error); process.exitCode = 1; });
