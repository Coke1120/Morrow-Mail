"use strict";

const { describe, it } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

const display = require("../shared/display-format");
const folderCollapse = require("../shared/folder-collapse");

const ROOT = path.resolve(__dirname, "..");

describe("W18-FE-1 display-format target-timeZone & invalid-zone safety", () => {
  // 2026-03-31T22:30:00Z is Mar 31 in UTC and Apr 1 in Asia/Tokyo (+09:00)
  const boundary = new Date("2026-03-31T22:30:00.000Z");

  it("formats preset dates in target timeZone without 30-day mixed-timezone corruption", () => {
    const utc = { locale: "en-US", timeZone: "UTC" };
    const tokyo = { locale: "en-US", timeZone: "Asia/Tokyo" };

    assert.equal(display.formatDate(boundary, { dateFormat: "d mmm yyyy" }, utc), "31 Mar 2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "dd/mmmm/yyyy" }, utc), "31 March 2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "dd/mm/yyyy" }, utc), "31/03/2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "mm/dd/yyyy" }, utc), "03/31/2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "yyyy-mm-dd" }, utc), "2026-03-31");

    assert.equal(display.formatDate(boundary, { dateFormat: "d mmm yyyy" }, tokyo), "1 Apr 2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "dd/mmmm/yyyy" }, tokyo), "01 April 2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "dd/mm/yyyy" }, tokyo), "01/04/2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "mm/dd/yyyy" }, tokyo), "04/01/2026");
    assert.equal(display.formatDate(boundary, { dateFormat: "yyyy-mm-dd" }, tokyo), "2026-04-01");
  });

  it("aligns formatDateTime, formatMonthLabel, and formatListWhen to target timeZone", () => {
    const utc = { locale: "en-US", timeZone: "UTC" };
    const tokyo = { locale: "en-US", timeZone: "Asia/Tokyo" };
    const prefs = { dateFormat: "yyyy-mm-dd", timeFormat: "24h" };

    assert.equal(display.formatDateTime(boundary, prefs, utc), "2026-03-31, 22:30");
    assert.equal(display.formatDateTime(boundary, prefs, tokyo), "2026-04-01, 07:30");

    assert.equal(display.formatMonthLabel(boundary, { dateFormat: "yyyy-mm-dd" }, utc), "2026-03");
    assert.equal(display.formatMonthLabel(boundary, { dateFormat: "dd/mm/yyyy" }, utc), "03/2026");
    assert.equal(display.formatMonthLabel(boundary, { dateFormat: "yyyy-mm-dd" }, tokyo), "2026-04");
    assert.equal(display.formatMonthLabel(boundary, { dateFormat: "mm/dd/yyyy" }, tokyo), "04/2026");

    const utcNoon = new Date("2026-03-31T12:00:00.000Z");
    assert.equal(display.formatListWhen(boundary, utcNoon, prefs, utc), "22:30");
    assert.equal(display.formatListWhen(boundary, utcNoon, prefs, tokyo), "2026-04-01");

    const nyeUtc = new Date("2025-12-31T23:00:00.000Z");
    const newYear = new Date("2026-01-01T10:00:00.000Z");
    assert.match(display.formatListWhen(nyeUtc, newYear, { dateFormat: "system" }, utc), /2025/);
    assert.doesNotMatch(display.formatListWhen(nyeUtc, newYear, { dateFormat: "system" }, tokyo), /2025|2026/);
  });

  it("anchors weekdayLabels on UTC noon so Sunday..Saturday never shifts", () => {
    const expected = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    assert.deepEqual(display.weekdayLabels({ locale: "en-US", timeZone: "UTC" }), expected);
    assert.deepEqual(display.weekdayLabels({ locale: "en-US", timeZone: "Pacific/Honolulu" }), expected);
    assert.deepEqual(display.weekdayLabels({ locale: "en-US", timeZone: "Pacific/Kiritimati" }), expected);
    assert.deepEqual(
      display.weekdayLabels({ locale: "en-US", narrow: true, timeZone: "UTC" }),
      ["S", "M", "T", "W", "T", "F", "S"],
    );
  });

  it("ignores invalid timeZone values without throwing RangeError", () => {
    const bad = { locale: "en-US", timeZone: "Invalid/Zone" };
    const prefs = { dateFormat: "yyyy-mm-dd", timeFormat: "24h" };
    assert.ok(display.formatTime(boundary, prefs, bad).length > 0);
    assert.match(display.formatDate(boundary, prefs, bad), /^\d{4}-\d{2}-\d{2}$/);
    assert.ok(display.formatDateTime(boundary, prefs, bad).includes(", "));
    assert.ok(display.formatListWhen(boundary, boundary, prefs, bad).length > 0);
    assert.match(display.formatMonthLabel(boundary, prefs, bad), /^\d{4}-\d{2}$/);
    assert.equal(display.weekdayLabels(bad).length, 7);
  });
});

describe("W18-FE-1 folder-collapse non-collapsible, phantom chevron & hierarchy hardening", () => {
  it("never hides children of collapsible: false roots even when stored as collapsed", () => {
    const tree = [
      { id: "root", name: "Inbox", collapsible: false },
      { id: "sub", name: "Sub", parentId: "root" },
      { id: "leaf", name: "Leaf", parentId: "sub" },
    ];
    const rows = folderCollapse.visibleRows(tree, { a1: ["root"] }, "a1");
    assert.deepEqual(rows.map((r) => [r.id, r.hasChild, r.expanded]), [
      ["root", true, true],
      ["sub", true, true],
      ["leaf", false, true],
    ]);
  });

  it("filters invalid and self-parenting children so parents do not show phantom chevrons", () => {
    const tree = [
      { id: "p1", name: "Parent", parentId: "p1" },
      { id: "", name: "Empty", parentId: "p1" },
      { id: "   ", name: "Blank", parentId: "p1" },
      { id: "__proto__", name: "Proto", parentId: "p1" },
    ];
    const rows = folderCollapse.visibleRows(tree, {}, "a1");
    assert.deepEqual(rows.map((r) => [r.id, r.hasChild, r.expanded]), [["p1", false, true]]);
  });

  it("handles out-of-order parentId, trimmed IDs, and cyclic parentId chains safely", () => {
    const outOfOrder = [
      { id: " child ", name: "Child", parentId: " parent " },
      { id: " parent ", name: "Parent" },
    ];
    const collapsed = folderCollapse.visibleRows(outOfOrder, { a1: ["parent"] }, "a1");
    assert.deepEqual(collapsed.map((r) => [r.id.trim(), r.hasChild, r.expanded]), [["parent", true, false]]);

    const expanded = folderCollapse.visibleRows(outOfOrder, {}, "a1");
    assert.deepEqual(expanded.map((r) => [r.id.trim(), r.hasChild, r.expanded]), [
      ["child", false, true],
      ["parent", true, true],
    ]);

    const cyclic = [
      { id: "a", name: "A", parentId: "b" },
      { id: "b", name: "B", parentId: "a" },
    ];
    const cyclicOpen = folderCollapse.visibleRows(cyclic, {}, "a1");
    assert.deepEqual(cyclicOpen.map((r) => [r.id, r.hasChild, r.expanded]), [
      ["a", true, true],
      ["b", false, true],
    ]);
    const cyclicClosed = folderCollapse.visibleRows(cyclic, { a1: ["a"] }, "a1");
    assert.deepEqual(cyclicClosed.map((r) => [r.id, r.hasChild, r.expanded]), [["a", true, false]]);
  });

  it("normalizes IDs, ignores self-parent on ArrowLeft, and supports out-of-order ArrowRight in folderTreeKey", () => {
    const rows = [
      { id: " child ", parentId: " parent ", hasChild: false, expanded: true },
      { id: " parent ", parentId: "", hasChild: true, expanded: true },
      { id: " self ", parentId: " self ", hasChild: false, expanded: true },
    ];
    assert.deepEqual(folderCollapse.folderTreeKey(rows, 0, "ArrowLeft"), { type: "move", index: 1 });
    assert.deepEqual(folderCollapse.folderTreeKey(rows, 1, "ArrowRight"), { type: "move", index: 0 });
    assert.deepEqual(folderCollapse.folderTreeKey(rows, 2, "ArrowLeft"), { type: "parent", index: 2, id: "self" });
  });

  it("keeps shared modules free of DOM sinks and inline style mutations (CRLF-safe)", () => {
    for (const rel of ["shared/display-format.js", "shared/folder-collapse.js"]) {
      const text = fs.readFileSync(path.join(ROOT, rel), "utf8").replace(/\r?\n/g, "\n");
      assert.doesNotMatch(text, /\b(innerHTML|outerHTML|insertAdjacentHTML)\b/, rel);
      assert.doesNotMatch(text, /\.style\b/, rel);
    }
  });
});
