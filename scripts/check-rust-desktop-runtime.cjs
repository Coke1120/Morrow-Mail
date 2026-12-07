"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("desktop-runtime.json.gz");

const root = path.join(__dirname, "..");
const crate = path.join(root, "rust", "desktop-runtime");

async function main() {
  const target = path.join(crate, "target");
  fs.mkdirSync(target, { recursive: true });
  const dir = fs.mkdtempSync(path.join(target, "desktop-parity-"));
  process.env.MORROW_USER_DATA = dir;
  try {
    const result = spawnSync(process.env.CARGO || "cargo", [
      "run", "--locked", "--offline", "--quiet", "--manifest-path", path.join(crate, "Cargo.toml"), "--example", "parity",
    ], { input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 8 * 1024 * 1024, timeout: 90_000 });
    if (result.error) throw result.error;
    assert.equal(result.status, 0, result.stderr);
    const actual = JSON.parse(result.stdout);
    assert.equal(actual.length, expected.length);
    for (let i = 0; i < expected.length; i++) {
      assert.deepEqual(actual[i], expected[i], `desktop-runtime fixture ${i + 1}: ${requests[i].op}`);
    }
    console.log(`desktop-runtime parity passed (${actual.length} fixtures).`);
    const unit = spawnSync(process.env.CARGO || "cargo", [
      "test", "--offline", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"),
    ], { stdio: "inherit", timeout: 120_000 });
    if (unit.error) throw unit.error;
    assert.equal(unit.status, 0, "desktop-runtime unit tests failed");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
