"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("timeline-ai.json.gz");

async function main() {
  const manifest = path.join(__dirname, "../rust/timeline-ai-core/Cargo.toml");
  const run = spawnSync(process.env.CARGO || "cargo", ["run", "--quiet", "--locked", "--offline",
    "--manifest-path", manifest, "--example", "parity"], {
    input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 2 * 1024 * 1024, timeout: 120_000,
  });
  if (run.error) throw run.error;
  assert.equal(run.status, 0, run.stderr);
  const outputs = JSON.parse(run.stdout);
  assert.equal(outputs.length, expected.length);
  for (let index = 0; index < outputs.length; index++) {
    assert.deepEqual(outputs[index], expected[index], `${requests[index].op} fixture ${index + 1}`);
  }
  const unit = spawnSync(process.env.CARGO || "cargo", ["test", "--locked", "--offline",
    "--manifest-path", manifest, "ipc::tests"], {
    encoding: "utf8", timeout: 120_000,
  });
  if (unit.error) throw unit.error;
  assert.equal(unit.status, 0, unit.stderr || unit.stdout);
  console.log(`Rust timeline and AI preprocessing matched ${outputs.length} golden fixtures and verified 11 timeline:* IPC channels.`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
