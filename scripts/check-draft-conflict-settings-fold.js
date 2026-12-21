"use strict";
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function loadAppJsWithoutAutoBoot() {
  return fs
    .readFileSync(path.join(root, "renderer", "app.js"), "utf8")
    .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
}

function bootHarness(url = "https://fixture.invalid/") {
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, { url, pretendToBeVisual: true, runScripts: "outside-only" });
  const win = dom.window;
  win.HTMLElement.prototype.scrollIntoView = () => {};
  win.HTMLElement.prototype.getClientRects = () => [{ left: 0, top: 0, right: 120, bottom: 20, width: 120, height: 20 }];
  win.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };
  win.requestAnimationFrame = (cb) => { cb(); return 1; };
  win.cancelAnimationFrame = () => {};
  if (!win.HTMLDialogElement.prototype.showModal) {
    win.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    win.HTMLDialogElement.prototype.close = function () { this.open = false; this.dispatchEvent(new win.Event("close")); };
  }
  const ctx = dom.getInternalVMContext();
  win.morrowDisplayFormat = require(path.join(root, "shared", "display-format"));
  win.morrowComposePolicy = require(path.join(root, "shared", "compose-policy"));
  win.morrowMailContextOwner = require(path.join(root, "shared", "mail-context-owner"));
  win.morrowMailColumns = require(path.join(root, "shared", "mail-columns"));
  for (const script of ["mail-html-sanitizer", "compose-format", "reader-find"]) {
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", `${script}.js`), "utf8"), ctx);
  }
  vm.runInContext(loadAppJsWithoutAutoBoot(), ctx);
  vm.runInContext("if (typeof refreshMailVacation === 'function') refreshMailVacation = async () => {};", ctx);
  return { dom, win, doc: win.document, run: (code) => vm.runInContext(code, ctx) };
}

async function testBug1DraftConflictPreservedWhenReadDraftWordingFails() {
  const h = bootHarness();
  try {
    const result = await h.run(`(async () => {
      const account = {
        id: "acct-1",
        email: "me@example.test",
        platform: "imap",
        status: "connected",
        bodyEpoch: 2,
        folders: [{ id: "INBOX", name: "Inbox" }],
      };
      state.accounts = [account];
      state.accountId = account.id;
      state.composeMeta = { accountId: account.id, fromAddress: account.email };
      state.composeSession = 7;
      state.draftId = "draft-42";
      state.draftRevision = "rev-1";
      $("compose").open = true;
      $("compose-to").value = "to@example.test";
      $("compose-subject").value = "Local draft";
      $("compose-body").value = "Local unsaved wording";

      const compareCalls = [];
      window.morrowComposeDraftTools = {
        compare(local, newer) { compareCalls.push({ local, newer }); },
      };

      const conflictMessage = "A newer draft exists on the server. Your unsaved edits are still here.";
      call = async (channel) => {
        if (channel === "mail:upsertDraft") {
          const err = new Error(conflictMessage);
          err.code = "draft_conflict";
          throw err;
        }
        if (channel === "mail:readDraftWording") {
          const err = new Error("Draft was deleted or is no longer available.");
          err.code = "draft_unavailable";
          throw err;
        }
        throw new Error("unexpected channel: " + channel);
      };

      const saved = await saveDraft();
      return {
        saved,
        statusText: $("compose-status").textContent,
        statusError: $("compose-status").classList.contains("error"),
        compareCount: compareCalls.length,
      };
    })()`);

    assert.equal(result.saved, false, "saveDraft must return false when conflict compare cannot load newer draft");
    assert.equal(
      result.statusText,
      "A newer draft exists on the server. Your unsaved edits are still here.",
      "draft_conflict message must not be overwritten by draft_unavailable from mail:readDraftWording"
    );
    assert.equal(result.statusError, true, "compose status must stay marked as an error");
    assert.equal(result.compareCount, 0, "compare UI must not open when readDraftWording fails");

    // Positive path: when readDraftWording succeeds, compare UI opens and keeps local edits.
    const okResult = await h.run(`(async () => {
      const compareCalls = [];
      window.morrowComposeDraftTools = {
        compare(local, newer) { compareCalls.push({ local, newer }); },
      };
      call = async (channel) => {
        if (channel === "mail:upsertDraft") {
          const err = new Error("A newer draft exists on the server.");
          err.code = "draft_conflict";
          throw err;
        }
        if (channel === "mail:readDraftWording") {
          return {
            id: "draft-42",
            accountId: "acct-1",
            bodyEpoch: 2,
            revision: "rev-2",
            subject: "Server draft",
            to: "to@example.test",
            cc: "",
            bcc: "",
            htmlBody: "<p>Server wording</p>",
          };
        }
        throw new Error("unexpected channel: " + channel);
      };
      const saved = await saveDraft();
      return {
        saved,
        statusText: $("compose-status").textContent,
        compareCount: compareCalls.length,
      };
    })()`);

    assert.equal(okResult.saved, true, "saveDraft returns true once conflict compare opens");
    assert.equal(okResult.compareCount, 1, "compare UI must open with newer server draft");
    assert.equal(okResult.statusText, "The newer draft was kept. Your unsaved edits are still here.");
  } finally {
    h.dom.window.close();
  }
}

async function testBug2SettingsFoldInertClearedOnMailboxSwitchAndCancel() {
  const h = bootHarness();
  try {
    // Case A: ooo fold pending for acct-a, switch open fold to mailbox and call changeSettingsMailbox("acct-b").
    // When acct-a's loadVacation later resolves (pending mismatch), ooo fold must NOT stay inert/aria-busy/loading.
    const caseA = await h.run(`(async () => {
      state.accounts = [
        { id: "acct-a", email: "a@example.test", platform: "imap", authKind: "password", folders: [] },
        { id: "acct-b", email: "b@example.test", platform: "imap", authKind: "password", folders: [] },
      ];
      state.accountId = "acct-a";
      state.settingsAccountId = "acct-a";
      $("settings").open = true;

      const oooFold = document.querySelector('#settings .fold[data-fold="ooo"]');
      const mailboxFold = document.querySelector('#settings .fold[data-fold="mailbox"]');
      const oooPanel = oooFold.querySelector(".fold-panel");
      for (const f of document.querySelectorAll("#settings .fold")) f.classList.remove("is-open");
      oooFold.classList.add("is-open");

      let resolveOooA;
      loadVacation = () => new Promise((resolve) => { resolveOooA = resolve; });
      loadSettingsCapabilities = async () => {};
      loadGoogleOauthClient = async () => {};
      afterPaint = (cb) => Promise.resolve().then(cb);

      const pendingOooA = loadSettingsFold("ooo");
      // Let afterPaint run so inert/aria-busy/.fold-loading are applied.
      await Promise.resolve();
      await Promise.resolve();

      const duringLoad = {
        inert: Boolean(oooPanel.inert),
        ariaBusy: oooPanel.getAttribute("aria-busy"),
        hasLoading: Boolean(oooFold.querySelector(".fold-loading")),
      };

      // User switches to mailbox fold and changes settings mailbox to acct-b while ooo:acct-a is still in flight.
      oooFold.classList.remove("is-open");
      mailboxFold.classList.add("is-open");
      await changeSettingsMailbox("acct-b");

      const afterSwitchBeforeResolve = {
        inert: Boolean(oooPanel.inert),
        ariaBusy: oooPanel.getAttribute("aria-busy"),
        hasLoading: Boolean(oooFold.querySelector(".fold-loading")),
      };

      resolveOooA(true);
      await pendingOooA;
      await Promise.resolve();

      const afterResolve = {
        inert: Boolean(oooPanel.inert),
        ariaBusy: oooPanel.getAttribute("aria-busy"),
        hasLoading: Boolean(oooFold.querySelector(".fold-loading")),
      };

      return { duringLoad, afterSwitchBeforeResolve, afterResolve };
    })()`);

    assert.equal(caseA.duringLoad.inert, true, "ooo panel should be inert while loading");
    assert.equal(caseA.duringLoad.ariaBusy, "true", "ooo panel should set aria-busy while loading");
    assert.equal(caseA.duringLoad.hasLoading, true, "ooo fold should render .fold-loading while loading");

    assert.equal(caseA.afterSwitchBeforeResolve.inert, false, "ooo panel must not stay inert after changeSettingsMailbox cancels its pending load");
    assert.equal(caseA.afterSwitchBeforeResolve.ariaBusy, null, "ooo panel must clear aria-busy when no ooo pending remains");
    assert.equal(caseA.afterSwitchBeforeResolve.hasLoading, false, "ooo fold must remove .fold-loading when no ooo pending remains");

    assert.equal(caseA.afterResolve.inert, false, "ooo panel must remain interactive after cancelled request settles");
    assert.equal(caseA.afterResolve.ariaBusy, null, "ooo panel must keep aria-busy cleared after cancelled request settles");
    assert.equal(caseA.afterResolve.hasLoading, false, "ooo fold must keep .fold-loading removed after cancelled request settles");

    // Case B: ooo stays open during mailbox switch; old ooo:acct-a settling must NOT clear active ooo:acct-b loading state.
    const caseB = await h.run(`(async () => {
      state.settingsAccountId = "acct-a";
      settingsFoldLoaded.clear();
      settingsFoldPending.clear();
      const oooFold = document.querySelector('#settings .fold[data-fold="ooo"]');
      const oooPanel = oooFold.querySelector(".fold-panel");
      for (const f of document.querySelectorAll("#settings .fold")) f.classList.remove("is-open");
      oooFold.classList.add("is-open");

      const resolvers = {};
      loadVacation = () => {
        const id = settingsAccount()?.id;
        return new Promise((resolve) => { resolvers[id] = resolve; });
      };
      afterPaint = (cb) => Promise.resolve().then(cb);

      const pendingA = loadSettingsFold("ooo");
      await Promise.resolve();
      await Promise.resolve();

      const switchPromise = changeSettingsMailbox("acct-b");
      await Promise.resolve();
      await Promise.resolve();

      // Old acct-a finishes while acct-b is still loading.
      resolvers["acct-a"](true);
      await pendingA;
      await Promise.resolve();

      const whileBStillPending = {
        inert: Boolean(oooPanel.inert),
        ariaBusy: oooPanel.getAttribute("aria-busy"),
        hasLoading: Boolean(oooFold.querySelector(".fold-loading")),
      };

      resolvers["acct-b"](true);
      await switchPromise;
      await Promise.resolve();

      const afterBFinishes = {
        inert: Boolean(oooPanel.inert),
        ariaBusy: oooPanel.getAttribute("aria-busy"),
        hasLoading: Boolean(oooFold.querySelector(".fold-loading")),
      };

      return { whileBStillPending, afterBFinishes };
    })()`);

    assert.equal(caseB.whileBStillPending.inert, true, "old ooo:acct-a settling must not clear inert while ooo:acct-b is active");
    assert.equal(caseB.whileBStillPending.ariaBusy, "true", "old ooo:acct-a settling must not clear aria-busy while ooo:acct-b is active");
    assert.equal(caseB.whileBStillPending.hasLoading, true, "old ooo:acct-a settling must not remove .fold-loading while ooo:acct-b is active");

    assert.equal(caseB.afterBFinishes.inert, false, "ooo panel must unlock once ooo:acct-b completes");
    assert.equal(caseB.afterBFinishes.ariaBusy, null, "ooo panel must clear aria-busy once ooo:acct-b completes");
    assert.equal(caseB.afterBFinishes.hasLoading, false, "ooo fold must remove .fold-loading once ooo:acct-b completes");

    // Case C: closeAiSettings deletes pending ai: fold; once in-flight ai load settles, ai fold must not stay inert.
    const caseC = await h.run(`(async () => {
      settingsFoldLoaded.clear();
      settingsFoldPending.clear();
      $("settings").open = true;
      const aiFold = document.querySelector('#settings .fold[data-fold="ai"]');
      const aiPanel = aiFold.querySelector(".fold-panel");
      for (const f of document.querySelectorAll("#settings .fold")) f.classList.remove("is-open");
      aiFold.classList.add("is-open");

      let resolveSettings;
      loadSettings = () => new Promise((resolve) => { resolveSettings = resolve; });
      afterPaint = (cb) => Promise.resolve().then(cb);

      const pendingAi = loadSettingsFold("ai");
      await Promise.resolve();
      await Promise.resolve();

      closeAiSettings();
      resolveSettings();
      await pendingAi;
      await Promise.resolve();

      return {
        inert: Boolean(aiPanel.inert),
        ariaBusy: aiPanel.getAttribute("aria-busy"),
        hasLoading: Boolean(aiFold.querySelector(".fold-loading")),
      };
    })()`);

    assert.equal(caseC.inert, false, "ai panel must not stay inert after closeAiSettings cancels pending load");
    assert.equal(caseC.ariaBusy, null, "ai panel must clear aria-busy after closeAiSettings");
    assert.equal(caseC.hasLoading, false, "ai fold must remove .fold-loading after closeAiSettings");
  } finally {
    h.dom.window.close();
  }
}

(async () => {
  await testBug1DraftConflictPreservedWhenReadDraftWordingFails();
  await testBug2SettingsFoldInertClearedOnMailboxSwitchAndCancel();
  console.log("check-draft-conflict-settings-fold: ok");
})().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
