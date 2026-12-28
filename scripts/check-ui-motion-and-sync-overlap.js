// Offline CSS/JSDOM regressions for Sync/Fetch dropdown layering, mutual exclusion, and UI motion/reduced-motion states.
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const tick = () => new Promise((resolve) => setImmediate(resolve));

const { resolveChromiumExecutable } = require("./lib/test-chromium");

function resolvePlaywright() {
  for (const candidate of [process.env.MORROW_PLAYWRIGHT_MODULE, "playwright"].filter(Boolean)) {
    try {
      return require(candidate);
    } catch { /* try next */ }
  }
  return null;
}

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

  // UI-HOVER-HOLDOVER-1 static contracts: zero transition:all, zero hover translate: 0 -1px, GPU/paint-only button/icon transitions, bundle sync.
  const compactCss = fs.readFileSync(path.join(root, "renderer/compact-mail.css"), "utf8");
  for (const [name, sheet] of [["app.css", css], ["compact-mail.css", compactCss]]) {
    assert.equal(/transition\s*:\s*all\b/i.test(sheet), false, `${name} must never use transition: all`);
    assert.equal(/translate\s*:\s*0\s+-1px\b/i.test(sheet), false, `${name} must not shift buttons by translate: 0 -1px on hover`);
  }
  for (const block of css.match(/(?:^|\n)[^{}]*(?:button|\.rail-btn|\.btn|\.folder-icon)[^{]*\{[^}]*\}/g) || []) {
    const transMatch = block.match(/transition\s*:\s*([^;]+);/i);
    if (!transMatch) continue;
    assert.equal(
      /\b(?:width|height|padding|margin|border-width|top|left)\b/i.test(transMatch[1]),
      false,
      `Button/icon transition must stay GPU/paint-only: ${transMatch[1]}`,
    );
  }
  assert.match(css, /--motion-holdover:\s*180ms;/);
  assert.match(css, /--ease-icon-spring:\s*cubic-bezier\(0\.22,\s*1\.18,\s*0\.36,\s*1\);/);
  assert.match(css, /:root\[data-reduced-motion="1"\]/);
  assert.match(css, /:root\[data-reduced-motion="1"\]\s+button:is\(\.is-syncing,\s*\.is-fetching,\s*\.is-loading,\s*\[aria-busy="true"\]\)::after/);
  assert.match(css, /:root\[data-reduced-motion="1"\]\s+dialog::backdrop/);
  assert.match(css, /:root\[data-reduced-motion="1"\]\s+\.row-actions\s*\{[^}]*opacity:\s*1;/);
  for (const subCss of [
    "renderer/timeline.css",
    "renderer/ai-consent.css",
    "renderer/reader-links.css",
    "renderer/receipt-pdf-preview.css",
    "renderer/spam-block.css",
    "renderer/compose-draft-tools.css",
    "renderer/compose-recipient-paste.css",
  ]) {
    const subSheet = fs.readFileSync(path.join(root, subCss), "utf8");
    assert.match(subSheet, /:root\[data-reduced-motion="1"\]/, `${subCss} missing :root[data-reduced-motion="1"] parity rule`);
  }
  const motionSrc = fs.readFileSync(path.join(root, "renderer/motion-ui.js"), "utf8");
  const motionBundle = fs.readFileSync(path.join(root, "renderer/motion.bundle.js"), "utf8");
  for (const [label, pattern] of [
    ["reducedMotion", /reducedMotion/],
    ["data-reduced-motion MutationObserver", /data-reduced-motion/],
    ["0.965", /(?:^|[^\d.])0?\.965\b/],
    ["0.982", /(?:^|[^\d.])0?\.982\b/],
  ]) {
    assert.match(motionSrc, pattern, `motion-ui.js missing ${label}`);
    assert.match(motionBundle, pattern, `motion.bundle.js out of sync (missing ${label})`);
  }

  // Per-icon semantic SVG motion contracts (Issue #1412).
  const iconCss = fs.readFileSync(path.join(root, "renderer/icon-motion.css"), "utf8");
  const iconCssRules = iconCss.replace(/\/\*[\s\S]*?\*\//g, "");
  const indexHtml = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
  assert.equal(/transition\s*:\s*all\b/i.test(iconCssRules), false, "icon-motion.css must never use transition: all");
  assert.equal(/will-change\s*:/i.test(iconCssRules), false, "icon-motion.css must not set persistent will-change");
  assert.equal(/\binfinite\b/i.test(iconCssRules), false, "icon-motion.css must not contain infinite animation loops");
  assert.equal(/transition[^;]*\b(?:width|height|padding|margin|border-width|top|left)\b/i.test(iconCssRules), false, "icon-motion.css transitions must stay GPU/paint-only");
  assert.match(iconCss, /@media \(prefers-reduced-motion: reduce\)/, "icon-motion.css missing prefers-reduced-motion kill switch");
  assert.match(iconCss, /:root\[data-reduced-motion="1"\]/, "icon-motion.css missing data-reduced-motion kill switch");
  assert.match(iconCss, /transform-box:\s*view-box;/, "icon-motion.css must default animated parts to view-box");
  assert.match(css, /svg:not\(\.ico\)/, "app.css must narrow legacy whole-SVG hover zoom to svg:not(.ico)");
  assert.match(indexHtml, /<link rel="stylesheet" href="\.\/icon-motion\.css"\s*\/>/, "index.html must link ./icon-motion.css");
  for (const tag of indexHtml.match(/<svg[^>]*>/g) || []) {
    assert.equal(/\sstyle=/i.test(tag), false, `Inline style forbidden on <svg>: ${tag}`);
    if (/\bico\b/.test(tag)) {
      assert.match(tag, /viewBox="0 0 24 24"/, `svg.ico must use viewBox="0 0 24 24": ${tag}`);
      assert.match(tag, /aria-hidden="true"/, `svg.ico must set aria-hidden="true": ${tag}`);
    }
  }
  assert.equal(/class="[^"]*\bico-p\b[^"]*"[^>]*\sstyle=/i.test(indexHtml), false, "Inline style forbidden on .ico-p elements");
  assert.match(indexHtml, /id="compose-send"[\s\S]{0,400}class="ico ico-send"/, "#compose-send must include paper-plane .ico-send SVG");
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

    // App-level data-reduced-motion="1" toggle also short-circuits morrowMotion.reduced(),
    // immediately clears in-flight [data-motion] / .is-btn-activated via MutationObserver, and suppresses new pulses.
    f.setReducedMotion(false);
    assert.equal(f.window.morrowMotion.reduced(), false);
    pulseBtn.click();
    await new Promise((r) => setTimeout(r, 35));
    assert.equal(pulseBtn.classList.contains("is-btn-activated"), true);
    const liveProbe = doc.createElement("div");
    liveProbe.dataset.motion = "999";
    doc.body.appendChild(liveProbe);
    doc.documentElement.dataset.reducedMotion = "1";
    await tick();
    assert.equal(f.window.morrowMotion.reduced(), true, "data-reduced-motion=1 must enable reduced()");
    assert.equal(liveProbe.dataset.motion, undefined, "data-reduced-motion=1 MutationObserver must clear active [data-motion]");
    assert.equal(pulseBtn.classList.contains("is-btn-activated"), false, "data-reduced-motion=1 MutationObserver must clear .is-btn-activated");
    liveProbe.remove();
    viewOpen.click();
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(viewOpen.classList.contains("is-btn-activated"), false, "data-reduced-motion=1 suppresses button pulse");
    assert.equal(viewOpen.dataset.motion, undefined, "data-reduced-motion=1 starts no WAAPI token");
    f.run("closeMailViewMenu()");
    delete doc.documentElement.dataset.reducedMotion;
    assert.equal(f.window.morrowMotion.reduced(), false);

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

    // 5b. Brain Compose refresh() finally/syncAccounts guard:
    //     (a) failed refresh + account change + invalid unsaved form must not throw unhandled or overwrite primary error;
    //     (b) succeeded refresh + finally syncAccounts() failure must surface the error without unhandled rejection;
    //     (c) missing target account + invalid unsaved form must not throw unhandled and must disable account fields.
    {
      const bcStatus = doc.getElementById("brain-compose-status");
      const bcFrom = doc.getElementById("brain-compose-from");
      const bcAliases = doc.getElementById("brain-compose-aliases");
      const unhandled = [];
      const onUnhandled = (reason) => unhandled.push(reason);
      process.on("unhandledRejection", onUnhandled);
      try {
        // (a) Refresh fails while accounts changed and unsaved preferredFromAddress is invalid
        let bcAccounts = [{ id: "a", email: "a@fixture.invalid", senderName: "A" }];
        let rejectRefresh2;
        f.window.__bcApi.accounts = () => bcAccounts;
        f.window.__bcApi.call = (ch) => {
          if (ch === "mail:getComposeContext") return new Promise((_, rej) => { rejectRefresh2 = rej; });
          return Promise.resolve({});
        };
        bcFrom.value = "not-an-email";
        bcRefresh.click();
        await tick();
        bcAccounts = [
          { id: "a", email: "a@fixture.invalid", senderName: "A" },
          { id: "b", email: "b@fixture.invalid", senderName: "B" },
        ];
        rejectRefresh2(new Error("Provider unavailable"));
        await tick();
        assert.equal(unhandled.length, 0, "refresh() finally syncAccounts() must not throw unhandled rejection on failed refresh");
        assert.equal(bcStatus.textContent, "Provider unavailable", "finally syncAccounts() error must not overwrite original refresh error");
        assert.equal(bcStatus.classList.contains("error"), true);
        assert.equal(bcRefresh.classList.contains("is-fetching"), false);
        assert.equal(bcRefresh.getAttribute("aria-busy"), "false");
        assert.equal(bcRefresh.disabled, false);

        // (b) Refresh succeeds, but accounts changed and aliases became invalid before finally syncAccounts()
        bcFrom.value = "";
        bcAliases.value = "";
        let resolveRefresh3;
        f.window.__bcApi.call = (ch) => {
          if (ch === "mail:getComposeContext") return new Promise((res) => { resolveRefresh3 = res; });
          return Promise.resolve({});
        };
        bcRefresh.click();
        await tick();
        bcAliases.value = "alias@fixture.invalid = one = two";
        bcAccounts = [
          { id: "a", email: "a@fixture.invalid", senderName: "A-updated" },
          { id: "b", email: "b@fixture.invalid", senderName: "B" },
        ];
        resolveRefresh3({ sendAs: [] });
        await tick();
        assert.equal(unhandled.length, 0, "refresh() finally syncAccounts() must not throw unhandled rejection on succeeded refresh");
        assert.match(bcStatus.textContent, /Use one alias = CC domain per line\./, "finally syncAccounts() error must be surfaced when try succeeded");
        assert.equal(bcStatus.classList.contains("error"), true);
        assert.equal(bcRefresh.classList.contains("is-fetching"), false);
        assert.equal(bcRefresh.getAttribute("aria-busy"), "false");
        assert.equal(bcRefresh.disabled, false);

        // (c) Missing target account (!target early return) when unsaved settings fail normalization
        bcAliases.value = "";
        bcFrom.value = "not-an-email";
        f.window.__bcApi.call = (ch) => {
          if (ch === "mail:getComposeContext") return Promise.reject(new Error("Seed invalid preferredFrom"));
          return Promise.resolve({});
        };
        bcRefresh.click();
        await tick();
        bcAccounts = [];
        bcRefresh.click();
        await tick();
        assert.equal(unhandled.length, 0, "refresh() !target syncAccounts() must not throw unhandled rejection");
        assert.equal(bcStatus.classList.contains("error"), true);
        assert.equal(bcRefresh.disabled, true, "refresh button must be disabled after last account disappears");
        assert.equal(bcFrom.disabled, true, "account fields must be disabled after last account disappears");
      } finally {
        process.off("unhandledRejection", onUnhandled);
      }
    }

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

    await checkHoverHoldoverCdp();
    console.log("ui-motion-and-sync-overlap-ok");
  } finally {
    f.close();
  }
}

async function checkHoverHoldoverCdp() {
  const pw = resolvePlaywright();
  if (!pw) return;
  const rendererRoot = path.join(root, "renderer");
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://127.0.0.1").pathname;
    if (pathname === "/favicon.ico") return res.writeHead(204).end();
    const rel = pathname.replace(/^\/+/, "");
    const target = path.resolve(root, rel);
    if (!target.startsWith(root + path.sep) || !fs.existsSync(target)) return res.writeHead(404).end();
    let body = fs.readFileSync(target);
    if (target === path.join(rendererRoot, "app.js")) {
      body = body.toString("utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
    }
    const ext = path.extname(target);
    const type = ext === ".js" ? "text/javascript; charset=utf-8"
      : ext === ".css" ? "text/css; charset=utf-8"
      : ext === ".html" ? "text/html; charset=utf-8"
      : ext === ".svg" ? "image/svg+xml"
      : "application/octet-stream";
    res.setHeader("Content-Type", type);
    res.end(body);
  });
  const executablePath = resolveChromiumExecutable({ playwrightModule: pw });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}`;
  let browser;
  try {
    browser = await pw.chromium.launch({
      ...(executablePath ? { executablePath } : {}),
      headless: true,
      args: ["--no-sandbox", "--disable-dev-shm-usage"],
    });
    const context = await browser.newContext({
      viewport: { width: 1440, height: 960 },
      reducedMotion: "no-preference",
      hasTouch: false,
    });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", (e) => errors.push(`pageerror: ${e.message}`));
    page.on("console", (m) => { if (m.type() === "error") errors.push(`console.error: ${m.text()}`); });
    await page.addInitScript(() => {
      window.__clsTotal = 0;
      if (typeof PerformanceObserver === "function") {
        try {
          new PerformanceObserver((list) => {
            for (const entry of list.getEntries()) {
              if (!entry.hadRecentInput) window.__clsTotal += entry.value;
            }
          }).observe({ type: "layout-shift", buffered: true });
        } catch { /* ignore unsupported */ }
      }
      window.morrow = {
        on() { return () => {}; },
        invoke: async (channel, value) => (channel === "morrow:configSetSidebarCollapsedFolders" ? value : null),
      };
    });

    await page.goto(`${baseUrl}/renderer/index.html`);
    await page.waitForFunction(() => typeof wire === "function" && typeof window.morrowMotion === "object");

    await page.evaluate(async () => {
      wire();
      document.documentElement.style.setProperty("--list", "420px");
      document.documentElement.style.setProperty("--folders", "240px");
      state.view = "mail";
      state.accountId = "a";
      state.folderId = "INBOX";
      state.listSyncDone = true;
      state.accounts = [{
        id: "a",
        email: "alpha@fixture.invalid",
        name: "Alpha",
        platform: "imap",
        folders: {
          primary: [
            { id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 2 },
            { id: "PROJECTS", name: "Projects", path: "Projects" },
            { id: "PROJECTS/SUB", name: "Subproject", path: "Projects/Subproject", parentId: "PROJECTS" },
            { id: "ARCHIVE", name: "Archive", wellKnownName: "archive" },
            { id: "ARCHIVE/2026", name: "2026", path: "Archive/2026", parentId: "ARCHIVE" },
          ],
          more: [],
        },
      }];
      state.prefs.collapsedFolders = { a: ["ARCHIVE"] };
      writeFavoriteFolders([
        { accountId: "a", folderId: "INBOX" },
        { accountId: "a", folderId: "PROJECTS" },
      ]);
      state.emails = [
        { id: "m1", accountId: "a", folderId: "INBOX", from: "alice@fixture.invalid", to: ["alpha@fixture.invalid"], subject: "Hover motion test", date: "2026-12-19T00:00:00Z", unread: true, snippet: "Synthetic preview" },
        { id: "m2", accountId: "a", folderId: "INBOX", from: "bob@fixture.invalid", to: ["alpha@fixture.invalid"], subject: "Second row", date: "2026-12-18T00:00:00Z", unread: false, snippet: "Second row preview" },
      ];
      state.listTotal = 2;
      state.email = { ...state.emails[0], textBody: "Body text", htmlBody: '<p>Hello <a href="https://example.invalid">link</a></p>', bodyComplete: true };
      call = async (ch) => {
        if (ch === "mail:openEmail") return { email: state.email, threadMessages: [] };
        if (ch === "mail:listFromCache") return { emails: state.emails, total: 2, initialSyncDone: true };
        return [];
      };
      renderAccounts();
      renderList();
      renderReader(false);
    });
    await page.waitForTimeout(260);
    await page.mouse.move(10, 10);

    // Helper to assert C1 rest + hover invariants on a target selector and its inner icon selector.
    async function checkC1Target(btnSel, iconSel, expectedScale, expectedTranslate) {
      await page.mouse.move(10, 10);
      await page.waitForTimeout(220);
      const rest = await page.locator(btnSel).first().evaluate((el) => {
        const cs = getComputedStyle(el);
        return { duration: cs.transitionDuration, property: cs.transitionProperty };
      });
      assert.ok(rest.duration.includes("0.18s"), `${btnSel} rest transitionDuration must include 0.18s (got ${rest.duration})`);
      assert.equal(/\b(width|height|padding|margin|border-width|top|left|all)\b/.test(rest.property), false, `${btnSel} transitionProperty must be GPU/paint-only (got ${rest.property})`);

      await page.locator(btnSel).first().hover();
      await page.waitForTimeout(200);
      const hovered = await page.locator(btnSel).first().evaluate((el, icSel) => {
        const cs = getComputedStyle(el);
        const icon = el.querySelector(icSel);
        const ics = icon ? getComputedStyle(icon) : null;
        return {
          transform: cs.transform,
          translate: cs.translate,
          duration: cs.transitionDuration,
          iconFound: !!icon,
          iconScale: ics ? ics.scale : null,
          iconTranslate: ics ? ics.translate : null,
        };
      }, iconSel);
      assert.equal(hovered.transform, "none", `${btnSel} hover transform must be none`);
      assert.equal(hovered.translate, "none", `${btnSel} hover translate must be none (0px jump)`);
      assert.ok(hovered.duration.includes("0.14s"), `${btnSel} hover transitionDuration must include 0.14s (got ${hovered.duration})`);
      assert.equal(hovered.iconFound, true, `${btnSel} missing inner icon ${iconSel}`);
      assert.equal(hovered.iconScale, expectedScale, `${btnSel} inner icon scale mismatch`);
      if (expectedTranslate) {
        assert.ok(hovered.iconTranslate && hovered.iconTranslate.includes(expectedTranslate), `${btnSel} inner icon translate mismatch: ${hovered.iconTranslate}`);
      }
    }

    // Helper to assert semantic per-part .ico-p motion (or emoji .folder-icon) on hover and :focus-visible invariants.
    async function checkPartMotion(btnSel, partSel, { checkButtonTiming = true, expectAnimation = null, expectTransform = true } = {}) {
      await page.mouse.move(10, 10);
      await page.waitForTimeout(240);
      if (checkButtonTiming) {
        const rest = await page.locator(btnSel).first().evaluate((el) => {
          const cs = getComputedStyle(el);
          return { duration: cs.transitionDuration, property: cs.transitionProperty };
        });
        assert.ok(rest.duration.includes("0.18s"), `${btnSel} rest transitionDuration must include 0.18s (got ${rest.duration})`);
        assert.equal(/\b(width|height|padding|margin|border-width|top|left|all)\b/.test(rest.property), false, `${btnSel} transitionProperty must be GPU/paint-only (got ${rest.property})`);
      }
      await page.locator(btnSel).first().hover();
      await page.waitForTimeout(140);
      const hovered = await page.locator(btnSel).first().evaluate((el, pSel) => {
        const cs = getComputedStyle(el);
        const part = el.querySelector(pSel);
        const pcs = part ? getComputedStyle(part) : null;
        return {
          transform: cs.transform,
          translate: cs.translate,
          duration: cs.transitionDuration,
          partFound: !!part,
          partTransform: pcs ? pcs.transform : null,
          partAnim: pcs ? pcs.animationName : null,
        };
      }, partSel);
      assert.equal(hovered.transform, "none", `${btnSel} hover transform must be none`);
      assert.equal(hovered.translate, "none", `${btnSel} hover translate must be none (0px jump)`);
      if (checkButtonTiming) {
        assert.ok(hovered.duration.includes("0.14s"), `${btnSel} hover transitionDuration must include 0.14s (got ${hovered.duration})`);
      }
      assert.equal(hovered.partFound, true, `${btnSel} missing inner part ${partSel}`);
      if (expectAnimation) {
        assert.equal(hovered.partAnim, expectAnimation, `${btnSel} ${partSel} expected animationName=${expectAnimation}, got ${hovered.partAnim}`);
      } else if (expectTransform) {
        assert.notEqual(hovered.partTransform, "none", `${btnSel} ${partSel} expected non-none hover transform`);
      }
    }

    // C1 across rail, sidebar emoji + SVG, toolbar, selection bar, reader actions, and #refresh.is-syncing sync-spin.
    await checkPartMotion("#rail-mail", ".ico-flap");
    await checkPartMotion("#settings-open", ".ico-teeth");
    await checkC1Target('button.folder[data-folder-id="PROJECTS"]', ".folder-icon", "1.05", "1px");
    await checkPartMotion("#side-mail #compose-open", ".ico-nib", { expectAnimation: "ico-pen-write" });
    await checkPartMotion("#scheduled-open", ".ico-hand-min");
    await checkPartMotion("#mail-view-open", ".ico-divider");
    if (await page.locator("#compact-search-open").count() > 0) {
      await checkPartMotion("#compact-search-open", ".ico-lens", { expectAnimation: "ico-search-scan" });
    }
    async function checkReaderPart(action, partSel, opts) {
      const sel = `.reader-actions button[data-action="${action}"]`;
      const menuId = await page.locator(sel).first().evaluate((el) => el.closest(".compact-menu")?.id || null);
      if (menuId) {
        await page.locator(`button[aria-controls="${menuId}"]`).first().click();
        await page.waitForTimeout(160);
      }
      await checkPartMotion(sel, partSel, opts);
      if (menuId) {
        await page.keyboard.press("Escape");
        await page.waitForTimeout(160);
      }
    }
    await checkReaderPart("reply", ".ico-arrow-main");
    await checkReaderPart("trash", ".ico-lid");
    await checkReaderPart("archive", ".ico-lid");
    await checkReaderPart("star", ".ico-star-shape", { expectAnimation: "ico-star-pop" });

    await page.evaluate(() => {
      document.getElementById("list-prev").disabled = false;
    });
    await checkPartMotion("#list-prev", ".ico-head");
    await page.evaluate(() => {
      commitSelection({ ids: ["m1"], anchor: "m1" });
    });
    await page.waitForTimeout(120);
    await checkPartMotion("#selection-star", ".ico-star-shape", { expectAnimation: "ico-star-pop" });
    await page.evaluate(() => {
      commitSelection(clearListSelection());
    });
    await page.waitForTimeout(120);

    // #refresh.is-syncing must keep sync-spin active even while hovered.
    await page.evaluate(() => {
      document.getElementById("refresh").classList.add("is-syncing");
    });
    await page.locator("#refresh").hover();
    await page.waitForTimeout(120);
    const syncAnim = await page.locator("#refresh svg").evaluate((el) => getComputedStyle(el).animationName);
    assert.equal(syncAnim, "sync-spin", `#refresh.is-syncing svg must keep sync-spin (got ${syncAnim})`);
    await page.evaluate(() => {
      document.getElementById("refresh").classList.remove("is-syncing");
    });

    // Active favorite-folder hover must keep rgba(255, 255, 255, 0.16) (must not dim to 0.11); non-current favorite gets hover pill.
    const activeFavSel = 'button.favorite-folder[data-folder-id="INBOX"][aria-current="true"]';
    const inactiveFavSel = 'button.favorite-folder[data-folder-id="PROJECTS"]:not([aria-current="true"])';
    assert.equal(await page.locator(activeFavSel).count(), 1, "Expected rendered active button.favorite-folder via writeFavoriteFolders");
    assert.equal(await page.locator(inactiveFavSel).count(), 1, "Expected rendered non-current button.favorite-folder via writeFavoriteFolders");
    await page.mouse.move(10, 10);
    await page.waitForTimeout(220);
    const activeFavRestBg = await page.locator(activeFavSel).evaluate((el) => getComputedStyle(el).backgroundColor);
    assert.equal(activeFavRestBg, "rgba(255, 255, 255, 0.16)", `Active favorite rest bg mismatch: ${activeFavRestBg}`);
    await page.locator(activeFavSel).hover();
    await page.waitForTimeout(200);
    const activeFavHoverBg = await page.locator(activeFavSel).evaluate((el) => getComputedStyle(el).backgroundColor);
    assert.equal(activeFavHoverBg, activeFavRestBg, `Active favorite hover dimmed bg: ${activeFavRestBg} -> ${activeFavHoverBg}`);
    await checkC1Target(inactiveFavSel, ".folder-icon", "1.05", "1px");

    // :hover:active press-duration regression: must resolve to 0.08s (--motion-press), not 0.14s (--motion-fast).
    for (const sel of ["#mail-view-open", "#rail-calendar", "#side-mail #compose-open"]) {
      await page.mouse.move(10, 10);
      await page.waitForTimeout(120);
      const box = await page.locator(sel).first().boundingBox();
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down();
      await page.waitForTimeout(30);
      const activeDur = await page.locator(sel).first().evaluate((el) => getComputedStyle(el).transitionDuration);
      await page.mouse.move(10, 10);
      await page.mouse.up();
      await page.waitForTimeout(160);
      assert.ok(activeDur.includes("0.08s"), `${sel} :hover:active transitionDuration must resolve to 0.08s (got ${activeDur})`);
    }

    // C2: Popup holdover (#mail-view-open) vs tree aria-expanded isolation (button.folder[aria-expanded="true"]).
    await page.mouse.move(10, 10);
    await page.waitForTimeout(240);
    const restViewBg = await page.locator("#mail-view-open").evaluate((el) => getComputedStyle(el).backgroundColor);
    await page.locator("#mail-view-open").click();
    await page.mouse.move(10, 10);
    await page.waitForTimeout(260);
    const holdoverState = await page.evaluate(() => {
      const opener = document.getElementById("mail-view-open");
      const cs = getComputedStyle(opener);
      const divider = opener.querySelector(".ico-divider");
      const probe = document.createElement("div");
      probe.style.backgroundColor = "var(--control-pill-holdover)";
      document.body.appendChild(probe);
      const expectedBg = getComputedStyle(probe).backgroundColor;
      probe.remove();
      const expandedFolder = document.querySelector('button.folder[aria-expanded="true"]:not([aria-current="true"])');
      return {
        expanded: opener.getAttribute("aria-expanded"),
        bg: cs.backgroundColor,
        expectedBg,
        transform: cs.transform,
        translate: cs.translate,
        dividerTransform: divider ? getComputedStyle(divider).transform : null,
        treeFolderFound: !!expandedFolder,
        treeFolderBg: expandedFolder ? getComputedStyle(expandedFolder).backgroundColor : null,
      };
    });
    assert.equal(holdoverState.expanded, "true");
    assert.equal(holdoverState.transform, "none");
    assert.equal(holdoverState.translate, "none");
    assert.equal(holdoverState.bg, holdoverState.expectedBg, `Popup holdover bg ${holdoverState.bg} !== ${holdoverState.expectedBg}`);
    assert.notEqual(holdoverState.bg, restViewBg);
    assert.notEqual(holdoverState.dividerTransform, "none", "Popup holdover must keep #mail-view-open .ico-divider poised");
    assert.equal(holdoverState.treeFolderFound, true, "Expected expanded non-current tree folder");
    assert.equal(holdoverState.treeFolderBg, "rgba(0, 0, 0, 0)", "Expanded tree folder must not trigger popup holdover");

    await page.keyboard.press("Escape");
    await page.mouse.move(10, 10);
    await page.waitForTimeout(260);
    const afterEscape = await page.locator("#mail-view-open").evaluate((el) => ({
      expanded: el.getAttribute("aria-expanded"),
      bg: getComputedStyle(el).backgroundColor,
    }));
    assert.equal(afterEscape.expanded, "false");
    assert.notEqual(afterEscape.bg, holdoverState.bg, "Escape must release popup holdover highlight");
    await page.locator("#mail-view-open").evaluate((el) => el.blur());
    await page.waitForTimeout(260);
    const afterBlurBg = await page.locator("#mail-view-open").evaluate((el) => getComputedStyle(el).backgroundColor);
    assert.equal(afterBlurBg, restViewBg, "Bluring closed opener must return to rest background");

    // C3: Zero Layout Shift & getBoundingClientRect invariance across before-hover, hover, pointerdown, and settled pointerup.
    await page.evaluate(() => { window.__clsTotal = 0; });
    for (const [sel, siblingSel] of [
      ["#rail-calendar", "#rail-brain"],
      ['button.folder[data-folder-id="PROJECTS"]', 'button.folder[data-folder-id="ARCHIVE"]'],
      ["#mail-view-open", "#refresh"],
      ['.reader-actions button[data-action="reply"]', '.reader-actions button[data-action="forward"]'],
    ]) {
      await page.mouse.move(10, 10);
      await page.waitForTimeout(220);
      const readGeom = () => page.evaluate(([s, sib]) => {
        const el = document.querySelector(s);
        const neighbor = document.querySelector(sib);
        const r = el.getBoundingClientRect();
        const nr = neighbor.getBoundingClientRect();
        return { w: r.width, h: r.height, ow: el.offsetWidth, oh: el.offsetHeight, nx: nr.x, ny: nr.y };
      }, [sel, siblingSel]);
      const g0 = await readGeom();
      await page.locator(sel).first().hover();
      await page.waitForTimeout(180);
      const g1 = await readGeom();
      assert.ok(Math.abs(g1.w - g0.w) < 0.01 && Math.abs(g1.h - g0.h) < 0.01, `${sel} hover changed rect: ${JSON.stringify([g0, g1])}`);
      assert.ok(Math.abs(g1.nx - g0.nx) < 0.01 && Math.abs(g1.ny - g0.ny) < 0.01, `${sel} hover shifted sibling`);

      const box = await page.locator(sel).first().boundingBox();
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down();
      await page.waitForTimeout(90);
      const g2 = await readGeom();
      assert.equal(g2.ow, g0.ow, `${sel} pointerdown changed layout offsetWidth`);
      assert.equal(g2.oh, g0.oh, `${sel} pointerdown changed layout offsetHeight`);
      assert.ok(Math.abs(g2.nx - g0.nx) < 0.01 && Math.abs(g2.ny - g0.ny) < 0.01, `${sel} pointerdown shifted sibling`);

      await page.mouse.move(10, 10);
      await page.mouse.up();
      await page.waitForTimeout(300);
      const g3 = await readGeom();
      assert.ok(Math.abs(g3.w - g0.w) < 0.01 && Math.abs(g3.h - g0.h) < 0.01, `${sel} post-release rect drifted`);
      assert.ok(Math.abs(g3.nx - g0.nx) < 0.01 && Math.abs(g3.ny - g0.ny) < 0.01, `${sel} post-release sibling drifted`);
    }
    const clsTotal = await page.evaluate(() => window.__clsTotal);
    assert.equal(clsTotal, 0, `Expected CLS === 0, got ${clsTotal}`);

    // C1 + C3 for .compose-format button inside open compose dialog, plus #reader .body & #compose-editor button.btn isolation.
    async function checkContentIsolation(containerSel) {
      await page.evaluate((sel) => {
        const host = document.querySelector(sel);
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "btn";
        btn.dataset.motionIsolationProbe = "1";
        btn.innerHTML = '<svg class="ico ico-trash" viewBox="0 0 24 24" width="14" height="14"><polyline class="ico-p ico-lid" points="3 6 5 6 21 6"></polyline><path class="ico-p ico-bin" d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"></path></svg><span>Probe</span>';
        host.prepend(btn);
      }, containerSel);
      const probeSel = `${containerSel} button.btn[data-motion-isolation-probe="1"]`;
      await page.locator(probeSel).hover();
      await page.waitForTimeout(180);
      const hoverIso = await page.locator(probeSel).evaluate((el) => {
        const cs = getComputedStyle(el);
        const svgCs = getComputedStyle(el.querySelector("svg.ico"));
        const partCs = getComputedStyle(el.querySelector(".ico-p.ico-lid"));
        return {
          btnProp: cs.transitionProperty,
          btnDur: cs.transitionDuration,
          btnScale: cs.scale,
          svgProp: svgCs.transitionProperty,
          svgDur: svgCs.transitionDuration,
          svgAnim: svgCs.animationName,
          svgTransform: svgCs.transform,
          svgScale: svgCs.scale,
          partProp: partCs.transitionProperty,
          partDur: partCs.transitionDuration,
          partAnim: partCs.animationName,
          partTransform: partCs.transform,
          partScale: partCs.scale,
        };
      });
      assert.equal(hoverIso.btnProp, "none", `${probeSel} hover transitionProperty must stay none`);
      assert.equal(hoverIso.btnDur, "0s", `${probeSel} hover transitionDuration must stay 0s`);
      assert.equal(hoverIso.btnScale, "none", `${probeSel} hover scale must stay none`);
      assert.equal(hoverIso.svgProp, "none", `${probeSel} svg.ico hover transitionProperty must stay none`);
      assert.equal(hoverIso.svgDur, "0s", `${probeSel} svg.ico hover transitionDuration must stay 0s`);
      assert.equal(hoverIso.svgAnim, "none", `${probeSel} svg.ico hover animationName must stay none`);
      assert.equal(hoverIso.svgTransform, "none", `${probeSel} svg.ico hover transform must stay none`);
      assert.equal(hoverIso.svgScale, "none", `${probeSel} svg.ico hover scale must stay none`);
      assert.equal(hoverIso.partProp, "none", `${probeSel} .ico-lid hover transitionProperty must stay none`);
      assert.equal(hoverIso.partDur, "0s", `${probeSel} .ico-lid hover transitionDuration must stay 0s`);
      assert.equal(hoverIso.partAnim, "none", `${probeSel} .ico-lid hover animationName must stay none`);
      assert.equal(hoverIso.partTransform, "none", `${probeSel} .ico-lid hover transform must stay none`);
      assert.equal(hoverIso.partScale, "none", `${probeSel} .ico-lid hover scale must stay none`);

      const box = await page.locator(probeSel).boundingBox();
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down();
      await page.waitForTimeout(30);
      const activeDur = await page.locator(probeSel).evaluate((el) => getComputedStyle(el).transitionDuration);
      await page.mouse.move(10, 10);
      await page.mouse.up();
      assert.equal(activeDur, "0s", `${probeSel} :hover:active transitionDuration must stay 0s`);
      await page.evaluate((sel) => {
        document.querySelector(`${sel} button.btn[data-motion-isolation-probe="1"]`)?.remove();
      }, containerSel);
    }

    await checkContentIsolation("#reader .body");

    await page.evaluate(() => {
      state.composeMeta = { accountId: "a", kind: "new", fromAddress: "alpha@fixture.invalid" };
      state.composeSession = 1;
      openDialog("compose");
    });
    await page.waitForTimeout(260);
    await checkPartMotion(".compose-format button", ".ico-bold");
    await checkPartMotion("#compose-ai-open", ".ico-spark-a", { expectAnimation: "ico-spark-twinkle" });
    await checkPartMotion("#compose-send", ".ico-plane", { checkButtonTiming: false, expectAnimation: "ico-plane-glide" });
    await checkContentIsolation("#compose-editor");
    await page.evaluate(() => {
      state.composeBaseline = composeSnapshot();
      closeDialog("compose");
    });
    await page.waitForTimeout(260);

    // C4: Exclusion list negative tests (:disabled, button.message, plain <a> link).
    await page.evaluate(() => {
      document.getElementById("list-prev").disabled = true;
    });
    for (const sel of ["#list-prev", "button.message", "#reader .body a"]) {
      await page.locator(sel).first().hover({ force: true });
      await page.waitForTimeout(180);
      const res = await page.locator(sel).first().evaluate((el) => {
        el.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, button: 0 }));
        el.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, button: 0 }));
        const cs = getComputedStyle(el);
        return {
          scale: cs.scale,
          translate: cs.translate,
          transform: cs.transform,
          activated: el.classList.contains("is-btn-activated"),
        };
      });
      assert.equal(res.scale, "none", `${sel} must not scale`);
      assert.equal(res.translate, "none", `${sel} must not translate`);
      assert.equal(res.transform, "none", `${sel} must not transform`);
      assert.equal(res.activated, false, `${sel} must not get is-btn-activated`);
    }

    // C4 (badges): non-interactive SVG badges inside button.message must stay static on hover & :focus-visible.
    await page.evaluate(() => {
      const btn = document.querySelector("button.message");
      const rf = btn.querySelector(".mail-reply-forward");
      if (rf && !rf.querySelector("svg.ico")) {
        rf.replaceWith(mailReplyForwardCell({ replied: true, forwarded: true }));
      }
      if (!btn.querySelector(".mail-attachment-prefix")) {
        const subject = btn.querySelector(".subject");
        if (subject) subject.before(mailAttachmentPrefix());
      }
      const from = btn.querySelector(".from");
      if (from && !from.querySelector(".star")) {
        const star = document.createElement("span");
        star.className = "star";
        star.setAttribute("aria-hidden", "true");
        star.dataset.c4BadgeProbe = "1";
        star.appendChild(starIcon(true, 13));
        from.prepend(star);
      }
    });
    async function assertMessageBadgesStatic(mode) {
      const badges = await page.evaluate(() => {
        const btn = document.querySelector("button.message");
        const targets = [];
        for (const badgeSel of [".mail-reply-forward", ".mail-attachment-prefix", ".star"]) {
          const host = btn.querySelector(badgeSel);
          if (!host) {
            targets.push({ badgeSel, found: false });
            continue;
          }
          const nodes = host.querySelectorAll("svg.ico, svg.ico .ico-p");
          targets.push({
            badgeSel,
            found: true,
            count: nodes.length,
            nodes: Array.from(nodes).map((n) => {
              const cs = getComputedStyle(n);
              return {
                tag: n.tagName,
                cls: n.getAttribute("class") || "",
                transitionDuration: cs.transitionDuration,
                animationName: cs.animationName,
                transform: cs.transform,
              };
            }),
          });
        }
        return { focusedVisible: btn.matches(":focus-visible"), targets };
      });
      if (mode === "focus-visible") {
        assert.equal(badges.focusedVisible, true, "button.message must match :focus-visible during badge check");
      }
      for (const t of badges.targets) {
        assert.equal(t.found, true, `button.message ${t.badgeSel} badge must exist for ${mode} check`);
        assert.ok(t.count >= 2, `button.message ${t.badgeSel} must contain svg.ico and .ico-p nodes (got ${t.count})`);
        for (const n of t.nodes) {
          assert.equal(n.transitionDuration, "0s", `button.message ${t.badgeSel} ${n.tag}.${n.cls} transitionDuration must stay 0s on ${mode}`);
          assert.equal(n.animationName, "none", `button.message ${t.badgeSel} ${n.tag}.${n.cls} animationName must stay none on ${mode}`);
          assert.equal(n.transform, "none", `button.message ${t.badgeSel} ${n.tag}.${n.cls} transform must stay none on ${mode}`);
        }
      }
    }
    await page.locator("button.message").first().hover();
    await page.waitForTimeout(180);
    await assertMessageBadgesStatic("hover");
    await page.mouse.move(10, 10);
    const firstCheck = page.locator("button.message").first().locator("xpath=preceding-sibling::*[1]//input[@type='checkbox']");
    if (await firstCheck.count()) {
      await firstCheck.first().focus();
      await page.keyboard.press("Tab");
    } else {
      await page.keyboard.press("Tab");
      await page.locator("button.message").first().focus();
    }
    await page.waitForTimeout(180);
    await assertMessageBadgesStatic("focus-visible");
    // Sibling interactive row button (.row-star-overlay button) must retain icon motion timing.
    const rowStarBtn = page.locator(".row-star-overlay button[data-action='star']").first();
    if (await rowStarBtn.count()) {
      await rowStarBtn.hover({ force: true });
      await page.waitForTimeout(180);
      const starDur = await rowStarBtn.evaluate((el) => {
        const part = el.querySelector("svg.ico .ico-p");
        return part ? getComputedStyle(part).transitionDuration : null;
      });
      assert.equal(starDur, "0.18s", `.row-star-overlay button icon part must keep 0.18s transitionDuration (got ${starDur})`);
    }
    await page.evaluate(() => {
      document.querySelector('button.message .star[data-c4-badge-probe="1"]')?.remove();
    });

    // C5: CDP Emulation.setEmulatedMedia prefers-reduced-motion: reduce + data-reduced-motion="1".
    const cdp = await context.newCDPSession(page);
    await cdp.send("Emulation.setEmulatedMedia", {
      features: [{ name: "prefers-reduced-motion", value: "reduce" }],
    });
    await page.waitForTimeout(50);

    await page.mouse.move(10, 10);
    const restRailBg = await page.locator("#rail-calendar").evaluate((el) => getComputedStyle(el).backgroundColor);
    await page.locator("#rail-calendar").hover();
    await page.waitForTimeout(80);
    const c5CalMedia = await page.evaluate(() => {
      const cal = document.getElementById("rail-calendar");
      const calBody = cal.querySelector(".ico-body");
      const cs = getComputedStyle(calBody);
      return {
        hovered: cal.matches(":hover"),
        transitionDuration: cs.transitionDuration,
        animationName: cs.animationName,
        transform: cs.transform,
      };
    });
    assert.equal(c5CalMedia.hovered, true, "#rail-calendar must be hovered under reduced-motion media check");
    assert.equal(c5CalMedia.transitionDuration, "0s", "#rail-calendar .ico-body transitionDuration must stay 0s while hovered under reduce");
    assert.equal(c5CalMedia.animationName, "none", "#rail-calendar .ico-body animationName must stay none while hovered under reduce");
    assert.equal(c5CalMedia.transform, "none", "#rail-calendar .ico-body transform must stay none while hovered under reduce");
    await page.locator("#rail-mail").hover();
    await page.waitForTimeout(80);
    const c5RailMedia = await page.evaluate(() => {
      const rail = document.getElementById("rail-mail");
      const railSvg = rail.querySelector("svg.ico");
      const railPart = rail.querySelector(".ico-flap");
      const railCs = getComputedStyle(rail);
      const railSvgCs = getComputedStyle(railSvg);
      const railPartCs = getComputedStyle(railPart);
      return {
        hovered: rail.matches(":hover"),
        railTransition: railCs.transitionDuration,
        railSvgScale: railSvgCs.scale,
        railPartTransition: railPartCs.transitionDuration,
        railPartAnim: railPartCs.animationName,
        railPartTransform: railPartCs.transform,
      };
    });
    assert.equal(c5RailMedia.hovered, true, "#rail-mail must be hovered under reduced-motion media check");
    await page.locator('button.folder[data-folder-id="PROJECTS"]').hover();
    const c5Media = await page.evaluate((railData) => {
      const folder = document.querySelector('button.folder[data-folder-id="PROJECTS"]');
      const folderIcon = folder.querySelector(".folder-icon");
      const collapsedTwistSvg = document.querySelector('button.folder-twist[aria-expanded="false"] svg');
      const folderCs = getComputedStyle(folder);
      const iconCs = getComputedStyle(folderIcon);
      return {
        reduced: window.morrowMotion.reduced(),
        folderTransition: folderCs.transitionDuration,
        folderAnim: folderCs.animationName,
        folderScale: folderCs.scale,
        folderTranslate: folderCs.translate,
        folderBg: folderCs.backgroundColor,
        iconTransition: iconCs.transitionDuration,
        iconScale: iconCs.scale,
        iconTranslate: iconCs.translate,
        railTransition: railData.railTransition,
        railSvgScale: railData.railSvgScale,
        railPartTransition: railData.railPartTransition,
        railPartAnim: railData.railPartAnim,
        railPartTransform: railData.railPartTransform,
        twistFound: !!collapsedTwistSvg,
        twistTransform: collapsedTwistSvg ? getComputedStyle(collapsedTwistSvg).transform : null,
      };
    }, c5RailMedia);
    await page.evaluate(() => { document.getElementById("rail-mail")?.focus(); });
    await page.keyboard.press("Tab");
    const focusOutlineStyle = await page.evaluate(() => {
      const active = document.activeElement;
      return active ? getComputedStyle(active).outlineStyle : "none";
    });
    assert.notEqual(focusOutlineStyle, "none", "Keyboard :focus-visible outline must remain visible under reduced motion");
    assert.equal(c5Media.reduced, true);
    assert.equal(c5Media.folderTransition, "0s");
    assert.equal(c5Media.folderAnim, "none");
    assert.equal(c5Media.folderScale, "none");
    assert.equal(c5Media.folderTranslate, "none");
    assert.notEqual(c5Media.folderBg, "rgba(0, 0, 0, 0)", "Hover pill background must still appear at 0ms under reduced motion");
    assert.equal(c5Media.iconTransition, "0s");
    assert.equal(c5Media.iconScale, "none");
    assert.equal(c5Media.iconTranslate, "none");
    assert.equal(c5Media.railTransition, "0s");
    assert.equal(c5Media.railSvgScale, "none");
    assert.equal(c5Media.railPartTransition, "0s");
    assert.equal(c5Media.railPartAnim, "none");
    assert.equal(c5Media.railPartTransform, "none");
    assert.equal(c5Media.twistFound, true);
    assert.match(c5Media.twistTransform, /^matrix\([^,]+,\s*-1,\s*1,\s*[^,]+,\s*0,\s*0\)$/, `Collapsed twist must retain -90deg matrix under reduced motion (got ${c5Media.twistTransform})`);

    // Verify :root[data-reduced-motion="1"] also enforces reduced motion when OS media is no-preference,
    // including shimmer, notice, rail, timeline-spin, and live MutationObserver cleanup in motion-ui.js.
    await cdp.send("Emulation.setEmulatedMedia", {
      features: [{ name: "prefers-reduced-motion", value: "no-preference" }],
    });
    const attrClear = await page.evaluate(async () => {
      delete document.documentElement.dataset.reducedMotion;
      const box = document.createElement("div");
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "is-btn-activated";
      document.body.append(box, btn);
      window.morrowMotion.swapContent(box, { duration: 1.2, y: 10 });
      const hadToken = Boolean(box.dataset.motion);
      document.documentElement.dataset.reducedMotion = "1";
      await new Promise((r) => setTimeout(r, 20));
      const cleared = hadToken && !box.dataset.motion && box.getAnimations().length === 0 && !btn.classList.contains("is-btn-activated");
      box.remove();
      btn.remove();
      return cleared;
    });
    assert.equal(attrClear, true, "Setting data-reduced-motion=1 must immediately clear active motion-ui animations and .is-btn-activated");
    await page.locator("#rail-calendar").hover();
    const c5Attr = await page.evaluate(() => {
      const cal = document.getElementById("rail-calendar");
      const calSvg = cal.querySelector("svg.ico");
      const calPart = cal.querySelector(".ico-body");
      const railMail = document.getElementById("rail-mail");
      const mailPart = railMail.querySelector(".ico-flap");
      const collapsedTwistSvg = document.querySelector('button.folder-twist[aria-expanded="false"] svg');
      const refresh = document.getElementById("refresh");
      refresh.classList.add("is-syncing");
      const notice = document.getElementById("notice");
      const rail = document.querySelector(".rail");
      const tlDlg = document.getElementById("timeline-dialog");
      const tlPending = document.createElement("div");
      tlPending.className = "body-pending";
      const tlSpin = document.createElement("span");
      tlSpin.className = "page-busy-spin";
      tlPending.appendChild(tlSpin);
      tlDlg.appendChild(tlPending);
      const res = {
        reduced: window.morrowMotion.reduced(),
        railTransition: getComputedStyle(cal).transitionDuration,
        railBg: getComputedStyle(cal).backgroundColor,
        svgScale: getComputedStyle(calSvg).scale,
        partTransition: getComputedStyle(calPart).transitionDuration,
        partAnim: getComputedStyle(calPart).animationName,
        partTransform: getComputedStyle(calPart).transform,
        mailPartTransform: getComputedStyle(mailPart).transform,
        twistTransform: collapsedTwistSvg ? getComputedStyle(collapsedTwistSvg).transform : null,
        refreshAfterAnim: getComputedStyle(refresh, "::after").animationName,
        refreshSvgAnim: getComputedStyle(refresh.querySelector("svg")).animationName,
        noticeAnim: getComputedStyle(notice).animationName,
        noticeTrans: getComputedStyle(notice).transitionDuration,
        railPanelTrans: getComputedStyle(rail).transitionDuration,
        timelineSpinAnim: getComputedStyle(tlSpin).animationName,
      };
      refresh.classList.remove("is-syncing");
      tlPending.remove();
      return res;
    });
    assert.equal(c5Attr.reduced, true);
    assert.equal(c5Attr.railTransition, "0s");
    assert.notEqual(c5Attr.railBg, restRailBg, "Hover background must still apply under data-reduced-motion=1");
    assert.equal(c5Attr.svgScale, "none");
    assert.equal(c5Attr.partTransition, "0s");
    assert.equal(c5Attr.partAnim, "none");
    assert.equal(c5Attr.partTransform, "none");
    assert.equal(c5Attr.mailPartTransform, "none");
    assert.equal(c5Attr.refreshAfterAnim, "none");
    assert.equal(c5Attr.refreshSvgAnim, "none");
    assert.equal(c5Attr.noticeAnim, "none");
    assert.equal(c5Attr.noticeTrans, "0s");
    assert.equal(c5Attr.railPanelTrans, "0s");
    assert.equal(c5Attr.timelineSpinAnim, "none");
    assert.match(c5Attr.twistTransform, /^matrix\([^,]+,\s*-1,\s*1,\s*[^,]+,\s*0,\s*0\)$/);
    assert.deepEqual(errors, [], `CDP browser errors: ${JSON.stringify(errors)}`);

    await context.close();
    console.log("cdp-hover-holdover-c1-c5-ok");
  } finally {
    if (browser) await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
}

if (require.main === module) {
  run().catch((error) => {
    console.error(error);
    process.exit(1);
  });
}

module.exports = { run };
