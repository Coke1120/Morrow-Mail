"use strict";

// Real shell, preload and SQLite mail handlers. All data stays in a temporary
// profile. Both Chromium and Node outbound requests fail the fixture.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const hostOnly = process.argv.includes("--host-only");
const { app, BrowserWindow, ipcMain, session } = hostOnly ? {} : require("electron");
const fixture = require("./mail-performance-fixture");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-reader-navigation-"));
Object.assign(process.env, { TZ: "UTC", MORROW_MAIL_DIR: temp, MORROW_USER_DATA: temp,
  MORROW_AI_CONFIG_DIR: temp, MORROW_MAIL_SECRETS: "memory" });
if (app) {
  app.setPath("userData", temp);
  app.disableHardwareAcceleration();
  app.commandLine.appendSwitch("disable-background-networking");
  app.on("window-all-closed", () => {});
}

const blocked = [];
const rejectNetwork = channel => {
  blocked.push(channel);
  throw new Error("Unexpected network: " + channel);
};
net.Socket.prototype.connect = () => rejectNetwork("socket");
global.fetch = async () => rejectNetwork("fetch");
const engine = require("../host/mail/engine");
const db = require("../host/mail/db");
require("../host/mail/remote").withClient = async () => rejectNetwork("provider client");
const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const calls = [], threadReads = [];
const messagesByThread = db.messagesByThread;
db.messagesByThread = (accountId, threadId, options) => {
  threadReads.push({ accountId, threadId, ...options });
  return messagesByThread(accountId, threadId, options);
};
const ok = data => ({ success: true, data });
const rfc = id => `<${id}@fixture.invalid>`;
const file = (id, filename) => ({ id, filename, mimeType: "application/pdf" });
const paragraphs = Array.from({ length: 90 }, (_, i) => `Handover paragraph ${i} with travel information.\n\n`).join("");
let uid = 0;
function add(id, subject, props = {}) {
  const day = String(++uid).padStart(2, "0");
  const date = `2026-11-${day}T12:00:00.000Z`;
  db.insertMessage(fixture.message(uid, {
    id, subject, accountId: "office", folderPath: "INBOX", rfcMessageId: rfc(id),
    date, listSortTs: Date.parse(date), fromAddress: "", fromDisplayName: "", ...props,
  }));
}

function seed() {
  for (const id of ["office", "club"]) {
    db.insertAccount({ ...fixture.account, id, email: id + "@fixture.invalid" });
    db.replaceFolders(id, fixture.folders);
  }
  const estimate = (id, props) => add(id, "Project estimate", { threadId: "estimates", ...props });
  estimate("request", {});
  estimate("monday", { inReplyTo: rfc("request"), from: "ava@fixture.invalid", fromAddress: "ava@fixture.invalid", fromDisplayName: "Ava Monday",
    hasAttachments: true, attachments: [file("1", "estimate.pdf"), { id: "2", filename: "signature.png", mimeType: "image/png", isInlineFromApi: true }] });
  estimate("friday", { inReplyTo: rfc("request"), from: "bea@fixture.invalid", fromAddress: "bea@fixture.invalid", fromDisplayName: "Bea Friday",
    hasAttachments: true, attachments: [file("1", "estimate.pdf"), file("2", "estimate.pdf")] });
  estimate("copy", { rfcMessageId: rfc("friday"), folderPath: "Sent", hasAttachments: true, attachments: [file("1", "estimate.pdf")] });
  db.updateMessage("friday", { gmail_id: "friday-provider" });
  db.updateMessage("copy", { gmail_id: "friday-provider" });
  estimate("confirmation", { inReplyTo: " <friday@fixture.invalid> " });
  estimate("other-account", { accountId: "club", rfcMessageId: rfc("friday"), hasAttachments: true, attachments: [file("1", "private.pdf")] });
  estimate("distinct-a", { rfcMessageId: rfc("same-distinct") });
  estimate("distinct-b", { threadId: "separate-conversation", rfcMessageId: rfc("same-distinct") });
  estimate("ambiguous", { inReplyTo: rfc("same-distinct") });
  estimate("missing", { inReplyTo: rfc("other-mailbox-only") });
  estimate("other-only", { accountId: "club", rfcMessageId: rfc("other-mailbox-only") });
  add("other-thread-reply", "Reply filed outside the original thread", { inReplyTo: rfc("friday") });
  estimate("metadata-pending", { bodyComplete: false, textBody: null, hasAttachments: true });
  add("handover", "Travel handover", { textBody: paragraphs });
  add("confirmation-sent", "Travel confirmation sent", { folderPath: "Sent" });
  add("receipt", "Travel equipment receipt", { folderPath: "Sent", threadId: "travel-event",
    from: "Venue <venue@fixture.invalid>", hasAttachments: true, attachments: [file("1", "floor-plan.pdf")] });
  add("menu", "Travel equipment menu", { folderPath: "Sent", threadId: "travel-event",
    from: "Caterer <caterer@fixture.invalid>", hasAttachments: true, attachments: [file("1", "menu.pdf")] });
  add("timetable", "Travel equipment timetable", { folderPath: "Sent", threadId: "travel-event",
    from: "Driver <driver@fixture.invalid>", hasAttachments: true, attachments: [file("1", "timetable.pdf")] });
  add("invoice-a", "Supplier invoice details", { textBody: paragraphs });
  add("invoice-b", "Supplier invoice approval", { folderPath: "Sent" });
}

let win, hold, release;
const js = code => win.webContents.executeJavaScript(code);
async function until(expr) {
  for (let i = 0; i < 240; i++) {
    if (await js(`Boolean(${expr})`)) return;
    await delay(25);
  }
  throw new Error(`Timed out: ${expr}. View ${await js('JSON.stringify([state.accountId,state.folderId,state.query,state.email?.id,pendingOpenId,$("status").textContent])')}`);
}

async function cdp(method, params) {
  const client = win.webContents.debugger;
  if (!client.isAttached()) {
    client.attach("1.3");
    await client.sendCommand("Emulation.setFocusEmulationEnabled", { enabled: true });
  }
  return client.sendCommand(method, params);
}

async function key() {
  const input = { key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 };
  await cdp("Input.dispatchKeyEvent", { type: "keyDown", ...input, text: "\r" });
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", ...input });
}

// CDP exercises Chromium's mouse events without physical hardware.
async function historyMouse(button) {
  const input = { x: 850, y: 280, button, clickCount: 1 };
  await cdp("Input.dispatchMouseEvent", { type: "mousePressed", ...input, buttons: button === "back" ? 8 : 16 });
  await cdp("Input.dispatchMouseEvent", { type: "mouseReleased", ...input, buttons: 0 });
}

async function historyKey(direction, whileHeld) {
  const key = direction === "back" ? "ArrowLeft" : "ArrowRight";
  const input = { key, code: key, modifiers: 1, windowsVirtualKeyCode: direction === "back" ? 37 : 39 };
  await cdp("Input.dispatchKeyEvent", { type: "rawKeyDown", ...input });
  if (whileHeld) {
    await whileHeld();
    await cdp("Input.dispatchKeyEvent", { type: "rawKeyDown", ...input, autoRepeat: true });
  }
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", ...input });
}

async function activate(selector, index = 0) {
  await js(`(() => {
    const node = document.querySelectorAll(${JSON.stringify(selector)})[${index}];
    if (!node || node.disabled || !node.getClientRects().length) throw new Error("Unavailable: " + ${JSON.stringify(selector)});
    node.focus();
    if (document.activeElement !== node) throw new Error("Keyboard focus failed");
  })()`);
  await key();
}

const action = name => `[data-action="reader-${name}"]`;
const row = id => `[data-email-id="${id}"] button.message`;
const check = id => `[data-email-id="${id}"] .row-check`;
async function selectRow(id) {
  await activate(check(id));
  await until(`state.selectedIds.includes(${JSON.stringify(id)})`);
}
const opened = id => until(`state.email?.id === ${JSON.stringify(id)} && !pendingOpenId`);
const bodyCalls = () => calls.filter(call => call.channel === "mail:openEmail").map(call => call.params.emailId);

async function waitForHold() {
  for (let i = 0; !release && i < 240; i++) await delay(25);
  assert.equal(typeof release, "function");
}

async function historyStays(id, input) {
  const before = bodyCalls();
  await input();
  await delay(75);
  assert.deepEqual(await js("[state.email?.id ?? null, pendingOpenId]"), [id, ""]);
  assert.deepEqual(bodyCalls(), before);
}

async function openRow(id) {
  await activate(row(id));
  await opened(id);
}

function folder(account, path) {
  return js(`selectFolder(${JSON.stringify(account)}, ${JSON.stringify(path)}, { offset: 0 })`);
}

async function verifyHost() {
  await engine.init();
  seed();
  const { attachments, history } = require("../renderer/reader-navigation");
  const open = (id, accountId = "office") => engine.answer("mail:openEmail", [{ emailId: id, accountId, cacheOnly: true, includeReplyParent: true }]);
  const opened = await open("confirmation");
  assert.equal(opened.success, true);
  const { email, threadMessages } = opened.data;
  assert.deepEqual(threadMessages.filter(row => row.messageId === rfc("friday")).map(row => row.id), ["friday"]);
  assert.equal(email.replyParent?.id, "friday");
  assert.equal((await open("other-thread-reply")).data.email.replyParent?.id, "friday");
  assert.equal((await open("other-account")).error.code, "email-gone");
  for (const id of ["ambiguous", "missing"]) {
    const result = await open(id);
    assert.equal(result.data.email.replyParent, null);
  }
  const projection = attachments(email, threadMessages);
  assert.equal(projection.incomplete, true);
  assert.deepEqual(projection.files.map(row => JSON.parse(row.key)), [
    ["office", "monday", "1"], ["office", "friday", "1"], ["office", "friday", "2"],
  ]);
  const empty = await open("handover");
  assert.deepEqual(attachments(empty.data.email, empty.data.threadMessages), { files: [], incomplete: false });
  const noBody = await open("metadata-pending");
  assert.equal(noBody.success, true);
  assert.match(noBody.data.email.bodyWarning, /Only downloaded content/);
  assert(threadReads.every(read => read.headersOnly && read.accountId === "office"));
  const nav = history(3);
  const entry = id => ({ id, accountId: "office" });
  [1, 2, 3, 4, 4].forEach(id => nav.record(entry(id)));
  assert.equal(nav.target(-1).id, 3);
  nav.arrive(nav.target(-1));
  assert.equal(nav.target(-1).id, 2);
  nav.remove(nav.target(-1));
  assert.equal(nav.target(-1), undefined);
  assert.equal(nav.target(1).id, 4);
  nav.record(entry(5));
  assert.equal(nav.target(1), undefined);
  assert.equal(nav.target(-1).id, 3);
  assert.deepEqual(blocked, []);
  console.log("reader-navigation-host-ok: real SQLite/provider-copy dedup, parent, attachment metadata, cache-only open, bounded history, zero outbound");
}

async function run() {
  session?.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { blocked.push(request.url); reply({ cancel: true }); });
  await engine.init();
  seed();
  const invoke = async (channel, params) => {
    switch (channel) {
      case "morrow:configGetOnboarding": return { status: "existing" };
      case "morrow:configGetConversationViewEnabled": return true;
      case "morrow:configGetMailView": return { layout: "right" };
      case "app:getVersion":
      case "morrow:configGetChangelogSeen": return "1.0.0";
      case "compose:open":
        calls.push({ channel, params });
        return ok(null);
      case "mail:listAccounts":
      case "mail:localFolders":
      case "mail:listSnoozed":
      case "mail:listFromCache":
      case "mail:searchLocal":
      case "mail:openEmail":
      case "mail:readCachedBody":
      case "mail:listThreadMessages":
        calls.push({ channel, params });
        if (hold?.(channel, params)) {
          hold = null;
          await new Promise(resolve => { release = resolve; });
        }
        return engine.answer(channel, [params]);
      case "mail:listFromNetwork":
      case "mail:markRead":
      case "mail:search":
        return rejectNetwork(channel);
      default:
        if (/^(mail:.*Attachment|mail:.*Summary|agent:.*Generate)/.test(channel)) return rejectNetwork(channel);
        return ok([]);
    }
  };
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) ipcMain.handle(channel, (_event, params) => invoke(channel, params));
  win = new BrowserWindow({ show: false, width: 1160, height: 830, webPreferences: { preload,
    contextIsolation: true, sandbox: true, backgroundThrottling: false } });
  await win.loadFile(html);
  await until("notificationShellReady && state.accounts.length === 2");
  await js("showMail()");
  win.webContents.focus();
  await folder("office", "INBOX");
  await historyStays(null, () => historyMouse("back"));

  await openRow("confirmation");
  assert.equal(threadReads.length, 1);
  assert.deepEqual(threadReads[0], { accountId: "office", threadId: "estimates", headersOnly: true });
  await openRow("request");
  await openRow("monday");
  assert.equal(await js(`document.querySelector('[aria-label="Message history"], ${action("back")}, ${action("forward")}')`), null);
  assert.equal(await js(`document.querySelector('#reader [data-action="forward"]').getAttribute("aria-keyshortcuts")`), "F");
  await historyStays("monday", () => historyMouse("forward"));
  const steps = bodyCalls().length;
  await historyMouse("back");
  await opened("request");
  await historyMouse("back");
  await opened("confirmation");
  await historyStays("confirmation", () => historyMouse("back"));
  await historyMouse("forward");
  await opened("request");
  await historyMouse("forward");
  await opened("monday");
  assert.deepEqual(bodyCalls().slice(steps), ["request", "confirmation", "request", "monday"]);

  await historyKey("back", () => opened("request"));
  await delay(75);
  await opened("request");
  assert.deepEqual(bodyCalls().slice(steps + 4), ["request"]);
  await historyKey("forward");
  await opened("monday");
  await js('$("list-filter").focus()');
  await until('document.activeElement.id === "list-filter"');
  await historyStays("monday", () => historyKey("back"));
  await js('openDialog("about-dialog")');
  await until('$("about-dialog").matches(":modal")');
  await historyStays("monday", async () => {
    await historyMouse("back");
    await historyKey("back");
  });
  await js('$("about-dialog").close()');
  await js('state.prefs.mailView = { layout: "window" }; applyMailView()');
  await historyStays("monday", () => historyMouse("back"));
  await js('state.prefs.mailView = { layout: "bottom" }; applyMailView()');
  await historyMouse("back");
  await opened("request");
  await js('state.prefs.mailView = { layout: "right" }; applyMailView()');
  await historyMouse("back");
  await opened("confirmation");
  await js('$("reader").focus()');
  const forwardKey = { key: "f", code: "KeyF", windowsVirtualKeyCode: 70 };
  await cdp("Input.dispatchKeyEvent", { type: "rawKeyDown", ...forwardKey });
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", ...forwardKey });
  await delay(75);
  const forward = calls.find(call => call.channel === "compose:open")?.params;
  assert.deepEqual([forward?.kind, forward?.sourceMessageId, forward?.subject], ["forward", "confirmation", "Fwd: Project estimate"]);
  await activate(action("parent"));
  await opened("friday");
  assert.equal(await js("state.email.accountId"), "office");
  for (const id of ["ambiguous", "missing"]) {
    await openRow(id);
    assert.equal(await js(`!!document.querySelector('${action("parent")}')`), false);
  }

  await openRow("confirmation");
  const listStart = bodyCalls().length;
  const threadStart = threadReads.length;
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  const rows = await js('Array.from(document.querySelectorAll("[data-attachment-key]"), b => [b.dataset.attachmentKey,b.textContent])');
  assert.deepEqual(rows.map(([key]) => JSON.parse(key)), [["office", "monday", "1"], ["office", "friday", "1"], ["office", "friday", "2"]]);
  assert.match(rows[1][1], /estimate\.pdf.*Bea Friday/);
  assert(rows[1][1].endsWith(await js('shownWhen(new Date("2026-11-03T12:00:00.000Z"))')));
  assert.match(await js('$("reader-conversation-files").textContent'), /metadata is incomplete/);
  assert.equal(bodyCalls().length, listStart);
  assert.equal(threadReads.length, threadStart);
  await activate(action("attachment-source"), 2);
  await opened("friday");
  await until('document.activeElement.classList.contains("attachment-toggle")');
  assert.equal(await js('document.activeElement.getAttribute("aria-expanded")'), "true");
  assert.deepEqual(bodyCalls().slice(listStart), ["friday"]);
  assert.equal(await js(`document.querySelector('${action("conversation-files")}').textContent`), "Return to attachment list");
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.equal(await js("document.activeElement.dataset.attachmentKey"), JSON.stringify(["office", "friday", "2"]));
  assert.deepEqual(bodyCalls().slice(listStart), ["friday"]);

  await openRow("confirmation");
  const scan = bodyCalls().length;
  for (const id of ["request", "monday", "friday"]) await openRow(id);
  assert.deepEqual(bodyCalls().slice(scan), ["request", "monday", "friday"]);
  console.log("estimate body opens: attachment list 0, exact source 1, return 0, sequential scan 3");

  await openRow("handover");
  await selectRow("handover");
  await js('$("reader").scrollTop = 440');
  const scroll = await js('$("reader").scrollTop');
  assert(scroll > 0);
  await activate(action("conversation-files"));
  await until('$("reader-conversation-files").textContent.includes("No attachments")');
  await activate(action("conversation-files"));
  await js('$("reader").scrollTop = ' + scroll);
  await activate("#compact-search-open");
  await until('document.activeElement.id === "search-query"');
  await js('$("search-query").value = "equipment receipt"');
  await key();
  await until('state.query === "equipment receipt" && !state.listLoading');
  await openRow("receipt");
  await selectRow("receipt");
  hold = channel => channel === "mail:listFromCache";
  await historyMouse("back");
  await waitForHold();
  assert.deepEqual(await js("[state.email, pendingOpenId, state.listLoading]"), [null, "", true]);
  const restoring = calls.length;
  await historyMouse("back");
  await delay(75);
  assert.equal(calls.length, restoring);
  release();
  release = null;
  await opened("handover");
  assert.deepEqual(await js('[state.folderId,state.query,state.selectedIds,$("reader").scrollTop]'), ["INBOX", "", ["handover"], scroll]);
  await historyMouse("forward");
  await opened("receipt");
  assert.deepEqual(await js('[state.folderId,state.query,$("search-query").value,state.selectedIds]'),
    ["INBOX", "equipment receipt", "equipment receipt", ["receipt"]]);
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.match(await js('$("reader-conversation-files").textContent'), /floor-plan\.pdf.*menu\.pdf.*timetable\.pdf/);
  await historyMouse("back");
  await opened("handover");
  await folder("office", "Sent");
  await openRow("confirmation-sent");
  await selectRow("confirmation-sent");
  await historyStays("confirmation-sent", () => historyMouse("forward"));
  await js('openMessage("confirmation-sent", false)');
  await folder("office", "Sent");
  assert.equal(await js("state.email"), null);
  await historyMouse("back");
  await opened("handover");
  await historyMouse("forward");
  await opened("confirmation-sent");
  assert.deepEqual(await js("[state.folderId,state.selectedIds]"), ["Sent", ["confirmation-sent"]]);
  db.deleteMessage("handover");
  await historyMouse("back");
  await until('$("status").textContent.includes("no longer in the mailbox")');
  await historyMouse("back");
  await opened("friday");

  hold = (channel, params) => channel === "mail:openEmail" && params.emailId === "confirmation-sent";
  await historyMouse("forward");
  await waitForHold();
  const pending = bodyCalls();
  await historyMouse("forward");
  await historyKey("back");
  assert.deepEqual(bodyCalls(), pending);
  await folder("club", "INBOX");
  await openRow("other-account");
  release();
  await delay(75);
  assert.equal(await js("state.accountId"), "club");
  await historyStays("other-account", () => historyMouse("back"));

  await js('selectAggregateMail("inbox")');
  await openRow("other-account");
  await openRow("confirmation");
  await historyStays("confirmation", () => historyMouse("back"));
  await openRow("monday");
  await historyMouse("back");
  await opened("confirmation");
  await folder("office", "INBOX");
  await historyStays(null, () => historyMouse("forward"));

  await folder("office", "Sent");
  await openRow("timetable");
  const travel = bodyCalls().length;
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.equal(bodyCalls().length, travel);
  await activate(action("attachment-source"), 0);
  await opened("receipt");
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.deepEqual(bodyCalls().slice(travel), ["receipt"]);
  await openRow("timetable");
  const travelScan = bodyCalls().length;
  await openRow("menu");
  await openRow("receipt");
  assert.deepEqual(bodyCalls().slice(travelScan), ["menu", "receipt"]);
  console.log("travel body opens: attachment list 0, exact source 1, return 0, sequential scan 2");

  await js(`state.draftId = "synthetic-open-draft";
    $("compose-subject").value = "Unsent travel notes";
    $("compose-editor").textContent = "Keep my draft text";
    openDialog("compose"); $("compose-close").focus();`);
  await until('$("compose").matches(":modal") && document.activeElement.id === "compose-close"');
  await historyStays("receipt", async () => {
    await historyMouse("back");
    await historyKey("back");
  });
  assert.deepEqual(await js('[state.draftId,$("compose").open,$("compose-subject").value,$("compose-editor").textContent]'),
    ["synthetic-open-draft", true, "Unsent travel notes", "Keep my draft text"]);
  await js('$("compose").close(); state.draftId = null');

  // With thread rendering off, the first explicit list action reads headers
  // once. A late result must never paint itself in a different Reader.
  await js('state.prefs.conversation = false');
  await openRow("timetable");
  const lazy = threadReads.length;
  hold = (channel, params) => channel === "mail:listThreadMessages" && params.emailId === "timetable";
  release = null;
  await activate(action("conversation-files"));
  await waitForHold();
  await openRow("menu");
  release();
  await delay(75);
  assert.equal(await js('$("reader-conversation-files").hidden'), true);
  assert.equal(threadReads.length, lazy + 1);
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.equal(threadReads.length, lazy + 2);

  await folder("office", "INBOX");
  await openRow("invoice-a");
  await activate("#compact-search-open");
  await until('document.activeElement.id === "search-query"');
  await js('$("search-query").value = "invoice"');
  await key();
  await until('state.query === "invoice" && !state.listLoading');
  await openRow("invoice-a");
  await selectRow("invoice-a");
  await js('$("reader").scrollTop = 420');
  const invoiceScroll = await js('$("reader").scrollTop');
  assert(invoiceScroll > 0);
  await folder("office", "Sent");
  await openRow("invoice-b");
  await selectRow("invoice-b");
  await historyMouse("back");
  await opened("invoice-a");
  assert.deepEqual(await js('[state.folderId,state.query,$("search-query").value,state.selectedIds,$("reader").scrollTop]'),
    ["INBOX", "invoice", "invoice", ["invoice-a"], invoiceScroll]);
  await js('openMessage("invoice-a", false)');
  assert.equal(await js('readerHistory.target(-1)?.id === "invoice-a"'), false, "same-view refresh creates no duplicate");
  await historyMouse("forward");
  await opened("invoice-b");
  assert.deepEqual(await js('[state.folderId,state.query,state.selectedIds]'), ["Sent", "", ["invoice-b"]]);

  await js("showFeatures()");
  for (const title of ["Open the parent message", "Go back and forward between messages", "Find conversation attachments"]) {
    assert.equal(await js(`[...document.querySelectorAll("#features-catalog h4")].some(node => node.textContent === ${JSON.stringify(title)} && node.getClientRects().length)`), true);
  }
  assert.match(await js('$("features-catalog").textContent'), /mouse Back and Forward buttons or Alt\+Left and Alt\+Right/);
  await activate("#features-tab-shortcuts");
  await until('$("shortcuts-note").getClientRects().length && $("shortcuts-note").textContent.includes("Alt+Left") && $("shortcuts-note").textContent.includes("Alt+Right")');
  await historyStays("invoice-b", () => historyKey("back"));
  await js("showMail(); selectOutbox()");
  await historyStays(null, async () => {
    await historyMouse("back");
    await historyKey("back");
  });
  assert(calls.some(call => call.channel === "mail:searchLocal" && call.params.query === "equipment receipt"));
  assert(threadReads.every(read => read.headersOnly && ["office", "club"].includes(read.accountId)));
  assert.deepEqual(blocked, []);
  console.log("reader-navigation-electron-ok: CDP mouse and keys, dialog and draft protection, parent and attachments, branching history, search/folder/selection/position, missing/ambiguous, account race, rendered Features and Shortcuts, zero outbound");
}

const ready = hostOnly ? verifyHost() : app.whenReady().then(run);
ready.finally(() => {
  for (const window of BrowserWindow?.getAllWindows() || []) window.destroy();
  db.close();
  fs.rmSync(temp, { recursive: true, force: true });
}).then(() => app?.exit(0), error => {
  console.error(error);
  if (app) app.exit(1);
  else process.exitCode = 1;
});
