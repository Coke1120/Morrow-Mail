"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");

const root = path.resolve(__dirname, "..");
const read = (rel) => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r\n/g, "\n");

function checkStaticInvariants() {
  const libSrc = read("rust/fs-guard/src/lib.rs");
  assert.match(libSrc, /^#!\[forbid\(unsafe_code\)\]/m, "rust/fs-guard/src/lib.rs must forbid unsafe_code");

  const fsOpsSrc = read("rust/fs-guard/src/fs_ops.rs");
  for (const token of [
    "OFlags::NOFOLLOW",
    "OFlags::NONBLOCK",
    "OFlags::CLOEXEC",
    "FILE_FLAG_OPEN_REPARSE_POINT",
    "number_of_links()",
    "set_len(0)",
    "getrandom::getrandom",
    "sync_all()",
    "TempFileGuard",
  ]) {
    assert.ok(fsOpsSrc.includes(token), `rust/fs-guard/src/fs_ops.rs missing required invariant: ${token}`);
  }

  const pathSrc = read("rust/fs-guard/src/path.rs");
  for (const token of ["strip_windows_verbatim_str", "is_unc_or_network_path", "eq_ignore_ascii_case"]) {
    assert.ok(pathSrc.includes(token), `rust/fs-guard/src/path.rs missing required helper: ${token}`);
  }

  const sqliteSrc = read("rust/fs-guard/src/sqlite.rs");
  for (const token of [
    "SQLITE_OPEN_NOFOLLOW",
    "SQLITE_OPEN_NO_MUTEX",
    "SQLITE_DBCONFIG_DEFENSIVE",
    "trusted_schema",
    "temp_store",
    "busy_timeout",
  ]) {
    assert.ok(sqliteSrc.includes(token), `rust/fs-guard/src/sqlite.rs missing required invariant: ${token}`);
  }
}

function main() {
  checkStaticInvariants();

  for (const args of [
    ["test", "--locked", "--manifest-path", "rust/fs-guard/Cargo.toml"],
    ["test", "--locked", "--all-features", "--manifest-path", "rust/fs-guard/Cargo.toml"],
  ]) {
    const res = spawnCargo(args, { cwd: root, stdio: "inherit" });
    assert.ifError(res.error);
    assert.equal(res.status, 0, `cargo ${args.join(" ")} failed with status ${res.status}`);
  }

  console.log("Rust fs-guard invariants and unit tests passed (default and --all-features).");
}

if (require.main === module) {
  main();
}
