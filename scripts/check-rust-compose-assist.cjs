"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("compose-assist.json.gz");

const root = path.join(__dirname, "..");

async function main() {
  const manifest = path.join(root, "rust/compose-assist/Cargo.toml");
  const args = ["run", "--locked", "--quiet", "--manifest-path", manifest, "--example", "parity"];
  const options = { input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 16 * 1024 * 1024, timeout: 120_000 };
  let rust = spawnSync(process.env.CARGO || "cargo", [...args, "--offline"], options);
  if (/using offline mode|attempting to make an HTTP request, but --offline/.test(rust.stderr ?? "")) {
    rust = spawnSync(process.env.CARGO || "cargo", args, options);
  }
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
