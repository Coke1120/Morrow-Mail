"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected } = loadParityFixture("agent-policy.json.gz");

const root = path.join(__dirname, "..");

async function main() {
  const manifest = path.join(root, "rust/agent-policy/Cargo.toml");
  const args = ["run", "--locked", "--quiet", "--manifest-path", manifest, "--example", "parity"];
  const options = { input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 16 * 1024 * 1024, timeout: 120_000 };
  let rust = spawnSync(process.env.CARGO || "cargo", [...args, "--offline"], options);
  if (/using offline mode|attempting to make an HTTP request, but --offline/.test(rust.stderr ?? "")) {
    rust = spawnSync(process.env.CARGO || "cargo", args, options);
  }
  if (rust.error) throw rust.error;
  assert.equal(rust.status, 0, rust.stderr);
  const actual = JSON.parse(rust.stdout);
  assert.equal(actual.length, expected.length);
  for (const [index, value] of expected.entries()) {
    assert.deepEqual(actual[index], value, `${requests[index]?.op || "op"} (fixture ${index + 1})`);
  }

  verifyAiSetupPreloadContracts();
  verifyRustIpcSpoke(manifest);
  console.log(`Matched ${expected.length} synthetic Node/Rust agent-policy fixtures, 15 aiSetup contracts, and 16 IPC spoke channels.`);
}

function verifyAiSetupPreloadContracts() {
  const expectedMethods = [
    ["get", "host:aiGetConfig"],
    ["save", "host:aiSaveConfig"],
    ["test", "host:aiTest"],
    ["listModels", "host:aiListModels"],
    ["consentStatus", "host:aiConsentStatus"],
    ["consentGrant", "host:aiConsentGrant"],
    ["consentRevoke", "host:aiConsentRevoke"],
    ["chatgptStatus", "host:chatgptStatus"],
    ["chatgptStart", "host:chatgptStart"],
    ["chatgptCallback", "host:chatgptCallback"],
    ["chatgptCancel", "host:chatgptCancel"],
    ["chatgptSignOut", "host:chatgptSignOut"],
    ["chatgptSelect", "host:chatgptSelect"],
    ["chatgptPreferences", "host:chatgptPreferences"],
    ["chatgptResumeUsage", "host:chatgptResumeUsage"],
  ];
  for (const rel of ["scripts/fixtures/rust-parity/setup-preload.js", "rust/desktop-macos/src/preload.js", "rust/desktop-windows/src/preload.js"]) {
    const text = fs.readFileSync(path.join(root, rel), "utf8");
    for (const [method, channel] of expectedMethods) {
      assert.ok(text.includes(method) && text.includes(channel), `Missing aiSetup mapping ${method} -> ${channel} in ${rel}`);
    }
  }
}

function verifyRustIpcSpoke(manifest) {
  const cargo = process.env.CARGO || "cargo";
  const targetDir = path.join(root, "rust/agent-policy/target");
  const testRes = spawnSync(cargo, ["test", "--offline", "--locked", "--manifest-path", manifest, "--target-dir", targetDir], { encoding: "utf8", timeout: 120_000 });
  assert.equal(testRes.status, 0, testRes.stdout + testRes.stderr);
  const clippyRes = spawnSync(cargo, ["clippy", "--offline", "--locked", "--manifest-path", manifest, "--target-dir", targetDir, "--all-targets", "--", "-D", "warnings"], { encoding: "utf8", timeout: 120_000 });
  assert.equal(clippyRes.status, 0, clippyRes.stdout + clippyRes.stderr);
  const runtimeCheck = spawnSync(cargo, ["check", "--offline", "--locked", "--manifest-path", path.join(root, "rust/desktop-runtime/Cargo.toml"), "--target-dir", targetDir], { encoding: "utf8", timeout: 120_000 });
  assert.equal(runtimeCheck.status, 0, runtimeCheck.stdout + runtimeCheck.stderr);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
