// P3-W1-A: mail-list-engine applyPushDelta (seq continuity, O(1) flags patch + optimistic
// guard + Unread/Starred smooth removal, removedIds in-place removal, exact-match home
// date-desc upserted vs complex-view invalidate, >64 overflow / server invalidate) and
// reader-controller createNeighborPrefetcher (180ms dwell, rapid-scroll 0 prefetches,
// direction-biased [+1,+2,-1,-2] / [-1,-2,+1,+2] skipping drafts & cached, bounded 8-item
// <=512 KiB LRU, CancelToken abort on message/folder/window close, main-window-only guard).
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const { JSDOM } = require("jsdom");

const mailListEngineModule = require("../renderer/mail-list-engine");
const readerControllerModule = require("../renderer/reader-controller");
const cancelClientModule = require("../renderer/ipc-cancel-client");

function makeEmail(index, overrides = {}) {
  const baseMs = Date.UTC(2026, 11, 25, 10, 0, 0);
  return {
    id: `m-${index}`,
    accountId: "acct-1",
    folderId: "INBOX",
    threadId: `th-${index}`,
    from: `Sender ${index} <s${index}@example.invalid>`,
    to: ["me@example.invalid"],
    subject: `Subject ${index}`,
    snippet: `Snippet ${index}`,
    date: new Date(baseMs - index * 60_000).toISOString(),
    unread: true,
    isRead: false,
    isStarred: false,
    replied: false,
    forwarded: false,
    bodyComplete: true,
    ...overrides,
  };
}

function createDomRow(document, email) {
  const row = document.createElement("div");
  row.className = "message-row";
  row.mailMessage = email;

  const btn = document.createElement("button");
  btn.className = email.unread ? "message unread" : "message";
  if (email.unread) {
    const sr = document.createElement("span");
    sr.className = "sr";
    sr.textContent = "Unread";
    btn.appendChild(sr);
  }
  const gutter = document.createElement("span");
  gutter.className = "gutter";
  if (email.unread) {
    const dot = document.createElement("span");
    dot.className = "unread-dot";
    gutter.appendChild(dot);
  }
  btn.appendChild(gutter);

  const readAction = document.createElement("button");
  readAction.dataset.action = "read";
  readAction.setAttribute("aria-label", email.unread ? "Mark read" : "Mark unread");
  row.appendChild(btn);
  row.appendChild(readAction);

  return {
    row,
    stamp: mailListEngineModule.rowRenderStamp(email, {}),
    starred: !!email.isStarred,
    replied: !!email.replied,
    forwarded: !!email.forwarded,
    selected: false,
    current: false,
    opening: false,
  };
}

function createFakeClock() {
  let now = 0;
  let nextId = 1;
  const timers = new Map();
  return {
    setTimeout(fn, delay) {
      const id = nextId;
      nextId += 1;
      timers.set(id, { fn, fireAt: now + Math.max(0, Number(delay) || 0) });
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
    },
    advance(ms) {
      const target = now + ms;
      while (true) {
        let earliestId = null;
        let earliestAt = Infinity;
        for (const [id, entry] of timers) {
          if (entry.fireAt <= target && entry.fireAt < earliestAt) {
            earliestAt = entry.fireAt;
            earliestId = id;
          }
        }
        if (earliestId === null) break;
        const entry = timers.get(earliestId);
        timers.delete(earliestId);
        now = entry.fireAt;
        entry.fn();
      }
      now = target;
    },
    pendingCount() {
      return timers.size;
    },
  };
}

test("applyPushDelta: seq continuity check, server invalidate, and batch overflow (>64 upserted)", () => {
  const engine = mailListEngineModule.createMailListEngine();
  const state = {
    emails: [makeEmail(0), makeEmail(1)],
    listTotal: 2,
    listOffset: 0,
    sort: "date",
    sortDir: "desc",
    folderId: "INBOX",
    accountId: "acct-1",
  };
  engine.syncEmails(state.emails);

  // seq=1 establishes baseline and patches cleanly
  const r1 = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 1, kind: "patch", flags: [{ id: "m-0", unread: false }] },
    { state },
  );
  assert.equal(r1.applied, true);
  assert.equal(r1.action, "patch");
  assert.equal(r1.patchedCount, 1);
  assert.equal(state.emails[0].unread, false);

  // seq=2 contiguous
  const r2 = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 2, kind: "patch", flags: [{ id: "m-1", isStarred: true }] },
    { state },
  );
  assert.equal(r2.applied, true);
  assert.equal(state.emails[1].isStarred, true);

  // seq=4 skips seq=3 -> must degrade to invalidate
  const rGap = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 4, kind: "patch", flags: [{ id: "m-1", isStarred: false }] },
    { state },
  );
  assert.equal(rGap.applied, false);
  assert.equal(rGap.action, "invalidate");
  assert.equal(rGap.reason, "seq_gap");
  assert.equal(rGap.expectedSeq, 3);
  assert.equal(rGap.receivedSeq, 4);
  assert.equal(state.emails[1].isStarred, true, "skipped-seq delta must not mutate state");

  // Duplicate / out-of-order seq=4 -> invalidate
  const rOutOfOrder = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 4, kind: "patch", flags: [] },
    { state },
  );
  assert.equal(rOutOfOrder.applied, false);
  assert.equal(rOutOfOrder.action, "invalidate");
  assert.equal(rOutOfOrder.reason, "seq_out_of_order");

  // Server kind === "invalidate" (with contiguous seq=5)
  const rServerInv = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 5, kind: "invalidate", folderCounts: { INBOX: { total: 10, unread: 3 } } },
    { state },
  );
  assert.equal(rServerInv.applied, false);
  assert.equal(rServerInv.action, "invalidate");
  assert.equal(rServerInv.reason, "server_invalidate");
  assert.deepEqual(rServerInv.folderCounts, { INBOX: { total: 10, unread: 3 } });

  // Batch overflow: 65 upserted rows (> 64 cap) -> invalidate
  const tooMany = Array.from({ length: 65 }, (_, i) => makeEmail(100 + i));
  const rOverflow = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 6, kind: "patch", upserted: tooMany },
    { state },
  );
  assert.equal(rOverflow.applied, false);
  assert.equal(rOverflow.action, "invalidate");
  assert.equal(rOverflow.reason, "batch_overflow");

  // Feature kill-switch
  const rDisabled = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 7, kind: "patch", flags: [] },
    { state, enabled: false },
  );
  assert.equal(rDisabled.applied, false);
  assert.equal(rDisabled.action, "invalidate");
  assert.equal(rDisabled.reason, "disabled");
});

test("applyPushDelta: O(1) flags DOM patch, optimistic localActionGen guard, and Unread/Starred smooth removal", (t) => {
  const dom = new JSDOM('<div id="list"></div>');
  t.after(() => dom.window.close());
  const { document } = dom.window;
  const listEl = document.getElementById("list");

  const engine = mailListEngineModule.createMailListEngine();
  const emails = [
    makeEmail(0, { unread: true, isStarred: false }),
    makeEmail(1, { unread: true, isStarred: true }),
    makeEmail(2, { unread: true, isStarred: true }),
  ];
  const state = {
    emails,
    listTotal: 200,
    listOffset: 4200, // Deep page: flags still patch O(1) in place
    folderId: "INBOX",
    accountId: "acct-1",
    hasMoreInCache: true,
  };
  engine.syncEmails(emails);

  const messageRows = new Map();
  const visibleMessageRows = new Map();
  for (const email of emails) {
    const cached = createDomRow(document, email);
    listEl.appendChild(cached.row);
    messageRows.set(mailListEngineModule.rowKey("acct-1", email.id), cached);
    visibleMessageRows.set(email.id, cached);
  }

  let starPaintCalls = 0;
  const pendingOptimisticByMessage = new Map([
    [mailListEngineModule.rowKey("acct-1", "m-0"), { localActionGen: 5 }],
  ]);

  // Delta with actionGen=4 must be skipped for m-0 (localActionGen 5 > 4), applied for m-1
  const r1 = engine.applyPushDelta(
    {
      accountId: "acct-1",
      delta: {
        v: 1,
        seq: 1,
        kind: "patch",
        actionGen: 4,
        flags: [
          { id: "m-0", unread: false, isStarred: true },
          { id: "m-1", unread: false, isStarred: false },
        ],
      },
    },
    {
      state,
      messageRows,
      visibleMessageRows,
      pendingOptimisticByMessage,
      doc: document,
      paintRowStar: () => { starPaintCalls += 1; },
    },
  );
  assert.equal(r1.applied, true);
  assert.equal(r1.skippedOptimistic, 1, "m-0 must be protected by localActionGen > delta.actionGen");
  assert.equal(r1.patchedCount, 1);
  assert.equal(state.emails[0].unread, true, "m-0 unread must remain unchanged");
  assert.equal(state.emails[1].unread, false, "m-1 must be patched to read");
  assert.equal(state.emails[1].isStarred, false, "m-1 must be patched to unstarred");
  assert.equal(starPaintCalls, 1);
  assert.equal(
    messageRows.get(mailListEngineModule.rowKey("acct-1", "m-1")).row.querySelector("button.message").classList.contains("unread"),
    false,
  );
  assert.equal(
    messageRows.get(mailListEngineModule.rowKey("acct-1", "m-1")).stamp.split("\x01")[8],
    "0",
  );

  // Unread-only filter: marking m-0 read (with actionGen=5 >= localActionGen=5) smoothly removes row
  state.unreadOnly = true;
  const rUnreadFilter = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 2, kind: "patch", actionGen: 5, flags: [{ id: "m-0", unread: false }] },
    { state, messageRows, visibleMessageRows, pendingOptimisticByMessage, doc: document },
  );
  assert.equal(rUnreadFilter.applied, true);
  assert.equal(rUnreadFilter.filterRemovedCount, 1);
  assert.equal(rUnreadFilter.needsBackfill, true, "remaining rows < 150 with hasMoreInCache signals backfill");
  assert.equal(state.listTotal, 199);
  assert.equal(state.emails.some((e) => e.id === "m-0"), false);
  assert.equal(messageRows.has(mailListEngineModule.rowKey("acct-1", "m-0")), false);
  assert.equal(listEl.children.length, 2);

  // Starred-only filter: unstarring m-2 smoothly removes row
  state.unreadOnly = false;
  state.starredOnly = true;
  const rStarFilter = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 3, kind: "patch", flags: [{ id: "m-2", isStarred: false }] },
    { state, messageRows, visibleMessageRows, doc: document },
  );
  assert.equal(rStarFilter.applied, true);
  assert.equal(rStarFilter.filterRemovedCount, 1);
  assert.equal(state.listTotal, 198);
  assert.equal(state.emails.some((e) => e.id === "m-2"), false);
  assert.equal(listEl.children.length, 1);
});

test("applyPushDelta: removedIds in-place removal and upserted exact-match home date-desc vs complex-view invalidate", () => {
  const engine = mailListEngineModule.createMailListEngine();
  const baseMs = Date.UTC(2026, 11, 25, 10, 0, 0);
  const state = {
    emails: [
      makeEmail(1, { date: new Date(baseMs - 60_000).toISOString() }),
      makeEmail(2, { date: new Date(baseMs - 120_000).toISOString() }),
    ],
    listTotal: 2,
    listOffset: 0,
    sort: "date",
    sortDir: "desc",
    query: "",
    listFilter: "",
    exactRecipient: "",
    folderId: "INBOX",
    accountId: "acct-1",
    hasMoreInCache: false,
  };
  engine.syncEmails(state.emails);

  let receivedCounts = null;

  // Exact-match home date-desc view: insert newer m-0 at top + remove m-2
  const rHome = engine.applyPushDelta(
    {
      v: 1,
      accountId: "acct-1",
      seq: 1,
      kind: "patch",
      removedIds: ["m-2"],
      upserted: [makeEmail(0, { date: new Date(baseMs).toISOString() })],
      folderCounts: { INBOX: { total: 2, unread: 2 } },
    },
    {
      state,
      onFolderCounts: (counts) => { receivedCounts = counts; },
    },
  );
  assert.equal(rHome.applied, true);
  assert.equal(rHome.removedCount, 1);
  assert.equal(rHome.upsertedCount, 1);
  assert.deepEqual(state.emails.map((e) => e.id), ["m-0", "m-1"]);
  assert.equal(state.listTotal, 2);
  assert.deepEqual(receivedCounts, { INBOX: { total: 2, unread: 2 } });

  // Complex views must degrade to invalidate on relevant upsert:
  // (a) listOffset > 0
  state.listOffset = 200;
  const rPage2 = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 2, kind: "patch", upserted: [makeEmail(99)] },
    { state },
  );
  assert.equal(rPage2.applied, false);
  assert.equal(rPage2.action, "invalidate");
  assert.equal(rPage2.reason, "complex_view_upsert");

  // (b) active search query
  state.listOffset = 0;
  state.query = "invoice";
  const rQuery = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 3, kind: "patch", upserted: [makeEmail(98)] },
    { state },
  );
  assert.equal(rQuery.applied, false);
  assert.equal(rQuery.action, "invalidate");
  assert.equal(rQuery.reason, "complex_view_upsert");

  // (c) non-default sort order
  state.query = "";
  state.sortDir = "asc";
  const rSortAsc = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 4, kind: "patch", upserted: [makeEmail(97)] },
    { state },
  );
  assert.equal(rSortAsc.applied, false);
  assert.equal(rSortAsc.action, "invalidate");
  assert.equal(rSortAsc.reason, "complex_view_upsert");

  // (d) listFilter active
  state.sortDir = "desc";
  state.listFilter = "unread";
  const rFilter = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 5, kind: "patch", upserted: [makeEmail(96)] },
    { state },
  );
  assert.equal(rFilter.applied, false);
  assert.equal(rFilter.action, "invalidate");
  assert.equal(rFilter.reason, "complex_view_upsert");
});

test("createNeighborPrefetcher: 180ms dwell, rapid arrow-key scrolling = 0 prefetches, and direction bias skipping drafts/cached", async () => {
  const clock = createFakeClock();
  const cancelClient = cancelClientModule.createCancelClient();
  const fetchedBatches = [];
  const remoteBatches = [];
  let online = true;
  const externalCachedIds = new Set(["m-4"]);

  const emails = [
    makeEmail(0, { bodyComplete: true }),
    makeEmail(1, { bodyComplete: true }),
    makeEmail(2, { bodyComplete: true }), // current when moving down
    makeEmail(3, { bodyComplete: true }),
    makeEmail(4, { bodyComplete: true }), // externally cached -> skip
    makeEmail(5, { isDraft: true, bodyComplete: true }), // draft -> skip
    makeEmail(6, { bodyComplete: false }), // cold remote -> remote bucket
  ];

  const prefetcher = readerControllerModule.createNeighborPrefetcher({
    windowRole: "main",
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
    cancelClient,
    isOnline: () => online,
    isAlreadyCached: (email) => externalCachedIds.has(email.id),
    fetchCachedBodies: async ({ emailIds, accountId }) => {
      fetchedBatches.push(emailIds);
      return emailIds.map((id) => ({ id, accountId, textBody: `body-${id}` }));
    },
    enqueueRemotePrefetch: async ({ emailIds }) => {
      remoteBatches.push(emailIds);
    },
  });

  // Rapid arrow-key navigation (50ms intervals < 180ms dwell) -> 0 prefetches!
  for (let i = 0; i <= 5; i += 1) {
    prefetcher.schedule({ emails, currentIndex: i, accountId: "acct-1", folderId: "INBOX" });
    clock.advance(50);
  }
  assert.equal(fetchedBatches.length, 0, "rapid scrolling faster than 180ms must trigger 0 local prefetches");
  assert.equal(remoteBatches.length, 0, "rapid scrolling faster than 180ms must trigger 0 remote prefetches");

  // Cancel last pending timer and test downward direction bias [+1, +2, -1, -2] at index 2
  prefetcher.cancel("reset");
  const downPlan = prefetcher.schedule({ emails, currentIndex: 2, direction: "down", accountId: "acct-1", folderId: "INBOX" });
  assert.equal(downPlan.scheduled, true);
  assert.equal(downPlan.dwellMs, 180);
  // Offsets from index 2: +1=m-3(local), +2=m-4(cached->skip), -1=m-1(local), -2=m-0(local)
  assert.deepEqual(downPlan.plan.local.map((e) => e.id), ["m-3", "m-1", "m-0"]);

  clock.advance(179);
  assert.equal(fetchedBatches.length, 0, "must not fire before 180ms dwell");
  clock.advance(1);
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(fetchedBatches, [["m-3", "m-1", "m-0"]]);
  assert.equal(prefetcher.getCached("acct-1", "m-3")?.textBody, "body-m-3");

  // Upward direction bias [-1, -2, +1, +2] at index 4 (m-3 already in LRU, m-5 is draft, m-6 is remote)
  const upPlan = prefetcher.schedule({ emails, currentIndex: 4, direction: "up", accountId: "acct-1", folderId: "INBOX" });
  assert.equal(upPlan.scheduled, true);
  // Offsets from index 4: -1=m-3(in LRU->skip), -2=m-2(local), +1=m-5(draft->skip), +2=m-6(remote)
  assert.deepEqual(upPlan.plan.local.map((e) => e.id), ["m-2"]);
  assert.deepEqual(upPlan.plan.remote.map((e) => e.id), ["m-6"]);

  clock.advance(180);
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(fetchedBatches[1], ["m-2"]);
  assert.deepEqual(remoteBatches, [["m-6"]]);

  // Offline mode must skip remote candidates completely
  online = false;
  const offlinePlan = prefetcher.selectNeighbors(emails, 4, { direction: "up", accountId: "acct-1" });
  assert.deepEqual(offlinePlan.remote, [], "offline mode must enqueue 0 remote prefetches");
});

test("createNeighborPrefetcher: strict 8-item bounded LRU and <= 512 KiB per-item cap", () => {
  const prefetcher = readerControllerModule.createNeighborPrefetcher({ windowRole: "main" });
  assert.equal(prefetcher.PREFETCH_MAX_ITEMS, 8);
  assert.equal(prefetcher.PREFETCH_MAX_BYTES_PER_ITEM, 512 * 1024);

  // Fill 8 items: m-0 .. m-7
  for (let i = 0; i < 8; i += 1) {
    assert.equal(prefetcher.setCached("acct-1", `m-${i}`, { id: `m-${i}`, textBody: `body-${i}` }), true);
  }
  assert.equal(prefetcher.size(), 8);

  // Access m-0 to refresh its LRU recency -> m-1 becomes least recently used
  assert.equal(prefetcher.getCached("acct-1", "m-0")?.textBody, "body-0");

  // Insert m-8 -> evicts m-1, preserves m-0
  assert.equal(prefetcher.setCached("acct-1", "m-8", { id: "m-8", textBody: "body-8" }), true);
  assert.equal(prefetcher.size(), 8);
  assert.equal(prefetcher.hasCached("acct-1", "m-0"), true, "recently accessed m-0 must be retained");
  assert.equal(prefetcher.hasCached("acct-1", "m-1"), false, "least recently used m-1 must be evicted");
  assert.equal(prefetcher.hasCached("acct-1", "m-8"), true);

  // Exact 512 KiB boundary accepted
  const exact512KiB = "a".repeat(512 * 1024);
  assert.equal(prefetcher.setCached("acct-1", "m-exact", { id: "m-exact", textBody: exact512KiB }), true);
  assert.equal(prefetcher.size(), 8);

  // > 512 KiB rejected from JS LRU cache
  const over512KiB = "a".repeat(512 * 1024 + 1);
  assert.equal(prefetcher.setCached("acct-1", "m-huge", { id: "m-huge", textBody: over512KiB }), false);
  assert.equal(prefetcher.hasCached("acct-1", "m-huge"), false);

  // Explicit oversizeSkipped flag from host rejected
  assert.equal(prefetcher.setCached("acct-1", "m-host-oversize", { id: "m-host-oversize", oversizeSkipped: true }), false);
  assert.equal(prefetcher.stats().oversizeSkipped, 2);
});

test("createNeighborPrefetcher: aborts timers & CancelToken on message switch, folder switch, window close, and readerController.teardown", async () => {
  const clock = createFakeClock();
  const cancelClient = cancelClientModule.createCancelClient();
  let capturedToken = null;
  let resolveFetch = null;

  const emails = [makeEmail(0), makeEmail(1), makeEmail(2)];
  const prefetcher = readerControllerModule.createNeighborPrefetcher({
    windowRole: "main",
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
    cancelClient,
    fetchCachedBodies: ({ token, emailIds }) => {
      capturedToken = token;
      return new Promise((resolve) => {
        resolveFetch = () => resolve(emailIds.map((id) => ({ id, accountId: "acct-1", textBody: `late-${id}` })));
      });
    },
  });

  // Start prefetch and let 180ms dwell fire so fetch is in-flight
  prefetcher.schedule({ emails, currentIndex: 0, accountId: "acct-1", folderId: "INBOX" });
  clock.advance(180);
  assert.ok(capturedToken, "prefetch must acquire CancelToken");
  assert.equal(capturedToken.isCurrent(), true);
  assert.equal(capturedToken.signal.aborted, false);

  // Folder switch aborts active CancelToken immediately; late resolution must not pollute cache
  prefetcher.onFolderSwitch();
  assert.equal(capturedToken.isCurrent(), false, "folder switch must invalidate active CancelToken");
  assert.equal(capturedToken.signal.aborted, true, "folder switch must abort AbortSignal");
  resolveFetch();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(prefetcher.size(), 0, "aborted in-flight prefetch must not populate LRU cache");

  // readerController.teardown cancels pending dwell timer
  const rc = readerControllerModule.createReaderController();
  prefetcher.schedule({ emails, currentIndex: 0, accountId: "acct-1", folderId: "INBOX" });
  assert.equal(clock.pendingCount(), 1);
  rc.teardown({ neighborPrefetcher: prefetcher });
  assert.equal(clock.pendingCount(), 0, "readerController.teardown must clear pending dwell timer");

  // Window close clears cache and permanently prevents future scheduling
  prefetcher.setCached("acct-1", "m-0", { id: "m-0", textBody: "hello" });
  assert.equal(prefetcher.size(), 1);
  prefetcher.onWindowClose();
  assert.equal(prefetcher.size(), 0, "window close must clear LRU cache");
  const afterClose = prefetcher.schedule({ emails, currentIndex: 0, accountId: "acct-1", folderId: "INBOX" });
  assert.equal(afterClose.scheduled, false);
  assert.equal(afterClose.reason, "closed");
});

test("createNeighborPrefetcher: strict main-window-only security boundary", () => {
  const clock = createFakeClock();
  const emails = [makeEmail(0), makeEmail(1), makeEmail(2)];

  for (const role of ["reader", "compose", "translate"]) {
    let calls = 0;
    const prefetcher = readerControllerModule.createNeighborPrefetcher({
      windowRole: role,
      setTimeout: clock.setTimeout,
      clearTimeout: clock.clearTimeout,
      fetchCachedBodies: async () => { calls += 1; return []; },
      enqueueRemotePrefetch: async () => { calls += 1; },
    });

    const res = prefetcher.schedule({ emails, currentIndex: 1, accountId: "acct-1", folderId: "INBOX" });
    assert.equal(res.scheduled, false, `role=${role} must never schedule neighbor prefetch`);
    assert.equal(res.reason, "non_main_window");
    clock.advance(1000);
    assert.equal(calls, 0, `role=${role} must never invoke fetch/remote callbacks`);
    assert.equal(prefetcher.setCached("acct-1", "m-0", { id: "m-0", textBody: "x" }), false);
    assert.equal(prefetcher.getCached("acct-1", "m-0"), null);
    assert.equal(prefetcher.size(), 0);
  }
});

test("applyPushDelta: cross-account visibleMessageRows DOM safety and pageSize eviction / self-eviction guard", (t) => {
  const dom = new JSDOM('<div id="list"></div>');
  t.after(() => dom.window.close());
  const { document } = dom.window;
  const listEl = document.getElementById("list");

  const engine = mailListEngineModule.createMailListEngine();
  const baseMs = Date.UTC(2026, 11, 25, 10, 0, 0);
  const acct2Email = makeEmail(10, { id: "shared-id", accountId: "acct-2", date: new Date(baseMs).toISOString(), unread: true });
  const acct1EmailNew = makeEmail(1, { id: "m-new", accountId: "acct-1", date: new Date(baseMs - 10_000).toISOString() });
  const acct1EmailOld = makeEmail(2, { id: "shared-id", accountId: "acct-1", date: new Date(baseMs - 20_000).toISOString() });
  const state = {
    emails: [acct1EmailNew, acct1EmailOld],
    listTotal: 2,
    listOffset: 0,
    pageSize: 2,
    sort: "date",
    sortDir: "desc",
    folderId: "INBOX",
    accountId: "acct-1",
    hasMoreInCache: false,
  };
  engine.syncEmails(state.emails);

  const messageRows = new Map();
  const visibleMessageRows = new Map();
  // visibleMessageRows holds acct-2's row under "shared-id" (e.g. All Inbox collision or stale visible entry)
  const acct2Cached = createDomRow(document, acct2Email);
  listEl.appendChild(acct2Cached.row);
  visibleMessageRows.set("shared-id", acct2Cached);

  // 1. removeEmailFromView for acct-3 with colliding id "shared-id" must NOT touch acct-2's DOM or inflate removedCount
  const rRemoveOther = engine.applyPushDelta(
    { v: 1, accountId: "acct-3", seq: 1, kind: "patch", removedIds: ["shared-id"] },
    { state, messageRows, visibleMessageRows, doc: document },
  );
  assert.equal(rRemoveOther.applied, true);
  assert.equal(rRemoveOther.removedCount, 0, "must not count colliding visibleMessageRows from another account");
  assert.equal(visibleMessageRows.get("shared-id"), acct2Cached, "acct-2 visible row must remain intact");
  assert.equal(acct2Cached.row.isConnected, true, "acct-2 DOM row must not be removed");

  // 2. flags for acct-3 with colliding id "shared-id" must NOT match acct-2's visibleMessageRows or inflate patchedCount
  const rFlagsOther = engine.applyPushDelta(
    { v: 1, accountId: "acct-3", seq: 2, kind: "patch", flags: [{ id: "shared-id", unread: false }] },
    { state, messageRows, visibleMessageRows, doc: document },
  );
  assert.equal(rFlagsOther.applied, true);
  assert.equal(rFlagsOther.patchedCount, 0, "flags must not patch colliding visibleMessageRows from another account");
  assert.equal(acct2Email.unread, true, "acct-2 email must remain unread");

  // 3. upserted older email falling at insertIdx === pageSize (evicted === item) must skip onUpsertRow & upsertedCount
  const upsertedCallbacks = [];
  const tooOld = makeEmail(99, { id: "m-oldest", accountId: "acct-1", date: new Date(baseMs - 90_000).toISOString() });
  const rSelfEvict = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 1, kind: "patch", upserted: [tooOld] },
    {
      state,
      messageRows,
      visibleMessageRows,
      doc: document,
      onUpsertRow: (item, idx, isNew) => { upsertedCallbacks.push({ id: item.id, idx, isNew }); },
    },
  );
  assert.equal(rSelfEvict.applied, true);
  assert.equal(rSelfEvict.upsertedCount, 0, "self-evicted older upsert must not increment upsertedCount");
  assert.equal(upsertedCallbacks.length, 0, "self-evicted older upsert must not invoke onUpsertRow");
  assert.equal(state.hasMoreInCache, true);
  assert.deepEqual(state.emails.map((e) => e.id), ["m-new", "shared-id"]);

  // 4. upserted newer email evicts acct-1's "shared-id" without deleting acct-2's colliding visibleMessageRows DOM
  const brandNew = makeEmail(0, { id: "m-top", accountId: "acct-1", date: new Date(baseMs + 10_000).toISOString() });
  const rEvictAcct1 = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 2, kind: "patch", upserted: [brandNew] },
    {
      state,
      messageRows,
      visibleMessageRows,
      doc: document,
      onUpsertRow: (item, idx, isNew) => { upsertedCallbacks.push({ id: item.id, idx, isNew }); },
    },
  );
  assert.equal(rEvictAcct1.applied, true);
  assert.equal(rEvictAcct1.upsertedCount, 1);
  assert.deepEqual(upsertedCallbacks, [{ id: "m-top", idx: 0, isNew: true }]);
  assert.deepEqual(state.emails.map((e) => e.id), ["m-top", "m-new"]);
  assert.equal(visibleMessageRows.get("shared-id"), acct2Cached, "acct-1 eviction must not delete acct-2 visibleMessageRows");
  assert.equal(acct2Cached.row.isConnected, true, "acct-1 eviction must not detach acct-2 DOM row");
});

test("applyPushDelta: out-of-order older seq must not rewind lastSeqByAccount or overwrite newer folderCounts", () => {
  const engine = mailListEngineModule.createMailListEngine();
  const state = {
    emails: [makeEmail(0)],
    listTotal: 1,
    listOffset: 0,
    sort: "date",
    sortDir: "desc",
    folderId: "INBOX",
    accountId: "acct-1",
  };
  engine.syncEmails(state.emails);

  const countUpdates = [];
  const onFolderCounts = (counts) => { countUpdates.push(counts); };

  // Establish seq=5 via contiguous start
  const r5 = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 5, kind: "patch", flags: [], folderCounts: { INBOX: { total: 5, unread: 5 } } },
    { state, onFolderCounts },
  );
  assert.equal(r5.applied, true);
  assert.equal(engine.lastSeqByAccount.get("acct-1"), 5);
  assert.equal(countUpdates.length, 1);

  // Older out-of-order seq=3 arrives with stale folderCounts -> must NOT rewind cursor or call onFolderCounts
  const rStale = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 3, kind: "patch", flags: [], folderCounts: { INBOX: { total: 1, unread: 1 } } },
    { state, onFolderCounts },
  );
  assert.equal(rStale.applied, false);
  assert.equal(rStale.action, "invalidate");
  assert.equal(rStale.reason, "seq_out_of_order");
  assert.equal(rStale.folderCounts, null);
  assert.equal(engine.lastSeqByAccount.get("acct-1"), 5, "cursor must not rewind from 5 to 3");
  assert.equal(countUpdates.length, 1, "stale out-of-order packet must not overwrite newer folderCounts");

  // Next contiguous seq=6 succeeds without false gap
  const r6 = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 6, kind: "patch", flags: [], folderCounts: { INBOX: { total: 6, unread: 6 } } },
    { state, onFolderCounts },
  );
  assert.equal(r6.applied, true);
  assert.equal(engine.lastSeqByAccount.get("acct-1"), 6);
  assert.equal(countUpdates.length, 2);

  // Forward seq gap seq=9 (> 6) advances cursor to 9 and delivers newer folderCounts
  const rGap = engine.applyPushDelta(
    { v: 1, accountId: "acct-1", seq: 9, kind: "patch", flags: [], folderCounts: { INBOX: { total: 9, unread: 9 } } },
    { state, onFolderCounts },
  );
  assert.equal(rGap.applied, false);
  assert.equal(rGap.reason, "seq_gap");
  assert.equal(engine.lastSeqByAccount.get("acct-1"), 9);
  assert.equal(countUpdates.length, 3);
  assert.deepEqual(countUpdates[2], { INBOX: { total: 9, unread: 9 } });
});

test("applyPushDelta: unreadOnly/starredOnly degrades to invalidate when non-listed message becomes unread or starred", () => {
  const engine = mailListEngineModule.createMailListEngine();
  const state = {
    emails: [makeEmail(0, { unread: true, isStarred: true })],
    listTotal: 1,
    listOffset: 0,
    sort: "date",
    sortDir: "desc",
    folderId: "INBOX",
    accountId: "acct-1",
    unreadOnly: true,
    starredOnly: false,
  };
  engine.syncEmails(state.emails);

  // In unreadOnly view, non-listed message marked unread in same account/folder -> clean invalidate (no state mutation)
  const rUnreadInsert = engine.applyPushDelta(
    {
      v: 1,
      accountId: "acct-1",
      seq: 1,
      kind: "patch",
      removedIds: ["m-0"],
      flags: [{ id: "m-hidden", folderId: "INBOX", unread: true }],
    },
    { state },
  );
  assert.equal(rUnreadInsert.applied, false);
  assert.equal(rUnreadInsert.action, "invalidate");
  assert.equal(rUnreadInsert.reason, "filtered_view_flag_insert");
  assert.equal(state.emails.length, 1, "pre-check must degrade before mutating removedIds");

  // Non-matching folderId in unreadOnly view does NOT falsely invalidate
  const rOtherFolder = engine.applyPushDelta(
    {
      v: 1,
      accountId: "acct-1",
      seq: 2,
      kind: "patch",
      flags: [{ id: "m-sent-hidden", folderId: "SENT", unread: true }],
    },
    { state },
  );
  assert.equal(rOtherFolder.applied, true);

  // Non-matching accountId in single-account unreadOnly view does NOT falsely invalidate
  const rOtherAcct = engine.applyPushDelta(
    {
      v: 1,
      accountId: "acct-2",
      seq: 1,
      kind: "patch",
      flags: [{ id: "m-other-acct", folderId: "INBOX", unread: true }],
    },
    { state },
  );
  assert.equal(rOtherAcct.applied, true);

  // In starredOnly view, non-listed message starred (without folderId) -> clean invalidate
  state.unreadOnly = false;
  state.starredOnly = true;
  const rStarInsert = engine.applyPushDelta(
    {
      v: 1,
      accountId: "acct-1",
      seq: 3,
      kind: "patch",
      flags: [{ id: "m-newly-starred", isStarred: true }],
    },
    { state },
  );
  assert.equal(rStarInsert.applied, false);
  assert.equal(rStarInsert.action, "invalidate");
  assert.equal(rStarInsert.reason, "filtered_view_flag_insert");
});

test("createNeighborPrefetcher: All Inbox multi-account bucketing, error-envelope rejection, and ?role= / fail-closed window role", async (t) => {
  const clock = createFakeClock();
  const localCalls = [];
  const remoteCalls = [];

  const mixedEmails = [
    makeEmail(0, { id: "a1-0", accountId: "acct-1", bodyComplete: true }),
    makeEmail(1, { id: "a2-1", accountId: "acct-2", bodyComplete: true }), // current
    makeEmail(2, { id: "a1-2", accountId: "acct-1", bodyComplete: true }), // +1 local acct-1
    makeEmail(3, { id: "a2-3", accountId: "acct-2", bodyComplete: false }), // +2 remote acct-2
    makeEmail(4, { id: "a1-4", accountId: "acct-1", bodyComplete: false }),
  ];

  // Put an acct-1 remote item at -2? Let's test index 1: +1=a1-2(local acct-1), +2=a2-3(remote acct-2), -1=a1-0(local acct-1)
  // Add a second local account at index 0 -> acct-2, so local has both acct-1 and acct-2
  mixedEmails[0] = makeEmail(0, { id: "a2-0", accountId: "acct-2", bodyComplete: true });
  // Make index 1 current, add remote acct-1 at index 0? Better: 5 items centered at index 2
  const allInboxEmails = [
    makeEmail(0, { id: "r-a1", accountId: "acct-1", bodyComplete: false }), // -2 remote acct-1
    makeEmail(1, { id: "l-a2", accountId: "acct-2", bodyComplete: true }),  // -1 local acct-2
    makeEmail(2, { id: "cur", accountId: "acct-1", bodyComplete: true }),   // current
    makeEmail(3, { id: "l-a1", accountId: "acct-1", bodyComplete: true }),  // +1 local acct-1
    makeEmail(4, { id: "r-a2", accountId: "acct-2", bodyComplete: false }), // +2 remote acct-2
  ];

  const prefetcher = readerControllerModule.createNeighborPrefetcher({
    windowRole: "main",
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
    isOnline: () => true,
    fetchCachedBodies: async ({ accountId, emailIds }) => {
      localCalls.push({ accountId, emailIds });
      // Return object-map without explicit item.accountId so bucketAccountId must be used
      const map = {};
      for (const id of emailIds) map[id] = { textBody: `body-${accountId}-${id}` };
      return map;
    },
    enqueueRemotePrefetch: async ({ accountId, emailIds }) => {
      remoteCalls.push({ accountId, emailIds });
    },
  });

  prefetcher.schedule({ emails: allInboxEmails, currentIndex: 2, direction: "down", accountId: "acct-1", folderId: "ALL_INBOX" });
  clock.advance(180);
  await Promise.resolve();
  await Promise.resolve();

  assert.deepEqual(localCalls, [
    { accountId: "acct-1", emailIds: ["l-a1"] },
    { accountId: "acct-2", emailIds: ["l-a2"] },
  ]);
  assert.deepEqual(remoteCalls, [
    { accountId: "acct-2", emailIds: ["r-a2"] },
    { accountId: "acct-1", emailIds: ["r-a1"] },
  ]);
  assert.equal(prefetcher.getCached("acct-1", "l-a1")?.textBody, "body-acct-1-l-a1");
  assert.equal(prefetcher.getCached("acct-2", "l-a2")?.textBody, "body-acct-2-l-a2");
  assert.equal(prefetcher.hasCached("acct-1", "l-a2"), false, "acct-2 body must not be stored under acct-1");

  // ingestFetchedBodies: reject { ok: false }, { error: ... }, and non-body object fallback entries
  let nextResponse = null;
  const errPrefetcher = readerControllerModule.createNeighborPrefetcher({
    windowRole: "main",
    setTimeout: clock.setTimeout,
    clearTimeout: clock.clearTimeout,
    fetchCachedBodies: async () => nextResponse,
  });
  const simpleEmails = [makeEmail(0), makeEmail(1)];

  for (const badPayload of [
    { ok: false, error: "ipc_failed", "m-1": { textBody: "should-not-store" } },
    { error: "timeout", bodies: [{ id: "m-1", textBody: "should-not-store" }] },
    { meta: { count: 1 }, status: { code: 500 }, badEntry: { foo: "bar" } },
  ]) {
    nextResponse = badPayload;
    errPrefetcher.schedule({ emails: simpleEmails, currentIndex: 0, accountId: "acct-1", folderId: "INBOX" });
    clock.advance(180);
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(errPrefetcher.size(), 0, "error/non-body envelope must not pollute 8-item LRU");
  }

  // resolveWindowRole: fail-closed when getWindowRole returns empty/invalid value or throws
  for (const badGetter of [() => "", () => "   ", () => null, () => undefined, () => 42, () => { throw new Error("boom"); }]) {
    const p = readerControllerModule.createNeighborPrefetcher({ getWindowRole: badGetter });
    const res = p.schedule({ emails: simpleEmails, currentIndex: 0, accountId: "acct-1", folderId: "INBOX" });
    assert.equal(res.scheduled, false, "invalid getWindowRole must fail-closed");
    assert.equal(res.reason, "non_main_window");
    assert.equal(p.setCached("acct-1", "m-0", { id: "m-0", textBody: "x" }), false);
  }

  // resolveWindowRole: detects ?role=reader from window.location.search even before dataset.window is set
  const prevWindow = globalThis.window;
  const prevDocument = globalThis.document;
  t.after(() => {
    if (prevWindow === undefined) delete globalThis.window;
    else globalThis.window = prevWindow;
    if (prevDocument === undefined) delete globalThis.document;
    else globalThis.document = prevDocument;
  });

  const dom = new JSDOM("<!doctype html><html><body></body></html>", { url: "https://morrow.invalid/index.html?role=reader" });
  t.after(() => dom.window.close());
  globalThis.window = dom.window;
  globalThis.document = dom.window.document;

  const queryRolePrefetcher = readerControllerModule.createNeighborPrefetcher();
  assert.equal(queryRolePrefetcher.stats().windowRole, "reader");
  const queryRoleRes = queryRolePrefetcher.schedule({ emails: simpleEmails, currentIndex: 0, accountId: "acct-1", folderId: "INBOX" });
  assert.equal(queryRoleRes.scheduled, false, "?role=reader must be blocked as non-main window");
  assert.equal(queryRoleRes.reason, "non_main_window");
});
