"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { fixture, expected } = require("./fixtures/rust-parity/ai-assistant.json");

async function run() {
  const manifest = path.join(__dirname, "../rust/ai-assistant/Cargo.toml");
  const processResult = spawnCargo(["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "paired_fixture"], {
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
    "test", "--locked", "--manifest-path", manifest, "--lib",
  ], { encoding: "utf8", env: cleanEnv, timeout: 120_000 });
  assert.ifError(ipcResult.error);
  const ipcOutput = [
    ipcResult.stdout ? `--- stdout ---\n${ipcResult.stdout.trimEnd()}` : "",
    ipcResult.stderr ? `--- stderr ---\n${ipcResult.stderr.trimEnd()}` : "",
  ].filter(Boolean).join("\n");
  assert.equal(ipcResult.status, 0, ipcOutput || `cargo test exited with ${ipcResult.status}`);

  for (const requiredTest of [
    "ipc::tests::all_43_channels_consent_block_loopback_and_learning",
    "ipc::tests::w2_4_brain_completion_inbox_filtering_and_agent_draft_target_loopback",
    "mailbox::tests::inbox_messages_respects_well_known_gmail_labels_and_keeps_brain_sent_queries",
  ]) {
    assert.ok(
      ipcResult.stdout.includes(`test ${requiredTest} ... ok`),
      `Expected regression test to pass: ${requiredTest}\n${ipcResult.stdout}`,
    );
  }

  const appJs = fs.readFileSync(path.join(__dirname, "../renderer/app.js"), "utf8");
  assert.match(
    appJs,
    /refreshing:\s*accepted\s*&&\s*!cached\s*&&\s*runningMode\s*!==\s*"rebuild"/,
    "Expected renderer requestBrainJob refreshing condition to clear on cached: true",
  );

  console.log("rust-ai-assistant-ok: consent and scopes, persisted settings and cadence, Agent output, suspension and background work, Timeline receipt, 43-channel loopback IPC, W2-4 Brain completion/Inbox filter/Agent draft target");
}

run().catch(error => { console.error(error); process.exitCode = 1; });
