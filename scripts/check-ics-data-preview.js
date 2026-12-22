"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");
const jsPath = path.join(root, "renderer/attachment-data-preview.js");
const cssPath = path.join(root, "renderer/attachment-data-preview.css");

const jsSource = fs.readFileSync(jsPath, "utf8").replace(/\r\n/g, "\n");
const cssSource = fs.readFileSync(cssPath, "utf8").replace(/\r\n/g, "\n");

// 1. Static XSS / security / CSS guards
assert.doesNotMatch(jsSource, /\binnerHTML\b|\bouterHTML\b|\binsertAdjacentHTML\b/,
  "attachment-data-preview.js must never use innerHTML/outerHTML/insertAdjacentHTML");
assert.doesNotMatch(jsSource, /createElement\(\s*["']a["']\s*\)/,
  "ICS preview must not create clickable <a> elements");
assert.match(cssSource, /\.ics-event-card\b/, "CSS must style .ics-event-card");
assert.match(cssSource, /\.ics-prepare-btn:focus-visible\b/, "CSS must provide focus-visible ring for prepare button");

// 2. Minimal zero-dependency DOM harness
class MockElement {
  constructor(tagName) {
    this.tagName = String(tagName).toUpperCase();
    this.className = "";
    this.textContent = "";
    this.hidden = false;
    this.type = "";
    this.scope = "";
    this.children = [];
    this.listeners = new Map();
  }

  append(...nodes) {
    for (const node of nodes) {
      if (node !== null && node !== undefined) this.children.push(node);
    }
  }

  replaceChildren(...nodes) {
    this.children = [];
    this.append(...nodes);
  }

  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }

  click() {
    for (const fn of this.listeners.get("click") || []) fn({ target: this });
  }

  createCaption() {
    const el = new MockElement("caption");
    this.append(el);
    return el;
  }

  createTHead() {
    const el = new MockElement("thead");
    this.append(el);
    return el;
  }

  createTBody() {
    const el = new MockElement("tbody");
    this.append(el);
    return el;
  }

  insertRow() {
    const tr = new MockElement("tr");
    this.append(tr);
    return tr;
  }

  insertCell() {
    const td = new MockElement("td");
    this.append(td);
    return td;
  }
}

function walk(node, visit) {
  visit(node);
  for (const child of node.children || []) {
    if (child && typeof child === "object") walk(child, visit);
  }
}

function collectAll(rootNode, predicate) {
  const out = [];
  walk(rootNode, (node) => {
    if (predicate(node)) out.push(node);
  });
  return out;
}

function collectText(rootNode) {
  const chunks = [];
  walk(rootNode, (node) => {
    if (node.textContent) chunks.push(node.textContent);
  });
  return chunks.join("\n");
}

function loadHarness() {
  const container = new MockElement("div");
  container.hidden = true;
  const status = new MockElement("div");
  status.hidden = true;

  const document = {
    getElementById(id) {
      return id === "attachment-preview-data" ? container : null;
    },
    createElement(tag) {
      return new MockElement(tag);
    },
  };
  const window = {};
  vm.runInNewContext(jsSource, { window, document, Intl, Date, Array, Object, String, Number, Boolean });
  return { api: window.morrowAttachmentDataPreview, container, status };
}

// 3. ICS rendering: UTC + TZID + All-Day + Cancelled + XSS/plain-text URL + optional prepare slot
{
  const { api, container, status } = loadHarness();
  const sample = {
    type: "ics",
    method: "REQUEST",
    calendarName: "Clinic & Travel",
    total: 3,
    shortened: true,
    events: [
      {
        uid: "evt-1",
        summary: "Dental Checkup <img src=x onerror=alert(1)>",
        start: { raw: "20260510T140000Z", iso: "2026-05-10T14:00:00Z", utc: true, dateOnly: false, tzid: "UTC" },
        end: { raw: "20260510T150000Z", iso: "2026-05-10T15:00:00Z", utc: true, dateOnly: false, tzid: "UTC" },
        allDay: false,
        location: "Central Clinic, Room 4B",
        organizer: "Dr. Chan",
        organizerEmail: "clinic@example.com",
        status: "CONFIRMED",
        description: "Bring ID.\nJoin link: https://evil.example/phish",
        url: "https://clinic.example/booking/123",
      },
      {
        uid: "evt-2",
        summary: "NYC Partner Sync",
        start: { raw: "20260715T090000", iso: "2026-07-15T09:00:00", utc: false, dateOnly: false, tzid: "America/New_York" },
        end: { raw: "20260715T103000", iso: "2026-07-15T10:30:00", utc: false, dateOnly: false, tzid: "America/New_York" },
        allDay: false,
        location: "",
        organizer: "",
        organizerEmail: "host@example.com",
        status: "CANCELLED",
        description: "",
        url: "",
      },
      {
        uid: "evt-3",
        summary: "Public Holiday",
        start: { raw: "20261225", iso: "2026-12-25", utc: false, dateOnly: true, tzid: "" },
        end: { raw: "20261226", iso: "2026-12-26", utc: false, dateOnly: true, tzid: "" },
        allDay: true,
        location: "",
        organizer: "",
        organizerEmail: "",
        status: "",
        description: "",
        url: "",
      },
    ],
  };

  // Without onPrepareCalendarEvent: strictly read-only, zero buttons
  api.render(sample, status, { timeZone: "Asia/Hong_Kong", locale: "en-US" });
  assert.equal(container.hidden, false);
  assert.equal(status.hidden, false);
  assert.match(status.textContent, /Showing 3 of 3 events/);
  assert.match(status.textContent, /Read-only preview/);
  assert.match(status.textContent, /shortened for preview/);

  const cards = collectAll(container, (n) => n.tagName === "ARTICLE");
  assert.equal(cards.length, 3);
  assert.equal(collectAll(container, (n) => n.tagName === "A").length, 0, "must not render <a> links");
  assert.equal(collectAll(container, (n) => n.tagName === "IMG").length, 0, "must not inject <img>");
  assert.equal(collectAll(container, (n) => n.tagName === "BUTTON").length, 0, "no prepare button without callback");

  const card1Text = collectText(cards[0]);
  assert.ok(card1Text.includes("Dental Checkup <img src=x onerror=alert(1)>"), "XSS string stays literal text");
  assert.ok(card1Text.includes("Asia/Hong_Kong"), "shows local timezone");
  assert.ok(card1Text.includes("Original timezone: UTC"), "shows original UTC timezone");
  assert.ok(card1Text.includes("10:00 PM") || card1Text.includes("22:00"), "14:00 UTC converts to 22:00 HKT");
  assert.ok(card1Text.includes("Dr. Chan <clinic@example.com>"));
  assert.ok(card1Text.includes("https://clinic.example/booking/123"));
  assert.ok(card1Text.includes("https://evil.example/phish"));

  const card2Badges = collectAll(cards[1], (n) => n.className.includes("ics-status-badge"));
  assert.equal(card2Badges.length, 1);
  assert.equal(card2Badges[0].textContent, "Cancelled");
  assert.ok(card2Badges[0].className.includes("is-cancelled"));

  const card2Text = collectText(cards[1]);
  assert.ok(card2Text.includes("Original timezone: America/New_York"));
  assert.ok(card2Text.includes("9:00 PM") || card2Text.includes("21:00"), "09:00 EDT converts to 21:00 HKT");

  const card3Text = collectText(cards[2]);
  assert.ok(card3Text.includes("All day"));
  assert.ok(card3Text.includes("All day · Dec 25, 2026"), "RFC 5545 exclusive DTEND=20261226 renders single day");
  assert.ok(!card3Text.includes("Dec 26, 2026"), "exclusive DTEND must not show next day");

  // With onPrepareCalendarEvent: renders button per event and passes exact event + index
  const prepared = [];
  api.render(sample, status, {
    timeZone: "Asia/Hong_Kong",
    locale: "en-US",
    onPrepareCalendarEvent(event, index, payload) {
      prepared.push({ uid: event.uid, index, type: payload.type });
    },
  });
  const buttons = collectAll(container, (n) => n.tagName === "BUTTON");
  assert.equal(buttons.length, 3);
  buttons[1].click();
  assert.deepEqual(prepared, [{ uid: "evt-2", index: 1, type: "ics" }]);

  // Multi-day all-day event subtracts 1 day from RFC 5545 exclusive DTEND
  api.render(
    {
      type: "ics",
      method: "",
      calendarName: "",
      total: 1,
      shortened: false,
      events: [
        {
          uid: "evt-multiday",
          summary: "Year-End Break",
          start: { raw: "20261225", iso: "2026-12-25", utc: false, dateOnly: true, tzid: "" },
          end: { raw: "20261228", iso: "2026-12-28", utc: false, dateOnly: true, tzid: "" },
          allDay: true,
          location: "",
          organizer: "",
          organizerEmail: "",
          status: "",
          description: "",
          url: "",
        },
      ],
    },
    status,
    { timeZone: "Asia/Hong_Kong", locale: "en-US" }
  );
  const multiDayCards = collectAll(container, (n) => n.tagName === "ARTICLE");
  assert.equal(multiDayCards.length, 1);
  const multiDayText = collectText(multiDayCards[0]);
  assert.ok(
    multiDayText.includes("All day · Dec 25, 2026 – Dec 27, 2026"),
    "multi-day all-day event shows inclusive end date Dec 27, 2026"
  );
  assert.ok(!multiDayText.includes("Dec 28, 2026"), "exclusive DTEND=20261228 must not appear");

  // Empty ICS file renders friendly empty message
  api.render({ type: "ics", method: "", calendarName: "", events: [], total: 0, shortened: false }, status);
  assert.match(collectText(container), /No calendar events found/);
  assert.match(status.textContent, /Showing 0 of 0 events/);

  // Existing CSV and clear() behavior remains intact
  api.render({ type: "csv", columns: 2, total: 1, shortened: false, rows: [["A", "B"]] }, status);
  assert.equal(collectAll(container, (n) => n.tagName === "TABLE").length, 1);
  assert.match(status.textContent, /Showing 1 of 1 rows/);
  api.clear();
  assert.equal(container.hidden, true);
  assert.equal(container.children.length, 0);
}

console.log("ICS attachment data preview checks passed.");
