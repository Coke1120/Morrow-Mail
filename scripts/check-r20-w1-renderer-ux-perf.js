// Regression checks for R20-W1 Renderer UX & Perf fixes (offline JSDOM + live Headless Chrome --cdp):
// 1. [P1] Compose AI Draft Write preserves rich-text DOM on local block, IPC start failure, or 0-chunk cancel.
// 2. [P1] Manual non-empty signature selection sets signatureFollowsFrom=false and survives From alias / mailbox switch (keeping #1317 rich-text preservation).
// 3. [P2] Async MBOX/EML import disables #mbox-close during starting, forwards mail:mboxCancel on cancelAfterStart, and restores #mbox-close on finish/fail.
// 4. [P2 Perf] shared/display-format.js caches Intl.DateTimeFormat & localTimeZone (keyed by locale/TZ/options), and renderReader fast-patches metadata changes without replaceChildren/re-sanitizing.
//
// Run offline JSDOM checks: node scripts/check-r20-w1-renderer-ux-perf.js
// Run live Headless Chrome CDP checks: node scripts/check-r20-w1-renderer-ux-perf.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { launchCdpBrowser, waitForDevToolsUrl } = require("./lib/test-chromium");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const displayFormat = require("../shared/display-format");

const root = path.resolve(__dirname, "..");
const indexHtml = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
const displayFormatSource = fs.readFileSync(path.join(root, "shared/display-format.js"), "utf8");
const sanitizerSource = fs.readFileSync(path.join(root, "renderer/mail-html-sanitizer.js"), "utf8");
const composePolicySource = fs.readFileSync(path.join(root, "shared/compose-policy.js"), "utf8");

function tick(ms = 0) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function setupRendererFixture() {
  const dom = new JSDOM(indexHtml, {
    url: "http://127.0.0.1/renderer/index.html",
    runScripts: "outside-only",
  });
  const { window } = dom;
  const { document } = window;
  window.TextEncoder = TextEncoder;
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = function () {
      this.open = true;
      this.setAttribute("open", "");
    };
    dialog.close = function () {
      if (!this.open) return;
      this.open = false;
      this.removeAttribute("open");
      this.dispatchEvent(new window.Event("close"));
    };
  }
  window.morrow = {
    invoke() { throw new Error("Real IPC forbidden"); },
    on() { return () => {}; },
  };
  const ui = renderer({ window, document });
  vm.runInContext(displayFormatSource, ui.context);
  vm.runInContext(sanitizerSource, ui.context);
  vm.runInContext(composePolicySource, ui.context);
  ui.run(`
    globalThis.morrowDisplayFormat = window.morrowDisplayFormat;
    globalThis.morrowMailSanitizer = window.morrowMailSanitizer;
    globalThis.morrowComposePolicy = window.morrowComposePolicy;
  `);
  return { dom, window, document, ui, close: () => dom.window.close() };
}

async function testAiDraftPreservesRichText() {
  const f = setupRendererFixture();
  try {
    await f.ui.run(`(async () => {
      globalThis.__aiCalls = [];
      let failStart = false;
      call = async (ch, payload) => {
        globalThis.__aiCalls.push({ ch, payload });
        if (ch === "aiDraftWrite:start" && failStart) throw new Error("Simulated AI start failure");
        return { ok: true };
      };
      state.accounts = [{ id: "a1", platform: "imap", email: "me@example.test", folders: { primary: [], more: [] } }];
      state.accountId = "a1";
      state.composeMeta = { accountId: "a1", fromAddress: "me@example.test", fromDisplayName: "Me" };
      state.composeQueued = false;
      state.composePending = false;
      state.composeInitializing = false;
      state.signatureText = "";
      state.signatureHtml = "";
      state.composeQuote = null;
      state.draftWrite = null;
      $("compose").showModal();

      const richHtml = '<p><strong>Bold</strong> and <a href="https://example.test">Link</a></p><table><tbody><tr><td>Cell 1</td></tr></tbody></table>';
      writeComposeBody("Bold and Link\\nCell 1", richHtml);
      const beforeHtml = $("compose-editor").innerHTML;
      if (!$("compose-editor").querySelector("strong") || !$("compose-editor").querySelector("a") || !$("compose-editor").querySelector("table")) {
        throw new Error("Setup failed: rich-text nodes missing");
      }

      // 1a. Local block (custom mode with empty prompt)
      $("ai-mode").value = "custom";
      $("ai-prompt").value = "";
      await startDraftWrite();
      if ($("ai-write-error").hidden || !$("ai-write-error").textContent) {
        throw new Error("Expected local block error message");
      }
      if ($("compose-editor").innerHTML !== beforeHtml) {
        throw new Error("Local draftBlockReason clobbered rich-text DOM");
      }

      // 1b. IPC aiDraftWrite:start failure
      failStart = true;
      $("ai-prompt").value = "Make it concise";
      await startDraftWrite();
      if ($("ai-write-error").hidden || !$("ai-write-error").textContent.includes("Simulated AI start failure")) {
        throw new Error("Expected IPC failure error message");
      }
      if ($("compose-editor").innerHTML !== beforeHtml) {
        throw new Error("aiDraftWrite:start failure clobbered rich-text DOM");
      }

      // 1c. 0-chunk cancel while pending
      failStart = false;
      await startDraftWrite();
      if (!state.draftWrite?.pending) throw new Error("Expected pending draft write");
      if ($("compose-editor").innerHTML !== beforeHtml) {
        throw new Error("Pending startDraftWrite clobbered rich-text DOM before any chunk");
      }
      await cancelDraftWrite();
      if (state.draftWrite.pending) throw new Error("Cancel should clear pending");
      if ($("compose-editor").innerHTML !== beforeHtml) {
        throw new Error("0-chunk cancel clobbered rich-text DOM");
      }
      if (!globalThis.__aiCalls.some((c) => c.ch === "aiDraftWrite:cancel")) {
        throw new Error("Expected aiDraftWrite:cancel call");
      }

      // 1d. Non-empty chunk writes generated text cleanly
      await startDraftWrite();
      onDraftEvent({ reqId: state.draftWrite.reqId, type: "chunk", data: "Fresh AI draft" });
      onDraftEvent({ reqId: state.draftWrite.reqId, type: "done" });
      if ($("compose-body").value !== "Fresh AI draft") {
        throw new Error("Expected streamed AI draft in compose-body, got: " + $("compose-body").value);
      }
      if (!$("compose-editor").textContent.includes("Fresh AI draft")) {
        throw new Error("Expected streamed AI draft in compose-editor");
      }
    })()`);
  } finally {
    f.close();
  }
}

async function testManualSignatureNotOverwritten() {
  const f = setupRendererFixture();
  try {
    await f.ui.run(`(async () => {
      const sigA = { id: "sig-a", name: "Alpha", html: "<p><b>Alpha Team</b></p>", text: "Alpha Team", isDefault: true, domains: ["alpha.example"] };
      const sigB = { id: "sig-b", name: "Beta", html: "<p><i>Beta Team</i></p>", text: "Beta Team", isDefault: false, domains: ["beta.example"] };
      const sigManual = { id: "sig-manual", name: "Manual", html: "<p><u>Manual Pick</u></p>", text: "Manual Pick", isDefault: false, domains: [] };
      const sigOther = { id: "sig-other", name: "OtherAcct", html: "<p>Other Account Sig</p>", text: "Other Account Sig", isDefault: true, domains: ["other.example"] };

      state.accounts = [
        { id: "acc-1", platform: "imap", email: "me@alpha.example", bodyEpoch: 1, folders: { primary: [], more: [] } },
        { id: "acc-2", platform: "imap", email: "me@other.example", bodyEpoch: 1, folders: { primary: [], more: [] } },
      ];
      state.accountId = "acc-1";
      state.composeSession = 1;
      state.composeQueued = false;
      state.composePending = false;
      state.composeInitializing = false;
      state.composeQuote = null;
      state.draftWrite = null;
      state.composeMeta = { accountId: "acc-1", fromAddress: "me@alpha.example", fromDisplayName: "Me" };
      state.composeIdentity = {
        accountId: "acc-1",
        accountEpoch: 1,
        kind: "new",
        policyDomain: "alpha.example",
        domain: "alpha.example",
        signatureFollowsFrom: true,
        settings: {},
        seeds: { cc: { base: [], applied: [], locked: false }, bcc: { base: [], applied: [], locked: false } },
        sendAs: [
          { email: "me@alpha.example", displayName: "Me Alpha", accountId: "acc-1" },
          { email: "sales@beta.example", displayName: "Me Beta", accountId: "acc-1" },
        ],
      };
      call = async (ch, payload) => {
        if (ch === "mail:listSignatures") {
          if (payload?.accountId === "acc-2") {
            return {
              signatures: [sigOther],
              defaultSignaturePerAccount: { "acc-2": "sig-other" },
              signatureByDomainPerAccount: { "acc-2": { "other.example": "sig-other" } },
            };
          }
          return {
            signatures: [sigA, sigB, sigManual],
            defaultSignaturePerAccount: { "acc-1": "sig-a" },
            signatureByDomainPerAccount: { "acc-1": { "alpha.example": "sig-a", "beta.example": "sig-b" } },
          };
        }
        if (ch === "mail:getComposeContext") {
          return {
            sendAs: [{ email: "me@other.example", displayName: "Me Other", accountId: "acc-2" }],
            settings: {},
            domain: "other.example",
            policyDomain: "other.example",
          };
        }
        return { ok: true };
      };
      $("compose").showModal();
      paintComposeFromPicker(state.composeIdentity);
      $("compose-from").value = "me@alpha.example";
      writeComposeBody("Hello team", "<p><strong>Hello team</strong></p>");
      await fillSignatures(false, false);

      if ($("signature").value !== "sig-a") throw new Error("Expected initial auto signature sig-a");
      if (state.composeIdentity.signatureFollowsFrom !== true) throw new Error("Expected signatureFollowsFrom=true initially");

      // Manually pick non-empty sig-manual
      $("signature").value = "sig-manual";
      onSignatureChange();
      if (state.composeIdentity.signatureFollowsFrom !== false) {
        throw new Error("Manual non-empty signature pick must set signatureFollowsFrom=false");
      }
      if (!$("compose-editor").querySelector("[data-compose-signature]")?.textContent.includes("Manual Pick")) {
        throw new Error("Expected Manual Pick signature node");
      }

      // Change From alias on same mailbox -> must NOT overwrite sig-manual with sig-b
      $("compose-from").value = "sales@beta.example";
      changeComposeFrom();
      if (!$("compose-editor").querySelector("[data-compose-signature]")?.textContent.includes("Manual Pick")) {
        throw new Error("From alias change silently overwrote manually selected non-empty signature");
      }
      if ($("signature").value !== "sig-manual") {
        throw new Error("Signature picker should remain sig-manual after From alias change");
      }

      // Switch mailbox -> must NOT overwrite sig-manual with sig-other
      await switchComposeMailbox("acc-2", "me@other.example");
      if (!$("compose-editor").querySelector("[data-compose-signature]")?.textContent.includes("Manual Pick")) {
        throw new Error("Mailbox switch silently overwrote manually selected non-empty signature");
      }
      if (state.composeIdentity.signatureFollowsFrom !== false) {
        throw new Error("signatureFollowsFrom must stay false across mailbox switch");
      }

      // #1317 non-regression: pick No signature then re-pick non-empty signature preserves rich text
      state.signatures = [sigA, sigB, sigManual];
      $("signature").replaceChildren(option("", "No signature"), option("sig-manual", "Manual"));
      $("signature").hidden = false;
      $("signature").value = "";
      onSignatureChange();
      if ($("compose-editor").querySelector("[data-compose-signature]")) {
        throw new Error("No signature should remove signature node");
      }
      if (!$("compose-editor").querySelector("strong")) {
        throw new Error("No signature should preserve rich-text strong tag");
      }
      $("signature").value = "sig-manual";
      onSignatureChange();
      if (!$("compose-editor").querySelector("strong")) {
        throw new Error("#1317 regression: re-picking signature lost rich-text strong tag");
      }
      if (!$("compose-editor").querySelector("[data-compose-signature]")?.textContent.includes("Manual Pick")) {
        throw new Error("#1317 regression: re-picking signature missing signature node");
      }
    })()`);
  } finally {
    f.close();
  }
}

async function testMboxStartingCloseProtection() {
  const f = setupRendererFixture();
  try {
    await f.ui.run(`(async () => {
      globalThis.__mboxCalls = [];
      let startDeferred = null;
      let startShouldFail = false;
      const reviewJob = {
        id: "job-r20",
        format: "mbox",
        status: "review",
        running: false,
        files: [{ name: "export.mbox", size: 2048 }],
        totalBytes: 2048,
        consumedBytes: 0,
        phaseBytes: 0,
        detail: "Ready",
        destination: "local-folder:archive",
        errors: [],
      };
      const runningJob = { ...reviewJob, status: "importing", running: true, detail: "Importing" };
      call = async (ch, payload) => {
        globalThis.__mboxCalls.push({ ch, payload });
        if (ch === "mail:localFolders") {
          return { id: LOCAL_ACCOUNT_ID, folders: { primary: [{ id: "local-folder:archive", name: "Archive", path: "Archive" }], more: [] } };
        }
        if (ch === "mail:mboxJobs") return [{ ...reviewJob }];
        if (ch === "mail:mboxStart") {
          if (startShouldFail) throw new Error("Simulated mboxStart failure");
          return new Promise((resolve) => { startDeferred = resolve; });
        }
        if (ch === "mail:mboxCancel") return { ...runningJob, detail: "Stopping" };
        if (ch === "mail:mboxStatus") return { ...runningJob };
        return { ok: true };
      };

      await openMboxImport("local-folder:archive", "mbox");
      const dlg = $("mbox-import");
      const closeBtn = $("mbox-close");
      if (!dlg.open || closeBtn.disabled) throw new Error("Expected open idle dialog with enabled Close button");

      // 3a. During starting, #mbox-close is disabled synchronously and clicking it cannot close dialog
      const p1 = startMboxImport();
      if (!mboxReview?.starting) throw new Error("Expected session.starting=true");
      if (!closeBtn.disabled) throw new Error("#mbox-close must be synchronously disabled during starting");
      closeBtn.click();
      if (!dlg.open || !mboxReview) throw new Error("Clicking disabled #mbox-close during starting must not close dialog");

      // Resolve mboxStart -> running job restores #mbox-close as enabled "Stop import"
      startDeferred({ ...runningJob });
      await p1;
      clearTimeout(mboxReview?.timer);
      if (closeBtn.disabled) throw new Error("#mbox-close must be re-enabled after mboxStart resolves");
      if (closeBtn.textContent !== "Stop import") throw new Error("Expected Stop import label when running");

      // 3b. Escape during a guarded form submit defers cancellation until start resolves.
      mboxReview.job = { ...reviewJob };
      paintMboxImport();
      globalThis.__mboxCalls = [];
      $("mbox-form").requestSubmit();
      if (!state.busy || !mboxReview.starting) throw new Error("Expected guarded form submit in progress");
      const cancel = new window.Event("cancel", { cancelable: true });
      dlg.dispatchEvent(cancel);
      if (!cancel.defaultPrevented || !dlg.open || !mboxReview.cancelAfterStart) {
        throw new Error("Escape during guarded start must stay open and set cancelAfterStart");
      }
      startDeferred({ ...runningJob });
      await new Promise(resolve => setTimeout(resolve, 0));
      clearTimeout(mboxReview?.timer);
      if (!globalThis.__mboxCalls.some((c) => c.ch === "mail:mboxCancel" && c.payload?.jobId === "job-r20")) {
        throw new Error("Expected mail:mboxCancel forwarded once mail:mboxStart resolved after cancelAfterStart");
      }
      if (!dlg.open || !mboxReview) throw new Error("Dialog must remain synced while stopping");
      if (!$("mbox-status").textContent.startsWith("Stopping at a safe checkpoint.")) {
        throw new Error("Start cleanup must preserve the stopping status");
      }

      // 3c. mboxStart failure restores #mbox-close cleanly
      mboxReview.job = { ...reviewJob };
      paintMboxImport();
      startShouldFail = true;
      let threw = false;
      try {
        await startMboxImport();
      } catch {
        threw = true;
      }
      if (!threw) throw new Error("Expected mboxStart error to propagate");
      if (mboxReview.starting) throw new Error("session.starting must reset after failure");
      if (closeBtn.disabled) throw new Error("#mbox-close must be restored enabled after mboxStart failure");
      if (closeBtn.textContent !== "Close") throw new Error("#mbox-close text must be Close after failure");
      await closeMboxImport();
      if (dlg.open) throw new Error("Idle dialog should close cleanly after failure");
    })()`);
  } finally {
    f.close();
  }
}

function testDisplayFormatCaching() {
  const OriginalDtf = Intl.DateTimeFormat;
  let created = 0;
  function CountingDtf(...args) {
    created += 1;
    return new OriginalDtf(...args);
  }
  CountingDtf.prototype = OriginalDtf.prototype;
  CountingDtf.supportedLocalesOf = OriginalDtf.supportedLocalesOf.bind(OriginalDtf);

  const prevTz = process.env.TZ;
  try {
    Intl.DateTimeFormat = CountingDtf;
    process.env.TZ = "UTC";
    const now = new Date("2026-04-05T18:00:00.000Z");
    const prefs = { timeFormat: "system", dateFormat: "system" };
    for (let i = 0; i < 200; i += 1) {
      const stamp = new Date(Date.UTC(2026, 3, i % 2 === 0 ? 5 : 4, 10 + (i % 8), i % 60, 0));
      const full = displayFormat.formatDateTime(stamp, prefs, { locale: "en-US" });
      const list = displayFormat.formatListWhen(stamp, now, prefs, { locale: "en-US" });
      const zone = displayFormat.localTimeZone();
      assert.ok(full.length > 0 && list.length > 0 && zone === "UTC");
    }
    assert.ok(created <= 6, `Expected <= 6 Intl.DateTimeFormat allocations for 200 rows, got ${created}`);

    // Dynamic TZ change must invalidate cached formatters & localTimeZone
    const probe = new Date("2026-04-05T14:04:00.000Z");
    const utcTime = displayFormat.formatTime(probe, { timeFormat: "24h" }, { locale: "en-US" });
    assert.equal(utcTime, "14:04");
    assert.equal(displayFormat.localTimeZone(), "UTC");

    process.env.TZ = "America/New_York";
    const nyTime = displayFormat.formatTime(probe, { timeFormat: "24h" }, { locale: "en-US" });
    assert.equal(nyTime, "10:04");
    assert.equal(displayFormat.localTimeZone(), "America/New_York");

    // Explicit timeZone option must be keyed independently
    const tokyoTime = displayFormat.formatTime(probe, { timeFormat: "24h" }, { locale: "en-US", timeZone: "Asia/Tokyo" });
    assert.equal(tokyoTime, "23:04");
  } finally {
    Intl.DateTimeFormat = OriginalDtf;
    if (prevTz === undefined) delete process.env.TZ;
    else process.env.TZ = prevTz;
  }
}

async function testRenderReaderMetadataFastPath() {
  const f = setupRendererFixture();
  try {
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/reader-navigation.js"), "utf8"), f.ui.context);
    await f.ui.run(`(async () => {
      state.accounts = [{
        id: "acc-g",
        platform: "gmail",
        mailTransport: "gmail_api",
        email: "alice@example.test",
        folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] },
      }];
      state.accountId = "acc-g";
      state.folderId = "INBOX";
      state.view = "mail";
      state.prefs.images = "block";
      state.prefs.snooze = true;
      state.remoteAllowed = {};
      state.providerFolders = null;

      const email = {
        id: "msg-1",
        accountId: "acc-g",
        folderId: "INBOX",
        bodyEpoch: 1,
        threadId: "thr-1",
        from: "Bob <bob@example.test>",
        fromAddress: "bob@example.test",
        to: ["alice@example.test"],
        subject: "Quarterly Update",
        date: "2026-04-05T12:00:00.000Z",
        unread: false,
        isStarred: false,
        htmlBody: '<p>Hello <b>Alice</b></p><img src="https://cdn.example.test/pic.png" alt="chart">',
        textBody: "Hello Alice",
        bodyComplete: true,
      };
      state.email = email;
      state.emails = [email];
      state.thread = [];

      const pane = $("reader");
      let sanitizeCalls = 0;
      const origSanitizer = window.morrowMailSanitizer;
      window.morrowMailSanitizer = {
        ...origSanitizer,
        append(...args) {
          sanitizeCalls += 1;
          return origSanitizer.append.apply(this, args);
        },
      };
      let replaceChildrenCalls = 0;
      const origReplace = pane.replaceChildren.bind(pane);
      pane.replaceChildren = function (...args) {
        replaceChildrenCalls += 1;
        return origReplace(...args);
      };

      // Initial full render
      renderReader(false);
      if (sanitizeCalls !== 1 || replaceChildrenCalls !== 1) {
        throw new Error("Expected initial full render (1 sanitize, 1 replaceChildren), got " + sanitizeCalls + "/" + replaceChildrenCalls);
      }
      const bodyNode = pane.querySelector(".body");
      if (!bodyNode) throw new Error("Expected rendered .body node");

      // Metadata 1: star toggled in-place
      email.isStarred = true;
      renderReader(false);
      if (sanitizeCalls !== 1 || replaceChildrenCalls !== 1) {
        throw new Error("Star toggle must not re-sanitize or replaceChildren");
      }
      if (pane.querySelector(".body") !== bodyNode) {
        throw new Error("Star toggle replaced .body DOM node");
      }
      const starBtn = pane.querySelector('button[data-action="star"]');
      if (!starBtn || starBtn.getAttribute("aria-pressed") !== "true" || !starBtn.classList.contains("is-starred") || starBtn.getAttribute("aria-label") !== "Unstar") {
        throw new Error("Star button metadata failed to update");
      }

      // Metadata 2: unread toggled via cloned object
      state.email = { ...email, unread: true, isStarred: false };
      renderReader(false);
      if (sanitizeCalls !== 1 || replaceChildrenCalls !== 1) {
        throw new Error("Unread/star metadata update via cloned email must not re-sanitize");
      }
      if (pane.querySelector(".body") !== bodyNode) {
        throw new Error("Unread update replaced .body DOM node");
      }
      if (pane.querySelector('button[data-action="star"]')?.getAttribute("aria-pressed") !== "false") {
        throw new Error("Star button should reflect unstarred state");
      }

      // Metadata 3: snoozedUntil added then cleared
      state.snoozed.set("thr-1", "2026-04-06T09:00:00.000Z");
      renderReader(false);
      if (sanitizeCalls !== 1 || replaceChildrenCalls !== 1) {
        throw new Error("Snooze metadata update must not re-sanitize");
      }
      if (!pane.querySelector('[data-reader-snooze]')?.textContent.includes("Snoozed until")) {
        throw new Error("Expected Snoozed until banner after fast patch");
      }
      if (!pane.querySelector('select[data-action="snooze"] option[value="clear"]')) {
        throw new Error("Expected Unsnooze option after fast patch");
      }
      state.snoozed.delete("thr-1");
      renderReader(false);
      if (sanitizeCalls !== 1 || replaceChildrenCalls !== 1) {
        throw new Error("Unsnooze metadata update must not re-sanitize");
      }
      if (pane.querySelector('[data-reader-snooze]')) {
        throw new Error("Expected Snoozed until banner removed after unsnooze");
      }

      // Metadata 4: readerProviderFolders arrives (Gmail editable labels)
      state.providerFolders = {
        accountId: "acc-g",
        api: true,
        source: "gmail",
        folders: [{ id: "Label_1", name: "Finance", editable: true }],
      };
      renderReader(false, true);
      if (sanitizeCalls !== 1 || replaceChildrenCalls !== 1) {
        throw new Error("Provider folders metadata update must not re-sanitize");
      }
      if (!pane.querySelector('[data-action="labels"]')) {
        throw new Error("Expected Gmail Labels button after providerFolders fast patch");
      }

      // Full re-render MUST trigger when remote images become allowed
      state.remoteAllowed["msg-1"] = true;
      renderReader(false);
      if (sanitizeCalls !== 2 || replaceChildrenCalls !== 2) {
        throw new Error("Allowing remote images must trigger full re-render & re-sanitize");
      }

      // Full re-render MUST trigger when switching to another email.id
      state.email = { ...email, id: "msg-2", subject: "Next Email", htmlBody: "<p>Second message</p>" };
      renderReader(false);
      if (sanitizeCalls !== 3 || replaceChildrenCalls !== 3) {
        throw new Error("Switching email.id must trigger full re-render");
      }
      if (!pane.querySelector("h2")?.textContent.includes("Next Email")) {
        throw new Error("Expected new email heading after switch");
      }

      // Actions retained across a metadata patch must receive the latest message.
      let deleted, transferred;
      deleteFromReader = target => { deleted = target; };
      openLocalTransfer = ([target]) => { transferred = target; };
      const retainedBody = pane.querySelector(".body");
      state.email = { ...state.email, unread: true };
      renderReader(false, true);
      pane.querySelector('[data-action="trash"]').click();
      [...pane.querySelectorAll("button")].find(button => button.textContent === "Local Folders…").click();
      await Promise.resolve();
      if (pane.querySelector(".body") !== retainedBody || deleted !== state.email || transferred !== state.email) {
        throw new Error("Retained reader actions must use the live email without replacing its body");
      }

      // Same-message header updates must invalidate the fast path even with onlyChanged.
      const replyAddress = "reply@example.test";
      const sent = "2026-04-05T11:59:00.000Z";
      state.email.replyTo = [{ address: replyAddress }];
      state.email.headerTimes = { sent };
      renderReader(false, true);
      const details = pane.querySelector(".reader-header-details");
      details.open = true;
      details.dispatchEvent(new window.Event("toggle"));
      if (!details.textContent.includes(replyAddress) || !details.querySelector("time") || details.querySelector("time").dateTime !== sent) {
        throw new Error("Reader must show refreshed Reply-To and sent time");
      }

      // The independent reader also refreshes the thread while retaining the body.
      document.documentElement.dataset.window = "reader";
      state.prefs.conversation = true;
      const other = { ...email, id: "other", unread: false };
      state.thread = [state.email, other];
      renderReader(false);
      const standaloneBody = pane.querySelector(".body");
      other.unread = true;
      state.email.isStarred = !state.email.isStarred;
      renderReader(false, true);
      if (!pane.querySelector(".thread-item.unread:not([aria-current])") || pane.querySelector(".body") !== standaloneBody) {
        throw new Error("Standalone thread must update in place when reader metadata changes");
      }
    })()`);
  } finally {
    f.close();
  }
}

async function runCdpChecks() {
  const contentTypes = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".json": "application/json; charset=utf-8",
  };
  const server = http.createServer((req, res) => {
    const clean = (req.url || "/").split("?")[0];
    const rel = clean === "/" ? "renderer/index.html" : clean.replace(/^\/+/, "");
    const target = path.resolve(root, rel);
    if (!target.startsWith(root) || !fs.existsSync(target) || fs.statSync(target).isDirectory()) {
      res.writeHead(404);
      res.end("not found");
      return;
    }
    const ext = path.extname(target).toLowerCase();
    res.writeHead(200, { "Content-Type": contentTypes[ext] || "application/octet-stream" });
    if (rel === "renderer/app.js") {
      res.end(fs.readFileSync(target, "utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""));
      return;
    }
    res.end(fs.readFileSync(target));
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const session = launchCdpBrowser({
    args: [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--remote-debugging-port=0",
      "about:blank",
    ],
    profilePrefix: "morrow-cdp-r20-w1-",
    spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
  });
  const { chrome, userDataDir } = session;

  let ws;
  try {
    const wsUrl = await waitForDevToolsUrl({ child: chrome, userDataDir, timeoutMs: 15000 });

    const pages = await fetch(`http://127.0.0.1:${new URL(wsUrl).port}/json/list`).then((r) => r.json());
    const pageTarget = pages.find((t) => t.type === "page") || pages[0];
    if (!pageTarget?.webSocketDebuggerUrl) throw new Error("No page target found");

    ws = new WebSocket(pageTarget.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener("open", resolve, { once: true });
      ws.addEventListener("error", reject, { once: true });
    });

    let seq = 0;
    const pending = new Map();
    const exceptions = [];
    ws.addEventListener("message", (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg.id && pending.has(msg.id)) {
        const entry = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) entry.reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else entry.resolve(msg.result);
      } else if (msg.method === "Runtime.exceptionThrown") {
        exceptions.push(msg.params?.exceptionDetails?.text || "Runtime exception");
      }
    });
    const cdp = (method, params = {}) => new Promise((resolve, reject) => {
      const id = ++seq;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    const evalAsync = async (expression) => {
      const result = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
      if (result.exceptionDetails) {
        throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text || "CDP eval failed");
      }
      return result.result?.value;
    };

    await cdp("Page.enable");
    await cdp("Runtime.enable");
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: "window.morrow = { invoke: async () => ({}), on: () => () => {} };",
    });
    await cdp("Page.navigate", { url: `http://127.0.0.1:${port}/renderer/index.html` });
    await tick(600);

    const summary = await evalAsync(`(async () => {
      // 1. AI draft write rich text preservation
      $("compose").showModal();
      state.composeQueued = false; state.composePending = false; state.composeInitializing = false;
      state.signatureText = ""; state.signatureHtml = ""; state.composeQuote = null; state.draftWrite = null;
      writeComposeBody("Bold item", '<p><b>Bold item</b> <a href="https://example.test">link</a></p>');
      const richBefore = $("compose-editor").innerHTML;
      $("ai-mode").value = "custom"; $("ai-prompt").value = "";
      await startDraftWrite();
      if ($("compose-editor").innerHTML !== richBefore) throw new Error("CDP: local block clobbered rich text");

      // 2. Manual signature selection preserved across From switch
      const sig1 = { id: "s1", name: "One", html: "<p>One</p>", text: "One", isDefault: true, domains: ["one.test"] };
      const sig2 = { id: "s2", name: "Two", html: "<p>Two</p>", text: "Two", isDefault: false, domains: ["two.test"] };
      const sig3 = { id: "s3", name: "Manual", html: "<p>Manual</p>", text: "Manual", isDefault: false, domains: [] };
      state.accounts = [{ id: "a1", platform: "imap", email: "me@one.test", bodyEpoch: 1, folders: { primary: [], more: [] } }];
      state.accountId = "a1";
      state.composeMeta = { accountId: "a1", fromAddress: "me@one.test", fromDisplayName: "Me" };
      state.composeIdentity = {
        accountId: "a1", accountEpoch: 1, kind: "new", policyDomain: "one.test", domain: "one.test",
        signatureFollowsFrom: true, settings: {}, seeds: { cc: { base: [], applied: [], locked: false }, bcc: { base: [], applied: [], locked: false } },
        sendAs: [{ email: "me@one.test", displayName: "Me", accountId: "a1" }, { email: "me@two.test", displayName: "Me Two", accountId: "a1" }],
      };
      call = async (ch) => ch === "mail:listSignatures"
        ? {
          signatures: [sig1, sig2, sig3],
          defaultSignaturePerAccount: { a1: "s1" },
          signatureByDomainPerAccount: { a1: { "one.test": "s1", "two.test": "s2" } },
        }
        : { ok: true };
      paintComposeFromPicker(state.composeIdentity);
      $("compose-from").value = "me@one.test";
      await fillSignatures(false, false);
      $("signature").value = "s3";
      onSignatureChange();
      $("compose-from").value = "me@two.test";
      changeComposeFrom();
      if (state.composeIdentity.signatureFollowsFrom !== false || $("signature").value !== "s3") {
        throw new Error("CDP: manual signature lost after From switch");
      }
      $("compose").close();

      // 3. MBOX starting disables #mbox-close & forwards cancelAfterStart
      let resolveStart;
      const calls = [];
      const rev = { id: "j1", format: "mbox", status: "review", running: false, files: [{ name: "a.mbox", size: 512 }], totalBytes: 512, consumedBytes: 0, phaseBytes: 0, detail: "Ready", destination: "local-folder:archive", errors: [] };
      call = async (ch, payload) => {
        calls.push(ch);
        if (ch === "mail:localFolders") return { id: LOCAL_ACCOUNT_ID, folders: { primary: [{ id: "local-folder:archive", name: "Archive", path: "Archive" }], more: [] } };
        if (ch === "mail:mboxJobs") return [{ ...rev }];
        if (ch === "mail:mboxStart") return new Promise((r) => { resolveStart = r; });
        if (ch === "mail:mboxCancel") return { ...rev, running: true, status: "importing" };
        if (ch === "mail:mboxStatus") return { ...rev, running: true, status: "importing" };
        return { ok: true };
      };
      await openMboxImport("local-folder:archive", "mbox");
      $("mbox-form").requestSubmit();
      const closeDisabledDuringStart = $("mbox-close").disabled;
      const cancel = new Event("cancel", { cancelable: true });
      $("mbox-import").dispatchEvent(cancel);
      resolveStart({ ...rev, running: true, status: "importing" });
      await new Promise(resolve => setTimeout(resolve, 0));
      clearTimeout(mboxReview?.timer);
      if (!closeDisabledDuringStart || !cancel.defaultPrevented || !calls.includes("mail:mboxCancel") || !$("mbox-import").open
          || !$("mbox-status").textContent.startsWith("Stopping at a safe checkpoint.")) {
        throw new Error("CDP: Escape during guarded MBOX start did not show stopping status");
      }
      mboxReview.job.running = false;
      await closeMboxImport();

      // 4. Compact reader metadata fast-path in real Chromium popover DOM + Intl cache check
      state.accounts = [{ id: "g1", platform: "gmail", mailTransport: "gmail_api", email: "a@g.test", folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } }];
      state.accountId = "g1"; state.folderId = "INBOX"; state.view = "mail"; state.prefs.images = "block"; state.remoteAllowed = {};
      state.email = { id: "e1", accountId: "g1", folderId: "INBOX", bodyEpoch: 1, threadId: "t1", from: "Bob <b@g.test>", subject: "Hi", date: "2026-04-05T12:00:00.000Z", unread: false, isStarred: false, htmlBody: "<p><b>Body</b></p>", textBody: "Body", bodyComplete: true };
      let sanitizeCount = 0;
      const origSan = window.morrowMailSanitizer;
      window.morrowMailSanitizer = {
        ...origSan,
        append(...a) { sanitizeCount += 1; return origSan.append.apply(this, a); },
      };
      renderReader(false);
      const bodyRef = $("reader").querySelector(".body");
      state.email.isStarred = true;
      state.providerFolders = { accountId: "g1", api: true, source: "gmail", folders: [{ id: "L1", name: "Work", editable: true }] };
      renderReader(false);
      if (sanitizeCount !== 1 || $("reader").querySelector(".body") !== bodyRef) {
        throw new Error("CDP: renderReader metadata fast-path failed in compact Chromium DOM");
      }
      if (!$("reader").querySelector('[data-action="labels"]') || $("reader").querySelector('[data-action="star"]')?.getAttribute("aria-pressed") !== "true") {
        throw new Error("CDP: compact reader star/labels did not update in place");
      }
      return { ok: true, sanitizeCount };
    })()`);

    assert.deepEqual(exceptions, [], `Unexpected Chromium exceptions: ${exceptions.join("; ")}`);
    assert.equal(summary.ok, true);
    assert.equal(summary.sanitizeCount, 1);
  } finally {
    try { ws?.close(); } catch {}
    await new Promise((resolve) => server.close(resolve));
    await session.close();
  }
}

async function testSwitchComposeMailboxClearsAttachments() {
  const f = setupRendererFixture();
  try {
    await f.ui.run(`(async () => {
      state.accounts = [
        { id: "acc-1", email: "me@alpha.example", name: "Alpha", status: "connected", bodyEpoch: 1 },
        { id: "acc-2", email: "me@other.example", name: "Other", status: "connected", bodyEpoch: 1 },
      ];
      state.composeSession = 9;
      state.draftId = "draft-1";
      state.draftRevision = 2;
      state.composeMeta = { accountId: "acc-1", fromAddress: "me@alpha.example", fromDisplayName: "Alpha", threadId: "t-1", sourceMessageId: "" };
      state.composeIdentity = {
        accountId: "acc-1",
        accountEpoch: 1,
        kind: "new",
        sendAs: [{ email: "me@alpha.example", displayName: "Alpha", source: "primary" }],
        settings: {},
        signatureFollowsFrom: false,
      };
      state.composeAttachments = [
        { id: "blob-a", storageUrl: "local:blob-a", filename: "report.pdf", size: 128, mimeType: "application/pdf" },
      ];
      state.composePdfBytes = new Map([["local:blob-a", new Uint8Array([37, 80, 68, 70])]]);
      state.composeDraftPdf = {
        session: 9,
        accountId: "acc-1",
        draftId: "draft-1",
        files: [{ id: "blob-a", storageUrl: "local:blob-a", filename: "report.pdf", size: 128, mimeType: "application/pdf" }],
      };
      let failSwitch = true;
      call = async (ch, payload) => {
        if (ch === "mail:getComposeContext") {
          if (failSwitch) throw new Error("Simulated switch error");
          return {
            accountId: payload.accountId,
            sendAs: [{ email: "me@other.example", displayName: "Other", source: "primary" }],
            settings: {},
          };
        }
        if (ch === "mail:signatures") return [];
        return { ok: true };
      };
      $("compose").showModal();
      paintComposeFromPicker(state.composeIdentity);
      paintComposeAttachments();

      // Failed switch must keep existing attachments and PDF bytes intact.
      await switchComposeMailbox("acc-2", "me@other.example");
      if (state.composeAttachments.length !== 1 || !state.composePdfBytes.has("local:blob-a")) {
        throw new Error("Failed mailbox switch should preserve existing attachments");
      }

      // Successful switch must clear local attachments and inform the user clearly.
      failSwitch = false;
      await switchComposeMailbox("acc-2", "me@other.example");
      if (state.composeAttachments.length !== 0) {
        throw new Error("Successful mailbox switch must clear existing local attachments");
      }
      if (state.composePdfBytes.size !== 0) {
        throw new Error("Successful mailbox switch must clear cached compose PDF bytes");
      }
      if (!$("compose-attachments").hidden || $("compose-attachments").children.length !== 0) {
        throw new Error("Successful mailbox switch must clear rendered compose attachment list");
      }
      const statusText = $("compose-status").textContent || "";
      if (!/attachment/i.test(statusText) || !/reattach/i.test(statusText)) {
        throw new Error("Expected clear attachment-cleared status message, got: " + statusText);
      }
    })()`);
  } finally {
    f.close();
  }
}

async function run() {
  await testAiDraftPreservesRichText();
  await testManualSignatureNotOverwritten();
  await testSwitchComposeMailboxClearsAttachments();
  await testMboxStartingCloseProtection();
  testDisplayFormatCaching();
  await testRenderReaderMetadataFastPath();
  if (process.argv.includes("--cdp")) {
    await runCdpChecks();
    console.log("r20-w1-renderer-ux-perf-cdp-ok");
  } else {
    console.log("r20-w1-renderer-ux-perf-ok");
  }
}

if (require.main === module) {
  run().catch((error) => {
    console.error(error);
    process.exit(1);
  });
}

module.exports = { run };
