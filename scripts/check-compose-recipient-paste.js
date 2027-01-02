"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const pasteApi = require("../renderer/compose-recipient-paste");
const composePolicy = require("../shared/compose-policy");
const recipientSuggest = require("../shared/recipient-suggest");
const windowScripts = require("../renderer/window-scripts");

const indexHtml = fs.readFileSync(path.join(__dirname, "../renderer/index.html"), "utf8");
const pasteScript = fs.readFileSync(path.join(__dirname, "../renderer/compose-recipient-paste.js"), "utf8");
const moveScript = fs.readFileSync(path.join(__dirname, "../renderer/compose-recipient-move.js"), "utf8");

function composeFixture(t, { withMove = true } = {}) {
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
  if (withMove) ui.run(moveScript);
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
    dispatchPaste(el, text) {
      const event = new dom.window.Event("paste", { bubbles: true, cancelable: true });
      event.clipboardData = { getData: type => (type === "text/plain" ? text : "") };
      el.dispatchEvent(event);
      return event;
    },
    dispatchDrag(el, type, { relatedTarget = null, transfer = null } = {}) {
      const event = new dom.window.Event(type, { bubbles: true, cancelable: true });
      event.dataTransfer = transfer || {
        effectAllowed: "all",
        dropEffect: "none",
        data: {},
        setData(k, v) { this.data[k] = v; },
        getData(k) { return this.data[k] || ""; },
      };
      if (relatedTarget) Object.defineProperty(event, "relatedTarget", { value: relatedTarget });
      el.dispatchEvent(event);
      return event;
    },
  };
}

test("parseBatch, stripTrailingBlankLines, and parseRecipientTokens handle valid rows, duplicates, IDN, quoted surnames, and caps", () => {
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

  const csvPlainMulti = pasteApi.parseBatch('"a@example.com, b@example.com"\n', "", "To");
  assert.deepStrictEqual(csvPlainMulti.valid.map(row => row.text), ["a@example.com", "b@example.com"]);
  assert.equal(csvPlainMulti.invalid.length, 0);

  const csvMixedQuoted = pasteApi.parseBatch('"Alice <alice@example.com>, ""Doe, Jane"" <jane@example.com>"\n', "", "To");
  assert.deepStrictEqual(csvMixedQuoted.valid.map(row => row.text), [
    "Alice <alice@example.com>",
    '"Doe, Jane" <jane@example.com>',
  ]);
  assert.equal(csvMixedQuoted.invalid.length, 0);

  const idnDup = pasteApi.parseBatch("user@münchen.de\nuser@xn--mnchen-3ya.de", "", "Cc");
  assert.equal(idnDup.valid.length, 1);
  assert.equal(idnDup.duplicates.length, 1);

  assert.equal(pasteApi.stripTrailingBlankLines("a@example.com\r\n\r\n   \t\r\n"), "a@example.com");
  assert.equal(pasteApi.stripTrailingBlankLines("a@example.com\n\nb@example.com\n\n"), "a@example.com\n\nb@example.com");

  const tokens = pasteApi.parseRecipientTokens('"Doe, Jane" <jane@example.com> (work), Hans <hans@münchen.de>, Alice @ Corp <alice@example.com>, partial@');
  assert.deepStrictEqual(tokens.chips, [
    { text: '"Doe, Jane" <jane@example.com> (work)', email: "jane@example.com" },
    { text: "Hans <hans@münchen.de>", email: "hans@xn--mnchen-3ya.de" },
    { text: "Alice @ Corp <alice@example.com>", email: "alice@example.com" },
  ]);
  assert.equal(tokens.remainder, "partial@");

  assert.equal(pasteApi.parseRecipientToken("bob@example.com <alice@example.com>"), null);
  assert.equal(pasteApi.parseRecipientToken("alice@corp@example.com"), null);
  assert.equal(pasteApi.parseBatch("Alice @ Corp <alice@example.com>\nbob@example.com <alice@example.com>", "", "To").invalid.length, 1);

  const oversized = pasteApi.parseBatch("a@example.com\n".repeat(5000), "", "To");
  assert.match(oversized.error, /64,000/);
  assert.equal(oversized.valid.length, 0);
});

test("recipientSuggest.applyChoice quotes RFC 5322 specials and backslashes across parseRecipientTokens and composePolicy.addresses", () => {
  const cases = [
    { name: "Ops: Team", email: "ops@example.com" },
    { name: "Ops @ HQ", email: "ops@example.com" },
    { name: "Jane (Work)", email: "jane@example.com" },
    { name: "Jane (Work", email: "jane@example.com" },
    { name: "Jane )", email: "jane@example.com" },
    { name: "A\\B", email: "ab@example.com" },
    { name: "Dr. Jane", email: "jane@example.com" },
    { name: "Team [Ops]", email: "ops@example.com" },
    { name: 'Doe, "J"', email: "jdoe@example.com" },
    { name: "Team <Ops>", email: "ops@example.com" },
    { name: "Team; Ops", email: "ops@example.com" },
    { name: "Alice Wong", email: "alice@example.com" },
  ];
  for (const choice of cases) {
    const endValue = recipientSuggest.applyChoice("existing@example.com, q", choice);
    const endTokens = pasteApi.parseRecipientTokens(endValue);
    assert.equal(endTokens.remainder, "", `end remainder for ${choice.name}`);
    assert.deepStrictEqual(endTokens.chips.map(c => c.email), ["existing@example.com", choice.email]);
    assert.deepStrictEqual(composePolicy.addresses(endValue), ["existing@example.com", choice.email]);

    const midText = "existing@example.com, q, tail@example.com";
    const midValue = recipientSuggest.applyChoice(midText, choice, recipientSuggest.recipientAt(midText, 23));
    const midTokens = pasteApi.parseRecipientTokens(midValue);
    assert.equal(midTokens.remainder, "", `mid remainder for ${choice.name}`);
    assert.deepStrictEqual(midTokens.chips.map(c => c.email), ["existing@example.com", choice.email, "tail@example.com"]);
    assert.deepStrictEqual(composePolicy.addresses(midValue), ["existing@example.com", choice.email, "tail@example.com"]);
  }
  assert.match(recipientSuggest.applyChoice("q", { name: "Ops: Team", email: "ops@example.com" }), /^"Ops: Team" <ops@example\.com>, $/);
  assert.match(recipientSuggest.applyChoice("q", { name: "A\\B", email: "ab@example.com" }), /^"A\\\\B" <ab@example\.com>, $/);
  assert.match(recipientSuggest.applyChoice("q", { name: "Alice Wong", email: "alice@example.com" }), /^Alice Wong <alice@example\.com>, $/);
});

test("window manifest isolates recipient paste/move scripts to compose/main, removes legacy triggers, and obeys CSP safety", () => {
  const doc = new JSDOM(indexHtml).window.document;
  assert.equal(doc.getElementById("compose-recipient-paste-open"), null);
  assert.equal(doc.getElementById("compose-recipient-move-open"), null);
  assert.equal(doc.getElementById("compose-recipient-move"), null);
  assert.ok(doc.getElementById("compose-to-entry"));
  assert.ok(doc.getElementById("compose-recipient-undo-row").hidden);

  for (const scriptText of [pasteScript, moveScript]) {
    assert.equal(scriptText.includes("innerHTML"), false, "no innerHTML allowed");
    assert.equal(/\.\s*style\s*[.=]/.test(scriptText), false, "no inline element.style writes allowed");
  }

  const manifest = windowScripts.readScriptManifest(doc);
  const mainList = windowScripts.scriptsForRole("main", manifest);
  const composeList = windowScripts.scriptsForRole("compose", manifest);
  const readerList = windowScripts.scriptsForRole("reader", manifest);
  const translateList = windowScripts.scriptsForRole("translate", manifest);

  for (const src of ["./compose-recipient-paste.js", "./compose-recipient-move.js"]) {
    assert.ok(mainList.includes(src));
    assert.ok(composeList.includes(src));
    assert.ok(composeList.indexOf(src) < composeList.indexOf("./app.js"));
    assert.equal(readerList.includes(src), false);
    assert.equal(translateList.includes(src), false);
  }
});

test("3-tier paste: search keyword passes through, 1..20 clean addresses become chips directly, >20/invalid/oversized open preview modal", t => {
  const f = composeFixture(t);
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
  const toEntry = f.get("compose-to-entry");
  const ccEntry = f.get("compose-cc-entry");
  const composeStatus = f.get("compose-status");

  toInput.value = "existing@example.com";
  f.ui.run("syncComposeRecipientRows()");
  assert.equal(f.get("compose-to-chips").children.length, 1);

  // Tier 1a: Plain keyword search allows native paste (defaultPrevented = false)
  const searchEv = f.dispatchPaste(toEntry, "Alice Wong");
  assert.equal(searchEv.defaultPrevented, false);
  assert.equal(dialog.open, false);

  // Tier 1b: Mid-token partial edit in non-empty entry allows native paste
  toEntry.value = "alice";
  toEntry.setSelectionRange(5, 5);
  const partialEv = f.dispatchPaste(toEntry, "@example.com");
  assert.equal(partialEv.defaultPrevented, false);
  assert.equal(dialog.open, false);
  toEntry.value = "";
  toEntry.dispatchEvent(new f.window.Event("input", { bubbles: true }));

  // Tier 2a: Single clean address adds chip silently without opening modal
  const singleEv = f.dispatchPaste(toEntry, "solo@example.com");
  assert.equal(singleEv.defaultPrevented, true);
  assert.equal(dialog.open, false);
  assert.equal(toInput.value, "existing@example.com, solo@example.com");
  assert.equal(f.get("compose-to-chips").children.length, 2);
  assert.equal(composeStatus.textContent, "");

  // Tier 2b: Batch <=20 with quoted surname, duplicate skip, and trailing blank lines
  const batch2Ev = f.dispatchPaste(
    toEntry,
    'existing@example.com\n"Doe, Jane" <jane@example.com>\nvolunteer1@example.com\n\n  \n',
  );
  assert.equal(batch2Ev.defaultPrevented, true);
  assert.equal(dialog.open, false);
  assert.equal(
    toInput.value,
    'existing@example.com, solo@example.com, "Doe, Jane" <jane@example.com>, volunteer1@example.com',
  );
  assert.equal(f.get("compose-to-chips").children.length, 4);
  assert.match(composeStatus.textContent, /Added 2 recipients to To \(1 duplicate skipped\)\./);

  // Tier 2c: Duplicate-only paste skips without adding and notifies
  const dupEv = f.dispatchPaste(toEntry, "SOLO@example.com");
  assert.equal(dupEv.defaultPrevented, true);
  assert.equal(dialog.open, false);
  assert.equal(f.get("compose-to-chips").children.length, 4);
  assert.equal(composeStatus.textContent, "Already in To.");

  // Tier 2d: Synthetic paste directly on canonical #compose-cc reveals Cc row and adds chips
  const canonCcEv = f.dispatchPaste(ccInput, "copy1@example.com\ncopy2@example.com");
  assert.equal(canonCcEv.defaultPrevented, true);
  assert.equal(dialog.open, false);
  assert.equal(f.get("compose-cc-row").hidden, false);
  assert.equal(ccInput.value, "copy1@example.com, copy2@example.com");
  assert.equal(f.get("compose-cc-chips").children.length, 2);

  // Tier 3a: Paste with invalid/TSV rows opens preview modal pre-targeted to current field (Cc)
  ccEntry.focus();
  const badEv = f.dispatchPaste(
    ccEntry,
    "copy1@example.com\n<img src=x onerror=alert(1)>\nmulti\tcolumn\ncc3@example.com",
  );
  assert.equal(badEv.defaultPrevented, true);
  assert.equal(dialog.open, true);
  assert.equal(target.value, "cc");
  assert.match(status.textContent, /1 valid/);
  assert.match(status.textContent, /1 duplicate skipped/);
  assert.match(status.textContent, /2 invalid or empty/);
  assert.equal(preview.querySelectorAll("img").length, 0);
  assert.equal(confirm.disabled, false);

  // Cancel preserves fields and returns focus to #compose-cc-entry
  cancel.click();
  assert.equal(dialog.open, false);
  assert.equal(ccInput.value, "copy1@example.com, copy2@example.com");
  assert.equal(f.document.activeElement, ccEntry);

  // Tier 3b: >20 clean addresses opens modal to prevent accidental To blast; user can switch to Bcc & confirm
  const bulk21 = Array.from({ length: 21 }, (_, idx) => `bulk${idx + 1}@example.com`).join("\n");
  const bulkEv = f.dispatchPaste(toEntry, bulk21);
  assert.equal(bulkEv.defaultPrevented, true);
  assert.equal(dialog.open, true);
  assert.equal(target.value, "to");
  assert.match(status.textContent, /^21 valid$/);
  target.value = "bcc";
  target.dispatchEvent(new f.window.Event("change", { bubbles: true }));
  form.dispatchEvent(new f.window.Event("submit", { bubbles: true, cancelable: true }));
  assert.equal(dialog.open, false);
  assert.equal(f.get("compose-bcc-row").hidden, false);
  assert.equal(f.get("compose-bcc-chips").children.length, 21);
  assert.equal(f.document.activeElement, f.get("compose-bcc-entry"));

  // Tier 3c: >64,000 chars intercepts immediately before splitting and disables confirm
  const hugeEv = f.dispatchPaste(toEntry, "x".repeat(64_001));
  assert.equal(hugeEv.defaultPrevented, true);
  assert.equal(dialog.open, true);
  assert.match(status.textContent, /64,000/);
  assert.equal(confirm.disabled, true);
  assert.equal(textarea.value, "");
  dialog.dispatchEvent(new f.window.Event("cancel", { bubbles: false, cancelable: true }));
  assert.equal(dialog.open, false);
  assert.equal(f.document.activeElement, toEntry);

  assert.deepStrictEqual(f.windowErrors, []);
  assert.equal(f.ui.run("ipcCalls.length"), 0);
});

test("chips support Drag & Drop across To/Cc/Bcc, toggle hover reveal, IDN replacement, keyboard moves, undo, and canonical sync", async t => {
  const f = composeFixture(t);
  const toInput = f.get("compose-to");
  const ccInput = f.get("compose-cc");
  const bccInput = f.get("compose-bcc");
  const toEntry = f.get("compose-to-entry");
  const toRow = f.get("compose-to-row");
  const ccRow = f.get("compose-cc-row");
  const bccRow = f.get("compose-bcc-row");
  const showCc = f.get("compose-show-cc");
  const showBcc = f.get("compose-show-bcc");
  const undoRow = f.get("compose-recipient-undo-row");
  const undoBtn = f.get("compose-recipient-move-undo");

  // External value assignment syncs chips + leaves trailing incomplete fragment in entry
  toInput.value = 'Alice <alice@example.com>, "Doe, Jane" <jane@example.com>, partial@';
  ccInput.value = "hans@xn--mnchen-3ya.de";
  f.ui.run("syncComposeRecipientRows()");

  const toChips = f.get("compose-to-chips");
  assert.equal(toChips.children.length, 2);
  assert.equal(toEntry.value, "partial@");
  assert.equal(ccRow.hidden, false);
  assert.equal(bccRow.hidden, true);
  assert.equal(undoRow.hidden, true);

  // Focus proxy on canonical input focuses entry
  toInput.focus();
  assert.equal(f.document.activeElement, toEntry);

  // Disabled/readonly syncs to entry, box, chip draggable, and remove buttons
  f.ui.run("state.composePending = true; syncCompose()");
  assert.equal(toEntry.disabled, true);
  assert.equal(f.get("compose-to-box").dataset.disabled, "1");
  assert.equal(toChips.children[0].getAttribute("draggable"), "false");
  assert.equal(toChips.children[0].querySelector(".recipient-chip-remove").disabled, true);
  f.ui.run("state.composePending = false; syncCompose()");
  assert.equal(toChips.children[0].getAttribute("draggable"), "true");

  // External drop without activeDrag must be rejected
  const fakeDrop = f.dispatchDrag(ccRow, "drop", {
    transfer: { getData: () => "Injected <evil@example.com>" },
  });
  assert.equal(fakeDrop.defaultPrevented, false);
  assert.equal(ccInput.value, "hans@xn--mnchen-3ya.de");

  // Drag & Drop from To directly onto #compose-show-bcc reveals Bcc row & moves chip
  const firstChip = toChips.children[0];
  const dragStartEv = f.dispatchDrag(firstChip, "dragstart");
  assert.equal(dragStartEv.dataTransfer.getData("text/plain"), "Alice <alice@example.com>");
  f.dispatchDrag(showBcc, "dragenter");
  assert.equal(showBcc.classList.contains("is-recipient-drop-target"), true);
  f.dispatchDrag(showBcc, "drop");
  assert.equal(showBcc.classList.contains("is-recipient-drop-target"), false);
  assert.equal(bccRow.hidden, false);
  assert.equal(bccInput.value, "Alice <alice@example.com>");
  assert.equal(toInput.value, '"Doe, Jane" <jane@example.com>, partial@');
  assert.equal(undoRow.hidden, false);
  assert.equal(undoBtn.hidden, false);

  // Undo restores To + Bcc and hides undo row
  undoBtn.click();
  assert.equal(toInput.value, 'Alice <alice@example.com>, "Doe, Jane" <jane@example.com>, partial@');
  assert.equal(bccInput.value, "");
  assert.equal(bccRow.hidden, true);
  assert.equal(undoRow.hidden, true);

  // Keyboard Alt+C / Alt+B / Alt+T and Alt+Arrow moves + IDN replacement
  toEntry.value = "Hans <hans@münchen.de>";
  toEntry.dispatchEvent(new f.window.Event("input", { bubbles: true }));
  toEntry.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  assert.equal(toChips.children.length, 3);
  assert.equal(toEntry.value, "");

  // ArrowLeft at caret 0 focuses last chip ("Hans <hans@münchen.de>")
  toEntry.focus();
  toEntry.setSelectionRange(0, 0);
  toEntry.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true, cancelable: true }));
  assert.equal(f.document.activeElement, toChips.children[2]);

  // IME composing must be ignored on chip and entry keydown
  f.document.activeElement.dispatchEvent(new f.window.KeyboardEvent("keydown", {
    key: "Backspace",
    isComposing: true,
    bubbles: true,
    cancelable: true,
  }));
  assert.equal(toChips.children.length, 3);

  // Alt+C moves "Hans <hans@münchen.de>" to Cc and replaces "hans@xn--mnchen-3ya.de" (IDN dedup)
  f.document.activeElement.dispatchEvent(new f.window.KeyboardEvent("keydown", {
    key: "c",
    code: "KeyC",
    altKey: true,
    bubbles: true,
    cancelable: true,
  }));
  assert.equal(ccInput.value, "Hans <hans@münchen.de>");
  assert.equal(f.get("compose-cc-chips").children.length, 1);
  assert.equal(f.document.activeElement, f.get("compose-cc-chips").children[0]);
  assert.equal(undoBtn.hidden, false);

  // Alt+ArrowDown moves from Cc -> Bcc while keeping focus on moved chip
  f.document.activeElement.dispatchEvent(new f.window.KeyboardEvent("keydown", {
    key: "ArrowDown",
    altKey: true,
    bubbles: true,
    cancelable: true,
  }));
  assert.equal(bccInput.value, "Hans <hans@münchen.de>");
  assert.equal(ccInput.value, "");
  assert.equal(f.document.activeElement, f.get("compose-bcc-chips").children[0]);

  // Editing an affected field hides Undo button
  bccRow.hidden = false;
  f.get("compose-bcc-entry").value = "extra@example.com";
  f.get("compose-bcc-entry").dispatchEvent(new f.window.Event("input", { bubbles: true }));
  assert.equal(undoRow.hidden, true);

  // Enter on chip returns it to entry for editing; Backspace on chip removes it
  const janeChip = toChips.children[1];
  janeChip.focus();
  janeChip.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  assert.equal(f.document.activeElement, toEntry);
  assert.equal(toEntry.value, '"Doe, Jane" <jane@example.com>');
  toEntry.value = "";
  toEntry.dispatchEvent(new f.window.Event("input", { bubbles: true }));

  toChips.children[0].focus();
  toChips.children[0].dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Delete", bubbles: true, cancelable: true }));
  assert.equal(toChips.children.length, 0);

  // Hovering #compose-show-cc for 160ms while dragging reveals Cc row
  f.ui.run("state.composeShowCc = false; syncComposeRecipientRows()");
  assert.equal(ccRow.hidden, true);
  toInput.value = "hover@example.com";
  f.ui.run("syncComposeRecipientRows()");
  f.dispatchDrag(toChips.children[0], "dragstart");
  f.dispatchDrag(showCc, "dragenter");
  await new Promise(resolve => setTimeout(resolve, 210));
  assert.equal(ccRow.hidden, false);
  f.dispatchDrag(toChips.children[0], "dragend");

  assert.deepStrictEqual(f.windowErrors, []);
  assert.equal(f.ui.run("ipcCalls.length"), 0);
});

test("W5-C compose helper modules enforce .ico setAttribute, busy overlays, dual reduced-motion, and CSP safety", () => {
  const helperJs = [
    "renderer/compose-table-paste.js",
    "renderer/compose-recipient-paste.js",
    "renderer/compose-recipient-review.js",
    "renderer/compose-draft-tools.js",
  ];
  const animatedHelperCss = [
    "renderer/compose-table-paste.css",
    "renderer/compose-recipient-paste.css",
    "renderer/compose-draft-tools.css",
  ];
  for (const rel of helperJs) {
    const src = fs.readFileSync(path.join(__dirname, "..", rel), "utf8");
    assert.match(src, /setAttribute\("class",\s*[^)]*\bico\b|setAttribute\("class",\s*cls\)/, `${rel} must use svg.setAttribute("class", ...)`);
    assert.equal(/svg\.classList\.add/.test(src), false, `${rel} must not use svg.classList.add`);
    assert.equal(/\.\s*style\s*[.=]/.test(src), false, `${rel} must not mutate inline element.style`);
    if (rel === "renderer/compose-recipient-paste.js" || rel === "renderer/compose-recipient-review.js") {
      assert.equal(src.includes("innerHTML"), false, `${rel} must not use innerHTML`);
    } else if (rel === "renderer/compose-table-paste.js") {
      assert.equal(/\binnerHTML\s*=/.test(src), false, `${rel} must not write innerHTML`);
    }
  }
  for (const rel of animatedHelperCss) {
    const css = fs.readFileSync(path.join(__dirname, "..", rel), "utf8");
    assert.match(css, /@media\s*\(prefers-reduced-motion:\s*reduce\)/, `${rel} missing prefers-reduced-motion`);
    assert.match(css, /:root\[data-reduced-motion="1"\]/, `${rel} missing data-reduced-motion="1"`);
  }
  // Synchronous compose-recipient-review must not carry dead busy/spinner code
  for (const rel of ["renderer/compose-recipient-review.js", "renderer/compose-recipient-review.css"]) {
    const text = fs.readFileSync(path.join(__dirname, "..", rel), "utf8");
    assert.equal(/recipient-review-busy|recipient-review-spin/.test(text), false, `${rel} must not contain unused busy spinner code`);
  }
});

test("W5-C compose-table-paste emits clean 1px class markup without legacy border=1 or inline style", t => {
  const dom = new JSDOM(indexHtml, { url: "http://127.0.0.1/renderer/index.html" });
  t.after(() => dom.window.close());
  const { window } = dom;
  const { document } = window;
  window.TextEncoder = TextEncoder;
  for (const d of document.querySelectorAll("dialog")) {
    d.showModal = () => { d.open = true; };
    d.close = () => { d.open = false; };
  }
  const vm = require("node:vm");
  const ctx = vm.createContext({ window, document, TextEncoder, URL: globalThis.URL });
  vm.runInContext(fs.readFileSync(path.join(__dirname, "../renderer/mail-html-sanitizer.js"), "utf8"), ctx);
  vm.runInContext(fs.readFileSync(path.join(__dirname, "../renderer/compose-table-paste.js"), "utf8"), ctx);

  const compose = document.getElementById("compose");
  const editor = document.getElementById("compose-editor");
  const toolbar = document.getElementById("compose-format") || compose;
  compose.open = true;
  editor.innerHTML = "<p>Draft</p>";
  let insertedHtml = "";
  document.execCommand = (_cmd, _ui, html) => { insertedHtml = html; return true; };

  window.morrowComposeTablePaste.mount({
    compose,
    editor,
    toolbar,
    available: () => true,
    owner: () => "draft-w5c",
    authored: () => true,
    rememberRange: () => ({ id: "r1" }),
    restoreRange: () => {},
    notify: msg => { throw new Error(msg); },
  });

  assert.ok(document.querySelector("#compose-paste-table-title svg.ico"), "table dialog title should render .ico SVG");
  assert.ok(document.querySelector("#compose-paste-table .compose-paste-table-busy"), "table dialog should mount busy overlay");

  document.getElementById("compose-paste-table-open").click();
  const ta = document.getElementById("compose-paste-table-text");
  ta.value = "Item\tAmount\nAudit\t1200";
  ta.dispatchEvent(new window.Event("input", { bubbles: true }));
  const header = document.getElementById("compose-paste-table-header");
  header.checked = true;
  header.dispatchEvent(new window.Event("change", { bubbles: true }));
  document.getElementById("compose-paste-table-form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));

  assert.match(insertedHtml, /class="mmail-compose-pasted-table"/);
  assert.match(insertedHtml, /cellspacing="0"/);
  assert.doesNotMatch(insertedHtml, /\bborder="1"/i);
  assert.doesNotMatch(insertedHtml, /\sstyle=/i);
  assert.match(insertedHtml, /<thead><tr><th>Item<\/th><th>Amount<\/th><\/tr><\/thead>/);
  assert.match(insertedHtml, /<tbody><tr><td>Audit<\/td><td>1200<\/td><\/tr><\/tbody>/);
});

test("W5-C compose-draft-tools gates 1-click Use saved draft on callbacks and stays non-destructive without them", async t => {
  const f = composeFixture(t);
  f.window.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  f.window.HTMLDialogElement.prototype.close = function () {
    this.open = false;
    this.dispatchEvent(new f.window.Event("close"));
  };
  let copiedText = "";
  Object.defineProperty(f.window.navigator, "clipboard", {
    configurable: true,
    value: { writeText: async text => { copiedText = text; } },
  });
  const draftToolsScript = fs.readFileSync(path.join(__dirname, "../renderer/compose-draft-tools.js"), "utf8");
  f.ui.run(draftToolsScript);

  const subject = f.get("compose-subject");
  const toInput = f.get("compose-to");
  const ccInput = f.get("compose-cc");
  const editor = f.get("compose-editor");
  const status = f.get("compose-status");

  subject.value = "Local Subject";
  toInput.value = "local@example.com";
  ccInput.value = "";
  editor.innerHTML = "<p>Local wording</p>";
  status.textContent = "The newer draft was kept. Your unsaved edits are still here.";
  status.classList.add("error");
  f.ui.run("syncComposeRecipientRows()");

  const local = { subject: "Local Subject", to: "local@example.com", cc: "", bcc: "", htmlBody: "<p>Local wording</p>" };
  const saved = { subject: "Saved Subject", to: "saved@example.com", cc: "copy@example.com", bcc: "", htmlBody: "<p>Saved wording</p>" };

  // Path 1: No callbacks (3-arg call from current app.js) — never mutates Compose DOM or clears conflict error
  let focusRestored = 0;
  f.window.morrowComposeDraftTools.compare(local, saved, () => { focusRestored += 1; });
  let dlg = f.document.querySelector("dialog.compose-draft-comparison");
  assert.ok(dlg && dlg.open);
  assert.ok(dlg.querySelector(".compose-draft-head svg.ico"), "comparison header should include .ico SVG");
  const keepBtn = dlg.querySelector('[data-action="keep-local"]');
  const copyBtn = dlg.querySelector('[data-action="copy-saved"]');
  assert.ok(keepBtn && copyBtn, "without onUseSaved, Keep my version and Copy saved draft buttons must render");
  assert.equal(dlg.querySelector('[data-action="use-saved"]'), null, "Use saved draft must be gated on options.onUseSaved");
  assert.equal(keepBtn.textContent, "Keep my version");
  assert.equal(copyBtn.textContent, "Copy saved draft");

  // Copy saved draft copies cleanly without mutating Compose fields or status.error
  copyBtn.click();
  await new Promise(resolve => setTimeout(resolve, 10));
  assert.match(copiedText, /Subject: Saved Subject/);
  assert.match(copiedText, /Saved wording/);
  assert.equal(dlg.querySelector(".compose-draft-feedback").textContent, "Copied saved draft.");
  assert.equal(subject.value, "Local Subject");
  assert.equal(toInput.value, "local@example.com");
  assert.equal(ccInput.value, "");
  assert.equal(status.classList.contains("error"), true);

  // Keep my version without callback closes honestly while preserving conflict error status
  keepBtn.click();
  assert.equal(dlg.open, false);
  assert.equal(subject.value, "Local Subject");
  assert.equal(toInput.value, "local@example.com");
  assert.equal(status.textContent, "The newer draft was kept. Your unsaved edits are still here.");
  assert.equal(status.classList.contains("error"), true);
  assert.equal(focusRestored, 1);

  // Path 2: With revision-aware callbacks — renders 1-click Use saved draft & Keep my version with immediate busy overlay
  let releaseSaved;
  let receivedSaved = null;
  f.window.morrowComposeDraftTools.compare(local, saved, () => { focusRestored += 1; }, {
    onUseSaved: draft => {
      receivedSaved = draft;
      return new Promise(resolve => { releaseSaved = resolve; });
    },
  });
  dlg = f.document.querySelector("dialog.compose-draft-comparison");
  const useSavedBtn = dlg.querySelector('[data-action="use-saved"]');
  assert.ok(useSavedBtn, "Use saved draft must render when options.onUseSaved is provided");
  assert.equal(useSavedBtn.textContent, "Use saved draft");
  assert.equal(dlg.querySelector('[data-action="copy-saved"]'), null);
  const busy = dlg.querySelector(".compose-draft-busy");
  assert.equal(busy.hidden, true);
  useSavedBtn.click();
  assert.equal(busy.hidden, false);
  assert.equal(dlg.getAttribute("aria-busy"), "true");
  assert.equal(receivedSaved, saved);
  releaseSaved();
  await new Promise(resolve => setTimeout(resolve, 10));
  assert.equal(dlg.open, false);
  assert.equal(focusRestored, 2);

  let keptLocal = null;
  f.window.morrowComposeDraftTools.compare(local, saved, () => { focusRestored += 1; }, {
    onKeepLocal: async draft => { keptLocal = draft; },
    onUseSaved: async () => {},
  });
  dlg = f.document.querySelector("dialog.compose-draft-comparison");
  dlg.querySelector('[data-action="keep-local"]').click();
  await new Promise(resolve => setTimeout(resolve, 10));
  assert.equal(keptLocal, local);
  assert.equal(dlg.open, false);
  assert.equal(focusRestored, 3);
  assert.deepStrictEqual(f.windowErrors, []);
});

test("W5-C compose-attachment-review detects natural English/Chinese phrases and ignores quotes/negations", () => {
  const review = require("../renderer/compose-attachment-review");

  for (const phrase of [
    "Please see attached.",
    "Please see the attached invoice for Q4.",
    "I've attached the signed contract.",
    "See attached report before our call.",
    "詳見附件",
    "附上發票及報價單，請查收。",
    "附件如下，請審閱。",
  ]) {
    const res = review.missing(phrase, []);
    assert.equal(res.length, 1, `Expected phrase detection for: ${phrase}`);
    assert.equal(res[0].filename, "Attachment mentioned");
    assert.equal(res[0].kind, "phrase");
    assert.deepEqual(review.missing(phrase, [{ filename: "doc.pdf" }]), [], `Should suppress phrase when file attached: ${phrase}`);
  }

  for (const safeText of [
    "> Please see attached.",
    "On Mon, Alice wrote:\nPlease see attached invoice.",
    "在 2027年1月2日，王小明 寫道：\n詳見附件",
    "Not attached yet.",
    "I will attach the invoice tomorrow.",
    "Please attach the signed copy.",
    "Please see attached https://example.test/invoice.pdf",
    "未附上檔案",
    "請附上發票",
    "稍後附上報表",
  ]) {
    assert.deepEqual(review.missing(safeText, []), [], `Unexpected false positive for: ${safeText}`);
  }
});
