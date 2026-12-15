"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const baselineDigests = require("./fixtures/rust-parity/baseline-digests.json");
const { requests, expected } = loadParityFixture("timeline-ai.json.gz");

async function main() {
  const manifest = path.join(__dirname, "../rust/timeline-ai-core/Cargo.toml");
  const run = spawnCargo(["run", "--quiet", "--locked",
    "--manifest-path", manifest, "--example", "parity"], {
    input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 2 * 1024 * 1024, timeout: 300_000,
  });
  if (run.error) {
    if (run.stderr) console.error(run.stderr);
    throw run.error;
  }
  assert.equal(run.status, 0, run.stderr);
  const outputs = JSON.parse(run.stdout);
  assert.equal(outputs.length, expected.length);
  for (let index = 0; index < outputs.length; index++) {
    assert.deepEqual(outputs[index], expected[index], `${requests[index].op} fixture ${index + 1}`);
  }
  const unit = spawnCargo(["test", "--locked",
    "--manifest-path", manifest, "--lib"], {
    encoding: "utf8", timeout: 300_000,
  });
  if (unit.error) {
    if (unit.stderr) console.error(unit.stderr);
    throw unit.error;
  }
  assert.equal(unit.status, 0, [unit.stdout, unit.stderr].filter(Boolean).join("\n"));
  const timelineSmokeInput = JSON.stringify(
    Array.from({ length: 2 }, () => ({ op: "split", text: "字 🌱 synthetic \\ \"\n".repeat(4), limit: 512 })),
  );
  const timelineSmoke = spawnCargo(["run", "--quiet", "--locked",
    "--manifest-path", manifest, "--example", "parity"], {
    input: timelineSmokeInput, encoding: null, maxBuffer: 2 * 1024 * 1024, timeout: 60_000,
  });
  if (timelineSmoke.error) throw timelineSmoke.error;
  assert.equal(timelineSmoke.status, 0, timelineSmoke.stderr?.toString());
  const timelineDigest = createHash("sha256").update(timelineSmoke.stdout).digest("hex");
  assert.equal(
    timelineDigest,
    baselineDigests.smoke.timeline,
    "timeline smoke output differs from baseline-digests.json smoke.timeline",
  );
  console.log(`Rust timeline and AI preprocessing matched ${outputs.length} golden fixtures and verified 11 timeline:* IPC channels.`);
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
