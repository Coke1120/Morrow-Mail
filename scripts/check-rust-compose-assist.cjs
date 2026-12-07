"use strict";

const assert = require("node:assert/strict");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("compose-assist.json.gz");

const root = path.join(__dirname, "..");

async function main() {
  const manifest = path.join(root, "rust/compose-assist/Cargo.toml");
  const args = ["run", "--locked", "--quiet", "--manifest-path", manifest, "--example", "parity"];
  const options = { input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 16 * 1024 * 1024, timeout: 120_000 };
  const rust = spawnCargo(args, options);
  if (rust.error) throw rust.error;
  assert.equal(rust.status, 0, rust.stderr);
  const outputs = JSON.parse(rust.stdout);
  assert.equal(outputs.length, expected.length);
  for (const [index, actual] of outputs.entries()) {
    assert.deepEqual(actual, expected[index], `${requests[index].op} fixture ${index + 1}`);
  }
  console.log(`Matched ${outputs.length} compose-assist golden parity fixtures and draft boundary checks.`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
