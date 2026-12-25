#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");

const ROOT = path.resolve(__dirname, "..");
const readNormalized = (rel) =>
  fs.readFileSync(path.join(ROOT, rel), "utf8").replace(/\r\n/g, "\n");

function checkStaticInvariants() {
  const modRs = readNormalized("rust/desktop-runtime/src/live_core/mod.rs");
  const handlersRs = readNormalized("rust/desktop-runtime/src/live_core/handlers.rs");
  const deltaRs = readNormalized("rust/desktop-runtime/src/live_core/delta_push.rs");
  const recipientRs = readNormalized("rust/desktop-runtime/src/live_core/recipient_index.rs");

  // 1. Strictly preserve JournalPolicy::LiveDeleteFallback (no LiveWal switch).
  assert.ok(
    modRs.includes("JournalPolicy::LiveDeleteFallback") &&
      !modRs.includes("JournalPolicy::LiveWal"),
    "LiveCore must preserve JournalPolicy::LiveDeleteFallback (no LiveWal switch)"
  );

  // 2. DomainMutationSink + RecipientIndex::on_domain_mutation wiring.
  assert.ok(
    recipientRs.includes("fn on_domain_mutation(&mut self, mutation: &DomainMutation)"),
    "recipient_index.rs must implement on_domain_mutation"
  );
  assert.ok(
    modRs.includes("build_domain_mutation_sink") &&
      modRs.includes("idx.on_domain_mutation(&mutation)") &&
      modRs.includes("DomainMutation::DraftChanged") &&
      modRs.includes("DomainMutation::FoldersChanged"),
    "mod.rs must wire journal-agnostic DomainMutationSink with RecipientIndex, DraftChanged, and FoldersChanged"
  );

  // 3. Track A 60ms UiDeltaCoalescer invariants (zero unsafe, head-only, 0 new IPC channels).
  assert.doesNotMatch(deltaRs, /\bunsafe\b/, "delta_push.rs must contain zero unsafe code");
  for (const token of [
    "pub const DELTA_COALESCE_WINDOW_MS: u64 = 60",
    "pub const DELTA_MAX_UPSERTED: usize = 64",
    "pub const DELTA_MAX_FLAGS: usize = 256",
    "pub const DELTA_MAX_REMOVED: usize = 256",
    "pub struct UiDeltaCoalescer",
    "ReadLane::Pooled",
    '"mail:emailsUpdated"',
    '"invalidate"',
    '"patch"',
  ]) {
    assert.ok(
      deltaRs.includes(token),
      `delta_push.rs missing required Track A symbol/constant: ${token}`
    );
  }
  const deltaCodeOnly = deltaRs.replace(/\/\/[^\n]*/g, "");
  assert.doesNotMatch(
    deltaCodeOnly,
    /\bhtml_body\b|\btext_body\b|\braw_headers\b/,
    "delta_push.rs must stay strictly head-only and never query overflow body columns"
  );

  // 4. Track B 4s Undo grace window + QoSLane::BackgroundSync + reconnect wake.
  for (const token of [
    "list_due_pending_action_ids_for_account_with_engine",
    "next_pending_action_due_ms_with_engine",
    "LOCAL_UNDO_GRACE_MS",
    "try_acquire_lane(QoSLane::BackgroundSync)",
    "core.notify_action_wake()",
  ]) {
    assert.ok(
      handlersRs.includes(token),
      `handlers.rs missing required Track B symbol: ${token}`
    );
  }

  // 5. Track C neighbor cold <=4 priority slot + Window::Main boundary.
  assert.ok(
    modRs.includes("MAX_NEIGHBOR_PREFETCH_SLOTS: usize = 4") &&
      modRs.includes("priority_body_fill_ids") &&
      modRs.includes("fn enqueue_neighbor_body_prefetch"),
    "mod.rs must expose bounded 4-slot neighbor prefetch queue"
  );
  assert.ok(
    handlersRs.includes("extract_neighbor_email_ids") &&
      handlersRs.includes("window == Window::Main") &&
      handlersRs.includes("window_key.window() == Window::Main"),
    "handlers.rs must enforce Window::Main boundary on neighborEmailIds ingress"
  );
}

function checkJsContractSymmetry() {
  const { createMailListEngine } = require(path.join(
    ROOT,
    "renderer/mail-list-engine.js"
  ));
  const engine = createMailListEngine();
  const emails = [
    {
      id: "m1",
      accountId: "acct-1",
      folderId: "INBOX",
      subject: "Hello",
      from: "Alice <alice@example.com>",
      date: "2026-12-25T00:00:00.000Z",
      unread: true,
      isRead: false,
      isStarred: false,
    },
  ];
  const state = { emails, listTotal: 1, folderId: "INBOX", accountId: "acct-1" };

  // Mirror exact envelope emitted by delta_push.rs broadcast_flushed_delta.
  const patchEnvelope = {
    accountId: "acct-1",
    delta: {
      v: 1,
      seq: 1,
      kind: "patch",
      accountId: "acct-1",
      actionGen: 0,
      upserted: [],
      flags: [
        {
          id: "m1",
          accountId: "acct-1",
          folderId: "INBOX",
          unread: false,
          isRead: true,
          isStarred: true,
          actionGen: 0,
        },
      ],
      removedIds: [],
      folderCounts: { INBOX: { total: 1, unread: 0 } },
    },
  };
  const r1 = engine.applyPushDelta(patchEnvelope, { state, emails });
  assert.equal(r1.applied, true);
  assert.equal(r1.patchedCount, 1);
  assert.equal(emails[0].unread, false);
  assert.equal(emails[0].isStarred, true);

  const invEnvelope = {
    accountId: "acct-1",
    delta: {
      v: 1,
      seq: 2,
      kind: "invalidate",
      accountId: "acct-1",
      folderCounts: { INBOX: { total: 1, unread: 0 } },
    },
  };
  const r2 = engine.applyPushDelta(invEnvelope, { state, emails });
  assert.equal(r2.applied, false);
  assert.equal(r2.action, "invalidate");
  assert.equal(r2.reason, "server_invalidate");
}

function runCargoTests() {
  const args = [
    "test",
    "--locked",
    "--manifest-path",
    "rust/desktop-runtime/Cargo.toml",
    "--lib",
    "p3_w2a_1_",
    "--",
    "--nocapture",
  ];
  const res = spawnCargo(args, { cwd: ROOT, stdio: "inherit" });
  assert.ifError(res.error);
  assert.equal(res.status, 0, `cargo ${args.join(" ")} failed with status ${res.status}`);
}

function main() {
  checkStaticInvariants();
  checkJsContractSymmetry();
  runCargoTests();
  console.log(
    "OK: P3-W2A-1 host 60ms delta push, 4s Undo grace/QoS, and 4-slot neighbor BODY.PEEK verified."
  );
}

if (require.main === module) {
  main();
}
