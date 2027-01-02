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
      call: (...args) => call(...args), state, foldersOf, canonicalFolderRole, accountLabel, isLocalMail, isReaderWindow,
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
  assert.equal(api.normalizeBareEmail('"ceo@example.com" <Scammer@Evil.Example>'), "scammer@evil.example");
  assert.equal(api.normalizeBareEmail('"CEO \\"ceo@example.com\\"" <Scammer@Evil.Example>'), "scammer@evil.example");
  assert.equal(api.normalizeBareEmail("ceo@example.com <scammer@evil.example>"), "");
  assert.equal(api.normalizeBareEmail('"ceo@example.com"; <scammer@evil.example>'), "");
  assert.equal(api.normalizeBareEmail("bad user@example.com OR from:x"), "");
  assert.equal(api.extractSenderAddress({ from: "Display <spoof@bad.example>", fromAddress: "Real@Sender.Example" }), "real@sender.example");
  assert.equal(api.extractSenderAddress({ from: '"ceo@example.com" <scammer@evil.example>' }), "scammer@evil.example");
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
  assert.equal(labels.includes("Mark as spam"), true);
  assert.equal(labels.includes("Block sender…"), false, "Window::Reader must hide Block sender");
  const markSpamItem = [...f.document.querySelectorAll('#organize-menu [role="menuitem"]')].find(n => n.textContent === "Mark as spam");
  assert.equal(markSpamItem?.getAttribute("aria-haspopup"), null, "1-click Mark as spam menu item must not claim aria-haspopup=dialog");
  f.window.morrowSpamBlock.openMarkAsSpamDialog(f.ui.run("state.email"));
  assert.equal(f.document.getElementById("spam-block-check-wrap").hidden, true);
  assert.equal(f.document.getElementById("spam-block-reader-note").hidden, false);
});

test("V25-W1-B #9b: 1-click Mark as spam runs without modal, supports 8s Undo restore (Gmail & IMAP), handles timeout and no-Junk errors", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  assert.equal(api.SPAM_UNDO_TIMEOUT_MS, 8000, "Default spam Undo timeout must be 8000ms");

  // Add an IMAP account with a real Junk folder
  f.ui.run(`
    state.accounts.push({
      id: 'im-junk', email: 'me@imap-junk.test', imapUsername: 'me@imap-junk.test', platform: 'imap', imapSmtpProfile: 'custom', authKind: 'password', mailTransport: 'imap',
      bodyEpoch: 1, imapSmtpCustom: { imap: { host: 'imap.fixture.invalid', port: 993, tls: true }, smtp: { host: 'smtp.fixture.invalid', port: 465, tls: true } },
      folders: { primary: [
        { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
        { id: 'Junk', name: 'Junk', wellKnownName: 'junkemail' },
      ], more: [] }
    });
  `);

  const dialog = f.document.getElementById("spam-block-dialog");

  // 1. Reader Mark as spam button triggers 1-click Gmail spam move (no modal) + 8s Undo toast -> Undo restores INBOX & Label_News
  const gmMsg = { id: "m-1click-gm", accountId: "gm", folderId: "Label_News", fromAddress: "promo@cold.example" };
  const bar = f.document.createElement("div");
  api.appendReaderButtons(bar, gmMsg, {
    readerButton: (action, label, onClick) => {
      const btn = f.document.createElement("button");
      btn.dataset.action = action;
      btn.textContent = label;
      btn.addEventListener("click", onClick);
      return btn;
    },
  });
  const markBtn = bar.querySelector('button[data-action="mark-spam"]');
  assert.ok(markBtn, "Reader bar must render Mark as spam button");
  assert.equal(markBtn.getAttribute("aria-haspopup"), null, "1-click Mark as spam button must not set aria-haspopup=dialog");

  f.calls.length = 0;
  markBtn.click();
  await tick();
  assert.equal(dialog.hasAttribute("open"), false, "1-click Mark as spam must not open confirmation modal");
  const moveCall = f.calls.find(c => c.channel === "mail:modifyMessageLabels");
  assert.ok(moveCall, "1-click Mark as spam must call mail:modifyMessageLabels");
  assert.deepEqual(Array.from(moveCall.payload.addLabelIds), ["SPAM"]);
  assert.deepEqual(Array.from(moveCall.payload.removeLabelIds), ["INBOX", "Label_News"]);

  const toast = f.document.getElementById("spam-undo-toast");
  const undoBtn = f.document.getElementById("spam-undo-btn");
  assert.ok(toast && !toast.hidden, "8s Undo toast must be visible after 1-click Mark as spam");
  assert.equal(toast.querySelectorAll("[style]").length, 0, "Undo toast must contain zero inline style attributes");
  assert.match(f.document.getElementById("spam-undo-text").textContent, /Marked as spam/);
  assert.match(undoBtn.textContent, /^Undo \([78]s\)$/);
  const undoState = api.getSpamUndoState();
  assert.equal(undoState.active, true);
  assert.equal(undoState.timeoutMs, 8000);

  // Click Undo within 8s -> restores INBOX + Label_News and removes SPAM with 0 confirmation modal
  undoBtn.click();
  await tick();
  assert.equal(toast.hidden, true, "Toast must hide after Undo completes");
  assert.equal(api.getSpamUndoState().active, false);
  const labelCalls = f.calls.filter(c => c.channel === "mail:modifyMessageLabels");
  assert.equal(labelCalls.length, 2);
  assert.deepEqual(Array.from(labelCalls[1].payload.addLabelIds), ["INBOX", "Label_News"]);
  assert.deepEqual(Array.from(labelCalls[1].payload.removeLabelIds), ["SPAM"]);

  // 2. Organize menu 1-click Mark as spam on IMAP (with Junk) -> mail:moveToFolder -> Undo moves back to INBOX
  f.calls.length = 0;
  f.ui.run(`
    state.emails = [{ id: 'm-1click-im', accountId: 'im-junk', folderId: 'INBOX', fromAddress: 'spam@bulk.example', subject: 'Bulk' }];
    state.email = state.emails[0];
    openOrganizeMenu(state.email, 20, 20);
  `);
  await tick();
  const menuItems = [...f.document.querySelectorAll('#organize-menu [role="menuitem"]')];
  const spamMenuBtn = menuItems.find(n => n.textContent === "Mark as spam");
  const blockMenuBtn = menuItems.find(n => n.textContent === "Block sender…");
  assert.ok(spamMenuBtn, "Organize menu must include 1-click Mark as spam");
  assert.ok(blockMenuBtn, "Organize menu must retain Block sender…");
  assert.equal(blockMenuBtn.getAttribute("aria-haspopup"), "dialog", "Block sender… must keep aria-haspopup=dialog");

  spamMenuBtn.click();
  await tick();
  assert.equal(dialog.hasAttribute("open"), false, "Organize menu Mark as spam must not open modal");
  const imapMove = f.calls.find(c => c.channel === "mail:moveToFolder");
  assert.ok(imapMove);
  assert.equal(imapMove.payload.targetFolderId, "Junk");
  assert.equal(imapMove.payload.targetWellKnown, "junkemail");
  assert.equal(toast.hidden, false);

  undoBtn.click();
  await tick();
  const imapMoves = f.calls.filter(c => c.channel === "mail:moveToFolder");
  assert.equal(imapMoves.length, 2);
  assert.equal(imapMoves[1].payload.folderId, "Junk");
  assert.equal(imapMoves[1].payload.targetFolderId, "INBOX");
  assert.equal(imapMoves[1].payload.targetWellKnown, "inbox");
  assert.equal(toast.hidden, true);

  // 3. IMAP without Junk folder -> non-destructive error notice, no modal, no delete, no Undo toast
  f.calls.length = 0;
  const noJunkMsg = { id: "m-nojunk-1click", accountId: "im-nojunk", folderId: "INBOX", fromAddress: "promo@cold.example" };
  const noJunkRes = await api.markAsSpamImmediate(noJunkMsg);
  assert.equal(noJunkRes.moved, false);
  assert.equal(dialog.hasAttribute("open"), false);
  assert.equal(toast.hidden, true, "Failed Mark as spam must not show Undo toast");
  assert.equal(f.calls.some(c => c.channel === "mail:delete"), false);
  const lastStatus = f.ui.run("globalThis.__statuses.at(-1)");
  assert.equal(lastStatus.err, true);
  assert.match(lastStatus.text, /no Spam or Junk folder/);

  // 4. Undo timeout expiry auto-hides toast and makes late Undo click a no-op
  f.calls.length = 0;
  await api.markAsSpamImmediate({ id: "m-expire", accountId: "gm", folderId: "INBOX", fromAddress: "promo@cold.example" }, { undoTimeoutMs: 50 });
  assert.equal(toast.hidden, false);
  assert.equal(api.getSpamUndoState().active, true);
  await new Promise(resolve => setTimeout(resolve, 90));
  assert.equal(toast.hidden, true, "Undo toast must auto-hide after timeout");
  assert.equal(api.getSpamUndoState().active, false);
  undoBtn.click();
  await tick();
  assert.equal(f.calls.filter(c => c.channel === "mail:modifyMessageLabels").length, 1, "Expired toast must not trigger restore IPC");

  // 5. Block sender… retains explicit dialog and self-address guard
  f.ui.run(`
    state.accounts[0].bodyEpoch = 1;
    state.emails = [{ id: 'm-blk', accountId: 'gm', folderId: 'INBOX', fromAddress: 'promo@cold.example', subject: 'Promo' }];
    state.email = state.emails[0];
    openOrganizeMenu(state.email, 20, 20);
  `);
  await tick();
  [...f.document.querySelectorAll('#organize-menu [role="menuitem"]')].find(n => n.textContent === "Block sender…").click();
  await tick();
  assert.equal(dialog.hasAttribute("open"), true, "Block sender… must still open confirmation dialog");
  dialog.close();
});

test("V25-W1-B #9b Rust mailbox-state contract: outcomes check, mail:undoRemoval fast-path, reader fallback, and Undo failure reporting", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const spamBlockCss = fs.readFileSync(require.resolve("../renderer/spam-block.css"), "utf8");
  assert.match(spamBlockCss, /body:has\([\s\S]*#notice:not\(\.is-dismissing\)[\s\S]*\.spam-undo-toast\s*\{\s*bottom:\s*72px;/, "CSS must lift .spam-undo-toast above visible #notice");

  f.ui.run(`
    state.accounts.push({
      id: 'im-rust', email: 'me@imap-rust.test', imapUsername: 'me@imap-rust.test', platform: 'imap', imapSmtpProfile: 'custom', authKind: 'password', mailTransport: 'imap',
      folders: { primary: [
        { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
        { id: 'Junk', name: 'Junk', wellKnownName: 'junkemail' },
      ], more: [] }
    });
    const origCall = call;
    globalThis.__moveRes = null;
    globalThis.__undoRes = null;
    call = async (channel, payload) => {
      globalThis.__calls.push({ channel, payload });
      if (channel === 'mail:moveToFolder' && globalThis.__moveRes) {
        const res = globalThis.__moveRes;
        globalThis.__moveRes = null;
        return res;
      }
      if (channel === 'mail:undoRemoval') {
        const res = globalThis.__undoRes || { outcomes: [{ id: payload.actionIds?.[0] || payload.opIds?.[0], kind: 'undo', status: 'completed' }] };
        globalThis.__undoRes = null;
        return res;
      }
      return origCall(channel, payload);
    };
  `);

  // (i) mail:moveToFolder resolves with outcomes:[{status:"failed", error}] -> preserves state.email/emails, no Undo toast, err=true
  f.calls.length = 0;
  f.ui.run(`
    state.emails = [{ id: 'm-rust-fail', accountId: 'im-rust', folderId: 'INBOX', fromAddress: 'x@bad.example' }];
    state.email = state.emails[0];
    globalThis.__moveRes = { pending: [], outcomes: [{ id: 'm-rust-fail', status: 'failed', error: 'Mailbox read-only' }], opIds: [] };
  `);
  const failRes = await api.markAsSpamImmediate(f.ui.run("state.email"));
  assert.equal(failRes.moved, false);
  const toastBeforeSuccess = f.document.getElementById("spam-undo-toast");
  assert.ok(!toastBeforeSuccess || toastBeforeSuccess.hidden, "Failed outcomes must not show Undo toast");
  assert.equal(f.ui.run("state.email?.id"), "m-rust-fail");
  assert.equal(f.ui.run("state.emails.length"), 1);
  assert.equal(f.ui.run("globalThis.__statuses.at(-1).err"), true);
  assert.match(f.ui.run("globalThis.__statuses.at(-1).text"), /Mailbox read-only/);

  // (ii-a) Main window pending[0].actionId -> Undo calls mail:undoRemoval({ actionIds: [actionId] })
  f.calls.length = 0;
  f.ui.run(`
    state.emails = [{ id: 'm-rust-act', accountId: 'im-rust', folderId: 'INBOX', fromAddress: 'x@bad.example' }];
    state.email = state.emails[0];
    globalThis.__moveRes = { pending: [{ actionId: 'act-9001' }], outcomes: [{ id: 'm-rust-act', status: 'accepted' }], opIds: [] };
  `);
  const actRes = await api.markAsSpamImmediate(f.ui.run("state.email"));
  assert.equal(actRes.moved, true);
  const toast = f.document.getElementById("spam-undo-toast");
  const undoBtn = f.document.getElementById("spam-undo-btn");
  assert.ok(toast && !toast.hidden, "Undo toast must be visible");
  assert.equal(f.ui.run("state.email"), null);
  assert.equal(f.ui.run("state.emails.length"), 0);
  undoBtn.click();
  await tick();
  const undoActCall = f.calls.find(c => c.channel === "mail:undoRemoval");
  assert.ok(undoActCall, "Main window with pending[0].actionId must call mail:undoRemoval");
  assert.deepEqual(Array.from(undoActCall.payload.actionIds), ["act-9001"]);
  assert.equal(f.calls.filter(c => c.channel === "mail:moveToFolder").length, 1, "Must not fall back to mail:moveToFolder when mail:undoRemoval runs");
  assert.equal(f.ui.run("globalThis.__statuses.at(-1).err"), false);
  assert.match(f.ui.run("globalThis.__statuses.at(-1).text"), /Moved back to Inbox/);

  // (ii-b) Main window opIds[0] (no actionId) -> Undo calls mail:undoRemoval({ opIds: [opId] })
  f.calls.length = 0;
  f.ui.run(`
    state.emails = [{ id: 'm-rust-op', accountId: 'im-rust', folderId: 'INBOX', fromAddress: 'x@bad.example' }];
    state.email = state.emails[0];
    globalThis.__moveRes = { pending: [], outcomes: [{ id: 'm-rust-op', status: 'completed', opId: 'op-777' }], opIds: ['op-777'] };
  `);
  await api.markAsSpamImmediate(f.ui.run("state.email"));
  undoBtn.click();
  await tick();
  const undoOpCall = f.calls.find(c => c.channel === "mail:undoRemoval");
  assert.ok(undoOpCall, "Main window with opIds[0] must call mail:undoRemoval");
  assert.deepEqual(Array.from(undoOpCall.payload.opIds), ["op-777"]);

  // (iii) Undo returns outcomes:[{status:"failed", error}] -> reports err=true and never claims Moved back to …
  f.calls.length = 0;
  f.ui.run(`
    state.emails = [{ id: 'm-rust-undofail', accountId: 'im-rust', folderId: 'INBOX', fromAddress: 'x@bad.example' }];
    state.email = state.emails[0];
    globalThis.__moveRes = { pending: [{ actionId: 'act-fail-1' }], outcomes: [{ id: 'm-rust-undofail', status: 'accepted' }], opIds: [] };
    globalThis.__undoRes = { pending: [], outcomes: [{ id: 'm-rust-undofail', actionId: 'act-fail-1', status: 'failed', error: 'This Undo is no longer available.' }] };
  `);
  await api.markAsSpamImmediate(f.ui.run("state.email"));
  undoBtn.click();
  await tick();
  assert.equal(toast.hidden, true);
  const undoFailStatus = f.ui.run("globalThis.__statuses.at(-1)");
  assert.equal(undoFailStatus.err, true);
  assert.match(undoFailStatus.text, /This Undo is no longer available/);
  assert.equal(/Moved back to/i.test(undoFailStatus.text), false, "Failed Undo must never show Moved back to …");

  // (iv) Window::Reader does not call mail:undoRemoval (not allowlisted) and falls back to mail:moveToFolder while checking outcomes
  const r = setupFixture(t, { readerWindow: true });
  r.ui.run(`
    state.accounts.push({
      id: 'im-rdr', email: 'me@imap-rdr.test', imapUsername: 'me@imap-rdr.test', platform: 'imap', imapSmtpProfile: 'custom', authKind: 'password', mailTransport: 'imap',
      folders: { primary: [
        { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox' },
        { id: 'Junk', name: 'Junk', wellKnownName: 'junkemail' },
      ], more: [] }
    });
    const origCall = call;
    globalThis.__rdrMoveCount = 0;
    call = async (channel, payload) => {
      globalThis.__calls.push({ channel, payload });
      if (channel === 'mail:moveToFolder') {
        globalThis.__rdrMoveCount += 1;
        if (globalThis.__rdrMoveCount === 1) {
          return { pending: [{ actionId: 'act-rdr-1' }], outcomes: [{ id: payload.emailId, status: 'accepted' }], opIds: ['op-rdr-1'] };
        }
        return { outcomes: [{ id: payload.emailId, status: 'failed', error: 'Reader undo rejected' }] };
      }
      return origCall(channel, payload);
    };
  `);
  const rdrMsg = { id: "m-rdr-1", accountId: "im-rdr", folderId: "INBOX", fromAddress: "x@bad.example" };
  await r.window.morrowSpamBlock.markAsSpamImmediate(rdrMsg);
  r.document.getElementById("spam-undo-btn").click();
  await tick();
  assert.equal(r.calls.some(c => c.channel === "mail:undoRemoval"), false, "Window::Reader must never invoke mail:undoRemoval");
  assert.equal(r.calls.filter(c => c.channel === "mail:moveToFolder").length, 2, "Window::Reader must fall back to mail:moveToFolder");
  const rdrFailStatus = r.ui.run("globalThis.__statuses.at(-1)");
  assert.equal(rdrFailStatus.err, true);
  assert.match(rdrFailStatus.text, /Reader undo rejected/);
  assert.equal(/Moved back to/i.test(rdrFailStatus.text), false);
});

test("submitSpamBlockDialog restricts no-Junk notice to isImapNoJunk && !moveError and never masks moveError", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const dialog = f.document.getElementById("spam-block-dialog");
  const form = f.document.getElementById("spam-block-form");
  const checkbox = f.document.getElementById("spam-block-also");
  const statusEl = f.document.getElementById("spam-block-status");

  // 1. IMAP without Junk folder + Also block succeeds without moveError -> non-destructive no-Junk notice
  const noJunkMsg = { id: "im-1", accountId: "im-nojunk", folderId: "INBOX", fromAddress: "sender1@cold.example" };
  api.openMarkAsSpamDialog(noJunkMsg);
  checkbox.checked = true;
  checkbox.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), false);
  const noJunkStatus = f.ui.run("globalThis.__statuses.at(-1)");
  assert.equal(noJunkStatus.err, false);
  assert.match(noJunkStatus.text, /no Spam or Junk folder/);

  // 2. Gmail moveError + Also block succeeds -> must keep dialog open and surface moveError (never claim missing Junk folder)
  f.ui.run(`
    globalThis.__mode = 'move-fail-block-ok';
    const origCall = call;
    call = async (channel, payload) => {
      if (globalThis.__mode === 'move-fail-block-ok' && channel === 'mail:modifyMessageLabels') {
        throw new Error('Transient Gmail move failure');
      }
      if (globalThis.__mode === 'both-fail' && channel === 'mail:modifyMessageLabels') {
        throw new Error('Move timeout error');
      }
      if (globalThis.__mode === 'both-fail' && channel === 'mail:saveInboxRule') {
        throw new Error('Rules quota reached');
      }
      return origCall(channel, payload);
    };
  `);
  const gmMsg = { id: "gm-1", accountId: "gm", folderId: "INBOX", fromAddress: "sender2@cold.example" };
  api.openMarkAsSpamDialog(gmMsg);
  checkbox.checked = true;
  checkbox.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), true, "dialog must remain open when moveError occurs");
  assert.match(statusEl.textContent, /Transient Gmail move failure/);
  assert.equal(/no Spam or Junk folder/.test(statusEl.textContent), false);
  const moveErrStatus = f.ui.run("globalThis.__statuses.at(-1)");
  assert.equal(moveErrStatus.err, true);
  assert.match(moveErrStatus.text, /Transient Gmail move failure/);
  assert.equal(/no Spam or Junk folder/.test(moveErrStatus.text), false);

  // 3. Both moveError and blockError occur -> status preserves both errors without masking moveError
  f.ui.run("globalThis.__mode = 'both-fail';");
  api.openMarkAsSpamDialog(gmMsg);
  checkbox.checked = true;
  checkbox.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), true);
  assert.match(statusEl.textContent, /Move timeout error/);
  assert.match(statusEl.textContent, /Rules quota reached/);
  const bothErrStatus = f.ui.run("globalThis.__statuses.at(-1)");
  assert.equal(bothErrStatus.err, true);
  assert.match(bothErrStatus.text, /Move timeout error/);
  assert.match(bothErrStatus.text, /Rules quota reached/);
});

test("spam-block dialog blocks Escape/cancel while busy, cleans up on close, and guards async completion across sessions", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const dialog = f.document.getElementById("spam-block-dialog");
  const form = f.document.getElementById("spam-block-form");
  const checkbox = f.document.getElementById("spam-block-also");
  const confirmBtn = f.document.getElementById("spam-block-confirm");
  const cancelBtn = f.document.getElementById("spam-block-cancel");
  const alsoLabel = f.document.getElementById("spam-block-also-label");
  const statusEl = f.document.getElementById("spam-block-status");

  let appBubbleCancelHits = 0;
  dialog.addEventListener("cancel", () => { appBubbleCancelHits += 1; });

  // 1. Idle cancel closes dialog and clears session state
  const msg1 = { id: "m1", accountId: "gm", folderId: "INBOX", fromAddress: "first@cold.example" };
  api.openMarkAsSpamDialog(msg1);
  checkbox.checked = true;
  checkbox.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  const idleCancel = new f.window.Event("cancel", { bubbles: false, cancelable: true });
  dialog.dispatchEvent(idleCancel);
  assert.equal(idleCancel.defaultPrevented, true);
  assert.equal(dialog.hasAttribute("open"), false);
  assert.equal(checkbox.checked, false);

  // 2. Busy Escape/cancel cannot bypass lock while async submit is in-flight
  f.ui.run(`
    globalThis.__pendingMove = null;
    const prevCall = call;
    call = (channel, payload) => {
      if (channel === 'mail:modifyMessageLabels') {
        return new Promise((resolve, reject) => {
          globalThis.__pendingMove = { resolve, reject, payload };
        });
      }
      return prevCall(channel, payload);
    };
  `);

  api.openMarkAsSpamDialog(msg1);
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  assert.equal(confirmBtn.disabled, true);
  assert.equal(cancelBtn.disabled, true);

  const busyCancel = new f.window.Event("cancel", { bubbles: false, cancelable: true });
  dialog.dispatchEvent(busyCancel);
  assert.equal(busyCancel.defaultPrevented, true);
  assert.equal(dialog.hasAttribute("open"), true, "busy cancel must not close dialog");
  assert.equal(appBubbleCancelHits, 0, "capture cancel handler must prevent fallback bubble cancel");
  cancelBtn.click();
  assert.equal(dialog.hasAttribute("open"), true, "busy cancel button click must not close dialog");

  // 3. Closing externally and opening session s2 must stay responsive and ignore late s1 resolution
  dialog.close();
  assert.equal(dialog.hasAttribute("open"), false);

  const msg2 = { id: "m2", accountId: "gm", folderId: "INBOX", fromAddress: "second@cold.example" };
  api.openMarkAsSpamDialog(msg2);
  assert.equal(dialog.hasAttribute("open"), true);
  assert.equal(confirmBtn.disabled, false, "new session must not inherit old session busy state");
  assert.match(alsoLabel.textContent, /second@cold\.example/);

  f.ui.run("globalThis.__pendingMove.resolve({ id: 'm1', labelIds: ['SPAM'] })");
  await tick();
  assert.equal(dialog.hasAttribute("open"), true, "late s1 resolve must not close active s2 dialog");
  assert.match(alsoLabel.textContent, /second@cold\.example/);
  assert.equal(statusEl.textContent, "");
  assert.equal(confirmBtn.disabled, false);

  // 4. Re-open s1, start submit, switch to s2, reject s1 -> must not clobber s2 status or close s2
  dialog.close();
  api.openMarkAsSpamDialog(msg1);
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  const rejectHandle = f.ui.run("globalThis.__pendingMove");
  api.openMarkAsSpamDialog(msg2);
  rejectHandle.reject(new Error("Stale s1 failure"));
  await tick();
  assert.equal(dialog.hasAttribute("open"), true);
  assert.equal(statusEl.textContent, "", "late s1 rejection must not overwrite active s2 status");
  assert.equal(confirmBtn.disabled, false);
});

test("Blocked Senders refresh clears stale errors and manual add reloads rules once", async t => {
  const f = setupFixture(t);
  const blockedPane = f.document.getElementById("brain-blocked");
  const statusEl = f.document.getElementById("blocked-senders-status");
  blockedPane.hidden = false;

  f.ui.run(`
    globalThis.__failListOnce = true;
    const origCall = call;
    call = async (channel, payload) => {
      if (channel === 'mail:listInboxRules' && globalThis.__failListOnce && payload.accountId === 'gm') {
        globalThis.__failListOnce = false;
        throw new Error('Transient rules outage');
      }
      return origCall(channel, payload);
    };
  `);

  await f.window.morrowSpamBlock.loadBlockedSenders();
  assert.match(statusEl.textContent, /Transient rules outage/);
  assert.equal(statusEl.classList.contains("error"), true);

  f.document.getElementById("blocked-senders-refresh").click();
  await tick();
  assert.equal(statusEl.textContent, "");
  assert.equal(statusEl.classList.contains("error"), false);

  f.calls.length = 0;
  f.document.getElementById("blocked-sender-add-account").value = "gm";
  f.document.getElementById("blocked-sender-add-email").value = "once@evil.example";
  f.document.getElementById("blocked-sender-add-form").dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  f.document.getElementById("spam-block-form").dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(f.calls.filter(c => c.channel === "mail:listInboxRules").length, 2, "single manual add across 2 accounts must call listInboxRules once per account");
  assert.match(statusEl.textContent, /^Blocked once@evil\.example/);
});

test("spam-block dialog shows Grant rules access on scope_missing in block mode and preserves it across spam->block fallback retries", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const dialog = f.document.getElementById("spam-block-dialog");
  const form = f.document.getElementById("spam-block-form");
  const checkbox = f.document.getElementById("spam-block-also");
  const grantBtn = f.document.getElementById("spam-block-grant");
  const statusEl = f.document.getElementById("spam-block-status");
  const titleEl = f.document.getElementById("spam-block-title");
  const gmAccount = f.ui.run("state.accounts[0]");

  f.ui.run(`
    globalThis.__saveMode = 'scope_missing';
    globalThis.__grantCalls = 0;
    const origCall = call;
    call = async (channel, payload) => {
      if (channel === 'mail:saveInboxRule') {
        if (globalThis.__saveMode === 'scope_missing') {
          const err = new Error('Rules permission required.');
          err.code = 'scope_missing';
          throw err;
        }
        if (globalThis.__saveMode === 'other_error') {
          throw new Error('Temporary server error');
        }
      }
      if (channel === 'mail:grantRules') {
        globalThis.__grantCalls += 1;
        globalThis.__saveMode = 'ok';
        return { api: true };
      }
      return origCall(channel, payload);
    };
  `);

  // 1. Direct openBlockSenderDialog hitting scope_missing must reveal #spam-block-grant, then hide it on grant and succeed on confirm
  api.openBlockSenderDialog(gmAccount, "direct@cold.example");
  assert.equal(grantBtn.hidden, true);
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), true);
  assert.match(statusEl.textContent, /Rules permission required/);
  assert.equal(grantBtn.hidden, false, "block mode scope_missing must show Grant rules access button");

  // Non-scope_missing error on retry must hide #spam-block-grant
  f.ui.run("globalThis.__saveMode = 'other_error';");
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), true);
  assert.match(statusEl.textContent, /Temporary server error/);
  assert.equal(grantBtn.hidden, true, "non-scope_missing error must hide Grant rules access button");

  // Subsequent scope_missing reveals it again; clicking Grant hides it and allows Confirm to succeed
  f.ui.run("globalThis.__saveMode = 'scope_missing';");
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(grantBtn.hidden, false);
  grantBtn.click();
  await tick();
  assert.equal(f.ui.run("globalThis.__grantCalls"), 1);
  assert.equal(grantBtn.hidden, true, "successful grant must hide Grant rules access button");
  assert.match(statusEl.textContent, /Permission granted/);
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), false);

  // 2. spam -> block fallback: retrying Confirm before granting must keep #spam-block-grant visible
  f.ui.run("globalThis.__saveMode = 'scope_missing';");
  const gmMsg = { id: "gm-fallback-1", accountId: "gm", folderId: "INBOX", fromAddress: "fallback@cold.example" };
  api.openMarkAsSpamDialog(gmMsg);
  checkbox.checked = true;
  checkbox.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), true);
  assert.equal(titleEl.textContent, "Block sender", "should fall back to block mode after spam move succeeds");
  assert.equal(grantBtn.hidden, false, "initial spam->block scope_missing must show Grant rules access button");

  // Retry Confirm while scope is still missing
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), true);
  assert.match(statusEl.textContent, /Rules permission required/);
  assert.equal(grantBtn.hidden, false, "retrying Confirm in spam->block fallback must not permanently hide Grant rules access button");

  // Grant and Confirm completes the block
  grantBtn.click();
  await tick();
  assert.equal(grantBtn.hidden, true);
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(dialog.hasAttribute("open"), false);
});

test("grantFromDialog and grantAccountRules require saved.api === true before reporting success", async t => {
  const f = setupFixture(t);
  const api = f.window.morrowSpamBlock;
  const form = f.document.getElementById("spam-block-form");
  const grantBtn = f.document.getElementById("spam-block-grant");
  const statusEl = f.document.getElementById("spam-block-status");
  const blockedStatusEl = f.document.getElementById("blocked-senders-status");
  const grantsBox = f.document.getElementById("blocked-senders-grants");
  const gmAccount = f.ui.run("state.accounts[0]");

  f.ui.run(`
    globalThis.__grantResult = { api: false, message: 'Gmail filters scope was not granted.' };
    globalThis.__listGrantMissing = true;
    const origCall = call;
    call = async (channel, payload) => {
      if (channel === 'mail:saveInboxRule') {
        const err = new Error('Rules permission required.');
        err.code = 'scope_missing';
        throw err;
      }
      if (channel === 'mail:grantRules') {
        return globalThis.__grantResult;
      }
      if (channel === 'mail:listInboxRules' && payload.accountId === 'gm' && globalThis.__listGrantMissing) {
        return { api: false, backend: 'gmail', accountId: 'gm', message: 'Grant Gmail filters.' };
      }
      return origCall(channel, payload);
    };
  `);

  // 1. Dialog grant with api: false must keep #spam-block-grant visible and surface error message
  api.openBlockSenderDialog(gmAccount, "denied@cold.example");
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  await tick();
  assert.equal(grantBtn.hidden, false);

  grantBtn.click();
  await tick();
  assert.equal(grantBtn.hidden, false, "grant button must stay visible when mail:grantRules returns api: false");
  assert.equal(statusEl.textContent, "Gmail filters scope was not granted.");
  assert.equal(/Permission granted/i.test(statusEl.textContent), false);

  // Fallback message when api: false omits message
  f.ui.run("globalThis.__grantResult = { api: false };");
  grantBtn.click();
  await tick();
  assert.equal(grantBtn.hidden, false);
  assert.equal(/Permission granted/i.test(statusEl.textContent), false);
  assert.ok(statusEl.textContent.length > 0);

  // Dialog grant with api: true hides button and shows success
  f.ui.run("globalThis.__grantResult = { api: true };");
  grantBtn.click();
  await tick();
  assert.equal(grantBtn.hidden, true, "grant button must hide when mail:grantRules returns api: true");
  assert.match(statusEl.textContent, /Permission granted/);

  // 2. Blocked Senders pane grantAccountRules with api: false must report error and keep grant row visible
  await api.loadBlockedSenders();
  assert.equal(grantsBox.hidden, false);
  const paneGrantBtn = grantsBox.querySelector("button");
  assert.ok(paneGrantBtn);

  f.ui.run("globalThis.__grantResult = { api: false, message: 'User cancelled grant.' };");
  paneGrantBtn.click();
  await tick();
  assert.equal(blockedStatusEl.textContent, "User cancelled grant.");
  assert.equal(blockedStatusEl.classList.contains("error"), true);
  assert.equal(grantsBox.hidden, false, "grant banner must remain visible when grant fails");

  // Pane grant with api: true reloads blocked senders and clears grant row
  f.ui.run("globalThis.__grantResult = { api: true }; globalThis.__listGrantMissing = false;");
  paneGrantBtn.click();
  await tick();
  assert.equal(blockedStatusEl.classList.contains("error"), false);
  assert.match(blockedStatusEl.textContent, /Granted rules access/);
  assert.equal(grantsBox.hidden, true);
});

test("W2-B: spam-block and inbox-rules-apply enforce .ico/.ico-p SVGs, centre-centre spinner, CSP hygiene, and dual reduced-motion", async t => {
  const rulesApplyJs = fs.readFileSync(require.resolve("../renderer/inbox-rules-apply.js"), "utf8");
  const rulesApplyCss = fs.readFileSync(require.resolve("../renderer/inbox-rules-apply.css"), "utf8");
  const spamBlockCss = fs.readFileSync(require.resolve("../renderer/spam-block.css"), "utf8");

  for (const [name, src] of [["spam-block.js", spamBlockSource], ["inbox-rules-apply.js", rulesApplyJs]]) {
    assert.equal(/\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b/.test(src), false, `${name} must never use HTML injection sinks`);
    const makeIconBlock = src.match(/function makeIcon[\s\S]*?\n  \}/);
    assert.ok(makeIconBlock, `${name} must define makeIcon SVG helper`);
    assert.equal(/\.classList\b/.test(makeIconBlock[0]), false, `${name} makeIcon must use setAttribute("class", ...) on SVG elements`);
  }
  assert.match(rulesApplyCss, /#inbox-rule-apply-matches\s*>\s*\.body-pending[\s\S]*align-items:\s*center;[\s\S]*justify-content:\s*center;/);
  assert.match(rulesApplyCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)[\s\S]*#inbox-rule-apply-matches\s*>\s*\.body-pending\s+\.page-busy-spin/);
  assert.match(rulesApplyCss, /:root\[data-reduced-motion="1"\][\s\S]*#inbox-rule-apply-matches\s*>\s*\.body-pending\s+\.page-busy-spin/);
  assert.match(spamBlockCss, /#blocked-senders-list\s*>\s*\.body-pending[\s\S]*align-items:\s*center;[\s\S]*justify-content:\s*center;/);
  assert.match(spamBlockCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)/);
  assert.match(spamBlockCss, /:root\[data-reduced-motion="1"\]/);

  const f = setupFixture(t);
  vm.runInContext(rulesApplyJs, f.ui.context);
  let resolvePreview = null;
  f.ui.run(`
    inboxRulesAccountId = 'gm';
    const baseCall = call;
    call = (channel, payload) => {
      if (channel === 'mail:listInboxRules' && payload?.action === 'preview_apply_rule') {
        return new Promise(resolve => { globalThis.__resolvePreview = resolve; });
      }
      return baseCall(channel, payload);
    };
    window.morrowInboxRulesApply.wire({
      call: (...args) => call(...args), state, accountLabel, isLocalMail, isReaderWindow, bareSenderAddress,
      getAccountGen: () => accountGen, getInboxRulesAccountId: () => inboxRulesAccountId,
      getInboxRulesState: () => inboxRulesState, getInboxRuleSummary: (rule) => inboxRuleSummary(rule),
      changeInboxRulesAccount, loadInboxRules, clearInboxRuleForm, showInboxRuleStatus,
      openBrain, showBrainPane, openDialog, closeDialog,
      loadList: (...args) => loadList(...args), renderReader: (...args) => renderReader(...args),
    });
  `);

  // Verify spam-block dynamic .ico/.ico-p SVGs with 0 inline style
  await f.window.morrowSpamBlock.loadBlockedSenders();
  const gmAcct = f.ui.run("state.accounts[0]");
  f.window.morrowSpamBlock.openBlockSenderDialog(gmAcct, "noisy@example.test");
  const spamSvgs = [
    ...f.document.querySelectorAll("#spam-block-dialog svg, #blocked-senders-list svg"),
  ];
  assert.ok(spamSvgs.length >= 2, "spam-block must render .ico SVGs on dialog and unblock buttons");
  for (const svg of spamSvgs) {
    assert.match(svg.getAttribute("class") || "", /\bico\b/);
    assert.equal(svg.getAttribute("viewBox"), "0 0 24 24");
    assert.equal(svg.getAttribute("stroke"), "currentColor");
    assert.equal(svg.getAttribute("aria-hidden"), "true");
    assert.equal(svg.hasAttribute("style"), false);
    assert.ok(svg.querySelector(".ico-p"), "each .ico SVG must carry at least one .ico-p part");
  }
  f.document.getElementById("spam-block-dialog").close();

  // Verify inbox-rules-apply immediate centre-centre spinner during dry-run scan & .ico SVGs
  const pendingPreview = f.window.morrowInboxRulesApply.openApplyDialog({
    account: gmAcct,
    backend: "gmail",
    rule: { id: "g-gen", kind: "general", name: "Receipts", match: { from: "billing@vendor.example" }, actions: { markRead: true } },
  });
  await tick();
  const matchesBox = f.document.getElementById("inbox-rule-apply-matches");
  assert.equal(matchesBox.getAttribute("aria-busy"), "true");
  assert.ok(matchesBox.querySelector(".body-pending .page-busy-spin"), "#inbox-rule-apply-matches must show .body-pending .page-busy-spin immediately");
  assert.equal(f.document.getElementById("inbox-rule-apply-dialog").querySelectorAll("[style]").length, 0);

  const ruleSvgs = [...f.document.querySelectorAll("#inbox-rule-apply-dialog svg")];
  assert.ok(ruleSvgs.length >= 1, "inbox-rule-apply dialog must render .ico SVGs");
  for (const svg of ruleSvgs) {
    assert.match(svg.getAttribute("class") || "", /\bico\b/);
    assert.equal(svg.getAttribute("viewBox"), "0 0 24 24");
    assert.equal(svg.getAttribute("stroke"), "currentColor");
    assert.equal(svg.getAttribute("aria-hidden"), "true");
    assert.equal(svg.hasAttribute("style"), false);
    assert.ok(svg.querySelector(".ico-p"), "each .ico SVG must carry at least one .ico-p part");
  }

  f.ui.run("globalThis.__resolvePreview({ matches: [], scannedCount: 5, totalMatched: 0, returnedCount: 0, readOnly: true })");
  await pendingPreview;
  assert.equal(matchesBox.getAttribute("aria-busy"), "false");
  assert.equal(matchesBox.querySelector(".body-pending"), null);
  f.document.getElementById("inbox-rule-apply-dialog").close();
});
