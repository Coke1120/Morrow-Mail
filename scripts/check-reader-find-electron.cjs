"use strict";

// Run with Electron. Both windows use the production renderer and preload.
// All mailbox calls use synthetic responses and outbound requests are blocked.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-reader-find-"));
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const accounts = ["office", "home"].map(id => ({
  id, email: id + "@example.invalid", bodyEpoch: 0, platform: "imap",
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] },
}));
const message = {
  accountId: "office", folderId: "INBOX", bodyEpoch: 0, date: "2026-12-01T05:00:00Z",
  from: "Coordinator <sender@example.invalid>", bodyComplete: true, unread: false,
  bodyVersion: 1, htmlBody: null, textBody: null, bodyWarning: "", encodingWarning: "",
};
const notice = { ...message, id: "notice", subject: "Meeting notice",
  textBody: "Use Room 201.\n\n> Earlier note: ROOM 201.\n\nClose the door." };
const itinerary = { ...message, id: "itinerary", subject: "Forwarded itinerary",
  htmlBody: '<p>Flight <strong>HX 009</strong> departs early.</p>'
    + '<blockquote><p>Earlier itinerary: hx 009.</p></blockquote>'
    + '<p style="display:none">HX 009 invisible-marker</p>'
    + '<p style="opacity:0">HX 009 invisible-marker</p>'
    + '<p style="max-height:0;overflow:hidden">HX 009 invisible-marker</p>' };
const home = { ...message, accountId: "home", id: "home", subject: "Personal mailbox", textBody: "Another message." };
const messages = [notice, itinerary, home];
const ok = data => ({ success: true, data });
const evaluate = (win, code) => win.webContents.executeJavaScript(code);
const query = selector => `document.querySelector(${JSON.stringify(selector)})`;
const body = query("#reader .body");
const panel = query(".reader-find");
const trigger = `Array.from(document.querySelectorAll("#reader button")).find(button => button.textContent === "Find in this email")`;
const input = query(".reader-find input");
const status = query(".reader-find [role=status]");
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));

async function until(win, expression, label) {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    if (await evaluate(win, `Boolean(${expression})`)) return;
    await pause(25);
  }
  const page = await evaluate(win, `({ title: document.title, message: document.querySelector("#reader h2")?.textContent, dialog: document.querySelector("dialog[open]")?.id })`);
  throw new Error("Timed out waiting for " + label + ": " + JSON.stringify(page));
}

function key(win, keyCode, modifiers = []) {
  win.webContents.sendInputEvent({ type: "keyDown", keyCode, modifiers });
  win.webContents.sendInputEvent({ type: "keyUp", keyCode, modifiers });
}

function type(win, value) {
  return evaluate(win, `${input}.value = ${JSON.stringify(value)}; ${input}.dispatchEvent(new Event("input"))`);
}

async function refreshWithoutRepaint(win) {
  const refreshed = await evaluate(win, `(() => {
    const before = state.email;
    const visible = ${body};
    const find = ${trigger};
    applyCachedBody({ ...before, bodyVersion: 2 });
    return { replaced: before !== state.email, before: before.bodyVersion, after: state.email.bodyVersion,
      sameBody: visible === ${body}, sameFind: find === ${trigger} };
  })()`);
  assert.deepEqual(refreshed, { replaced: true, before: 1, after: 2, sameBody: true, sameFind: true });
  await evaluate(win, `${trigger}.click()`);
  assert.equal(await evaluate(win, `document.activeElement === ${input} && !!${input}`), true,
    "Find button still works after an identical-body cache refresh");
  await evaluate(win, `${query(".reader-find button:last-of-type")}.click()`);
  assert.equal(await evaluate(win, `document.activeElement === (document.getElementById("compact-reader-view-open") || ${trigger})`), true);
}

async function exercise(win, email, term, matchTexts) {
  await until(win, `${body} && !document.querySelector("dialog[open]")`, email.subject);
  // This probe exercises navigation between visible matches, including one in a quote.
  await evaluate(win, `${body}.querySelectorAll(".reader-quote-fold").forEach(fold => { fold.open = true; })`);
  win.webContents.focus();
  await evaluate(win, `${body}.focus()`);
  assert.equal(await evaluate(win, `document.activeElement === ${body}`), true);

  key(win, "F", [process.platform === "darwin" ? "meta" : "control"]);
  await until(win, `${input} && document.activeElement === ${input}`, "keyboard shortcut and input focus");
  assert.equal(await evaluate(win, `${status}.textContent`), "");
  await type(win, term);
  const ranges = name => `[...(CSS.highlights.get(${JSON.stringify(name)}) || [])].map(range => range.toString())`;
  assert.deepEqual(await evaluate(win, ranges("reader-find")), matchTexts);
  assert.deepEqual(await evaluate(win, ranges("reader-find-current")), [matchTexts[0]]);
  assert.equal(await evaluate(win, `${status}.textContent`), "1 of 2");
  key(win, "Enter");
  await until(win, `${status}.textContent === "2 of 2"`, "next with Enter");
  assert.deepEqual(await evaluate(win, ranges("reader-find-current")), [matchTexts[1]]);
  key(win, "Enter", ["shift"]);
  await until(win, `${status}.textContent === "1 of 2"`, "previous with Shift+Enter");
  await evaluate(win, `${query(".reader-find button:first-of-type")}.click()`);
  assert.equal(await evaluate(win, `${status}.textContent`), "2 of 2", "Previous wraps");
  await evaluate(win, `${query(".reader-find button:nth-of-type(2)")}.click()`);
  assert.equal(await evaluate(win, `${status}.textContent`), "1 of 2", "Next wraps");
  await type(win, email.htmlBody ? "invisible-marker" : "missing-room");
  assert.equal(await evaluate(win, `${status}.textContent`), "No matches");
  assert.deepEqual(await evaluate(win, ranges("reader-find")), []);
  await type(win, "   ");
  assert.equal(await evaluate(win, `${status}.textContent`), "");
  await type(win, term);
  await evaluate(win, `${input}.focus()`);
  key(win, "Escape");
  await until(win, `!${panel} && !CSS.highlights.has("reader-find") && !CSS.highlights.has("reader-find-current")`, "Escape cleanup");
  assert.equal(await evaluate(win, `document.activeElement === ${body}`), true, "Escape restores focus to message body");

  return evaluate(win, `(() => {
    const trigger = Array.from(document.querySelectorAll("#reader button")).find(button => button.textContent === "Find in this email");
    trigger.click();
    document.querySelector(".reader-find button:last-of-type").click();
    return document.activeElement === (document.getElementById("compact-reader-view-open") || trigger);
  })()`).then(result => assert.equal(result, true, "Close restores focus to the visible Find entry point"));
}

app.whenReady().then(async () => {
  const requests = [], network = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { network.push(request.url); reply({ cancel: true }); });
  const reader = createReaderHost({ htmlFile: html, preloadFile: preload, mode: "bundled" });
  reader.register();
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (event, params) => {
      requests.push({ owner: event.sender.id, channel });
      switch (channel) {
        case "app:getVersion": return "1.0.0";
        case "config:getTheme": return "light";
        case "morrow:configGetMailView": return { layout: "right" };
        case "morrow:configGetChangelogSeen": return "1.0.0";
        case "morrow:configGetOnboarding": return { status: "existing" };
        case "mail:listAccounts": return ok(accounts);
        case "mail:openEmail": return ok({ email: messages.find(email => email.id === params.emailId) });
        case "mail:listFromCache":
        case "mail:listFromNetwork":
          return ok({ emails: messages.filter(email => !params?.accountId || email.accountId === params.accountId), total: 3, initialSyncDone: true });
        case "mail:listSnoozed": return ok({ records: [] });
        default: return ok([]);
      }
    });
  }
  const shell = new BrowserWindow({ show: false, width: 1080, height: 800, webPreferences: { preload,
    contextIsolation: true, sandbox: true, backgroundThrottling: false } });
  await shell.loadFile(html);
  await until(shell, "notificationShellReady", "shell boot");
  await evaluate(shell, "showMail()");
  shell.webContents.focus();
  key(shell, "F", [process.platform === "darwin" ? "meta" : "control"]);
  await until(shell, 'document.activeElement.id === "search-query"', "global search shortcut without an open message");
  await evaluate(shell, 'openMessage("notice", true)');
  await pause(100);
  const shellReadCount = requests.length;
  await refreshWithoutRepaint(shell);
  await exercise(shell, notice, "room 201", ["Room 201", "ROOM 201"]);
  assert.deepEqual(requests.slice(shellReadCount), [], "Find makes no IPC calls in the main Reader");

  await evaluate(shell, `${body}.focus()`);
  key(shell, "F", [process.platform === "darwin" ? "meta" : "control"]);
  await until(shell, input, "reopening Find before switching message");
  await type(shell, "room");
  const clearedBeforeSwitch = await evaluate(shell, `(async () => {
    const oldFind = ${trigger};
    const opening = openMessage("itinerary", true);
    const cleared = !${panel} && !CSS.highlights.has("reader-find");
    await opening;
    oldFind.click();
    return cleared && !${panel};
  })()`);
  assert.equal(clearedBeforeSwitch, true, "Pending navigation and stale Find controls cannot search the new message");
  assert.equal(await evaluate(shell, `!${panel} && !CSS.highlights.has("reader-find")`), true);
  await exercise(shell, itinerary, "HX 009", ["HX 009", "hx 009"]);
  await evaluate(shell, `${body}.focus()`);
  key(shell, "F", [process.platform === "darwin" ? "meta" : "control"]);
  await until(shell, input, "reopening Find before switching account");
  await type(shell, "HX 009");
  await evaluate(shell, 'selectFolder("home", "INBOX")');
  assert.equal(await evaluate(shell, `!${panel} && !CSS.highlights.has("reader-find")`), true);
  await evaluate(shell, 'openMessage("home", true)');
  await evaluate(shell, 'showFeatures()');
  assert.match(await evaluate(shell, 'document.getElementById("features-catalog").textContent'), /Find text in the open email/);
  assert.match(await evaluate(shell, 'document.getElementById("shortcuts-list").textContent'), /Find text in the open email/);

  for (const [email, term, matches] of [[notice, "room 201", ["Room 201", "ROOM 201"]],
    [itinerary, "HX 009", ["HX 009", "hx 009"]]]) {
    const { id } = reader.open({ accountId: email.accountId, messageId: email.id });
    const detached = reader.records.get(id).win;
    await until(detached, `${body} && !document.querySelector("dialog[open]")`, "detached Reader");
    await pause(100);
    const readCount = requests.length;
    await refreshWithoutRepaint(detached);
    await exercise(detached, email, term, matches);
    assert.deepEqual(requests.slice(readCount).filter(row => row.owner === detached.webContents.id), [],
      "Find makes no IPC calls in the detached Reader");
    detached.destroy();
  }
  assert.deepEqual(network, []);
  assert.deepEqual(requests.filter(row => /(?:^reader-question:|^ai|^mail:(?:send|scheduleSend|markRead|summarizeEmail))/i.test(row.channel)), []);
  console.log("reader-find-electron-ok: main and detached Reader, native shortcut, plain and HTML, quotes, hidden text, same-body refresh, navigation, focus, scope and zero outbound requests");
}).then(() => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
  app.exit(0);
}).catch(error => {
  console.error(error.stack || error);
  app.exit(1);
});
