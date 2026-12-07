"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("mail-protocol-parse.json.gz");

function main() {
  const manifest = path.join(__dirname, "../rust/mail-protocol-parse/Cargo.toml");
  const rust = spawnCargo(["run", "--quiet", "--locked", "--manifest-path", manifest, "--example", "parity"], {
    input: JSON.stringify(requests),
    encoding: "utf8",
    timeout: 120_000,
  });
  assert.ifError(rust.error);
  assert.equal(rust.status, 0, rust.stderr);
  const actual = JSON.parse(rust.stdout);
  assert.equal(actual.length, expected.length);
  expected.forEach((exp, i) => assert.deepEqual(actual[i], exp, `mail-protocol-parse case ${i + 1} (${requests[i].kind})`));
  const unit = spawnCargo(["test", "--locked", "--manifest-path", manifest, "--lib", "ipc::tests"], {
    encoding: "utf8",
    timeout: 120_000,
  });
  assert.ifError(unit.error);
  assert.equal(unit.status, 0, unit.stderr || unit.stdout);
  console.log(`Mail protocol Rust parity passed (${requests.length} synthetic cases).`);
}

main();
