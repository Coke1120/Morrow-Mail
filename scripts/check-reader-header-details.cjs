"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { account, folders, message, report } = require("./mail-performance-fixture");

const sent = "2026-11-01T05:55:00.000Z";
const received = "2026-11-01T06:05:00.000Z";
const sender = "sender@fixture.invalid";
const clinic = "clinic@fixture.invalid";
const office = "office@fixture.invalid";
const fixtures = [
  message(1, { subject: "Appointment platform", date: sent, dateSource: "header",
    recipientHeaders: { replyTo: [{ address: clinic }],
      followupReply: { kind: "ordinary", receivedAt: Date.parse(received), from: sender, parent: "<prior@fixture.invalid>" } } }),
  message(2, { subject: "Reply to sender", date: sent, dateSource: "header",
    recipientHeaders: { replyTo: [{ address: "Sender@fixture.invalid" }] } }),
  message(3, { subject: "Multiple reply addresses", date: received, dateSource: "received",
    recipientHeaders: { replyTo: [{ address: clinic }, { address: office }, { address: "CLINIC@fixture.invalid" },
      { address: "Name <invalid@fixture.invalid>" }] } }),
  message(4, { subject: "Unavailable header records", date: sent, dateSource: "unknown",
    recipientHeaders: { replyTo: [{ address: "broken address" }] } }),
];

async function projectHostFixtures() {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-header-store-"));
  Object.assign(process.env, { MORROW_MAIL_DIR: temp, MORROW_USER_DATA: temp,
    MORROW_AI_CONFIG_DIR: temp, MORROW_MAIL_SECRETS: "memory" });
  global.fetch = async () => { throw new Error("No outbound request allowed"); };
  const engine = require("../host/mail/engine");
  const db = require("../host/mail/db");
  require("../host/mail/remote").withClient = async () => { throw new Error("No mailbox request allowed"); };
  async function read(channel, params) {
    const result = await engine.answer(channel, [params]);
    assert.equal(result.success, true);
    return result.data;
  }
  try {
    await engine.init();
    db.insertAccount(account);
    db.replaceFolders(account.id, folders);
    db.applyFolderSync(account.id, "INBOX", report(fixtures));
    const list = await read("mail:listFromCache", { accountId: account.id, folderId: "INBOX", limit: 20 });
    assert.equal(list.emails.length, fixtures.length);
    assert.ok(list.emails.every(row => !Object.hasOwn(row, "headerTimes") && !row.recipientHeaders?.followupReply));
    const views = [];
    for (const fixture of fixtures) {
      const { email } = await read("mail:openEmail", { emailId: fixture.id, accountId: account.id, includeThread: false });
      assert.equal(email.fromAddress, sender);
      assert.equal(email.recipientHeaders.followupReply, undefined);
      views.push(email);
    }
    assert.deepEqual(views.map(email => email.headerTimes), [
      { sent, received: Date.parse(received) }, { sent, received: null },
      { sent: null, received }, { sent: null, received: null },
    ]);
    const cached = await read("mail:readCachedBody", { accountId: account.id, emailId: views[0].id, bodyEpoch: views[0].bodyEpoch });
    assert.deepEqual(cached.email.headerTimes, views[0].headerTimes);
    return views;
  } finally {
    await db.close();
    fs.rmSync(temp, { recursive: true, force: true });
  }
}

async function runElectron() {
  const { app, BrowserWindow, ipcMain, session } = require("electron");
  const { createReaderHost, CHANNELS } = require("../host/reader-window");
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-header-ui-"));
  app.setPath("userData", profile);
  app.disableHardwareAcceleration();
  app.commandLine.appendSwitch("disable-background-networking");
  app.on("window-all-closed", () => {});
  const emails = JSON.parse(execFileSync(process.env.MORROW_TEST_NODE || "node",
    [__filename, "--project-host-fixtures"], { encoding: "utf8" }));
  const htmlFile = path.resolve(__dirname, "../renderer/index.html");
  const preloadFile = path.resolve(__dirname, "../renderer/preload.js");
  const accounts = [{ ...account, platform: "imap", bodyEpoch: 0,
    folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } }];
  const ok = data => ({ success: true, data });
  const evaluate = (win, expression) => win.webContents.executeJavaScript(expression);
  const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
  const details = 'document.querySelector(".reader-header-details")';
  const requests = [], outbound = [];

  async function wait(win, expression) {
    const deadline = Date.now() + 8000;
    while (Date.now() < deadline) {
      if (await evaluate(win, `Boolean(${expression})`)) return;
      await delay(25);
    }
    const diagnostics = await evaluate(win, `({ active: document.activeElement?.outerHTML.slice(0, 220),
      dialog: document.querySelector("dialog[open]")?.id, open: ${details}?.open, errors: window.headerTestErrors })`);
    throw new Error("Timed out waiting for " + expression + ": " + JSON.stringify(diagnostics));
  }

  async function exercise(win, email, index) {
    await wait(win, `${details} && document.querySelector("#reader h2").textContent === ${JSON.stringify(email.subject)}`);
    const debuggerApi = win.webContents.debugger;
    debuggerApi.attach("1.3");
    await debuggerApi.sendCommand("Emulation.setTimezoneOverride", { timezoneId: "America/New_York" });
    win.webContents.focus();
    await evaluate(win, `window.headerTestErrors = [];
    addEventListener("error", event => window.headerTestErrors.push(event.message), { once: true });
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: {
      writeText(value) { (window.copiedAddresses ||= []).push(value); return Promise.resolve(); }
    }}); ${details}.querySelector("summary").focus()`);
    await wait(win, `document.activeElement === ${details}.querySelector("summary")`);
    assert.equal(await evaluate(win, `${details}.querySelector("dl") === null`), true, "collapsed rendering stays cheap");
    for (const type of ["keyDown", "keyUp"]) win.webContents.sendInputEvent({ type, keyCode: "Space" });
    await wait(win, `${details}.open && ${details}.querySelector("dl")`);
    const state = await evaluate(win, `(() => ({
      rows: Array.from(${details}.querySelectorAll("dt"), term => [term.textContent, term.nextElementSibling.textContent]),
      times: Array.from(${details}.querySelectorAll("time"), time => [time.dateTime, time.textContent]),
      buttons: Array.from(${details}.querySelectorAll("button"), node => node.getAttribute("aria-label"))
    }))()`);
    assert.equal(state.buttons[0], "Copy From address " + sender);
    const fields = Object.fromEntries(state.rows);
    if (index === 0) {
      assert.deepEqual(state.times.map(([stamp]) => stamp), [sent, received]);
      assert.match(state.times[0][1], /1:55:00.*GMT-04:00.*America\/New_York.*UTC/);
      assert.match(state.times[1][1], /1:05:00.*GMT-05:00.*America\/New_York.*UTC/);
      assert.match(fields["Reply-To"], new RegExp(clinic));
    } else if (index === 1) {
      assert.equal("Reply-To" in fields || "Reply routing" in fields, false);
      assert.equal(fields["Received time"], "Received time unavailable");
    } else if (index === 2) {
      assert.deepEqual(state.buttons.slice(1), ["Copy Reply-To address " + clinic, "Copy Reply-To address " + office]);
      assert.equal(fields["Sent time"], "Sent time unavailable");
      assert.equal(state.times[0][0], received);
    } else {
      assert.equal("Reply-To" in fields, false);
      assert.equal(fields["Reply routing"], "Reply-To comparison unavailable");
      assert.equal(fields["Sent time"], "Sent time unavailable");
      assert.equal(fields["Received time"], "Received time unavailable");
    }

    const expected = index === 0 ? [sender, clinic] : index === 2 ? [sender, clinic, office] : [sender];
    for (let i = 0; i < expected.length; i++) {
      for (const type of ["keyDown", "keyUp"]) win.webContents.sendInputEvent({ type, keyCode: "Tab" });
      await wait(win, `document.activeElement === ${details}.querySelectorAll("button")[${i}]`);
      for (const type of ["keyDown", "keyUp"]) win.webContents.sendInputEvent({ type, keyCode: "Space" });
      await wait(win, `window.copiedAddresses?.length === ${i + 1}`);
    }
    assert.deepEqual(await evaluate(win, "window.copiedAddresses.splice(0)"), expected);
    debuggerApi.detach();
  }

  try {
    await app.whenReady();
    session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
      (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
    const readers = createReaderHost({ htmlFile, preloadFile, mode: "bundled" });
    readers.register();
    const channels = new Set([...fs.readFileSync(preloadFile, "utf8")
      .matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
    for (const channel of channels) {
      if (CHANNELS.includes(channel)) continue;
      ipcMain.handle(channel, (_event, params) => {
        requests.push(channel);
        switch (channel) {
          case "app:getVersion":
          case "morrow:configGetChangelogSeen": return "1.0.0";
          case "morrow:configGetOnboarding": return { status: "existing" };
          case "morrow:configGetMailView": return { layout: "right" };
          case "mail:listAccounts": return ok(accounts);
          case "mail:openEmail": return ok({ email: emails.find(email => email.id === params.emailId) });
          case "mail:listFromCache":
          case "mail:listFromNetwork": return ok({ emails, total: emails.length, initialSyncDone: true });
          case "mail:listSnoozed": return ok({ records: [] });
          default: return ok([]);
        }
      });
    }
    const shell = new BrowserWindow({ show: false, width: 1080, height: 800, webPreferences: {
      preload: preloadFile, contextIsolation: true, sandbox: true, backgroundThrottling: false,
    } });
    await shell.loadFile(htmlFile);
    await wait(shell, "notificationShellReady");
    for (const [index, email] of emails.entries()) {
      await evaluate(shell, `openMessage(${JSON.stringify(email.id)}, true)`);
      await exercise(shell, email, index);
    }
    await evaluate(shell, "showFeatures()");
    assert.match(await evaluate(shell, 'document.getElementById("features-catalog").textContent'), /Inspect reply addresses and message times/);

    for (const [index, email] of emails.entries()) {
      const { id } = readers.open({ accountId: email.accountId, messageId: email.id });
      const win = readers.records.get(id).win;
      await wait(win, details);
      await delay(100); // Let detached Reader boot refresh its header before keyboard checks.
      await exercise(win, email, index);
      win.destroy();
    }
    assert.deepEqual(outbound, []);
    assert.deepEqual(requests.filter(channel => /^(compose:open|mail:(send|scheduleSend|markRead))$/.test(channel)), []);
    console.log("reader-header-details-electron-ok: real cached host projection, two Readers, keyboard copy, DST, unavailable values, no outbound requests");
  } finally {
    for (const win of BrowserWindow.getAllWindows()) win.destroy();
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

if (process.argv.includes("--project-host-fixtures")) {
  projectHostFixtures().then(rows => console.log(JSON.stringify(rows))).catch(error => { console.error(error); process.exitCode = 1; });
} else {
  const { app } = require("electron");
  runElectron().then(() => app.exit(0)).catch(error => { console.error(error.stack || error); app.exit(1); });
}
