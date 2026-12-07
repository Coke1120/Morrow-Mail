"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("mailbox-state.json.gz");

async function main() {
  const manifest = path.join(__dirname, "../rust/mailbox-state/Cargo.toml");
  const run = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "parity"], {
    input: JSON.stringify(requests), encoding: "utf8",
  });
  if (run.error) throw new Error(run.stderr || run.error.message, { cause: run.error });
  assert.equal(run.status, 0, run.stderr);
  const results = JSON.parse(run.stdout);
  assert.equal(results.length, expected.length);
  for (const [i, exp] of expected.entries()) {
    assert.deepEqual(results[i], exp, `mailbox-state case ${i + 1} (${requests[i].op})`);
  }
  const unit = spawnCargo(["test", "--locked", "--manifest-path", manifest, "--lib", "ipc::tests"], {
    encoding: "utf8",
  });
  if (unit.error) throw new Error(unit.stderr || unit.error.message, { cause: unit.error });
  assert.equal(unit.status, 0, unit.stderr || unit.stdout);
  console.log(`Rust mailbox-state matches golden parity fixtures for ${requests.length} scenarios.`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
