"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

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
                await new Promise((r) => { const id = setTimeout(r, deferEmitMs); id.unref(); timers.add(id); });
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

    window.Element.prototype.getBoundingClientRect = origRect;
    document.createElement = origCreate;
    console.log("check-reader-list-perf: OK (1-parse HTML, 0 sync sticky rect, 1x renderList click, 0 JSON.stringify applyCachedBody, 1x replaceChildren 200-row switch, <=24 motion, scrollIntoView guard, parallel boot)");
  } finally {
    f.dom.window.close();
  }
})();
