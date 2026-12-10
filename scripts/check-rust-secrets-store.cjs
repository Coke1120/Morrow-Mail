"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const golden = require("./fixtures/rust-parity/secrets-store.json");

const repo = path.join(__dirname, "..");
const sentinel = "synthetic-vault-value";

function redactOutput(text) {
  return String(text ?? "")
    .replaceAll(sentinel, "[redacted]")
    .replaceAll("synthetic-sec02", "[redacted]");
}

function assertChildSuccess(label, result) {
  if (result.error || result.status !== 0) {
    if (result.error) console.error(`[${label}] error: ${redactOutput(result.error.message)}`);
    if (result.stdout) console.error(`[${label}] stdout:\n${redactOutput(result.stdout)}`);
    if (result.stderr) console.error(`[${label}] stderr:\n${redactOutput(result.stderr)}`);
    assert.ifError(result.error);
    assert.equal(result.status, 0, label);
  }
}

async function main() {
  const fixture = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path",
    path.join(repo, "rust/secrets-store/Cargo.toml"), "--example", "contract"], { encoding: "utf8" });
  if (fixture.stdout?.includes(sentinel) || fixture.stderr?.includes(sentinel)) {
    throw new Error("Rust process emitted fixture secret");
  }
  assertChildSuccess("Rust contract fixture exited unsuccessfully", fixture);
  const rust = JSON.parse(fixture.stdout);

  assert.equal(rust.invalidKey, golden.invalidKey);
  assert.deepEqual(rust.filenames, golden.filenames, "DPAPI ASCII mapping and non-ASCII host delegation");
  if (process.platform === "win32") {
    const ids = ["", "fixture:calendar", "a/b'", "a/b'😀", "İ"];
    const targetOf = id => `morrow-mail:${String(id).replace(/'/g, "''")}`.replace(/'/g, "''");
    const expressions = ids.map(id => `('${targetOf(id)}' -replace '[^A-Za-z0-9._-]','_')`);
    const script = [
      "$ErrorActionPreference = 'Stop'",
      "[Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::GetCultureInfo('en-US')",
      "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)",
      ...expressions.map(expression => `[Console]::WriteLine(${expression})`),
    ].join("\n");
    const actual = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-EncodedCommand",
      Buffer.from(script, "utf16le").toString("base64")], { encoding: "utf8", timeout: 30000 });
    assertChildSuccess("Windows PowerShell filename check", actual);
    assert.deepEqual(actual.stdout.replace(/^\uFEFF/, "").trimEnd().split(/\r?\n/),
      [...rust.filenames.slice(0, 3), "morrow-mail_a_b____", "morrow-mail_İ"], "Windows PowerShell filename check");
  }

  assert.deepEqual(rust.services, golden.services);
  assert.deepEqual(rust.memory, golden.memory);
  assert.deepEqual(rust.reads, golden.reads, "Storage read outcomes");
  assert.deepEqual(rust.access, golden.access, "OAuth access decisions");
  assert.deepEqual(rust.failures, golden.failures, "OAuth failure classification");

  // Verify SEC-02 collision-free DPAPI naming and native FFI adapter invariants.
  assert.equal(rust.dpapiFilenames.length, 7);
  assert.equal(new Set(rust.dpapiFilenames).size, rust.dpapiFilenames.length, "Collision-free DPAPI filenames");
  for (const name of rust.dpapiFilenames) {
    assert.match(name, /^v2-[0-9a-f]{64}\.dpapi$/, "Collision-free DPAPI filename format");
  }

  const libSrc = readFileSync(path.join(repo, "rust/secrets-store/src/lib.rs"), "utf8");
  const ffiSrc = readFileSync(path.join(repo, "rust/secrets-store/src/os_ffi.rs"), "utf8");
  const vaultSrc = readFileSync(path.join(repo, "rust/secrets-store/src/vault.rs"), "utf8");
  assert.match(vaultSrc, /^#!\[forbid\(unsafe_code\)\]/m, "vault.rs must enforce #![forbid(unsafe_code)]");
  for (const src of [libSrc, ffiSrc, vaultSrc]) {
    assert.doesNotMatch(src, /\bCommand\s*::\s*new\b/, "Native secrets-store must not spawn CLI processes");
    assert.doesNotMatch(
      src,
      /(?:["']security["']|["']powershell(?:\.exe)?["']|["']PowerShell(?:\.exe)?["']|\b(?:add-generic-password|find-generic-password|delete-generic-password)\b)/,
      "Native secrets-store must not pass secrets via CLI",
    );
  }
  for (const required of [
    "SecItemAdd", "SecItemCopyMatching", "SecItemUpdate", "SecItemDelete",
    "kSecReturnAttributes", "kSecMatchLimitAll",
    "CryptProtectData", "CryptUnprotectData", "CRYPTPROTECT_UI_FORBIDDEN", "LocalFree", "Zeroizing",
  ]) {
    assert.ok(ffiSrc.includes(required), `Missing native OS FFI symbol/guard: ${required}`);
  }

  const unit = spawnSync("cargo", [
    "test", "--locked", "--manifest-path", path.join(repo, "rust/secrets-store/Cargo.toml"),
  ], {
    encoding: "utf8",
    env: { ...process.env, MORROW_MAIL_SECRETS: "memory" },
  });
  if (unit.stdout?.includes("synthetic-sec02") || unit.stderr?.includes("synthetic-sec02")) {
    throw new Error("Rust test process emitted synthetic secret");
  }
  assertChildSuccess("Rust secrets-store unit and native OS tests", unit);

  console.log("rust-secrets-store-ok: namespace, records, storage reads, OAuth expiry and failures, redaction, native OS adapters");
}

main().catch(error => {
  const msg = redactOutput(error?.message || error);
  const phase = ["Storage read outcomes", "OAuth access decisions", "OAuth failure classification",
    "Rust contract fixture exited unsuccessfully", "DPAPI ASCII mapping and non-ASCII host delegation",
    "Windows PowerShell filename check", "Collision-free DPAPI filenames",
    "Rust secrets-store unit and native OS tests"].find(label => msg.includes(label));
  console.error("rust-secrets-store: parity check failed" + (phase ? " (" + phase + ")" : ""));
  if (msg) console.error(msg);
  process.exitCode = 1;
});
