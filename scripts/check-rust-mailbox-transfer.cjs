"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("mailbox-transfer.json.gz");

function run(command, args, input) {
  const result = spawnSync(command, args, { encoding: "utf8", input, timeout: 90_000, maxBuffer: 8 * 1024 * 1024 });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr || result.stdout);
  return result.stdout;
}

async function main() {
  const manifest = path.resolve(__dirname, "../rust/mailbox-transfer/Cargo.toml");
  const build = run("cargo", ["build", "--locked", "--manifest-path", manifest, "--example", "parity",
    "--message-format=json-render-diagnostics"]);
  const artifact = build.trim().split("\n").map(line => JSON.parse(line))
    .find(row => row.reason === "compiler-artifact" && row.target.name === "parity" && row.executable);
  assert.ok(artifact, "Cargo did not report the parity executable");
  const results = JSON.parse(run(artifact.executable, [], JSON.stringify(requests)));
  assert.equal(results.length, expected.length);
  for (const [index, exp] of expected.entries()) {
    assert.deepEqual(results[index], exp, `Case ${index}: ${JSON.stringify(requests[index]).slice(0, 120)}`);
  }
  const unit = spawnCargo(["test", "--locked", "--manifest-path", manifest, "--lib", "ipc::tests"], { encoding: "utf8", timeout: 90_000 });
  assert.ifError(unit.error);
  assert.equal(unit.status, 0, unit.stderr || unit.stdout);
  const opsUnit = spawnCargo(["test", "--locked", "--manifest-path", manifest, "--lib", "ops::tests"], { encoding: "utf8", timeout: 90_000 });
  assert.ifError(opsUnit.error);
  assert.equal(opsUnit.status, 0, opsUnit.stderr || opsUnit.stdout);
  console.log(`Mailbox transfer parity passed (${requests.length} cases)`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
