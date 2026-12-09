// Offline renderer/DOM checks for Mark as Spam, Block Sender & Blocked Senders.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

const spamBlockSource = fs.readFileSync(require.resolve("../renderer/spam-block.js"), "utf8");
const htmlSource = fs.readFileSync(require.resolve("../renderer/index.html"), "utf8");
const tick = () => new Promise(resolve => setTimeout(resolve, 10));

function setupFixture(t, { readerWindow = false } = {}) {
  const window = new JSDOM(htmlSource, { url: readerWindow ? "https://fixture.invalid/?role=reader" : "https://fixture.invalid" }).window;
  t.after(() => window.close());
  if (readerWindow) window.document.documentElement.dataset.window = "reader";
  window.HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
  window.HTMLDialogElement.prototype.close = function () { this.removeAttribute("open"); this.dispatchEvent(new window.Event("close")); };
  window.HTMLElement.prototype.scrollIntoView = function () {};
  window.confirm = () => true;
  window.morrow = {};
  const calls = [];
  const ui = renderer({ window, document: window.document, localStorage: window.localStorage, Event: window.Event, Node: window.Node, confirm: window.confirm });
  vm.runInContext(spamBlockSource, ui.context);
  ui.context.__calls = calls;
  ui.run(`
    state.accounts = [
      {
        id: 'gm', email: 'me@gmail.test', platform: 'imap', imapSmtpProfile: 'gmail', authKind: 'oauth2', mailTransport: 'gmail_api',
        sendAsJson: JSON.stringify([{ email: 'alias-me@gmail.test' }]),
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', providerId: 'INBOX' },
          { id: '[Gmail]/All Mail', name: 'All Mail', wellKnownName: 'all', providerId: '__gmail_all__' },
          { id: 'Label_News', name: 'News', providerId: 'Label_News' },
          { id: 'SPAM', name: 'Spam', wellKnownName: 'junkemail', providerId: 'SPAM' },
          { id: 'SENT', name: 'Sent', wellKnownName: 'sentitems', providerId: 'SENT' },
        ], more: [] }
      },
      {
        id: 'im-nojunk', email: 'me@imap.test', imapUsername: 'login@imap.test', platform: 'imap', imapSmtpProfile: 'custom', authKind: 'password', mailTransport: 'imap',
        folders: { primary: [
          { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
          { id: 'Trash', name: 'Trash', wellKnownName: 'deleteditems' },
        ], more: [] }
      }
    ];
    state.accountId = 'gm';
    state.folderId = 'INBOX';
    loadList = async () => {};
    renderReader = () => {};
    globalThis.__statuses = [];
    showStatus = (text, err) => globalThis.__statuses.push({ text, err: !!err });
    call = async (channel, payload) => {
      globalThis.__calls.push({ channel, payload });
      if (channel === 'mail:moveToFolder' && payload.accountId === 'im-nojunk' && payload.targetWellKnown === 'junkemail') {
        const err = new Error(window.morrowSpamBlock.NO_JUNK_FOLDER_MESSAGE);
        err.code = 'no_junk_folder';
        throw err;
      }
      if (channel === 'mail:listInboxRules') {
        if (payload.accountId === 'gm') {
          return {
            api: true, backend: 'gmail', accountId: 'gm',
            rules: [
              { id: 'g-blk', kind: 'block_sender', blockedSender: 'spammer@coldleads.example', match: { from: 'spammer@coldleads.example' }, actions: { trash: true, markRead: true } },
              { id: 'g-gen', kind: 'general', name: 'Receipts', match: { from: 'billing@vendor.example' }, actions: { trash: true } },
            ],
            destinations: [],
          };
        }
        return {
          api: true, backend: 'imap', accountId: 'im-nojunk',
          rules: [
            { id: 'i-blk', kind: 'block_sender', name: 'Blocked sender: noisy@dir.example', blockedSender: 'noisy@dir.example', match: { from: 'noisy@dir.example' }, actions: { trash: true, markRead: true } },
          ],
          destinations: [],
        };
      }
      if (channel === 'mail:saveInboxRule') {
        return { id: 'new-rule-1', kind: 'block_sender', blockedSender: payload.rule.match.from, deduplicated: false };
      }
      if (channel === 'mail:deleteInboxRule') return { id: payload.ruleId, deleted: true };
      return { id: payload.emailId, labelIds: payload.addLabelIds || [] };
    };
    window.morrowSpamBlock.wire({
      call, state, foldersOf, canonicalFolderRole, accountLabel, isLocalMail, isReaderWindow,
      contextAccountProof, openDialog, closeDialog, openBrain, showBrainPane, showStatus, loadList,
      beginRemovalRequest, finishRemoval, renderReader, invalidateReaderOpen, stampLabelIds,
      providerPayloadFor, providerLabelTree, showGmailSpamUndo: (text, plan) => { globalThis.__gmailUndo = { text, plan }; },
    });
    wireOrganize();
  `);
  return { ui, window, document: window.document, calls };
}

test("spam-block.js avoids innerHTML, normalizes bare email addresses, and enforces self-block", async t => {
  assert.equal(spamBlockSource.includes("innerHTML"), false, "spam-block.js must never use innerHTML");
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  assert.equal(api.normalizeBareEmail("  Sales Team <Promo@ColdLeads.Example> "), "promo@coldleads.example");
  assert.equal(api.normalizeBareEmail("bad user@example.com OR from:x"), "");
  assert.equal(api.extractSenderAddress({ from: "Display <spoof@bad.example>", fromAddress: "Real@Sender.Example" }), "real@sender.example");
  assert.equal(api.isSelfBlock("ALIAS-ME@GMAIL.TEST", f.ui.run("state.accounts")), true);
  assert.equal(api.isSelfBlock("login@imap.test", f.ui.run("state.accounts")), true);
  assert.equal(api.isSelfBlock("external@partner.example", f.ui.run("state.accounts")), false);
  const draftCheck = api.spamEligibility({ id: "d1", accountId: "gm", folderId: "INBOX", isDraft: true }, f.ui.run("state.accounts[0]"));
  assert.equal(draftCheck.allowed, false);
  const sentCheck = api.spamEligibility({ id: "s1", accountId: "gm", folderId: "SENT" }, f.ui.run("state.accounts[0]"));
  assert.equal(sentCheck.allowed, false);
});

test("Gmail Mark as Spam preserves All Mail exclusion and IMAP missing Junk fails non-destructively", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const gmailMsg = { id: "m-gm", accountId: "gm", folderId: "Label_News", fromAddress: "promo@cold.example" };
  await api.performMarkAsSpam(gmailMsg);
  const labelCall = f.calls.find(c => c.channel === "mail:modifyMessageLabels");
  assert.deepEqual(Array.from(labelCall.payload.addLabelIds), ["SPAM"]);
  assert.deepEqual(Array.from(labelCall.payload.removeLabelIds), ["INBOX", "Label_News"]);
  assert.equal(labelCall.payload.removeLabelIds.includes("__gmail_all__"), false);
  assert.deepEqual(Array.from(f.ui.run("globalThis.__gmailUndo.plan.addLabelIds")), ["INBOX", "Label_News"]);

  const imapMsg = { id: "m-im", accountId: "im-nojunk", folderId: "INBOX", fromAddress: "promo@cold.example" };
  await assert.rejects(() => api.performMarkAsSpam(imapMsg), /no Spam or Junk folder/);
  assert.equal(f.calls.some(c => c.channel === "mail:delete"), false, "missing Junk folder must never fall back to delete");
});

test("Blocked Senders isolates block_sender rules from general rules and Automation tab decorates them", async t => {
  const f = setupFixture(t);
  await f.window.morrowSpamBlock.loadBlockedSenders();
  const rows = [...f.document.querySelectorAll("#blocked-senders-list .blocked-sender-row")];
  assert.equal(rows.length, 2);
  assert.deepEqual(rows.map(r => r.querySelector(".blocked-sender-email").textContent), ["noisy@dir.example", "spammer@coldleads.example"]);
  assert.equal(f.document.getElementById("blocked-senders-list").textContent.includes("billing@vendor.example"), false, "general rule must never appear in Blocked Senders");

  f.ui.run(`
    inboxRulesAccountId = 'gm';
    inboxRulesState = { api: true, backend: 'gmail', accountId: 'gm', destinations: [], rules: [
      { id: 'g-blk', kind: 'block_sender', name: '', blockedSender: 'spammer@coldleads.example', match: { from: 'spammer@coldleads.example' }, actions: { trash: true } },
      { id: 'g-gen', kind: 'general', name: 'Receipts', match: { from: 'billing@vendor.example' }, actions: { trash: true } }
    ] };
    paintInboxRules();
  `);
  const ruleRows = [...f.document.querySelectorAll("#inbox-rules-list .inbox-rule-row")];
  assert.equal(ruleRows.length, 2);
  assert.equal(ruleRows[0].querySelector(".rule-kind-badge")?.textContent, "Blocked sender");
  assert.deepEqual([...ruleRows[0].querySelectorAll("button")].map(b => b.textContent), ["Manage in Blocked Senders", "Delete"]);
  assert.deepEqual([...ruleRows[1].querySelectorAll("button")].map(b => b.textContent), ["Edit", "Delete"]);
});

test("Independent reader window hides Block sender menu item and checkbox while keeping Mark as spam", async t => {
  const f = setupFixture(t, { readerWindow: true });
  f.ui.run(`
    state.emails = [{ id: 'r1', accountId: 'gm', folderId: 'INBOX', from: 'Sender <a@b.example>', fromAddress: 'a@b.example', subject: 'Reader msg' }];
    state.email = state.emails[0];
    openOrganizeMenu(state.email, 20, 20);
  `);
  await tick();
  const labels = [...f.document.querySelectorAll('#organize-menu [role="menuitem"]')].map(n => n.textContent);
  assert.equal(labels.includes("Mark as spam…"), true);
  assert.equal(labels.includes("Block sender…"), false, "Window::Reader must hide Block sender");
  f.window.morrowSpamBlock.openMarkAsSpamDialog(f.ui.run("state.email"));
  assert.equal(f.document.getElementById("spam-block-check-wrap").hidden, true);
  assert.equal(f.document.getElementById("spam-block-reader-note").hidden, false);
});
