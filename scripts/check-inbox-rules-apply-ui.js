// Offline renderer/DOM + synthetic IPC checks for Issue #1349 Slice 2:
// Create rule from message + read-only INBOX preview & confirmed chunked apply with Stop/Escape cancellation.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

const root = path.resolve(__dirname, "..");
const spamBlockSource = fs.readFileSync(path.join(root, "renderer/spam-block.js"), "utf8");
const rulesApplySource = fs.readFileSync(path.join(root, "renderer/inbox-rules-apply.js"), "utf8");
const rulesApplyCss = fs.readFileSync(path.join(root, "renderer/inbox-rules-apply.css"), "utf8");
const htmlSource = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
const tick = () => new Promise(resolve => setTimeout(resolve, 15));

function makeSyntheticInboxMessages(count, { sender = "billing@power-co.example", subjectPrefix = "Monthly Statement" } = {}) {
  const rows = [];
  for (let i = 1; i <= count; i += 1) {
    rows.push({
      id: `inbox-match-${i}`,
      folder: "INBOX",
      from: sender,
      subject: `${subjectPrefix} #${i}`,
      dateIso: "2026-12-20T10:00:00Z",
      unread: i % 2 === 0,
      starred: i % 5 === 0,
      hasAttachments: i % 3 === 0,
    });
  }
  // Same-domain non-matching sender in INBOX
  rows.push({
    id: "inbox-same-domain-other",
    folder: "INBOX",
    from: "support@power-co.example",
    subject: "Help desk ticket",
    dateIso: "2026-12-20T11:00:00Z",
    unread: false,
    starred: false,
    hasAttachments: false,
  });
  // Non-INBOX Sent & Archive messages from matching sender (must never match!)
  rows.push({
    id: "sent-matching-sender",
    folder: "Sent",
    from: sender,
    subject: "Sent copy",
    dateIso: "2026-12-20T12:00:00Z",
    unread: false,
    starred: false,
    hasAttachments: false,
  });
  rows.push({
    id: "archive-matching-sender",
    folder: "Archive",
    from: sender,
    subject: "Archived statement",
    dateIso: "2026-12-20T13:00:00Z",
    unread: false,
    starred: false,
    hasAttachments: false,
  });
  return rows;
}

function setupFixture(t, { readerWindow = false, inboxMessages = null, customCall = null } = {}) {
  const window = new JSDOM(htmlSource, {
    url: readerWindow ? "https://fixture.invalid/?role=reader" : "https://fixture.invalid",
  }).window;
  t.after(() => window.close());
  if (readerWindow) window.document.documentElement.dataset.window = "reader";
  window.HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLDialogElement.prototype.close = function () {
    this.removeAttribute("open");
    this.dispatchEvent(new window.Event("close"));
  };
  window.HTMLElement.prototype.scrollIntoView = function () {};
  window.confirm = () => true;
  window.morrow = {};

  const calls = [];
  const listLoads = [];
  const readerRenders = [];
  const storeMessages = inboxMessages || makeSyntheticInboxMessages(25);

  const ui = renderer({
    window,
    document: window.document,
    localStorage: window.localStorage,
    Event: window.Event,
    KeyboardEvent: window.KeyboardEvent,
    Node: window.Node,
    confirm: window.confirm,
  });
  vm.runInContext(spamBlockSource, ui.context);
  vm.runInContext(rulesApplySource, ui.context);
  ui.context.__calls = calls;
  ui.context.__listLoads = listLoads;
  ui.context.__readerRenders = readerRenders;
  ui.context.__storeMessages = storeMessages;
  ui.context.__customCall = customCall;

  ui.run(`
    state.accounts = [
      {
        id: 'gm', email: 'me@gmail.test', platform: 'imap', imapSmtpProfile: 'gmail', authKind: 'oauth2', mailTransport: 'gmail_api',
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', providerId: 'INBOX' },
          { id: 'SENT', name: 'Sent', wellKnownName: 'sentitems', providerId: 'SENT' },
        ], more: [] }
      },
      {
        id: 'ms', email: 'me@outlook.test', platform: 'microsoft', imapSmtpProfile: 'outlook', authKind: 'oauth2', mailTransport: 'graph',
        folders: { primary: [
          { id: 'inbox', name: 'Inbox', wellKnownName: 'inbox' },
          { id: 'bills', name: 'Bills' },
        ], more: [] }
      },
      {
        id: 'im', email: 'me@imap.test', platform: 'imap', imapSmtpProfile: 'custom', authKind: 'password', mailTransport: 'imap',
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
        ], more: [] }
      },
      {
        id: 'gm-imap', email: 'legacy@gmail.test', platform: 'imap', imapSmtpProfile: 'gmail', authKind: 'oauth2', mailTransport: 'imap',
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
        ], more: [] }
      }
    ];
    state.accountId = 'gm';
    state.folderId = 'INBOX';
    state.view = 'mail';
    askConfirm = async () => ({ ok: true });
    loadList = async (arg) => { globalThis.__listLoads.push(arg); };
    renderReader = (arg) => { globalThis.__readerRenders.push(arg); };
    showStatus = () => {};
    call = async (channel, payload) => {
      globalThis.__calls.push({ channel, payload: JSON.parse(JSON.stringify(payload || {})) });
      if (typeof globalThis.__customCall === 'function') {
        const handled = await globalThis.__customCall(channel, payload);
        if (handled !== undefined) return handled;
      }
      if (channel === 'mail:listInboxRules') {
        if (!payload?.accountId) {
          return { api: false, backend: '', reason: 'no_account', rules: [], destinations: [], accountId: null };
        }
        if (payload.action === 'preview_apply_rule') {
          const allInbox = globalThis.__storeMessages.filter(m => m.folder === 'INBOX');
          const needle = String(payload.rule?.match?.from || 'billing@power-co.example').toLowerCase();
          const matched = allInbox.filter(m => m.from.toLowerCase() === needle);
          const limit = Math.min(200, payload.batchLimit || 200);
          const slice = matched.slice(0, limit);
          return {
            accountId: payload.accountId,
            ruleId: payload.ruleId || null,
            folder: 'INBOX',
            scannedCount: allInbox.length,
            totalMatched: matched.length,
            returnedCount: slice.length,
            batchLimit: limit,
            capped: matched.length > limit,
            truncated: matched.length > limit,
            cancelled: false,
            readOnly: true,
            matches: slice,
          };
        }
        if (payload.accountId === 'gm') {
          return {
            api: true, backend: 'gmail', accountId: 'gm',
            rules: [
              { id: 'g-blk', kind: 'block_sender', blockedSender: 'spam@bad.example', match: { from: 'spam@bad.example' }, actions: { trash: true } },
              { id: 'g-bills', kind: 'general', name: 'Power Bills', match: { from: 'billing@power-co.example' }, actions: { markRead: true, addLabelIds: ['Label_Bills'] } },
            ],
            destinations: [{ id: 'Label_Bills', name: 'Bills' }],
          };
        }
        if (payload.accountId === 'ms') {
          return {
            api: true, backend: 'microsoft', accountId: 'ms',
            rules: [
              { id: 'm-updates', kind: 'general', name: 'Build Alerts', match: { from: 'noreply@tracker.example', subject: '[Build]' }, actions: { markRead: true, moveToId: 'bills' } },
            ],
            destinations: [{ id: 'bills', name: 'Bills' }],
          };
        }
        if (payload.accountId === 'gm-imap') {
          return {
            api: true, backend: 'gmail', accountId: 'gm-imap',
            rules: [{ id: 'gi-1', kind: 'general', match: { from: 'billing@power-co.example' }, actions: { markRead: true } }],
            destinations: [],
          };
        }
        return {
          api: true, backend: 'imap', accountId: 'im',
          rules: [{ id: 'i-1', kind: 'general', name: 'Local Rule', match: { from: 'billing@power-co.example' }, actions: { markRead: true } }],
          destinations: [{ id: 'Bills', name: 'Bills' }],
        };
      }
      if (channel === 'mail:saveInboxRule') {
        if (payload.action === 'apply_rule_to_inbox') {
          const ids = Array.isArray(payload.emailIds) ? payload.emailIds : [];
          return {
            accountId: payload.accountId,
            ruleId: payload.ruleId || null,
            folder: 'INBOX',
            batchLimit: payload.batchLimit || 200,
            totalMatched: ids.length,
            capped: false,
            cancelled: false,
            aborted: false,
            appliedCount: ids.length,
            skippedCount: 0,
            remainingCount: 0,
            appliedIds: ids,
            skippedIds: [],
          };
        }
        return { id: 'saved-rule-99', kind: 'general', ...payload.rule };
      }
      return {};
    };
    window.morrowSpamBlock.wire({
      call: (...args) => call(...args), state, foldersOf, canonicalFolderRole, accountLabel, isLocalMail, isReaderWindow,
      contextAccountProof, openDialog, closeDialog, openBrain, showBrainPane, showStatus, loadList,
      beginRemovalRequest, finishRemoval, renderReader, invalidateReaderOpen, stampLabelIds, providerPayloadFor, providerLabelTree,
      showGmailSpamUndo: () => {},
    });
    window.morrowInboxRulesApply.wire({
      call: (...args) => call(...args), state, accountLabel, isLocalMail, isReaderWindow, bareSenderAddress,
      getAccountGen: () => accountGen, getInboxRulesAccountId: () => inboxRulesAccountId,
      getInboxRulesState: () => inboxRulesState, getInboxRuleSummary: (rule) => inboxRuleSummary(rule),
      changeInboxRulesAccount, loadInboxRules, clearInboxRuleForm, showInboxRuleStatus,
      openBrain, showBrainPane, openDialog, closeDialog,
      loadList: (...args) => loadList(...args), renderReader: (...args) => renderReader(...args),
    });
  `);

  return { window, document: window.document, ui, calls, listLoads, readerRenders };
}

test("Create rule from message appears in main context & Reader More menus, rejects invalid sources, and is hidden in detached Reader window", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowInboxRulesApply;

  // Main window: Gmail API, Microsoft Graph, and generic IMAP are all eligible
  const gmMsg = {
    id: "m1",
    accountId: "gm",
    from: "Power Billing <Billing@Power-Co.Example>",
    to: "My Inbox <me@gmail.test>",
    subject: "Re: [Build] Monthly Statement",
  };
  const imMsg = { id: "m2", accountId: "im", fromAddress: "alerts@vendor.example", subject: "Receipt" };
  const msMsg = { id: "m3", accountId: "ms", fromAddress: "noreply@tracker.example", subject: "[Build] Nightly" };

  for (const [msg, acctId] of [[gmMsg, "gm"], [msMsg, "ms"], [imMsg, "im"]]) {
    const acct = f.ui.run(`state.accounts.find(a => a.id === '${acctId}')`);
    const elig = api.createRuleEligibility(msg, acct);
    assert.equal(elig.allowed, true, `expected ${acctId} to allow Create rule from message`);
  }

  // Reject drafts, outbox, local-archive, and missing sender
  const gmAcct = f.ui.run("state.accounts[0]");
  assert.equal(api.createRuleEligibility({ ...gmMsg, isDraft: true }, gmAcct).allowed, false);
  assert.equal(api.createRuleEligibility({ ...gmMsg, outbox: true }, gmAcct).allowed, false);
  assert.equal(api.createRuleEligibility({ id: "loc", accountId: "__local__", from: "a@b.test", localOnly: true }, null).allowed, false);
  assert.equal(api.createRuleEligibility({ id: "nosender", accountId: "gm", from: "not-an-email" }, gmAcct).allowed, false);

  // Verify openOrganizeMenu appends Create rule from message… for list context and main Reader More
  f.ui.run(`
    openOrganizeMenu({ id: 'm1', accountId: 'gm', from: 'Power Billing <Billing@Power-Co.Example>', subject: 'Re: [Build] Monthly Statement', to: 'me@gmail.test' }, 10, 10, null, { reader: true });
  `);
  const menuButtons = [...f.document.querySelectorAll(".organize-menu button")].map(b => b.textContent);
  assert.ok(menuButtons.includes("Create rule from message…"), "main-window Reader More menu must include Create rule from message…");

  // Click pre-fill flow & one-tap Include message subject + Include To address chips
  await api.openCreateRuleFromMessage(gmMsg);
  await tick();
  assert.equal(f.document.getElementById("inbox-rule-from").value, "billing@power-co.example");
  assert.equal(f.document.getElementById("inbox-rule-prefill-bar").hidden, false);

  const subjChip = f.document.getElementById("inbox-rule-include-subject");
  assert.ok(subjChip, "Include message subject chip must render");
  assert.equal(subjChip.getAttribute("aria-pressed"), "false");
  subjChip.click();
  assert.equal(f.document.getElementById("inbox-rule-subject").value, "[Build] Monthly Statement");
  assert.equal(subjChip.getAttribute("aria-pressed"), "true");
  subjChip.click();
  assert.equal(f.document.getElementById("inbox-rule-subject").value, "");
  assert.equal(subjChip.getAttribute("aria-pressed"), "false");

  const toChip = f.document.getElementById("inbox-rule-include-to");
  assert.ok(toChip, "Include To address chip must render");
  toChip.click();
  assert.equal(f.document.getElementById("inbox-rule-to").value, "me@gmail.test");

  // Detached Reader window must hide Create rule from message…
  const rf = setupFixture(t, { readerWindow: true });
  rf.ui.run(`
    openOrganizeMenu({ id: 'm1', accountId: 'gm', from: 'billing@power-co.example', subject: 'Hi' }, 10, 10, null, { reader: true });
  `);
  const readerButtons = [...rf.document.querySelectorAll(".organize-menu button")].map(b => b.textContent);
  assert.ok(!readerButtons.includes("Create rule from message…"), "detached Window::Reader must not show Create rule from message…");
});

test("Read-only preview enforces <4 KB payload, INBOX-only matches, cap notice, permanent-delete guard, and zero writes on cancel", async t => {
  const f = setupFixture(t, { inboxMessages: makeSyntheticInboxMessages(215) });
  const api = f.window.morrowInboxRulesApply;

  // Reject permanent delete client-side
  assert.throws(() => api.buildPreviewRequest({
    accountId: "gm",
    rule: { match: { from: "a@b.test" }, actions: { permanentDelete: true } },
  }), /Permanent delete/);

  // Open preview for saved rule on Gmail API
  const gmAcct = f.ui.run("state.accounts[0]");
  const rule = { id: "g-bills", kind: "general", name: "Power Bills", match: { from: "billing@power-co.example" }, actions: { markRead: true } };
  f.ui.run("inboxRulesAccountId = 'gm';");
  const ok = await api.openApplyDialog({ account: gmAcct, backend: "gmail", rule });
  assert.equal(ok, true);

  const previewCall = f.calls.find(c => c.channel === "mail:listInboxRules" && c.payload.action === "preview_apply_rule");
  assert.ok(previewCall, "must invoke mail:listInboxRules preview_apply_rule");
  const reqBytes = Buffer.byteLength(JSON.stringify(previewCall.payload), "utf8");
  assert.ok(reqBytes < 4096, `preview request must stay < 4096 bytes, got ${reqBytes}`);
  assert.equal(previewCall.payload.ruleId, "g-bills");
  assert.equal(previewCall.payload.batchLimit, 200);
  assert.equal("matches" in previewCall.payload, false);

  // Preview list strictly excludes same-domain non-match & Sent/Archive, and caps at 200 with notice
  const renderedRows = f.document.querySelectorAll(".inbox-rule-apply-row");
  assert.equal(renderedRows.length, 200);
  const matchesText = f.document.getElementById("inbox-rule-apply-matches").textContent;
  assert.ok(!matchesText.includes("support@power-co.example"), "must exclude same-domain non-matching sender");
  assert.ok(!matchesText.includes("Sent copy"), "must exclude Sent folder");
  assert.ok(!matchesText.includes("Archived statement"), "must exclude Archive folder");
  assert.equal(f.document.getElementById("inbox-rule-apply-cap-note").hidden, false);
  assert.match(f.document.getElementById("inbox-rule-apply-cap-note").textContent, /Showing first 200 of 215/);

  // Cancel performs zero writes
  f.document.getElementById("inbox-rule-apply-cancel").click();
  assert.equal(f.document.getElementById("inbox-rule-apply-dialog").open, false);
  const saveCalls = f.calls.filter(c => c.channel === "mail:saveInboxRule");
  assert.equal(saveCalls.length, 0, "cancelling preview must perform zero writes");
});

test("Account switch during pending preview discards stale response with zero writes and closes dialog", async t => {
  let resolvePreview = null;
  const f = setupFixture(t, {
    customCall: (channel, payload) => {
      if (channel === "mail:listInboxRules" && payload?.action === "preview_apply_rule") {
        return new Promise(resolve => { resolvePreview = resolve; });
      }
      return undefined;
    },
  });
  const api = f.window.morrowInboxRulesApply;
  const gmAcct = f.ui.run("state.accounts[0]");
  f.ui.run("inboxRulesAccountId = 'gm';");

  const pending = api.openApplyDialog({
    account: gmAcct,
    backend: "gmail",
    rule: { id: "g-bills", kind: "general", match: { from: "billing@power-co.example" }, actions: { markRead: true } },
  });
  await tick();
  assert.equal(f.document.getElementById("inbox-rule-apply-dialog").open, true);

  // Switch mailbox while preview is still in flight
  f.ui.run("accountGen += 1;");
  api.handleAccountContextChange("account-gen");
  assert.equal(f.document.getElementById("inbox-rule-apply-dialog").open, false);

  // Late preview response arrives -> must be discarded cleanly
  resolvePreview({
    accountId: "gm",
    folder: "INBOX",
    scannedCount: 25,
    totalMatched: 25,
    returnedCount: 25,
    readOnly: true,
    matches: makeSyntheticInboxMessages(5).slice(0, 5),
  });
  const settled = await pending;
  assert.equal(settled, false);
  assert.equal(f.document.getElementById("inbox-rule-apply-dialog").open, false);
  assert.equal(f.calls.filter(c => c.channel === "mail:saveInboxRule").length, 0);
});

test("Confirmed batch apply executes 25-message chunks, refreshes list/reader, and restores opener focus", async t => {
  const f = setupFixture(t, { inboxMessages: makeSyntheticInboxMessages(60) });
  const api = f.window.morrowInboxRulesApply;
  const opener = f.document.createElement("button");
  opener.id = "test-opener";
  f.document.body.appendChild(opener);
  let focusedOpener = false;
  opener.focus = () => { focusedOpener = true; };

  const gmAcct = f.ui.run("state.accounts[0]");
  f.ui.run("inboxRulesAccountId = 'gm';");
  await api.openApplyDialog({
    account: gmAcct,
    backend: "gmail",
    rule: { id: "g-bills", kind: "general", match: { from: "billing@power-co.example" }, actions: { markRead: true } },
    opener,
  });

  // Zero inline style attributes in dialog DOM
  const styledNodes = f.document.getElementById("inbox-rule-apply-dialog").querySelectorAll("[style]");
  assert.equal(styledNodes.length, 0, "dialog must contain zero inline style attributes (CSP style-src 'self')");

  await api.confirmApplyDialog();

  const applyCalls = f.calls.filter(c => c.channel === "mail:saveInboxRule" && c.payload.action === "apply_rule_to_inbox");
  assert.equal(applyCalls.length, 3, "60 emails must split into 25 + 25 + 10 chunks");
  assert.deepEqual(applyCalls.map(c => c.payload.emailIds.length), [25, 25, 10]);
  for (const callRow of applyCalls) {
    assert.equal(callRow.payload.confirmed, true);
    assert.equal(callRow.payload.cancel.surface, "inboxRulesApply");
    assert.ok(Number.isInteger(callRow.payload.cancel.epoch) && callRow.payload.cancel.epoch >= 1);
  }
  assert.match(f.document.getElementById("inbox-rule-apply-status").textContent, /Applied 60 messages/);
  assert.deepEqual(f.listLoads, [false]);
  assert.deepEqual(f.readerRenders, [false]);

  f.document.getElementById("inbox-rule-apply-cancel").click();
  assert.equal(focusedOpener, true, "closing dialog must restore focus to opener button");
});

test("Mid-run Stop and Escape halt remaining chunks, guard IME composition, fire ingress epoch+1 cancel, and report exact partial settlement", async t => {
  for (const mode of ["stop-button", "escape-key"]) {
    let releaseChunk1 = null;
    const f = setupFixture(t, {
      inboxMessages: makeSyntheticInboxMessages(60),
      customCall: (channel, payload) => {
        if (channel === "mail:saveInboxRule" && payload?.action === "apply_rule_to_inbox") {
          return new Promise(resolve => {
            releaseChunk1 = () => resolve({
              accountId: payload.accountId,
              ruleId: payload.ruleId,
              folder: "INBOX",
              batchLimit: payload.batchLimit,
              totalMatched: payload.emailIds.length,
              capped: false,
              cancelled: false,
              aborted: false,
              appliedCount: payload.emailIds.length,
              skippedCount: 0,
              remainingCount: 0,
              appliedIds: payload.emailIds,
              skippedIds: [],
            });
          });
        }
        return undefined;
      },
    });
    const api = f.window.morrowInboxRulesApply;
    const gmAcct = f.ui.run("state.accounts[0]");
    f.ui.run("inboxRulesAccountId = 'gm';");
    await api.openApplyDialog({
      account: gmAcct,
      backend: "gmail",
      rule: { id: "g-bills", kind: "general", match: { from: "billing@power-co.example" }, actions: { markRead: true } },
    });

    const applyPromise = api.confirmApplyDialog();
    await tick();

    const firstChunk = f.calls.find(c => c.channel === "mail:saveInboxRule" && c.payload.action === "apply_rule_to_inbox");
    assert.ok(firstChunk, "chunk 1 must be in flight");
    const runEpoch = firstChunk.payload.cancel.epoch;

    // Guard: IME composing Escape (isComposing=true or keyCode=229) must NOT trigger stop!
    const dialog = f.document.getElementById("inbox-rule-apply-dialog");
    const imeEvent1 = new f.window.KeyboardEvent("keydown", { key: "Escape", isComposing: true, bubbles: true, cancelable: true });
    dialog.dispatchEvent(imeEvent1);
    const imeEvent2 = new f.window.KeyboardEvent("keydown", { key: "Escape", keyCode: 229, bubbles: true, cancelable: true });
    dialog.dispatchEvent(imeEvent2);
    assert.equal(f.document.getElementById("inbox-rule-apply-stop").disabled, false, "IME composing Escape must not trigger Stop");

    if (mode === "stop-button") {
      f.document.getElementById("inbox-rule-apply-stop").click();
    } else {
      const realEsc = new f.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
      dialog.dispatchEvent(realEsc);
    }

    // Verify lightweight ingress cancel call with epoch + 1 on surface "inboxRulesApply"
    const cancelCall = f.calls.find(
      c => c.channel === "mail:listInboxRules"
        && c.payload?.cancel?.surface === "inboxRulesApply"
        && c.payload?.cancel?.epoch === runEpoch + 1
    );
    assert.ok(cancelCall, `${mode} must fire lightweight mail:listInboxRules ingress cancel with epoch + 1`);
    assert.ok(Buffer.byteLength(JSON.stringify(cancelCall.payload), "utf8") < 512);

    releaseChunk1();
    await applyPromise;

    const applyCalls = f.calls.filter(c => c.channel === "mail:saveInboxRule" && c.payload.action === "apply_rule_to_inbox");
    assert.equal(applyCalls.length, 1, `${mode} must stop subsequent chunks`);
    assert.equal(
      f.document.getElementById("inbox-rule-apply-status").textContent,
      "Applied 25, 35 remaining (stopped)"
    );
    assert.deepEqual(f.listLoads, [false]);
    assert.deepEqual(f.readerRenders, [false]);
  }
});

test("Provider capability gate enables Gmail API & Microsoft Graph, excludes block_sender, and shows non-error guidance on generic IMAP", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowInboxRulesApply;

  // Gmail API: row button shown for general rule, NEVER for block_sender
  f.ui.run("inboxRulesAccountId = 'gm';");
  await f.ui.run("loadInboxRules()");
  const gmRows = [...f.document.querySelectorAll("#inbox-rules-list .inbox-rule-row")];
  assert.equal(gmRows.length, 2);
  assert.equal(gmRows[0].querySelector(".inbox-rule-apply-btn"), null, "block_sender rule must never show Apply to downloaded Inbox…");
  assert.ok(gmRows[1].querySelector(".inbox-rule-apply-btn"), "general Gmail API rule must show Apply to downloaded Inbox…");
  assert.equal(f.document.getElementById("inbox-rules-apply-guidance").hidden, true);

  // Microsoft Graph: row button shown + post-save banner shows Apply button
  await f.ui.run("changeInboxRulesAccount('ms')");
  const msRows = [...f.document.querySelectorAll("#inbox-rules-list .inbox-rule-row")];
  assert.ok(msRows[0].querySelector(".inbox-rule-apply-btn"), "Microsoft Graph rule must show Apply to downloaded Inbox…");
  assert.equal(f.document.getElementById("inbox-rules-apply-guidance").hidden, true);
  f.document.getElementById("inbox-rule-from").value = "noreply@tracker.example";
  f.document.getElementById("inbox-rule-read").checked = true;
  await f.ui.run("submitInboxRule({ preventDefault() {} })");
  assert.equal(f.document.getElementById("inbox-rule-post-save").hidden, false);
  assert.ok(f.document.getElementById("inbox-rule-post-save-apply"), "post-save prompt must offer Apply to downloaded Inbox… for Graph");

  // Generic IMAP: clear non-error inline explanation, no row Apply button, calm post-save guidance
  await f.ui.run("changeInboxRulesAccount('im')");
  const imRows = [...f.document.querySelectorAll("#inbox-rules-list .inbox-rule-row")];
  assert.equal(imRows[0].querySelector(".inbox-rule-apply-btn"), null, "generic IMAP must not show Apply button");
  const guidance = f.document.getElementById("inbox-rules-apply-guidance");
  assert.equal(guidance.hidden, false);
  assert.equal(guidance.classList.contains("error"), false);
  assert.equal(guidance.textContent, api.IMAP_GUIDANCE_MESSAGE);

  f.document.getElementById("inbox-rule-from").value = "billing@power-co.example";
  f.document.getElementById("inbox-rule-read").checked = true;
  await f.ui.run("submitInboxRule({ preventDefault() {} })");
  assert.equal(f.document.getElementById("inbox-rule-post-save").hidden, false);
  assert.equal(f.document.getElementById("inbox-rule-post-save-apply"), null);
  assert.match(f.document.getElementById("inbox-rule-post-save").textContent, /Gmail API and Outlook Graph accounts/);

  // Gmail legacy IMAP transport must also be gated off
  await f.ui.run("changeInboxRulesAccount('gm-imap')");
  assert.equal(f.document.querySelector("#inbox-rules-list .inbox-rule-apply-btn"), null);
  assert.equal(f.document.getElementById("inbox-rules-apply-guidance").hidden, false);
});

test("Stylesheet and feature manifests satisfy CSP, unicode-bidi, dark-mode, reduced-motion, and parity checks", () => {
  // CSS invariants
  assert.match(rulesApplyCss, /unicode-bidi:\s*plaintext/);
  assert.match(rulesApplyCss, /:root\[data-theme="dark"\]/);
  assert.match(rulesApplyCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)/);
  assert.match(rulesApplyCss, /:root\[data-reduced-motion="1"\]/);

  // Dialog HTML has zero inline style attributes
  const dialogMatch = htmlSource.match(/<dialog id="inbox-rule-apply-dialog"[\s\S]*?<\/dialog>/);
  assert.ok(dialogMatch, "index.html must include #inbox-rule-apply-dialog");
  assert.equal(/\sstyle=/.test(dialogMatch[0]), false, "dialog markup must contain no inline style attributes");

  // Feature manifest parity
  const rendererJson = JSON.parse(fs.readFileSync(path.join(root, "renderer/features/046-inbox-rules.json"), "utf8"));
  const bootJson = JSON.parse(fs.readFileSync(path.join(root, "scripts/check-boot-path/features/046-inbox-rules.json"), "utf8"));
  assert.deepEqual([rendererJson.id, rendererJson.title, rendererJson.category, rendererJson.blurb], bootJson);
  assert.match(rendererJson.blurb, /Create rules directly from a message/);
  assert.match(rendererJson.blurb, /200 downloaded Inbox messages/);
  assert.match(rendererJson.blurb, /Stop cancellation/);
  assert.match(rendererJson.blurb, /never permanent delete/);
});

test("FIX-ONCE P1-1: openCreateRuleFromMessage runs a single awaited load with 50ms delay, keeps form visible with destinations and #inbox-rule-from focused", async t => {
  let listCount = 0;
  const f = setupFixture(t, {
    customCall: async (channel, payload) => {
      if (channel === "mail:listInboxRules" && !payload?.action && payload?.accountId === "gm") {
        listCount += 1;
        await new Promise(resolve => setTimeout(resolve, 50));
        return {
          api: true,
          backend: "gmail",
          accountId: "gm",
          rules: [
            { id: "g-bills", kind: "general", name: "Power Bills", match: { from: "billing@power-co.example" }, actions: { markRead: true, addLabelIds: ["Label_Bills"] } },
          ],
          destinations: [{ id: "Label_Bills", name: "Bills" }, { id: "Label_Updates", name: "Updates" }],
        };
      }
      return undefined;
    },
  });
  const api = f.window.morrowInboxRulesApply;

  // Case A: initial inboxRulesAccountId is empty (cross-account load)
  const gmMsg = {
    id: "m-async-1",
    accountId: "gm",
    from: "Power Billing <billing@power-co.example>",
    subject: "Monthly Statement",
  };
  const okA = await api.openCreateRuleFromMessage(gmMsg);
  assert.equal(okA, true);
  assert.equal(listCount, 1, "must trigger exactly one mail:listInboxRules load, not a duplicate unawaited load");
  assert.equal(f.document.getElementById("inbox-rule-form").hidden, false, "form must stay visible after openCreateRuleFromMessage");
  assert.equal(f.document.getElementById("inbox-rule-from").value, "billing@power-co.example");
  assert.equal(f.document.activeElement, f.document.getElementById("inbox-rule-from"), "focus must land on #inbox-rule-from");
  const labelValues = [...f.document.getElementById("inbox-rule-label").options].map(o => o.value);
  assert.ok(labelValues.includes("Label_Bills") && labelValues.includes("Label_Updates"), "destinations must be populated in #inbox-rule-label");

  // Case B: inboxRulesAccountId === 'gm' already, but state was unloaded (api: false, destinations: [])
  listCount = 0;
  f.ui.run(`
    inboxRulesAccountId = 'gm';
    inboxRulesState = { api: false, backend: '', accountId: 'gm', rules: [], destinations: [], loading: false };
    fillInboxRuleSelect('inbox-rule-label', [], 'Pick a label, or add none');
  `);
  const okB = await api.openCreateRuleFromMessage(gmMsg);
  assert.equal(okB, true);
  assert.equal(listCount, 1, "same-account unloaded path must await single mail:listInboxRules load");
  assert.equal(f.document.getElementById("inbox-rule-form").hidden, false);
  assert.equal(f.document.activeElement, f.document.getElementById("inbox-rule-from"));
  const labelValuesB = [...f.document.getElementById("inbox-rule-label").options].map(o => o.value);
  assert.ok(labelValuesB.includes("Label_Bills"), "same-account path must populate #inbox-rule-label destinations");
});

test("FIX-ONCE P1-2: openApplyDialog always invokes host.openDialog even when dialog is open with dataset.closing=1", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowInboxRulesApply;
  const dialog = f.document.getElementById("inbox-rule-apply-dialog");
  let openDialogCalls = 0;

  f.ui.run(`
    inboxRulesAccountId = 'gm';
    const origOpenDialog = openDialog;
    globalThis.__openDialogCalls = 0;
    openDialog = (id) => {
      globalThis.__openDialogCalls += 1;
      const d = $(id);
      if (d) delete d.dataset.closing;
      return origOpenDialog(id);
    };
    window.morrowInboxRulesApply.resetForTests();
    window.morrowInboxRulesApply.wire({
      call: (...a) => call(...a), state, accountLabel, isLocalMail, isReaderWindow, bareSenderAddress,
      getAccountGen: () => accountGen, getInboxRulesAccountId: () => inboxRulesAccountId, getInboxRulesState: () => inboxRulesState, getInboxRuleSummary: inboxRuleSummary,
      changeInboxRulesAccount, loadInboxRules, clearInboxRuleForm, showInboxRuleStatus, openBrain, showBrainPane, openDialog, closeDialog,
      loadList: (...a) => loadList(...a), renderReader: (...a) => renderReader(...a),
    });
  `);

  // Simulate mid-close animation state: dialog still open with dataset.closing = "1"
  dialog.setAttribute("open", "");
  dialog.dataset.closing = "1";

  const gmAcct = f.ui.run("state.accounts[0]");
  const ok = await api.openApplyDialog({
    account: gmAcct,
    backend: "gmail",
    rule: { id: "g-bills", kind: "general", match: { from: "billing@power-co.example" }, actions: { markRead: true } },
  });
  assert.equal(ok, true);
  openDialogCalls = f.ui.run("globalThis.__openDialogCalls");
  assert.equal(openDialogCalls, 1, "openApplyDialog must call host.openDialog unconditionally to cancel closing animation");
  assert.equal(dialog.dataset.closing, undefined);
  assert.equal(dialog.open, true);
});

test("FIX-ONCE P1-3: normalizeBareEmail handles RFC 5322 quoted-comma display names and multi-recipient lists", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowInboxRulesApply;

  assert.equal(api.normalizeBareEmail('"Doe, Jane" <Jane@Example.COM>'), "jane@example.com");
  assert.equal(api.normalizeBareEmail('"Doe, Jane" <jane@example.com>, "Smith, Bob" <bob@example.org>'), "jane@example.com");
  assert.equal(api.normalizeBareEmail('"Escaped \\"Quote\\", Team" <Alerts@Tracker.Example>; other@foo.test'), "alerts@tracker.example");
  assert.equal(api.normalizeBareEmail("invalid-token, \"Smith, Bob\" <bob@example.org>"), "bob@example.org");
  assert.equal(api.normalizeBareEmail('"Doe, Jane" <not-valid>'), "");

  const gmAcct = f.ui.run("state.accounts[0]");
  const elig = api.createRuleEligibility({
    id: "m-rfc",
    accountId: "gm",
    from: '"Doe, Jane" <Jane@Example.COM>',
    to: '"Ops, Team" <ops@company.example>, "Other, User" <other@company.example>',
    subject: "Quarterly Report",
  }, gmAcct);
  assert.equal(elig.allowed, true);
  assert.equal(elig.sender, "jane@example.com");
  assert.equal(elig.to, "ops@company.example");
});

test("FIX-ONCE P2-1 & P2-2: editing an existing rule clears prefill bar and deleting saved rule clears post-save banner", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowInboxRulesApply;

  // P2-1: pre-fill from message, then click Edit on an existing rule -> prefill bar must clear
  await api.openCreateRuleFromMessage({
    id: "m-p2",
    accountId: "gm",
    from: "billing@power-co.example",
    subject: "Invoice 42",
    to: "me@gmail.test",
  });
  assert.equal(f.document.getElementById("inbox-rule-prefill-bar").hidden, false);
  f.ui.run(`startInboxRuleEdit({ id: 'g-bills', kind: 'general', name: 'Power Bills', match: { from: 'billing@power-co.example' }, actions: { markRead: true } })`);
  assert.equal(f.document.getElementById("inbox-rule-prefill-bar").hidden, true, "startInboxRuleEdit must clear #inbox-rule-prefill-bar");
  assert.equal(f.document.getElementById("inbox-rule-include-subject"), null);

  // P2-2: save rule -> post-save banner shows; delete that rule and sync loaded rules -> banner clears
  f.ui.run("inboxRulesAccountId = 'ms';");
  await f.ui.run("loadInboxRules()");
  f.document.getElementById("inbox-rule-from").value = "noreply@tracker.example";
  f.document.getElementById("inbox-rule-read").checked = true;
  await f.ui.run("submitInboxRule({ preventDefault() {} })");
  assert.equal(f.document.getElementById("inbox-rule-post-save").hidden, false);

  // Saved rule returned id 'saved-rule-99'; syncPanelState with loaded rules NOT containing 'saved-rule-99' must clear banner
  const msAcct = f.ui.run("state.accounts[1]");
  api.syncPanelState({
    account: msAcct,
    state: {
      accountId: "ms",
      api: true,
      loading: false,
      backend: "microsoft",
      rules: [{ id: "m-updates", kind: "general", match: { from: "noreply@tracker.example" }, actions: { markRead: true } }],
    },
  });
  assert.equal(f.document.getElementById("inbox-rule-post-save").hidden, true, "post-save banner must clear once saved rule is deleted from state.rules");
});
