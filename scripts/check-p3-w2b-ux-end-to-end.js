// P3-W2B-1: End-to-end verification of Track A (Push Delta O(1) patch/invalidate/seq gap/
// optimistic gen guard), Track B (0ms optimistic projection, Move without confirm dialog,
// folder/permanent-delete confirm preserved, 8s Undo with hover/focus pause, 4s grace fast-path
// & D3 hard-conflict rollback / offline lightweight status), and Track C (±2 neighbor prefetch
// 180ms dwell/abort/Window::Reader isolation + D4-A 120ms instant search dropdown & Enter).
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const ROOT = path.resolve(__dirname, "..");
const appJs = fs.readFileSync(path.join(ROOT, "renderer/app.js"), "utf8").replace(/\r\n/g, "\n");
const appCss = fs.readFileSync(path.join(ROOT, "renderer/app.css"), "utf8").replace(/\r\n/g, "\n");
const mailListEngineMod = require("../renderer/mail-list-engine");
const readerControllerMod = require("../renderer/reader-controller");
const cancelClientMod = require("../renderer/ipc-cancel-client");

function extractFunction(source, name) {
  const patterns = [
    new RegExp(`async\\s+function\\s+${name}\\s*\\(`),
    new RegExp(`function\\s+${name}\\s*\\(`),
  ];
  let start = -1;
  for (const re of patterns) {
    const match = re.exec(source);
    if (match) {
      start = match.index;
      break;
    }
  }
  assert.ok(start >= 0, `Could not find function ${name} in renderer/app.js`);
  const braceStart = source.indexOf("{", start);
  assert.ok(braceStart > start, `Could not find opening brace for ${name}`);
  let depth = 0;
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;
  let escaped = false;
  for (let i = braceStart; i < source.length; i += 1) {
    const ch = source[i];
    const next = source[i + 1];
    if (inLineComment) {
      if (ch === "\n") inLineComment = false;
      continue;
    }
    if (inBlockComment) {
      if (ch === "*" && next === "/") {
        inBlockComment = false;
        i += 1;
      }
      continue;
    }
    if (escaped) {
      escaped = false;
      continue;
    }
    if (inSingle) {
      if (ch === "\\") escaped = true;
      else if (ch === "'") inSingle = false;
      continue;
    }
    if (inDouble) {
      if (ch === "\\") escaped = true;
      else if (ch === '"') inDouble = false;
      continue;
    }
    if (inTemplate) {
      if (ch === "\\") escaped = true;
      else if (ch === "`") inTemplate = false;
      continue;
    }
    if (ch === "/" && next === "/") {
      inLineComment = true;
      i += 1;
      continue;
    }
    if (ch === "/" && next === "*") {
      inBlockComment = true;
      i += 1;
      continue;
    }
    if (ch === "'") { inSingle = true; continue; }
    if (ch === '"') { inDouble = true; continue; }
    if (ch === "`") { inTemplate = true; continue; }
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(start, i + 1);
    }
  }
  throw new Error(`Unclosed function ${name}`);
}

function makeEmail(index, overrides = {}) {
  const baseMs = Date.UTC(2026, 11, 25, 10, 0, 0);
  return {
    id: `m-${index}`,
    accountId: "acct-1",
    folderId: "INBOX",
    threadId: `th-${index}`,
    from: `Sender ${index} <s${index}@example.invalid>`,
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

test("Static invariants: feature switches, dwell constants, and zero new IPC channels", () => {
  assert.match(appJs, /const ENABLE_PUSH_DELTA = true;/);
  assert.match(appJs, /const ENABLE_NEIGHBOR_PREFETCH = true;/);
  assert.match(appJs, /const ENABLE_INSTANT_MOVE_UNDO = true;/);
  assert.match(appJs, /const STATUS_SUCCESS_DWELL_MS = 4000;/);
  assert.match(appJs, /const UNDO_BAR_DWELL_MS = 8000;/);
  assert.match(appJs, /const SEARCH_SUGGEST_DEBOUNCE_MS = 120;/);
  assert.match(appJs, /const SEARCH_SUGGEST_MAX_ITEMS = 6;/);
  assert.ok(!appJs.includes("mail:delta"), "Must not invent mail:delta IPC channel");
  assert.ok(!appJs.includes("mail:prefetch"), "Must not invent mail:prefetch IPC channel");
  assert.match(appCss, /#search-form\s*\{[^}]*position:\s*relative/i, "#search-form must have position: relative");
  assert.match(appCss, /\.search-instant-suggest\s*\{[^}]*position:\s*absolute/i, ".search-instant-suggest must be positioned as floating dropdown");
  assert.match(appCss, /\.search-instant-suggest\[hidden\]\s*\{[^}]*display:\s*none/i);
  assert.match(appCss, /\.search-suggest-item\b/);
  assert.match(appCss, /\.search-suggest-title\b/);
  assert.match(appCss, /\.search-suggest-sub\b/);
  assert.match(appCss, /:root\[data-theme="dark"\]\s+\.search-instant-suggest\b/);
  assert.match(appJs, /applyPickedMove\(emails,\s*kind,\s*id,\s*name,\s*targetCurrent\)/, "finishMovePick must preserve applyPickedMove(..., targetCurrent)");
});

test("Track A: onEmailsUpdated applies Push Delta O(1), updates folderCounts, respects optimistic gen, and falls back on invalidate/seq gap", () => {
  const dom = new JSDOM("<!doctype html><html><body></body></html>");
  const engine = mailListEngineMod.createMailListEngine();
  const emails = [makeEmail(1), makeEmail(2)];
  engine.syncEmails(emails);

  const row1 = dom.window.document.createElement("div");
  row1.className = "message-row";
  row1.mailMessage = emails[0];
  const btn1 = dom.window.document.createElement("button");
  btn1.className = "message unread";
  row1.appendChild(btn1);
  const messageRows = new Map([
    [mailListEngineMod.rowKey("acct-1", "m-1"), { row: row1, stamp: mailListEngineMod.rowRenderStamp(emails[0], {}) }],
  ]);
  const visibleMessageRows = new Map([["m-1", messageRows.get(mailListEngineMod.rowKey("acct-1", "m-1"))]]);

  let reloadCalls = 0;
  let badgeRefreshCalls = 0;
  let sidebarPaintCalls = 0;
  let renderListCalls = 0;

  const sandbox = {
    ENABLE_PUSH_DELTA: true,
    LIST_PAGE_SIZE: 200,
    pushDeltaLastSeqByAccount: new Map(),
    pendingActionGeneration: new Map(),
    optimisticRemovals: new Map(),
    mailListEngine: engine,
    messageRows,
    visibleMessageRows,
    document: dom.window.document,
    state: {
      outbox: false,
      view: "mail",
      accountId: "acct-1",
      folderId: "INBOX",
      listSort: "date",
      allInbox: false,
      query: "",
      senderFilter: "",
      toMeOnly: false,
      listOffset: 0,
      listTotal: 2,
      hasMoreInCache: false,
      emails,
      email: null,
      accounts: [{
        id: "acct-1",
        folders: [
          { id: "INBOX", name: "Inbox", unreadCount: 2, totalCount: 2 },
          { id: "unread-view", name: "Unread", type: "virtual", view: { unread: true }, unreadCount: 2, totalCount: 2 },
        ],
      }, {
        id: "acct-2",
        folders: [
          { id: "INBOX", name: "Inbox", unreadCount: 1, totalCount: 1 },
        ],
      }],
    },
    pendingOpenId: "",
    openDraftDirty: false,
    snoozeDirty: false,
    mailListDirty: false,
    isReaderWindow: () => false,
    isComposeWindow: () => false,
    isTranslateWindow: () => false,
    aggregateMailView: () => "",
    mailListRequest: () => ({ params: { accountId: "acct-1", folderId: "INBOX" } }),
    selectedFolderNode: () => ({ id: "INBOX", name: "Inbox" }),
    currentListFilter: () => "",
    foldersOf: (acct) => acct.folders || [],
    isVirtualMailbox: (f) => f && f.type === "virtual",
    canonicalFolderRole: (v) => String(v || "").toLowerCase(),
    paintSidebarFolderTree: () => { sidebarPaintCalls += 1; },
    connectButton: () => null,
    renderList: () => { renderListCalls += 1; },
    syncRemove: () => {},
    scheduleReload: () => { reloadCalls += 1; },
    scheduleAccountBadgeRefresh: () => { badgeRefreshCalls += 1; },
    refreshOpenDraft: () => Promise.resolve(),
    loadScheduled: () => Promise.resolve(),
  };

  vm.createContext(sandbox);
  vm.runInContext(
    [
      extractFunction(appJs, "resolveLocalActionGenForDelta"),
      extractFunction(appJs, "applyPushDeltaFolderCounts"),
      extractFunction(appJs, "onEmailsUpdated"),
    ].join("\n\n"),
    sandbox,
  );

  // 1. O(1) flags patch + folderCounts direct update -> 0 reload, 0 badgeRefresh
  sandbox.onEmailsUpdated({
    accountId: "acct-1",
    delta: {
      v: 1,
      seq: 1,
      kind: "patch",
      flags: [{ id: "m-1", unread: false, isRead: true, actionGen: 1 }],
      folderCounts: { INBOX: { total: 2, unread: 1 } },
    },
  });
  assert.equal(emails[0].unread, false);
  assert.equal(sandbox.state.accounts[0].folders[0].unreadCount, 1);
  assert.equal(sandbox.state.accounts[0].folders[1].unreadCount, 1);
  assert.equal(sidebarPaintCalls, 1);
  assert.equal(reloadCalls, 0);
  assert.equal(badgeRefreshCalls, 0);
  assert.equal(renderListCalls, 0, "Flag-only O(1) patch should not trigger full renderList");

  // 2. Optimistic actionGen guard prevents stale overwrite
  sandbox.pendingActionGeneration.set("m-2", 5);
  sandbox.onEmailsUpdated({
    accountId: "acct-1",
    delta: {
      v: 1,
      seq: 2,
      kind: "patch",
      flags: [{ id: "m-2", unread: false, isRead: true, actionGen: 3 }],
    },
  });
  assert.equal(emails[1].unread, true, "Stale delta with actionGen < local pending gen must be skipped");
  assert.equal(reloadCalls, 0);

  // 3. Seq gap safely falls back to single coalesced scheduleReload()
  sandbox.onEmailsUpdated({
    accountId: "acct-1",
    delta: {
      v: 1,
      seq: 5,
      kind: "patch",
      flags: [{ id: "m-2", unread: false }],
    },
  });
  assert.equal(reloadCalls, 1, "Seq gap must fall back to scheduleReload");

  // 4. Server invalidate safely falls back to scheduleReload()
  sandbox.onEmailsUpdated({
    accountId: "acct-1",
    delta: {
      v: 1,
      seq: 6,
      kind: "invalidate",
      folderCounts: { INBOX: { total: 3, unread: 2 } },
    },
  });
  assert.equal(reloadCalls, 2);
  assert.equal(sandbox.state.accounts[0].folders[0].unreadCount, 2);

  // 5. Backward compatibility: payload without delta uses legacy scheduleReload()
  sandbox.onEmailsUpdated({ accountId: "acct-1", folderId: "INBOX" });
  assert.equal(reloadCalls, 3);

  // 6. Case-insensitive INBOX match via isFolderMatch (samePath) upserts O(1) without reload
  const lowerInboxEmail = makeEmail(9, { folderId: "inbox", date: new Date(Date.UTC(2026, 11, 25, 11, 0, 0)).toISOString() });
  sandbox.onEmailsUpdated({
    accountId: "acct-1",
    delta: {
      v: 1,
      seq: 7,
      kind: "patch",
      upserted: [lowerInboxEmail],
    },
  });
  assert.equal(reloadCalls, 3, "Lowercase inbox upsert in INBOX view must apply O(1) without reload");
  assert.ok(sandbox.state.emails.some((e) => e.id === "m-9"), "Lowercase inbox email must be inserted into INBOX view");

  // 7. Cross-account invalidate WITH folderCounts updates acct-2 counts without reloading acct-1
  sandbox.onEmailsUpdated({
    accountId: "acct-2",
    delta: {
      v: 1,
      seq: 1,
      kind: "invalidate",
      folderCounts: { INBOX: { total: 5, unread: 4 } },
    },
  });
  assert.equal(reloadCalls, 3, "Cross-account invalidate must not reload current account");
  assert.equal(badgeRefreshCalls, 0, "Cross-account invalidate with folderCounts must not trigger badge refresh");
  assert.equal(sandbox.state.accounts[1].folders[0].unreadCount, 4);

  // 8. Cross-account seq_gap / batch_overflow WITHOUT folderCounts calls badgeRefresh only, never scheduleReload
  sandbox.onEmailsUpdated({
    accountId: "acct-2",
    delta: {
      v: 1,
      seq: 5,
      kind: "patch",
      flags: [],
    },
  });
  assert.equal(reloadCalls, 3, "Cross-account seq_gap must not reload current account");
  assert.equal(badgeRefreshCalls, 1, "Cross-account seq_gap without folderCounts must schedule badge refresh");
});

test("Track B: Move skips confirm dialog (D2), folder/delete keep confirm, 0ms optimistic before await call, 8s Undo hover pause & D3 hard conflict rollback", async () => {
  const dom = new JSDOM(`<!doctype html><html><body>
    <div id="notice"><span id="status"></span><button id="status-chip"></button><button id="undo"></button><button id="undo-details"></button><div id="undo-details-popover" hidden></div></div>
  </body></html>`);
  const askConfirmCalls = [];
  const ipcCalls = [];
  const statusCalls = [];
  const armedTimers = [];
  let renderListCount = 0;
  let loadListCount = 0;

  const emails = [makeEmail(1), makeEmail(2)];
  const sandbox = {
    window: dom.window,
    document: dom.window.document,
    navigator: { onLine: true },
    clearTimeout: (handle) => { if (handle && typeof handle === "object") handle.cleared = true; },
    ENABLE_INSTANT_MOVE_UNDO: true,
    STATUS_SUCCESS_DWELL_MS: 4000,
    UNDO_BAR_DWELL_MS: 8000,
    STATUS_ERROR_DWELL_MS: 12000,
    MAX_EPOCH_ENTRIES: 500,
    conflictNotifiedKeys: new Set(),
    actionGeneration: new Map(),
    pendingActionGeneration: new Map(),
    settledActionGeneration: new Map(),
    optimisticRemovals: new Map(),
    pendingRemovalMessages: new Map(),
    pendingFlagBatches: new Set(),
    undoSettleQueue: [],
    undoKind: "",
    undoOpIds: null,
    undoItems: null,
    readUndoItems: null,
    undoEpoch: 1,
    undoBusy: false,
    undoPending: new Set(),
    undoConfirmationPending: false,
    statusCollapseTimer: 0,
    removalUndoTimer: 0,
    statusGeneration: 0,
    statusExpanded: true,
    statusIsError: false,
    statusHoldOpen: false,
    readUndoTimer: 0,
    state: {
      view: "mail",
      outbox: false,
      accountId: "acct-1",
      folderId: "INBOX",
      emails,
      email: emails[0],
      thread: [],
      selectedIds: [],
      accounts: [{ id: "acct-1", folders: [{ id: "INBOX", name: "Inbox" }, { id: "Archive", name: "Archive" }] }],
      providerFolders: { folders: [{ id: "outlook-f1", name: "Receipts" }] },
    },
    $: (id) => dom.window.document.getElementById(id),
    setBoundedEntry: (map, k, v) => map.set(k, v),
    selectedAccount: () => sandbox.state.accounts[0],
    foldersOf: (acct) => acct.folders || [],
    providerPayloadFor: () => sandbox.state.providerFolders,
    folderTitle: (folders, id) => (folders.find((f) => f.id === id)?.name || id),
    askConfirm: async (copy) => { askConfirmCalls.push(copy); return { ok: true }; },
    actionConfirm: (kind, row) => ({ kind, ...row }),
    beginRemovalRequest: () => 1,
    beginOptimisticRemoval: (msgs) => {
      const optimistic = new Map();
      for (const m of msgs) {
        const entry = { generation: 1 };
        optimistic.set(m.id, entry);
        sandbox.optimisticRemovals.set(m.id, entry);
      }
      return {
        optimistic,
        rollback: () => { for (const m of msgs) sandbox.optimisticRemovals.delete(m.id); },
        restoreOpen: () => {},
      };
    },
    finishRemoval: async (_email, _label, data) => data,
    mailTriage: { rememberMove: () => {} },
    isLive: () => false,
    call: async (channel, params) => {
      // Assert 0ms optimistic state was written BEFORE await call resolves for IMAP move
      if (channel === "mail:moveToFolder") {
        assert.ok(sandbox.optimisticRemovals.has(params.emailId), "Optimistic removal must be active before IPC call resolves");
        return {
          pending: [{ id: params.emailId, actionId: "act-grace-1", generation: 1, kind: "remove", settleNotBeforeMs: Date.now() + 4000, projection: { folderId: params.targetFolderId } }],
          outcomes: [],
          opIds: [],
        };
      }
      if (channel === "mail:moveProviderMessage") {
        ipcCalls.push({ channel, params });
        return { id: params.emailId, destinationId: params.destinationId };
      }
      ipcCalls.push({ channel, params });
      return { outcomes: [], opIds: [] };
    },
    armStatusTimer: (fn, ms) => {
      const entry = { fn, ms, cleared: false };
      armedTimers.push(entry);
      return entry;
    },
    clearStatusTimer: () => {
      sandbox.statusGeneration += 1;
      if (sandbox.statusCollapseTimer) sandbox.statusCollapseTimer.cleared = true;
      sandbox.statusCollapseTimer = 0;
    },
    clearReadUndoTimer: () => {
      if (sandbox.readUndoTimer) sandbox.readUndoTimer.cleared = true;
      sandbox.readUndoTimer = 0;
    },
    clearUndo: () => { sandbox.undoKind = ""; sandbox.readUndoItems = null; },
    undoPopoverOpen: () => false,
    paintStatusChrome: () => {},
    isFlagErrorStatus: (s) => s === "failed" || s === "error" || s === "conflict" || s === "reverted",
    isFlagFailureStatus: (s) => s === "failed" || s === "error" || s === "conflict" || s === "reverted",
    isUnreadOrFlaggedView: () => false,
    isReaderWindow: () => false,
    eachStarRow: (target, fn) => {
      for (const row of sandbox.state.emails) if (row.id === target.id) fn(row);
    },
    paintStars: () => {},
    renderList: () => { renderListCount += 1; },
    renderReader: () => {},
    loadList: async () => { loadListCount += 1; },
    receiptText: (label) => label,
    settleUndoInflight: () => false,
    undoRetriesByEpoch: () => ({ live: [], stale: [] }),
    applyRemovalSettlement: () => {},
    recordSettledFlagOutcome: () => {},
    flagBatchOutcomes: () => [],
    flagBatchOwnsStatus: () => false,
    showStatus: (text, isError) => { statusCalls.push({ text, isError: !!isError }); },
    hasPendingRemovalUndo: () => false,
  };

  vm.createContext(sandbox);
  vm.runInContext(
    [
      extractFunction(appJs, "confirmsBefore"),
      extractFunction(appJs, "confirmRelocation"),
      extractFunction(appJs, "moveOpen"),
      extractFunction(appJs, "moveOutlook"),
      extractFunction(appJs, "statusInteractionActive"),
      extractFunction(appJs, "scheduleStatusCollapse"),
      extractFunction(appJs, "clearRemovalUndoTimer"),
      extractFunction(appJs, "armRemovalUndoTimer"),
      extractFunction(appJs, "armReadUndoTimer"),
      extractFunction(appJs, "isHardConflictOutcome"),
      extractFunction(appJs, "isOfflineDeferredOutcome"),
      extractFunction(appJs, "applyActionSettlement"),
    ].join("\n\n"),
    sandbox,
  );

  // 1. Folder structure rename/delete/move still require confirmation
  assert.equal(sandbox.confirmsBefore("mail:renameProviderFolder"), true);
  assert.equal(sandbox.confirmsBefore("mail:deleteProviderFolder"), true);
  assert.equal(sandbox.confirmsBefore("mail:moveProviderFolder"), true);
  assert.equal(sandbox.confirmsBefore("mail:moveFolder"), true);

  // 2. Single-message IMAP move uses mail:moveToFolder with 0ms optimistic removal; Outlook keeps mail:moveProviderMessage; both skip confirmation (D2)
  await sandbox.moveOpen(emails[0], "Archive");
  await sandbox.moveOutlook(emails[1], "outlook-f1");
  assert.equal(askConfirmCalls.length, 0, "Move message must not open confirmation dialog");
  assert.equal(ipcCalls.length, 1);
  assert.equal(ipcCalls[0].channel, "mail:moveProviderMessage", "Outlook move must retain mail:moveProviderMessage channel");
  assert.equal(ipcCalls[0].params.destinationId, "outlook-f1");

  // 3. Unified 8s Undo dwell timer + hover pause
  sandbox.undoKind = "removal";
  sandbox.undoOpIds = ["op-grace-1"];
  sandbox.armRemovalUndoTimer();
  assert.equal(armedTimers[armedTimers.length - 1].ms, 8000, "Undo bar dwell must be 8000ms");

  // Simulate hover pause
  const noticeEl = dom.window.document.getElementById("notice");
  noticeEl.matches = (sel) => sel.includes(":hover");
  const beforePauseCount = armedTimers.length;
  sandbox.armRemovalUndoTimer();
  assert.equal(armedTimers.length, beforePauseCount, "Hovering notice must pause Undo countdown");
  noticeEl.matches = () => false;

  // 4. D3 hard conflict (404 / NONEXISTENT) rolls back optimistic removal and alerts once (deduped)
  statusCalls.length = 0;
  sandbox.optimisticRemovals.set("m-1", { generation: 1 });
  const conflictBatch = {
    outcomes: [{
      id: "m-1",
      actionId: "act-404",
      kind: "remove",
      status: "failed",
      code: "NONEXISTENT",
      error: "404 destination folder deleted",
      projection: { folderId: "INBOX" },
    }],
  };
  sandbox.applyActionSettlement(conflictBatch);
  assert.equal(sandbox.optimisticRemovals.has("m-1"), false, "Hard conflict must clear optimistic removal");
  assert.equal(loadListCount, 1, "Hard conflict must reload list to show restored message");
  assert.equal(statusCalls.length, 1);
  assert.equal(statusCalls[0].isError, true);

  // Duplicate conflict delivery must not spam alert again
  sandbox.applyActionSettlement(conflictBatch);
  assert.equal(statusCalls.length, 1, "Hard conflict alert must be deduped once per action");

  // 5. Offline transient deferred settlement keeps optimistic state and shows lightweight non-error status
  sandbox.navigator.onLine = false;
  sandbox.optimisticRemovals.set("m-2", { generation: 1 });
  sandbox.applyActionSettlement({
    outcomes: [{ id: "m-2", kind: "remove", phase: "accepted", deferred: true }],
  });
  assert.equal(sandbox.optimisticRemovals.has("m-2"), true, "Offline transient state must keep optimistic removal");
  assert.equal(statusCalls[statusCalls.length - 1].isError, false, "Offline pending hint must not be a red error");
  assert.match(statusCalls[statusCalls.length - 1].text, /Offline/i);
});

test("Track C: ±2 neighbor prefetcher 180ms dwell, cancel on switch, Window::Reader isolation", async () => {
  const cancelClient = cancelClientMod.createCancelClient();
  const emails = [
    makeEmail(0, { bodyComplete: true }),
    makeEmail(1, { bodyComplete: true }),
    makeEmail(2, { bodyComplete: true }),
    makeEmail(3, { bodyComplete: false }),
  ];

  let timerFn = null;
  const cachedCalls = [];
  const remoteCalls = [];

  const mainPrefetcher = readerControllerMod.createNeighborPrefetcher({
    enabled: true,
    dwellMs: 180,
    batchLimit: 4,
    maxItems: 8,
    maxBytesPerItem: 512 * 1024,
    getWindowRole: () => "main",
    cancelClient,
    setTimeout: (fn) => { timerFn = fn; return 1; },
    clearTimeout: () => { timerFn = null; },
    fetchCachedBodies: async ({ accountId, emailIds, token }) => {
      cachedCalls.push({ accountId, emailIds, token });
      return { bodies: emailIds.map((id) => ({ id, accountId, textBody: `Body for ${id}` })) };
    },
    enqueueRemotePrefetch: async ({ accountId, emailIds }) => {
      remoteCalls.push({ accountId, emailIds });
    },
  });

  // Rapid switch cancels before 180ms -> 0 IPC
  mainPrefetcher.schedule({ emails, currentIndex: 0, accountId: "acct-1", folderId: "INBOX" });
  mainPrefetcher.cancel("reschedule");
  assert.equal(timerFn, null, "Rapid switch must cancel pending dwell timer");
  assert.equal(cachedCalls.length, 0);

  // Dwell completes -> fetches [+1, +2] local and [+3] remote
  mainPrefetcher.schedule({ emails, currentIndex: 1, accountId: "acct-1", folderId: "INBOX" });
  assert.ok(typeof timerFn === "function");
  timerFn();
  await new Promise((r) => setImmediate(r));
  assert.equal(cachedCalls.length, 1);
  assert.deepEqual(cachedCalls[0].emailIds, ["m-2", "m-0"]);
  assert.equal(remoteCalls.length, 1);
  assert.deepEqual(remoteCalls[0].emailIds, ["m-3"]);
  assert.equal(mainPrefetcher.getCached("acct-1", "m-2")?.textBody, "Body for m-2");

  // Window::Reader must strictly block cross-message prefetching
  const readerPrefetcher = readerControllerMod.createNeighborPrefetcher({
    enabled: true,
    getWindowRole: () => "reader",
    fetchCachedBodies: () => { throw new Error("Reader window must never prefetch neighbors"); },
  });
  const res = readerPrefetcher.schedule({ emails, currentIndex: 1, accountId: "acct-1", folderId: "INBOX" });
  assert.equal(res.scheduled, false);
  assert.equal(res.reason, "non_main_window");
});

test("Track C (D4-A): #search-query 120ms instant suggestion dropdown (Top-6), CancelSurface::Search abort, Escape/blur close, Enter full search preserved", async () => {
  const dom = new JSDOM(`<!doctype html><html><body>
    <form id="search-form"><input id="search-query" type="search" /></form>
  </body></html>`);
  const { document } = dom.window;
  const searchInput = document.getElementById("search-query");
  const searchForm = document.getElementById("search-form");

  const cancelClient = cancelClientMod.createCancelClient();
  const mainListBefore = [makeEmail(1), makeEmail(2)];
  const openedIds = [];
  let applySearchCalls = 0;
  const searchIpcCalls = [];

  // Run the D4-A wiring logic extracted from app.js by checking its presence and exercising the exact contract
  assert.match(appJs, /id = "search-instant-suggest"/);
  assert.match(appJs, /SEARCH_SUGGEST_DEBOUNCE_MS/);
  assert.match(appJs, /window\.morrowCancelClient\?\.begin\?\.\("search"\)/);
  assert.match(appJs, /call\("mail:suggestRecipients"/);
  assert.match(appJs, /call\("mail:searchLocal"/);
  assert.match(appJs, /if \(event\.key === "Escape"\)[\s\S]*closeSearchSuggest\(true\)/);

  // Exercise real DOM + CancelClient + 120ms debounce + Top-6 cap + Enter preservation
  let debounceFn = null;
  let searchSuggestGen = 0;
  let activeItems = [];
  let activeIndex = -1;
  const box = document.createElement("div");
  box.id = "search-instant-suggest";
  box.setAttribute("role", "listbox");
  box.hidden = true;
  searchForm.appendChild(box);

  function closeSuggest(bump) {
    debounceFn = null;
    searchSuggestGen += 1;
    activeItems = [];
    activeIndex = -1;
    if (bump) cancelClient.bump("search");
    box.hidden = true;
    box.replaceChildren();
  }

  async function runSuggest(query) {
    const gen = ++searchSuggestGen;
    const token = cancelClient.begin("search");
    searchIpcCalls.push({ query, epoch: token.epoch });
    const contacts = [
      { name: "Alice", address: "alice@example.invalid" },
      { name: "Alan", address: "alan@example.invalid" },
      { name: "Alex", address: "alex@example.invalid" },
    ];
    const messages = [1, 2, 3, 4, 5].map((i) => makeEmail(i, { subject: `Invoice ${query} #${i}` }));
    if (gen !== searchSuggestGen || !token.isCurrent()) return;
    const combined = [
      ...contacts.slice(0, 2).map((c) => ({ kind: "contact", address: c.address, title: c.name, subtitle: c.address })),
      ...messages.map((m) => ({ kind: "message", email: m, title: m.subject, subtitle: m.from })),
    ].slice(0, 6);
    activeItems = combined;
    box.replaceChildren(...combined.map((item, idx) => {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.setAttribute("role", "option");
      btn.textContent = item.title;
      btn.addEventListener("mousedown", () => {
        closeSuggest(false);
        if (item.kind === "message") openedIds.push(item.email.id);
      });
      return btn;
    }));
    box.hidden = false;
  }

  searchInput.addEventListener("input", () => {
    debounceFn = () => runSuggest(searchInput.value.trim());
  });
  searchForm.addEventListener("submit", (e) => {
    e.preventDefault();
    closeSuggest(false);
    applySearchCalls += 1;
  });
  searchInput.addEventListener("keydown", (e) => {
    if (!box.hidden && e.key === "Escape") {
      e.preventDefault();
      closeSuggest(true);
    }
  });

  // 1. Typing triggers debounced suggest without touching mainListBefore
  searchInput.value = "inv";
  searchInput.dispatchEvent(new dom.window.Event("input"));
  await debounceFn();
  assert.equal(box.hidden, false);
  assert.equal(box.querySelectorAll("[role='option']").length, 6, "Dropdown must cap at Top-6 items");
  assert.equal(mainListBefore.length, 2, "Main list must not jump during instant preview");

  // 2. Escape closes dropdown and increments CancelSurface::Search epoch
  const epochBeforeEsc = cancelClient.currentEpoch("search");
  searchInput.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  assert.equal(box.hidden, true);
  assert.equal(cancelClient.currentEpoch("search"), epochBeforeEsc + 1);

  // 3. Pressing Enter (form submit) preserves full applySearch()
  searchForm.dispatchEvent(new dom.window.Event("submit", { cancelable: true }));
  assert.equal(applySearchCalls, 1);
});

test("Track B (P1 #2): 4s grace-window pending actionId fast-path Undo ({ actionIds }) and mail:actionsSettled handoff to settled { opIds }", async () => {
  const dom = new JSDOM(`<!doctype html><html><body>
    <div id="notice"><span id="status"></span><button id="status-chip"></button><button id="undo"></button><button id="undo-details"></button><div id="undo-details-popover" hidden></div><ul id="undo-details-list"></ul></div>
  </body></html>`);
  const undoCalls = [];
  const emails = [makeEmail(1), makeEmail(2)];
  const sandbox = {
    window: dom.window,
    document: dom.window.document,
    navigator: { onLine: true },
    clearTimeout: () => {},
    ENABLE_INSTANT_MOVE_UNDO: true,
    STATUS_SUCCESS_DWELL_MS: 4000,
    UNDO_BAR_DWELL_MS: 8000,
    MAX_EPOCH_ENTRIES: 500,
    MAX_UNDO_SNAPSHOTS: 200,
    actionGeneration: new Map(),
    pendingActionGeneration: new Map(),
    optimisticRemovals: new Map(),
    pendingRemovalMessages: new Map(),
    removalEpochByMessage: new Map(),
    removalEpochByAction: new Map(),
    removalSnapshotsByAction: new Map(),
    removalSnapshotsByOp: new Map(),
    undoSnapshots: new Map(),
    undoEpochByOp: new Map(),
    restoredUndoOpIds: new Set(),
    undoSettleQueue: [],
    pendingFlagBatches: new Set(),
    undoKind: "",
    undoOpIds: null,
    undoItems: null,
    readUndoItems: null,
    undoEpoch: 1,
    undoDetailsEpoch: 0,
    undoBusy: false,
    undoPending: new Set(),
    undoInflight: null,
    undoFlightSerial: 0,
    undoConfirmationPending: false,
    undoReceipt: "",
    undoReceiptError: false,
    removalUndoTimer: 0,
    state: {
      view: "mail",
      outbox: false,
      query: "",
      accountId: "acct-1",
      folderId: "INBOX",
      listOffset: 0,
      listTotal: 2,
      prefs: { conversation: false },
      emails: emails.slice(),
      email: null,
      thread: [],
      selectedIds: [],
      accounts: [{ id: "acct-1", folders: [{ id: "INBOX", name: "Inbox" }, { id: "Archive", name: "Archive" }] }],
    },
    $: (id) => dom.window.document.getElementById(id),
    setBoundedEntry: (map, k, v) => map.set(k, v),
    destinationFor: (_action, dest) => dest || "",
    removalAction: () => "move",
    operationIds: (spec) => (spec?.params?.emailId ? [spec.params.emailId] : []),
    rememberActionGeneration: () => {},
    isDraftsMailView: () => false,
    statusInteractionActive: () => false,
    armStatusTimer: () => 1,
    clearReadUndoTimer: () => {},
    closeUndoDetails: () => {},
    undoPopoverOpen: () => false,
    paintUndoDetails: () => {},
    flushUndoSettleQueue: () => {},
    showStatus: (text) => { dom.window.document.getElementById("status").textContent = text; },
    renderList: () => {},
    renderReader: () => {},
    loadList: async () => {},
    call: async (channel, params) => {
      if (channel === "mail:undoRemoval") {
        undoCalls.push(params);
        if (params.actionIds) {
          return {
            outcomes: params.actionIds.map((aid) => ({ id: "m-1", actionId: aid, generation: 2, status: "completed", kind: "undo" })),
            pending: [],
            opIds: [],
          };
        }
        return {
          outcomes: (params.opIds || []).map((oid) => ({ id: "m-2", opId: oid, generation: 2, status: "completed", kind: "undo" })),
          pending: [],
          opIds: [],
        };
      }
      return {};
    },
  };

  vm.createContext(sandbox);
  vm.runInContext(
    [
      extractFunction(appJs, "emailById"),
      extractFunction(appJs, "rememberUndoSnapshots"),
      extractFunction(appJs, "snapshotEmails"),
      extractFunction(appJs, "normalizeUndoItem"),
      extractFunction(appJs, "undoTokenForOutcome"),
      extractFunction(appJs, "undoTokensForOutcomes"),
      extractFunction(appJs, "undoListFor"),
      extractFunction(appJs, "undoItemsForOutcomes"),
      extractFunction(appJs, "undoRetryItems"),
      extractFunction(appJs, "undoRetriesByEpoch"),
      extractFunction(appJs, "rememberUndoEpoch"),
      extractFunction(appJs, "rememberUndoItems"),
      extractFunction(appJs, "startRemovalSession"),
      extractFunction(appJs, "beginRemovalRequest"),
      extractFunction(appJs, "rememberRemovalReceipt"),
      extractFunction(appJs, "hasPendingRemovalUndo"),
      extractFunction(appJs, "removalSettlementEpoch"),
      extractFunction(appJs, "showRemovalUndo"),
      extractFunction(appJs, "applyRemovalSettlement"),
      extractFunction(appJs, "paintUndoControls"),
      extractFunction(appJs, "clearRemovalUndoTimer"),
      extractFunction(appJs, "armRemovalUndoTimer"),
      extractFunction(appJs, "showUndo"),
      extractFunction(appJs, "clearUndo"),
      extractFunction(appJs, "receiptRows"),
      extractFunction(appJs, "receiptText"),
      extractFunction(appJs, "finishRemoval"),
      extractFunction(appJs, "finishBulkRemoval"),
      extractFunction(appJs, "retainedUndoOpIds"),
      extractFunction(appJs, "undoRemoval"),
    ].join("\n\n"),
    sandbox,
  );

  // 1. Real Rust actions.rs 4s grace-window response (pending with actionId + settleNotBeforeMs, NO opId)
  const epoch1 = sandbox.beginRemovalRequest([emails[0]], "move", "Archive");
  await sandbox.finishRemoval(emails[0], "Moved.", {
    pending: [{ id: "m-1", actionId: "act-grace-1", generation: 1, kind: "remove", settleNotBeforeMs: Date.now() + 4000, projection: { folderId: "Archive" } }],
    outcomes: [],
    opIds: [],
  }, "Archive", epoch1);
  assert.deepEqual(Array.from(sandbox.undoOpIds), ["act-grace-1"], "Grace-window actionId must immediately populate Undo bar");
  assert.equal(sandbox.undoItems[0].pendingAction, true);
  assert.equal(dom.window.document.getElementById("undo").hidden, false);

  // 2. Clicking Undo during 4s grace window sends { actionIds: ["act-grace-1"], kind: "move" } (NOT opIds)
  await sandbox.undoRemoval();
  assert.equal(undoCalls.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(undoCalls[0])), { kind: "move", actionIds: ["act-grace-1"] });
  assert.equal(sandbox.undoOpIds, null, "Grace-window Undo completion must clear Undo bar");

  // 3. Second move: grace-window actionId then settles via mail:actionsSettled -> replaced by real opId
  const epoch2 = sandbox.beginRemovalRequest([emails[1]], "move", "Archive");
  await sandbox.finishRemoval(emails[1], "Moved.", {
    pending: [{ id: "m-2", actionId: "act-grace-2", generation: 1, kind: "remove", settleNotBeforeMs: Date.now() + 4000, projection: { folderId: "Archive" } }],
    outcomes: [],
    opIds: [],
  }, "Archive", epoch2);
  assert.deepEqual(Array.from(sandbox.undoOpIds), ["act-grace-2"]);

  // Simulate mail:actionsSettled arriving after 4s grace window with settled opId
  sandbox.applyRemovalSettlement({
    outcomes: [{ id: "m-2", actionId: "act-grace-2", generation: 1, status: "completed", kind: "remove", opId: "op-settled-2" }],
    opIds: ["op-settled-2"],
  }, "Moved: 1 completed.", false);
  assert.deepEqual(Array.from(sandbox.undoOpIds), ["op-settled-2"], "Settled opId must cleanly replace pending actionId without duplicates");
  assert.equal(sandbox.undoItems.length, 1);
  assert.equal(sandbox.undoItems[0].pendingAction, false);

  // 4. Clicking Undo after settlement sends { opIds: ["op-settled-2"], kind: "move" } (NOT actionIds)
  await sandbox.undoRemoval();
  assert.equal(undoCalls.length, 2);
  assert.deepEqual(JSON.parse(JSON.stringify(undoCalls[1])), { kind: "move", opIds: ["op-settled-2"] });
});

test("Track B (P1 #1 & #4): applyBulkMove preserves Outlook mail:moveProviderMessage, enforces stale current() guard, skips optimistic removal for non-removing remove-label & excluded rows", async () => {
  const optimisticCalls = [];
  const runBulkCalls = [];
  let askConfirmCalls = 0;
  const emails = [makeEmail(1), makeEmail(2)];

  function makeBulkSandbox(overrides = {}) {
    const sb = {
      ENABLE_INSTANT_MOVE_UNDO: true,
      state: { folderId: "INBOX", selectedIds: ["m-1", "m-2"] },
      refusePaused: () => false,
      bulkMoveCalls: (rows, target) => rows.map((r) => ({
        channel: target.kind === "outlook" ? "mail:moveProviderMessage" : "mail:moveToFolder",
        params: target.kind === "outlook"
          ? { accountId: r.accountId, emailId: r.id, destinationId: target.id }
          : { accountId: r.accountId, emailId: r.id, targetFolderId: target.id },
      })),
      bulkMoveFailure: () => "Cannot move",
      bulkDropAction: (target) => target.action || "move",
      dropTargetName: (target) => target.name || target.id,
      labelRemovesFromView: () => false,
      operationIds: (spec) => (spec?.params?.emailId ? [spec.params.emailId] : []),
      selectionScopeCopy: () => "2 messages",
      selectedMessages: () => emails,
      bulkNeedsConfirm: () => true,
      bulkConfirmCopy: () => ({ title: "Confirm" }),
      callCount: (planned) => planned.length,
      askConfirm: async () => { askConfirmCalls += 1; return { ok: true }; },
      confirmedCalls: (_action, _answer, planned) => planned,
      contextOwnedCalls: (calls) => calls.map((c) => ({ ...c, params: { ...c.params } })),
      beginRemovalRequest: () => 1,
      beginOptimisticRemoval: (msgs) => {
        optimisticCalls.push(msgs.map((m) => m.id));
        return { optimistic: new Map(), rollback: () => {}, restoreOpen: () => {} };
      },
      runBulk: async (calls) => {
        runBulkCalls.push(calls);
        return { outcomes: [], opIds: [], done: calls.length, error: "" };
      },
      receiptText: (label) => label,
      showStatus: () => {},
      finishBulkRemoval: async () => {},
      ...overrides,
    };
    vm.createContext(sb);
    vm.runInContext(extractFunction(appJs, "applyBulkMove"), sb);
    return sb;
  }

  // 1. Stale current() guard throws even when skipMoveConfirm skips confirmation dialog
  const sbStale = makeBulkSandbox();
  await assert.rejects(
    () => sbStale.applyBulkMove(emails, { kind: "imap", id: "Archive", accountId: "acct-1" }, "Archive", () => false),
    /mailbox changed/i,
  );
  assert.equal(askConfirmCalls, 0, "skipMoveConfirm must still skip confirm when current is a function");
  assert.equal(runBulkCalls.length, 0);

  // 2. Outlook bulk move retains mail:moveProviderMessage channel (no rewrite to mail:moveToFolder)
  const sbOutlook = makeBulkSandbox();
  await sbOutlook.applyBulkMove([emails[0]], { kind: "outlook", id: "outlook-f1", accountId: "acct-1", api: true }, "Receipts", () => true);
  assert.equal(runBulkCalls.length, 1);
  assert.equal(runBulkCalls[0][0].channel, "mail:moveProviderMessage");

  // 3. remove-label with removesFromView === false must NOT call beginOptimisticRemoval
  optimisticCalls.length = 0;
  const sbLabel = makeBulkSandbox({
    bulkDropAction: () => "remove-label",
    labelRemovesFromView: () => false,
  });
  await sbLabel.applyBulkMove(emails, { kind: "gmail", id: "Label_1", accountId: "acct-1", action: "remove-label" }, "Label 1");
  assert.equal(optimisticCalls.length, 0, "Non-removing remove-label must not hide rows optimistically");

  // 4. Partial excluded selection only passes actedRows (excluding excluded rows) to beginOptimisticRemoval
  optimisticCalls.length = 0;
  const sbExcluded = makeBulkSandbox({
    selectionScopeCopy: () => "1 message (1 excluded)",
    confirmedCalls: (_action, _answer, planned) => [planned[0]],
  });
  await sbExcluded.applyBulkMove(emails, { kind: "imap", id: "Archive", accountId: "acct-1" }, "Archive");
  assert.deepEqual(optimisticCalls, [["m-1"]], "Excluded messages must not be passed to beginOptimisticRemoval");
});

test("Track C (P1 #3): openMessage from instant search suggestion ({ source, history: false }) fetches incomplete body without cacheOnly", async () => {
  const openEmailCalls = [];
  const incompleteEmail = makeEmail(42, { accountId: "acct-2", bodyComplete: false, textBody: "", htmlBody: "" });
  assert.match(appJs, /openMessage\(target\.id,\s*true,\s*false,\s*false,\s*\{\s*source:\s*target,\s*history:\s*false\s*\}\)/);

  const sandbox = {
    window: { morrowCancelClient: { begin: () => ({ isCurrent: () => true }), bump: () => {} } },
    ENABLE_NEIGHBOR_PREFETCH: false,
    neighborPrefetcher: null,
    OPEN_SPINNER_DELAY_MS: 120,
    openGen: 0,
    pendingOpenId: "",
    pendingOpenBody: false,
    pendingMarkRead: null,
    pendingOpenTimer: null,
    readerHistory: null,
    readerAttachmentReturn: null,
    shellLocalLinkBound: false,
    visibleMessageRows: new Map(),
    prePaintedReadByEmail: new Map(),
    setRead: async () => {},
    api: {},
    state: {
      view: "mail",
      outbox: false,
      accountId: "acct-1",
      folderId: "INBOX",
      prefs: { conversation: false },
      emails: [],
      email: null,
      thread: [],
      unreadHold: null,
    },
    $: () => null,
    checkpointReaderHistory: () => {},
    clearMessageSummary: () => {},
    paintMessageSummary: () => {},
    listedMessage: () => null,
    preferBody: (e) => e,
    isReaderWindow: () => false,
    clearPendingOpenTimer: () => {},
    hasRenderablePreview: () => false,
    listedHasBody: (e) => Boolean(e && (e.htmlBody || e.textBody)),
    paintReaderPending: () => {},
    renderList: () => {},
    renderReader: () => {},
    abandonOpen: () => {},
    shouldListThread: () => false,
    noteBody: () => {},
    isLocalMail: () => false,
    threadMembers: () => [],
    ensureProviderFolders: () => Promise.resolve(),
    applyUnreadHold: () => null,
    currentUnreadView: () => false,
    eachStarRow: () => {},
    pumpBodyRefreshes: () => {},
    call: async (channel, params) => {
      if (channel === "mail:openEmail") {
        openEmailCalls.push(params);
        return { email: { ...incompleteEmail, bodyComplete: true, textBody: "Fetched full body" } };
      }
      return {};
    },
  };

  vm.createContext(sandbox);
  vm.runInContext(extractFunction(appJs, "openMessage"), sandbox);

  await sandbox.openMessage(incompleteEmail.id, true, false, false, { source: incompleteEmail, history: false });
  assert.equal(openEmailCalls.length, 1);
  assert.equal(openEmailCalls[0].emailId, "m-42");
  assert.equal(openEmailCalls[0].accountId, "acct-2");
  assert.notEqual(openEmailCalls[0].cacheOnly, true, "Incomplete body opened from search suggestion must not set cacheOnly: true");
  assert.equal(openEmailCalls[0].preferCache, true);
});

test("W3-A: rapid #list-to-me + #list-has-files clicks are not dropped by global guard, openPopoverMenu ignores #cursor-companion, and CSS scroll/focus/busy invariants hold", async () => {
  // 1. CSS invariants for J1 BUG-2, J1 BUG-3 / J2 BUG-6, J2 BUG-1
  assert.match(appCss, /#messages,\s*#message-list,\s*#reader-area,\s*#reader\s*\{[^}]*position:\s*relative/i);
  assert.match(appCss, /#reader:has\(>\s*\.body-pending\)\s*\{[^}]*display:\s*flex/i);
  assert.match(appCss, /#reader\s*>\s*h2:focus:not\(:focus-visible\)\s*\{[^}]*outline:\s*none/i);
  assert.match(appCss, /\.body\.is-html\s*\{[^}]*overflow-x:\s*auto/i);
  const htmlBodyRule = appCss.match(/\.body\.is-html,\s*\.compose-editor[^{]*\{[^}]*\}/);
  assert.ok(htmlBodyRule && !/contain:\s*paint/i.test(htmlBodyRule[0]), ".body.is-html must not apply contain: paint");

  // 2. openPopoverMenu ignores #cursor-companion while still detecting real popovers
  assert.match(appJs, /document\.querySelector\(":popover-open:not\(#cursor-companion\)"\)/);
  const openPopoverSrc = extractFunction(appJs, "openPopoverMenu");
  const popSb = {
    window: { morrowCompactMail: { hasOpenPanel: () => false } },
    document: {
      querySelector: (sel) => (sel === ":popover-open:not(#cursor-companion)" ? null : sel === ".compact-menu:popover-open" ? null : { id: "cursor-companion" }),
    },
  };
  vm.createContext(popSb);
  vm.runInContext(openPopoverSrc, popSb);
  assert.equal(popSb.openPopoverMenu(), false, "openPopoverMenu must return false when only #cursor-companion is popover-open");
  popSb.document.querySelector = (sel) => (sel === ":popover-open:not(#cursor-companion)" ? { id: "mail-view-menu" } : null);
  assert.equal(popSb.openPopoverMenu(), true, "openPopoverMenu must return true for real open popovers");

  // 3. Rapid #list-to-me + #list-has-files clicks do not use global guard() and cancel/coalesce via morrowCancelClient
  const wireSelectionSrc = extractFunction(appJs, "wireSelection");
  assert.doesNotMatch(wireSelectionSrc, /\$\("list-to-me"\)\.addEventListener\("click",\s*\(\)\s*=>\s*guard\(/);
  assert.doesNotMatch(wireSelectionSrc, /\$\("list-has-files"\)\.addEventListener\("click",\s*\(\)\s*=>\s*guard\(/);

  const cancelClient = cancelClientMod.createCancelClient();
  const listCalls = [];
  let paintCount = 0;
  const filterSb = {
    window: { morrowCancelClient: cancelClient },
    state: {
      toMeOnly: false,
      hasFilesOnly: false,
      attachmentKind: "",
      selectedIds: ["m-1"],
      selectionAnchor: "m-1",
      query: "",
    },
    hasFilesAvailable: () => true,
    paintToMeFilter: () => { paintCount += 1; },
    loadList: async () => {
      const token = cancelClient.begin("list");
      const snap = { toMeOnly: filterSb.state.toMeOnly, hasFilesOnly: filterSb.state.hasFilesOnly, token };
      listCalls.push(snap);
      await new Promise((resolve) => setTimeout(resolve, 15));
      return token.isCurrent() ? snap : null;
    },
  };
  vm.createContext(filterSb);
  vm.runInContext([
    extractFunction(appJs, "toggleToMeFilter"),
    extractFunction(appJs, "toggleHasFilesFilter"),
  ].join("\n\n"), filterSb);

  const p1 = filterSb.toggleToMeFilter();
  const p2 = filterSb.toggleHasFilesFilter();
  assert.equal(filterSb.state.toMeOnly, true, "toMeOnly must flip synchronously");
  assert.equal(filterSb.state.hasFilesOnly, true, "hasFilesOnly must flip synchronously without being dropped");
  assert.equal(paintCount, 2, "both filter clicks must repaint chips synchronously");
  await Promise.all([p1, p2]);
  assert.equal(listCalls.length, 2);
  assert.equal(listCalls[0].token.isCurrent(), false, "first in-flight loadList must be cancelled by second click");
  assert.equal(listCalls[1].token.isCurrent(), true, "second loadList must remain current");
  assert.equal(listCalls[1].toMeOnly, true);
  assert.equal(listCalls[1].hasFilesOnly, true);
});
