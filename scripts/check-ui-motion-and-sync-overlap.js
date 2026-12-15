// Offline CSS/JSDOM regressions for Sync/Fetch dropdown layering, mutual exclusion, and UI motion/reduced-motion states.
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const tick = () => new Promise((resolve) => setImmediate(resolve));

function createShellFixture({ reducedMotion = false } = {}) {
  const rendererRoot = path.join(root, "renderer");
  const dom = new JSDOM(fs.readFileSync(path.join(rendererRoot, "index.html"), "utf8"), {
    url: "https://fixture.invalid",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  const { window } = dom;
  const { document } = window;
  let reduced = !!reducedMotion;
  const listeners = new Set();

  window.matchMedia = (query) => ({
    get matches() {
      return query.includes("prefers-reduced-motion") ? reduced : false;
    },
    media: query,
    addEventListener: (_type, fn) => listeners.add(fn),
    removeEventListener: (_type, fn) => listeners.delete(fn),
    addListener: (fn) => listeners.add(fn),
    removeListener: (fn) => listeners.delete(fn),
  });
  window.morrow = { on() {}, invoke: async () => null };
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.requestAnimationFrame = (fn) => setTimeout(fn, 0);
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => dialog.setAttribute("open", "");
    dialog.close = () => {
      dialog.removeAttribute("open");
      dialog.dispatchEvent(new window.Event("close"));
    };
  }

  const context = dom.getInternalVMContext();
  const run = (code) => vm.runInContext(code, context);
  const { readScriptManifest, scriptsForRole } = require("../renderer/window-scripts");
  for (const file of scriptsForRole("main", readScriptManifest(document))) {
    if (file === "./app.js") continue;
    run(fs.readFileSync(path.resolve(rendererRoot, file), "utf8"));
  }
  run(fs.readFileSync(path.join(rendererRoot, "app.js"), "utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""));

  return {
    dom,
    window,
    document,
    run,
    setReducedMotion(next) {
      reduced = !!next;
      for (const fn of listeners) fn({ matches: reduced });
    },
    close: () => dom.window.close(),
  };
}

function checkStylesheetContracts() {
  const css = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8");
  assert.match(css, /\.mail-view-control\s*\{[^}]*z-index:\s*2\s*;/, "Closed mail-view-control must not sit above Sync dropdown");
  assert.match(css, /\.mail-view-control:has\(\.mail-view-menu:not\(\[hidden\]\)\),\s*\.mail-view-control\.is-open\s*\{\s*z-index:\s*16\s*;\s*\}/);
  assert.match(css, /#list-refresh-slot \.sync-slot:not\(\.is-body-sync-suppressed\):is\(:hover,\s*:focus-within\):has\(>\s*\.body-sync:not\(\[hidden\]\)\)\s*\{\s*z-index:\s*15\s*;\s*\}/);
  assert.match(css, /\.list-tools:has\(\.mail-view-menu:not\(\[hidden\]\)\) \.sync-slot > \.body-sync/);
  assert.match(css, /width:\s*min\(340px,\s*calc\(100cqw - 16px\),\s*calc\(var\(--list,\s*360px\) - 28px\)\)/);
  assert.match(css, /@keyframes morrow-btn-tap/);
  assert.match(css, /@keyframes morrow-busy-shimmer/);
  assert.match(css, /@keyframes morrow-dropdown-in/);
  assert.match(css, /button:is\(\.is-syncing,\s*\.is-fetching,\s*\.is-loading,\s*\[aria-busy="true"\]\)::after/);
  assert.match(css, /\.message-row\.is-opening \.gutter/);
  assert.match(css, /\.row-opening-spin\s*\{/);
  assert.match(css, /@media \(prefers-reduced-motion: reduce\)[\s\S]*button\.is-syncing svg[\s\S]*animation:\s*none !important/);
  assert.equal(css.includes(":not([data-motion])"), false, "CSS must gate motion fallbacks via :root:not([data-motion-js]), not transient :not([data-motion])");
  assert.equal(css.includes("#side-mail #compose-open:active { transform: scale(0.98); }"), false, "Duplicate #compose-open:active transform must be removed");
  assert.match(css, /:root:not\(\[data-motion-js\]\)\s+\.mail-view-menu:not\(\[hidden\]\)/);
  assert.match(css, /:root:not\(\[data-motion-js\]\)\s+button\.is-btn-activated:not\(:disabled\)/);
  assert.match(css, /:root:not\(\[data-motion-js\]\)\s+#undo-details-popover:not\(\[hidden\]\)/);
  assert.match(css, /#reader\[aria-busy="true"\]:has\(>\s*\.body-pending\)/);
  assert.match(css, /\.fold-panel\s*\{[^}]*position:\s*relative;/);
  assert.match(css, /\.fold-loading\s*\{[^}]*position:\s*absolute;[^}]*pointer-events:\s*none;/);
  assert.match(css, /#attachment-preview-stage\s+\.stage-busy\s*\{[^}]*position:\s*absolute;[^}]*pointer-events:\s*none;/);
  assert.match(css, /#message-list\s*>\s*\.body-pending\.list-pending\s*\{[^}]*95ms backwards;/);
  assert.match(css, /button\.folder-twist svg\s*\{[^}]*transition:\s*transform 150ms var\(--ease-out\);/);
  assert.match(css, /\.rail-btn\s*\{[^}]*transition:/);
  assert.match(css, /button\.chip\s*\{[^}]*transition:/);
  assert.match(css, /\.selection-bar\s*\{[^}]*transition:/);
  assert.match(css, /#notice\s*\{[^}]*transition:/);
  assert.match(css, /@media \(prefers-reduced-motion: reduce\)[\s\S]*\.fold-loading[\s\S]*\.stage-busy[\s\S]*animation:\s*none !important/);
}

async function run() {
  checkStylesheetContracts();

  const f = createShellFixture({ reducedMotion: false });
  try {
    f.run(`
      wire();
      state.view = 'mail';
      state.accountId = 'a';
      state.folderId = 'INBOX';
      state.accounts = [{
        id: 'a',
        email: 'a@fixture.invalid',
        platform: 'imap',
        folders: { primary: [{ id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', chip: true }], more: [] }
      }];
      paintSyncControl();
      paintBodySyncStatus();
    `);

    const doc = f.document;
    const syncControl = doc.getElementById("sync-control");
    const refreshBtn = doc.getElementById("refresh");
    const viewControl = doc.getElementById("mail-view-control");
    const viewOpen = doc.getElementById("mail-view-open");
    const viewMenu = doc.getElementById("mail-view-menu");

    // 1. Mutual exclusion between #mail-view-menu and #body-sync.
    viewOpen.click();
    assert.equal(viewMenu.hidden, false);
    assert.equal(viewOpen.getAttribute("aria-expanded"), "true");
    assert.equal(viewControl.classList.contains("is-open"), true);
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), true);

    syncControl.dispatchEvent(new f.window.Event("pointerenter"));
    assert.equal(viewMenu.hidden, true);
    assert.equal(viewOpen.getAttribute("aria-expanded"), "false");
    assert.equal(viewControl.classList.contains("is-open"), false);
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), false);

    // Escape inside #sync-control suppresses #body-sync until pointer leaves, including focus on #body-sync-scroll (Scenario A) & hover+focus on #refresh (Scenario B).
    const bodySyncScroll = doc.getElementById("body-sync-scroll");
    bodySyncScroll.tabIndex = 0;
    bodySyncScroll.focus();
    syncControl.dispatchEvent(new f.window.FocusEvent("focusin", { bubbles: true }));
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), false);
    bodySyncScroll.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    assert.equal(doc.activeElement, refreshBtn, "Escape from body-sync-scroll returns focus to #refresh");
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), true, "Synchronous focusin on #refresh must not undo Escape suppression");
    syncControl.dispatchEvent(new f.window.FocusEvent("focusout", { bubbles: true, relatedTarget: doc.body }));
    refreshBtn.blur();
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), false);

    // Scenario B: #refresh hovered + focused when Escape is pressed.
    const origMatches = syncControl.matches.bind(syncControl);
    let simulatedHover = true;
    syncControl.matches = (sel) => (sel === ":hover" ? simulatedHover : origMatches(sel));
    refreshBtn.focus();
    syncControl.dispatchEvent(new f.window.FocusEvent("focusin", { bubbles: true }));
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), false);
    refreshBtn.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), true, "Hovering during Escape blur must keep #body-sync suppressed");
    simulatedHover = false;
    syncControl.dispatchEvent(new f.window.Event("pointerleave"));
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), false);
    syncControl.matches = origMatches;

    // 2. Click pulse & reduced-motion behavior.
    assert.equal(doc.documentElement.dataset.motionJs, "1");
    const pulseBtn = doc.getElementById("compose-open");
    assert.equal(f.window.morrowMotion.reduced(), false);
    pulseBtn.click();
    await new Promise((r) => setTimeout(r, 35));
    assert.equal(pulseBtn.classList.contains("is-btn-activated"), true);

    // pointerdown -> pointerup without click must trigger releasePressButton and clear data-motion.
    viewOpen.dispatchEvent(new f.window.Event("pointerdown", { bubbles: true }));
    const downToken = viewOpen.dataset.motion;
    assert.ok(downToken);
    viewOpen.dispatchEvent(new f.window.Event("pointerup", { bubbles: true }));
    await new Promise((r) => setTimeout(r, 80));
    assert.notEqual(viewOpen.dataset.motion, downToken);
    await new Promise((r) => setTimeout(r, 250));
    assert.equal(viewOpen.dataset.motion, undefined);

    const rowBtn = doc.createElement("button");
    rowBtn.type = "button";
    rowBtn.className = "message";
    doc.body.appendChild(rowBtn);
    f.window.morrowMotion.pulse(rowBtn);
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(rowBtn.classList.contains("is-btn-activated"), false, "Mail row buttons must not scale-pulse");

    f.setReducedMotion(true);
    assert.equal(f.window.morrowMotion.reduced(), true);
    assert.equal(pulseBtn.classList.contains("is-btn-activated"), false, "Reduced motion clears active button pulse");
    viewOpen.click();
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(viewOpen.classList.contains("is-btn-activated"), false, "Reduced motion suppresses new button pulses");
    f.run("closeMailViewMenu()");

    // 3. Busy / fetching states across async refresh, AI fetch/test, OOO, log, scheduled, and Agent.
    let resolvePending;
    f.run(`
      state.allInbox = true;
      loadList = () => new Promise((resolve) => { globalThis.__doneList = resolve; });
      api.invoke = (ch) => new Promise((resolve) => { globalThis.__doneAi = resolve; });
      call = () => new Promise((resolve) => { globalThis.__doneCall = resolve; });
    `);

    const pRefresh = f.run("refresh()");
    await tick();
    assert.equal(refreshBtn.classList.contains("is-fetching"), true);
    assert.equal(refreshBtn.getAttribute("aria-busy"), "true");
    f.run("globalThis.__doneList()");
    await pRefresh;
    assert.equal(refreshBtn.classList.contains("is-fetching"), false);
    assert.equal(refreshBtn.getAttribute("aria-busy"), "false");

    const aiFetch = doc.getElementById("ai-fetch");
    const pAiFetch = f.run("fetchAiModels()");
    await tick();
    assert.equal(aiFetch.classList.contains("is-fetching"), true);
    assert.equal(aiFetch.getAttribute("aria-busy"), "true");
    f.run("globalThis.__doneAi({ ok: true, models: ['gpt-test'] })");
    await pAiFetch;
    assert.equal(aiFetch.classList.contains("is-fetching"), false);
    assert.equal(aiFetch.getAttribute("aria-busy"), "false");

    const aiTest = doc.getElementById("ai-test");
    const pAiTest = f.run("testAiConnection()");
    await tick();
    assert.equal(aiTest.classList.contains("is-loading"), true);
    assert.equal(aiTest.getAttribute("aria-busy"), "true");
    f.run("globalThis.__doneAi({ ok: true, preview: 'ok' })");
    await pAiTest;
    assert.equal(aiTest.classList.contains("is-loading"), false);
    assert.equal(aiTest.getAttribute("aria-busy"), "false");

    const logBtn = doc.getElementById("log-refresh");
    const pLog = f.run("readSupportLog()");
    await tick();
    assert.equal(logBtn.classList.contains("is-fetching"), true);
    assert.equal(logBtn.getAttribute("aria-busy"), "true");
    f.run("globalThis.__doneCall({ lines: [] })");
    await pLog;
    assert.equal(logBtn.classList.contains("is-fetching"), false);
    assert.equal(logBtn.getAttribute("aria-busy"), "false");

    f.run("setAgentBusy(true)");
    assert.equal(doc.getElementById("agent-send").classList.contains("is-loading"), true);
    assert.equal(doc.getElementById("agent-send").getAttribute("aria-busy"), "true");
    assert.equal(doc.getElementById("agent-triage").classList.contains("is-loading"), true);
    f.run("setAgentBusy(false)");
    assert.equal(doc.getElementById("agent-send").classList.contains("is-loading"), false);
    assert.equal(doc.getElementById("agent-send").getAttribute("aria-busy"), "false");

    // 4. Instant & delayed openMessage spinner, list-row loading indicator, and stale gen cancellation.
    assert.equal(typeof f.window.morrowMotion.menuIn, "function");
    f.setReducedMotion(false);
    f.run(`
      state.allInbox = false;
      state.folderId = 'INBOX';
      state.prefs.conversation = true;
      state.emails = [
        { id: 'm-new', accountId: 'a', folderId: 'INBOX', from: 'new@fixture.invalid', subject: 'Brand New', hasBody: false },
        { id: 'm-cached', accountId: 'a', folderId: 'INBOX', from: 'cached@fixture.invalid', subject: 'Cached Header', hasBody: true, bodyComplete: true },
        { id: 'm-other', accountId: 'a', folderId: 'INBOX', from: 'other@fixture.invalid', subject: 'Switched Target', hasBody: true, bodyComplete: true },
      ];
      state.listTotal = 3;
      globalThis.__openCalls = {};
      call = (channel, payload) => {
        if (channel === 'mail:openEmail') {
          return new Promise((resolve) => { globalThis.__openCalls[payload.emailId] = resolve; });
        }
        if (channel === 'mail:listThreadMessages') {
          return new Promise((resolve) => { globalThis.__openCalls['thread:' + payload.emailId] = resolve; });
        }
        return [];
      };
      renderList();
    `);

    // 4a. Newly arrived message without body shows reader spinner & row spinner immediately.
    const pNew = f.run("openMessage('m-new', false, false, true)");
    await tick();
    const newRow = doc.querySelector('.message-row[data-email-id="m-new"]');
    assert.equal(doc.querySelector("#reader")?.getAttribute("aria-busy"), "true");
    assert.ok(doc.querySelector("#reader .body-pending .page-busy-spin"));
    assert.equal(newRow.classList.contains("is-opening"), true);
    assert.equal(newRow.querySelector("button.message").getAttribute("aria-busy"), "true");
    assert.ok(newRow.querySelector(".row-opening-spin"));
    f.run("globalThis.__openCalls['m-new']({ email: { id: 'm-new', accountId: 'a', folderId: 'INBOX', subject: 'Brand New', from: 'new@fixture.invalid', textBody: 'Loaded body', bodyComplete: true }, threadMessages: [] })");
    await pNew;
    assert.equal(doc.querySelector("#reader .body-pending"), null);
    assert.equal(doc.querySelector("#reader")?.hasAttribute("aria-busy"), false);
    assert.equal(newRow.classList.contains("is-opening"), false);
    assert.equal(newRow.querySelector(".row-opening-spin"), null);

    // 4b. Listed message with hasBody=true shows row indicator immediately, waits ~95ms before replacing reader, then paints spinner on slow IPC.
    const pCached = f.run("openMessage('m-cached', false, false, true)");
    await tick();
    const cachedRow = doc.querySelector('.message-row[data-email-id="m-cached"]');
    assert.equal(cachedRow.classList.contains("is-opening"), true);
    assert.ok(cachedRow.querySelector(".row-opening-spin"));
    assert.equal(doc.querySelector("#reader .body-pending"), null, "Must not flash reader spinner before delay on cached header");
    await new Promise((r) => setTimeout(r, 120));
    assert.ok(doc.querySelector("#reader .body-pending .page-busy-spin"), "Reader spinner appears automatically when open exceeds threshold");
    f.run("globalThis.__openCalls['m-cached']({ email: { id: 'm-cached', accountId: 'a', folderId: 'INBOX', subject: 'Cached Header', from: 'cached@fixture.invalid', textBody: 'Slow cached body', bodyComplete: true, threadId: 'th-slow' } })");
    await tick();
    assert.ok(doc.querySelector("#reader .body-pending .page-busy-spin"), "Spinner stays visible while thread listing finishes");
    f.run("globalThis.__openCalls['thread:m-cached']([])");
    await pCached;
    assert.equal(doc.querySelector("#reader .body-pending"), null);
    assert.equal(cachedRow.classList.contains("is-opening"), false);
    assert.equal(f.run("state.email.id"), "m-cached");

    // 4c. Switching messages before 95ms cancels old timer cleanly and ignores stale IPC completion.
    const pSlowFirst = f.run("openMessage('m-cached', false, false, true)");
    await tick();
    const pFastSecond = f.run("openMessage('m-other', false, false, true)");
    await tick();
    f.run("globalThis.__openCalls['m-other']({ email: { id: 'm-other', accountId: 'a', folderId: 'INBOX', subject: 'Switched Target', from: 'other@fixture.invalid', textBody: 'Other body', bodyComplete: true }, threadMessages: [] })");
    await pFastSecond;
    assert.equal(f.run("state.email.id"), "m-other");
    assert.equal(f.run("pendingOpenId"), "");
    await new Promise((r) => setTimeout(r, 120));
    assert.equal(doc.querySelector("#reader .body-pending"), null, "Cancelled timer must never clobber switched message");
    f.run("globalThis.__openCalls['m-cached']({ email: { id: 'm-cached', accountId: 'a', folderId: 'INBOX', subject: 'Cached Header', textBody: 'Stale' }, threadMessages: [] })");
    await pSlowFirst;
    assert.equal(f.run("state.email.id"), "m-other", "Stale open completion must not overwrite current message");

    // 5. Brain Compose busy/error isolation: load() failure clears is-fetching, save() does not spin refresh, refresh() clears cleanly on failure & success.
    const bcRefresh = doc.getElementById("brain-compose-refresh");
    const bcForm = doc.getElementById("brain-compose-form");
    f.run("morrowBrainCompose.wire()");
    let rejectBcLoad;
    f.window.__bcApi = {
      accounts: () => [{ id: "a", email: "a@fixture.invalid", senderName: "A" }],
      selectedId: () => "a",
      call: (ch) => {
        if (ch === "emailBrain:getComposeSettings") return new Promise((_, rej) => { rejectBcLoad = rej; });
        return Promise.resolve({ accounts: {}, ccByDomain: {}, bccByDomain: {} });
      },
    };
    const pBcFail = f.run("morrowBrainCompose.load(window.__bcApi)");
    await tick();
    assert.equal(bcRefresh.classList.contains("is-fetching"), true);
    assert.equal(bcRefresh.getAttribute("aria-busy"), "true");
    rejectBcLoad(new Error("Storage unavailable"));
    await pBcFail;
    assert.equal(bcRefresh.classList.contains("is-fetching"), false, "Failed brain-compose load must not leave refresh button spinning");
    assert.equal(bcRefresh.getAttribute("aria-busy"), "false");

    let resolveBcSave;
    let rejectBcRefresh;
    f.window.__bcApi.call = (ch) => {
      if (ch === "emailBrain:getComposeSettings") return Promise.resolve({ accounts: {}, ccByDomain: {}, bccByDomain: {} });
      if (ch === "emailBrain:saveComposeSettings") return new Promise((res) => { resolveBcSave = res; });
      if (ch === "mail:getComposeContext") return new Promise((_, rej) => { rejectBcRefresh = rej; });
      return Promise.resolve({});
    };
    await f.run("morrowBrainCompose.load(window.__bcApi)");
    assert.equal(bcRefresh.classList.contains("is-fetching"), false);

    bcForm.dispatchEvent(new f.window.Event("submit", { cancelable: true }));
    await tick();
    assert.equal(bcRefresh.classList.contains("is-fetching"), false, "Saving compose settings must not spin refresh button");
    assert.equal(bcRefresh.getAttribute("aria-busy"), "false");
    resolveBcSave({ accounts: {}, ccByDomain: {}, bccByDomain: {} });
    await tick();

    bcRefresh.click();
    await tick();
    assert.equal(bcRefresh.classList.contains("is-fetching"), true);
    assert.equal(bcRefresh.getAttribute("aria-busy"), "true");
    rejectBcRefresh(new Error("IMAP timeout"));
    await tick();
    assert.equal(bcRefresh.classList.contains("is-fetching"), false, "Failed From refresh must reset spinner");
    assert.equal(bcRefresh.getAttribute("aria-busy"), "false");

    // 6. Slice 2+3 offline checks: scrolled page-busy pinning, fold-panel loading, stage-busy, sameMessage 0-replay,
    //    Agent fadePane, Calendar detail menuIn + grid swapContent, and folder-twist DOM reuse.
    f.setReducedMotion(false);
    const agentPanel = doc.getElementById("agent-panel");
    agentPanel.scrollTop = 240;
    f.run('setPageBusy("agent-panel", true, "Working…")');
    const agentBusyOverlay = agentPanel.querySelector(":scope > .page-busy");
    assert.ok(agentBusyOverlay);
    assert.equal(agentBusyOverlay.style.top, "240px");
    assert.equal(agentBusyOverlay.style.height, "100%");
    agentPanel.scrollTop = 320;
    agentPanel.dispatchEvent(new f.window.Event("scroll"));
    assert.equal(agentBusyOverlay.style.top, "320px");
    f.run('setPageBusy("agent-panel", false)');
    assert.equal(agentPanel.querySelector(":scope > .page-busy"), null);

    const aiFold = doc.querySelector('#settings .fold[data-fold="ai"]');
    f.run('setSettingsFoldLoading(document.querySelector(\'#settings .fold[data-fold="ai"]\'), "Loading AI settings…")');
    assert.equal(aiFold.querySelector(":scope > .fold-loading"), null);
    assert.ok(aiFold.querySelector(":scope > .fold-panel > .fold-loading .fold-loading-spin"));
    f.run('setSettingsFoldLoading(document.querySelector(\'#settings .fold[data-fold="ai"]\'), "")');
    assert.equal(aiFold.querySelector(".fold-loading"), null);

    f.run('setAttachmentPreviewBusy(true, "Loading preview…")');
    assert.equal(doc.getElementById("attachment-preview-status").classList.contains("is-stage-busy"), true);
    assert.ok(doc.querySelector("#attachment-preview-stage > .stage-busy .page-busy-spin"));
    f.run('setAttachmentPreviewBusy(false)');
    assert.equal(doc.getElementById("attachment-preview-status").classList.contains("is-stage-busy"), false);
    assert.equal(doc.querySelector("#attachment-preview-stage > .stage-busy"), null);

    let readerSwapCalls = 0;
    let agentFadeCalls = 0;
    let calMenuCalls = 0;
    const origSwap = f.window.morrowMotion.swapContent;
    const origFade = f.window.morrowMotion.fadePane;
    const origMenuIn = f.window.morrowMotion.menuIn;
    f.window.morrowMotion.swapContent = (...args) => { readerSwapCalls += 1; return origSwap(...args); };
    f.window.morrowMotion.fadePane = (...args) => { agentFadeCalls += 1; return origFade(...args); };
    f.window.morrowMotion.menuIn = (...args) => { calMenuCalls += 1; return origMenuIn(...args); };

    f.run(`
      state.email = { id: 'msg-1', accountId: 'a', folderId: 'INBOX', bodyEpoch: 1, subject: 'Hi', from: 'a@fixture.invalid', textBody: 'Body', isStarred: false };
      renderReader(false);
    `);
    assert.ok(readerSwapCalls > 0, "!sameMessage renderReader must trigger swapContent");
    const beforeSameSwaps = readerSwapCalls;
    f.run(`
      state.email = { ...state.email, isStarred: true };
      renderReader(false);
    `);
    assert.equal(readerSwapCalls, beforeSameSwaps, "sameMessage update must not replay swapContent");

    f.run('loadStudio = async () => {}; showAgentTab("conversation"); showAgentTab("tools"); showAgentTab("home");');
    assert.equal(agentFadeCalls, 3, "Agent tabs must call fadePane");

    f.run('paintCalendarDetail({ id: "ev1", title: "Review", start: "2026-12-15T10:00:00Z", end: "2026-12-15T11:00:00Z" }, "Work");');
    assert.equal(calMenuCalls, 1, "paintCalendarDetail must animate on show");
    f.run('paintCalendarDetail(null, "");');
    assert.equal(doc.getElementById("calendar-detail").hidden, true);

    f.window.morrowMotion.swapContent = origSwap;
    f.window.morrowMotion.fadePane = origFade;
    f.window.morrowMotion.menuIn = origMenuIn;

    console.log("ui-motion-and-sync-overlap-ok");
  } finally {
    f.close();
  }
}

if (require.main === module) {
  run().catch((error) => {
    console.error(error);
    process.exit(1);
  });
}

module.exports = { run };
