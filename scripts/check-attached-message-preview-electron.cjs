"use strict";

// Run with Electron and an Electron-ABI SQLite binding. All mail is synthetic.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");
const fixture = require("./mail-performance-fixture");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-attached-email-"));
Object.assign(process.env, { MORROW_USER_DATA: temp, MORROW_MAIL_DIR: temp, MORROW_AI_CONFIG_DIR: temp, MORROW_MAIL_SECRETS: "memory" });
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});
const engine = require("../host/mail/engine");
const db = require("../host/mail/db");

const htmlFile = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const accountId = fixture.account.id;
const account = { id: accountId, email: fixture.account.email, platform: "imap", bodyEpoch: 0,
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
const ok = data => ({ success: true, data });
const source = (...lines) => Buffer.from(lines.join("\r\n"));
const venue = source(
  "From: Reservations <venue@fixture.invalid>", "Subject: Original venue booking",
  "Date: Thu, 03 Dec 2026 10:30:00 +0800", "MIME-Version: 1.0",
  'Content-Type: multipart/mixed; boundary="preview"', "",
  "--preview", "Content-Type: text/html; charset=utf-8", "",
  '<style>p {background-image:url(https://fixture.invalid/background)}</style><p>Gate opens at <b>09:30</b>.</p>',
  '<script>document.body.dataset.previewRan="yes"</script><img src="https://fixture.invalid/pixel">',
  '<a href="https://fixture.invalid/link">Venue map</a>',
  "--preview", "Content-Type: text/plain", "Content-Disposition: attachment; filename*=UTF-8''Room%20caf%C3%A9.txt",
  "", "Not part of the body", "--preview", "Content-Type: message/rfc822",
  'Content-Disposition: inline; filename="nested.eml"', "",
  "From: Nested Sender <nested@fixture.invalid>", "Subject: Nested private body", "", "Do not open", "",
  "--preview--", "",
);
const bounce = source("From: Delivery Reports <bounce@fixture.invalid>", "Subject: Delivery failed",
  "Date: Fri, 04 Dec 2026 13:05:00 +0000", "Content-Type: text/plain; charset=utf-8",
  "", "Mailbox unavailable. Diagnostic code 550.", "");
const corrupt = source("From: broken@fixture.invalid", 'Content-Type: multipart/mixed; boundary="never-closed"',
  "", "--never-closed", "Content-Type: text/plain", "", "Partial message");
const files = [
  ["venue", "confirmation.EML", "application/octet-stream", venue],
  ["bounce", "delivery report", "message/rfc822; charset=utf-8", bounce],
  ["bad", "broken.eml", "text/plain", corrupt],
  ["ordinary", "notes.txt", "text/plain", bounce],
];
const rows = [fixture.message(1, { subject: "Re: forwarded booking", from: "colleague@fixture.invalid",
  attachments: [files[0], files[2], files[3]].map(filePart) }),
fixture.message(2, { subject: "Help-desk ticket", from: "staff@fixture.invalid", attachments: [filePart(files[1])] })];
function filePart([id, filename, mimeType, bytes]) {
  return { id, filename, mimeType, size: bytes.length, storageUrl: "local:" + id };
}
const panel = '$("attachment-preview-message")';
const dialog = '$("attachment-preview")';
const status = '$("attachment-preview-status")';
const run = (win, js) => win.webContents.executeJavaScript(js);
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
async function wait(win, expression) {
  for (let i = 0; i < 180; i++) {
    if (await run(win, `Boolean(${expression})`)) return;
    await pause(25);
  }
  throw new Error("Timed out: " + expression + " // " + await run(win, status + ".textContent"));
}
function mail(row) { return { ...row, accountId, folderId: "INBOX", unread: false, bodyEpoch: 0 }; }
async function open(win, row) {
  await run(win, `state.accounts = [${JSON.stringify(account)}]; state.accountId = ${JSON.stringify(accountId)};
    state.email = ${JSON.stringify(mail(row))}; state.thread = [state.email]; renderReader(false);`);
  await expand(win);
}
const expand = win => run(win, '(() => { const disclosure = document.querySelector(".attachment-toggle"); if (disclosure.getAttribute("aria-expanded") === "false") disclosure.click(); })()');
function preview(win, filename) {
  const selector = '.attachment-actions button[aria-label="Preview ' + filename + '"]';
  return run(win, `document.querySelector(${JSON.stringify(selector)}).click()`);
}
async function close(win) {
  await run(win, '$("attachment-preview-close").click()');
  await wait(win, `!${dialog}.open && !${panel}.childNodes.length`);
}

app.whenReady().then(async () => {
  const attempted = [], outbound = [], writes = [], timings = [];
  const forbid = () => { attempted.push("network"); throw new Error("Live provider access is forbidden."); };
  global.fetch = forbid;
  require("../host/mail/remote").withClient = forbid;
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  await engine.init();
  db.insertAccount(fixture.account);
  db.replaceFolders(accountId, fixture.folders);
  for (const [id, filename, type, bytes] of files) db.saveBlob(id, filename, type, bytes);
  db.applyFolderSync(accountId, "INBOX", fixture.report(rows));
  const before = db.selectMessages({ accountId, folderId: "INBOX", limit: 20 });
  const readers = createReaderHost({ htmlFile, preloadFile: preload, mode: "bundled" });
  readers.register();
  let hold = false, release, holdOpen = false, releaseOpen;
  const calls = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of calls) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, async (event, params) => {
      if (channel === "mail:previewAttachedMessage" || channel === "mail:cancelAttachmentRequest") {
        const start = performance.now();
        const result = await engine.answer(channel, [params], event);
        if (channel === "mail:previewAttachedMessage") {
          assert.ok(result);
          if (result.success) timings.push([params.attachmentId, Math.round(performance.now() - start)]);
          if (hold && params.attachmentId === "venue") await new Promise(resolve => { release = resolve; });
        }
        return result;
      }
      if (/^mail:(?:send|scheduleSend|upsertDraft|transferToLocal|openAttachmentExternally|downloadAttachment|.*Rule)/i.test(channel)) writes.push(channel);
      if (channel === "app:getVersion" || channel === "morrow:configGetChangelogSeen") return "1.0.0";
      if (channel === "morrow:configGetOnboarding") return { status: "existing" };
      if (channel === "morrow:configGetMailView") return { layout: "right" };
      if (channel === "mail:listAccounts") return ok([account]);
      if (channel === "mail:openEmail") {
        const row = rows.find(row => row.id === params.emailId) || rows[0];
        if (holdOpen && row === rows[1]) await new Promise(resolve => { releaseOpen = resolve; });
        return ok({ email: mail(row) });
      }
      if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") return ok({ emails: rows.map(mail), total: 2, initialSyncDone: true });
      if (channel === "mail:listSnoozed") return ok({ records: [] });
      return ok([]);
    });
  }
  const shell = new BrowserWindow({ show: false, width: 1050, height: 780, webPreferences: { preload, sandbox: true, backgroundThrottling: false } });
  await shell.loadFile(htmlFile);
  await wait(shell, "notificationShellReady");
  await open(shell, rows[0]);
  assert.deepEqual(timings, []);
  await preview(shell, "confirmation.EML");
  await wait(shell, `!${panel}.hidden`);
  const venueView = await run(shell, `({
    headers: [...${panel}.querySelectorAll("dd")].map(el => el.textContent),
    body: ${panel}.querySelector(".body").textContent,
    names: [...${panel}.querySelectorAll("li")].map(el => el.textContent),
    active: ${panel}.querySelectorAll("a[href],script,iframe,button,input,img[src^='http']").length,
    ran: document.body.dataset.previewRan || null,
  })`);
  assert.deepEqual(venueView.headers.slice(0, 2), ['"Reservations" <venue@fixture.invalid>', "Original venue booking"]);
  assert.equal(venueView.headers[2], await run(shell, 'shownWhen("2026-12-03T02:30:00.000Z", true)'));
  assert.match(venueView.body, /Gate opens at 09:30/);
  assert.doesNotMatch(venueView.body, /Nested private body|Not part of the body|Do not open/);
  assert.deepEqual(venueView.names, ["Room café.txt", "nested.eml"]);
  assert.equal(venueView.active, 0);
  assert.equal(venueView.ran, null);
  await close(shell);

  const { id } = readers.open({ accountId, messageId: rows[1].id });
  const reader = readers.records.get(id).win;
  await wait(reader, 'document.querySelector(".attachment-toggle")');
  await expand(reader);
  await preview(reader, "delivery report");
  await wait(reader, `!${panel}.hidden`);
  assert.match(await run(reader, `${panel}.textContent`), /bounce@fixture\.invalid.*Delivery failed.*Diagnostic code 550/s);
  assert.equal(await run(reader, `${panel}.querySelectorAll("li").length`), 0);
  await close(reader);

  await preview(shell, "broken.eml");
  await wait(shell, `! ${status}.hidden && ${status}.textContent.includes("could not be read as an email")`);
  assert.equal(await run(shell, `${panel}.hidden`), true);
  await close(shell);
  const forbidden = await run(shell, `api.invoke("mail:previewAttachedMessage", ${JSON.stringify({ accountId, emailId: rows[0].id, attachmentId: "ordinary" })})`);
  assert.equal(forbidden.error.code, "invalid");
  const wrongMailbox = await run(shell, `api.invoke("mail:previewAttachedMessage", ${JSON.stringify({ accountId: "different-account", emailId: rows[0].id, attachmentId: "venue" })})`);
  assert.match(wrongMailbox.error.message, /does not belong to this mailbox/);

  hold = true;
  await preview(shell, "confirmation.EML");
  for (let i = 0; !release && i < 180; i++) await pause(25);
  assert.equal(typeof release, "function");
  holdOpen = true;
  const opening = run(shell, `openMessage(${JSON.stringify(rows[1].id)}, false)`);
  await wait(shell, `!${dialog}.open`);
  for (let i = 0; !releaseOpen && i < 180; i++) await pause(25);
  assert.equal(typeof releaseOpen, "function");
  releaseOpen();
  await opening;
  await expand(shell);
  await preview(shell, "delivery report");
  await wait(shell, `!${panel}.hidden`);
  release();
  await pause(80);
  assert.match(await run(shell, `${panel}.textContent`), /Delivery failed/);
  assert.doesNotMatch(await run(shell, `${panel}.textContent`), /Original venue booking/);
  assert.deepEqual(db.selectMessages({ accountId, folderId: "INBOX", limit: 20 }), before);
  assert.deepEqual([attempted, outbound, writes], [[], [], []]);
  const feature = await run(shell, 'window.morrowFeaturesCatalog.items.find(row => row.id === "attached-message-preview")');
  assert.equal(feature.title, "Attached email preview");
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  await db.close();
  fs.rmSync(temp, { recursive: true, force: true });
  console.log(JSON.stringify({ platform: process.platform, timings, network: 0, writes: 0,
    cases: ["venue HTML and inert nested files", "bounce text in independent reader", "corrupt and wrong type", "late result after message switch", "Features"] }));
  app.exit(0);
}).catch(error => {
  console.error(error);
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  Promise.resolve(db.close()).catch(() => {}).finally(() => {
    fs.rmSync(temp, { recursive: true, force: true });
    app.exit(1);
  });
});
