"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { performance } = require("node:perf_hooks");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const mailListEngineModule = require("../renderer/mail-list-engine");

const root = path.resolve(__dirname, "..");
const indexHtml = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
const sanitizerSrc = fs.readFileSync(path.join(root, "renderer/mail-html-sanitizer.js"), "utf8");
const tableColsSrc = fs.readFileSync(path.join(root, "renderer/reader-table-columns.js"), "utf8");
const settle = async (n = 4) => { for (let i = 0; i < n; i += 1) await new Promise((r) => setTimeout(r, 0)); };
const makeRows = (folderId, prefix, count) => Array.from({ length: count }, (_, i) => ({
  id: `${prefix}-${i}`, accountId: "acc-1", folderId,
  subject: `Subject ${prefix} ${i}`, from: `Sender ${i} <s${i}@fixture.invalid>`,
  to: ["me@fixture.invalid"], date: new Date(Date.UTC(2026, 11, 22, 12, 0, count - i)).toISOString(),
  snippet: `Preview ${prefix} ${i}`, unread: i < 5, bodyComplete: true, hasBody: true, bodyEpoch: 1, bodyVersion: 1,
}));

function createFixture(invokeImpl) {
  const dom = new JSDOM(indexHtml, { url: "https://fixture.invalid/?role=shell" });
  const { window } = dom;
  const { document } = window;
  window.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  window.HTMLDialogElement.prototype.close = function () { this.open = false; };
  window.Element.prototype.scrollIntoView = function () {};
  const rafQueue = [];
  const calls = [];
  window.morrow = {
    on() {},
    async invoke(channel, payload) { calls.push({ channel, payload }); return invokeImpl(channel, payload); },
  };
  const motionBatches = [];
  window.morrowMotion = { rows(items) { motionBatches.push(Array.from(items || []).length); }, sections() {} };
  const ui = renderer({
    window, document, localStorage: window.localStorage, Node: window.Node, Event: window.Event, DOMParser: window.DOMParser,
    requestAnimationFrame: (cb) => { rafQueue.push(cb); return rafQueue.length; },
    cancelAnimationFrame: () => {},
  });
  ui.run(sanitizerSrc);
  ui.run(tableColsSrc);
  ui.run(`
    state.accounts = [{
      id: "acc-1", email: "me@fixture.invalid", platform: "gmail", mailTransport: "gmail_api", bodyEpoch: 1,
      folders: { primary: [
        { id: "INBOX", name: "Inbox", wellKnownName: "inbox", syncs: false },
        { id: "ARCHIVE", name: "Archive", wellKnownName: "archive", syncs: false },
      ], more: [] },
    }];
    state.accountId = "acc-1"; state.folderId = "INBOX";
    state.prefs.conversation = false; state.prefs.images = false; state.prefs.aiReply = false;
  `);
  const flushRaf = () => { const q = rafQueue.splice(0); for (const cb of q) cb(16); };
  return { dom, window, document, ui, calls, flushRaf, motionBatches };
}

(async function run() {
  const htmlEmail = {
    id: "in-0", accountId: "acc-1", folderId: "INBOX", subject: "Newsletter",
    from: "News <n@fixture.invalid>", to: ["me@fixture.invalid"], date: "2026-12-22T12:00:00Z",
    htmlBody: '<div><table role="presentation"><tr><td>Hi</td></tr></table><img src="https://cdn.example/a.png"><img src="https://cdn.example/b.png"></div>',
    textBody: "Hi", unread: true, bodyComplete: true, hasBody: true, bodyEpoch: 1, bodyVersion: 2,
  };
  let cacheGate = null;
  let markReadHandler = null;
  const inboxRows = makeRows("INBOX", "in", 200);
  const archiveRows = makeRows("ARCHIVE", "ar", 200);
  const f = createFixture(async (channel, payload) => {
    if (channel === "mail:openEmail") return { success: true, data: { email: { ...htmlEmail, id: payload.emailId } } };
    if (channel === "mail:markRead") {
      if (markReadHandler) return markReadHandler(payload);
      return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed" }] } };
    }
    if (channel === "mail:listFromCache") {
      if (cacheGate) await cacheGate;
      const rows = payload.folderId === "ARCHIVE" ? archiveRows : inboxRows;
      return { success: true, data: { emails: rows, total: rows.length, initialSyncDone: true } };
    }
    if (channel === "mail:listSnoozed") return { success: true, data: [] };
    if (channel === "mail:listProviderFolders") return { success: true, data: { folders: [] } };
    if (channel === "mail:getVacation") return { success: true, data: null };
    return { success: true, data: null };
  });

  try {
    const { document, window, ui, calls, flushRaf, motionBatches } = f;
    // 1. Single HTML <template> parse + rAF sticky metrics (0 sync layout read) + 1x renderList on unread fastCacheOpen
    ui.run(`state.emails = ${JSON.stringify(inboxRows)}; renderList();`);
    let templateCreates = 0;
    const origCreate = document.createElement.bind(document);
    document.createElement = (tag, opts) => {
      if (String(tag).toLowerCase() === "template") templateCreates += 1;
      return origCreate(tag, opts);
    };
    let syncRectReads = 0;
    const origRect = window.Element.prototype.getBoundingClientRect;
    window.Element.prototype.getBoundingClientRect = function () {
      if (this.classList?.contains("reader-actions")) syncRectReads += 1;
      return { height: 48, width: 600, top: 0, left: 0, right: 600, bottom: 48 };
    };
    ui.run("const __origRenderList = renderList; renderList = function () { globalThis.__rlCount = (globalThis.__rlCount || 0) + 1; return __origRenderList.apply(this, arguments); }; globalThis.__rlCount = 0;");

    await ui.run(`openMessage("in-0", false)`);
    await settle();
    assert.equal(templateCreates, 1, "HTML email open must parse <template> only once");
    assert.equal(syncRectReads, 0, "syncReaderStickyMetrics must not read getBoundingClientRect synchronously");
    assert.equal(ui.run("globalThis.__rlCount"), 1, "fastCacheOpen unread click must run renderList only once");
    const gate = document.querySelector("#reader .remote-gate");
    assert.ok(gate && /2 remote images are blocked/.test(gate.textContent), "remote-gate must use blockedRemoteImageList");
    assert.equal(ui.run("state.emails[0].unread"), false, "unread row painted read in single pass");
    assert.equal(calls.filter((c) => c.channel === "mail:markRead").length, 1);

    flushRaf();
    assert.ok(syncRectReads >= 1, "rAF must verify sticky action-bar height");
    assert.equal(document.getElementById("reader").style.getPropertyValue("--reader-actions-height"), "48px");
    syncRectReads = 0;
    await ui.run(`openMessage("in-1", false)`);
    assert.equal(syncRectReads, 0);
    assert.equal(document.getElementById("reader").style.getPropertyValue("--reader-actions-height"), "48px");

    // 2. Concurrent setRead + failure rollback preserves prePainted priorUnread
    let releaseFirstWrite;
    const firstWriteGate = new Promise((r) => { releaseFirstWrite = r; });
    let markReadAttempt = 0;
    markReadHandler = async (payload) => {
      markReadAttempt += 1;
      if (markReadAttempt === 1) {
        await firstWriteGate;
        return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed" }] } };
      }
      return { success: false, error: "Simulated markRead failure" };
    };
    const firstWritePromise = ui.run(`setRead(state.emails[2], false)`);
    const openConcurrentPromise = ui.run(`openMessage("in-2", false)`);
    releaseFirstWrite();
    await firstWritePromise;
    await openConcurrentPromise;
    await settle();
    markReadHandler = null;
    assert.equal(markReadAttempt, 2, "concurrent openMessage must serialize after previousWrite");
    assert.equal(ui.run("state.emails[2].unread"), true, "failed concurrent prePainted setRead must roll back unread=true");
    assert.equal(ui.run("state.emails[2].isRead"), false, "failed concurrent prePainted setRead must roll back isRead=false");

    // 3. applyCachedBody lightweight diff without JSON.stringify
    const origStringify = JSON.stringify;
    let stringifyCalls = 0;
    JSON.stringify = (...a) => { stringifyCalls += 1; return origStringify(...a); };
    ui.run(`applyCachedBody({ ...state.email, bodyVersion: 3, attachments: [{ id: "a1", filename: "f.pdf", size: 10 }] });`);
    JSON.stringify = origStringify;
    assert.equal(stringifyCalls, 0, "applyCachedBody must not call JSON.stringify");

    // 3. Zero-flash folder switch (200->200): DocumentFragment replaceChildren, <=24 motion rows, scrollIntoView guard, deferred afterPaint
    let scrollCalls = 0;
    window.Element.prototype.scrollIntoView = () => { scrollCalls += 1; };
    const listEl = document.getElementById("message-list");
    let insertBeforeCalls = 0;
    let replaceChildrenCalls = 0;
    const origInsertBefore = listEl.insertBefore.bind(listEl);
    const origReplaceChildren = listEl.replaceChildren.bind(listEl);
    listEl.insertBefore = (...a) => { insertBeforeCalls += 1; return origInsertBefore(...a); };
    listEl.replaceChildren = (...a) => { replaceChildrenCalls += 1; return origReplaceChildren(...a); };
    ui.run("globalThis.__rlCount = 0; globalThis.__vacCalls = 0; const __origVac = refreshMailVacation; refreshMailVacation = function () { globalThis.__vacCalls += 1; return __origVac.apply(this, arguments); };");
    motionBatches.length = 0;
    calls.length = 0;
    let releaseCache;
    cacheGate = new Promise((r) => { releaseCache = r; });

    const switchPromise = ui.run(`selectFolder("acc-1", "ARCHIVE")`);
    assert.equal(ui.run("state.emails.length"), 200, "cached folder switch must not blank state.emails at 0ms");
    assert.equal(ui.run("globalThis.__rlCount"), 0, "must not run intermediate empty renderList before 60ms");
    releaseCache();
    cacheGate = null;
    await switchPromise;

    assert.equal(ui.run("state.emails.length"), 200);
    assert.equal(replaceChildrenCalls, 1, "scope rebuild must commit via single list.replaceChildren(fragment)");
    assert.equal(insertBeforeCalls, 0, "scope rebuild must not call list.insertBefore per row");
    assert.ok(motionBatches.length >= 1 && motionBatches[motionBatches.length - 1] <= 24, "motion.rows must cap at <= 24");
    assert.equal(ui.run("globalThis.__vacCalls"), 0, "refreshMailVacation must defer via afterPaint");

    listEl.scrollTop = 0;
    ui.run(`state.email = state.emails[0]; renderList();`);
    assert.equal(scrollCalls, 0, "scrollIntoView must skip when list.scrollTop===0 and active index===0");
    ui.run(`state.email = state.emails[10]; renderList();`);
    assert.equal(scrollCalls, 1, "scrollIntoView must run when active index > 0");

    // 4. Cold-boot parallel mail:listAccounts contract + real boot() accountsUpdated race regression
    const appSrc = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8");
    const bootBody = appSrc.slice(appSrc.indexOf("async function boot()"));
    assert.ok(bootBody.includes('api.invoke("mail:listAccounts")'));
    assert.ok(bootBody.includes('api.invoke("mail:localFolders")'));
    assert.ok(bootBody.indexOf("bootAccountsPromise") < bootBody.indexOf("Promise.allSettled(["));
    assert.ok(bootBody.includes("bootAccountsUpdated = true"));
    assert.ok(bootBody.includes("!bootAccountsUpdated && accountGen === bootAccountGenBefore"));

    async function assertBootAccountsUpdatedRace({ label, emitOnChannel, deferEmitMs = 0, eventPayload }) {
      const bootDom = new JSDOM(indexHtml, { url: "https://fixture.invalid/?role=shell" });
      const { window: bWin } = bootDom;
      const { document: bDoc } = bWin;
      const timers = new Set();
      try {
        bWin.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
        bWin.HTMLDialogElement.prototype.close = function () { this.open = false; };
        bWin.Element.prototype.scrollIntoView = function () {};
        const listeners = new Map();
        const emit = (ch, payload) => { for (const fn of listeners.get(ch) || []) fn(payload); };
        const staleAccount = {
          id: "acc-stale", email: "stale@fixture.invalid", platform: "gmail", mailTransport: "gmail_api", bodyEpoch: 1,
          folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", syncs: false }], more: [] },
        };
        const freshAccount = {
          id: "acc-fresh", email: "fresh@fixture.invalid", platform: "gmail", mailTransport: "gmail_api", bodyEpoch: 1,
          folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", syncs: false }], more: [] },
        };
        const localAcc = { id: "local", name: "Local Folders", folders: [] };
        const bootCalls = [];
        let listAccountsCount = 0;
        let savedOnboarding = null;
        let emitted = false;
        bWin.morrow = {
          on(ch, fn) {
            if (!listeners.has(ch)) listeners.set(ch, new Set());
            listeners.get(ch).add(fn);
          },
          reportUpdateReady() {},
          async invoke(channel, payload) {
            bootCalls.push(channel);
            if (!emitted && channel === emitOnChannel) {
              emitted = true;
              if (deferEmitMs > 0) {
                await new Promise((r) => { const id = setTimeout(r, deferEmitMs); timers.add(id); });
              }
              emit("mail:accountsUpdated", eventPayload(freshAccount));
            }
            if (channel === "mail:listAccounts") {
              listAccountsCount += 1;
              return { success: true, data: listAccountsCount === 1 ? [staleAccount] : [freshAccount] };
            }
            if (channel === "mail:localFolders") return { success: true, data: localAcc };
            if (channel === "mail:listSnoozed") return { success: true, data: [] };
            if (channel === "mail:listFromCache") return { success: true, data: { emails: [], total: 0, initialSyncDone: true } };
            if (channel === "mail:listProviderFolders") return { success: true, data: [] };
            if (channel === "mail:bodySyncStatus") return { success: true, data: { state: "idle" } };
            if (channel === "mail:syncStatus") return { success: true, data: { state: "idle" } };
            if (channel === "mail:listPresets") return { success: true, data: [] };
            if (channel === "mail:oauthStatus") return { success: true, data: {} };
            if (channel === "mail:listScheduled") return { success: true, data: [] };
            if (channel === "morrow:configGetOnboarding") return savedOnboarding;
            if (channel === "morrow:configSetOnboarding") { savedOnboarding = payload; return true; }
            if (channel === "morrow:configGetLayoutPanes") return "three";
            if (channel === "morrow:configGetMailView") return {};
            if (channel === "morrow:configGetMailColumnOrder") return null;
            if (channel === "morrow:configGetLook") return {};
            if (channel === "host:getUpdateState") return { status: "idle" };
            return { success: true, data: [] };
          },
        };
        const bootUi = renderer({
          window: bWin, document: bDoc, navigator: bWin.navigator, localStorage: bWin.localStorage,
          Node: bWin.Node, Event: bWin.Event, DOMParser: bWin.DOMParser, URL, URLSearchParams,
          requestAnimationFrame: (cb) => { queueMicrotask(() => cb(16)); return 1; },
          cancelAnimationFrame: () => {},
          setTimeout: (fn, ms) => { const id = setTimeout(fn, ms); id.unref(); timers.add(id); return id; },
          setInterval: (fn, ms) => { const id = setInterval(fn, ms); id.unref(); timers.add(id); return id; },
          clearTimeout: (id) => { timers.delete(id); clearTimeout(id); },
          clearInterval: (id) => { timers.delete(id); clearInterval(id); },
        });
        bootUi.run(sanitizerSrc);
        bootUi.run(tableColsSrc);
        bootUi.run(`
          globalThis.__bootLoadAccountsCalls = [];
          const __origLoadAccounts = loadAccounts;
          loadAccounts = function (preferredId, supplied, options) {
            globalThis.__bootLoadAccountsCalls.push({
              hasSupplied: supplied !== undefined,
              initialBoot: Boolean(options && options.initialBoot),
            });
            return __origLoadAccounts.apply(this, arguments);
          };
        `);
        await bootUi.run("boot()");
        await settle();
        const laCalls = bootUi.run("globalThis.__bootLoadAccountsCalls");
        assert.ok(
          laCalls.some((c) => c.initialBoot && !c.hasSupplied),
          `${label}: boot() must fall back to loadAccounts(undefined, undefined, { initialBoot: true })`
        );
        assert.ok(listAccountsCount >= 2, `${label}: boot() must re-fetch mail:listAccounts instead of reusing stale snapshot`);
        assert.equal(bootUi.run("state.accounts.length"), 1, `${label}: state.accounts must be populated`);
        assert.equal(bootUi.run("state.accounts[0].id"), "acc-fresh", `${label}: state.accounts must reflect fresh account`);
        assert.equal(bootUi.run("state.localAccount && state.localAccount.id"), "local", `${label}: Local Folders must be loaded`);
        assert.ok(bootCalls.includes("mail:listSnoozed"), `${label}: loadSnoozed() must run during initialBoot`);
        assert.ok(bootCalls.includes("mail:listFromCache"), `${label}: loadList() must run during initialBoot`);
        assert.equal(bDoc.getElementById("setup-guide").open, false, `${label}: startSetupGuide() must not open with empty accounts`);
        assert.equal(savedOnboarding && savedOnboarding.status, "existing", `${label}: onboarding must record existing accounts`);
      } finally {
        for (const id of timers) { clearTimeout(id); clearInterval(id); }
        bootDom.window.close();
      }
    }

    await assertBootAccountsUpdatedRace({
      label: "accountsUpdated without accounts during Promise.allSettled",
      emitOnChannel: "morrow:configGetMailView",
      eventPayload: () => ({ scheduledUpdated: true }),
    });
    await assertBootAccountsUpdatedRace({
      label: "accountsUpdated with accounts during Promise.allSettled",
      emitOnChannel: "morrow:configGetMailView",
      eventPayload: (freshAccount) => ({ accounts: [freshAccount] }),
    });
    await assertBootAccountsUpdatedRace({
      label: "accountsUpdated during bootLocalFoldersPromise await",
      emitOnChannel: "mail:localFolders",
      deferEmitMs: 15,
      eventPayload: () => ({ scheduledUpdated: true }),
    });

    flushRaf();
    await settle();
    assert.ok(ui.run("globalThis.__vacCalls") >= 1, "refreshMailVacation runs after paint");

    // 5. Mail List Engine push-delta O(N) single-pass batch removal & incremental Map eviction (5,000 rows, 200 removals + 100 flags)
    function buildDeltaRows(count) {
      const baseMs = Date.UTC(2026, 11, 25, 10, 0, 0);
      const rows = new Array(count);
      for (let i = 0; i < count; i += 1) {
        rows[i] = {
          id: `d-${i}`,
          accountId: "acct-1",
          folderId: "INBOX",
          threadId: `th-${Math.floor(i / 4)}`,
          subject: `Delta Subject ${i}`,
          from: `Sender ${i % 40} <s${i % 40}@fixture.invalid>`,
          to: ["me@fixture.invalid"],
          date: new Date(baseMs - i * 1000).toISOString(),
          unread: true,
          isRead: false,
          isStarred: true,
          replied: false,
          forwarded: false,
        };
      }
      return rows;
    }

    // Legacy O(K*N) per-item splice + double syncEmails reference model for same-CPU speedup verification
    function runLegacyPushDeltaModel(emails, state, engine, removedIds, flags, unreadOnly) {
      const legacyRemove = (id) => {
        const idKey = String(id);
        let idx = -1;
        for (let i = 0; i < emails.length; i += 1) {
          const item = emails[i];
          if (item && String(item.id) === idKey && (!item.accountId || item.accountId === "acct-1")) {
            idx = i;
            break;
          }
        }
        if (idx >= 0) {
          emails.splice(idx, 1);
          state.listTotal = Math.max(0, state.listTotal - 1);
          engine.invalidate();
          return true;
        }
        return false;
      };
      let removedCount = 0;
      for (let i = 0; i < removedIds.length; i += 1) {
        if (legacyRemove(removedIds[i])) removedCount += 1;
      }
      if (removedCount > 0) engine.syncEmails(emails);
      let filterRemovedCount = 0;
      let patchedCount = 0;
      for (let i = 0; i < flags.length; i += 1) {
        const item = flags[i];
        const existing = engine.byId(item.id, "acct-1");
        if (!existing) continue;
        if (unreadOnly && item.unread === false) {
          if (legacyRemove(item.id)) filterRemovedCount += 1;
          continue;
        }
        existing.unread = !!item.unread;
        existing.isRead = !item.unread;
        existing.isStarred = !!item.isStarred;
        patchedCount += 1;
      }
      if (filterRemovedCount > 0) engine.syncEmails(emails);
      return { removedCount, filterRemovedCount, patchedCount };
    }

    const benchRemovedIds = Array.from({ length: 200 }, (_, i) => `d-${i * 17 + 3}`);
    const benchFlags = Array.from({ length: 100 }, (_, i) => ({
      id: `d-${i * 19 + 5}`,
      unread: false,
      isStarred: false,
    }));

    function measurePushDeltaBench(unreadOnly) {
      const warmup = 3;
      const measured = 12;
      let legacyMs = 0;
      let optimizedMs = 0;
      let syncCallsPerDelta = 0;
      let spliceCallsPerDelta = 0;
      for (let iter = 0; iter < warmup + measured; iter += 1) {
        const legacyRows = buildDeltaRows(5000);
        const legacyEngine = mailListEngineModule.createMailListEngine();
        const legacyState = { emails: legacyRows, listTotal: 5000 };
        legacyEngine.syncEmails(legacyRows);
        const tLegacy0 = performance.now();
        const legacyRes = runLegacyPushDeltaModel(legacyRows, legacyState, legacyEngine, benchRemovedIds, benchFlags, unreadOnly);
        const tLegacy1 = performance.now();

        const optRows = buildDeltaRows(5000);
        const optRowsRef = optRows;
        const optEngine = mailListEngineModule.createMailListEngine();
        const optState = {
          emails: optRows,
          listTotal: 5000,
          listOffset: 0,
          sort: "date",
          sortDir: "desc",
          folderId: "INBOX",
          accountId: "acct-1",
          unreadOnly,
          starredOnly: false,
          hasMoreInCache: false,
        };
        optEngine.syncEmails(optRows);
        let syncCalls = 0;
        const origSync = optEngine.syncEmails;
        optEngine.syncEmails = (list) => { syncCalls += 1; return origSync(list); };
        let spliceCalls = 0;
        const origSplice = optRows.splice;
        optRows.splice = function (...args) { spliceCalls += 1; return origSplice.apply(this, args); };

        const tOpt0 = performance.now();
        const optRes = optEngine.applyPushDelta(
          { v: 1, accountId: "acct-1", seq: 1, kind: "patch", removedIds: benchRemovedIds, flags: benchFlags },
          { state: optState, engine: optEngine },
        );
        const tOpt1 = performance.now();
        delete optRows.splice;

        assert.equal(optRes.applied, true);
        assert.equal(optState.emails, optRowsRef, "batch removal must preserve state.emails array identity in place");
        assert.equal(optRes.removedCount, legacyRes.removedCount);
        assert.equal(optRes.filterRemovedCount, legacyRes.filterRemovedCount);
        assert.equal(optRes.patchedCount, legacyRes.patchedCount);
        assert.equal(optState.listTotal, legacyState.listTotal);
        assert.equal(optRows.length, legacyRows.length);
        assert.equal(spliceCalls, 0, "batch removal must not call per-item Array.prototype.splice");
        assert.ok(syncCalls <= 1, `single delta must execute <= 1 full syncEmails scan, got ${syncCalls}`);

        if (iter === 0) {
          assert.deepEqual(
            optRows.map((r) => `${r.id}:${r.unread ? 1 : 0}:${r.isStarred ? 1 : 0}`),
            legacyRows.map((r) => `${r.id}:${r.unread ? 1 : 0}:${r.isStarred ? 1 : 0}`),
            "optimized push-delta output must match legacy model row-for-row",
          );
          const refEngine = mailListEngineModule.createMailListEngine();
          refEngine.syncEmails(optRows);
          assert.equal(optEngine.emailsById.size, refEngine.emailsById.size);
          assert.equal(optEngine.emailsByScopedKey.size, refEngine.emailsByScopedKey.size);
          for (const remId of benchRemovedIds) {
            assert.equal(optEngine.byId(remId, "acct-1"), null, `removed ${remId} must be evicted from emailsByScopedKey`);
            assert.equal(optEngine.byId(remId), null, `removed ${remId} must be evicted from emailsById`);
          }
          for (let k = 0; k < 50; k += 1) {
            const th = `th-${k}`;
            assert.deepEqual(
              optEngine.byThread("acct-1", th).map((e) => e.id),
              refEngine.byThread("acct-1", th).map((e) => e.id),
              `thread bucket ${th} must match fresh syncEmails`,
            );
          }
        }
        if (iter >= warmup) {
          legacyMs += (tLegacy1 - tLegacy0);
          optimizedMs += (tOpt1 - tOpt0);
          syncCallsPerDelta = syncCalls;
          spliceCallsPerDelta = spliceCalls;
        }
      }
      const beforeAvg = legacyMs / measured;
      const afterAvg = optimizedMs / measured;
      const reductionPct = beforeAvg > 0 ? ((beforeAvg - afterAvg) / beforeAvg) * 100 : 0;
      return { beforeAvg, afterAvg, reductionPct, syncCallsPerDelta, spliceCallsPerDelta };
    }

    const stdDeltaPerf = measurePushDeltaBench(false);
    const unreadDeltaPerf = measurePushDeltaBench(true);
    assert.ok(
      stdDeltaPerf.reductionPct >= 50,
      `standard 5k push-delta must reduce latency >= 50% (before=${stdDeltaPerf.beforeAvg.toFixed(3)}ms, after=${stdDeltaPerf.afterAvg.toFixed(3)}ms, reduction=${stdDeltaPerf.reductionPct.toFixed(1)}%)`,
    );
    assert.ok(
      unreadDeltaPerf.reductionPct >= 50,
      `unreadOnly 5k push-delta must reduce latency >= 50% (before=${unreadDeltaPerf.beforeAvg.toFixed(3)}ms, after=${unreadDeltaPerf.afterAvg.toFixed(3)}ms, reduction=${unreadDeltaPerf.reductionPct.toFixed(1)}%)`,
    );
    assert.equal(stdDeltaPerf.syncCallsPerDelta, 0, "standard removal+flag delta must use incremental eviction (0 syncEmails)");
    assert.equal(unreadDeltaPerf.syncCallsPerDelta, 0, "unreadOnly removal+filter delta must use incremental eviction (0 syncEmails)");

    // 5b. Parity regressions: actionGen guard, Unread/Starred filter removal, dedup, cross-account shared-id fallback, mixed upsert <= 1 sync
    {
      const engine = mailListEngineModule.createMailListEngine();
      const baseMs = Date.UTC(2026, 11, 25, 10, 0, 0);
      const rows = [
        { id: "shared-1", accountId: "acct-1", folderId: "INBOX", threadId: "th-shared", date: new Date(baseMs).toISOString(), unread: true, isRead: false, isStarred: true },
        { id: "shared-1", accountId: "acct-2", folderId: "INBOX", threadId: "th-shared", date: new Date(baseMs - 1000).toISOString(), unread: true, isRead: false, isStarred: true },
        { id: "m-guard", accountId: "acct-1", folderId: "INBOX", threadId: "th-g", date: new Date(baseMs - 2000).toISOString(), unread: true, isRead: false, isStarred: true },
        { id: "m-star", accountId: "acct-1", folderId: "INBOX", threadId: "th-s", date: new Date(baseMs - 3000).toISOString(), unread: true, isRead: false, isStarred: true },
        { id: "m-dup", accountId: "acct-1", folderId: "INBOX", threadId: "th-d", date: new Date(baseMs - 4000).toISOString(), unread: true, isRead: false, isStarred: true },
      ];
      const rowsRef = rows;
      const state = {
        emails: rows,
        listTotal: 5,
        listOffset: 0,
        sort: "date",
        sortDir: "desc",
        folderId: "INBOX",
        accountId: "acct-1",
        allInbox: true,
        unreadOnly: false,
        starredOnly: true,
        hasMoreInCache: true,
      };
      engine.syncEmails(rows);
      let syncCount = 0;
      const origSync = engine.syncEmails;
      engine.syncEmails = (list) => { syncCount += 1; return origSync(list); };
      const removedDomKeys = [];
      const messageRows = new Map();
      const visibleMessageRows = new Map();
      for (const r of rows) {
        const el = document.createElement("div");
        el.mailMessage = r;
        const cached = { row: el, stamp: mailListEngineModule.rowRenderStamp(r, {}), starred: true };
        messageRows.set(mailListEngineModule.rowKey(r.accountId, r.id), cached);
        if (!visibleMessageRows.has(r.id)) visibleMessageRows.set(r.id, cached);
      }
      const pendingOptimistic = new Map([
        [mailListEngineModule.rowKey("acct-1", "m-guard"), { localActionGen: 10 }],
      ]);

      const r1 = engine.applyPushDelta(
        {
          v: 1,
          accountId: "acct-1",
          seq: 1,
          kind: "patch",
          actionGen: 5,
          removedIds: ["shared-1", "m-guard", "m-dup", "m-dup"],
          flags: [
            { id: "m-guard", isStarred: false, actionGen: 5 },
            { id: "m-star", isStarred: false, actionGen: 5 },
            { id: "m-dup", isStarred: false, actionGen: 5 },
          ],
        },
        {
          state,
          engine,
          messageRows,
          visibleMessageRows,
          pendingOptimisticByMessage: pendingOptimistic,
          onRemoveRow: (_row, _msg, key) => { removedDomKeys.push(key); },
        },
      );
      assert.equal(r1.applied, true);
      assert.equal(state.emails, rowsRef, "array identity must be preserved");
      assert.equal(r1.removedCount, 2, "shared-1 (acct-1) and m-dup removed once each");
      assert.equal(r1.filterRemovedCount, 1, "m-star filter-removed; m-dup already removed and not double-counted");
      assert.equal(r1.skippedOptimistic, 2, "m-guard skipped in both removedIds and flags by actionGen guard");
      assert.equal(r1.needsBackfill, true);
      assert.equal(state.listTotal, 2);
      assert.equal(syncCount, 0, "incremental eviction must not invoke full syncEmails");
      assert.deepEqual(removedDomKeys, ["acct-1\0shared-1", "acct-1\0m-dup", "acct-1\0m-star"]);
      assert.equal(engine.byId("shared-1", "acct-1"), null, "acct-1 shared-1 evicted");
      assert.equal(engine.byId("shared-1", "acct-2")?.accountId, "acct-2", "acct-2 shared-1 retained");
      assert.equal(engine.byId("shared-1")?.accountId, "acct-2", "emailsById must restore surviving acct-2 shared-1");
      assert.equal(engine.byThread("acct-1", "th-shared").length, 0, "empty acct-1 thread bucket deleted");
      assert.equal(engine.byThread("acct-2", "th-shared").length, 1, "acct-2 thread bucket preserved");
      assert.equal(engine.byId("m-guard", "acct-1")?.isStarred, true, "optimistic-guarded m-guard unchanged");

      // Mixed removal + upsert in exact-match home view uses at most 1 syncEmails call
      state.starredOnly = false;
      state.allInbox = false;
      syncCount = 0;
      const r2 = engine.applyPushDelta(
        {
          v: 1,
          accountId: "acct-1",
          seq: 2,
          kind: "patch",
          actionGen: 10,
          removedIds: ["m-guard"],
          upserted: [{ id: "m-new", accountId: "acct-1", folderId: "INBOX", threadId: "th-new", date: new Date(baseMs + 5000).toISOString(), unread: true, isRead: false, isStarred: false }],
        },
        { state, engine, messageRows, visibleMessageRows, pendingOptimisticByMessage: pendingOptimistic },
      );
      assert.equal(r2.applied, true);
      assert.equal(r2.removedCount, 1);
      assert.equal(r2.upsertedCount, 1);
      assert.ok(syncCount <= 1, `mixed removal+upsert delta must run <= 1 syncEmails, got ${syncCount}`);
      assert.equal(engine.byId("m-guard", "acct-1"), null);
      assert.equal(engine.byId("m-new", "acct-1")?.id, "m-new");
      assert.equal(engine.byThread("acct-1", "th-new").length, 1);
    }

    window.Element.prototype.getBoundingClientRect = origRect;
    document.createElement = origCreate;
    console.log(
      `check-reader-list-perf: OK (1-parse HTML, 0 sync sticky rect, 1x renderList click, 0 JSON.stringify applyCachedBody, 1x replaceChildren 200-row switch, <=24 motion, scrollIntoView guard, parallel boot, pushDelta5k std=${stdDeltaPerf.beforeAvg.toFixed(2)}ms->${stdDeltaPerf.afterAvg.toFixed(2)}ms [-${stdDeltaPerf.reductionPct.toFixed(1)}%], unread=${unreadDeltaPerf.beforeAvg.toFixed(2)}ms->${unreadDeltaPerf.afterAvg.toFixed(2)}ms [-${unreadDeltaPerf.reductionPct.toFixed(1)}%], syncCalls=${stdDeltaPerf.syncCallsPerDelta}/${unreadDeltaPerf.syncCallsPerDelta})`,
    );
  } finally {
    f.dom.window.close();
  }
})();
