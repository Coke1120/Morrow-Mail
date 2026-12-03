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

async function key() {
  const client = win.webContents.debugger;
  if (!client.isAttached()) {
    client.attach("1.3");
    await client.sendCommand("Emulation.setFocusEmulationEnabled", { enabled: true });
  }
  const input = { key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 };
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyDown", ...input, text: "\r" });
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyUp", ...input });
}

async function activate(selector, index = 0) {
  if (selector === action("conversation-files")) {
    await activate("#compact-reader-view-open");
    await until('$("compact-reader-view").matches(":popover-open")');
  }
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

  await openRow("confirmation");
  assert.equal(threadReads.length, 1);
  assert.deepEqual(threadReads[0], { accountId: "office", threadId: "estimates", headersOnly: true });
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
  const filesLabel = "Attachments in this conversation";
  const viewEntry = `#compact-reader-view ${action("conversation-files")}`;
  assert.equal(await js(`document.querySelector('${viewEntry}').textContent`), filesLabel);
  assert.equal(await js(`document.querySelector('${viewEntry} svg').getAttribute("aria-hidden")`), "true");
  assert.equal(await js(`document.querySelector('.reader-navigation ${action("conversation-files")}')`), null);
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  const rows = await js('Array.from(document.querySelectorAll("[data-attachment-key]"), b => [b.dataset.attachmentKey,b.textContent])');
  assert.deepEqual(rows.map(([key]) => JSON.parse(key)), [["office", "monday", "1"], ["office", "friday", "1"], ["office", "friday", "2"]]);
  assert.match(rows[1][1], /estimate\.pdf.*Bea Friday/);
  assert(rows[1][1].endsWith(await js('shownWhen(new Date("2026-11-03T12:00:00.000Z"))')));
  assert.match(await js('$("reader-conversation-files").textContent'), /metadata is incomplete/);
  await until('!$("compact-reader-view").matches(":popover-open") && !!document.activeElement.dataset.attachmentKey');
  assert.equal(bodyCalls().length, listStart);
  assert.equal(threadReads.length, threadStart);
  await activate(action("attachment-source"), 2);
  await opened("friday");
  await until('document.activeElement.classList.contains("attachment-toggle")');
  assert.equal(await js('document.activeElement.getAttribute("aria-expanded")'), "true");
  assert.deepEqual(bodyCalls().slice(listStart), ["friday"]);
  assert.equal(await js(`document.querySelector('${viewEntry}').textContent`), filesLabel);
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.equal(await js("document.activeElement.dataset.attachmentKey"), JSON.stringify(["office", "friday", "2"]));
  assert.deepEqual(bodyCalls().slice(listStart), ["friday"]);
  await activate(action("close-conversation-files"));
  assert.equal(await js('$("reader-conversation-files").hidden && document.activeElement.id === "compact-reader-view-open"'), true);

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
  await activate("#compact-reader-view-open");
  await until('$("compact-reader-view").matches(":popover-open")');
  assert.equal(await js(`document.querySelector('${viewEntry}')`), null);
  assert.equal(await js('$("reader-conversation-files")'), null);
  await js('$("compact-reader-view").hidePopover(); $("reader").scrollTop = ' + scroll);
  await activate("#compact-search-open");
  await until('document.activeElement.id === "search-query"');
  await js('$("search-query").value = "equipment receipt"');
  await key();
  await until('state.query === "equipment receipt" && !state.listLoading');
  await openRow("receipt");
  await selectRow("receipt");
  await activate(action("back"));
  await opened("handover");
  assert.deepEqual(await js('[state.folderId,state.query,state.selectedIds,$("reader").scrollTop]'), ["INBOX", "", ["handover"], scroll]);
  await activate(action("forward"));
  await opened("receipt");
  assert.deepEqual(await js('[state.folderId,state.query,$("search-query").value,state.selectedIds]'),
    ["INBOX", "equipment receipt", "equipment receipt", ["receipt"]]);
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.match(await js('$("reader-conversation-files").textContent'), /floor-plan\.pdf.*menu\.pdf.*timetable\.pdf/);
  await activate(action("back"));
  await opened("handover");
  await folder("office", "Sent");
  await openRow("confirmation-sent");
  await selectRow("confirmation-sent");
  assert.equal(await js(`document.querySelector('${action("forward")}').disabled`), true);
  await js('openMessage("confirmation-sent", false)');
  await activate(action("back"));
  await opened("handover");
  await activate(action("forward"));
  await opened("confirmation-sent");
  assert.deepEqual(await js("[state.folderId,state.selectedIds]"), ["Sent", ["confirmation-sent"]]);
  db.deleteMessage("handover");
  await activate(action("back"));
  await until('$("status").textContent.includes("no longer in the mailbox")');
  await activate(action("back"));
  await opened("friday");

  hold = (channel, params) => channel === "mail:openEmail" && params.emailId === "confirmation-sent";
  await activate(action("forward"));
  for (let i = 0; !release && i < 240; i++) await delay(25);
  assert.equal(typeof release, "function");
  await folder("club", "INBOX");
  await openRow("other-account");
  release();
  await delay(75);
  assert.deepEqual(await js('[state.accountId,state.email.id,!!document.querySelector(\'[data-action="reader-back"]\')]'),
    ["club", "other-account", false]);

  await js('selectAggregateMail("inbox")');
  await openRow("other-account");
  await openRow("confirmation");
  assert.equal(await js(`!!document.querySelector('${action("back")}')`), false);
  await openRow("monday");
  await activate(action("back"));
  await opened("confirmation");
  await folder("office", "INBOX");
  assert.equal(await js(`!!document.querySelector('${action("forward")}')`), false);

  await folder("office", "Sent");
  await openRow("timetable");
  const travel = bodyCalls().length;
  assert.equal(await js(`document.querySelector('${viewEntry}').textContent`), filesLabel + " (3)");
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

  // Keep live draft fields while navigation changes the main Reader.
  await js(`state.draftId = "synthetic-open-draft"; $("compose").open = true;
    $("compose-subject").value = "Unsent travel notes";
    $("compose-editor").textContent = "Keep my draft text";`);
  await js('navigateReaderHistory(-1)');
  await opened("menu");
  assert.deepEqual(await js('[state.draftId,$("compose").open,$("compose-subject").value,$("compose-editor").textContent]'),
    ["synthetic-open-draft", true, "Unsent travel notes", "Keep my draft text"]);
  await js('$("compose").open = false; state.draftId = null');

  // With thread rendering off, the first explicit list action reads headers
  // once. A late result must never paint itself in a different Reader.
  await js('state.prefs.conversation = false');
  const lazy = threadReads.length;
  await openRow("timetable");
  assert.equal(threadReads.length, lazy);
  assert.equal(await js(`document.querySelector('${viewEntry}').textContent`), filesLabel);
  hold = (channel, params) => channel === "mail:listThreadMessages" && params.emailId === "timetable";
  release = null;
  await activate(action("conversation-files"));
  for (let i = 0; !release && i < 240; i++) await delay(25);
  assert.equal(typeof release, "function");
  await openRow("menu");
  release();
  await delay(75);
  assert.equal(await js('$("reader-conversation-files").hidden'), true);
  assert.equal(threadReads.length, lazy + 1);
  await activate(action("conversation-files"));
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  assert.equal(threadReads.length, lazy + 2);
  assert.equal(await js(`document.querySelector('${viewEntry}').textContent`), filesLabel + " (3)");

  const fallbackEntry = `#reader > .reader-actions > ${action("conversation-files")}`;
  await js(`(() => {
    const showPopover = HTMLElement.prototype.showPopover;
    try {
      HTMLElement.prototype.showPopover = undefined;
      renderReader(false);
    } finally { HTMLElement.prototype.showPopover = showPopover; }
  })()`);
  assert.equal(await js(`document.querySelector('${fallbackEntry}').textContent`), filesLabel);
  await activate(fallbackEntry);
  await until('document.querySelectorAll("[data-attachment-key]").length === 3');
  await activate(action("close-conversation-files"));
  assert.equal(await js(`document.activeElement.matches('${fallbackEntry}')`), true);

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
  await activate(action("back"));
  await opened("invoice-a");
  assert.deepEqual(await js('[state.folderId,state.query,$("search-query").value,state.selectedIds,$("reader").scrollTop]'),
    ["INBOX", "invoice", "invoice", ["invoice-a"], invoiceScroll]);
  await js('openMessage("invoice-a", false)');
  assert.equal(await js('readerHistory.target(-1)?.id === "invoice-a"'), false, "same-view refresh creates no duplicate");
  await activate(action("forward"));
  await opened("invoice-b");
  assert.deepEqual(await js('[state.folderId,state.query,state.selectedIds]'), ["Sent", "", ["invoice-b"]]);

  await js("showFeatures()");
  for (const title of ["Open the parent message", "Go back and forward between messages", "Find conversation attachments"]) {
    assert.equal(await js(`[...document.querySelectorAll("#features-catalog h4")].some(node => node.textContent === ${JSON.stringify(title)} && node.getClientRects().length)`), true);
  }
  assert(calls.some(call => call.channel === "mail:searchLocal" && call.params.query === "equipment receipt"));
  assert(threadReads.every(read => read.headersOnly && ["office", "club"].includes(read.accountId)));
  assert.deepEqual(blocked, []);
  console.log("reader-navigation-electron-ok: parent and attachments, branching history, search/folder/selection/position, missing/ambiguous, account race, rendered Features, zero outbound");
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
