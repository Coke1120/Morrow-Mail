const assert = require("node:assert/strict");
const childProcess = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const helper = path.resolve(__dirname, "../rust/calendar-dates/target/release",
  process.platform === "win32" ? "morrow-calendar-dates.exe" : "morrow-calendar-dates");
const key = "MORROW_RUST_CALENDAR_DATES";
const accountId = "fixture-outlook-calendar";
const tokenKey = accountId + ":bundle";
const root = "https://graph.microsoft.com/v1.0/me/calendars";
const next = root + "/primary/calendarView?$skiptoken=fixture";
const params = { accountId, timeMin: "2026-02-01T00:00:00Z", timeMax: "2026-03-01T00:00:00Z", includeCoverage: true };

const point = (dateTime, timeZone = "UTC") => ({ dateTime, timeZone });
const first = [
  { id: "late", start: point("2026-02-28T00:00:00.0000000"), end: point("2026-03-01T00:00:00.0000000"), isAllDay: true },
  { id: "offsets", start: point("2026-02-01T00:30:00+14:00"), end: point("2026-02-01T01:30:00-0330") },
  { id: "utc", start: point(" 2026-02-01T11:30:00.0000000 ", "utc"), end: point("2026-02-01T12:30:00.120") },
  { id: "floating", start: point("2026-02-02T12:00:00", "Tokyo Standard Time"), showAs: "free" },
  { id: "lower-z", start: point("2026-02-02T12:00:00z") },
  { id: "missing-start" },
];
const second = Array.from({ length: 100 }, (_, index) => ({
  id: `page2-${index}`, subject: "訪問 — synthetic", start: point("2026-02-02T00:00:00"),
}));

async function run() {
  fs.accessSync(helper, fs.constants.X_OK);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-calendar-rust-"));
  Object.assign(process.env, { MORROW_MAIL_DIR: dir, MORROW_USER_DATA: dir, MORROW_MAIL_SECRETS: "memory" });
  const originalExec = childProcess.execFile;
  const originalFetch = global.fetch;
  let mode = "normal", nativeReplies = [], attempts = 0, beforeReply;
  childProcess.execFile = (exe, args, options, callback) => {
    assert.equal(exe, process.env[key]);
    assert.deepEqual(options.env, {});
    attempts++;
    return originalExec(exe, args, options, (error, output, stderr) => {
      if (!error && exe === helper) nativeReplies.push(JSON.parse(output));
      beforeReply?.();
      callback(error, output, stderr);
    });
  };
  const engine = require("../host/mail/engine");
  const db = require("../host/mail/db");
  const secrets = require("../host/mail/secrets");
  const config = require("../host/mail/oauth-config");
  const scope = config.BUNDLE_SCOPES.microsoft;
  const grant = JSON.stringify({ provider: "microsoft", purpose: "bundle", accessToken: "fixture-only",
    refreshToken: "fixture-refresh", expiresAt: Date.now() + 3600000, grantedScopes: scope, requestedScopes: scope });
  global.fetch = async (url, options) => {
    assert.equal(options.method, "GET");
    assert.equal(options.headers.authorization, "Bearer fixture-only");
    if (url.startsWith(root + "?")) return Response.json({ value: [{ id: "primary", name: "Fixture", isDefaultCalendar: true }] });
    if (url === next) return Response.json(mode === "provider-error" ? {} : { value: second });
    assert.equal(new URL(url).pathname, "/v1.0/me/calendars/primary/calendarView");
    assert.equal(new URL(url).searchParams.get("startDateTime"), "2026-02-01T00:00:00.000Z");
    const value = mode === "unicode" ? [{ id: "odd", isAllDay: true, start: point("2026-😀-01T00:00:00") }] : first;
    return Response.json({ value, "@odata.nextLink": next });
  };

  const list = () => engine.answer("calendar:list", [params]);
  function setHelper(exec) {
    if (exec) process.env[key] = exec;
    else delete process.env[key];
    nativeReplies = [];
    attempts = 0;
  }

  try {
    await engine.init();
    db.insertAccount({ id: accountId, email: "fixture@example.invalid", username: "fixture@example.invalid", profile: "outlook",
      createdAt: Date.now(), authKind: "oauth", imapHost: "outlook.office365.com", imapPort: 993, imapTls: true,
      smtpHost: "smtp-mail.outlook.com", smtpPort: 587, smtpTls: true });
    secrets.setPassword(tokenKey, grant);
    setHelper();
    const baseline = await list();
    assert.equal(baseline.success, true, JSON.stringify(baseline));
    assert.equal(attempts, 0);
    assert.deepEqual(baseline.data.incompleteCalendarIds, ["primary"]);
    assert.equal(baseline.data.truncated, false);
    assert.deepEqual(baseline.data.events.map(row => row.id), first.slice(0, -1).concat(second).map(row => row.id));
    const expectedDates = [
      ["2026-02-28", "2026-03-01"],
      ["2026-02-01T00:30:00+14:00", "2026-02-01T01:30:00-0330"],
      ["2026-02-01T11:30:00Z", "2026-02-01T12:30:00.120Z"],
      ["2026-02-02T12:00:00", ""],
      ["2026-02-02T12:00:00z", ""],
    ];
    assert.deepEqual(baseline.data.events.slice(0, 5).map(row => [row.start, row.end]), expectedDates);
    setHelper(helper);
    assert.deepEqual(await list(), baseline);
    assert.deepEqual(nativeReplies, [
      ["calendar-dates-v1", [...expectedDates, ["", ""]]],
      ["calendar-dates-v1", second.map(() => ["2026-02-02T00:00:00Z", ""])],
    ]);

    for (const exe of [path.join(dir, "unavailable"), process.execPath]) {
      setHelper(exe);
      assert.deepEqual(await list(), baseline);
      assert.equal(attempts, 2, "missing or incompatible helper should fall back");
    }
    mode = "unicode";
    setHelper();
    const unicode = await list();
    setHelper(helper);
    assert.deepEqual(await list(), unicode);
    assert.equal(attempts, 1, "the non-ASCII page uses JS while the next page can use Rust");

    mode = "provider-error";
    setHelper();
    const failure = await list();
    assert.equal(failure.error.code, "provider");
    setHelper(helper);
    assert.deepEqual(await list(), failure);

    mode = "normal";
    beforeReply = () => { beforeReply = undefined; secrets.deletePassword(tokenKey); };
    assert.equal((await list()).error.code, "conflict");
    secrets.setPassword(tokenKey, grant);

    const times = [[], []];
    for (let i = 0; i < 25; i++) {
      for (const variant of [i % 2, 1 - i % 2]) {
        setHelper(variant ? helper : undefined);
        const start = performance.now();
        const result = await list();
        times[variant].push(performance.now() - start);
        assert.deepEqual(result, baseline);
        assert.equal(nativeReplies.length, variant ? 2 : 0);
      }
    }
    for (const samples of times) samples.sort((a, b) => a - b);
    console.log(`calendar:list parity PASS (${baseline.data.events.length} events, two pages, 25 paired runs)`);
    console.log(`median JS ${times[0][12].toFixed(2)} ms; opt-in Rust ${times[1][12].toFixed(2)} ms (includes two child launches)`);
  } finally {
    childProcess.execFile = originalExec;
    global.fetch = originalFetch;
    await db.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

run().catch(error => { console.error(error); process.exitCode = 1; });
