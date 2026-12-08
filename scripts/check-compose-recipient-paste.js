"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const pasteApi = require("../renderer/compose-recipient-paste");
const windowScripts = require("../renderer/window-scripts");

const indexHtml = fs.readFileSync(path.join(__dirname, "../renderer/index.html"), "utf8");
const pasteScript = fs.readFileSync(path.join(__dirname, "../renderer/compose-recipient-paste.js"), "utf8");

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
    globalThis.ipcCalls = [];
    call = async (channel, payload) => { ipcCalls.push({ channel, payload }); throw new Error('Unexpected IPC: ' + channel); };
    wire();
    openDialog('compose');
    syncCompose();
  `);
  return {
    dom,
    window: dom.window,
    document,
    ui,
    windowErrors,
    get: id => document.getElementById(id),
  };
}

test("parseBatch counts valid rows, duplicates, empty/invalid rows, quoted surnames, and size caps", () => {
  const batch = [
    "existing@example.com",
    "bad-address",
    "",
    "alice@example.com",
    '"Doe, Jane" <jane@example.com>',
    "ALICE@example.com",
  ].join("\n");

  const parsed = pasteApi.parseBatch(batch, "Existing <existing@example.com>", "To");
  assert.equal(parsed.error, "");
  assert.deepStrictEqual(parsed.valid.map(row => row.text), [
    "alice@example.com",
    '"Doe, Jane" <jane@example.com>',
  ]);
  assert.deepStrictEqual(parsed.duplicates.map(row => [row.row, row.email, row.reason]), [
    [1, "existing@example.com", "Already in To"],
    [6, "alice@example.com", "Duplicate in pasted list"],
  ]);
  assert.deepStrictEqual(parsed.invalid.map(row => [row.row, row.reason]), [
    [2, "Invalid email address"],
    [3, "Empty row"],
  ]);

  const csvWrapped = pasteApi.parseBatch('"""Doe, Jane"" <jane@example.com>"\n', "", "To");
  assert.deepStrictEqual(csvWrapped.valid.map(row => row.text), ['"Doe, Jane" <jane@example.com>']);
  assert.equal(csvWrapped.invalid.length, 0);

  const idnDup = pasteApi.parseBatch("user@münchen.de\nuser@xn--mnchen-3ya.de", "", "Cc");
  assert.equal(idnDup.valid.length, 1);
  assert.equal(idnDup.duplicates.length, 1);

  const oversized = pasteApi.parseBatch("a@example.com\n".repeat(5000), "", "To");
  assert.match(oversized.error, /64,000/);
  assert.equal(oversized.valid.length, 0);
});

test("window manifest isolates compose-recipient-paste.js to compose/main and excludes reader/translate", () => {
  const manifest = windowScripts.readScriptManifest(new JSDOM(indexHtml).window.document);
  const mainList = windowScripts.scriptsForRole("main", manifest);
  const composeList = windowScripts.scriptsForRole("compose", manifest);
  const readerList = windowScripts.scriptsForRole("reader", manifest);
  const translateList = windowScripts.scriptsForRole("translate", manifest);

  assert.ok(mainList.includes("./compose-recipient-paste.js"));
  assert.ok(composeList.includes("./compose-recipient-paste.js"));
  assert.ok(composeList.indexOf("./compose-recipient-paste.js") < composeList.indexOf("./app.js"));
  assert.equal(readerList.includes("./compose-recipient-paste.js"), false);
  assert.equal(translateList.includes("./compose-recipient-paste.js"), false);
});

test("JSDOM modal previews counts, adds valid batch once, protects quoted surnames, and restores focus on cancel", t => {
  const f = composeFixture(t);
  const openBtn = f.get("compose-recipient-paste-open");
  const dialog = f.get("compose-recipient-paste");
  const target = f.get("compose-recipient-paste-target");
  const textarea = f.get("compose-recipient-paste-text");
  const status = f.get("compose-recipient-paste-status");
  const preview = f.get("compose-recipient-paste-preview");
  const confirm = f.get("compose-recipient-paste-confirm");
  const cancel = f.get("compose-recipient-paste-cancel");
  const form = f.get("compose-recipient-paste-form");
  const toInput = f.get("compose-to");
  const ccInput = f.get("compose-cc");

  toInput.value = "existing@example.com";
  f.ui.run("syncComposeRecipientRows()");

  // Scenario 1: 1 duplicate, 1 invalid/empty, 2 valid into existing draft
  openBtn.click();
  assert.equal(dialog.open, true);
  textarea.value = [
    "existing@example.com",
    "<img src=x onerror=alert(1)>",
    "volunteer1@example.com",
    "volunteer2@example.com",
  ].join("\n");
  textarea.dispatchEvent(new f.window.Event("input", { bubbles: true }));

  assert.match(status.textContent, /2 valid/);
  assert.match(status.textContent, /1 duplicate skipped/);
  assert.match(status.textContent, /1 invalid or empty/);
  assert.equal(confirm.disabled, false);
  assert.equal(preview.querySelectorAll("img").length, 0);
  assert.equal(preview.querySelector('[data-kind="valid"]').children.length, 2);
  assert.equal(preview.querySelector('[data-kind="duplicate"]').children.length, 1);
  assert.equal(preview.querySelector('[data-kind="invalid"]').children.length, 1);

  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  assert.equal(dialog.open, false);
  assert.equal(toInput.value, "existing@example.com, volunteer1@example.com, volunteer2@example.com");
  assert.equal(textarea.value, "");

  // Scenario 2: quoted surname comma intact + cancel preserves fields and restores focus
  openBtn.click();
  assert.equal(dialog.open, true);
  target.value = "cc";
  target.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  textarea.value = '"Doe, Jane" <jane@example.com>';
  textarea.dispatchEvent(new f.window.Event("input", { bubbles: true }));

  assert.match(status.textContent, /^1 valid$/);
  assert.equal(preview.querySelector('[data-kind="valid"]').children.length, 1);
  assert.equal(preview.querySelector('[data-kind="valid"]').children[0].textContent, '"Doe, Jane" <jane@example.com>');

  cancel.click();
  assert.equal(dialog.open, false);
  assert.equal(toInput.value, "existing@example.com, volunteer1@example.com, volunteer2@example.com");
  assert.equal(ccInput.value, "");
  assert.equal(f.document.activeElement, openBtn);
  assert.deepStrictEqual(f.windowErrors, []);
  assert.equal(f.ui.run("ipcCalls.length"), 0);
});
