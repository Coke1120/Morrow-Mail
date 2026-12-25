// Regression checks for Phase 2 Wave 1 Slice B (P2-W1-B):
// 1. [P1-3] renderer/timeline.js: dismissed() clears stored, #timeline-result DOM, #timeline-exports,
//    and restores #timeline-form.hidden = false when idle; handleAccountsUpdated() short-circuits when !dialog.open
//    so 0 timeline:get / timeline:check / timeline:list IPC calls fire while closed.
// 2. [P1-8] renderer/compose-translation.js: #compose-editor MutationObserver and document selectionchange
//    listener attach lazily in open() and detach immediately in close() / dialog close, while preserving
//    100% live edit & selection invalidation while open.
//
// Run: node scripts/check-p2-w1b-timeline-and-compose-lifecycle.js
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function readUtf8Normalized(relPath) {
  return fs.readFileSync(path.join(root, relPath), "utf8").replace(/\r?\n/g, "\n");
}

function createDom() {
  const html = readUtf8Normalized("renderer/index.html");
  const dom = new JSDOM(html, {
    url: "https://fixture.invalid/",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  const { window } = dom;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
  window.requestAnimationFrame = (fn) => setTimeout(() => fn(Date.now()), 0);
  window.cancelAnimationFrame = (id) => clearTimeout(id);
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
  return dom;
}

function checkStaticContracts() {
  const timelineSrc = readUtf8Normalized("renderer/timeline.js");
  assert.match(
    timelineSrc,
    /function handleAccountsUpdated\(\)\s*\{\n\s*if\s*\(!dialog\.open\)\s*return;/,
    "handleAccountsUpdated() must short-circuit immediately when !dialog.open",
  );
  assert.match(
    timelineSrc,
    /function dismissed\(\)[\s\S]*?stored\s*=\s*null;[\s\S]*?node\("timeline-result"\)\.replaceChildren\(\);[\s\S]*?node\("timeline-exports"\)\.hidden\s*=\s*true;/,
    "dismissed() must clear stored, #timeline-result DOM, and hide #timeline-exports",
  );

  const composeTrSrc = readUtf8Normalized("renderer/compose-translation.js");
  assert.doesNotMatch(
    composeTrSrc,
    /^\s{4}new MutationObserver\(invalidate\)\.observe\(editor,/m,
    "compose-translation.js must not attach an always-on MutationObserver during mount()",
  );
  assert.doesNotMatch(
    composeTrSrc,
    /^\s{4}document\.addEventListener\("selectionchange",/m,
    "compose-translation.js must not attach an always-on selectionchange listener during mount()",
  );
}

async function testTimelineClosedLifecycle() {
  const dom = createDom();
  try {
    const ctx = dom.getInternalVMContext();
    vm.runInContext(readUtf8Normalized("renderer/motion.bundle.js"), ctx);
    vm.runInContext(readUtf8Normalized("renderer/timeline.js"), ctx);

    const result = await vm.runInContext(`(async () => {
      const wait = (ms = 20) => new Promise((r) => setTimeout(r, ms));
      const listeners = new Map();
      const calls = [];
      const savedDoc = {
        revision: 1,
        document: {
          timeline_id: "tl-p1-3",
          title: "Saved Timeline P1-3",
          display_timezone: "UTC",
          coverage: { included_message_count: 1, selected_message_count: 1, omitted_message_count: 0 },
          events: [
            {
              occurred_at: "2026-12-20T00:00:00Z",
              date_source: "Header Date",
              summary: "Saved summary item",
              from: { name: "Alice", address: "alice@example.test" },
              to: [{ name: "Bob", address: "bob@example.test" }],
              cc: [],
              attachments: [],
              open_actions: [],
              unclear: [],
              source_thread_id: "th-1",
              source_message_id: "msg-1",
            },
          ],
        },
      };
      const api = {
        on(ch, fn) { listeners.set(ch, fn); },
        removeListener() {},
        async invoke(ch, payload = {}) {
          calls.push({ ch, payload });
          if (ch === "timeline:prepare") {
            return {
              success: true,
              data: {
                manifestToken: "tok-p1-3",
                optionsDigest: "dig-p1-3",
                allowed: true,
                accounts: ["alice@example.test"],
                threads: 1,
                coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
                limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
                messages: [
                  {
                    messageId: "msg-1",
                    accountId: "acc-1",
                    subject: "Subject 1",
                    from: "alice@example.test",
                    date: "2026-12-20T00:00:00Z",
                    dateSource: "Header Date",
                    complete: true,
                  },
                ],
              },
            };
          }
          if (ch === "timeline:check") return { success: true, data: {} };
          if (ch === "timeline:list") return { success: true, data: [{ id: "tl-p1-3", generated_at: "2026-12-20T00:00:00Z" }] };
          if (ch === "timeline:get") return { success: true, data: savedDoc };
          return { success: true, data: {} };
        },
      };

      const tl = window.morrowTimeline.mount({ api });
      await tl.open({ id: "msg-1", accountId: "acc-1", subject: "Subject 1", from: "alice@example.test" });
      document.querySelector("#timeline-saved button").click();
      await wait(30);

      const whileOpenResult = {
        dialogOpen: document.getElementById("timeline-dialog").open,
        resultChildren: document.getElementById("timeline-result").children.length,
        exportsHidden: document.getElementById("timeline-exports").hidden,
        formHidden: document.getElementById("timeline-form").hidden,
      };

      // While open, mail:accountsUpdated still refreshes stored timeline & saved list
      calls.length = 0;
      listeners.get("mail:accountsUpdated")();
      await wait(360);
      const openUpdateGetCalls = calls.filter((c) => c.ch === "timeline:get").length;
      const openUpdateListCalls = calls.filter((c) => c.ch === "timeline:list").length;

      // Schedule an accountsUpdated timer while open, then immediately dismiss before 300ms
      calls.length = 0;
      listeners.get("mail:accountsUpdated")();
      document.getElementById("timeline-close").click();
      await wait(360);
      const pendingTimerCallsAfterDismiss = calls.map((c) => c.ch);

      const afterDismissState = {
        dialogOpen: document.getElementById("timeline-dialog").open,
        resultChildren: document.getElementById("timeline-result").children.length,
        exportsHidden: document.getElementById("timeline-exports").hidden,
        exportConfirmChecked: document.getElementById("timeline-export-confirm").checked,
        formHidden: document.getElementById("timeline-form").hidden,
      };

      // While closed, repeated mail:accountsUpdated events must emit 0 timeline:* IPC calls
      calls.length = 0;
      listeners.get("mail:accountsUpdated")();
      await wait(360);
      listeners.get("mail:accountsUpdated")();
      await wait(360);
      const closedUpdateCalls = calls.map((c) => c.ch);

      return {
        whileOpenResult,
        openUpdateGetCalls,
        openUpdateListCalls,
        pendingTimerCallsAfterDismiss,
        afterDismissState,
        closedUpdateCalls,
      };
    })()`, ctx);

    assert.equal(result.whileOpenResult.dialogOpen, true);
    assert.ok(result.whileOpenResult.resultChildren > 0, "saved timeline should render into #timeline-result");
    assert.equal(result.whileOpenResult.exportsHidden, false);
    assert.equal(result.whileOpenResult.formHidden, true);

    assert.equal(result.openUpdateGetCalls, 1, "open dialog should still verify stored timeline on accountsUpdated");
    assert.equal(result.openUpdateListCalls, 1, "open dialog should still refresh saved list on accountsUpdated");

    assert.deepEqual(
      Array.from(result.pendingTimerCallsAfterDismiss),
      [],
      "dismissing before 300ms accountsUpdated timer fires must emit 0 IPC calls",
    );

    assert.equal(result.afterDismissState.dialogOpen, false);
    assert.equal(result.afterDismissState.resultChildren, 0, "dismissed() must clear #timeline-result DOM");
    assert.equal(result.afterDismissState.exportsHidden, true, "dismissed() must hide #timeline-exports");
    assert.equal(result.afterDismissState.exportConfirmChecked, false, "dismissed() must reset #timeline-export-confirm");
    assert.equal(result.afterDismissState.formHidden, false, "dismissed() must restore #timeline-form.hidden = false when idle");

    assert.deepEqual(
      Array.from(result.closedUpdateCalls),
      [],
      "mail:accountsUpdated while #timeline-dialog is closed must emit 0 timeline:* IPC calls",
    );
  } finally {
    dom.window.close();
  }
}

async function testComposeTranslationLifecycle() {
  const dom = createDom();
  try {
    const ctx = dom.getInternalVMContext();
    vm.runInContext(readUtf8Normalized("shared/translate-lang.js"), ctx);
    vm.runInContext(readUtf8Normalized("renderer/reply-selection.js"), ctx);
    vm.runInContext(readUtf8Normalized("renderer/motion.bundle.js"), ctx);

    // Instrument MutationObserver and document selectionchange listener before loading compose-translation.js
    vm.runInContext(`(() => {
      const NativeMO = window.MutationObserver;
      const stats = {
        moConstructed: 0,
        moObserveCalls: 0,
        moDisconnectCalls: 0,
        moActive: 0,
        moCallbackInvocations: 0,
        selAddCalls: 0,
        selRemoveCalls: 0,
        selActive: 0,
      };
      window.__p2w1bStats = stats;

      window.MutationObserver = class InstrumentedMutationObserver {
        constructor(cb) {
          stats.moConstructed++;
          this._observing = false;
          this._inner = new NativeMO((records, obs) => {
            stats.moCallbackInvocations++;
            cb(records, obs);
          });
        }
        observe(target, opts) {
          stats.moObserveCalls++;
          if (!this._observing) {
            this._observing = true;
            stats.moActive++;
          }
          return this._inner.observe(target, opts);
        }
        disconnect() {
          stats.moDisconnectCalls++;
          if (this._observing) {
            this._observing = false;
            stats.moActive--;
          }
          return this._inner.disconnect();
        }
        takeRecords() {
          return this._inner.takeRecords();
        }
      };

      const origAdd = document.addEventListener.bind(document);
      const origRemove = document.removeEventListener.bind(document);
      const activeSelFns = new Set();
      document.addEventListener = function (type, fn, opts) {
        if (type === "selectionchange" && typeof fn === "function" && !activeSelFns.has(fn)) {
          activeSelFns.add(fn);
          stats.selAddCalls++;
          stats.selActive = activeSelFns.size;
        }
        return origAdd(type, fn, opts);
      };
      document.removeEventListener = function (type, fn, opts) {
        if (type === "selectionchange" && typeof fn === "function" && activeSelFns.has(fn)) {
          activeSelFns.delete(fn);
          stats.selRemoveCalls++;
          stats.selActive = activeSelFns.size;
        }
        return origRemove(type, fn, opts);
      };
    })()`, ctx);

    vm.runInContext(readUtf8Normalized("renderer/compose-translation.js"), ctx);

    const result = await vm.runInContext(`(async () => {
      const wait = (ms = 20) => new Promise((r) => setTimeout(r, ms));
      const stats = window.__p2w1bStats;
      const editor = document.getElementById("compose-editor");
      editor.innerHTML = "<p>Hello world USD 120 payment due</p>";
      let activeOwner = "draft-1";
      const invokes = [];

      window.morrowComposeTranslation.mount({
        editor,
        owner: () => activeOwner,
        invoke: async (payload) => {
          invokes.push(payload);
          if (payload.action === "prepare") {
            return { ok: true, token: "tok-tr-" + invokes.length, label: "AI", destination: "Local", model: "test", locality: "local" };
          }
          return { ok: true };
        },
        sync: () => {},
        notify: () => {},
      });

      // Phase A: Before open() — 0 MutationObserver & 0 selectionchange listeners
      const afterMount = { ...stats };
      editor.firstChild.firstChild.nodeValue = "Edited before open USD 120";
      editor.setAttribute("data-test", "1");
      document.dispatchEvent(new Event("selectionchange"));
      await wait(30);
      const afterClosedEditsBeforeOpen = { ...stats };

      // Helper to select text inside editor
      function selectText(start, end) {
        editor.focus();
        const textNode = editor.firstChild.firstChild;
        const range = document.createRange();
        range.setStart(textNode, start);
        range.setEnd(textNode, end);
        const sel = document.getSelection();
        sel.removeAllRanges();
        sel.addRange(range);
      }

      // Phase B: Open translation dialog -> observer & selectionchange attach; edit invalidates review
      selectText(0, 18);
      const cap1 = window.morrowComposeTranslation.capture(1);
      const open1 = window.morrowComposeTranslation.open(1);
      await wait(30);
      const whileOpenBeforeEdit = {
        dialogOpen: document.getElementById("compose-translation").open,
        sendDisabled: document.getElementById("compose-translation-send").disabled,
        moActive: stats.moActive,
        selActive: stats.selActive,
      };

      // Mutate editor while open -> must fire MutationObserver and retire review to stale
      editor.firstChild.firstChild.nodeValue = "Mutated while dialog open";
      await wait(30);
      const whileOpenAfterEdit = {
        moCallbackInvocations: stats.moCallbackInvocations,
        sendDisabled: document.getElementById("compose-translation-send").disabled,
        replaceDisabled: document.getElementById("compose-translation-replace").disabled,
        statusText: document.getElementById("compose-translation-status").textContent,
      };

      // Close via Cancel button -> must detach observer & selectionchange
      document.getElementById("compose-translation-cancel").click();
      await wait(260);
      const afterClose1 = {
        dialogOpen: document.getElementById("compose-translation").open,
        moActive: stats.moActive,
        moDisconnectCalls: stats.moDisconnectCalls,
        selActive: stats.selActive,
        selRemoveCalls: stats.selRemoveCalls,
      };

      // Phase C: Mutate editor after close -> 0 additional MutationObserver callbacks
      const callbacksBeforeClosedEdit = stats.moCallbackInvocations;
      editor.firstChild.firstChild.nodeValue = "Mutated after close";
      const span = document.createElement("span");
      span.textContent = " extra";
      editor.firstChild.appendChild(span);
      document.dispatchEvent(new Event("selectionchange"));
      await wait(30);
      const callbacksAfterClosedEdit = stats.moCallbackInvocations;

      // Phase D: Reopen -> selectionchange invalidation still works; direct dialog.close() detaches cleanly
      editor.innerHTML = "<p>Second passage for selection change test</p>";
      selectText(0, 14);
      const cap2 = window.morrowComposeTranslation.capture(2);
      const open2 = window.morrowComposeTranslation.open(2);
      await wait(30);
      const afterReopen = {
        dialogOpen: document.getElementById("compose-translation").open,
        sendDisabled: document.getElementById("compose-translation-send").disabled,
        moActive: stats.moActive,
        selActive: stats.selActive,
      };
      selectText(7, 20);
      document.dispatchEvent(new Event("selectionchange"));
      await wait(20);
      const afterSelectionChange = {
        sendDisabled: document.getElementById("compose-translation-send").disabled,
        statusText: document.getElementById("compose-translation-status").textContent,
      };
      document.getElementById("compose-translation").close();
      await wait(30);
      const afterDirectClose = {
        dialogOpen: document.getElementById("compose-translation").open,
        moActive: stats.moActive,
        selActive: stats.selActive,
      };

      return {
        afterMount,
        afterClosedEditsBeforeOpen,
        cap1,
        open1,
        whileOpenBeforeEdit,
        whileOpenAfterEdit,
        afterClose1,
        callbacksBeforeClosedEdit,
        callbacksAfterClosedEdit,
        cap2,
        open2,
        afterReopen,
        afterSelectionChange,
        afterDirectClose,
      };
    })()`, ctx);

    assert.equal(result.afterMount.moActive, 0, "mount() must not start MutationObserver while closed");
    assert.equal(result.afterMount.moObserveCalls, 0, "mount() must not call observe() while closed");
    assert.equal(result.afterMount.selActive, 0, "mount() must not attach selectionchange while closed");
    assert.equal(result.afterClosedEditsBeforeOpen.moCallbackInvocations, 0, "closed editor edits before open() must invoke 0 MutationObserver callbacks");

    assert.equal(result.cap1, true);
    assert.equal(result.open1, true);
    assert.equal(result.whileOpenBeforeEdit.dialogOpen, true);
    assert.equal(result.whileOpenBeforeEdit.sendDisabled, false);
    assert.equal(result.whileOpenBeforeEdit.moActive, 1, "open() must attach 1 active MutationObserver");
    assert.equal(result.whileOpenBeforeEdit.selActive, 1, "open() must attach 1 active selectionchange listener");

    assert.ok(result.whileOpenAfterEdit.moCallbackInvocations >= 1, "editing #compose-editor while open must trigger MutationObserver invalidation");
    assert.equal(result.whileOpenAfterEdit.sendDisabled, true, "editing #compose-editor while open must disable Send");
    assert.equal(result.whileOpenAfterEdit.replaceDisabled, true, "editing #compose-editor while open must disable Replace");
    assert.match(result.whileOpenAfterEdit.statusText, /draft or selection changed/i);

    assert.equal(result.afterClose1.dialogOpen, false);
    assert.equal(result.afterClose1.moActive, 0, "close() must disconnect MutationObserver");
    assert.ok(result.afterClose1.moDisconnectCalls >= 1);
    assert.equal(result.afterClose1.selActive, 0, "close() must remove selectionchange listener");
    assert.ok(result.afterClose1.selRemoveCalls >= 1);

    assert.equal(
      result.callbacksAfterClosedEdit,
      result.callbacksBeforeClosedEdit,
      "editing #compose-editor after close() must invoke 0 MutationObserver callbacks",
    );

    assert.equal(result.cap2, true);
    assert.equal(result.open2, true);
    assert.equal(result.afterReopen.dialogOpen, true);
    assert.equal(result.afterReopen.sendDisabled, false);
    assert.equal(result.afterReopen.moActive, 1);
    assert.equal(result.afterReopen.selActive, 1);

    assert.equal(result.afterSelectionChange.sendDisabled, true, "selectionchange while open must still invalidate review");
    assert.match(result.afterSelectionChange.statusText, /draft or selection changed/i);

    assert.equal(result.afterDirectClose.dialogOpen, false);
    assert.equal(result.afterDirectClose.moActive, 0, "direct dialog.close() must also detach MutationObserver");
    assert.equal(result.afterDirectClose.selActive, 0, "direct dialog.close() must also detach selectionchange listener");
  } finally {
    dom.window.close();
  }
}

async function main() {
  checkStaticContracts();
  await testTimelineClosedLifecycle();
  await testComposeTranslationLifecycle();
  console.log("p2-w1b-timeline-and-compose-lifecycle-ok");
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
