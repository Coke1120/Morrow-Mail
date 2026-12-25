"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const readerNav = require("../renderer/reader-navigation");

const indexHtml = fs.readFileSync(path.join(__dirname, "../renderer/index.html"), "utf8").replace(/\r?\n/g, "\n");
const pasteScript = fs.readFileSync(path.join(__dirname, "../renderer/compose-recipient-paste.js"), "utf8").replace(/\r?\n/g, "\n");
const moveScript = fs.readFileSync(path.join(__dirname, "../renderer/compose-recipient-move.js"), "utf8").replace(/\r?\n/g, "\n");

function composeFixture(t) {
  const dom = new JSDOM(indexHtml, { url: "http://127.0.0.1/renderer/index.html" });
  t.after(() => dom.window.close());
  const document = dom.window.document;
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => { dialog.open = true; };
    dialog.close = () => { dialog.open = false; };
  }
  dom.window.morrow = { invoke() { throw new Error("Real IPC forbidden"); }, on() { return () => {}; } };
  dom.window.morrowRecipientSuggest = require("../shared/recipient-suggest");
  dom.window.morrowFeaturesCatalog = require("../renderer/features-catalog");
  const windowErrors = [];
  dom.window.addEventListener("error", event => windowErrors.push(event.error || event.message));
  const ui = renderer({ window: dom.window, document, Event: dom.window.Event });
  ui.run(pasteScript);
  ui.run(moveScript);
  ui.run(`
    state.accounts = [{ id: 'a', platform: 'imap', email: 'sender@fixture.invalid', folders: { primary: [], more: [] } }];
    state.accountId = 'a';
    state.composeMeta = { accountId: 'a', fromAddress: 'sender@fixture.invalid', fromDisplayName: 'Fixture Sender' };
    state.composeSession = 1;
    state.composeInitializing = false;
    state.composePending = false;
    state.composeQueued = false;
    state.composeIdentityError = null;
    state.composePartialReceipt = false;
    state.composeFileJobs = [];
    state.composeAttachments = [];
    state.composeQuote = null;
    state.signatureText = '';
    state.signatureHtml = '';
    state.draftWrite = null;
    call = async (channel) => { throw new Error('Unexpected IPC: ' + channel); };
    wire();
    openDialog('compose');
    syncCompose();
  `);
  return {
    window: dom.window,
    ui,
    windowErrors,
    get: id => document.getElementById(id),
    dispatchDrag(el, type) {
      const event = new dom.window.Event(type, { bubbles: true, cancelable: true });
      event.dataTransfer = { effectAllowed: "all", dropEffect: "none", data: {}, setData(k, v) { this.data[k] = v; }, getData(k) { return this.data[k] || ""; } };
      el.dispatchEvent(event);
      return event;
    },
  };
}

test("editing recipient chip ahead of existing delimiter does not prematurely extract partial domain", t => {
  const f = composeFixture(t);
  const toInput = f.get("compose-to");
  const toEntry = f.get("compose-to-entry");
  const toChips = f.get("compose-to-chips");

  toInput.value = "old@example.org, charlie";
  f.ui.run("syncComposeRecipientRows()");
  assert.equal(toChips.children.length, 1);
  assert.equal(toEntry.value, "charlie");

  // Double-click chip to edit in place ahead of ", charlie"
  toChips.children[0].dispatchEvent(new f.window.MouseEvent("dblclick", { bubbles: true, cancelable: true }));
  assert.equal(toChips.children.length, 0);
  assert.equal(toEntry.value, "old@example.org, charlie");
  assert.equal(toEntry.selectionStart, 0);
  assert.equal(toEntry.selectionEnd, 15);

  // Typing "dan@company.c" before ", charlie" keeps caret <= delimiter index and must NOT extract
  toEntry.value = "dan@company.c, charlie";
  toEntry.setSelectionRange(13, 13);
  toEntry.dispatchEvent(new f.window.Event("input", { bubbles: true }));
  assert.equal(toChips.children.length, 0);
  assert.equal(toEntry.value, "dan@company.c, charlie");
  assert.equal(toInput.value, "dan@company.c, charlie");

  // Completing "dan@company.com" ahead of ", charlie" also stays editable until delimiter/Enter/blur
  toEntry.value = "dan@company.com, charlie";
  toEntry.setSelectionRange(15, 15);
  toEntry.dispatchEvent(new f.window.Event("input", { bubbles: true }));
  assert.equal(toChips.children.length, 0);
  assert.equal(toEntry.value, "dan@company.com, charlie");

  // Positive control: typing a comma places caret strictly past range.end and extracts immediately
  toEntry.value = "dan@company.com,";
  toEntry.setSelectionRange(16, 16);
  toEntry.dispatchEvent(new f.window.Event("input", { bubbles: true }));
  assert.equal(toChips.children.length, 1);
  assert.equal(toInput.value, "dan@company.com");
  assert.equal(toEntry.value, "");

  // Positive control: Enter commits full multi-recipient entry
  toEntry.value = "eve@example.com, frank@example.com";
  toEntry.setSelectionRange(toEntry.value.length, toEntry.value.length);
  toEntry.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  assert.equal(toChips.children.length, 3);
  assert.equal(toEntry.value, "");
  assert.equal(toInput.value, "dan@company.com, eve@example.com, frank@example.com");

  assert.deepStrictEqual(f.windowErrors, []);
});

test("drag-drop moveChip falls back to drag.email when canonical sync shifts chip indices", t => {
  const f = composeFixture(t);
  const toInput = f.get("compose-to");
  const ccInput = f.get("compose-cc");
  const toChips = f.get("compose-to-chips");
  const ccRow = f.get("compose-cc-row");

  toInput.value = "alice@example.com, bob@example.com";
  f.ui.run("syncComposeRecipientRows()");
  assert.equal(toChips.children.length, 2);

  // Start dragging bob@example.com (index 1), then shift canonical value so bob moves to index 0
  f.dispatchDrag(toChips.children[1], "dragstart");
  toInput.value = "bob@example.com";
  f.dispatchDrag(ccRow, "drop");
  assert.equal(ccInput.value, "bob@example.com");
  assert.equal(toInput.value, "");

  // Negative control: if dragged chip was externally removed, drop must not move an unrelated chip
  toInput.value = "alice@example.com, bob@example.com";
  f.ui.run("syncComposeRecipientRows()");
  f.dispatchDrag(toChips.children[0], "dragstart");
  toInput.value = "carol@example.com";
  f.dispatchDrag(ccRow, "drop");
  assert.equal(toInput.value, "carol@example.com");
  assert.equal(ccInput.value, "bob@example.com");

  assert.deepStrictEqual(f.windowErrors, []);
});

test("reader-navigation conversation attachments do not leak across unthreaded messages with empty or missing threadId", () => {
  const mkMail = (id, threadId, filename) => ({
    accountId: "acc-1",
    id,
    threadId,
    date: "2026-12-24T00:00:00Z",
    bodyComplete: true,
    hasAttachments: Boolean(filename),
    attachments: filename ? [{ id: `att-${id}`, filename }] : [],
  });

  const targetEmpty = mkMail("m1", "", "mine.pdf");
  const otherEmpty = mkMail("m2", "", "other-email-secret.pdf");
  const resEmpty = readerNav.attachments(targetEmpty, [targetEmpty, otherEmpty]);
  assert.deepStrictEqual(resEmpty.files.map(item => item.file.filename), ["mine.pdf"]);

  const targetUndef = mkMail("m3", undefined, "");
  const otherUndef = mkMail("m4", undefined, "other-email-secret.pdf");
  const resUndef = readerNav.attachments(targetUndef, [targetUndef, otherUndef]);
  assert.deepStrictEqual(resUndef.files.map(item => item.file.filename), []);

  // Positive control: shared non-empty threadId still aggregates attachments
  const threadedA = mkMail("m5", "thr-42", "part-a.pdf");
  const threadedB = mkMail("m6", "thr-42", "part-b.pdf");
  const resThreaded = readerNav.attachments(threadedA, [threadedA, threadedB, otherEmpty]);
  assert.deepStrictEqual(resThreaded.files.map(item => item.file.filename).sort(), ["part-a.pdf", "part-b.pdf"]);

  // Guard null email safely
  assert.deepStrictEqual(readerNav.attachments(null, [otherEmpty]), { files: [], incomplete: false });
});
