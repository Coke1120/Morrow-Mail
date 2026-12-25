"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { readFileSync } = require("node:fs");
const path = require("node:path");

const root = path.join(__dirname, "..");
const read = (rel) => readFileSync(path.join(root, rel), "utf8").replace(/\r\n/g, "\n");

function verifyContracts() {
  const readerJs = read("renderer/reader-controller.js");
  const dbRs = read("rust/desktop-runtime/src/live_core/db.rs");
  const ftsRs = read("rust/sqlite-fts/src/lib.rs");

  // 1. Symmetric prefetch constants between renderer/reader-controller.js and live_core/db.rs.
  assert.match(readerJs, /const\s+PREFETCH_BATCH_LIMIT\s*=\s*4\s*;/);
  assert.match(readerJs, /const\s+PREFETCH_MAX_BYTES_PER_ITEM\s*=\s*512\s*\*\s*1024\s*;/);
  assert.match(dbRs, /READ_CACHED_BODY_BATCH_MAX_ITEMS:\s*usize\s*=\s*4\s*;/);
  assert.match(dbRs, /READ_CACHED_BODY_MAX_BYTES_PER_ITEM:\s*usize\s*=\s*512\s*\*\s*1024\s*;/);
  assert.match(dbRs, /"oversizeSkipped"\s*:\s*true/);
  assert.match(dbRs, /ReadLane::Pooled/);
  assert.match(dbRs, /handle_read_cached_body_with_engine/);

  // 2. sqlite-fts cancellation stride (256), Top-K early termination, and #![forbid(unsafe_code)].
  assert.match(ftsRs, /^#!\[forbid\(unsafe_code\)\]/m);
  assert.match(ftsRs, /pub\s+const\s+CANCEL_CHECK_STRIDE:\s*usize\s*=\s*256\s*;/);
  assert.match(ftsRs, /pub\s+fn\s+scan_postings_top_k\b/);
  assert.match(ftsRs, /pub\s+fn\s+build_query_cancellable\b/);
}

async function verifyRendererHostPayloadSymmetry() {
  const readerController = require("../renderer/reader-controller");
  const fakeClock = {
    timers: new Map(),
    nextId: 1,
    setTimeout(fn) {
      const id = this.nextId++;
      this.timers.set(id, fn);
      return id;
    },
    clearTimeout(id) {
      this.timers.delete(id);
    },
    flush() {
      for (const [id, fn] of Array.from(this.timers)) {
        this.timers.delete(id);
        fn();
      }
    },
  };

  let requestedIds = null;
  const prefetcher = readerController.createNeighborPrefetcher({
    windowRole: "main",
    setTimeout: fakeClock.setTimeout.bind(fakeClock),
    clearTimeout: fakeClock.clearTimeout.bind(fakeClock),
    fetchCachedBodies: async ({ accountId, emailIds }) => {
      requestedIds = emailIds.slice();
      // Exact wire shape emitted by rust/desktop-runtime/src/live_core/db.rs
      return {
        accountId,
        batchLimit: 4,
        maxBytesPerItem: 512 * 1024,
        truncated: false,
        bodies: [
          {
            id: emailIds[0],
            accountId,
            textBody: "prefetched neighbor body",
            byteLength: 24,
            oversizeSkipped: false,
          },
          {
            id: emailIds[1],
            accountId,
            oversizeSkipped: true,
            byteLength: 512 * 1024 + 128,
            pageCacheWarmed: true,
          },
        ],
      };
    },
  });

  const emails = [
    { id: "m-0", accountId: "acct-1", folderId: "INBOX", bodyComplete: true },
    { id: "m-1", accountId: "acct-1", folderId: "INBOX", bodyComplete: true },
    { id: "m-2", accountId: "acct-1", folderId: "INBOX", bodyComplete: true },
  ];

  const scheduled = prefetcher.schedule({
    emails,
    currentIndex: 0,
    direction: "down",
    accountId: "acct-1",
    folderId: "INBOX",
  });
  assert.equal(scheduled.scheduled, true);
  fakeClock.flush();
  await Promise.resolve();
  await Promise.resolve();

  assert.deepEqual(requestedIds, ["m-1", "m-2"]);
  assert.equal(prefetcher.getCached("acct-1", "m-1")?.textBody, "prefetched neighbor body");
  assert.equal(prefetcher.hasCached("acct-1", "m-2"), false, "oversizeSkipped item must not enter JS LRU");
  assert.equal(prefetcher.stats().oversizeSkipped, 1);
}

function runRustTests() {
  const env = { ...process.env, CARGO_INCREMENTAL: "0" };
  execFileSync(
    "cargo",
    ["test", "--locked", "--manifest-path", "rust/sqlite-fts/Cargo.toml", "p3_w2a_2"],
    { cwd: root, env, stdio: "inherit" },
  );
  execFileSync(
    "cargo",
    ["test", "--locked", "--manifest-path", "rust/desktop-runtime/Cargo.toml", "--lib", "p3_w2a_2"],
    { cwd: root, env, stdio: "inherit" },
  );
}

async function main() {
  verifyContracts();
  await verifyRendererHostPayloadSymmetry();
  runRustTests();
  console.log("P3-W2A-2 checks passed: Pooled batch readCachedBody + sqlite-fts cancel/Top-K early termination.");
}

main().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
