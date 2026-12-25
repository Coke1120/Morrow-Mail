#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const ROOT = path.resolve(__dirname, "..");

function readNormalized(relPath) {
  return fs
    .readFileSync(path.join(ROOT, relPath), "utf8")
    .replace(/\r\n/g, "\n");
}

function runCargoTest(manifestRel, filter) {
  const env = {
    ...process.env,
    CARGO_INCREMENTAL: process.env.CARGO_INCREMENTAL || "0",
  };
  const args = [
    "test",
    "--locked",
    "--manifest-path",
    path.join(ROOT, manifestRel),
    filter,
    "--",
    "--nocapture",
  ];
  const out = execFileSync("cargo", args, {
    cwd: ROOT,
    env,
    encoding: "utf8",
    timeout: 60_000,
    maxBuffer: 4 * 1024 * 1024,
  });
  assert.match(
    out,
    /test result: ok\.\s+[1-9]\d*\s+passed;\s+0\s+failed/,
    `Expected passing tests for ${manifestRel} (${filter}), got:\n${out.slice(-800)}`
  );
  return out;
}

// 1. Structural & safety invariant checks (normalized for CRLF/LF).
const modRs = readNormalized("rust/desktop-runtime/src/live_core/mod.rs");
const handlersRs = readNormalized("rust/desktop-runtime/src/live_core/handlers.rs");
const dbRs = readNormalized("rust/desktop-runtime/src/live_core/db.rs");
const macLiveRs = readNormalized("rust/desktop-macos/src/live.rs");
const winLiveRs = readNormalized("rust/desktop-windows/src/live.rs");

assert.ok(
  modRs.includes("JournalPolicy::LiveDeleteFallback") &&
    !modRs.includes("JournalPolicy::LiveWal"),
  "LiveCore must preserve JournalPolicy::LiveDeleteFallback (no LiveWal switch)"
);
assert.ok(
  modRs.includes("pub fn cancel_window(&self, key: WindowKey)"),
  "LiveCore::cancel_window(WindowKey) must be exposed"
);
assert.ok(
  handlersRs.includes("strip_and_parse_cancel_meta") &&
    handlersRs.includes("MAX_CANCEL_SURFACE_LEN: usize = 32") &&
    handlersRs.includes("MAX_CANCEL_REQUEST_ID_LEN: usize = 64") &&
    handlersRs.includes("cancel_surface_before_epoch") &&
    handlersRs.includes("includeInterruptMeta"),
  "handlers.rs must strip bounded cancel metadata at ingress and support search includeInterruptMeta"
);
assert.ok(
  dbRs.includes("find_next_unread_after_offset: Option<u32>") &&
    dbRs.includes("nextUnreadFound") &&
    dbRs.includes("nextUnreadId"),
  "db.rs ListQuery must support 1-RTT findNextUnreadAfterOffset"
);
assert.ok(
  macLiveRs.includes("self.core.cancel_window(") &&
    winLiveRs.includes("self.core.cancel_window("),
  "Both desktop-macos and desktop-windows must invoke LiveCore::cancel_window on secondary window close"
);

// 2. Real Rust execution: epoch 2 cancels epoch 1, cancel_window isolation,
//    search includeInterruptMeta, and 25k-row 1-RTT unread lookup.
runCargoTest("rust/desktop-runtime/Cargo.toml", "p2_w4a_");
runCargoTest("rust/desktop-macos/Cargo.toml", "p2_w4a_");
runCargoTest("rust/desktop-windows/Cargo.toml", "p2_w4a_");

console.log(
  "OK: P2-W4-A host CancelTree ingress, cancel_window isolation, search includeInterruptMeta, and 25k-row 1-RTT unread jump verified."
);
