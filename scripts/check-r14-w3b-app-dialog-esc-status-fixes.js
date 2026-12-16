// Regression checks for R14-W3b fixes (offline JSDOM + live Headless Chrome --cdp):
// 1. #1286 startTranslate() switching email or cancelling during openTranslationWindow() calls reportTranslate() instead of leaving an orphan "Translating... 0/1" child window.
// 2. #1292 Settings close preserves agentChatBusy ("Working...") across repaintClockSurfaces, clears stale #agent-status / #agent-open-ai-settings + #agent-skill-status, resets runTriage() status, and clears stale consent_required #brain-status.
// 3. R14-S5 app.js global dialog cancel respects event.defaultPrevented and capture-phase handlers on reader-save-list, mbox-import, and local-transfer so Esc while busy runs their cancel logic without force-closing, while idle dialogs still close normally.
//
// Run offline JSDOM checks: node scripts/check-r14-w3b-app-dialog-esc-status-fixes.js
// Run live Headless Chrome CDP checks: node scripts/check-r14-w3b-app-dialog-esc-status-fixes.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function contentTypeFor(filePath) {
  if (filePath.endsWith(".js") || filePath.endsWith(".mjs")) return "text/javascript; charset=utf-8";
  if (filePath.endsWith(".css")) return "text/css; charset=utf-8";
  if (filePath.endsWith(".html")) return "text/html; charset=utf-8";
  if (filePath.endsWith(".json")) return "application/json; charset=utf-8";
  if (filePath.endsWith(".svg")) return "image/svg+xml";
  if (filePath.endsWith(".png")) return "image/png";
  return "application/octet-stream";
}

function loadRendererScriptWithoutAutoBoot(relPath) {
  const src = fs.readFileSync(path.join(root, relPath), "utf8");
  return relPath.endsWith("app.js") ? src.replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "") : src;
}

function bootJsdomHarness({ url = "https://fixture.invalid/", mountSaveListAfterWire = false, morrow = null } = {}) {
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, { url, runScripts: "outside-only", pretendToBeVisual: true });
  const { window } = dom;
  if (morrow) window.morrow = morrow;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.HTMLElement.prototype.getClientRects = function () {
    return [{ left: 0, top: 0, right: 120, bottom: 20, width: 120, height: 20 }];
  };
  window.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };
  window.requestAnimationFrame = (fn) => { fn(); return 1; };
  window.cancelAnimationFrame = () => {};
  if (!window.matchMedia) {
    window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
  }
  if (!window.HTMLDialogElement.prototype.showModal) {
    window.HTMLDialogElement.prototype.showModal = function () {
      this.open = true;
      this.setAttribute("open", "");
    };
    window.HTMLDialogElement.prototype.close = function () {
      this.open = false;
      this.removeAttribute("open");
      this.dispatchEvent(new window.Event("close"));
    };
  }
  if (!window.CSS || !window.CSS.highlights) {
    const hl = new Map();
    window.CSS = {
      highlights: {
        set: (k, v) => hl.set(k, v),
        get: (k) => hl.get(k),
        delete: (k) => hl.delete(k),
        has: (k) => hl.has(k),
        clear: () => hl.clear(),
      },
    };
  }
  const ctx = dom.getInternalVMContext();
  window.morrowComposePolicy = require(path.join(root, "shared", "compose-policy"));
  window.morrowMailContextOwner = require(path.join(root, "shared", "mail-context-owner"));
  window.morrowMailColumns = require(path.join(root, "shared", "mail-columns"));
  window.morrowTranslateLang = require(path.join(root, "shared", "translate-lang"));
  for (const script of [
    "renderer/motion.bundle.js",
    "renderer/mail-html-sanitizer.js",
    "renderer/compose-format.js",
    "renderer/reader-find.js",
    "renderer/reader-links.js",
    "renderer/reader-navigation.js",
    "renderer/mail-templates.js",
    ...(mountSaveListAfterWire ? [] : ["renderer/reader-attachment-save-list.js"]),
    "renderer/app.js",
  ]) {
    vm.runInContext(loadRendererScriptWithoutAutoBoot(script), ctx);
  }
  if (mountSaveListAfterWire) {
    vm.runInContext(loadRendererScriptWithoutAutoBoot("renderer/reader-attachment-save-list.js"), ctx);
  }
  vm.runInContext("if (typeof refreshMailVacation === 'function') refreshMailVacation = async () => {};", ctx);
  return {
    dom,
    window,
    document: window.document,
    run: (code) => vm.runInContext(code, ctx),
  };
}

function tick(ms = 0) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function testBug1TranslateWindowOrphanOnSwitch() {
  const trLog = { openSeeds: [], reports: [], starts: [], cancels: [], openResolvers: [] };
  const h = bootJsdomHarness({
    morrow: {
      on() {},
      invoke: async (ch, payload) => {
        if (ch === "mail:translateStart") {
          trLog.starts.push(payload);
          return { success: true };
        }
        if (ch === "mail:translateCancel") {
          trLog.cancels.push(payload);
          return { success: true, cancelled: true };
        }
        return { success: true, data: null };
      },
      openTranslateWindow(seed) {
        trLog.openSeeds.push(seed);
        return new Promise((resolve, reject) => {
          trLog.openResolvers.push({ resolve, reject, reqId: seed.reqId });
        });
      },
      reportTranslate(payload) {
        trLog.reports.push(payload);
        return Promise.resolve({ success: true, data: true });
      },
    },
  });
  const trWin = bootJsdomHarness({ url: "https://fixture.invalid/?role=translate" });
  try {
    h.window.__trLog = trLog;
    await h.run(`(async () => {
      call = async (ch, payload) => {
        if (ch === "mail:translateStart") {
          window.__trLog.starts.push(payload);
          return { success: true };
        }
        if (ch === "mail:translateCancel") {
          window.__trLog.cancels.push(payload);
          return { success: true, cancelled: true };
        }
        return {};
      };

      const emailA = { id: "m-a", accountId: "a1", subject: "Alpha", textBody: "Hello Alpha" };
      const emailB = { id: "m-b", accountId: "a1", subject: "Beta", textBody: "Hello Beta" };

      // 1a. Switch email while openTranslationWindow is awaiting
      state.email = emailA;
      renderReader(false);
      const pA = startTranslate(emailA);
      if (globalThis.__trLog.openResolvers.length !== 1) throw new Error("Expected openTranslateWindow call for emailA");
      const reqIdA = globalThis.__trLog.openResolvers[0].reqId;

      state.email = emailB;
      renderReader(false);
      if (state.translate !== null) throw new Error("renderReader should clear previous state.translate on switch");

      globalThis.__trLog.openResolvers.shift().resolve({ ok: true, id: 1 });
      await pA;

      if (globalThis.__trLog.starts.some((s) => s.reqId === reqIdA)) {
        throw new Error("mail:translateStart must not run after switching email before openTranslationWindow settled");
      }
      const repA = globalThis.__trLog.reports.find((r) => r.reqId === reqIdA);
      if (!repA || repA.type !== "error" || !/cancelled/i.test(repA.message)) {
        throw new Error("Expected reportTranslate error for orphaned emailA window: " + JSON.stringify(globalThis.__trLog.reports));
      }

      // 1b. Cancel on the same email while openTranslationWindow is awaiting
      const pB = startTranslate(emailB);
      const reqIdB = globalThis.__trLog.openResolvers[0].reqId;
      await cancelTranslate();
      globalThis.__trLog.openResolvers.shift().resolve({ ok: true, id: 2 });
      await pB;
      if (globalThis.__trLog.starts.some((s) => s.reqId === reqIdB)) {
        throw new Error("mail:translateStart must not run after cancelTranslate during openTranslationWindow");
      }
      const repB = globalThis.__trLog.reports.find((r) => r.reqId === reqIdB);
      if (!repB || repB.type !== "error" || !/cancelled/i.test(repB.message)) {
        throw new Error("Expected reportTranslate error after cancelTranslate during openTranslationWindow");
      }

      // 1c. Failed openTranslationWindow after switching does not send reportTranslate
      state.email = emailA;
      renderReader(false);
      const pC = startTranslate(emailA);
      const reqIdC = globalThis.__trLog.openResolvers[0].reqId;
      state.email = emailB;
      renderReader(false);
      globalThis.__trLog.openResolvers.shift().reject(new Error("Window failed"));
      await pC;
      if (globalThis.__trLog.reports.some((r) => r.reqId === reqIdC)) {
        throw new Error("Failed openTranslationWindow should not emit reportTranslate");
      }

      // 1d. Normal translate flow still works with reqId protection
      const pNormal = startTranslate(emailB);
      const reqIdNormal = globalThis.__trLog.openResolvers[0].reqId;
      globalThis.__trLog.openResolvers.shift().resolve({ ok: true, id: 3 });
      await pNormal;
      if (!globalThis.__trLog.starts.some((s) => s.reqId === reqIdNormal)) {
        throw new Error("Normal startTranslate should still invoke mail:translateStart");
      }
      onTranslateEvent({ reqId: reqIdA, type: "node", nodeId: "n0", status: "success", translatedText: "Stale A" });
      if (state.translate.texts.n0) {
        throw new Error("Stale reqId event must not overwrite active translation");
      }

      // 1e. Fast/cached translate emits node + done before mail:translateStart Promise settles -> must NOT call mail:translateCancel or reportTranslation cancelled
      let resolveFastStart;
      const prevCall = call;
      call = async (ch, payload) => {
        if (ch === "mail:translateStart") {
          window.__trLog.starts.push(payload);
          return new Promise((resolve) => { resolveFastStart = resolve; });
        }
        return prevCall(ch, payload);
      };
      const emailFast = { id: "m-fast", accountId: "a1", subject: "Fast", textBody: "Hello Fast" };
      state.email = emailFast;
      renderReader(false);
      const pFast = startTranslate(emailFast);
      const reqIdFast = globalThis.__trLog.openResolvers[0].reqId;
      globalThis.__trLog.openResolvers.shift().resolve({ ok: true, id: 4 });
      await new Promise((r) => setTimeout(r, 0));
      if (!resolveFastStart) {
        throw new Error("Expected pending mail:translateStart before early done event");
      }
      onTranslateEvent({ reqId: reqIdFast, type: "node", nodeId: "n0", status: "success", translatedText: "你好快譯" });
      onTranslateEvent({ reqId: reqIdFast, type: "done" });
      resolveFastStart({ success: true });
      await pFast;
      call = prevCall;
      if (globalThis.__trLog.cancels.some((c) => c.reqId === reqIdFast)) {
        throw new Error("Fast/cached done before mail:translateStart must not call mail:translateCancel");
      }
      if (globalThis.__trLog.reports.some((r) => r.reqId === reqIdFast)) {
        throw new Error("Fast/cached done before mail:translateStart must not report Translation cancelled");
      }
      if (!state.translate || state.translate.cancelled || state.translate.pending || state.translate.error || state.translate.texts.n0 !== "你好快譯") {
        throw new Error("Fast/cached translation state was corrupted: " + JSON.stringify(state.translate));
      }
    })()`);

    // Verify the child translate window transitions out of "Translating... 0/1" when fed the reported update
    const repA = trLog.reports[0];
    const seedA = trLog.openSeeds[0];
    trWin.run(`
      acceptTranslateSnap({
        seq: 1, reqId: ${JSON.stringify(seedA.reqId)}, subject: "Alpha", language: "Traditional Chinese (繁體中文)",
        original: "Hello Alpha", translated: "", error: "", pending: true, current: 0, total: 1
      });
    `);
    assert.equal(trWin.document.getElementById("reader").getAttribute("aria-busy"), "true");
    assert.match(trWin.document.querySelector("[data-role='translate-state']").textContent, /Translating… 0\/1/);
    trWin.run(`
      acceptTranslateSnap({
        seq: 2, reqId: ${JSON.stringify(repA.reqId)}, kind: "delta", pending: false, current: 0, total: 1,
        error: ${JSON.stringify(repA.message)}
      });
    `);
    assert.equal(trWin.document.getElementById("reader").hasAttribute("aria-busy"), false);
    assert.equal(trWin.document.querySelector("[data-role='translate-state']").hidden, true);
    assert.equal(trWin.document.querySelector("[data-role='translate-error']").hidden, false);
    assert.match(trWin.document.querySelector("[data-role='translate-error']").textContent, /cancelled/i);
  } finally {
    h.dom.window.close();
    trWin.dom.window.close();
  }
}

async function testBug2SettingsCloseAgentAndBrainStatus() {
  const stateBag = { bgConsent: false, prefsResolvers: [] };
  const h = bootJsdomHarness({
    morrow: {
      on() {},
      invoke: async (ch) => {
        if (ch === "host:aiConsentStatus") return { ready: true, background: stateBag.bgConsent };
        if (ch === "host:aiGetConfig") return { data: { authMode: "api_key", hasKey: true } };
        if (ch === "morrow:configGetTheme") return "light";
        if (ch === "morrow:configGetAccent") return "#193C34";
        if (ch === "morrow:configGetPrefs") {
          return new Promise((resolve) => {
            stateBag.prefsResolvers.push(() => resolve({}));
          });
        }
        return { success: true, data: null };
      },
    },
  });
  try {
    h.window.__stateBag = stateBag;
    await h.run(`(async () => {
      globalThis.__triageResolvers = [];
      globalThis.__chatResolvers = [];
      call = async (ch) => {
        if (ch === "nativeAgent:triage") {
          return new Promise((resolve) => { globalThis.__triageResolvers.push(resolve); });
        }
        if (ch === "nativeAgent:chat") {
          return new Promise((resolve) => { globalThis.__chatResolvers.push(resolve); });
        }
        if (ch === "nativeAgent:home:todosCached") {
          return { accepted: false, reason: "consent_required", error: "Automatic processing is off. Choose Run background AI under Automatic processing in Settings -> AI." };
        }
        if (ch === "nativeAgent:history") return { runs: [] };
        if (ch === "nativeAgent:chatHistory") return { turns: [] };
        if (ch === "emailBrain:refresh") {
          return {
            accepted: false,
            mode: "refresh",
            reason: "consent_required",
            errorCode: "ai-consent-required",
            error: "Automatic processing is off. Choose Run background AI under Automatic processing in Settings -> AI.",
          };
        }
        return {};
      };
      wire();
      state.accounts = [{ id: "a1", email: "user@example.test", isLocal: false, platform: "imap", folders: { primary: [], more: [] } }];

      // 2a. runTriage() clears stale consent error immediately and Settings close (with repaintClockSurfaces) preserves "Working..."
      showPrimary("agent", "agent-panel");
      const consentPayload = {
        accepted: false,
        reason: "consent_required",
        errorCode: "ai-consent-required",
        error: "Automatic processing is off. Choose Run background AI under Automatic processing in Settings -> AI.",
      };
      paintAgent(consentPayload, "");
      setAgentSkillStatus(consentPayload.error, true, consentPayload);
      if ($("agent-open-ai-settings").hidden !== false) throw new Error("Expected #agent-open-ai-settings visible before triage");

      const pTriage = runTriage();
      if ($("agent-status").textContent !== "Working…" || $("agent-status").classList.contains("error")) {
        throw new Error("runTriage() must set #agent-status to non-error Working… immediately");
      }
      if (!$("agent-open-ai-settings").hidden) {
        throw new Error("runTriage() must hide #agent-open-ai-settings immediately");
      }

      window.__stateBag.bgConsent = true;
      $("settings").dispatchEvent(new window.Event("close"));
      while (window.__stateBag.prefsResolvers.length) window.__stateBag.prefsResolvers.shift()();
      await new Promise((r) => setTimeout(r, 20));

      if ($("agent-status").textContent !== "Working…" || !$("agent-open-ai-settings").hidden) {
        throw new Error("Settings close overwrote busy runTriage status: " + $("agent-status").textContent);
      }
      if ($("agent-skill-status").textContent !== "" || !$("agent-skill-open-ai-settings").hidden) {
        throw new Error("Settings close did not clear #agent-skill-status");
      }
      globalThis.__triageResolvers.shift()({ reason: "ready", updatedAt: "2026-12-16T04:00:00Z", sections: [] });
      await pTriage;

      // 2b. sendAgentText() during agentChatBusy also survives Settings close -> repaintClockSurfaces
      paintAgent(consentPayload, "");
      const pChat = sendAgentText("Check inbox");
      window.__stateBag.bgConsent = true;
      $("settings").dispatchEvent(new window.Event("close"));
      while (window.__stateBag.prefsResolvers.length) window.__stateBag.prefsResolvers.shift()();
      await new Promise((r) => setTimeout(r, 20));
      if ($("agent-status").textContent !== "Working…" || !$("agent-open-ai-settings").hidden) {
        throw new Error("Settings close overwrote busy sendAgentText status: " + $("agent-status").textContent);
      }
      globalThis.__chatResolvers.shift()({ turns: [], turn: { text: "Done", error: false } });
      await pChat;

      // 2c. If agentChatBusy was set without resetting DOM (or idle with stale payload), Settings close clears #agent-status and hides #agent-open-ai-settings
      paintAgent(consentPayload, "");
      agentChatBusy = true;
      $("settings").dispatchEvent(new window.Event("close"));
      while (window.__stateBag.prefsResolvers.length) window.__stateBag.prefsResolvers.shift()();
      await new Promise((r) => setTimeout(r, 20));
      if ($("agent-status").textContent !== "" || $("agent-status").classList.contains("error") || !$("agent-open-ai-settings").hidden) {
        throw new Error("Settings close left stale #agent-status or #agent-open-ai-settings during agentChatBusy");
      }
      agentChatBusy = false;

      // 2d. Brain view: consent_required in #brain-status clears cleanly when Settings closes with background consent enabled
      showPrimary("brain", "brain");
      await requestBrainJob(["emailBrain:refresh"], "refresh", { source: "open" });
      if (!$("brain-status").classList.contains("error") || !/Automatic processing is off/i.test($("brain-status").textContent)) {
        throw new Error("Expected consent_required error in #brain-status before Settings close");
      }
      // First verify closing Settings WITHOUT enabling background consent preserves the message
      window.__stateBag.bgConsent = false;
      $("settings").dispatchEvent(new window.Event("close"));
      while (window.__stateBag.prefsResolvers.length) window.__stateBag.prefsResolvers.shift()();
      await new Promise((r) => setTimeout(r, 20));
      if (!/Automatic processing is off/i.test($("brain-status").textContent)) {
        throw new Error("Closing Settings while background consent is still off should keep #brain-status error");
      }
      // Now enable background consent and close Settings -> #brain-status clears and does not fall back to Needs an AI key
      window.__stateBag.bgConsent = true;
      $("settings").dispatchEvent(new window.Event("close"));
      while (window.__stateBag.prefsResolvers.length) window.__stateBag.prefsResolvers.shift()();
      await new Promise((r) => setTimeout(r, 20));
      if ($("brain-status").textContent !== "" || $("brain-status").classList.contains("error")) {
        throw new Error("Expected #brain-status cleared after enabling Run background AI, got: " + $("brain-status").textContent);
      }

      // Non-consent Brain error must remain intact after Settings close
      brainView = { ...brainView, accepted: false, reason: "", errorCode: "", error: "Daily AI limit reached." };
      paintBrain(brainSnapshot, brainView);
      $("settings").dispatchEvent(new window.Event("close"));
      while (window.__stateBag.prefsResolvers.length) window.__stateBag.prefsResolvers.shift()();
      await new Promise((r) => setTimeout(r, 20));
      if ($("brain-status").textContent !== "Daily AI limit reached.") {
        throw new Error("Non-consent Brain error must not be cleared by Settings close");
      }
    })()`);
  } finally {
    h.dom.window.close();
  }
}

async function testBug3DialogEscBusyVsIdle() {
  for (const mountAfter of [false, true]) {
    const h = bootJsdomHarness({ mountSaveListAfterWire: mountAfter });
    try {
      await h.run(`(async () => {
        globalThis.__calls = [];
        globalThis.__saveResolve = null;
        globalThis.__prepareResolve = null;
        window.morrowMotion = {
          rows() {}, enter() {}, prepare() {}, dialogIn() {}, fadePane() {}, bindChrome() {},
          wantsCloseMotion: () => true,
          openModal(d) { if (!d.open) d.showModal(); },
          closeModal(d) { d.dataset.closing = "1"; if (d.open) d.close(); delete d.dataset.closing; return Promise.resolve(); },
          dialogOut(d) { return Promise.resolve(); },
        };
        call = async (ch, payload) => {
          globalThis.__calls.push({ ch, payload });
          if (ch === "mail:attachmentSaveList") {
            if (payload.action === "add") return { items: [{ id: "att1", filename: "doc.pdf", subject: "Subj", date: "2026-12-16T00:00:00Z" }] };
            if (payload.action === "prepare") return new Promise((resolve) => { globalThis.__prepareResolve = resolve; });
            if (payload.action === "save") return new Promise((resolve) => { globalThis.__saveResolve = resolve; });
            return { items: [] };
          }
          if (ch === "mail:localFolders") return { id: LOCAL_ACCOUNT_ID, folders: { primary: [{ id: "local-folder:archive", name: "Archive", path: "Archive" }], more: [] } };
          if (ch === "mail:mboxJobs") return [{ id: "job-1", format: "mbox", status: "importing", running: true, files: [{ name: "archive.mbox", size: 100 }], totalBytes: 100, consumedBytes: 20, phaseBytes: 10, detail: "Importing", destination: "local-folder:archive", errors: [] }];
          if (ch === "mail:mboxStatus") return { id: "job-1", format: "mbox", status: "importing", running: true, files: [{ name: "archive.mbox", size: 100 }], totalBytes: 100, consumedBytes: 20, phaseBytes: 10, detail: "Importing", destination: "local-folder:archive", errors: [] };
          if (ch === "mail:mboxCancel") return { id: "job-1", format: "mbox", status: "importing", running: true, files: [{ name: "archive.mbox", size: 100 }], totalBytes: 100, consumedBytes: 20, phaseBytes: 10, detail: "Stopping", destination: "local-folder:archive", errors: [] };
          return { ok: true };
        };

        wire();
        if (${mountAfter}) {
          readerAttachmentSaveList = window.morrowAttachmentSaveList.mount({
            call, notify: showStatus, formatDate: () => "Dec 16",
          });
        }

        // 3a. reader-save-list busy saveRequest + busy prepare vs idle
        await readerAttachmentSaveList.add({ id: "m1", accountId: "a1", folderId: "INBOX", bodyEpoch: 1 }, { id: "att1", filename: "doc.pdf" });
        $("reader-save-list-open").click();
        const slDlg = $("reader-save-list");
        if (!slDlg.open) throw new Error("reader-save-list should open");

        // Busy prepare (no saveRequest yet): Esc must not close
        $("reader-save-list-next").click();
        await new Promise((r) => setTimeout(r, 0));
        const evPrep = new window.Event("cancel", { cancelable: true });
        slDlg.dispatchEvent(evPrep);
        await new Promise((r) => setTimeout(r, 0));
        if (!evPrep.defaultPrevented || !slDlg.open || slDlg.dataset.closing === "1") {
          throw new Error("reader-save-list closed on Esc while prepare was busy");
        }
        globalThis.__prepareResolve({ reviewId: "rev-1", directory: "/tmp/out", files: [{ id: "att1", filename: "doc.pdf", subject: "Subj", date: "2026-12-16T00:00:00Z" }] });
        await new Promise((r) => setTimeout(r, 10));

        // Busy saveRequest: Esc cancels remaining saves and keeps dialog open
        $("reader-save-list-next").click();
        await new Promise((r) => setTimeout(r, 0));
        const evSave = new window.Event("cancel", { cancelable: true });
        slDlg.dispatchEvent(evSave);
        await new Promise((r) => setTimeout(r, 0));
        if (!evSave.defaultPrevented || !slDlg.open || slDlg.dataset.closing === "1") {
          throw new Error("reader-save-list force-closed on Esc while saving");
        }
        if (!globalThis.__calls.some((c) => c.ch === "mail:cancelAttachmentRequest")) {
          throw new Error("Esc during saveRequest must call mail:cancelAttachmentRequest");
        }
        globalThis.__saveResolve({ files: [{ id: "att1", filename: "doc.pdf", status: "cancelled", subject: "Subj", date: "2026-12-16T00:00:00Z" }] });
        await new Promise((r) => setTimeout(r, 10));

        // Idle reader-save-list: Esc dismisses cleanly
        const evSlIdle = new window.Event("cancel", { cancelable: true });
        slDlg.dispatchEvent(evSlIdle);
        await new Promise((r) => setTimeout(r, 10));
        if (slDlg.open) throw new Error("Idle reader-save-list should close on Esc");

        // 3b. mbox-import running vs idle
        await openMboxImport("local-folder:archive", "mbox");
        const mboxDlg = $("mbox-import");
        if (!mboxDlg.open || !mboxReview?.job?.running) throw new Error("mbox-import running job should be open");
        const evMboxBusy = new window.Event("cancel", { cancelable: true });
        mboxDlg.dispatchEvent(evMboxBusy);
        await new Promise((r) => setTimeout(r, 10));
        if (!evMboxBusy.defaultPrevented || !mboxDlg.open || mboxDlg.dataset.closing === "1") {
          throw new Error("mbox-import force-closed on Esc while running");
        }
        if (!globalThis.__calls.some((c) => c.ch === "mail:mboxCancel")) {
          throw new Error("Esc on running mbox-import must call mail:mboxCancel");
        }
        mboxReview.job.running = false;
        const evMboxIdle = new window.Event("cancel", { cancelable: true });
        mboxDlg.dispatchEvent(evMboxIdle);
        await new Promise((r) => setTimeout(r, 10));
        if (mboxDlg.open) throw new Error("Idle mbox-import should close on Esc");

        // 3c. local-transfer running vs idle
        state.accounts = [{
          id: "a1", email: "user@example.test", platform: "imap", imapSmtpProfile: "custom",
          imapUsername: "user@example.test", authKind: "password", mailTransport: "imap", bodyEpoch: 1,
          imapSmtpCustom: { imap: { host: "imap.fixture.invalid", port: 993, tls: true }, smtp: { host: "smtp.fixture.invalid", port: 465, tls: true } },
          folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] },
        }];
        state.localAccount = { id: LOCAL_ACCOUNT_ID, folders: { primary: [{ id: "local-folder:archive", name: "Archive", path: "Archive" }], more: [] } };
        state.emails = [{ id: "m1", accountId: "a1", folderId: "INBOX", subject: "Msg", isDraft: false }];
        await openLocalTransfer([state.emails[0]], "copy");
        const ltDlg = $("local-transfer");
        if (!ltDlg.open) throw new Error("local-transfer should be open");
        localTransfer.running = true;
        const evLtBusy = new window.Event("cancel", { cancelable: true });
        ltDlg.dispatchEvent(evLtBusy);
        await new Promise((r) => setTimeout(r, 10));
        if (!evLtBusy.defaultPrevented || !ltDlg.open || ltDlg.dataset.closing === "1" || !localTransfer.stop) {
          throw new Error("local-transfer force-closed or missed stop=true on Esc while running");
        }
        if (!/Stopping after the current message/.test($("local-transfer-status").textContent)) {
          throw new Error("local-transfer did not update stopping status on Esc");
        }
        localTransfer.running = false;
        const evLtIdle = new window.Event("cancel", { cancelable: true });
        ltDlg.dispatchEvent(evLtIdle);
        await new Promise((r) => setTimeout(r, 10));
        if (ltDlg.open) throw new Error("Idle local-transfer should close on Esc");

        // 3d. General non-busy dialog closes normally on Esc
        openDialog("about-dialog");
        const aboutDlg = $("about-dialog");
        const evAbout = new window.Event("cancel", { cancelable: true });
        aboutDlg.dispatchEvent(evAbout);
        await new Promise((r) => setTimeout(r, 10));
        if (aboutDlg.open) throw new Error("General non-busy dialog should close on Esc");
      })()`);
    } finally {
      h.dom.window.close();
    }
  }
}

async function runOfflineTests() {
  await testBug1TranslateWindowOrphanOnSwitch();
  await testBug2SettingsCloseAgentAndBrainStatus();
  await testBug3DialogEscBusyVsIdle();
  console.log("r14-w3b-app-dialog-esc-status-fixes-ok (JSDOM verified)");
}

function findChrome() {
  const candidates = [
    process.env.CHROME_PATH,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

function startStaticServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanUrl = decodeURIComponent((req.url || "/").split("?")[0]);
      if (cleanUrl === "/favicon.ico") {
        res.writeHead(204).end();
        return;
      }
      if (cleanUrl === "/renderer/features-catalog.js" && !fs.existsSync(path.join(root, "renderer", "features-catalog.js"))) {
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" }).end("");
        return;
      }
      const rel = cleanUrl === "/" ? "renderer/index.html" : cleanUrl.replace(/^\/+/, "");
      const target = path.resolve(root, rel);
      if (!target.startsWith(root + path.sep) && target !== root) {
        res.writeHead(403).end("Forbidden");
        return;
      }
      fs.readFile(target, (err, body) => {
        if (err) {
          res.writeHead(404).end("Not found");
          return;
        }
        res.writeHead(200, { "Content-Type": contentTypeFor(target) }).end(body);
      });
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function connectCdp(chromePath) {
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-r14w3b-cdp-"));
  const chrome = spawn(chromePath, [
    "--headless=new",
    "--disable-gpu",
    "--no-sandbox",
    "--remote-debugging-port=0",
    `--user-data-dir=${userDataDir}`,
    "about:blank",
  ], { stdio: ["ignore", "pipe", "pipe"] });

  const wsUrl = await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("Chrome DevTools startup timed out")), 15000);
    let stderr = "";
    chrome.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timeout);
        resolve(match[1]);
      }
    });
    chrome.on("exit", (code) => {
      clearTimeout(timeout);
      reject(new Error(`Chrome exited early (${code}): ${stderr}`));
    });
  });

  const targetRes = await fetch(`${wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "")}/json/new?about:blank`, { method: "PUT" });
  const target = await targetRes.json();
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  const errors = [];
  ws.addEventListener("message", (event) => {
    const msg = JSON.parse(event.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
      else resolve(msg.result);
    } else if (msg.method === "Runtime.exceptionThrown") {
      errors.push(msg.params?.exceptionDetails?.text || "Runtime.exceptionThrown");
    } else if (msg.method === "Log.entryAdded" && msg.params?.entry?.level === "error") {
      errors.push(msg.params.entry.text);
    }
  });

  const cdp = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const evalPage = async (expression, userGesture = false) => {
    const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true, userGesture });
    if (res.exceptionDetails) {
      throw new Error(`CDP eval error: ${res.exceptionDetails.exception?.description || res.exceptionDetails.text}`);
    }
    return res.result?.value;
  };
  await cdp("Page.enable");
  await cdp("Runtime.enable");
  await cdp("Log.enable");
  return { chrome, ws, userDataDir, cdp, evalPage, errors };
}

async function runCdpTests() {
  const chromePath = findChrome();
  if (!chromePath) throw new Error("Headless Chrome binary not found for --cdp run");
  const { server, baseUrl } = await startStaticServer();
  const { chrome, ws, userDataDir, cdp, evalPage, errors } = await connectCdp(chromePath);
  const cleanup = () => {
    try { ws.close(); } catch {}
    try { chrome.kill("SIGKILL"); } catch {}
    try { server.close(); } catch {}
    try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch {}
  };

  const pressEscape = async () => {
    await cdp("Input.dispatchKeyEvent", { type: "rawKeyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 });
    await tick(60);
  };

  try {
    await cdp("Emulation.setDeviceMetricsOverride", { width: 1280, height: 860, deviceScaleFactor: 1, mobile: false });
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.__hold = { trOpen: [], trReports: [], trStarts: [], trCancels: [], trStartWaiters: null, slCancel: [], mboxCancel: [], triage: [], prefs: [] };
        window.__bgConsent = false;
        window.morrow = {
          on() {},
          removeListener() {},
          openTranslateWindow(seed) {
            return new Promise((resolve) => { window.__hold.trOpen.push({ seed, resolve }); });
          },
          reportTranslate(payload) {
            window.__hold.trReports.push(payload);
            return Promise.resolve({ success: true, data: true });
          },
          invoke: async (ch, p = {}) => {
            if (ch === "mail:listAccounts") {
              return { success: true, data: [{
                id: "a1", email: "a1@example.test", platform: "imap", imapSmtpProfile: "custom",
                imapUsername: "a1@example.test", authKind: "password", mailTransport: "imap", bodyEpoch: 1,
                imapSmtpCustom: { imap: { host: "imap.fixture.invalid", port: 993, tls: true }, smtp: { host: "smtp.fixture.invalid", port: 465, tls: true } },
                folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", total: 1 }], more: [] },
              }] };
            }
            if (ch === "mail:listFromCache") return { success: true, data: { emails: [{ id: "m1", accountId: "a1", folderId: "INBOX", subject: "Msg 1", textBody: "Alpha body", bodyComplete: true, hasBody: true }], total: 1, initialSyncDone: true } };
            if (ch === "mail:localFolders") return { success: true, data: { id: "__morrow_local__", folders: { primary: [{ id: "local-folder:archive", name: "Archive", path: "Archive" }], more: [] } } };
            if (ch === "mail:attachmentSaveList") {
              if (p.action === "add") return { success: true, data: { items: [{ id: "att1", filename: "doc.pdf", subject: "Msg 1", date: "2026-12-16T00:00:00Z" }] } };
              if (p.action === "prepare") return { success: true, data: { reviewId: "rev-1", directory: "/tmp/out", files: [{ id: "att1", filename: "doc.pdf", subject: "Msg 1", date: "2026-12-16T00:00:00Z" }] } };
              if (p.action === "save") return new Promise((resolve) => { window.__hold.slSave = resolve; });
              return { success: true, data: { items: [] } };
            }
            if (ch === "mail:cancelAttachmentRequest") { window.__hold.slCancel.push(p); return { success: true }; }
            if (ch === "mail:mboxJobs") return { success: true, data: [{ id: "job-1", format: "mbox", status: "importing", running: true, files: [{ name: "archive.mbox", size: 100 }], totalBytes: 100, consumedBytes: 20, phaseBytes: 10, detail: "Importing", destination: "local-folder:archive", errors: [] }] };
            if (ch === "mail:mboxStatus") return { success: true, data: { id: "job-1", format: "mbox", status: "importing", running: true, files: [{ name: "archive.mbox", size: 100 }], totalBytes: 100, consumedBytes: 20, phaseBytes: 10, detail: "Importing", destination: "local-folder:archive", errors: [] } };
            if (ch === "mail:mboxCancel") { window.__hold.mboxCancel.push(p); return { success: true, data: { id: "job-1", format: "mbox", status: "importing", running: true, files: [{ name: "archive.mbox", size: 100 }], totalBytes: 100, consumedBytes: 20, phaseBytes: 10, detail: "Stopping", destination: "local-folder:archive", errors: [] } }; }
            if (ch === "mail:translateStart") {
              window.__hold.trStarts.push(p);
              if (window.__hold.trStartWaiters) {
                return new Promise((resolve) => { window.__hold.trStartWaiters.push(resolve); });
              }
              return { success: true };
            }
            if (ch === "mail:translateCancel") { window.__hold.trCancels.push(p); return { success: true, cancelled: true }; }
            if (ch === "nativeAgent:triage") return new Promise((resolve) => { window.__hold.triage.push(resolve); });
            if (ch === "nativeAgent:home:todosCached") return { success: true, data: { accepted: false, reason: "consent_required", error: "Automatic processing is off. Choose Run background AI under Automatic processing in Settings -> AI." } };
            if (ch === "nativeAgent:history") return { success: true, data: { runs: [] } };
            if (ch === "nativeAgent:chatHistory") return { success: true, data: { turns: [] } };
            if (ch === "emailBrain:refresh") return { success: true, data: { accepted: false, mode: "refresh", reason: "consent_required", errorCode: "ai-consent-required", error: "Automatic processing is off. Choose Run background AI under Automatic processing in Settings -> AI." } };
            if (ch === "emailBrain:getCached") return { success: true, data: {} };
            if (ch === "host:aiConsentStatus") return { ready: true, background: window.__bgConsent };
            if (ch === "host:aiGetConfig") return { data: { authMode: "api_key", hasKey: true } };
            if (ch === "morrow:configGetPrefs") return new Promise((resolve) => { window.__hold.prefs.push(() => resolve({})); });
            if (ch === "morrow:configGetMailView") return { layout: "right" };
            if (ch === "morrow:configGetTheme") return "light";
            if (ch === "morrow:configGetAccent") return "#193C34";
            if (ch === "mail:takeNotificationTarget") return { success: true, data: null };
            if (ch === "mail:listSnoozed" || ch === "mail:listScheduled") return { success: true, data: [] };
            return { success: true, data: null };
          },
        };
      })()`,
    });

    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    await evalPage(`new Promise((resolve, reject) => {
      const deadline = Date.now() + 8000;
      const check = () => {
        if (window.morrowAttachmentSaveList && typeof openMboxImport === "function" && typeof startTranslate === "function") return resolve(true);
        if (Date.now() > deadline) return reject(new Error("index.html did not boot in CDP"));
        setTimeout(check, 20);
      };
      check();
    })`);

    // 1. Real Chrome Escape on busy reader-save-list, mbox-import, local-transfer, and idle about-dialog
    await evalPage(`(async () => {
      await readerAttachmentSaveList.add({ id: "m1", accountId: "a1", folderId: "INBOX", bodyEpoch: 1 }, { id: "att1", filename: "doc.pdf" });
      $("reader-save-list-open").click();
      $("reader-save-list-next").click();
      await new Promise((r) => setTimeout(r, 30));
      $("reader-save-list-next").click();
      await new Promise((r) => setTimeout(r, 20));
    })()`, true);
    await pressEscape();
    const slBusyResult = await evalPage(`(() => ({
      open: $("reader-save-list").open,
      cancelCalls: window.__hold.slCancel.length,
    }))()`);
    assert.equal(slBusyResult.open, true, "CDP: busy reader-save-list must stay open on real Escape");
    assert.equal(slBusyResult.cancelCalls, 1, "CDP: real Escape on busy reader-save-list must cancel save");
    await evalPage(`(async () => {
      window.__hold.slSave({ success: true, data: { files: [{ id: "att1", filename: "doc.pdf", status: "cancelled", subject: "Msg 1", date: "2026-12-16T00:00:00Z" }] } });
      await new Promise((r) => setTimeout(r, 30));
    })()`);
    await pressEscape();
    await tick(220);
    assert.equal(await evalPage(`$("reader-save-list").open`), false, "CDP: idle reader-save-list closes on real Escape");

    await evalPage(`openMboxImport("local-folder:archive", "mbox")`, true);
    await tick(30);
    await pressEscape();
    const mboxBusy = await evalPage(`({ open: $("mbox-import").open, cancelCalls: window.__hold.mboxCancel.length })`);
    assert.equal(mboxBusy.open, true, "CDP: running mbox-import must stay open on real Escape");
    assert.equal(mboxBusy.cancelCalls, 1, "CDP: real Escape on running mbox-import must trigger mboxCancel");
    await evalPage(`(() => { mboxReview.job.running = false; })()`);
    await pressEscape();
    await tick(240);
    assert.equal(await evalPage(`$("mbox-import").open`), false, "CDP: idle mbox-import closes on real Escape");

    await evalPage(`openLocalTransfer([state.emails[0]], "copy")`, true);
    await tick(30);
    await evalPage(`(() => { localTransfer.running = true; })()`, true);
    await pressEscape();
    const ltBusy = await evalPage(`({ open: $("local-transfer").open, stop: localTransfer.stop, status: $("local-transfer-status").textContent })`);
    assert.equal(ltBusy.open, true, "CDP: running local-transfer must stay open on real Escape");
    assert.equal(ltBusy.stop, true, "CDP: real Escape on running local-transfer sets stop=true");
    assert.match(ltBusy.status, /Stopping after the current message/);
    await evalPage(`(() => { localTransfer.running = false; })()`);
    await pressEscape();
    await tick(240);
    assert.equal(await evalPage(`$("local-transfer").open`), false, "CDP: idle local-transfer closes on real Escape");

    await evalPage(`openDialog("about-dialog")`);
    await tick(30);
    await pressEscape();
    await tick(240);
    assert.equal(await evalPage(`$("about-dialog").open`), false, "CDP: idle about-dialog closes on real Escape");

    // 2. Real Chrome #1286 + #1292
    const cdpFlow = await evalPage(`(async () => {
      // #1286
      const eA = { id: "m-a", accountId: "a1", subject: "Alpha", textBody: "Hello Alpha" };
      const eB = { id: "m-b", accountId: "a1", subject: "Beta", textBody: "Hello Beta" };
      state.email = eA;
      renderReader(false);
      const pTr = startTranslate(eA);
      const trReqId = window.__hold.trOpen[0].seed.reqId;
      state.email = eB;
      renderReader(false);
      window.__hold.trOpen.shift().resolve({ ok: true, id: 1 });
      await pTr;

      // #1286 fast/cached done arriving before mail:translateStart settles
      window.__hold.trStartWaiters = [];
      const pTrFast = startTranslate(eB);
      const fastReqId = window.__hold.trOpen[0].seed.reqId;
      window.__hold.trOpen.shift().resolve({ ok: true, id: 2 });
      const fastWaitDeadline = Date.now() + 2000;
      while (!window.__hold.trStartWaiters.length) {
        if (Date.now() > fastWaitDeadline) throw new Error("CDP: mail:translateStart did not become in-flight");
        await new Promise((r) => setTimeout(r, 5));
      }
      onTranslateEvent({ reqId: fastReqId, type: "node", nodeId: "n0", status: "success", translatedText: "Fast Beta" });
      onTranslateEvent({ reqId: fastReqId, type: "done" });
      window.__hold.trStartWaiters.shift()({ success: true });
      window.__hold.trStartWaiters = null;
      await pTrFast;
      const fastState = {
        text: state.translate?.texts?.n0 || "",
        error: state.translate?.error || "",
        pending: !!state.translate?.pending,
        cancelled: !!state.translate?.cancelled,
      };

      // #1292 Agent + Brain
      showPrimary("agent", "agent-panel");
      paintAgent({ accepted: false, reason: "consent_required", errorCode: "ai-consent-required", error: "Automatic processing is off. Choose Run background AI under Automatic processing in Settings -> AI." }, "");
      const pTriage = runTriage();
      const triageBeforeClose = $("agent-status").textContent;
      window.__bgConsent = true;
      $("settings").dispatchEvent(new Event("close"));
      while (window.__hold.prefs.length) window.__hold.prefs.shift()();
      await new Promise((r) => setTimeout(r, 40));
      const triageAfterClose = $("agent-status").textContent;
      const openAiHiddenAfterClose = $("agent-open-ai-settings").hidden;
      window.__hold.triage.shift()({ reason: "ready", updatedAt: "2026-12-16T04:00:00Z", sections: [] });
      await pTriage;

      showPrimary("brain", "brain");
      await requestBrainJob(["emailBrain:refresh"], "refresh", { source: "open" });
      const brainBeforeClose = $("brain-status").textContent;
      $("settings").dispatchEvent(new Event("close"));
      while (window.__hold.prefs.length) window.__hold.prefs.shift()();
      await new Promise((r) => setTimeout(r, 40));
      const brainAfterClose = $("brain-status").textContent;
      const brainErrAfterClose = $("brain-status").classList.contains("error");

      return {
        trReports: window.__hold.trReports,
        trCancels: window.__hold.trCancels,
        trReqId,
        fastReqId,
        fastState,
        trStartsLen: window.__hold.trStarts.length,
        triageBeforeClose,
        triageAfterClose,
        openAiHiddenAfterClose,
        brainBeforeClose,
        brainAfterClose,
        brainErrAfterClose,
      };
    })()`);

    assert.equal(cdpFlow.trStartsLen, 1);
    assert.ok(cdpFlow.trReports.some((r) => r.reqId === cdpFlow.trReqId && r.type === "error" && /cancelled/i.test(r.message)));
    assert.equal(cdpFlow.trCancels.some((c) => c.reqId === cdpFlow.fastReqId), false);
    assert.equal(cdpFlow.trReports.some((r) => r.reqId === cdpFlow.fastReqId), false);
    assert.equal(cdpFlow.fastState.text, "Fast Beta");
    assert.equal(cdpFlow.fastState.error, "");
    assert.equal(cdpFlow.fastState.pending, false);
    assert.equal(cdpFlow.fastState.cancelled, false);
    assert.equal(cdpFlow.triageBeforeClose, "Working…");
    assert.equal(cdpFlow.triageAfterClose, "Working…");
    assert.equal(cdpFlow.openAiHiddenAfterClose, true);
    assert.match(cdpFlow.brainBeforeClose, /Automatic processing is off/);
    assert.equal(cdpFlow.brainAfterClose, "");
    assert.equal(cdpFlow.brainErrAfterClose, false);
    assert.deepEqual(errors, [], `Unexpected Chromium console/runtime errors: ${errors.join("; ")}`);
    console.log("cdp-r14-w3b-app-dialog-esc-status-fixes-ok");
  } finally {
    cleanup();
  }
}

async function main() {
  if (process.argv.includes("--cdp")) {
    await runOfflineTests();
    await runCdpTests();
  } else {
    await runOfflineTests();
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
