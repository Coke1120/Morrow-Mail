"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const { mkdtempSync, rmSync } = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { performance } = require("node:perf_hooks");
const { createInterface } = require("node:readline");

const launcher = path.join(__dirname, "morrow-mcp.js");
const installation = "11111111-1111-4111-8111-111111111111";
const newest = "2025-11-25";
const versions = [newest, "2025-06-18", "2025-03-26", "unknown\0版本"];
const clientInfo = { name: "stdio-parity", version: "1" };

async function exchange(dir, helper, protocolVersion) {
  const env = { ...process.env };
  delete env.MORROW_RUST_MCP_INITIALIZE;
  if (helper) env.MORROW_RUST_MCP_INITIALIZE = helper;
  const started = performance.now();
  const child = spawn(process.execPath, [launcher, "--token-file", path.join(dir, "absent"), "--installation", installation],
    { cwd: dir, env, stdio: ["pipe", "pipe", "pipe"] });
  const exited = once(child, "close");
  const timeout = setTimeout(() => child.kill("SIGKILL"), 5000);
  const lines = createInterface({ input: child.stdout });
  let stderr = "";
  child.stderr.on("data", chunk => { stderr += chunk.toString(); });
  const stream = lines[Symbol.asyncIterator]();
  const requests = [
    [2, "tools/list", {}],
    [3, "initialize", { protocolVersion: 0, capabilities: {}, clientInfo }],
    [4, "initialize", { protocolVersion: newest, capabilities: {}, clientInfo }],
    [undefined, "notifications/initialized", {}],
    [5, "tools/list", {}],
    [6, "ping", {}],
  ];
  function send([id, method, params]) {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
  }
  async function reply() {
    const row = await stream.next();
    assert.equal(row.done, false, stderr);
    return JSON.parse(row.value);
  }
  try {
    // Measure valid cold initialization before sending the rest of the transcript.
    send([1, "initialize", { protocolVersion, capabilities: {}, clientInfo }]);
    const initialize = await reply();
    const startupMs = performance.now() - started;
    for (const request of requests) send(request);
    const responses = [initialize];
    for (const [id] of requests) if (id !== undefined) responses.push(await reply());
    child.stdin.end();
    assert.deepEqual(await exited, [0, null], stderr);
    assert.equal(stderr, "");
    assert.equal((await stream.next()).done, true, "notification emitted a response");
    return { responses, startupMs };
  } finally {
    clearTimeout(timeout);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await exited;
    lines.close();
  }
}

async function main() {
  const helper = path.resolve(process.argv[2] || "rust/mcp-initialize/target/release/morrow-mcp-initialize" + (process.platform === "win32" ? ".exe" : ""));
  const dir = mkdtempSync(path.join(os.tmpdir(), "morrow-mcp-rust-"));
  const samples = { js: [], rust: [], missing: [] };
  try {
    const probe = require("node:child_process").spawnSync(helper, versions.slice(0, 3), {
      input: versions[2], encoding: "utf8", timeout: 500, windowsHide: true,
    });
    assert.equal(probe.status, 0, String(probe.error || probe.stderr));
    assert.equal(probe.stdout, versions[2]);
    for (const version of [...versions, newest]) {
      const js = await exchange(dir, undefined, version);
      const rust = await exchange(dir, helper, version);
      const missing = await exchange(dir, path.join(dir, "absent-executable"), version);
      assert.deepEqual(rust.responses, js.responses);
      assert.deepEqual(missing.responses, js.responses);
      const [init, earlyList, badInit, repeated, list, ping] = js.responses;
      assert.equal(init.result.protocolVersion, versions.slice(0, 3).includes(version) ? version : newest);
      assert.equal(earlyList.error.code, -32002);
      assert.equal(badInit.error.code, -32602);
      assert.equal(repeated.error.code, -32602);
      assert.equal(list.error.data.code, "TOKEN_FILE_UNAVAILABLE");
      assert.deepEqual(ping.result, {});
      for (const [mode, result] of Object.entries({ js, rust, missing })) samples[mode].push(result.startupMs);
    }
    console.log(JSON.stringify({
      transcripts: samples.js.length * Object.keys(samples).length,
      medianColdInitializeMs: Object.fromEntries(Object.entries(samples).map(([key, values]) =>
        [key, Number(values.sort((a, b) => a - b)[Math.floor(values.length / 2)].toFixed(2))])),
    }));
  } finally { rmSync(dir, { recursive: true, force: true }); }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
