"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");
const pasteApi = require("../renderer/compose-recipient-paste");
const composePolicy = require("../shared/compose-policy");
const recipientSuggest = require("../shared/recipient-suggest");

const root = path.resolve(__dirname, "..");
const indexHtml = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
const bccRosterScript = fs.readFileSync(path.join(root, "renderer/compose-bcc-roster.js"), "utf8");
const tablePasteScript = fs.readFileSync(path.join(root, "renderer/compose-table-paste.js"), "utf8");
const scheduleZoneScript = fs.readFileSync(path.join(root, "renderer/compose-schedule-zone.js"), "utf8");

function setupDom(t) {
  const dom = new JSDOM(indexHtml, { url: "http://127.0.0.1/renderer/index.html", runScripts: "outside-only" });
  t.after(() => dom.window.close());
  const { window } = dom;
  const { document } = window;
  window.TextEncoder = TextEncoder;
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => { dialog.open = true; };
    dialog.close = () => { dialog.open = false; };
  }
  const errors = [];
  window.addEventListener("error", event => errors.push(event.error || event.message));
  return { dom, window, document, ctx: dom.getInternalVMContext(), errors };
}

test("compose-bcc-roster handles RFC 5322 trailing comments without breaking malformed cases", t => {
  const { window, document, errors } = setupDom(t);
  window.morrow = { invoke() { throw new Error("Real IPC forbidden"); }, on() { return () => {}; } };
  window.morrowComposeAttachmentReview = require("../renderer/compose-attachment-review");
  window.morrowFeaturesCatalog = require("../renderer/features-catalog");
  window.morrowRecipientSuggest = recipientSuggest;

  const ui = renderer({ window, document });
  ui.run(bccRosterScript);
  ui.run(`
    state.accounts = [{ id: 'a', platform: 'imap', email: 'sender@fixture.invalid', folders: { primary: [], more: [] } }];
    state.accountId = 'a';
    state.composeMeta = { accountId: 'a', fromAddress: 'sender@fixture.invalid', fromDisplayName: 'Fixture Sender' };
    state.composeSession = 1;
    state.composeInitializing = false;
    state.composePending = false;
    state.composeQueued = false;
    state.composeIdentityError = null;
    state.composeFileJobs = [];
    state.composeAttachments = [];
    state.composeQuote = null;
    state.signatureText = '';
    state.signatureHtml = '';
    state.draftWrite = null;
    call = async channel => { throw new Error('Unexpected IPC: ' + channel); };
    wire();
  `);

  const panel = document.getElementById("compose-preview-bcc-roster");
  const input = document.getElementById("compose-preview-bcc-roster-input");
  const check = document.getElementById("compose-preview-bcc-roster-check");
  const status = document.getElementById("compose-preview-bcc-roster-status");
  const findings = document.getElementById("compose-preview-bcc-roster-findings");
  const rows = title => {
    const heading = [...findings.querySelectorAll("h3")].find(node => node.textContent === title);
    return heading ? [...heading.nextElementSibling.children].map(node => node.textContent) : [];
  };

  // Positive: bare address + trailing comment, angled + trailing comment, comma inside comment, IDN + trailing comment
  document.getElementById("compose-to").value = "organizer@fixture.invalid";
  document.getElementById("compose-cc").value = "";
  document.getElementById("compose-bcc").value =
    'alice@example.com (Alice), "Bob" <bob@example.com> (Team, HQ), User@münchen.de (Hans), ';
  assert.equal(ui.run("openComposePreview(null)"), true);
  panel.open = true;
  input.value = "alice@example.com\nbob@example.com\nUser@xn--mnchen-3ya.de";
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  check.click();
  assert.equal(status.textContent, "Bcc matches the roster.");
  assert.equal(findings.hidden, true);
  assert.deepEqual(rows("Missing from draft"), []);
  assert.deepEqual(rows("Manual review"), []);

  // Positive: exposed recipient with trailing comment in Cc still reports Exposed in To or Cc
  document.getElementById("compose-cc").value = "alice@example.com (Alice)";
  document.getElementById("compose-bcc").value = "alice@example.com (Alice)";
  assert.equal(ui.run("openComposePreview(null)"), true);
  panel.open = true;
  input.value = "alice@example.com";
  check.click();
  assert.equal(status.textContent, "0 missing, 0 extra in Bcc, 1 exposed in To or Cc.");
  assert.deepEqual(rows("Exposed in To or Cc"), ["alice@example.com — Cc, Bcc"]);

  // Negative: trailing garbage after comment, double address with comment, nested comment, unclosed comment
  document.getElementById("compose-cc").value = "alice@example.com (Alice) extra";
  document.getElementById("compose-bcc").value =
    "dave@example.com (Dave) <evil@example.com>, carol@example.com (a(b)), bob@example.com (unclosed";
  assert.equal(ui.run("openComposePreview(null)"), true);
  panel.open = true;
  input.value = "alice@example.com\nbob@example.com\ncarol@example.com\ndave@example.com";
  check.click();
  assert.match(status.textContent, /^Manual review needed/);
  assert.deepEqual(rows("Manual review"), [
    "Cc recipient 1 could not be read.",
    "Bcc recipient 1 could not be read.",
    "Bcc recipient 2 could not be read.",
    "Bcc recipient 3 could not be read.",
  ]);
  assert.deepEqual(rows("Missing from draft"), [
    "alice@example.com",
    "bob@example.com",
    "carol@example.com",
    "dave@example.com",
  ]);
  assert.deepEqual(errors, []);
});

test("compose-recipient-paste allows unquoted @ display names while rejecting double addresses, multi-@ bare addresses, and malformed comments", () => {
  // Positive: unquoted @ display names (aligned with compose-recipient-review.js)
  for (const validToken of [
    "Alice @ Corp <alice@example.com>",
    "Ops @ HQ <ops@example.com> (On-call)",
    "Alice@Corp <alice@example.com>",
    '"alice@other.example" <alice@example.com>',
    "alice@example.com (Alice)",
    "Alice (Work) <alice@example.com>",
    "Ops: Team <ops@example.com>",
  ]) {
    const single = pasteApi.parseRecipientToken(validToken);
    assert.ok(single, `Expected parseRecipientToken to accept: ${validToken}`);
    const batch = pasteApi.parseBatch(validToken, "", "To");
    assert.equal(batch.valid.length, 1, `Expected parseBatch valid=1 for: ${validToken}`);
    assert.equal(batch.invalid.length, 0, `Expected parseBatch invalid=0 for: ${validToken}`);
    assert.equal(batch.valid[0].email, single.email);
  }

  const list = pasteApi.parseRecipientTokens(
    "Alice @ Corp <alice@example.com>, Bob @ Ops <bob@example.com>, carol@example.com (Carol)",
  );
  assert.deepStrictEqual(
    list.chips.map(c => c.email),
    ["alice@example.com", "bob@example.com", "carol@example.com"],
  );
  assert.equal(list.remainder, "");

  // Negative: double addresses, malformed multi-@ bare addresses, and malformed comments
  for (const badToken of [
    "bob@example.com <alice@example.com>",
    "Bob bob@example.com <alice@example.com>",
    "bob@example.com (Bob) <alice@example.com>",
    "user@münchen.de <alice@example.com>",
    "Bob <bob@example.com> <alice@example.com>",
    "bob@example.com alice@example.com",
    "alice@corp@example.com",
    "a@b@c.com",
    "Alice <alice@corp@example.com>",
    "a@b.c@d.e <alice@example.com>",
    "Alice (unclosed <alice@example.com>",
    "Alice ) <alice@example.com>",
    "Alice (a(b)) <alice@example.com>",
    "alice@example.com (Alice) extra",
  ]) {
    assert.equal(pasteApi.parseRecipientToken(badToken), null, `Expected parseRecipientToken to reject: ${badToken}`);
    const batch = pasteApi.parseBatch(badToken, "", "To");
    assert.equal(batch.valid.length, 0, `Expected parseBatch valid=0 for: ${badToken}`);
    assert.equal(batch.invalid.length, 1, `Expected parseBatch invalid=1 for: ${badToken}`);
  }

  // Verify parity with composePolicy.addresses on valid inputs
  assert.deepStrictEqual(
    composePolicy.addresses("Alice @ Corp <alice@example.com>"),
    ["alice@example.com"],
  );
});

test("compose-table-paste ignores 2+ trailing blank lines while preserving quoted newlines and middle blank rows", t => {
  const { window, document, ctx, errors } = setupDom(t);
  vm.runInContext(tablePasteScript, ctx);

  const compose = document.getElementById("compose");
  const editor = document.getElementById("compose-editor");
  const toolbar = document.getElementById("compose-format-toolbar") || compose;
  const openBtn = document.getElementById("compose-paste-table-open");
  const textarea = document.getElementById("compose-paste-table-text");
  const preview = document.getElementById("compose-paste-table-preview");
  const status = document.getElementById("compose-paste-table-status");
  const insertBtn = document.getElementById("compose-paste-table-insert");

  compose.open = true;
  window.morrowComposeTablePaste.mount({
    compose,
    editor,
    toolbar,
    available: () => true,
    owner: () => "draft-1",
    authored: () => true,
    rememberRange: () => null,
    restoreRange: () => {},
    notify: () => {},
  });
  openBtn.click();

  const applyPaste = text => {
    const ev = new window.Event("paste", { bubbles: true, cancelable: true });
    ev.clipboardData = { getData: type => (type === "text/plain" ? text : "") };
    textarea.dispatchEvent(ev);
    assert.equal(ev.defaultPrevented, true);
  };

  // Positive: 2+ trailing blank lines (LF, CRLF, whitespace-only tail, >200 trailing blank lines)
  applyPaste("a\tb\n1\t2\n\n");
  assert.equal(insertBtn.disabled, false);
  assert.equal(preview.hidden, false);
  assert.equal(status.textContent, "2 rows × 2 columns");
  assert.equal(preview.querySelectorAll("tr").length, 2);

  applyPaste("a\tb\r\n1\t2\r\n\r\n   \r\n");
  assert.equal(insertBtn.disabled, false);
  assert.equal(status.textContent, "2 rows × 2 columns");

  applyPaste("a\tb\n1\t2" + "\n".repeat(250));
  assert.equal(insertBtn.disabled, false);
  assert.equal(status.textContent, "2 rows × 2 columns");

  // Positive: quoted multiline cells with internal blank lines + trailing blank lines
  applyPaste('a\tb\n"line1\n\nline2"\t2\n\n');
  assert.equal(insertBtn.disabled, false);
  assert.equal(status.textContent, "2 rows × 2 columns");
  assert.equal(preview.querySelectorAll("tr")[1].cells[0].querySelectorAll("br").length, 2);

  // Positive: quoted cell ending with blank lines + trailing blank lines outside quotes
  applyPaste('a\tb\n1\t"tail\n\n"\n\n');
  assert.equal(insertBtn.disabled, false);
  assert.equal(status.textContent, "2 rows × 2 columns");
  assert.equal(preview.querySelectorAll("tr")[1].cells[1].querySelectorAll("br").length, 2);

  // Positive: valid 2-cell blank row in the middle AND at the end before trailing blank lines
  applyPaste("a\tb\n\t\n1\t2\n\t\n\n");
  assert.equal(insertBtn.disabled, false);
  assert.equal(status.textContent, "4 rows × 2 columns");

  // Negative: middle unquoted blank line (without tab) still triggers uneven row error
  textarea.value = "a\tb\n\n1\t2\n\n";
  textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
  assert.equal(insertBtn.disabled, true);
  assert.equal(preview.hidden, true);
  assert.equal(status.textContent, "Row 2 has 1 cells. Expected 2.");

  // Negative: trailing quoted empty 1-cell row must not be stripped
  applyPaste('a\tb\n1\t2\n""\n');
  assert.equal(insertBtn.disabled, true);
  assert.equal(status.textContent, "Row 3 has 1 cells. Expected 2.");

  // Negative: unfinished quoted cell with trailing newlines still reports unfinished error
  applyPaste('a\tb\n1\t"unfinished\n\n');
  assert.equal(insertBtn.disabled, true);
  assert.equal(status.textContent, "A quoted cell is unfinished. Copy the cells again.");

  // Negative: leading blank line still reports missing table
  applyPaste("\na\tb\n1\t2");
  assert.equal(insertBtn.disabled, true);
  assert.match(status.textContent, /Copy at least two spreadsheet columns/);

  assert.deepEqual(errors, []);
});

test("compose-schedule-zone handles years 0001..9999 without RangeError while preserving DST fold/gap behavior", t => {
  const { window, document, ctx, errors } = setupDom(t);
  vm.runInContext(scheduleZoneScript, ctx);

  const zoneInput = document.getElementById("schedule-zone");
  const offsetsSelect = document.getElementById("schedule-offset");
  const offsetRow = document.getElementById("schedule-offset-row");
  const zoneApi = window.morrowComposeScheduleZone;

  // Boundary years (0001, 0500, 9999) across diverse time zones must never throw RangeError
  for (const [tz, val, nowIso, expectFuture] of [
    ["UTC", "9999-12-31T23:59", "2026-12-15T00:00:00Z", true],
    ["America/Los_Angeles", "9999-12-31T23:59", "2026-12-15T00:00:00Z", true],
    ["Pacific/Pago_Pago", "9999-12-31T23:59", "2026-12-15T00:00:00Z", true],
    ["Pacific/Kiritimati", "9999-12-31T23:59", "2026-12-15T00:00:00Z", true],
    ["Asia/Tokyo", "9999-12-31T23:59", "2026-12-15T00:00:00Z", true],
    ["UTC", "0500-06-15T12:00", "2026-12-15T00:00:00Z", false],
    ["Europe/London", "0500-06-15T12:00", "2026-12-15T00:00:00Z", false],
    ["UTC", "0001-01-01T00:00", "2026-12-15T00:00:00Z", false],
    ["Asia/Tokyo", "0001-01-01T00:00", "2026-12-15T00:00:00Z", false],
    ["America/Los_Angeles", "0001-01-01T00:00", "2026-12-15T00:00:00Z", false],
  ]) {
    zoneApi.reset();
    zoneInput.value = tz;
    const res = zoneApi.sync(true, val, new Date(nowIso));
    assert.ok(res, `Expected result for ${tz} ${val}`);
    if (expectFuture) {
      assert.ok(res.when instanceof window.Date, `Expected Date for ${tz} ${val}`);
      assert.equal(res.error, undefined);
      assert.match(res.description, new RegExp(tz.replace("/", "\\/")));
    } else {
      assert.equal(res.error, "Pick a time in the future.");
    }
  }

  // Year 0001 with historical now (1 BC) succeeds cleanly without false BC duplicate offset
  zoneApi.reset();
  zoneInput.value = "UTC";
  const y1Past = zoneApi.sync(true, "0001-01-01T00:00", new Date("0000-01-01T00:00:00Z"));
  assert.equal(y1Past.error, undefined);
  assert.equal(y1Past.when.toISOString(), "0001-01-01T00:00:00.000Z");
  assert.equal(offsetRow.hidden, true);

  // Year 0000 (1 BC) is rejected gracefully without throwing
  zoneApi.reset();
  zoneInput.value = "UTC";
  const y0 = zoneApi.sync(true, "0000-01-01T00:00", new Date("2026-12-15T00:00:00Z"));
  assert.equal(y0.error, "This clock time does not exist in the chosen time zone. Choose another time.");

  // DST fold (fall back) still prompts for offset choice and resolves both instants cleanly
  zoneApi.reset();
  zoneInput.value = "America/New_York";
  const dstNow = new Date("2026-01-01T00:00:00Z");
  const foldPrompt = zoneApi.sync(true, "2026-11-01T01:30", dstNow);
  assert.equal(foldPrompt.error, "This clock time occurs twice. Choose an offset.");
  assert.equal(offsetRow.hidden, false);
  assert.equal(offsetsSelect.options.length, 3);

  offsetsSelect.value = offsetsSelect.options[1].value;
  const foldFirst = zoneApi.sync(true, "2026-11-01T01:30", dstNow);
  assert.equal(foldFirst.when.toISOString(), "2026-11-01T05:30:00.000Z");

  offsetsSelect.value = offsetsSelect.options[2].value;
  const foldSecond = zoneApi.sync(true, "2026-11-01T01:30", dstNow);
  assert.equal(foldSecond.when.toISOString(), "2026-11-01T06:30:00.000Z");

  // DST gap (spring forward) still reports nonexistent clock time
  zoneApi.reset();
  zoneInput.value = "America/New_York";
  const gapRes = zoneApi.sync(true, "2026-03-08T02:30", dstNow);
  assert.equal(gapRes.error, "This clock time does not exist in the chosen time zone. Choose another time.");
  assert.equal(offsetRow.hidden, true);

  assert.deepEqual(errors, []);
});
