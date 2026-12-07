"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { fixture, expected } = require("./fixtures/rust-parity/ai-assistant.json");

async function run() {
  const manifest = path.join(__dirname, "../rust/ai-assistant/Cargo.toml");
  const processResult = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "paired_fixture"], {
    input: JSON.stringify(fixture), encoding: "utf8", timeout: 120_000,
  });
  assert.ifError(processResult.error);
  assert.equal(processResult.status, 0, processResult.stderr);
  const output = JSON.parse(processResult.stdout);
  assert.deepEqual(output.scopes, expected.scopes);
  assert.equal(output.revoked, expected.revoked);
  assert.equal(output.switched, expected.switched);
  assert.deepEqual(output.settings, expected.settings);
  assert.deepEqual(output.result, expected.result);
  assert.deepEqual(output.jobs, expected.jobs);
  assert.deepEqual(output.timeline, expected.timeline);

  const cleanEnv = { ...process.env };
  delete cleanEnv.MORROW_AI_CONFIG_DIR;
  delete cleanEnv.MORROW_AI_BASE_URL;
  delete cleanEnv.MORROW_AI_MODEL;
  delete cleanEnv.MORROW_AI_API_KEY;
  delete cleanEnv.XAI_API_KEY;
  const ipcResult = spawnCargo([
    "test", "--locked", "--manifest-path", manifest, "--lib", "ipc::tests::",
  ], { encoding: "utf8", env: cleanEnv, timeout: 120_000 });
  assert.ifError(ipcResult.error);
  assert.equal(ipcResult.status, 0, ipcResult.stderr || ipcResult.stdout);

  console.log("rust-ai-assistant-ok: consent and scopes, persisted settings and cadence, Agent output, suspension and background work, Timeline receipt, 43-channel loopback IPC");
}

run().catch(error => { console.error(error); process.exitCode = 1; });
