"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const { once } = require("node:events");
const { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { performance } = require("node:perf_hooks");
const { createInterface } = require("node:readline");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const launcher = path.join(__dirname, "morrow-mcp.js");
const installation = "11111111-1111-4111-8111-111111111111";
const newest = "2025-11-25";
const versions = [newest, "2025-06-18", "2025-03-26", "unknown\0版本"];
const clientInfo = { name: "stdio-parity", version: "1" };

async function exchange(dir, helper, protocolVersion, earlyPing) {
  const env = { ...process.env };
  delete env.MORROW_RUST_MCP_INITIALIZE;
  if (helper) env.MORROW_RUST_MCP_INITIALIZE = helper;
  env.MORROW_PING_TRACE = path.join(dir, "ping-trace.json");
  const started = performance.now();
  const child = spawn(process.execPath, ["--require", path.join(dir, "observe.cjs"),
    launcher, "--token-file", path.join(dir, "absent"), "--installation", installation],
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
    [6, "ping", { extra: true }],
    [7, "ping", []],
    [undefined, "ping", {}],
  ];
  function send([id, method, params]) {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
  }
  async function reply() {
    const row = await stream.next();
    assert.equal(row.done, false, stderr);
    return JSON.parse(row.value);
  }
  const pingMs = [];
  async function ping(id, params) {
    const start = performance.now();
    send([id, "ping", params]);
    const response = await reply();
    pingMs.push(performance.now() - start);
    assert.deepEqual(response, { jsonrpc: "2.0", id, result: {} });
  }
  try {
    if (earlyPing) await ping("before-initialize", {});
    send([1, "initialize", { protocolVersion, capabilities: {}, clientInfo }]);
    const initialize = await reply();
    const startupMs = performance.now() - started;
    await ping("initializing", undefined);
    for (const request of requests) send(request);
    const responses = [initialize];
    for (const [id] of requests) if (id !== undefined) responses.push(await reply());
    await ping("ready", { _meta: { progressToken: "synthetic", marker: "omitted" } });
    child.stdin.end();
    assert.deepEqual(await exited, [0, null], stderr);
    assert.equal(stderr, "");
    assert.equal((await stream.next()).done, true, "notification emitted a response");
    const trace = JSON.parse(readFileSync(env.MORROW_PING_TRACE, "utf8"));
    return { responses, startupMs, pingMs, trace };
  } finally {
    clearTimeout(timeout);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await exited;
    lines.close();
  }
}

async function main() {
  const root = path.resolve(__dirname, "..");
  const targetDir = resolveTargetDir(root, "rust/mcp-initialize");
  const helper = path.resolve(process.argv[2] || path.join(targetDir, "release", "morrow-mcp-initialize" + (process.platform === "win32" ? ".exe" : "")));
  if (!process.argv[2] && !existsSync(helper)) {
    execFileSync("cargo", ["build", "--release", "--locked", "--manifest-path",
      path.join(root, "rust/mcp-initialize/Cargo.toml"), "--target-dir", targetDir], { stdio: "inherit" });
  }
  const dir = mkdtempSync(path.join(os.tmpdir(), "morrow-mcp-rust-"));
  const samples = { js: [], rust: [], missing: [] };
  const pingSamples = { js: [], rust: [], missing: [] };
  const runs = [...versions.map(version => [version, false]), [newest, false], [newest, true]];
  const absent = path.join(dir, "absent-executable");
  const median = values => Number(values.sort((a, b) => a - b)[Math.floor(values.length / 2)].toFixed(2));
  try {
    writeFileSync(path.join(dir, "observe.cjs"), `
      const cp = require("node:child_process");
      const fs = require("node:fs");
      const spawn = cp.spawnSync;
      const calls = [];
      cp.spawnSync = (executable, args, options) => {
        const result = spawn(executable, args, options);
        if (args[0] === "--ping") calls.push({ executable, args, input: options.input,
          env: options.env, status: result.status, stdout: result.stdout ?? null, error: result.error?.code ?? null });
        return result;
      };
      process.on("exit", () => fs.writeFileSync(process.env.MORROW_PING_TRACE, JSON.stringify(calls)));
    `);
    const probe = require("node:child_process").spawnSync(helper, versions.slice(0, 3), {
      input: versions[2], encoding: "utf8", timeout: 500, windowsHide: true,
    });
    assert.equal(probe.status, 0, String(probe.error || probe.stderr));
    assert.equal(probe.stdout, versions[2]);
    for (const [version, earlyPing] of runs) {
      const js = await exchange(dir, undefined, version, earlyPing);
      const rust = await exchange(dir, helper, version, earlyPing);
      const missing = await exchange(dir, absent, version, earlyPing);
      assert.deepEqual(rust.responses, js.responses);
      assert.deepEqual(missing.responses, js.responses);
      const [init, earlyList, badInit, repeated, list, ...badPings] = js.responses;
      assert.equal(init.result.protocolVersion, versions.slice(0, 3).includes(version) ? version : newest);
      assert.equal(earlyList.error.code, -32002);
      assert.equal(badInit.error.code, -32602);
      assert.equal(repeated.error.code, -32602);
      assert.equal(list.error.data.code, "TOKEN_FILE_UNAVAILABLE");
      for (const [index, response] of badPings.entries()) assert.deepEqual(response, {
        jsonrpc: "2.0", id: index + 6, error: { code: -32601, message: "MCP method not available." },
      });
      const native = { args: ["--ping"], input: "", env: {} };
      assert.deepEqual(js.trace, []);
      assert.deepEqual(rust.trace, Array(rust.pingMs.length).fill({
        ...native, executable: helper, status: 0, stdout: "{}", error: null,
      }));
      assert.deepEqual(missing.trace, Array(missing.pingMs.length).fill({
        ...native, executable: absent, status: null, stdout: null, error: "ENOENT",
      }));
      for (const [mode, result] of Object.entries({ js, rust, missing })) {
        if (!earlyPing) samples[mode].push(result.startupMs);
        pingSamples[mode].push(...result.pingMs);
      }
    }
    console.log(JSON.stringify({
      transcripts: runs.length * Object.keys(samples).length,
      medianColdInitializeMs: Object.fromEntries(Object.entries(samples).map(([key, values]) => [key, median(values)])),
      pingSamplesPerMode: pingSamples.js.length,
      medianPingMs: Object.fromEntries(Object.entries(pingSamples).map(([key, values]) => [key, median(values)])),
    }));
  } finally { rmSync(dir, { recursive: true, force: true }); }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
