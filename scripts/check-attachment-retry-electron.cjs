"use strict";

// Production Reader UI and preload with the real save session and filesystem.
// The selected folder, attachment bytes and failures are synthetic.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createAttachmentSaveSessions } = require("../host/mail/attachment-save-list");
const { createAttachmentRequests } = require("../host/mail/attachment-requests");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-attachment-retry-"));
app.setPath("userData", path.join(temp, "profile"));
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
const folder = name => fs.mkdirSync(path.join(temp, name), { recursive: true });
const [venue, costs, replacement] = ["venue", "costs", "replacement"].map(name => {
  folder(name);
  return fs.realpathSync(path.join(temp, name));
});
const payload = name => Buffer.from("Fixture bytes for " + name);
const sentinel = Buffer.from("File outside the save list");

const account = { id: "fixture", email: "reader@fixture.invalid", bodyEpoch: 0, platform: "imap",
  folders: { primary: [{ id: "INBOX", name: "Inbox" }], more: [] } };
function message(id, subject, names) {
  return { id, accountId: account.id, folderId: "INBOX", subject, bodyComplete: true, hasAttachments: true, bodyEpoch: 0,
    from: "Sender <sender@fixture.invalid>", textBody: subject, date: "2026-12-01T20:00:00Z",
    attachments: names.map(filename => ({ id: filename, filename, size: payload(filename).length, mimeType: "application/pdf" })) };
}
const tickets = message("tickets", "Venue tickets", ["venue-confirmed.pdf", "venue-missing.pdf", "venue-uncertain.pdf"]);
const invoices = message("invoices", "Cost receipts", ["paid.pdf", "missing.pdf", "owner-changed.pdf"]);
const byId = new Map([tickets, invoices].map(email => [email.id, email]));
const changed = new Set(), read = [], calls = [], network = [];
let picked = venue, transferFails = true;
const requests = createAttachmentRequests();
const save = createAttachmentSaveSessions({
  requests,
  chooseFolder: async () => picked,
  capture(params) {
    const email = byId.get(params.emailId);
    assert.equal(params.accountId, email.accountId);
    assert.equal(params.folderId, email.folderId);
    assert.equal(params.bodyEpoch, email.bodyEpoch);
    const file = email.attachments.find(row => row.id === params.attachmentId);
    assert.equal(params.filename, file.filename);
    return { accountId: email.accountId, emailId: email.id, attachmentId: file.id, filename: file.filename,
      size: file.size, message: { from: email.from, subject: email.subject, date: email.date },
      assertCurrent: () => !changed.has(file.id),
      async read() {
        read.push(file.id);
        if (file.id === "venue-missing.pdf" && transferFails) throw new Error("Fixture download interrupted");
        return payload(file.id);
      } };
  },
});

const originalOpen = fs.promises.open;
fs.promises.open = async function (file, flags, ...args) {
  if (flags === "wx" && path.dirname(file) === costs && /(?:missing|owner-changed)\.pdf$/.test(file)) {
    throw Object.assign(new Error("Fixture drive is read-only"), { code: "EACCES" });
  }
  const handle = await originalOpen(file, flags, ...args);
  if (flags === "wx" && file === path.join(venue, "venue-uncertain.pdf")) {
    const write = handle.writeFile.bind(handle);
    handle.writeFile = async data => { await write(data); changed.add("venue-uncertain.pdf"); };
  }
  return handle;
};
const ok = data => ({ success: true, data });

app.whenReady().then(async () => {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] },
    (request, reply) => { network.push(request.url); reply({ cancel: true }); });
  const preload = path.resolve(__dirname, "../renderer/preload.js");
  const html = path.resolve(__dirname, "../renderer/index.html");
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) ipcMain.handle(channel, async (event, params) => {
    if (channel === "mail:attachmentSaveList") {
      calls.push(params.action);
      try { return ok(await save.handle(event.sender, params)); }
      catch (error) { return { success: false, error: error.message }; }
    }
    if (channel === "morrow:configGetOnboarding") return { status: "existing" };
    if (channel === "app:getVersion" || channel === "morrow:configGetChangelogSeen") return "1.0.0";
    if (channel === "morrow:configGetMailView") return { layout: "right" };
    if (channel === "mail:listAccounts") return ok([account]);
    if (channel === "mail:openEmail") return ok({ email: byId.get(params.emailId) });
    if (channel === "mail:listSnoozed") return ok({ records: [] });
    return ok([]);
  });
  const win = new BrowserWindow({ show: false, width: 1080, height: 800,
    webPreferences: { preload, sandbox: true, contextIsolation: true, backgroundThrottling: false } });
  const run = code => win.webContents.executeJavaScript(code);
  const dialog = "#reader-save-list";
  const query = selector => `document.querySelector(${JSON.stringify(selector)})`;
  async function wait(expression) {
    for (let i = 0; i < 250; i++) {
      if (await run(`Boolean(${expression})`)) return;
      await delay(25);
    }
    throw new Error("Electron state timed out: " + expression);
  }
  const click = suffix => run(`${query(dialog + suffix)}.click()`);
  const label = suffix => run(`${query(dialog + suffix)}.textContent`);
  const filenames = () => run(`[...document.querySelectorAll("${dialog}-files strong")].map(node => node.textContent)`);
  const nextLabel = value => wait(`${query(dialog + "-next")}.textContent === ${JSON.stringify(value)}`);
  async function list(email) {
    await run(`openMessage(${JSON.stringify(email.id)}, true)`);
    await run(`[...document.querySelectorAll('[aria-label$="to save list"]')].forEach(button => button.click())`);
    await wait(`${query(dialog + "-open")}.textContent === "Save list (${email.attachments.length})" && !${query(dialog + "-open")}.disabled`);
    await click("-open");
    await click("-next");
    await nextLabel("Save selected files");
    await click("-next");
    await wait(`${query(dialog + "-title")}.textContent === "Attachment save results"`);
  }
  await win.loadFile(html);
  await wait("notificationShellReady");
  await run("showMail()");
  await list(tickets);
  assert.deepEqual(read, tickets.attachments.map(file => file.id));
  assert.match(await label("-files"), /venue-uncertain\.pdf.*changed after writing/);
  assert.match(await label("-status"), /2 of 3 files saved/);
  assert.deepEqual(await fs.promises.readFile(path.join(venue, "venue-uncertain.pdf")), payload("venue-uncertain.pdf"));
  await nextLabel("Retry failed files…");
  await click("-next");
  await nextLabel("Choose folder…");
  assert.deepEqual(await filenames(), ["venue-missing.pdf"]);
  await fs.promises.writeFile(path.join(venue, "venue-missing.pdf"), sentinel);
  await click("-next");
  await nextLabel("Save selected files");
  assert.deepEqual(await filenames(), ["venue-missing-2.pdf"]);
  transferFails = false;
  await click("-next");
  await wait(`${query(dialog + "-title")}.textContent === "Attachment save results"`);
  assert.deepEqual(read, [...tickets.attachments.map(file => file.id), "venue-missing.pdf"]);
  assert.deepEqual(await fs.promises.readFile(path.join(venue, "venue-missing.pdf")), sentinel);
  assert.deepEqual(await fs.promises.readFile(path.join(venue, "venue-missing-2.pdf")), payload("venue-missing.pdf"));
  await click("-close");
  await wait(`!${query(dialog)}.open`);

  picked = costs;
  await list(invoices);
  assert.deepEqual(await fs.promises.readdir(costs), ["paid.pdf"]);
  await click("-next");
  await nextLabel("Choose folder…");
  assert.deepEqual(await filenames(), ["missing.pdf", "owner-changed.pdf"]);
  changed.add("owner-changed.pdf");
  await click("-next");
  await wait(`${query(dialog + "-status")}.textContent.includes("changed or are unavailable")`);
  assert.deepEqual(await filenames(), ["missing.pdf"]);
  const previousRead = [...read];
  picked = null;
  await click("-next");
  await wait(`${query(dialog + "-status")}.textContent.includes("No folder chosen")`);
  assert.deepEqual(read, previousRead);
  assert.deepEqual(await fs.promises.readdir(replacement), []);
  picked = replacement;
  await click("-next");
  await nextLabel("Save selected files");
  assert.match(await label("-folder"), /replacement$/);
  await click("-next");
  await wait(`${query(dialog + "-title")}.textContent === "Attachment save results"`);
  assert.deepEqual(read, [...previousRead, "missing.pdf"]);
  assert.deepEqual(await fs.promises.readdir(replacement), ["missing.pdf"]);
  assert.deepEqual(await fs.promises.readFile(path.join(replacement, "missing.pdf")), payload("missing.pdf"));
  assert.deepEqual(await fs.promises.readFile(path.join(costs, "paid.pdf")), payload("paid.pdf"));
  assert.equal(calls.filter(action => action === "save").length, 4);
  assert.deepEqual(network, []);
  console.log("attachment-retry-electron-ok: partial transfer/write, uncertain exclusion, name collision, owner revalidation, new folder and cancellation");
}).finally(() => {
  fs.promises.open = originalOpen;
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
}).then(() => app.exit(0), failure => { console.error(failure); app.exit(1); });
