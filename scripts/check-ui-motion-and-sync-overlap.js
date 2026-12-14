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
  assert.match(css, /@media \(prefers-reduced-motion: reduce\)[\s\S]*button\.is-syncing svg[\s\S]*animation:\s*none !important/);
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

    // Escape inside #sync-control suppresses #body-sync until pointer leaves.
    syncControl.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), true);
    syncControl.dispatchEvent(new f.window.Event("pointerleave"));
    assert.equal(syncControl.classList.contains("is-body-sync-suppressed"), false);

    // 2. Click pulse & reduced-motion behavior.
    const pulseBtn = doc.getElementById("compose-open");
    assert.equal(f.window.morrowMotion.reduced(), false);
    pulseBtn.click();
    await new Promise((r) => setTimeout(r, 35));
    assert.equal(pulseBtn.classList.contains("is-btn-activated"), true);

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
