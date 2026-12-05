"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const calendar = require("../host/mail/calendar-api");
const { apiJson } = require("../host/mail/provider-http");

const root = path.resolve(__dirname, "..");
const crate = path.join(root, "rust", "calendar-service");
const target = path.join(crate, "target");
const executable = path.join(target, "debug", "morrow-calendar-service" + (process.platform === "win32" ? ".exe" : ""));
const cases = [];
const fixture = (label, request, expected) => cases.push({ label, request, expected });
function observed(action) {
  try { return action(); }
  catch (error) { return { error: { code: error.code, message: error.message } }; }
}

function run(command, args, input) {
  const result = spawnSync(command, args, {
    cwd: root, encoding: "utf8", input, timeout: 90_000, maxBuffer: 16 * 1024 * 1024,
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
  return result.stdout;
}

async function main() {
  process.env.TZ = "America/New_York";
  const calendarId = " primary ";
  const item = { id: " id ", summary: "Untitled?", location: " Office ", transparency: "transparent",
    description: '<p><a href="https://fixture.invalid">Link</a> <a href="javascript:no">Label</a></p><br/> &amp;lt;\0' };
  const start = { date: "2026-12-05" };
  const end = { date: "2026-12-06" };
  const google = { ...item, start, end };
  const graph = { ...item, subject: "Timed", showAs: "free", location: { displayName: " Room " },
    start: { dateTime: "2026-12-05T09:00:00.0000000", timeZone: "utc" },
    end: { dateTime: "2026-12-05T10:00:00.1200000+08:00", timeZone: "Asia/Hong_Kong" },
    body: { contentType: "TEXT", content: "Plain <text>\r\n" } };
  for (const [i, entry] of [
    google, { ...google, status: "cancelled" }, { ...google, start: {} },
    { ...google, start: { dateTime: "2026-12-05T09:00:00+08:00", date: start.date }, end: null },
    { ...google, id: "a".repeat(512) }, { ...google, id: "a".repeat(513) },
    { ...google, id: "bad\0id" }, { ...google, summary: "x".repeat(199) + "🌅",
      description: "x".repeat(7999) + "🌅" }, { ...google, summary: 0, description: false }, null,
  ].entries()) {
    fixture("Google event " + i, { op: "google", item: entry, calendarId }, calendar.normalizeGoogleEvent(entry, calendarId));
  }
  for (const [i, [entry, dates]] of [
    [graph], [{ ...graph, isAllDay: true }], [{ ...graph, isCancelled: true }],
    [{ ...graph, start: { dateTime: "2026-12-05T09:00:00", timeZone: "Pacific Standard Time" } }],
    [{ ...graph, body: { contentType: "html", content: '<p>Line<br>Two &gt; &nbsp;</p>' } }],
    [{ ...graph, body: null, bodyPreview: "Preview", end: {} }],
    [graph, ["", null]], [{ ...graph, start: {} }], [null],
  ].entries()) {
    fixture("Graph event " + i, { op: "graph", item: entry, calendarId, dates },
      calendar.normalizeGraphEvent(entry, calendarId, dates));
  }
  for (const [provider, normalize] of [["google", calendar.normalizeGoogleCalendar], ["graph", calendar.normalizeGraphCalendar]]) {
    for (const entry of [{ id: " x ", summary: "", name: "Outlook", isDefaultCalendar: true }, { id: "\0" }, null]) {
      fixture(provider + " calendar", { op: "calendar", provider, item: entry }, normalize(entry));
    }
  }
  for (const [i, [draft, updating]] of [
    [{ title: " All day ", allDay: true, start: start.date, end: end.date, location: " Office ", description: "<&>\r\n plain\0" }],
    [{ title: "Timed", start: "2026-12-05T09:00:00+08:00", end: "2026-12-05T10:00:00.0009+08:00" }],
    [{ title: "Boundary", start: "2026-02-30T24:00:00Z", end: "2026-03-04T00:00:00Z" }],
    [{ title: "Invalid", allDay: true, start: end.date, end: start.date }],
    [{ title: "Invalid", start: "invalid", end: "2026-12-06" }],
    [{ title: "x".repeat(201) }], [{ title: "🌅".repeat(101) }], [{ title: "Yo", description: "x".repeat(8001) }],
    [{ location: "", description: "" }, true], [{}, true], [{ title: "" }, true], [{ allDay: false }, true],
  ].entries()) {
    const result = observed(() => calendar.writeEvent(draft, updating));
    fixture("event draft " + i, { op: "write", draft, updating }, result);
    if (!result.error) {
      fixture("Google draft " + i, { op: "googleBody", draft: result }, calendar.googleEventBody(result));
      fixture("Graph draft " + i, { op: "graphBody", draft: result }, calendar.graphEventBody(result));
    }
  }
  for (const provider of ["google", "graph"]) {
    const nodeProvider = provider === "graph" ? "microsoft" : provider;
    for (const operationId of [undefined, "a".repeat(32), "A".repeat(32), 12]) {
      const draft = { title: "Create", start: start.date, end: end.date, allDay: true, operationId };
      if (operationId === undefined) delete draft.operationId;
      let expected;
      try {
        await calendar.createEvent(nodeProvider, "synthetic", calendarId, draft, async (_url, { body }) => {
          expected = JSON.parse(body);
          const response = provider === "google"
            ? { id: "new", start } : { id: "new", start: { dateTime: start.date } };
          return new Response(JSON.stringify(response));
        });
      } catch (error) {
        expected = { error: { code: error.code, message: error.message } };
      }
      assert.ok(expected, "Node calendar creation did not emit a result");
      fixture(provider + " create id", { op: "createBody", provider, draft }, expected);
    }
    let expected;
    const patch = { title: "Update" };
    try {
      await calendar.updateEvent(nodeProvider, "synthetic", calendarId, "event", patch,
        async () => new Response("{}", { status: 412 }));
    } catch (error) {
      expected = { ...error, message: error.message };
    }
    assert.ok(expected, "Node revision conflict did not throw");
    fixture(provider + " revision conflict", {
      op: "providerError", provider, status: 412, method: "PATCH", body: {}, retryAfter: "", nowMs: 0, updating: true,
    }, expected);
  }
  for (const value of ["a".repeat(512), "a".repeat(513), "a-b_13", "+/=", "a\n", "🌇", 31, null]) {
    fixture("Google page token", { op: "pageToken", value }, calendar.pageToken(value));
  }

  // The range function is private. Exercise the production source verbatim
  // without loading account state, secrets or the mail database.
  const sidecar = fs.readFileSync(path.join(root, "host", "mail", "sidecar.js"), "utf8");
  const monthMs = sidecar.match(/^const MONTH_MS = .*;$/m)?.[0];
  const monthWindow = sidecar.match(/^function monthWindow\([^]*?^}/m)?.[0];
  assert.ok(monthMs && monthWindow, "cannot find the production month window");
  const nodeWindow = new Function(monthMs + "\n" + monthWindow + "\nreturn monthWindow;")();
  for (const [start, end] of [
    ["2026-01-01", "2026-03-04"], ["2026-01-01", "2026-03-04T00:00:00.001Z"],
    ["2026-12-05T23:30:00-08:00", "2026-12-06T08:00:00Z"], ["2026-12-05", "2026-12-05"],
    ["invalid", "2026-12-05"], ["+010000-01-01T00:00:00Z", "+010000-01-02T00:00:00Z"],
    ["-000001-01-01T00:00:00Z", "-000001-01-02T00:00:00Z"],
  ]) {
    const range = nodeWindow(start, end);
    fixture("query window " + start, { op: "window", start, end }, range && [range.timeMin, range.timeMax]);
  }
  for (const [label, start, end, utcStart, utcEnd] of [
    ["DST gap", "2026-03-08T02:30:00.125", "2026-03-08T04:00", "2026-03-08T07:30:00.125Z", "2026-03-08T08:00:00.000Z"],
    ["DST fold", "2026-11-01T01:30", "2026-11-01T02:00", "2026-11-01T05:30:00.000Z", "2026-11-01T07:00:00.000Z"],
  ]) {
    const draft = { title: label, start, end };
    const written = calendar.writeEvent(draft);
    const range = nodeWindow(start, end);
    assert.deepEqual([written.start, written.end], [utcStart, utcEnd], label);
    assert.deepEqual([range.timeMin, range.timeMax], [utcStart, utcEnd], label);
    fixture(label + " draft", { op: "write", draft }, written);
    fixture(label + " window", { op: "window", start, end }, [range.timeMin, range.timeMax]);
  }
  for (const [provider, status, method, reasons = [], retryAfter = ""] of [
    ["google", 401, "GET"], ["google", 403, "GET", ["insufficientPermissions"]],
    ["google", 403, "GET", ["rateLimitExceeded", "quotaExceeded"], "3.5"],
    ["google", 403, "GET", ["rateLimitExceeded", "unknown"]],
    ["graph", 400, "GET"], ["graph", 403, "PATCH"], ["graph", 408, "POST"],
    ["graph", 429, "POST", [], "901"], ["graph", 429, "GET", [], "Thu, 01 Jan 1970 00:00:01 GMT"],
    ["graph", 429, "GET"], ["graph", 500, "GET"], ["graph", 500, "PATCH"],
  ]) {
    const nowMs = Date.now();
    const body = { error: { errors: reasons.map(reason => ({ reason })), code: "InefficientFilter", message: "private details" } };
    const url = provider === "google" ? "https://www.googleapis.com/calendar/v3/test" : "https://graph.microsoft.com/test";
    let expected;
    try {
      await apiJson(url, "synthetic", { method, fetchImpl: async () =>
        new Response(JSON.stringify(body), { status, headers: { "Retry-After": retryAfter } }) });
    } catch (error) {
      expected = { ...error, message: error.message };
    }
    assert.ok(expected, "Node provider failure did not throw");
    fixture(provider + " HTTP " + status + " " + method, { op: "providerError", provider, status, method, body, retryAfter, nowMs }, expected);
  }
  const compared = cases.length;

  // The pinned Node host has no CalDAV, invitations, ICS or incremental
  // sync implementation. These cases assert that independent wire contract.
  const property = (name, value, parameters) => ({ name, value, ...(parameters ? { parameters } : {}) });
  const line = "港".repeat(29) + ",semi;slash\\\nnext";
  const event = { properties: [
    property("UID", "fixture@example.invalid"), property("DTSTAMP", "20261201T010203Z"),
    property("DTSTART", "20261205", [["VALUE", "DATE"]]), property("DTEND", "20261206", [["VALUE", "DATE"]]),
    property("DESCRIPTION", line), property("STATUS", "CANCELLED"),
    property("RECURRENCE-ID", "20261205T090000", [["TZID", "Asia/Hong_Kong"]]),
    property("ATTENDEE", "mailto:fixture@example.invalid", [["CN", '"Chan: Lee"'], ["PARTSTAT", "TENTATIVE"]]),
  ] };
  const ics = [
    "BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//Morrow Mail//Calendar//EN", "BEGIN:VEVENT",
    "UID:fixture@example.invalid", "DTSTAMP:20261201T010203Z", "DTSTART;VALUE=DATE:20261205",
    "DTEND;VALUE=DATE:20261206", "DESCRIPTION:" + "港".repeat(21),
    " " + "港".repeat(8) + ",semi;slash".replace(",", "\\,").replace(";", "\\;") + "\\\\\\nnext",
    "STATUS:CANCELLED", "RECURRENCE-ID;TZID=Asia/Hong_Kong:20261205T090000",
    'ATTENDEE;CN="Chan: Lee";PARTSTAT=TENTATIVE:mailto:fixture@example.invalid',
    "END:VEVENT", "END:VCALENDAR", "",
  ].join("\r\n");
  // The attendee line reaches 74 bytes and the Unicode line reaches 75.
  assert.ok(ics.split("\r\n").every(value => Buffer.byteLength(value) <= 75));
  fixture("folded iCalendar", { op: "parseIcs", input: ics.replace("\r\n 港", "\r\n\t港") }, [event]);
  fixture("iCalendar rendering", { op: "buildIcs", events: [event] }, ics);
  const invalidIcs = { error: { code: "invalid", message: "Invalid iCalendar data." } };
  fixture("unbalanced iCalendar", { op: "parseIcs", input: "BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VCALENDAR" }, invalidIcs);
  fixture("over-limit iCalendar", { op: "parseIcs", input: "x".repeat(1024 * 1024 + 1) }, invalidIcs);
  const caldav = { href: "/calendar/fixture.ics", etag: '"one"', status: 200, calendarData: ics };
  fixture("CalDAV resource", { op: "calDav", resource: caldav }, { href: caldav.href, etag: caldav.etag, deleted: false, events: [event] });
  fixture("CalDAV deletion", { op: "calDav", resource: { href: caldav.href, status: 404 } }, { href: caldav.href, etag: null, deleted: true, events: [] });
  for (const [provider, response, target, state, wire] of [
    ["google", "needsAction", "calDav", "needsAction", "NEEDS-ACTION"],
    ["graph", "tentativelyAccepted", "google", "tentative", "tentative"],
    ["calDav", "DECLINED", "graph", "declined", "declined"],
    ["calDav", "ACCEPTED", "google", "accepted", "accepted"],
    ["calDav", "DELEGATED", "google", "delegated", null],
    ["graph", "organizer", "calDav", null, null],
  ]) {
    fixture("invitation RSVP " + response, { op: "rsvp", provider, response, target }, { state, wire });
  }
  for (const [value, expected] of [["opaque+/=_", "opaque+/=_"], ["bad\n token", null], ["", null]]) {
    fixture("incremental sync token", { op: "syncToken", value }, expected);
  }

  run("cargo", ["build", "--quiet", "--locked", "--manifest-path", path.join(crate, "Cargo.toml"), "--target-dir", target]);
  const stream = cases.map(({ request }) => JSON.stringify(request)).join("\n") + "\n";
  const actual = run(executable, [], stream).trimEnd().split("\n").map(line => JSON.parse(line));
  assert.equal(actual.length, cases.length);
  cases.forEach(({ label, expected }, i) => assert.deepEqual(actual[i], expected, label));
  console.log(`Calendar service PASS (${compared} Node parity cases, ${cases.length - compared} independent wire fixtures)`);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
