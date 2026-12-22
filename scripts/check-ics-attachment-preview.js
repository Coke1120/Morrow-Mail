"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");
const appPath = path.join(root, "renderer/app.js");
const previewPath = path.join(root, "renderer/attachment-data-preview.js");
const overlapsPath = path.join(root, "renderer/calendar-overlaps.js");
const featureJsonPath = path.join(root, "renderer/features/900-ics-attachment-preview.json");
const expectedFeaturePath = path.join(root, "scripts/check-boot-path/features/900-ics-attachment-preview.json");

const appSource = fs.readFileSync(appPath, "utf8").replace(/\r\n/g, "\n");
const previewSource = fs.readFileSync(previewPath, "utf8").replace(/\r\n/g, "\n");
const overlapsSource = fs.readFileSync(overlapsPath, "utf8").replace(/\r\n/g, "\n");

function extractFunction(source, name) {
  const signature = new RegExp(`(?:async\\s+)?function\\s+${name}\\s*\\(`);
  const match = signature.exec(source);
  assert.ok(match, `Expected function ${name} in renderer/app.js`);
  const start = match.index;
  const openBrace = source.indexOf("{", start);
  assert.ok(openBrace > start, `Missing body for function ${name}`);
  let depth = 0;
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;
  let escaped = false;
  for (let i = openBrace; i < source.length; i += 1) {
    const ch = source[i];
    const next = source[i + 1];
    if (inLineComment) {
      if (ch === "\n") inLineComment = false;
      continue;
    }
    if (inBlockComment) {
      if (ch === "*" && next === "/") {
        inBlockComment = false;
        i += 1;
      }
      continue;
    }
    if (inSingle) {
      if (!escaped && ch === "'") inSingle = false;
      escaped = !escaped && ch === "\\";
      continue;
    }
    if (inDouble) {
      if (!escaped && ch === '"') inDouble = false;
      escaped = !escaped && ch === "\\";
      continue;
    }
    if (inTemplate) {
      if (!escaped && ch === "`") inTemplate = false;
      escaped = !escaped && ch === "\\";
      continue;
    }
    if (ch === "/" && next === "/") {
      inLineComment = true;
      i += 1;
      continue;
    }
    if (ch === "/" && next === "*") {
      inBlockComment = true;
      i += 1;
      continue;
    }
    if (ch === "'") { inSingle = true; escaped = false; continue; }
    if (ch === '"') { inDouble = true; escaped = false; continue; }
    if (ch === "`") { inTemplate = true; escaped = false; continue; }
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(start, i + 1);
    }
  }
  throw new Error(`Unterminated function ${name}`);
}

// 1. Static wiring & security checks
assert.match(
  appSource,
  /const\s+isData\s*=\s*kind\s*===\s*"csv"\s*\|\|\s*kind\s*===\s*"tsv"\s*\|\|\s*kind\s*===\s*"zip"\s*\|\|\s*kind\s*===\s*"ics"/,
  "previewAttachment must route kind === 'ics' through mail:previewAttachmentData (isData)"
);
assert.match(
  appSource,
  /onPrepareCalendarEvent/,
  "previewAttachment must wire onPrepareCalendarEvent for ICS previews"
);

const openIcsFnSrc = extractFunction(appSource, "openCalendarEditorFromIcsEvent");
assert.doesNotMatch(
  openIcsFnSrc,
  /\binnerHTML\b|\bouterHTML\b|\binsertAdjacentHTML\b/,
  "openCalendarEditorFromIcsEvent must never use innerHTML/outerHTML/insertAdjacentHTML"
);
assert.doesNotMatch(
  openIcsFnSrc,
  /calendar:createEvent|calendar:updateEvent/,
  "openCalendarEditorFromIcsEvent must never write to calendar directly"
);

// 2. Feature manifest existence & 4-tuple parity
assert.ok(fs.existsSync(featureJsonPath), "renderer/features/900-ics-attachment-preview.json must exist");
assert.ok(fs.existsSync(expectedFeaturePath), "scripts/check-boot-path/features/900-ics-attachment-preview.json must exist");
const featureJson = JSON.parse(fs.readFileSync(featureJsonPath, "utf8"));
const expectedTuple = JSON.parse(fs.readFileSync(expectedFeaturePath, "utf8"));
assert.deepEqual(
  [featureJson.id, featureJson.title, featureJson.category, featureJson.blurb],
  expectedTuple,
  "Feature manifest and expected 4-tuple must match exactly"
);

// 3. Minimal DOM harness for runtime verification
class MockClassList {
  constructor() {
    this.set = new Set();
  }
  add(...items) { items.forEach((i) => this.set.add(i)); }
  remove(...items) { items.forEach((i) => this.set.delete(i)); }
  toggle(item, force) {
    const on = force === undefined ? !this.set.has(item) : Boolean(force);
    if (on) this.set.add(item);
    else this.set.delete(item);
    return on;
  }
  contains(item) { return this.set.has(item); }
}

class MockElement {
  constructor(tagName, id = "", doc = null) {
    this.tagName = String(tagName).toUpperCase();
    this.id = id;
    this.ownerDocument = doc;
    this.className = "";
    this.classList = new MockClassList();
    this.textContent = "";
    this.value = "";
    this.type = "";
    this.checked = false;
    this.readOnly = false;
    this.disabled = false;
    this.hidden = false;
    this.open = false;
    this.dataset = {};
    this.style = {};
    this.options = [];
    this.children = [];
    this.parentNode = null;
    this.isConnected = true;
    this.listeners = new Map();
    this.attributes = new Map();
  }
  getAttribute(name) { return this.attributes.has(name) ? this.attributes.get(name) : null; }
  setAttribute(name, val) { this.attributes.set(name, String(val)); }
  removeAttribute(name) { this.attributes.delete(name); }
  append(...nodes) {
    for (const node of nodes) {
      if (node && typeof node === "object") {
        node.parentNode = this;
        this.children.push(node);
      }
    }
  }
  appendChild(node) { this.append(node); return node; }
  replaceChildren(...nodes) {
    this.children = [];
    this.append(...nodes);
  }
  contains(other) {
    let cur = other;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentNode;
    }
    return false;
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  dispatchEvent(event) {
    event.target = event.target || this;
    for (const fn of this.listeners.get(event.type) || []) fn(event);
    if (this.ownerDocument) {
      for (const fn of this.ownerDocument.captureListeners.get(event.type) || []) fn(event);
    }
  }
  focus() {
    if (this.ownerDocument) this.ownerDocument.activeElement = this;
  }
  click() {
    this.focus();
    this.dispatchEvent({ type: "click", target: this });
  }
  showModal() {
    this.open = true;
  }
  close() {
    this.open = false;
    this.dispatchEvent({ type: "close", target: this });
  }
  querySelectorAll() { return []; }
}

function collectAll(node, predicate, out = []) {
  if (predicate(node)) out.push(node);
  for (const child of node.children || []) collectAll(child, predicate, out);
  return out;
}

function buildRuntime() {
  const byId = new Map();
  const doc = {
    body: null,
    documentElement: null,
    activeElement: null,
    captureListeners: new Map(),
    getElementById(id) { return byId.get(id) || null; },
    createElement(tag) { return new MockElement(tag, "", doc); },
    addEventListener(type, fn, capture) {
      if (capture) {
        if (!doc.captureListeners.has(type)) doc.captureListeners.set(type, []);
        doc.captureListeners.get(type).push(fn);
      }
    },
    querySelector(sel) {
      if (sel === "label[for='calendar-end']") return byId.get("__calendar-end-label") || null;
      return null;
    },
  };
  doc.body = new MockElement("body", "", doc);
  doc.documentElement = new MockElement("html", "", doc);
  doc.activeElement = doc.body;

  const reg = (tag, id) => {
    const el = new MockElement(tag, id, doc);
    byId.set(id, el);
    return el;
  };

  const previewDialog = reg("dialog", "attachment-preview");
  const previewData = reg("div", "attachment-preview-data");
  previewData.hidden = true;
  const previewStatus = reg("p", "attachment-preview-status");
  previewStatus.hidden = true;
  previewDialog.append(previewStatus, previewData);

  const calDialog = reg("dialog", "calendar-event-dialog");
  reg("h2", "calendar-dialog-title");
  reg("button", "calendar-save");
  reg("button", "calendar-delete");
  reg("input", "calendar-event-title");
  reg("p", "calendar-title-note");
  const calPick = reg("select", "calendar-pick");
  calPick.options = [{ value: "cal-primary" }];
  calPick.value = "cal-primary";
  reg("input", "calendar-location");
  reg("textarea", "calendar-description");
  reg("p", "calendar-description-note");
  reg("input", "calendar-all-day");
  reg("label", "__calendar-end-label");
  const calStart = reg("input", "calendar-start");
  calStart.type = "datetime-local";
  const calEnd = reg("input", "calendar-end");
  calEnd.type = "datetime-local";
  reg("p", "calendar-overlap-status");
  reg("p", "calendar-form-status");
  const readerSource = reg("section", "calendar-reader-source");
  readerSource.hidden = true;
  reg("strong", "calendar-reader-mailbox");
  reg("p", "calendar-reader-excerpt");
  reg("p", "calendar-reader-timing");
  calDialog.append(readerSource, calStart, calEnd);

  const statuses = [];
  const ipcCalls = [];
  let destinationEnabled = true;

  const account = { id: "acc-1", email: "leo@example.com" };
  const payload = {
    accountId: "acc-1",
    api: true,
    timeMin: "2026-05-01T00:00:00.000Z",
    timeMax: "2026-12-31T23:59:59.000Z",
    calendarIds: ["cal-primary"],
    calendars: [{ id: "cal-primary", name: "Primary" }],
    truncated: false,
    incompleteCalendarIds: [],
    events: [
      {
        id: "existing-1",
        calendarId: "cal-primary",
        title: "Existing Standup",
        allDay: false,
        start: "2026-05-10T14:30:00.000Z",
        end: "2026-05-10T15:30:00.000Z",
      },
      {
        id: "existing-allday",
        calendarId: "cal-primary",
        title: "Winter Break",
        allDay: true,
        start: "2026-12-25",
        end: "2026-12-26",
      },
    ],
  };

  const state = {
    calendarPayload: payload,
    calendarIds: ["cal-primary"],
    calendarId: "cal-primary",
    calendarFocusDay: "2026-05-10",
    calendarCursor: new Date("2026-05-10T00:00:00.000Z"),
  };

  const calendarSourceConnections = new WeakMap();
  calendarSourceConnections.set(payload, { connection: "conn-1", revision: 1 });
  const calendarRevisions = new Map([["acc-1", 1]]);
  const calendarAuthFailures = new Set();

  const fns = [
    "localDateStamp",
    "plusDays",
    "toDateTimeLocal",
    "calendarDraft",
    "canRestoreDialogFocus",
    "rememberDialogReturnFocus",
    "restoreDialogReturnFocus",
    "installDialogFocusRestore",
    "openDialog",
    "closeDialog",
    "attachmentPreviewKind",
    "syncAllDayInputs",
    "clearCalendarReaderDraft",
    "openCalendarEditor",
    "calendarFormTimes",
    "paintCalendarOverlaps",
    "resolveIcsDateTimeForEditor",
    "openCalendarEditorFromIcsEvent",
  ].map((name) => extractFunction(appSource, name));

  const windowObj = {
    document: doc,
    HTMLDialogElement: MockElement,
    morrowAttachmentDataKind: require(path.join(root, "shared/attachment-data-kind")),
  };

  const sandbox = {
    window: windowObj,
    globalThis: null,
    document: doc,
    Intl,
    Date,
    Math,
    Array,
    Object,
    String,
    Number,
    Boolean,
    Set,
    Map,
    WeakMap,
    RegExp,
    JSON,
    $: (id) => doc.getElementById(id),
    state,
    calendarSourceConnections,
    calendarRevisions,
    calendarAuthFailures,
    calendarWritePending: false,
    calendarEditorGeneration: 0,
    calendarEditorAccountId: "",
    calendarEditingId: "",
    calendarEditingIdentity: null,
    calendarTimedSnapshot: null,
    calendarCreateAttempt: null,
    calendarReaderDraft: null,
    dialogReturnFocus: new WeakMap(),
    dialogCloseGen: new WeakMap(),
    dialogClosePromise: new WeakMap(),
    motionApi: () => null,
    clearDialogMotion: () => {},
    calendarAccount: () => account,
    contextAccountProof: (id) => (id === "acc-1" ? "conn-1" : ""),
    calendarEventKey: (e) => (e ? `${e.calendarId || ""}:${e.id || ""}` : ""),
    formatEventDetailWhen: (e) => `${e.start}–${e.end}`,
    fillCalendarPick: (cals) => {
      calPick.options = cals.map((c) => ({ value: c.id }));
      calPick.value = cals[0]?.id || "";
    },
    readerCalendarDestination: (accountId) => {
      if (!destinationEnabled || accountId !== "acc-1") return null;
      return { account, calendars: payload.calendars };
    },
    showStatus: (msg, isError) => statuses.push({ msg, isError: !!isError }),
    call: (channel, arg) => {
      ipcCalls.push({ channel, arg });
      return Promise.resolve({ ok: true });
    },
  };
  sandbox.globalThis = sandbox;

  vm.runInNewContext(previewSource, sandbox);
  vm.runInNewContext(overlapsSource, sandbox);
  vm.runInNewContext(fns.join("\n\n") + "\ninstallDialogFocusRestore(window);", sandbox);

  return {
    sandbox,
    doc,
    byId,
    statuses,
    ipcCalls,
    setDestinationEnabled(v) { destinationEnabled = v; },
  };
}

// 4. Execute end-to-end runtime assertions
const rt = buildRuntime();
const { sandbox, doc, byId, statuses, ipcCalls } = rt;

// 4a. attachmentPreviewKind recognizes ICS variants and rejects mismatched MIME
assert.equal(sandbox.attachmentPreviewKind({ mimeType: "text/calendar", filename: "invite.ics" }), "ics");
assert.equal(sandbox.attachmentPreviewKind({ mimeType: "text/calendar; charset=utf-8; method=REQUEST", filename: "event.txt" }), "ics");
assert.equal(sandbox.attachmentPreviewKind({ mimeType: "application/ics", filename: "booking" }), "ics");
assert.equal(sandbox.attachmentPreviewKind({ mimeType: "application/octet-stream", filename: "flight.ICS" }), "ics");
assert.equal(sandbox.attachmentPreviewKind({ mimeType: "text/plain", filename: "clinic.ics" }), "ics");
assert.equal(sandbox.attachmentPreviewKind({ filename: "bare.ics" }), "ics");
assert.equal(sandbox.attachmentPreviewKind({ mimeType: "application/pdf", filename: "fake.ics" }), "pdf");
assert.equal(sandbox.attachmentPreviewKind({ mimeType: "text/html", filename: "trick.ics" }), "");

// 4b. Multi-event ICS preview + Prepare calendar event… prefill + overlap check + focus restore
const sampleIcs = {
  type: "ics",
  method: "REQUEST",
  calendarName: "Appointments",
  total: 3,
  shortened: false,
  events: [
    {
      uid: "evt-utc",
      summary: "Clinic Follow-Up",
      start: { raw: "20260510T140000Z", iso: "2026-05-10T14:00:00Z", utc: true, dateOnly: false, tzid: "UTC" },
      end: { raw: "20260510T150000Z", iso: "2026-05-10T15:00:00Z", utc: true, dateOnly: false, tzid: "UTC" },
      allDay: false,
      location: "Central Clinic, Room 4B",
      organizer: "Dr. Chan",
      organizerEmail: "clinic@example.com",
      status: "CONFIRMED",
      description: "Bring medical card.",
      url: "https://clinic.example/booking/1",
    },
    {
      uid: "evt-tzid-cancelled",
      summary: "Partner Sync",
      start: { raw: "20260715T090000", iso: "2026-07-15T09:00:00", utc: false, dateOnly: false, tzid: "America/New_York" },
      end: { raw: "20260715T103000", iso: "2026-07-15T10:30:00", utc: false, dateOnly: false, tzid: "America/New_York" },
      allDay: false,
      location: "Conference Room A",
      organizer: "Host",
      organizerEmail: "host@example.com",
      status: "CANCELLED",
      description: "Cancelled due to travel.",
      url: "",
    },
    {
      uid: "evt-allday",
      summary: "Holiday Closure",
      start: { raw: "20261225", iso: "2026-12-25", utc: false, dateOnly: true, tzid: "" },
      end: { raw: "20261227", iso: "2026-12-27", utc: false, dateOnly: true, tzid: "" },
      allDay: true,
      location: "Office",
      organizer: "",
      organizerEmail: "",
      status: "CONFIRMED",
      description: "Two-day holiday.",
      url: "",
    },
  ],
};

const email = { id: "msg-1", accountId: "acc-1", folderId: "INBOX", bodyEpoch: 1 };
const file = { id: "att-1", filename: "booking.ics", mimeType: "text/calendar" };

const previewDialog = byId.get("attachment-preview");
previewDialog.showModal();
sandbox.window.morrowAttachmentDataPreview.render(sampleIcs, byId.get("attachment-preview-status"), {
  onPrepareCalendarEvent(icsEvent, eventIndex, payload) {
    sandbox.openCalendarEditorFromIcsEvent(email, file, icsEvent, eventIndex, payload, () => true);
  },
});

const buttons = collectAll(byId.get("attachment-preview-data"), (n) => n.tagName === "BUTTON");
assert.equal(buttons.length, 3, "Each VEVENT card should have a Prepare calendar event… button");

// Event 1: Timed UTC -> prefill + overlap with Existing Standup + zero writes + focus restore
buttons[0].click();
assert.equal(byId.get("calendar-event-dialog").open, true, "Add event dialog must open");
assert.equal(byId.get("calendar-event-title").value, "Clinic Follow-Up");
assert.equal(byId.get("calendar-location").value, "Central Clinic, Room 4B");
assert.ok(byId.get("calendar-description").value.includes("Bring medical card."));
assert.equal(byId.get("calendar-all-day").checked, false);
assert.equal(byId.get("calendar-start").value, sandbox.toDateTimeLocal("2026-05-10T14:00:00.000Z"));
assert.equal(byId.get("calendar-end").value, sandbox.toDateTimeLocal("2026-05-10T15:00:00.000Z"));
assert.match(byId.get("calendar-overlap-status").textContent, /Overlaps in checked calendars:.*Existing Standup/,
  "Overlap check must detect conflict with Existing Standup");
assert.equal(byId.get("calendar-reader-source").hidden, false);
assert.equal(ipcCalls.length, 0, "Preparing event must perform zero calendar writes");

// Close dialog -> focus must restore to buttons[0] via installDialogFocusRestore
byId.get("calendar-event-dialog").close();
assert.equal(doc.activeElement, buttons[0], "Closing calendar dialog must restore focus to the Prepare button");

// Event 2: Multi-event selection + TZID + CANCELLED warning
buttons[1].click();
assert.equal(byId.get("calendar-event-dialog").open, true);
assert.equal(byId.get("calendar-event-title").value, "Partner Sync");
assert.equal(byId.get("calendar-location").value, "Conference Room A");
assert.equal(byId.get("calendar-all-day").checked, false);
assert.equal(byId.get("calendar-start").value, sandbox.toDateTimeLocal("2026-07-15T13:00:00.000Z"));
assert.equal(byId.get("calendar-end").value, sandbox.toDateTimeLocal("2026-07-15T14:30:00.000Z"));
assert.match(byId.get("calendar-reader-timing").textContent, /cancelled/i,
  "Cancelled ICS event must show an explicit cancellation notice");
assert.equal(ipcCalls.length, 0, "Preparing cancelled event must perform zero writes");
byId.get("calendar-event-dialog").close();
assert.equal(doc.activeElement, buttons[1]);

// Event 3: All-day event preserves exclusive end date and triggers all-day overlap check
buttons[2].click();
assert.equal(byId.get("calendar-event-dialog").open, true);
assert.equal(byId.get("calendar-event-title").value, "Holiday Closure");
assert.equal(byId.get("calendar-all-day").checked, true);
assert.equal(byId.get("calendar-start").type, "date");
assert.equal(byId.get("calendar-end").type, "date");
assert.equal(byId.get("calendar-start").value, "2026-12-25");
assert.equal(byId.get("calendar-end").value, "2026-12-27");
assert.match(byId.get("calendar-overlap-status").textContent, /Overlaps in checked calendars:.*Winter Break/,
  "All-day overlap check must detect conflict with Winter Break");
assert.equal(ipcCalls.length, 0);
byId.get("calendar-event-dialog").close();

// 4c. Calendar not loaded -> does not open dialog, surfaces guidance, zero writes
rt.setDestinationEnabled(false);
statuses.length = 0;
buttons[0].click();
assert.equal(byId.get("calendar-event-dialog").open, false, "Dialog must not open when calendar is not loaded");
assert.ok(statuses.some((s) => s.isError && /Open Calendar/i.test(s.msg)), "Must guide user to open Calendar first");
assert.match(byId.get("attachment-preview-status").textContent, /Open Calendar/i,
  "Must also show calendar guidance inside the open preview dialog");
assert.equal(ipcCalls.length, 0);

console.log("ICS attachment preview wiring checks passed.");
