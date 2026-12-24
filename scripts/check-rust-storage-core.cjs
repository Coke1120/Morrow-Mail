"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");

const root = path.resolve(__dirname, "..");
const read = (rel) => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r\n/g, "\n");

function checkStaticInvariants() {
  const libSrc = read("rust/storage-core/src/lib.rs");
  assert.match(libSrc, /^#!\[forbid\(unsafe_code\)\]/m, "rust/storage-core/src/lib.rs must forbid unsafe_code");

  const policySrc = read("rust/storage-core/src/policy.rs");
  for (const token of [
    "is_unc_or_network_path",
    "LiveWal",
    "LiveDeleteFallback",
    "StrictDelete",
    "wal_autocheckpoint",
    "journal_size_limit",
    "wal_checkpoint(PASSIVE)",
    "wal_checkpoint(TRUNCATE)",
  ]) {
    assert.ok(policySrc.includes(token), `rust/storage-core/src/policy.rs missing required invariant: ${token}`);
  }

  const writerSrc = read("rust/storage-core/src/writer.rs");
  for (const token of [
    "morrow-sql-writer",
    "WritePriority",
    "Foreground",
    "Background",
    "tx.commit()",
    "hub.emit_all",
    "settle_wal_to_delete",
  ]) {
    assert.ok(writerSrc.includes(token), `rust/storage-core/src/writer.rs missing required invariant: ${token}`);
  }

  const readerSrc = read("rust/storage-core/src/reader.rs");
  for (const token of [
    "ReadLane",
    "get_interrupt_handle",
    "on_cancel",
    "close_all",
    "open_sqlite_guarded",
  ]) {
    assert.ok(readerSrc.includes(token), `rust/storage-core/src/reader.rs missing required invariant: ${token}`);
  }

  const gitignoreSrc = read("rust/storage-core/.gitignore");
  assert.match(gitignoreSrc, /^\/target\/$/m, "rust/storage-core/.gitignore must ignore /target/");
}

function main() {
  checkStaticInvariants();

  const args = ["test", "--locked", "--manifest-path", "rust/storage-core/Cargo.toml"];
  const res = spawnCargo(args, { cwd: root, stdio: "inherit" });
  assert.ifError(res.error);
  assert.equal(res.status, 0, `cargo ${args.join(" ")} failed with status ${res.status}`);

  console.log("Rust storage-core invariants and unit tests passed.");
}

if (require.main === module) {
  main();
}
