#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.join(__dirname, "..");
const read = (rel) => fs.readFileSync(path.join(root, rel), "utf8");

const appJs = read("renderer/app.js");
const indexHtml = read("renderer/index.html");
const timelineJs = read("renderer/timeline.js");
const pdfPreviewJs = read("renderer/pdf-preview.js");
const pdfPreviewBundle = read("renderer/pdf-preview.bundle.js");
const cancelClient = require(path.join(root, "renderer/ipc-cancel-client.js"));

function extractFunction(src, name) {
  const re = new RegExp(`(?:async\\s+)?function\\s+${name}\\s*\\(`);
  const m = re.exec(src);
  assert.ok(m, `Missing function ${name}`);
  let paren = 0;
  let pos = src.indexOf("(", m.index);
  for (; pos < src.length; pos += 1) {
    if (src[pos] === "(") paren += 1;
    else if (src[pos] === ")") {
      paren -= 1;
      if (paren === 0) break;
    }
  }
  let idx = src.indexOf("{", pos);
  let depth = 0;
  for (let i = idx; i < src.length; i += 1) {
    const ch = src[i];
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return src.slice(m.index, i + 1);
    }
  }
  throw new Error(`Unclosed function ${name}`);
}

async function run() {
  // -------------------------------------------------------------------------
  // 1. CJK IME Escape guard (isComposing || keyCode === 229)
  // -------------------------------------------------------------------------
  {
    const ctx = vm.createContext({
      Date,
      document: { querySelector: () => null, getElementById: () => null },
      undoPopoverOpen: () => false,
      openPopoverMenu: () => false,
      statusExpanded: true,
      collapseStatus: () => {},
    });
    vm.runInContext(
      [
        extractFunction(appJs, "isImeComposing"),
        "let lastImeEscapeAt = 0;",
        extractFunction(appJs, "noteImeEscape"),
        extractFunction(appJs, "wasRecentImeEscape"),
        extractFunction(appJs, "statusDismissKey"),
      ].join("\n"),
      ctx,
    );
    assert.equal(ctx.isImeComposing({ isComposing: true, keyCode: 27 }), true);
    assert.equal(ctx.isImeComposing({ isComposing: false, keyCode: 229 }), true);
    assert.equal(ctx.isImeComposing({ isComposing: false, keyCode: 27 }), false);
    assert.equal(ctx.statusDismissKey({ key: "Escape", isComposing: true, keyCode: 27 }), false);
    assert.equal(ctx.statusDismissKey({ key: "Escape", isComposing: false, keyCode: 229 }), false);
    assert.equal(ctx.statusDismissKey({ key: "Escape", isComposing: false, keyCode: 27 }), true);
    assert.equal(ctx.noteImeEscape({ key: "Escape", isComposing: true, keyCode: 229 }), true);
    assert.equal(ctx.wasRecentImeEscape(), true);
    assert.equal(ctx.noteImeEscape({ key: "Process", code: "Escape", isComposing: false, keyCode: 229 }), true);
    assert.equal(ctx.wasRecentImeEscape(), true);
    assert.match(timelineJs, /\(event\.key === "Escape" \|\| event\.code === "Escape"\) && \(event\.isComposing \|\| event\.keyCode === 229\)/);
    assert.ok(
      appJs.indexOf('if (wasRecentImeEscape()) {\n        event.preventDefault();\n        return;\n      }\n      if (dialog.id === "compose-link"') > 0,
      "dialog cancel listener must guard wasRecentImeEscape before sub-dialog early return",
    );

    for (const rel of [
      "renderer/agent-workspace.js",
      "renderer/compact-mail.js",
      "renderer/compose-translation.js",
      "renderer/receipt-pdf-preview.js",
      "renderer/reader-find.js",
      "renderer/reader-navigation.js",
      "renderer/pdf-preview.js",
      "renderer/timeline.js",
    ]) {
      const code = read(rel);
      assert.match(code, /keyCode\s*(?:===|!==)\s*229/, `${rel} must guard IME keyCode 229 on Escape`);
      assert.match(code, /isComposing/, `${rel} must guard IME isComposing on Escape`);
    }
  }

  // -------------------------------------------------------------------------
  // 2. Compose close confirm 3 buttons + timed/blur autosave
  // -------------------------------------------------------------------------
  {
    assert.match(indexHtml, /<button[^>]*class="primary"[^>]*id="draft-close-save"[^>]*>Save draft and close<\/button>/);
    assert.match(indexHtml, /id="draft-close-discard"[^>]*>Discard<\/button>/);
    assert.match(indexHtml, /id="draft-close-keep"[^>]*>Cancel<\/button>/);

    const nodes = new Map();
    const makeNode = (id, extra = {}) => {
      const node = {
        id,
        open: false,
        hidden: false,
        disabled: false,
        value: "",
        dataset: {},
        focused: false,
        focus() { this.focused = true; },
        close() { this.open = false; },
        ...extra,
      };
      nodes.set(id, node);
      return node;
    };
    const composeDialog = makeNode("compose", { open: true });
    const closeReview = makeNode("compose-close-review");
    const saveBtn = makeNode("draft-close-save");
    const discardBtn = makeNode("draft-close-discard");
    const keepBtn = makeNode("draft-close-keep");
    makeNode("compose-preview");
    makeNode("compose-template-picker");
    const toInput = makeNode("compose-to", { value: "alice@example.com" });
    makeNode("compose-cc");
    makeNode("compose-bcc");
    const subjInput = makeNode("compose-subject", { value: "Quarterly review" });
    const bodyInput = makeNode("compose-body", { value: "Draft body text" });

    let saveCalls = [];
    let saveShouldFail = false;
    let saveUpdatesBaseline = true;
    let statusCalls = [];
    let snapshotVal = "dirty-1";
    const timers = [];

    const state = {
      composeQueued: false,
      composePending: false,
      composeInitializing: false,
      composePartialReceipt: false,
      botDraftReview: false,
      composeBaseline: "clean-0",
      composeSession: 1,
      composeAttachments: [],
      composePdfBytes: new Map(),
      draftWrite: null,
    };

    const ctx = vm.createContext({
      Date,
      setTimeout: (fn, ms) => {
        const handle = { fn, ms, cleared: false, unref() {} };
        timers.push(handle);
        return handle;
      },
      clearTimeout: (handle) => { if (handle) handle.cleared = true; },
      $: (id) => nodes.get(id) || null,
      state,
      signatureGen: 0,
      composeCalendarPicker: null,
      window: {},
      flushComposeEditorPending() {},
      cancelComposeEditorPending() {},
      clearRecipientSuggestCache() {},
      closeComposeReplyScopePreview() {},
      resetComposeDrop() {},
      composeFilesPending: () => false,
      composeAccount: () => ({ id: "acct-1", email: "me@example.com" }),
      isLive: (acct) => !!(acct && acct.id),
      composeSnapshot: () => snapshotVal,
      openDialog: (id) => { const d = nodes.get(id); if (d) d.open = true; },
      closeDialog: async (id) => { const d = nodes.get(id); if (d) d.open = false; },
      wasRecentImeEscape: () => false,
      setComposeStatus: (msg, err) => statusCalls.push({ msg, err }),
      saveDraft: async (opts) => {
        saveCalls.push(opts || {});
        if (saveShouldFail) throw new Error("Network error");
        if (saveUpdatesBaseline) state.composeBaseline = snapshotVal;
      },
    });

    vm.runInContext(
      [
        "const COMPOSE_AUTOSAVE_IDLE_MS = 15000;",
        "let composeAutosaveTimer = null;",
        "let composeAutosaveInFlight = false;",
        extractFunction(appJs, "clearComposeAutosaveTimer"),
        extractFunction(appJs, "composeHasMeaningfulContent"),
        extractFunction(appJs, "canAutosaveCompose"),
        extractFunction(appJs, "scheduleComposeAutosave"),
        extractFunction(appJs, "runComposeAutosave"),
        extractFunction(appJs, "requestComposeClose"),
      ].join("\n"),
      ctx,
    );

    // 2a. Save draft and close (primary button) succeeds -> saves & closes
    const pSave = ctx.requestComposeClose();
    await new Promise((r) => setTimeout(r, 0));
    assert.equal(closeReview.open, true);
    assert.equal(saveBtn.focused, true, "Save draft and close must be primary focused action");
    saveBtn.onclick();
    assert.equal(await pSave, true);
    assert.equal(saveCalls.length, 1);
    assert.equal(composeDialog.open, false);

    // 2b. Save draft and close fails (e.g. conflict/error) -> stays open
    composeDialog.open = true;
    state.composeBaseline = "clean-0";
    snapshotVal = "dirty-2";
    saveUpdatesBaseline = false;
    const pConflict = ctx.requestComposeClose();
    await new Promise((r) => setTimeout(r, 0));
    saveBtn.onclick();
    assert.equal(await pConflict, false, "Compose must stay open if save did not clear dirty state");
    assert.equal(composeDialog.open, true);
    saveUpdatesBaseline = true;

    // 2c. Cancel keeps compose open without saving
    const saveCountBeforeCancel = saveCalls.length;
    const pCancel = ctx.requestComposeClose();
    await new Promise((r) => setTimeout(r, 0));
    keepBtn.onclick();
    assert.equal(await pCancel, false);
    assert.equal(saveCalls.length, saveCountBeforeCancel);
    assert.equal(composeDialog.open, true);

    // 2d. Discard closes without saving
    const pDiscard = ctx.requestComposeClose();
    await new Promise((r) => setTimeout(r, 0));
    discardBtn.onclick();
    assert.equal(await pDiscard, true);
    assert.equal(saveCalls.length, saveCountBeforeCancel);
    assert.equal(composeDialog.open, false);

    // 2e. Timed + blur autosave
    composeDialog.open = true;
    state.composeBaseline = "clean-0";
    snapshotVal = "dirty-autosave";
    ctx.scheduleComposeAutosave();
    assert.equal(timers.length, 1);
    assert.equal(timers[0].ms, 15000);
    await ctx.runComposeAutosave("blur");
    assert.equal(timers[0].cleared, true, "blur autosave clears pending timer");
    assert.equal(saveCalls.at(-1).autosave, true);
    assert.equal(saveCalls.at(-1).reason, "blur");
    assert.equal(state.composeBaseline, "dirty-autosave");

    // 2f. Blank compose does not autosave
    toInput.value = "";
    subjInput.value = "";
    bodyInput.value = "";
    snapshotVal = "dirty-blank";
    const beforeBlank = saveCalls.length;
    assert.equal(await ctx.runComposeAutosave("timer"), false);
    assert.equal(saveCalls.length, beforeBlank);
  }

  // -------------------------------------------------------------------------
  // 3. Remove account cleans all 5 localStorage keys + try/catch guards
  // -------------------------------------------------------------------------
  {
    const store = new Map([
      ["morrow.favoriteFolders.v1", JSON.stringify([
        { accountId: "acct-removed", folderId: "INBOX" },
        { accountId: "acct-keep", folderId: "Archive" },
      ])],
      ["morrow.folderListSorts.v1", JSON.stringify([
        { accountId: "acct-removed", folderId: "INBOX", sortBy: "date", sortDirection: "desc" },
        { accountId: "acct-keep", folderId: "INBOX", sortBy: "from", sortDirection: "asc" },
      ])],
      ["morrow.calendarChecks", JSON.stringify({
        "acct-removed": ["cal-1", "cal-2"],
        "acct-keep": ["cal-3"],
      })],
      ["morrow.saved-searches.v1", JSON.stringify([
        { id: "s1", name: "Old", accountId: "acct-removed", folderId: "INBOX", query: "invoice", dateFrom: "", dateThrough: "", toMeOnly: false },
        { id: "s2", name: "Keep", accountId: "acct-keep", folderId: "INBOX", query: "receipt", dateFrom: "", dateThrough: "", toMeOnly: false },
      ])],
      ['morrow.recentMove:["acct-removed","imap"]', JSON.stringify(["Archive"])],
      ['morrow.recentMove:["acct-removed","outlook"]', JSON.stringify(["Projects"])],
      ['morrow.recentMove:["acct-keep","imap"]', JSON.stringify(["Receipts"])],
    ]);

    const fakeStorage = {
      get length() { return store.size; },
      key(i) { return [...store.keys()][i] ?? null; },
      getItem(k) { return store.has(k) ? store.get(k) : null; },
      setItem(k, v) { store.set(k, String(v)); },
      removeItem(k) { store.delete(k); },
    };

    const ctx = vm.createContext({
      localStorage: fakeStorage,
      window: {},
      savedSearches: [],
      normalizeFolderListSorts: (list) => (Array.isArray(list) ? list : []),
    });
    vm.runInContext(read("renderer/mail-triage.js"), ctx);
    vm.runInContext(read("renderer/mail-retrieval.js"), ctx);
    vm.runInContext(
      [
        extractFunction(appJs, "readFolderListSorts"),
        extractFunction(appJs, "writeFolderListSorts"),
        extractFunction(appJs, "readCalendarCheckStore"),
        extractFunction(appJs, "purgeRemovedAccountLocalStorage"),
      ].join("\n"),
      ctx,
    );

    ctx.purgeRemovedAccountLocalStorage("acct-removed");

    assert.deepEqual(JSON.parse(store.get("morrow.favoriteFolders.v1")), [{ accountId: "acct-keep", folderId: "Archive" }]);
    assert.deepEqual(JSON.parse(store.get("morrow.folderListSorts.v1")), [{ accountId: "acct-keep", folderId: "INBOX", sortBy: "from", sortDirection: "asc" }]);
    assert.deepEqual(JSON.parse(store.get("morrow.calendarChecks")), { "acct-keep": ["cal-3"] });
    const remainingSaved = JSON.parse(store.get("morrow.saved-searches.v1"));
    assert.equal(remainingSaved.length, 1);
    assert.equal(remainingSaved[0].accountId, "acct-keep");
    assert.equal(store.has('morrow.recentMove:["acct-removed","imap"]'), false);
    assert.equal(store.has('morrow.recentMove:["acct-removed","outlook"]'), false);
    assert.equal(store.has('morrow.recentMove:["acct-keep","imap"]'), true);

    // Verify try/catch resilience when localStorage.setItem throws (QuotaExceededError)
    const throwingCtx = vm.createContext({
      localStorage: {
        getItem: () => null,
        setItem: () => { throw new Error("QuotaExceededError"); },
        removeItem: () => { throw new Error("SecurityError"); },
        length: 0,
        key: () => null,
      },
      window: {},
    });
    vm.runInContext(read("renderer/mail-triage.js"), throwingCtx);
    vm.runInContext(read("renderer/mail-retrieval.js"), throwingCtx);
    assert.doesNotThrow(() => vm.runInContext("mailTriage.setKeepInboxUnread(true)", throwingCtx));
    assert.doesNotThrow(() => throwingCtx.window.morrowMailRetrieval.write([]));
  }

  // -------------------------------------------------------------------------
  // 4. PDF.js per-page throttling & offline CSP compliance
  // -------------------------------------------------------------------------
  {
    assert.doesNotMatch(pdfPreviewJs, /https?:\/\/|cdn\.|unpkg\.|jsdelivr/i, "pdf-preview.js must not reference external CDNs");
    assert.match(pdfPreviewJs, /function yieldToMainThread\(/);
    assert.match(pdfPreviewJs, /if \(paintsCompleted > 0\) await yieldToMainThread\(\);/);
    assert.match(pdfPreviewJs, /if \(settled \|\| entry\.dropped \|\| !entry\.visible/);
    assert.match(pdfPreviewJs, /if \(paintInFlight\) await paintChain;/);
    assert.ok(pdfPreviewBundle.includes("morrowPdf"), "pdf-preview.bundle.js must export morrowPdf");
    assert.ok(pdfPreviewBundle.includes("setTimeout"), "pdf-preview.bundle.js must include throttling yields");
  }

  // -------------------------------------------------------------------------
  // 5. Features search bar + View incomplete message layout & keepUnread
  // -------------------------------------------------------------------------
  {
    assert.match(indexHtml, /id="features-search"/);
    assert.match(indexHtml, /id="features-search-clear"/);
    assert.match(indexHtml, /id="features-search-status"/);

    const featCtx = vm.createContext({});
    vm.runInContext(extractFunction(appJs, "filterFeatureCatalog"), featCtx);
    const sample = [
      { id: "pdf", title: "PDF Preview", blurb: "Rotate and search PDF pages", category: "Reading" },
      { id: "cal", title: "Calendar", blurb: "Manage Google and Outlook events", category: "Calendar" },
    ];
    assert.equal(featCtx.filterFeatureCatalog(sample, "pdf rotate").length, 1);
    assert.equal(featCtx.filterFeatureCatalog(sample, "reading").length, 1);
    assert.equal(featCtx.filterFeatureCatalog(sample, "nonexistent").length, 0);
    assert.equal(featCtx.filterFeatureCatalog(sample, "   ").length, 2);

    const opened = [];
    let layoutMode = "right";
    const state = { view: "mail", accounts: [{ id: "acct-1" }] };
    const incCtx = vm.createContext({
      state,
      bodySyncOpening: false,
      effectiveMailViewLayout: () => layoutMode,
      showMail: () => { state.view = "mail"; },
      openSenderReader: async (row, keepUnread) => { opened.push({ via: "window", row, keepUnread }); },
      openMessage: async (id, focus, full, keepUnread, nav) => { opened.push({ via: "pane", id, focus, full, keepUnread, nav }); },
      call: async () => ({ accountId: "acct-1", messageId: "msg-99" }),
      showStatus: () => {},
    });
    vm.runInContext(
      [
        extractFunction(appJs, "openAccountMessageFromSurface"),
        extractFunction(appJs, "openIncompleteBody"),
      ].join("\n"),
      incCtx,
    );

    layoutMode = "right";
    await incCtx.openIncompleteBody("acct-1");
    assert.deepEqual(JSON.parse(JSON.stringify(opened[0])), {
      via: "pane",
      id: "msg-99",
      focus: true,
      full: false,
      keepUnread: true,
      nav: { source: { id: "msg-99", accountId: "acct-1" }, history: false },
    });

    layoutMode = "window";
    await incCtx.openIncompleteBody("acct-1");
    assert.deepEqual(JSON.parse(JSON.stringify(opened[1])), {
      via: "window",
      row: { id: "msg-99", accountId: "acct-1" },
      keepUnread: true,
    });

    // Empty accountId in window layout: resolves from listedMessage when available, else falls back to split-pane with history: false
    const listedMap = new Map([["msg-listed", { id: "msg-listed", accountId: "acct-listed" }]]);
    incCtx.listedMessage = (id) => listedMap.get(id) || null;
    await incCtx.openAccountMessageFromSurface({ accountId: "", messageId: "msg-listed", keepUnread: false });
    assert.deepEqual(JSON.parse(JSON.stringify(opened[2])), {
      via: "window",
      row: { id: "msg-listed", accountId: "acct-listed" },
      keepUnread: false,
    });
    await incCtx.openAccountMessageFromSurface({ accountId: "", messageId: "msg-unlisted", keepUnread: false });
    assert.deepEqual(JSON.parse(JSON.stringify(opened[3])), {
      via: "pane",
      id: "msg-unlisted",
      focus: true,
      full: false,
      keepUnread: false,
      nav: { source: { id: "msg-unlisted" }, history: false },
    });
    assert.match(extractFunction(appJs, "followButton"), /peekMessage\(source\.messageId \|\| "", false, source\.accountId \|\| ""\)/);
  }

  // -------------------------------------------------------------------------
  // 6. Agent Open in Mail / Reply cross-account accountId & Separate window
  // -------------------------------------------------------------------------
  {
    const calls = [];
    const opened = [];
    let layoutMode = "window";
    const state = {
      view: "agent",
      accounts: [
        { id: "acct-a", email: "a@example.com" },
        { id: "acct-b", email: "b@example.com" },
      ],
    };
    const ctx = vm.createContext({
      state,
      peekEmail: { id: "INBOX:42", accountId: "acct-b" },
      effectiveMailViewLayout: () => layoutMode,
      closeDialog: async () => {},
      showMail: () => { state.view = "mail"; },
      openSenderReader: async (row, keepUnread) => { opened.push({ via: "window", row, keepUnread }); },
      openMessage: async (id, focus, full, keepUnread, nav) => { opened.push({ via: "pane", id, focus, full, keepUnread, nav }); },
      agentMessageContext: (item) => ({ messageId: item.messageId, accountId: item.accountId }),
      call: async (ch, payload) => {
        calls.push({ ch, payload });
        return { email: { id: payload.emailId, accountId: payload.accountId, subject: "Re: test" } };
      },
      composeSeed: (email, kind, self) => ({ email, kind, self }),
      presentCompose: async (seed) => { opened.push({ via: "compose", seed }); },
    });
    vm.runInContext(
      [
        extractFunction(appJs, "openAccountMessageFromSurface"),
        extractFunction(appJs, "openPeekInMail"),
        extractFunction(appJs, "openReplyCompose"),
        extractFunction(appJs, "replyToAgentItem"),
      ].join("\n"),
      ctx,
    );

    await ctx.openPeekInMail();
    assert.deepEqual(JSON.parse(JSON.stringify(opened[0])), { via: "window", row: { id: "INBOX:42", accountId: "acct-b" }, keepUnread: false });

    layoutMode = "right";
    await ctx.openPeekInMail();
    assert.equal(state.view, "mail");
    assert.deepEqual(JSON.parse(JSON.stringify(opened[1].nav)), { source: { id: "INBOX:42", accountId: "acct-b" }, history: false });

    await ctx.openReplyCompose("INBOX:42", "acct-b");
    assert.equal(calls[0].ch, "mail:openEmail");
    assert.equal(calls[0].payload.accountId, "acct-b");

    await ctx.replyToAgentItem({ messageId: "INBOX:42", accountId: "acct-a" }, "all");
    assert.equal(calls[1].ch, "mail:openEmail");
    assert.equal(calls[1].payload.accountId, "acct-a");
    assert.equal(opened.at(-1).seed.kind, "all");
  }

  // -------------------------------------------------------------------------
  // 7. Startup enables P2-W4 18 heavy cancel tokens
  // -------------------------------------------------------------------------
  {
    assert.equal(cancelClient.EXTENDED_SURFACE_CHANNELS.size, 18, "Must have exactly 18 extended heavy cancel channels");
    for (const ghost of ["mail:list", "mail:listAllInbox", "mail:threadMessages", "mail:conversationFiles"]) {
      assert.equal(cancelClient.ALLOWLISTED_CHANNELS.has(ghost), false, `Obsolete ghost channel ${ghost} must be removed`);
    }

    const freshClient = cancelClient.createCancelClient();
    const invoked = [];
    const ctx = vm.createContext({
      api: {
        invoke: async (ch, payload) => {
          invoked.push({ ch, payload });
          return { success: true, data: { ok: true } };
        },
      },
      window: { morrowCancelClient: freshClient },
    });
    vm.runInContext(
      [
        extractFunction(appJs, "envelopeError"),
        extractFunction(appJs, "enableHostCancelIngressStrip"),
        extractFunction(appJs, "call"),
      ].join("\n"),
      ctx,
    );

    assert.equal(freshClient.isHostIngressStripSupported(), false, "Fresh client defaults to false");
    assert.equal(ctx.enableHostCancelIngressStrip(), true);
    assert.equal(freshClient.isHostIngressStripSupported(), true);

    for (const ch of cancelClient.EXTENDED_SURFACE_CHANNELS) {
      const surface = freshClient.surfaceForChannel(ch);
      assert.ok(surface, `Channel ${ch} must map to a CancelSurface`);
      await ctx.call(ch, { sample: 1 });
      const last = invoked.at(-1);
      assert.equal(last.ch, ch);
      assert.equal(last.payload.cancel?.surface, surface, `${ch} must attach cancel token with surface ${surface}`);
      assert.ok(last.payload.cancel?.epoch >= 1);
      assert.ok(last.payload.cancel?.requestId);
    }

    for (const fnName of ["boot", "bootComposeWindow", "bootReaderWindow", "bootTranslateWindow"]) {
      assert.ok(
        extractFunction(appJs, fnName).includes("enableHostCancelIngressStrip()"),
        `${fnName} must enable host cancel ingress strip at startup`,
      );
    }
    assert.match(timelineJs, /cancelClient\.begin\("timeline", \{ keepEpoch: true \}\)/);
    assert.match(timelineJs, /cancelClient\.withCancel\("timeline", channel, payload, token\)/);
    assert.match(timelineJs, /morrowCancelClient\?\.bump\?\.\("timeline"\)/);
    assert.match(extractFunction(appJs, "invokeComposePreviewAttachmentPromise"), /begin\("ai_translate", \{ keepEpoch: true \}\)/);
    assert.match(appJs, /window\.morrowComposeTranslation\?\.mount\(\{[\s\S]*?begin\("ai_translate", \{ keepEpoch: true \}\)/);

    // Concurrent keepEpoch: true calls share the same epoch without cancelling each other
    const t1 = freshClient.begin("timeline", { keepEpoch: true });
    const t2 = freshClient.begin("timeline", { keepEpoch: true });
    assert.equal(t1.epoch, t2.epoch);
    assert.equal(t1.isCurrent(), true);
    assert.equal(t2.isCurrent(), true);
  }

  console.log("wave-d-c2-frontend-ux-ok: all 7 Wave D + C-2 frontend UX & cancel-token checks verified");
}

run().catch((err) => {
  console.error(err);
  process.exit(1);
});
