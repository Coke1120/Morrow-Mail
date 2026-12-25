"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const readLf = rel => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r?\n/g, "\n");
const indexHtml = readLf("renderer/index.html");
const sanitizerJs = readLf("renderer/mail-html-sanitizer.js");
const composeFormatJs = readLf("renderer/compose-format.js");
const tablePasteJs = readLf("renderer/compose-table-paste.js");
const previewJs = readLf("renderer/attachment-data-preview.js");

// 1. compose-table-paste preserves [data-compose-reply-quote] styles under strict CSP
{
  const dom = new JSDOM(indexHtml, { url: "http://127.0.0.1/renderer/index.html", runScripts: "outside-only" });
  try {
    const { window } = dom;
    const { document } = window;
    const ctx = dom.getInternalVMContext();
    window.TextEncoder = TextEncoder;
    for (const d of document.querySelectorAll("dialog")) {
      d.showModal = () => { d.open = true; };
      d.close = () => { d.open = false; };
    }
    vm.runInContext(sanitizerJs, ctx);
    vm.runInContext(composeFormatJs, ctx);
    vm.runInContext(tablePasteJs, ctx);

    const compose = document.getElementById("compose");
    const editor = document.getElementById("compose-editor");
    const toolbar = document.getElementById("compose-format-toolbar") || compose;
    compose.open = true;
    const replyHtml = '<div>Intro</div><div data-compose-reply-quote="1" style="border-left:2px solid #ccc;color:rgb(25, 60, 52)"><p style="color:rgb(25, 60, 52)">Quoted text</p></div>';
    window.morrowComposeFormat.hydrate(editor, replyHtml);

    let parkCalls = 0;
    const origSanitizer = window.morrowMailSanitizer;
    window.morrowMailSanitizer = Object.freeze({
      ...origSanitizer,
      parkStyles(html) { parkCalls += 1; return origSanitizer.parkStyles(html); },
    });

    // Simulate Chromium strict CSP execCommand("insertHTML") dropping inline style attrs while keeping data-mail-style
    document.execCommand = (cmd, _ui, html) => {
      assert.equal(cmd, "insertHTML");
      for (const el of editor.querySelectorAll("[data-compose-reply-quote], [data-compose-reply-quote] *")) {
        if (el.hasAttribute("style")) el.removeAttribute("style");
      }
      const holder = document.createElement("div");
      holder.innerHTML = html;
      const first = editor.firstChild;
      while (holder.firstChild) editor.insertBefore(holder.firstChild, first);
      return true;
    };

    window.morrowComposeTablePaste.mount({
      compose, editor, toolbar,
      available: () => true, owner: () => "draft-1", authored: () => true,
      rememberRange: () => document.createRange(), restoreRange: () => {},
      notify: msg => { throw new Error(`Unexpected notify: ${msg}`); },
    });

    document.getElementById("compose-paste-table-open").click();
    const textarea = document.getElementById("compose-paste-table-text");
    const pasteEv = new window.Event("paste", { bubbles: true, cancelable: true });
    pasteEv.clipboardData = { getData: t => (t === "text/plain" ? "Item\tQty\nPen\t3" : "") };
    textarea.dispatchEvent(pasteEv);
    document.getElementById("compose-paste-table-form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));

    const captured = window.morrowComposeFormat.capture(editor);
    assert.ok(parkCalls >= 1, "insertHTML must pass table markup through parkStyles");
    assert.ok(captured.includes("<table"), "captured draft must include inserted table");
    assert.ok(captured.includes("rgb(25, 60, 52)"), "reply-quote inline color must survive table paste under strict CSP");
  } finally {
    dom.window.close();
  }
}

// 2. attachment-data-preview: partial-instant, dual-TZID flight, year 0001..0099, render(null)
{
  const dom = new JSDOM('<div id="attachment-preview-data" hidden></div><p id="attachment-preview-status" hidden></p>', {
    url: "http://127.0.0.1/",
    runScripts: "outside-only",
  });
  try {
    const { window } = dom;
    const { document } = window;
    vm.runInContext(previewJs, dom.getInternalVMContext());
    const api = window.morrowAttachmentDataPreview;
    const container = document.getElementById("attachment-preview-data");
    const status = document.getElementById("attachment-preview-status");

    api.render({
      type: "ics",
      total: 4,
      events: [
        {
          uid: "partial-1", summary: "Mixed TZ Meeting", allDay: false,
          start: { raw: "20260715T140000Z", iso: "2026-07-15T14:00:00Z", utc: true, dateOnly: false, tzid: "UTC" },
          end: { raw: "20260715T160000", iso: "2026-07-15T16:00:00", utc: false, dateOnly: false, tzid: "FLE Standard Time" },
        },
        {
          uid: "partial-2", summary: "Reverse Mixed", allDay: false,
          start: { raw: "20260715T090000", iso: "2026-07-15T09:00:00", utc: false, dateOnly: false, tzid: "" },
          end: { raw: "20260715T140000Z", iso: "2026-07-15T14:00:00Z", utc: true, dateOnly: false, tzid: "UTC" },
        },
        {
          uid: "flight-1", summary: "NRT to LAX", allDay: false,
          start: { raw: "20260715T170000", iso: "2026-07-15T17:00:00", utc: false, dateOnly: false, tzid: "Asia/Tokyo" },
          end: { raw: "20260715T110000", iso: "2026-07-15T11:00:00", utc: false, dateOnly: false, tzid: "America/Los_Angeles" },
        },
        {
          uid: "ancient-1", summary: "Year 50 Event", allDay: true,
          start: { raw: "00500301", iso: "0050-03-01", utc: false, dateOnly: true, tzid: "" },
          end: { raw: "00500303", iso: "0050-03-03", utc: false, dateOnly: true, tzid: "" },
        },
      ],
    }, status, { timeZone: "Asia/Hong_Kong", locale: "en-US" });

    const cards = [...container.querySelectorAll("article")];
    assert.equal(cards.length, 4);

    // Partial-instant 1: end time must not be dropped; original must show both timezones
    const t0 = cards[0].querySelector(".ics-event-time").textContent;
    const z0 = cards[0].querySelector(".ics-event-tz").textContent;
    assert.ok(t0.includes("2026-07-15 16:00:00") && t0.includes("FLE Standard Time"), `Expected end time in primary, got: ${t0}`);
    assert.ok(z0.includes("UTC") && z0.includes("FLE Standard Time"), `Expected both TZs in original, got: ${z0}`);

    // Partial-instant 2: floating start + UTC end
    const t1 = cards[1].querySelector(".ics-event-time").textContent;
    const z1 = cards[1].querySelector(".ics-event-tz").textContent;
    assert.ok(t1.includes("2026-07-15 09:00:00") && t1.includes("Asia/Hong_Kong"), `Expected both endpoints in primary, got: ${t1}`);
    assert.ok(z1.includes("Floating") && z1.includes("UTC"), `Expected Floating -> UTC in original, got: ${z1}`);

    // Dual-TZID flight: both timezones preserved in original
    const z2 = cards[2].querySelector(".ics-event-tz").textContent;
    assert.ok(z2.includes("Asia/Tokyo") && z2.includes("America/Los_Angeles"), `Expected dual TZID in original, got: ${z2}`);

    // Year 0050 all-day: must not remap to 1950
    const t3 = cards[3].querySelector(".ics-event-time").textContent;
    assert.ok(!t3.includes("1950") && t3.includes("50"), `Year 0050 all-day remapped: ${t3}`);

    // Year 0050 timed UTC event: must not remap to 1950
    api.render({
      type: "ics",
      total: 1,
      events: [{
        uid: "ancient-timed", summary: "Year 50 Timed", allDay: false,
        start: { raw: "00500301T120000Z", iso: "0050-03-01T12:00:00Z", utc: true, dateOnly: false, tzid: "UTC" },
      }],
    }, status, { timeZone: "UTC", locale: "en-US" });
    const tAncient = container.querySelector(".ics-event-time").textContent;
    assert.ok(!tAncient.includes("1950"), `Timed year 0050 must not remap to 1950, got: ${tAncient}`);

    // render(null) and render(undefined) must not throw and must clear/hide container
    assert.doesNotThrow(() => api.render(null, status));
    assert.equal(container.hidden, true);
    assert.equal(container.children.length, 0);
    assert.doesNotThrow(() => api.render(undefined, status));
    assert.equal(container.hidden, true);
  } finally {
    dom.window.close();
  }
}

console.log("W14-FE-1 table paste and ICS preview regression checks passed.");
