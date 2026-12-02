"use strict";

// Real Electron renderer/preload and the production SQLite handlers. Synthetic
// mailbox data only; no live provider clients, accounts or credentials.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const fixture = require("./mail-performance-fixture");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-mail-filters-"));
// Run with MORROW_FILTERS_TZ=America/Santiago to exercise a midnight DST jump.
const timeZone = process.env.MORROW_FILTERS_TZ || "America/New_York";
Object.assign(process.env, { TZ: timeZone, MORROW_MAIL_DIR: temp, MORROW_USER_DATA: temp,
  MORROW_AI_CONFIG_DIR: temp, MORROW_MAIL_SECRETS: "memory" });
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const engine = require("../host/mail/engine");
const db = require("../host/mail/db");
const remote = require("../host/mail/remote");
const local = require("../host/mail/local-folders");
const calls = [], outbound = [];
remote.withClient = async () => { outbound.push("mail client"); throw new Error("Unexpected provider client"); };
global.fetch = async () => { outbound.push("fetch"); throw new Error("Unexpected fetch"); };

const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const ask = (channel, params) => engine.answer(channel, [params]);
const ok = data => ({ success: true, data });
const localDay = (year, month, date, hours = 0, minutes = 0, seconds = 0, ms = 0) =>
  new Date(year, month - 1, date, hours, minutes, seconds, ms).toISOString();
const set = (id, value) => `document.getElementById(${JSON.stringify(id)}).value = ${JSON.stringify(value)};`;
const subjects = "state.emails.map(row => row.subject).sort()";

function seed() {
  for (const id of ["office", "club"]) {
    db.insertAccount({ ...fixture.account, id, email: id + "@fixture.invalid" });
    db.replaceFolders(id, [...fixture.folders, { path: "Drafts", name: "Drafts", wellKnown: "drafts" }]);
  }
  const ordinary = Array.from({ length: 194 }, (_, i) => fixture.message(i + 8, {
    id: `extra-${i}`, subject: `Credit note older wording ${i}`, date: localDay(2026, 4, 1), listSortTs: i + 100,
    to: ["other@fixture.invalid"],
  }));
  const make = (uid, label, date, extra = {}) => fixture.message(uid, {
    id: label, subject: (label.startsWith("sent") || label === "draft") ? label : "Credit note " + label, date, listSortTs: uid, dateSource: "header",
    to: ["other@fixture.invalid"], ...extra,
  });
  const edge = [
    make(1, "start", localDay(2026, 3, 1), { to: ["Keys Team <KEYS@FIXTURE.INVALID>", "office@fixture.invalid"] }),
    make(2, "end", localDay(2026, 3, 31, 23, 59, 59, 999), { cc: ["Keys Team <Keys@fixture.invalid>"] }),
    make(3, "middle", localDay(2026, 3, 8, 23, 59), { to: ["keys@fixture.invalid"], cc: ["KEYS@fixture.invalid"] }),
    make(4, "second", localDay(2026, 3, 9), { to: ["keys-old@fixture.invalid"] }),
    make(5, "unknown", localDay(2026, 3, 12), { dateSource: "unknown", bcc: ["keys@fixture.invalid"] }),
    make(6, "display", localDay(2026, 2, 28, 23, 59), { to: ['"keys@fixture.invalid" <other@fixture.invalid>'] }),
    make(7, "delivery", localDay(2026, 4, 1), { recipientHeaders: { deliveredTo: ["keys@fixture.invalid"] } }),
  ];
  db.applyFolderSync("office", "INBOX", fixture.report([...edge, ...ordinary]));
  db.applyFolderSync("club", "INBOX", fixture.report([
    make(1, "club gate code", localDay(2026, 3, 10)),
    make(2, "club older gate code", localDay(2026, 2, 25)),
    make(3, "midnight dispatch same day", localDay(2026, 9, 6, 23, 59)),
    make(4, "midnight dispatch next day", localDay(2026, 9, 7, 0, 30)),
  ]));
  db.applyFolderSync("office", "Sent", fixture.report([
    make(1, "sent exact", localDay(2026, 3, 1), { to: ["keys@fixture.invalid"] }),
    make(2, "sent fragment", localDay(2026, 3, 1), { to: ["keys-old@fixture.invalid"] }),
  ]));
  db.applyFolderSync("office", "Drafts", fixture.report([
    make(1, "draft", localDay(2026, 3, 1), { to: ["draft-recipient@fixture.invalid"], isDraft: true }),
  ]));
}

async function run() {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  await engine.init();
  seed();
  const store = local.createLocalStore(path.join(temp, "local-folders.sqlite"));
  for (const [label, date] of [["inside", "Fri, 20 Mar 2026 12:00:00 -0400"],
    ["outside", "Wed, 1 Apr 2026 00:00:00 -0400"], ["undated", null]]) {
    const raw = Buffer.from(["From: sender@fixture.invalid", "To: keys@fixture.invalid",
      "Subject: Credit note archive " + label, ...(date ? ["Date: " + date] : []), "", "Archive copy"].join("\r\n"));
    const source = { accountEmail: "office@fixture.invalid" };
    store.save(label, local.ARCHIVE_ID, await local.parseArchive(raw, source), source);
  }
  store.close();
  const realChannels = new Set(["mail:listAccounts", "mail:listFromCache", "mail:searchLocal"]);
  const names = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of names) ipcMain.handle(channel, (_event, params) => {
    if (realChannels.has(channel)) {
      if (channel !== "mail:listAccounts") calls.push({ channel, params });
      return ask(channel, params);
    }
    switch (channel) {
      case "app:getVersion": return "1.0.0";
      case "config:getTheme": return "light";
      case "morrow:configGetChangelogSeen": return "1.0.0";
      case "morrow:configGetOnboarding": return { status: "existing" };
      case "mail:listFromNetwork":
        if (params?.exactRecipient || params?.dateFrom || params?.dateThrough) outbound.push(channel);
        return ask("mail:listFromCache", params);
      default: return ok([]);
    }
  });
  const win = new BrowserWindow({ show: false, width: 1100, height: 850, webPreferences: { preload,
    contextIsolation: true, sandbox: true, backgroundThrottling: false } });
  const runJs = js => win.webContents.executeJavaScript(js);
  const click = id => runJs(`document.getElementById(${JSON.stringify(id)}).click()`);
  async function until(expr) {
    for (let i = 0; i < 240; i++) {
      if (await runJs(`Boolean(${expr})`)) return;
      await new Promise(resolve => setTimeout(resolve, 25));
    }
    throw new Error(`Timed out: ${expr} (subjects ${JSON.stringify((await runJs(subjects)).slice(0, 8))})`);
  }
  const search = (query, from, through) => runJs(set("search-query", query)
    + set("search-date-from", from) + set("search-date-through", through)
    + 'document.getElementById("search-form").requestSubmit()');
  const recipient = (field, address = "KEYS@FIXTURE.INVALID") => runJs(set("recipient-filter-field", field)
    + set("recipient-filter-address", address) + 'document.getElementById("recipient-filter-form").requestSubmit()');
  const ready = count => until(`!state.listLoading && state.emails.length === ${count}`);
  const rows = async expected => assert.deepEqual(await runJs(subjects), expected.sort());

  await win.loadFile(html);
  await until("notificationShellReady");
  await runJs('showMail(); selectFolder("office", "INBOX")');
  await ready(200);
  await search("credit note", "", "");
  await ready(100);
  await runJs(set("search-account", "office") + '$("search-account").dispatchEvent(new Event("change"))');
  await ready(100);
  await search("credit note", "2026-03-01", "2026-03-31");
  await ready(4);
  await rows(["Credit note start", "Credit note end", "Credit note middle", "Credit note second"]);
  assert.match(await runJs('$("search-dates-summary").textContent'), /2026-03-01 to 2026-03-31/);
  await search("credit note", "2026-03-08", "2026-03-08");
  await ready(1);
  await rows(["Credit note middle"]);
  await search("credit note", "2026-03-01", "2026-03-31");
  await ready(4);
  await search("credit note", "2026-03-31", "2026-03-01");
  assert.match(await runJs('$("search-dates-error").textContent'), /on or before/);
  await ready(4);
  await runJs(set("search-date-from", "2026-03-01") + set("search-date-through", "2026-03-31")
    + set("search-account", "club") + '$("search-account").dispatchEvent(new Event("change"))');
  await ready(1);
  await rows(["Credit note club gate code"]);
  await search("gate code", "2026-03-08", "2026-03-08");
  await ready(0);
  await search("gate code", "2026-03-08", "");
  await ready(1);
  await click("search-dates-clear");
  await ready(2);
  assert.equal(await runJs('$("search-query").value'), "gate code");
  await rows(["Credit note club gate code", "Credit note club older gate code"]);
  if (timeZone === "America/Santiago") {
    assert.equal(new Date(2026, 8, 6).getHours(), 1);
    assert.equal(new Date(2026, 8, 7).getHours(), 0);
  }
  await search("midnight dispatch", "2026-09-06", "2026-09-06");
  await ready(1);
  await rows(["Credit note midnight dispatch same day"]);
  await search("midnight dispatch", "2026-09-07", "2026-09-07");
  await ready(1);
  await rows(["Credit note midnight dispatch next day"]);
  const archived = await ask("mail:searchLocal", { accountId: local.ACCOUNT_ID, query: "credit note",
    dateFrom: "2026-03-01", dateThrough: "2026-03-31" });
  assert.deepEqual(archived.data.map(row => row.subject), ["Credit note archive inside"]);

  await runJs('selectFolder("office", "INBOX")');
  await ready(200);
  assert.equal(await runJs("state.listTotal"), 201);
  assert.ok((await runJs(subjects)).includes("Credit note delivery"));
  assert.ok(!(await runJs(subjects)).includes("Credit note start"));
  assert.equal(await runJs('$("recipient-filter").hidden'), false);
  await recipient("to");
  await ready(2);
  await rows(["Credit note start", "Credit note middle"]);
  await recipient("cc");
  await ready(2);
  await rows(["Credit note end", "Credit note middle"]);
  await recipient("either");
  await ready(3);
  await rows(["Credit note start", "Credit note end", "Credit note middle"]);
  assert.match(await runJs('$("recipient-filter-summary").textContent'), /To or Cc: keys@fixture.invalid/);
  assert.match(await runJs('$("list-coverage").textContent'), /3 matches/);
  await recipient("either", "keys");
  assert.match(await runJs('$("recipient-filter-error").textContent'), /full email address/);
  await click("list-to-me");
  await ready(1);
  await rows(["Credit note start"]);
  await click("recipient-filter-clear");
  await ready(1);
  assert.equal(await runJs('$("list-to-me").getAttribute("aria-pressed")'), "true");
  await click("list-to-me");
  await ready(200);
  assert.equal(await runJs("state.listTotal"), 201);

  await runJs('selectFolder("office", "Sent")');
  await ready(2);
  await recipient("to");
  await ready(1);
  await rows(["sent exact"]);
  await runJs('selectFolder("office", "Drafts")');
  await ready(1);
  assert.equal(await runJs('$("recipient-filter").hidden'), true);
  await runJs(set("list-filter", "draft-recipient") + 'applyListFilter()');
  await ready(1);
  await rows(["draft"]);
  await runJs("showFeatures()");
  assert.match(await runJs('$("features-catalog").textContent'), /Search by date and filter by recipient/);
  assert.ok(calls.some(call => call.channel === "mail:searchLocal" && call.params.dateFrom));
  assert.ok(calls.some(call => call.channel === "mail:listFromCache" && call.params.exactRecipient));
  assert.deepEqual(outbound, []);
  console.log(`local-mail-filters-electron-ok (${timeZone}): date boundaries, DST, ranked limit, account scope, date clear; 201 Inbox rows, exact To/Cc counts, Sent, To Me/Drafts, no outbound calls`);
}

app.whenReady().then(run).catch(error => {
  console.error(error.stack || error);
  process.exitCode = 1;
}).finally(async () => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  await db.close();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(process.exitCode || 0);
});
