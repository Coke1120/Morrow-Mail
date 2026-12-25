"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const favs = require("../shared/favorite-folders");

function loadCalendarOverlaps() {
  const filePath = path.join(__dirname, "../renderer/calendar-overlaps.js");
  const code = fs.readFileSync(filePath, "utf8").replace(/\r?\n/g, "\n");
  const ctx = vm.createContext({ globalThis: {} });
  ctx.globalThis = ctx;
  vm.runInContext(code, ctx, { filename: "renderer/calendar-overlaps.js" });
  return ctx.morrowCalendarOverlaps;
}

function basePayload(overrides = {}) {
  return {
    api: true,
    timeMin: "2026-12-18T00:00:00Z",
    timeMax: "2026-12-20T00:00:00Z",
    calendarIds: ["cal-1"],
    calendars: [{ id: "cal-1", name: "Work" }],
    truncated: false,
    incompleteCalendarIds: [],
    events: [],
    ...overrides,
  };
}

test("calendar-overlaps: rejects V8 date rollover, -00:00 unknown offset, trailing garbage, and loose allDay", () => {
  const { inspect } = loadCalendarOverlaps();
  const payload = basePayload({ timeMin: "2026-02-01T00:00:00Z", timeMax: "2026-03-10T00:00:00Z" });
  // V8 Date.parse("2026-02-31T10:00:00Z") silently rolls over to 2026-03-03
  assert.strictEqual(inspect({ start: "2026-02-31T10:00:00Z", end: "2026-02-31T11:00:00Z", allDay: false }, ["cal-1"], payload), null);
  // RFC 3339 -00:00 unknown local offset must be rejected
  assert.strictEqual(inspect({ start: "2026-12-18T09:00:00-00:00", end: "2026-12-18T10:00:00-00:00", allDay: false }, ["cal-1"], basePayload()), null);
  assert.strictEqual(inspect({ start: "2026-12-18T09:00:00-0000", end: "2026-12-18T10:00:00-0000", allDay: false }, ["cal-1"], basePayload()), null);
  // allDay trailing garbage rejected
  assert.strictEqual(inspect({ start: "2026-12-18GARBAGE", end: "2026-12-19GARBAGE", allDay: true }, ["cal-1"], basePayload()), null);
  // Non-boolean allDay ("false") must not be treated as truthy all-day
  assert.strictEqual(inspect({ start: "2026-12-18T09:00:00Z", end: "2026-12-18T10:00:00Z", allDay: "false" }, ["cal-1"], basePayload()), null);
  const badEventRes = inspect(
    { start: "2026-12-18T08:00:00Z", end: "2026-12-18T08:30:00Z", allDay: false },
    ["cal-1"],
    basePayload({ events: [{ calendarId: "cal-1", title: "Bad allDay", start: "2026-12-18T09:00:00Z", end: "2026-12-19T09:00:00Z", allDay: "false" }] }),
  );
  assert.strictEqual(badEventRes.overlaps.size, 0);
  assert.strictEqual(badEventRes.complete, false);
});

test("calendar-overlaps: detects sub-millisecond boundary overlaps and rounds coverage inward", () => {
  const { inspect } = loadCalendarOverlaps();
  const res = inspect(
    { start: "2026-12-18T09:30:00.000Z", end: "2026-12-18T10:00:00.000Z", allDay: false },
    ["cal-1"],
    basePayload({
      events: [
        { calendarId: "cal-1", title: "Sub-ms overrun", start: "2026-12-18T09:00:00.000Z", end: "2026-12-18T09:30:00.000500Z", allDay: false },
      ],
    }),
  );
  assert.strictEqual(res.overlaps.size, 1);
  assert.strictEqual(res.overlaps.get("cal-1").count, 1);
  assert.strictEqual(res.complete, true);

  // timeMin with sub-ms rounds inward, so coverage is incomplete for exact boundary start
  const subMinRes = inspect(
    { start: "2026-12-18T09:00:00.000Z", end: "2026-12-18T10:00:00.000Z", allDay: false },
    ["cal-1"],
    basePayload({ timeMin: "2026-12-18T09:00:00.000500Z", timeMax: "2026-12-18T12:00:00.000Z" }),
  );
  assert.strictEqual(subMinRes.complete, false);
});

test("calendar-overlaps: handles malformed payloads safely without throwing", () => {
  const { inspect } = loadCalendarOverlaps();
  const validProposed = { start: "2026-12-18T09:00:00Z", end: "2026-12-18T10:00:00Z", allDay: false };

  assert.strictEqual(inspect(null, ["cal-1"], basePayload()), null);
  const nullIds = inspect(validProposed, null, basePayload());
  assert.strictEqual(nullIds.overlaps.size, 0);
  assert.strictEqual(nullIds.complete, false);

  const badIds = inspect(validProposed, ["cal-1"], basePayload({ calendarIds: 123 }));
  assert.strictEqual(badIds.overlaps.size, 0);
  assert.strictEqual(badIds.complete, false);

  const nullCal = inspect(validProposed, ["cal-1"], basePayload({ calendars: [null, { id: "cal-1", name: "Work" }] }));
  assert.strictEqual(nullCal.complete, true);

  const badEvents = inspect(validProposed, ["cal-1"], basePayload({ events: "bad" }));
  assert.strictEqual(badEvents.complete, false);

  const badIncomplete = inspect(validProposed, ["cal-1"], basePayload({ incompleteCalendarIds: {} }));
  assert.strictEqual(badIncomplete.complete, false);

  const apiFalse = inspect(validProposed, ["cal-1"], basePayload({ api: false }));
  assert.strictEqual(apiFalse.complete, false);

  // Non-function eventKey does not throw when editingKey is provided
  const noFnKey = inspect(
    validProposed,
    ["cal-1"],
    basePayload({
      events: [{ calendarId: "cal-1", title: "Self", start: "2026-12-18T09:00:00Z", end: "2026-12-18T10:00:00Z", allDay: false }],
    }),
    "edit-1",
    null,
  );
  assert.strictEqual(noFnKey.overlaps.size, 1);
});

test("favorite-folders: pin backfills providerId and refreshes folderId in place", () => {
  const seeded = [{ accountId: "a1", folderId: "Projects" }, { accountId: "a1", folderId: "Archive" }];
  const backfilled = favs.pin(seeded, { accountId: "a1", folderId: "Projects", providerId: "prov-1" });
  assert.deepStrictEqual(backfilled, [
    { accountId: "a1", folderId: "Projects", providerId: "prov-1" },
    { accountId: "a1", folderId: "Archive" },
  ]);

  const refreshed = favs.pin(backfilled, { accountId: "a1", folderId: "Projects-Renamed", providerId: "prov-1" });
  assert.deepStrictEqual(refreshed, [
    { accountId: "a1", folderId: "Projects-Renamed", providerId: "prov-1" },
    { accountId: "a1", folderId: "Archive" },
  ]);

  // Non-string IDs rejected cleanly by isPinned / unpin
  assert.strictEqual(favs.isPinned(refreshed, 123, "Projects-Renamed"), false);
  assert.deepStrictEqual(favs.unpin(refreshed, null, "Projects-Renamed"), refreshed);
});

test("favorite-folders: resolve trims account/folder IDs and avoids blank labels or raw ID mailbox fallback", () => {
  const resolved = favs.resolve(
    [{ accountId: "a1", folderId: "Reports" }],
    [
      {
        account: { id: " a1 ", label: "   ", email: "alice@example.com" },
        folders: [{ id: " Reports ", name: "   ", providerId: " prov-r " }],
      },
    ],
    { labelForFolder: () => "   " },
  );
  assert.strictEqual(resolved.length, 1);
  assert.strictEqual(resolved[0].available, true);
  assert.strictEqual(resolved[0].accountMissing, false);
  assert.strictEqual(resolved[0].folderId, "Reports");
  assert.strictEqual(resolved[0].providerId, "prov-r");
  assert.strictEqual(resolved[0].label, "Reports");
  assert.strictEqual(resolved[0].mailboxLabel, "alice@example.com");
  assert.strictEqual(resolved[0].fullMailboxLabel, "alice@example.com");
});

test("W19-FE-1 modules obey CSP and prototype-pollution hygiene (CRLF-safe)", () => {
  for (const rel of ["../renderer/calendar-overlaps.js", "../shared/favorite-folders.js"]) {
    const text = fs.readFileSync(path.join(__dirname, rel), "utf8").replace(/\r?\n/g, "\n");
    assert.strictEqual(text.includes("innerHTML"), false, `${rel} must not use innerHTML`);
    assert.strictEqual(/\.\s*style\s*[.=]/.test(text), false, `${rel} must not write element.style`);
  }
  assert.deepStrictEqual(favs.normalize([{ accountId: "__proto__", folderId: "INBOX" }]), []);
  assert.deepStrictEqual(favs.normalize([{ accountId: "a1", folderId: "constructor" }]), []);
});
