"use strict";

// Run via Electron. The save picker and OS shell are intercepted. The real
// renderer, preload, IPC owner/frame, save queue and filesystem are exercised.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { pathToFileURL } = require("node:url");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");
const { createAttachmentRequests } = require("../host/mail/attachment-requests");
const { createSavedAttachmentLocations } = require("../host/mail/saved-attachment-location");
const attachmentFilename = require("../shared/attachment-filename");
const { cancelled } = require("../host/mail/attachment-cache");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-saved-attachment-"));
app.setPath("userData", path.join(temp, "profile"));
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});

const htmlFile = path.resolve(__dirname, "../renderer/index.html");
const preloadFile = path.resolve(__dirname, "../renderer/preload.js");
const account = { id: "saved-fixture", email: "operator@fixture.invalid", bodyEpoch: 0,
  platform: "imap", folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
const file = { id: "2", filename: "invoice.txt", mimeType: "text/plain", size: 18 };
const message = { id: "message", accountId: account.id, folderId: "INBOX", subject: "Invoice fixture",
  from: "sender@fixture.invalid", unread: false, bodyComplete: true, bodyEpoch: 0, textBody: "Synthetic attachment.", attachments: [file] };
const bytes = Buffer.from("synthetic invoice\n");
const ok = data => ({ success: true, data });
const fail = (code, message) => ({ success: false, error: { code, message } });
const evaluate = (win, expression) => win.webContents.executeJavaScript(expression);
const outbound = [], shown = [], fileOpens = [], saveReplies = [], pickerOptions = [];
let choice, clock = 1;

const requests = createAttachmentRequests();
requests.savedLocations = createSavedAttachmentLocations({ now: () => clock });
const source = fs.readFileSync(path.resolve(__dirname, "../host/mail/engine.js"), "utf8");
const enginePath = source.slice(source.indexOf("let attachmentWriteTail"), source.indexOf("async function prepareForward"));
const host = vm.runInNewContext(enginePath + "\n({ attachmentOperation, revealSavedAttachment })", {
  fs, path, ok, fail,
  attachmentRequests: requests, attachmentReaderUrl: pathToFileURL(htmlFile).href,
  attachmentFilename, attachmentTransfers: { cancelled },
  attachmentSelection: params => params.emailId === message.id && params.attachmentId === file.id
    ? { row: { id: message.id, account_id: account.id }, files: [file] } : null,
  attachmentSnapshot: () => ({ assertSnapshot() {} }),
  attachmentParts: async () => [{ data: bytes }],
  captureAttachmentSaveSource: () => ({ filename: file.filename, assertCurrent() {}, read: async () => bytes }),
  remote: { explain: error => error.message },
  require: name => {
    assert.equal(name, "electron");
    return { BrowserWindow, dialog: { showSaveDialog: async (_win, options) => {
      pickerOptions.push(options);
      return choice ? { canceled: false, filePath: choice } : { canceled: true };
    } }, shell: {
      showItemInFolder: target => shown.push(target),
      openPath: target => fileOpens.push(target),
    } };
  },
});

async function wait(win, expression) {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    if (await evaluate(win, `Boolean(${expression})`)) return;
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  throw new Error("Timed out waiting for " + expression);
}

const receiptRow = 'document.getElementById("attachment-saved-location")';
const revealButton = 'document.getElementById("attachment-reveal-location")';
const reveal = (win, params) => evaluate(win, `api.invoke("mail:revealSavedAttachment", ${JSON.stringify(params)})`);

async function save(win, destination, rename) {
  choice = destination;
  const count = saveReplies.length;
  await evaluate(win, `document.querySelector(${JSON.stringify(rename ? 'button[aria-label="Save invoice.txt under a different name"]'
    : 'button[aria-label="Save invoice.txt"]')}).click()`);
  if (rename) {
    await wait(win, 'document.getElementById("confirm").open');
    await evaluate(win, `document.getElementById("confirm-name").value = ${JSON.stringify(rename)};
      document.getElementById("confirm-ok").click()`);
  }
  for (let tries = 0; tries < 160 && saveReplies.length === count; tries++) {
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  assert.equal(saveReplies.length, count + 1, "save operation returned");
  const result = saveReplies.at(-1);
  await wait(win, result.success ? `!${receiptRow}.hidden` : `${receiptRow}.hidden && document.querySelector(".attachment-task-list").hidden`);
  return result;
}

app.whenReady().then(async () => {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  const readers = createReaderHost({ htmlFile, preloadFile, mode: "bundled" });
  readers.register();
  const channels = new Set([...fs.readFileSync(preloadFile, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, async (event, params) => {
      switch (channel) {
        case "mail:downloadAttachment": {
          const result = await host.attachmentOperation(channel, params, event.sender, event.senderFrame);
          saveReplies.push(result);
          return result;
        }
        case "mail:revealSavedAttachment": return host.revealSavedAttachment(params, event);
        case "mail:openAttachmentExternally":
          fileOpens.push(params);
          return fail("unavailable", "The fixture forbids opening files.");
        case "app:getVersion":
        case "morrow:configGetChangelogSeen": return "1.0.0";
        case "morrow:configGetOnboarding": return { status: "existing" };
        case "morrow:configGetMailView": return { layout: "right" };
        case "mail:listAccounts": return ok([account]);
        case "mail:openEmail": return ok({ email: message });
        case "mail:listFromCache":
        case "mail:listFromNetwork": return ok({ emails: [message], total: 1, initialSyncDone: true });
        case "mail:listSnoozed": return ok({ records: [] });
        default: return ok([]);
      }
    });
  }
  const shell = new BrowserWindow({ show: false, width: 1100, height: 820, webPreferences: {
    preload: preloadFile, contextIsolation: true, sandbox: true, backgroundThrottling: false,
  } });
  await shell.loadFile(htmlFile);
  await wait(shell, "notificationShellReady");
  await evaluate(shell, 'openMessage("message", true)');
  const { id } = readers.open({ accountId: account.id, messageId: message.id });
  const reader = readers.records.get(id).win;
  await wait(reader, 'document.querySelector(".attachment-toggle")');
  for (const win of [shell, reader]) {
    await evaluate(win, 'document.querySelector(".attachment-toggle").click()');
  }

  const nativeRename = path.join(temp, "發票 01 – café.txt");
  const { data: { savedLocation: first } } = await save(shell, nativeRename);
  assert.deepEqual(Object.keys(first).sort(), ["expiresInMs", "filename", "token"]);
  assert.equal(first.filename, path.basename(nativeRename));
  assert.equal(fs.readFileSync(nativeRename, "utf8"), bytes.toString());
  assert.equal((await reveal(reader, { token: first.token })).success, false, "another window cannot reveal this save");
  assert.equal((await reveal(shell, { token: first.token, path: path.join(temp, "other.txt") })).success, false);
  assert.deepEqual(shown, [], "only a valid click reveals");
  assert.match(await evaluate(shell, `${receiptRow}.textContent`), /發票 01 – café\.txt/);
  shell.webContents.focus();
  await evaluate(shell, `${revealButton}.focus()`);
  for (const type of ["keyDown", "keyUp"]) shell.webContents.sendInputEvent({ type, keyCode: "Space" });
  await wait(shell, `${receiptRow}.hidden`);
  assert.deepEqual(shown, [nativeRename]);
  assert.equal((await reveal(shell, { token: first.token })).success, false, "receipt is one-use");

  const renamed = path.join(temp, "已歸檔 附件.txt");
  const { data: { savedLocation: second } } = await save(reader, renamed, "已歸檔 附件");
  assert.equal(pickerOptions.at(-1).defaultPath, "已歸檔 附件.txt");
  assert.equal(second.filename, path.basename(renamed));
  await evaluate(reader, `${revealButton}.click()`);
  await wait(reader, `${receiptRow}.hidden`);
  assert.deepEqual(shown, [nativeRename, renamed]);

  const missing = path.join(temp, "Deleted file.txt");
  await save(reader, missing);
  fs.unlinkSync(missing);
  await evaluate(reader, `${revealButton}.click()`);
  await wait(reader, `${receiptRow}.hidden && document.getElementById("status").textContent.includes("no longer available")`);

  const replaced = path.join(temp, "Replacement.txt");
  const { data: { savedLocation: replacementReceipt } } = await save(shell, replaced);
  fs.renameSync(replaced, path.join(temp, "Original bytes.txt"));
  fs.writeFileSync(replaced, "replacement");
  assert.equal((await reveal(shell, { token: replacementReceipt.token })).success, false);
  const { data: { savedLocation: expired } } = await save(shell, path.join(temp, "Expired.txt"));
  clock += expired.expiresInMs + 1;
  await evaluate(shell, `${revealButton}.click()`);
  await wait(shell, `${receiptRow}.hidden`);

  const { data: { savedLocation: superseded } } = await save(shell, path.join(temp, "Earlier.txt"));
  assert.equal((await save(shell, null)).error.code, "cancelled");
  assert.equal((await reveal(shell, { token: superseded.token })).success, false, "a canceled newer save cannot reveal an earlier file");
  assert.equal((await save(shell, path.join(temp, "absent directory", "Failed.txt"))).error.code, "ENOENT");
  assert.deepEqual(shown, [nativeRename, renamed]);
  assert.deepEqual(fileOpens, []);
  assert.deepEqual(outbound, []);

  await evaluate(shell, "showFeatures()");
  assert.match(await evaluate(shell, 'document.getElementById("features-catalog").textContent'), /Find a just-saved attachment/);
  console.log("reveal-saved-attachment-electron-ok: shell and detached Save/Save As, Unicode, isolated receipts, replacement/expiry/cancel/failure, zero outbound or opens");
}).then(() => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(0);
}).catch(error => { console.error(error.stack || error); app.exit(1); });
