"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");

const root = path.resolve(__dirname, "..");
const read = (rel) => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r\n/g, "\n");

function checkStaticInvariants() {
  const writerSrc = read("rust/storage-core/src/writer.rs");
  assert.ok(
    writerSrc.includes("TransactionBehavior::Immediate"),
    "rust/storage-core/src/writer.rs must use TransactionBehavior::Immediate",
  );
  assert.doesNotMatch(
    writerSrc,
    /\bconn\.transaction\(\)/,
    "rust/storage-core/src/writer.rs must not use default DEFERRED conn.transaction()",
  );

  const actionsSrc = read("rust/mailbox-state/src/actions.rs");
  assert.doesNotMatch(
    actionsSrc,
    /\bconn\.transaction\(\)|\bBEGIN\s+DEFERRED\b/i,
    "rust/mailbox-state/src/actions.rs must not use DEFERRED write transactions",
  );
  for (const token of [
    "LOCAL_UNDO_GRACE_MS",
    "settleNotBeforeMs",
    "try_restore_message_row_replace",
    "localFastPath",
    "move_provider",
    "destination_provider_id",
    "list_due_pending_action_ids_for_account_with_engine",
    "next_pending_action_due_ms_with_engine",
  ]) {
    assert.ok(
      actionsSrc.includes(token),
      `rust/mailbox-state/src/actions.rs missing required P3-W1-B symbol: ${token}`,
    );
  }
}

function runCargoTests(manifestRel, filter) {
  const args = ["test", "--locked", "--manifest-path", manifestRel, filter];
  const res = spawnCargo(args, { cwd: root, stdio: "inherit" });
  assert.ifError(res.error);
  assert.equal(res.status, 0, `cargo ${args.join(" ")} failed with status ${res.status}`);
}

function main() {
  checkStaticInvariants();
  runCargoTests(
    "rust/storage-core/Cargo.toml",
    "writer::tests::write_with_mutations_uses_immediate_transaction_behavior",
  );
  runCargoTests("rust/mailbox-state/Cargo.toml", "p3_w1b_");
  console.log("P3-W1-B optimistic queue core invariants and tests passed.");
}

if (require.main === module) {
  main();
}
