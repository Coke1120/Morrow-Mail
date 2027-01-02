// Regression checks for R13 Wave 2a spam-block.js fixes:
// 1. Quoted display names containing "@" in extractSenderAddress / normalizeBareEmail
// 2. Clearing stale errors on #blocked-senders-refresh while preserving unblock/grant/add success statuses
// 3. Avoiding duplicate loadBlockedSenders() calls on manual add while preserving active-pane refresh
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

const spamBlockSource = fs.readFileSync(require.resolve("../renderer/spam-block.js"), "utf8");
const htmlSource = fs.readFileSync(require.resolve("../renderer/index.html"), "utf8");
const tick = () => new Promise(resolve => setTimeout(resolve, 15));

function setupFixture(t, { withOutlook = false } = {}) {
  const dom = new JSDOM(htmlSource, { url: "https://fixture.invalid" });
  const { window } = dom;
  t.after(() => window.close());
  window.HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLDialogElement.prototype.close = function () {
    this.removeAttribute("open");
    this.dispatchEvent(new window.Event("close"));
  };
  window.HTMLElement.prototype.scrollIntoView = function () {};
  window.confirm = () => true;
  window.morrow = {};

  const stateControl = {
    listCalls: [],
    saveCalls: [],
    deleteCalls: [],
    failListByAccount: {},
    outlookGranted: false,
    rulesByAccount: {
      gm: [
        { id: "g-blk-1", kind: "block_sender", blockedSender: "existing@coldleads.example", match: { from: "existing@coldleads.example" }, actions: { trash: true, markRead: true } },
      ],
      im: [],
      ...(withOutlook ? { ol: [] } : {}),
    },
  };

  const ui = renderer({
    window,
    document: window.document,
    localStorage: window.localStorage,
    Event: window.Event,
    Node: window.Node,
    confirm: window.confirm,
  });
  vm.runInContext(spamBlockSource, ui.context);
  ui.context.__ctl = stateControl;
  ui.run(`
    state.accounts = [
      {
        id: 'gm', email: 'me@gmail.test', platform: 'imap', imapSmtpProfile: 'gmail', authKind: 'oauth2', mailTransport: 'gmail_api',
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', providerId: 'INBOX' },
          { id: 'SPAM', name: 'Spam', wellKnownName: 'junkemail', providerId: 'SPAM' },
        ], more: [] }
      },
      {
        id: 'im', email: 'me@imap.test', platform: 'imap', imapSmtpProfile: 'custom', authKind: 'password', mailTransport: 'imap',
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
          { id: 'Junk', name: 'Junk', wellKnownName: 'junkemail' },
        ], more: [] }
      }
      ${withOutlook ? `,{
        id: 'ol', email: 'me@outlook.test', platform: 'imap', imapSmtpProfile: 'outlook', authKind: 'oauth2', mailTransport: 'imap',
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
          { id: 'Junk Email', name: 'Junk Email', wellKnownName: 'junkemail' },
        ], more: [] }
      }` : ""}
    ];
    state.accountId = 'gm';
    state.folderId = 'INBOX';
    loadList = async () => {};
    renderReader = () => {};
    globalThis.__statuses = [];
    showStatus = (text, err) => globalThis.__statuses.push({ text, err: !!err });
    call = async (channel, payload) => {
      const ctl = globalThis.__ctl;
      if (channel === 'mail:listInboxRules') {
        ctl.listCalls.push(payload.accountId);
        const failMsg = ctl.failListByAccount[payload.accountId];
        if (failMsg) throw new Error(failMsg);
        if (payload.accountId === 'ol' && !ctl.outlookGranted) {
          return { api: false, backend: 'microsoft', accountId: 'ol', message: 'Grant Outlook rules access.', rules: [], destinations: [] };
        }
        const backend = payload.accountId === 'gm' ? 'gmail' : payload.accountId === 'ol' ? 'microsoft' : 'imap';
        return {
          api: true,
          backend,
          accountId: payload.accountId,
          rules: (ctl.rulesByAccount[payload.accountId] || []).slice(),
          destinations: [],
        };
      }
      if (channel === 'mail:grantRules') {
        if (payload.accountId === 'ol') ctl.outlookGranted = true;
        return { api: true };
      }
      if (channel === 'mail:saveInboxRule') {
        ctl.saveCalls.push(payload);
        const addr = String(payload.rule?.match?.from || '').toLowerCase();
        const rule = {
          id: 'rule-' + payload.accountId + '-' + addr,
          kind: 'block_sender',
          blockedSender: addr,
          match: { from: addr },
          actions: { trash: true, markRead: true },
          deduplicated: false,
        };
        (ctl.rulesByAccount[payload.accountId] ||= []).push(rule);
        return rule;
      }
      if (channel === 'mail:deleteInboxRule') {
        ctl.deleteCalls.push(payload);
        ctl.rulesByAccount[payload.accountId] = (ctl.rulesByAccount[payload.accountId] || []).filter(r => r.id !== payload.ruleId);
        return { id: payload.ruleId, deleted: true };
      }
      if (channel === 'mail:modifyMessageLabels') {
        return { id: payload.emailId, labelIds: payload.addLabelIds || [] };
      }
      return {};
    };
    window.morrowSpamBlock.wire({
      call: (...args) => call(...args),
      state,
      foldersOf,
      canonicalFolderRole,
      accountLabel,
      isLocalMail,
      isReaderWindow,
      contextAccountProof,
      openDialog,
      closeDialog,
      openBrain,
      showBrainPane,
      showStatus,
      loadList,
      beginRemovalRequest,
      finishRemoval,
      renderReader,
      invalidateReaderOpen,
      stampLabelIds,
      providerPayloadFor,
      providerLabelTree,
    });
  `);

  return { ui, window, document: window.document, ctl: stateControl };
}

test("Bug 1: allows @ inside complete double-quoted display names while rejecting spoofing, multi-address, delimiters, and CRLF", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const gmAccount = f.ui.run("state.accounts[0]");

  // Positive cases: complete quoted display names containing "@" and escaped quotes/backslashes
  const validInputs = [
    ['"ceo@example.com" <scammer@evil.com>', "scammer@evil.com"],
    ['  "ceo@example.com"  <Scammer@Evil.Com> ', "scammer@evil.com"],
    ['"ceo@example.com"<scammer@evil.com>', "scammer@evil.com"],
    ['"CEO \\"ceo@example.com\\"" <scammer@evil.com>', "scammer@evil.com"],
    ['"ceo@example.com\\\\" <scammer@evil.com>', "scammer@evil.com"],
    ['"CEO <ceo@example.com>" <scammer@evil.com>', "scammer@evil.com"],
    ['Team "ceo@example.com" <scammer@evil.com>', "scammer@evil.com"],
    ['"First" "Last@Other.Example" <scammer@evil.com>', "scammer@evil.com"],
  ];
  for (const [raw, expected] of validInputs) {
    assert.equal(api.normalizeBareEmail(raw), expected, `Expected normalizeBareEmail to accept: ${raw}`);
  }

  assert.equal(
    api.extractSenderAddress({ from: '"ceo@example.com" <scammer@evil.com>' }),
    "scammer@evil.com",
  );
  assert.equal(
    api.extractSenderAddress({ fromAddress: "", from: '"CEO \\"ceo@example.com\\"" <scammer@evil.com>' }),
    "scammer@evil.com",
  );
  assert.equal(
    api.extractSenderAddress({ fromAddress: "Real@Sender.Example", from: '"ceo@example.com" <spoof@bad.example>' }),
    "real@sender.example",
  );

  // Positive UI flow: Mark as spam + Also block + Block sender on quoted-@ phishing header
  const phishMsg = {
    id: "phish-1",
    accountId: "gm",
    folderId: "INBOX",
    from: '"ceo@example.com" <scammer@evil.com>',
  };
  const elig = api.blockEligibility(phishMsg, gmAccount);
  assert.equal(elig.allowed, true);
  assert.equal(elig.addr, "scammer@evil.com");

  api.openMarkAsSpamDialog(phishMsg);
  const checkbox = f.document.getElementById("spam-block-also");
  const alsoLabel = f.document.getElementById("spam-block-also-label");
  assert.equal(checkbox.disabled, false);
  assert.match(alsoLabel.textContent, /scammer@evil\.com/);
  checkbox.checked = true;
  checkbox.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  assert.match(f.document.getElementById("spam-block-preview-address").textContent, /scammer@evil\.com/);
  f.document.getElementById("spam-block-form").dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(f.ctl.saveCalls.length, 1);
  assert.equal(f.ctl.saveCalls[0].rule.match.from, "scammer@evil.com");

  // Spoofing own email in display name does not falsely trigger self-block; real self-email inside <> still triggers self-block
  const selfDisplayPhish = {
    id: "phish-self-display",
    accountId: "gm",
    folderId: "INBOX",
    from: '"me@gmail.test" <scammer2@evil.com>',
  };
  assert.equal(api.blockEligibility(selfDisplayPhish, gmAccount).allowed, true);
  assert.equal(api.blockEligibility(selfDisplayPhish, gmAccount).addr, "scammer2@evil.com");

  const realSelfSender = {
    id: "self-real",
    accountId: "gm",
    folderId: "INBOX",
    from: '"scammer@evil.com" <me@gmail.test>',
  };
  const selfElig = api.blockEligibility(realSelfSender, gmAccount);
  assert.equal(selfElig.allowed, false);
  assert.equal(selfElig.reason, api.SELF_BLOCK_MESSAGE);

  // Negative cases: unquoted @, unquoted multi-address, unclosed quotes, delimiters, CR/LF, invalid inner address
  const invalidInputs = [
    "ceo@example.com <scammer@evil.com>",
    "Alice ceo@example.com <scammer@evil.com>",
    "Alice <alice@example.com>, Bob <bob@example.com>",
    'alice@example.com, "ceo@example.com" <scammer@evil.com>',
    '"ceo@example.com" <fake@evil.com>, "other" <scammer@evil.com>',
    '"ceo@example.com", <scammer@evil.com>',
    '"ceo@example.com"; <scammer@evil.com>',
    '"ceo@example.com" ; <scammer@evil.com>',
    "Alice, Bob <scammer@evil.com>",
    "Alice; <scammer@evil.com>",
    '"ceo@example.com" other@evil.com <scammer@evil.com>',
    '"ceo@example.com" <fake@evil.com> <scammer@evil.com>',
    '"ceo@example.com" <<scammer@evil.com>>',
    '"ceo@example.com" <scammer@evil.com> extra',
    '"ceo@example.com <scammer@evil.com>',
    '"ceo@example.com\\" <scammer@evil.com>',
    '"CEO <scammer@evil.com>',
    '"ceo@example.com"\r\n <scammer@evil.com>',
    '"ceo@example.com\n" <scammer@evil.com>',
    '"ceo@example.com" <scammer@evil.com>\r\n',
    "scammer@evil.com\n",
    '"ceo@example.com" <"bad"@evil.com>',
    '"ceo@example.com" <a@b.com, c@d.com>',
    '"ceo@example.com" <bad@localhost>',
    '"ceo@example.com" <>',
  ];
  for (const bad of invalidInputs) {
    assert.equal(api.normalizeBareEmail(bad), "", `Expected normalizeBareEmail to reject: ${JSON.stringify(bad)}`);
  }
  assert.equal(api.extractSenderAddress({ from: "ceo@example.com <scammer@evil.com>" }), "");
  assert.equal(api.extractSenderAddress({ from: '"ceo@example.com\\" <scammer@evil.com>' }), "");
});

test("Bug 2: clicking #blocked-senders-refresh clears stale errors on success while preserving unblock/grant/add success notices", async t => {
  const f = setupFixture(t, { withOutlook: true });
  const api = f.window.morrowSpamBlock;
  const statusEl = f.document.getElementById("blocked-senders-status");
  const refreshBtn = f.document.getElementById("blocked-senders-refresh");

  f.document.getElementById("brain-blocked").hidden = false;

  // 1. Initial load fails -> stale error displayed
  f.ctl.failListByAccount.im = "IMAP connection failed";
  await api.loadBlockedSenders();
  assert.match(statusEl.textContent, /IMAP connection failed/);
  assert.equal(statusEl.classList.contains("error"), true);

  // 2. Refresh click when failure persists -> new error still surfaced
  f.ctl.failListByAccount.im = "Still offline";
  refreshBtn.click();
  await tick();
  assert.match(statusEl.textContent, /Still offline/);
  assert.equal(statusEl.classList.contains("error"), true);

  // 3. Refresh click when retry succeeds -> stale error and error class are cleared
  delete f.ctl.failListByAccount.im;
  refreshBtn.click();
  await tick();
  assert.equal(statusEl.textContent, "");
  assert.equal(statusEl.classList.contains("error"), false);
  assert.equal(f.document.querySelectorAll("#blocked-senders-list .blocked-sender-row").length, 1);

  // 4. Grant rules success message stays intact after internal loadBlockedSenders()
  const grantBtn = f.document.querySelector("#blocked-senders-grants button");
  assert.ok(grantBtn, "Expected Outlook grant button");
  grantBtn.click();
  await tick();
  assert.match(statusEl.textContent, /Granted rules access/);
  assert.equal(statusEl.classList.contains("error"), false);

  // 5. Manual add success message stays intact after internal loadBlockedSenders()
  f.document.getElementById("blocked-sender-add-account").value = "im";
  f.document.getElementById("blocked-sender-add-email").value = "added@spam.example";
  f.document.getElementById("blocked-sender-add-form").dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  f.document.getElementById("spam-block-form").dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.match(statusEl.textContent, /^Blocked added@spam\.example/);
  assert.equal(statusEl.classList.contains("error"), false);

  // 6. Unblock success message stays intact after internal loadBlockedSenders()
  const addedRow = [...f.document.querySelectorAll("#blocked-senders-list .blocked-sender-row")].find(r => r.textContent.includes("added@spam.example"));
  assert.ok(addedRow, "Expected newly added blocked sender row");
  addedRow.querySelector('button[data-action="unblock"]').click();
  await tick();
  assert.match(statusEl.textContent, /^Unblocked added@spam\.example/);
  assert.equal(statusEl.classList.contains("error"), false);
});

test("Bug 3: manual add calls loadBlockedSenders once while non-manual openBlockSenderDialog preserves active-pane refresh", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const blockedPane = f.document.getElementById("brain-blocked");
  const addAccount = f.document.getElementById("blocked-sender-add-account");
  const addEmail = f.document.getElementById("blocked-sender-add-email");
  const addForm = f.document.getElementById("blocked-sender-add-form");
  const dialogForm = f.document.getElementById("spam-block-form");
  const statusEl = f.document.getElementById("blocked-senders-status");

  blockedPane.hidden = false;
  await api.loadBlockedSenders();

  // Negative manual add paths: invalid email and cancel never call saveInboxRule or listInboxRules
  f.ctl.listCalls.length = 0;
  f.ctl.saveCalls.length = 0;
  addEmail.value = "not-an-email";
  addForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  assert.equal(statusEl.textContent, api.INVALID_EMAIL_MESSAGE);
  assert.equal(f.ctl.saveCalls.length, 0);
  assert.equal(f.ctl.listCalls.length, 0);

  addEmail.value = "newbad@evil.example";
  addForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  f.document.getElementById("spam-block-cancel").click();
  await tick();
  assert.equal(f.ctl.saveCalls.length, 0);
  assert.equal(f.ctl.listCalls.length, 0);

  // Positive: single manual add with blocked pane visible invokes mail:listInboxRules only once per account (2 total, not 4)
  addAccount.value = "gm";
  addEmail.value = "manual@evil.example";
  addForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  dialogForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(f.ctl.saveCalls.length, 1);
  assert.deepEqual(f.ctl.listCalls, ["gm", "im"]);
  assert.equal(addEmail.value, "");
  assert.match(statusEl.textContent, /^Blocked manual@evil\.example/);
  assert.equal(f.document.querySelectorAll("#blocked-senders-list .blocked-sender-row").length, 2);

  // Positive: non-manual entry (openBlockSenderFromMessage) while blocked pane IS visible still refreshes once
  f.ctl.listCalls.length = 0;
  f.ctl.saveCalls.length = 0;
  api.openBlockSenderFromMessage({
    id: "msg-from-list",
    accountId: "im",
    folderId: "INBOX",
    from: '"ceo@example.com" <msgblock@evil.example>',
  });
  dialogForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(f.ctl.saveCalls.length, 1);
  assert.deepEqual(f.ctl.listCalls, ["gm", "im"]);

  // Positive: non-manual entry while blocked pane is HIDDEN does not call mail:listInboxRules
  blockedPane.hidden = true;
  f.ctl.listCalls.length = 0;
  f.ctl.saveCalls.length = 0;
  api.openBlockSenderFromMessage({
    id: "msg-from-mail-view",
    accountId: "gm",
    folderId: "INBOX",
    from: "hiddenpane@evil.example",
  });
  dialogForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(f.ctl.saveCalls.length, 1);
  assert.deepEqual(f.ctl.listCalls, []);

  // Positive: manual add even if pane hidden in unit harness still reloads once (not 0 or 2)
  f.ctl.listCalls.length = 0;
  f.ctl.saveCalls.length = 0;
  addAccount.value = "gm";
  addEmail.value = "manual2@evil.example";
  addForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  dialogForm.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(f.ctl.saveCalls.length, 1);
  assert.deepEqual(f.ctl.listCalls, ["gm", "im"]);
});

test("V25-W1-B #9b: 1-click Mark as spam Undo toast handles dismiss, timeout, mailbox-change invalidation, outcome failures, and loadList isolation", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  f.ui.run(`
    const origCall = call;
    globalThis.__moveCalls = [];
    globalThis.__undoCalls = [];
    globalThis.__nextMoveResponse = null;
    globalThis.__nextUndoResponse = null;
    call = async (channel, payload) => {
      if (channel === 'mail:moveToFolder') {
        globalThis.__moveCalls.push(payload);
        if (globalThis.__nextMoveResponse) {
          const res = globalThis.__nextMoveResponse;
          globalThis.__nextMoveResponse = null;
          return res;
        }
        return { outcomes: [{ id: payload.emailId, status: 'completed' }] };
      }
      if (channel === 'mail:undoRemoval') {
        globalThis.__undoCalls.push(payload);
        if (globalThis.__nextUndoResponse) {
          const res = globalThis.__nextUndoResponse;
          globalThis.__nextUndoResponse = null;
          return res;
        }
        return { outcomes: [{ id: payload.actionIds?.[0] || payload.opIds?.[0], kind: 'undo', status: 'completed' }] };
      }
      return origCall(channel, payload);
    };
  `);

  const msg = { id: "im-undo-1", accountId: "im", folderId: "INBOX", from: '"ceo@example.com" <scammer@evil.com>' };
  await api.markAsSpamImmediate(msg, { undoTimeoutMs: 8000 });
  const toast = f.document.getElementById("spam-undo-toast");
  const undoBtn = f.document.getElementById("spam-undo-btn");
  const dismissBtn = f.document.getElementById("spam-undo-dismiss");
  assert.equal(toast.hidden, false);
  assert.equal(f.document.getElementById("spam-block-dialog").hasAttribute("open"), false);

  // Dismiss closes toast without triggering restore IPC
  dismissBtn.click();
  await tick();
  assert.equal(toast.hidden, true);
  assert.equal(api.getSpamUndoState().active, false);
  assert.equal(f.ui.run("globalThis.__moveCalls.length"), 1);

  // Connection change invalidates pending Undo safely
  f.ui.run("state.accounts[1].bodyEpoch = 1;");
  await api.markAsSpamImmediate(msg, { undoTimeoutMs: 8000 });
  assert.equal(toast.hidden, false);
  f.ui.run("state.accounts[1].bodyEpoch = 2;");
  undoBtn.click();
  await tick();
  assert.equal(toast.hidden, true);
  assert.equal(f.ui.run("globalThis.__moveCalls.length"), 2, "Stale connection must not execute moveToFolder restore");
  assert.match(f.ui.run("globalThis.__statuses.at(-1).text"), /mailbox changed/i);

  // Rust mailbox-state resolved-with-failed-outcome must not remove UI state or open Undo toast
  for (const status of ["failed", "not_attempted", "unknown"]) {
    f.ui.run(`
      state.emails = [{ id: 'im-fail-${status}', accountId: 'im', folderId: 'INBOX', fromAddress: 'bad@evil.com' }];
      state.email = state.emails[0];
      globalThis.__nextMoveResponse = {
        pending: [],
        outcomes: [{ id: 'im-fail-${status}', status: '${status}', error: 'Server rejected (${status})' }],
        opIds: [],
      };
    `);
    const failRes = await api.markAsSpamImmediate(f.ui.run("state.email"), { undoTimeoutMs: 8000 });
    assert.equal(failRes.moved, false);
    assert.equal(toast.hidden, true, `Outcome status=${status} must not open Undo toast`);
    assert.equal(f.ui.run("state.email?.id"), `im-fail-${status}`, `Outcome status=${status} must preserve open email`);
    assert.equal(f.ui.run("state.emails.length"), 1, `Outcome status=${status} must preserve list row`);
    const st = f.ui.run("globalThis.__statuses.at(-1)");
    assert.equal(st.err, true);
    assert.match(st.text, new RegExp(`Server rejected \\(${status}\\)`));
  }

  // Transient host.loadList() throw after successful move/Gmail spam must not swallow Undo toast
  f.ui.run(`
    const origLoadList = loadList;
    loadList = async () => { throw new Error('Transient list reload error'); };
    globalThis.__restoreLoadList = () => { loadList = origLoadList; };
  `);
  const imReloadRes = await api.markAsSpamImmediate({ id: "im-reload-err", accountId: "im", folderId: "INBOX", fromAddress: "s@evil.com" }, { undoTimeoutMs: 8000 });
  assert.equal(imReloadRes.moved, true);
  assert.equal(toast.hidden, false, "IMAP loadList failure must not swallow Undo toast");
  api.dismissSpamUndoToast();

  const gmReloadRes = await api.markAsSpamImmediate({ id: "gm-reload-err", accountId: "gm", folderId: "INBOX", fromAddress: "s@evil.com" }, { undoTimeoutMs: 8000 });
  assert.equal(gmReloadRes.moved, true);
  assert.equal(toast.hidden, false, "Gmail loadList failure must not swallow Undo toast");
  api.dismissSpamUndoToast();
  f.ui.run("globalThis.__restoreLoadList();");
});
