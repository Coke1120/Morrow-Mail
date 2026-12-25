// Offline unit and JSDOM renderer tests for Issue #807 (Calendar loaded-month search).
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const calendarSearch = require("../renderer/calendar-search");

const tick = () => new Promise((resolve) => setImmediate(resolve));
const waitCalendarSearchDebounce = () => new Promise((resolve) => setTimeout(resolve, 180));

function createStorage(seed = {}) {
  const map = new Map(Object.entries(seed));
  return {
    getItem: (key) => (map.has(String(key)) ? map.get(String(key)) : null),
    setItem: (key, value) => map.set(String(key), String(value)),
    removeItem: (key) => map.delete(String(key)),
    clear: () => map.clear(),
  };
}

function createSamplePayload(accountId = "box") {
  return {
    api: true,
    accountId,
    calendars: [
      { id: "personal", name: "Personal" },
      { id: "work", name: "Work" },
      { id: "holidays", name: "Holidays" },
    ],
    calendarIds: ["personal", "work"],
    events: [
      {
        id: "ev-unchecked",
        calendarId: "holidays",
        title: "Evening Pottery",
        location: "Community Hall",
        description: "Unchecked calendar should be excluded",
        start: "2026-10-10T18:00:00",
        end: "2026-10-10T19:00:00",
        allDay: false,
      },
      {
        id: "ev-pottery-late-work",
        calendarId: "work",
        title: "Evening Pottery",
        location: "Studio Annex 204",
        description: "Room change notice",
        start: "2026-10-29T18:00:00",
        end: "2026-10-29T19:30:00",
        allDay: false,
      },
      {
        id: "ev-pottery-early-personal",
        calendarId: "personal",
        title: "Evening Pottery",
        location: "Main Studio",
        description: "Weekly class",
        start: "2026-10-28T18:00:00",
        end: "2026-10-28T19:00:00",
        allDay: false,
      },
      {
        id: "ev-location-only",
        calendarId: "work",
        title: "Supplier Equipment Demo",
        location: "Warehouse Bay 4",
        description: "Visiting supplier showcase",
        start: "2026-10-27T14:00:00",
        end: "2026-10-27T15:00:00",
        allDay: false,
      },
      {
        id: "ev-desc-only",
        calendarId: "personal",
        title: "Weekly Review",
        location: "Desk",
        description: "Bring pottery apron and secret-desc-token",
        start: "2026-10-15T10:00:00",
        end: "2026-10-15T11:00:00",
        allDay: false,
      },
      {
        id: "ev-meeting-link-only",
        calendarId: "work",
        title: "Sync Call",
        location: "Online",
        description: "General notes",
        meetingLink: "https://meet.example.invalid/pottery-link-only",
        meetingUrl: "https://video.example.invalid/pottery-url-only",
        hangoutLink: "https://hangouts.example.invalid/pottery-hangout",
        onlineMeetingUrl: "https://teams.example.invalid/pottery-teams",
        conferenceData: { entryPoints: [{ uri: "https://conf.example.invalid/pottery" }] },
        start: "2026-10-16T09:00:00",
        end: "2026-10-16T10:00:00",
        allDay: false,
      },
      {
        id: "ev-other-month",
        calendarId: "personal",
        title: "Evening Pottery",
        location: "November Hall",
        start: "2026-11-05T18:00:00",
        end: "2026-11-05T19:00:00",
        allDay: false,
      },
    ],
  };
}

function createFixture(t) {
  const root = path.resolve(__dirname, "../renderer");
  const storage = createStorage({
    "morrow.calendarChecks": JSON.stringify({ box: ["personal", "work"], other: ["personal"] }),
  });
  const dom = new JSDOM(fs.readFileSync(path.join(root, "index.html"), "utf8"), {
    url: "https://fixture.invalid",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const { window } = dom;
  const { document } = window;
  Object.defineProperty(window, "localStorage", { value: storage, configurable: true });
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.HTMLElement.prototype.getBoundingClientRect = () => ({ left: 10, top: 20, right: 210, bottom: 52, width: 200, height: 32 });
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => dialog.setAttribute("open", "");
    dialog.close = () => {
      dialog.removeAttribute("open");
      dialog.dispatchEvent(new window.Event("close"));
    };
  }
  const vmCtx = dom.getInternalVMContext();
  const run = (code) => vm.runInContext(code, vmCtx);
  const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");
  generateFeatureCatalog();
  const { readScriptManifest, scriptsForRole } = require("../renderer/window-scripts");
  for (const file of scriptsForRole("main", readScriptManifest(document))) {
    if (file === "./app.js" || file === "./motion.bundle.js") continue;
    run(fs.readFileSync(path.resolve(root, file), "utf8"));
  }
  run(fs.readFileSync(path.join(root, "app.js"), "utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""));

  run(`
    wire();
    offerChangelog = async () => {};
    state.accounts = [
      { id: "box", email: "box@example.invalid", platform: "imap", imapSmtpProfile: "gmail", folders: { primary: [], more: [] } },
      { id: "other", email: "other@example.invalid", platform: "imap", imapSmtpProfile: "gmail", folders: { primary: [], more: [] } },
    ];
    state.accountId = state.calendarAccountId = "box";
    state.calendarCursor = new Date(2026, 9, 1);
    state.view = "calendar";
    globalThis.ipcCalls = [];
    globalThis.pendingMonthReads = [];
    globalThis.octoberPayload = ${JSON.stringify(createSamplePayload("box"))};
    globalThis.novemberPayload = {
      api: true,
      accountId: "box",
      calendars: [{ id: "personal", name: "Personal" }, { id: "work", name: "Work" }],
      calendarIds: ["personal", "work"],
      events: [],
    };
    globalThis.otherAccountPayload = {
      api: false,
      reason: "needs_auth",
      accountId: "other",
      calendars: [],
      events: [],
    };
    call = async (channel, payload) => {
      ipcCalls.push({ channel, payload });
      if (channel === "calendar:status") return { accounts: [{ id: "box", calendar: true }, { id: "other", calendar: false }] };
      if (channel === "calendar:list") {
        if (payload.accountId === "other") return otherAccountPayload;
        if (payload.timeMin === monthRange(2026, 9).timeMin) {
          return { ...octoberPayload, calendarIds: payload.calendarIds || octoberPayload.calendarIds };
        }
        if (globalThis.deferNextMonth) {
          return new Promise((resolve) => pendingMonthReads.push(resolve));
        }
        return { ...novemberPayload, calendarIds: payload.calendarIds || novemberPayload.calendarIds };
      }
      return {};
    };
  `);
  return { window, document, run };
}

test("unit: search indexes only title & location for checked calendars in the loaded month", () => {
  const payload = createSamplePayload("box");

  const pottery = calendarSearch.search("pottery", {
    payload,
    accountId: "box",
    checkedCalendarIds: ["personal", "work"],
    year: 2026,
    month: 9,
  });
  assert.equal(pottery.ok, true);
  assert.deepEqual(
    pottery.results.map((r) => [r.event.id, r.calendarName]),
    [
      ["ev-pottery-early-personal", "Personal"],
      ["ev-pottery-late-work", "Work"],
    ],
    "returns only checked-calendar events in loaded month sorted chronologically (28th before 29th)"
  );

  const locationOnly = calendarSearch.search("bay 4", {
    payload,
    accountId: "box",
    checkedCalendarIds: ["personal", "work"],
    year: 2026,
    month: 9,
  });
  assert.equal(locationOnly.ok, true);
  assert.deepEqual(locationOnly.results.map((r) => r.event.id), ["ev-location-only"]);

  const descOnly = calendarSearch.search("secret-desc-token", {
    payload,
    accountId: "box",
    checkedCalendarIds: ["personal", "work"],
    year: 2026,
    month: 9,
  });
  assert.equal(descOnly.ok, true);
  assert.equal(descOnly.results.length, 0, "description text must never be indexed");

  const linkOnly = calendarSearch.search("pottery-link-only", {
    payload,
    accountId: "box",
    checkedCalendarIds: ["personal", "work"],
    year: 2026,
    month: 9,
  });
  assert.equal(linkOnly.results.length, 0, "meetingLink must never be indexed");

  const blocked = calendarSearch.search("pottery", {
    payload: { api: false, reason: "needs_auth", calendars: [], events: [] },
    accountId: "box",
    checkedCalendarIds: ["personal", "work"],
    year: 2026,
    month: 9,
  });
  assert.equal(blocked.ok, false);
  assert.equal(blocked.results.length, 0);

  const authFailed = calendarSearch.search("pottery", {
    payload,
    accountId: "box",
    checkedCalendarIds: ["personal", "work"],
    year: 2026,
    month: 9,
    authFailed: true,
  });
  assert.equal(authFailed.ok, false);
  assert.equal(authFailed.results.length, 0);

  const wrongAccount = calendarSearch.search("pottery", {
    payload,
    accountId: "other",
    checkedCalendarIds: ["personal", "work"],
    year: 2026,
    month: 9,
  });
  assert.equal(wrongAccount.ok, false);
  assert.equal(wrongAccount.results.length, 0);

  assert.equal(
    calendarSearch.eventCoversMonth({ start: "2026-09-30T22:00:00", end: "2026-10-01T00:00:00", allDay: false }, 2026, 9),
    false,
    "event ending exactly at midnight of month start is excluded"
  );
  assert.equal(
    calendarSearch.eventCoversMonth({ start: "2026-09-30", end: "2026-10-02", allDay: true }, 2026, 9),
    true,
    "multi-day all-day event overlapping month start is included"
  );
});

test("JSDOM: keyboard search, scope badge, detail focus, uncheck recompute, zero-IPC no-result, and month/mailbox clear", async (t) => {
  const { window, document, run } = createFixture(t);
  await run("loadCalendar()");
  run("ipcCalls.length = 0");

  const input = document.getElementById("calendar-search-input");
  const scope = document.getElementById("calendar-search-scope");
  const results = document.getElementById("calendar-search-results");
  const detail = document.getElementById("calendar-detail");

  assert.ok(input && scope && results && detail);
  assert.equal(input.disabled, false);
  assert.match(scope.textContent, /Current mailbox/i);
  assert.match(scope.textContent, /Loaded month only/i);

  // 1. Keyboard search for "pottery"
  input.focus();
  input.value = "pottery";
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  await waitCalendarSearchDebounce();

  let buttons = [...results.querySelectorAll("button.calendar-search-result")];
  assert.equal(buttons.length, 2, "two checked-calendar matches, unchecked and link/desc-only excluded");
  assert.equal(buttons[0].dataset.eventId, "ev-pottery-early-personal");
  assert.match(buttons[0].textContent, /Personal/);
  assert.match(buttons[0].textContent, /28/);
  assert.equal(buttons[1].dataset.eventId, "ev-pottery-late-work");
  assert.match(buttons[1].textContent, /Work/);
  assert.match(buttons[1].textContent, /29/);

  // 2. Navigate with ArrowDown twice -> reaches second result, ArrowUp -> back to first, click opens & focuses detail
  input.dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  assert.equal(document.activeElement, buttons[0]);
  buttons[0].dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  assert.equal(document.activeElement, buttons[1]);
  buttons[1].dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true, cancelable: true }));
  assert.equal(document.activeElement, buttons[0]);
  buttons[0].dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true, cancelable: true }));
  assert.equal(document.activeElement, input);
  input.dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  buttons[0].dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  buttons[1].click();

  assert.equal(detail.hidden, false);
  assert.equal(document.activeElement, detail, "selecting result focuses existing details view");
  assert.match(detail.textContent, /Evening Pottery/);
  assert.match(detail.textContent, /Work/);
  assert.match(detail.textContent, /Studio Annex 204/);
  assert.equal(run("state.calendarFocusDay"), "2026-10-29");
  assert.equal(results.hidden, false, "results stay visible after opening until cleared or month changes");

  // 3. Location-only search + Enter from input focuses matching event detail
  input.focus();
  input.value = "warehouse bay 4";
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  await waitCalendarSearchDebounce();
  buttons = [...results.querySelectorAll("button.calendar-search-result")];
  assert.equal(buttons.length, 1);
  assert.equal(buttons[0].dataset.eventId, "ev-location-only");
  input.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  assert.match(detail.textContent, /Supplier Equipment Demo/);
  assert.match(detail.textContent, /Warehouse Bay 4/);
  assert.equal(document.activeElement, detail);

  // 4. Unchecking a calendar immediately recomputes results
  input.value = "pottery";
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  await waitCalendarSearchDebounce();
  assert.equal(results.querySelectorAll("button.calendar-search-result").length, 2);
  const workCheckbox = [...document.querySelectorAll("#calendar-list input[type='checkbox']")].find((el) => el.value === "work");
  assert.ok(workCheckbox);
  workCheckbox.checked = false;
  workCheckbox.dispatchEvent(new window.Event("change", { bubbles: true }));
  buttons = [...results.querySelectorAll("button.calendar-search-result")];
  assert.equal(buttons.length, 1);
  assert.equal(buttons[0].dataset.eventId, "ev-pottery-early-personal");

  // 5. No-result search makes zero provider calls
  run("ipcCalls.length = 0");
  input.value = "nonexistent-room-xyz";
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  await waitCalendarSearchDebounce();
  assert.equal(results.hidden, false);
  assert.equal(results.querySelectorAll("button.calendar-search-result").length, 0);
  assert.match(results.textContent, /No matching events in the loaded month/);
  assert.equal(run("ipcCalls.length"), 0, "no-result search makes zero provider IPC calls");

  // 6. Changing month immediately clears stale results even before async load finishes
  input.value = "pottery";
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  await waitCalendarSearchDebounce();
  assert.equal(results.querySelectorAll("button.calendar-search-result").length, 1);
  run("globalThis.deferNextMonth = true");
  document.getElementById("calendar-next").click();
  assert.equal(input.value, "", "month change clears stale query immediately");
  assert.equal(results.hidden, true, "month change clears stale results immediately");
  assert.equal(results.querySelectorAll("button.calendar-search-result").length, 0);
  run("pendingMonthReads[0]({ ...novemberPayload, calendarIds: ['personal'] })");
  await tick();
  await tick();
  assert.equal(results.hidden, true);

  // 7. Mailbox switch to needs_auth clears results and disables search (access check preserved)
  document.getElementById("calendar-prev").click();
  await tick();
  await tick();
  input.value = "pottery";
  input.dispatchEvent(new window.Event("input", { bubbles: true }));
  await waitCalendarSearchDebounce();
  assert.equal(results.querySelectorAll("button.calendar-search-result").length, 1);

  const accountSelect = document.getElementById("calendar-account");
  accountSelect.value = "other";
  accountSelect.dispatchEvent(new window.Event("change", { bubbles: true }));
  assert.equal(input.value, "");
  assert.equal(results.hidden, true);
  await tick();
  await tick();
  assert.equal(input.disabled, true, "needs_auth mailbox keeps search disabled");

  // 8. Features tab renders the new calendar-search catalog entry
  run("showFeatures()");
  assert.match(document.getElementById("features-catalog").textContent, /Search loaded month in Calendar/);
});
