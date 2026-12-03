"use strict";

// Run with Electron. Optional --baseline PATH measures the unchanged bundle.
// Mailbox IPC and explicit clipboard/external handoffs are isolated test doubles.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session, shell } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");

const baseline = process.argv.indexOf("--baseline");
const root = baseline < 0 ? path.resolve(__dirname, "..") : path.resolve(process.argv[baseline + 1]);
const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-reader-links-"));
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
const html = path.join(root, "renderer", "index.html");
const preload = path.join(root, "renderer", "preload.js");

const portal = "https://school.example.invalid/forms?q=camp%20form&year=2026";
const file = "https://files.example.invalid/circular";
const renew = "https://renewals.example.invalid/join";
const image = "https://club.example.invalid/logo.png";
const first = { id: "school", subject: "School circular", htmlBody:
  '<p><a href="' + file + '">Download</a> <a href="' + portal.replace("&", "&amp;") + '">Download</a></p>'
  + '<p><a href="' + file + '">Download</a></p>'
  + '<p style="display:none"><a href="https://hidden.example.invalid/">Preheader</a></p>'
  + '<p style="opacity:0"><a href="https://hidden.example.invalid/">Invisible</a></p>'
  + '<p style="max-height:0;overflow:hidden"><a href="https://hidden.example.invalid/">Clipped</a></p>'
  + '<p><a href="javascript:alert(1)">Unsafe</a> <a href="file:///private">Local</a></p>' };
const second = { id: "club", subject: "Club renewal", htmlBody:
  '<p><a href="' + renew + '">Club website<span style="display:none"> hidden label</span></a></p>'
  + '<p><a href="https://club.example.invalid/"><img src="' + image + '" alt="Club crest" width="24" height="24"></a></p>'
  + '<p><a href="mailto:help@club.example.invalid">Email the club</a></p>' };
const plain = { id: "plain", subject: "Plain note", htmlBody: null };
const defaults = { accountId: "office", folderId: "INBOX", bodyEpoch: 0, bodyVersion: 1,
  date: "2026-12-01T05:00:00Z", from: "Coordinator <sender@example.invalid>", bodyComplete: true,
  unread: false, textBody: "Synthetic body", bodyWarning: "", encodingWarning: "" };
const messages = [first, second, plain, ...Array.from({ length: 147 },
  (_, index) => ({ id: "row-" + index, subject: "List fixture " + index }))].map(message => ({ ...defaults, ...message }));
const account = { id: "office", email: "office@example.invalid", bodyEpoch: 0, platform: "imap",
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
const run = (win, code) => win.webContents.executeJavaScript(code);
const trigger = 'document.querySelector(".reader-links-trigger")';
const dialog = 'document.querySelector("#reader-links-dialog")';
const body = 'document.querySelector("#reader .body")';

async function until(win, check, label) {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    if (await run(win, `Boolean(${check})`)) return;
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  const context = await run(win, `({
    view: state.view, id: state.email?.id, pending: pendingOpenId,
    active: document.activeElement?.textContent?.slice(0, 50), dialog: !!${dialog}
  })`);
  throw new Error("Timed out: " + label + " " + JSON.stringify(context));
}

async function key(win, key) {
  const driver = win.webContents.debugger;
  if (!driver.isAttached()) {
    driver.attach("1.3");
    await driver.sendCommand("Emulation.setFocusEmulationEnabled", { enabled: true });
  }
  const spec = { key, code: key, windowsVirtualKeyCode: { Enter: 13, Tab: 9, Escape: 27 }[key] };
  await driver.sendCommand("Input.dispatchKeyEvent", {
    type: "keyDown", ...spec, ...(key === "Enter" && { text: "\r", unmodifiedText: "\r" }),
  });
  await driver.sendCommand("Input.dispatchKeyEvent", { type: "keyUp", ...spec });
}

async function activate(win, selector, label) {
  win.webContents.focus();
  if (await run(win, '!!document.getElementById("compact-reader-view-open")')) {
    await run(win, 'document.getElementById("compact-reader-view-open").click()');
    await until(win, 'document.getElementById("compact-reader-view-open").getAttribute("aria-expanded") === "true"', "open View");
  }
  await run(win, `${selector}.focus()`);
  await key(win, "Enter");
  await until(win, `${dialog}?.open`, label);
}

async function inspect(win, expected, clipboardIndex, opened) {
  await run(win, `window.copiedLinks = [];
    Object.defineProperty(navigator.clipboard, "writeText", { configurable: true, value: async value => window.copiedLinks.push(value) });`);
  await activate(win, trigger, "open links with Enter");
  assert.deepEqual(await run(win, `Array.from(${dialog}.querySelectorAll("li > div"),
    item => Array.from(item.children, node => node.textContent))`), expected);
  assert.equal(await run(win, 'document.activeElement.textContent'), "Close");
  for (let i = 0; i <= clipboardIndex * 2; i++) await key(win, "Tab");
  const label = "Copy link " + (clipboardIndex + 1);
  await until(win, `document.activeElement.getAttribute("aria-label") === ${JSON.stringify(label)}`, label);
  const described = await run(win, 'document.getElementById(document.activeElement.getAttribute("aria-describedby")).textContent');
  assert(described.includes(expected[clipboardIndex][2]), "Full address is available in the action description");
  assert.deepEqual(opened, []);
  await key(win, "Enter");
  await until(win, 'window.copiedLinks.length === 1', "Copy writes");
  assert.deepEqual(await run(win, "window.copiedLinks"), [expected[clipboardIndex][2]]);
  assert.deepEqual(opened, []);
  await key(win, "Tab");
  await until(win, `document.activeElement.getAttribute("aria-label") === "Open link ${clipboardIndex + 1}"`, "Open focus");
  await key(win, "Enter");
  await until(win, `${dialog}?.open`, "Open leaves the inspection visible");
  const deadline = Date.now() + 1500;
  while (!opened.length && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 15));
  assert.deepEqual(opened.splice(0), [expected[clipboardIndex][2]]);
  await key(win, "Escape");
  await until(win, `!${dialog} && document.activeElement === (document.getElementById("compact-reader-view-open") || ${trigger})`, "Escape returns focus to trigger");
}

async function measure(win) {
  return run(win, `(async () => {
    const summary = values => {
      const times = values.toSorted((a, b) => a - b);
      const at = ratio => Number(times[Math.floor((times.length - 1) * ratio)].toFixed(3));
      return { count: times.length, p50Ms: at(0.5), p95Ms: at(0.95) };
    };
    const list = [], opens = [];
    for (let i = 0; i < 50; i++) {
      const start = performance.now();
      renderList();
      document.getElementById("reader").getBoundingClientRect();
      const listed = performance.now();
      await openMessage(i % 2 ? "school" : "club", false);
      document.getElementById("reader").getBoundingClientRect();
      if (i >= 10) { list.push(listed - start); opens.push(performance.now() - listed); }
    }
    return { list: summary(list), open: summary(opens) };
  })()`);
}

app.whenReady().then(async () => {
  const network = [], opened = [], requests = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { network.push(request.url); reply({ cancel: true }); });
  shell.openExternal = async url => { opened.push(url); };
  const reader = createReaderHost({ htmlFile: html, preloadFile: preload, mode: "bundled" });
  reader.register();
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  const ok = data => ({ success: true, data });
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (_, params) => {
      requests.push(channel);
      switch (channel) {
        case "app:getVersion": return "1.0.0";
        case "config:getTheme": return "light";
        case "morrow:configGetMailView": return { layout: "right" };
        case "morrow:configGetChangelogSeen": return "1.0.0";
        case "morrow:configGetOnboarding": return { status: "existing" };
        case "mail:listAccounts": return ok([account]);
        case "mail:openEmail": return ok({ email: messages.find(email => email.id === params.emailId) });
        case "mail:listFromCache":
        case "mail:listFromNetwork": return ok({ emails: messages, total: messages.length, initialSyncDone: true });
        case "mail:listSnoozed": return ok({ records: [] });
        default: return ok([]);
      }
    });
  }
  const main = new BrowserWindow({ show: false, width: 1080, height: 800,
    webPreferences: { preload, contextIsolation: true, sandbox: true, backgroundThrottling: false } });
  main.webContents.setWindowOpenHandler(({ url }) => { opened.push(url); return { action: "deny" }; });
  await main.loadFile(html);
  await until(main, "notificationShellReady", "shell boot");
  await run(main, "showMail()");
  await until(main, "state.emails.length === 150", "mailbox list");
  console.log(JSON.stringify({ version: baseline < 0 ? "candidate" : "baseline", ...await measure(main) }));
  if (baseline >= 0) { assert.deepEqual(network, []); return; }
  const cases = [[first, [["Download", "files.example.invalid", file], ["Download", "school.example.invalid", portal],
    ["Download", "files.example.invalid", file]], 1], [second, [["Club website", "renewals.example.invalid", renew],
    ["Club crest", "club.example.invalid", "https://club.example.invalid/"],
    ["Email the club", "Email address", "mailto:help@club.example.invalid"]], 0]];
  const verify = async (win, email, expected, index) => {
    await until(win, `${body} && ${trigger} && !document.querySelector("dialog[open]")`, email.subject);
    const requestCount = requests.length;
    await inspect(win, expected, index, opened);
    const mailRequests = /^mail:(openEmail|listFromNetwork|reloadBody|markRead|send|scheduleSend)$/;
    assert.deepEqual(requests.slice(requestCount).filter(channel => mailRequests.test(channel)), []);
    assert.deepEqual(network, [], "Inspecting links makes zero network requests");
  };
  for (const [email, expected, index] of cases) {
    await run(main, `openMessage(${JSON.stringify(email.id)}, false)`);
    await verify(main, email, expected, index);
  }
  await activate(main, trigger, "reopen before navigation");
  await run(main, 'openMessage("plain", false)');
  assert.equal(await run(main, `!${trigger} && !${dialog}`), true, "Switching to plain mail clears the prior link list");
  for (const [email, expected, index] of cases) {
    const { id } = reader.open({ accountId: "office", messageId: email.id });
    const detached = reader.records.get(id).win;
    await verify(detached, email, expected, index);
    detached.destroy();
  }
  console.log("reader-links-electron-ok: two scenarios, both Readers, keyboard, exact clipboard and Open payloads, no requests");
}).then(() => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(0);
}).catch(error => {
  console.error(error.stack || error);
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(1);
});
