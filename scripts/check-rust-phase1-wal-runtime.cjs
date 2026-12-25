"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");

const root = path.resolve(__dirname, "..");
const read = (rel) => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r\n/g, "\n");

function checkStaticInvariants() {
  const modSrc = read("rust/desktop-runtime/src/live_core/mod.rs");
  assert.ok(
    modSrc.includes("JournalPolicy::LiveWal"),
    "rust/desktop-runtime/src/live_core/mod.rs must enable JournalPolicy::LiveWal",
  );
  assert.ok(
    !modSrc.includes(".with_policy(JournalPolicy::LiveDeleteFallback)"),
    "rust/desktop-runtime/src/live_core/mod.rs must not hardcode LiveDeleteFallback",
  );
  assert.ok(
    modSrc.includes("on_domain_mutation"),
    "rust/desktop-runtime/src/live_core/mod.rs must wire DomainMutation to RecipientIndex",
  );
  assert.ok(
    modSrc.includes("catch_up_slice_on_core"),
    "rust/desktop-runtime/src/live_core/mod.rs must route FTS catch-up through MailDbEngine",
  );

  const ftsSrc = read("rust/desktop-runtime/src/live_core/fts_sync.rs");
  assert.ok(
    ftsSrc.includes("WritePriority::Background"),
    "rust/desktop-runtime/src/live_core/fts_sync.rs must serialize FTS writes via MailDbEngine",
  );

  const recipientSrc = read("rust/desktop-runtime/src/live_core/recipient_index.rs");
  assert.ok(
    recipientSrc.includes("fn on_domain_mutation"),
    "rust/desktop-runtime/src/live_core/recipient_index.rs must handle post-commit DomainMutation",
  );

  for (const rel of [
    "rust/desktop-macos/src/live.rs",
    "rust/desktop-macos/src/single_instance.rs",
    "rust/desktop-windows/src/live.rs",
    "rust/desktop-windows/src/native_shell.rs",
    "rust/desktop-windows/src/single_instance.rs",
  ]) {
    const src = read(rel);
    assert.match(src, /^#!\[forbid\(unsafe_code\)\]/m, `${rel} must forbid unsafe_code`);
    assert.ok(
      src.includes("morrow_fs_guard::"),
      `${rel} must consolidate filesystem guards onto morrow_fs_guard`,
    );
  }
}

function runCargoTests(manifestPath, filter) {
  const args = [
    "test",
    "--locked",
    "--manifest-path",
    manifestPath,
    filter,
    "--",
    "--nocapture",
  ];
  const res = spawnCargo(args, {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
    timeout: 300_000,
  });
  assert.ifError(res.error);
  const combined = `${res.stdout || ""}\n${res.stderr || ""}`.replace(/\r?\n/g, "\n");
  assert.equal(res.status, 0, `cargo ${args.join(" ")} failed:\n${combined.slice(-2000)}`);
  assert.match(
    combined,
    /test result: ok\.\s+[1-9]\d*\s+passed;\s+0\s+failed;/,
    `Expected passing tests for ${filter}:\n${combined.slice(-1000)}`,
  );
}

function main() {
  checkStaticInvariants();
  runCargoTests("rust/storage-core/Cargo.toml", "tests::");
  runCargoTests("rust/desktop-runtime/Cargo.toml", "p1_w5_a_");
  console.log(
    "Rust Phase 1 WAL runtime gate passed (LiveWal, post-commit FTS/RecipientIndex, 500-msg zero SQLITE_BUSY concurrency, crash recovery, clean DELETE [1, 1] settlement).",
  );
}

if (require.main === module) {
  main();
}
