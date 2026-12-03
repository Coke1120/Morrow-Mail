"use strict";

// Uses the real renderer, preload, and detached Reader and Compose hosts.
// Mailbox data and responses are synthetic; outbound requests are blocked.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const repo = process.env.MORROW_COMPACT_FIXTURE_REPO || path.resolve(__dirname, "..");
const output = process.env.MORROW_COMPACT_OUTPUT;
const baseline = process.env.MORROW_COMPACT_BASELINE === "1";
const { createReaderHost, CHANNELS } = require(path.join(repo, "host/reader-window"));
const { createComposeHost, CHANNELS: COMPOSE_CHANNELS } = require(path.join(repo, "host/compose-window"));
const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-compact-mail-"));
app.setPath("userData", profile);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});

const html = path.join(repo, "renderer/index.html");
const preload = path.join(repo, "renderer/preload.js");
const accounts = ["office", "club"].map(id => ({ id, email: id + "@fixture.invalid", bodyEpoch: 0,
  displayName: id === "office" ? "Office fixtures" : "Club fixtures", platform: "imap",
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" },
    { id: "Reports", name: "Reports" }], more: [] } }));
const make = (id, accountId = "office", folderId = "INBOX", subject = "Weekly notes", date = "2026-11-28") => ({
  id, accountId, folderId, subject, date: date + "T12:00:00Z", bodyEpoch: 0, bodyVersion: 1,
  from: "Alex <alex@fixture.invalid>", to: [accountId + "@fixture.invalid"], cc: ["reviewer@fixture.invalid"],
  hasAttachments: id === "box-0", attachments: id === "box-0" ? [{ id: "1", filename: "venue.pdf", size: 6 }] : [],
  bodyComplete: true, unread: false, textBody: "Venue timetable: meet at the east entrance. Bring the printed agenda.",
  htmlBody: "<p>Venue timetable: meet at the east entrance.</p><p>Bring the printed agenda.</p>",
});
const rows = [
  ...Array.from({ length: 32 }, (_, i) => make("box-" + i, "office", "INBOX", i === 0 ? "Venue timetable" : "Weekly notes " + i)),
  make("searched", "club", "Reports", "Venue report", "2026-11-15"),
  make("old", "club", "Reports", "Venue report last month", "2026-10-15"),
  make("other", "office", "Reports", "Venue report elsewhere", "2026-11-15"),
];
rows[0].to.push("events@fixture.invalid");
const local = { id: "__morrow_local__", email: "", displayName: "Local Folders", isLocal: true,
  folders: { primary: [{ id: "local-folder:archive", name: "Archive" }], more: [] } };
const calls = [], outbound = [];
const ok = data => ({ success: true, data });
const js = (win, code) => win.webContents.executeJavaScript(code);
const id = name => `document.getElementById(${JSON.stringify(name)})`;

async function wait(win, expression) {
  for (let i = 0; i < 300; i++) {
    if (await js(win, `Boolean(${expression})`)) return;
    await delay(25);
  }
  throw new Error("Electron condition not met: " + expression + " " + await js(win,
    `JSON.stringify([state.query,state.accountId,state.folderId,state.listTotal,document.activeElement?.outerHTML.slice(0,180)])`));
}
async function key(win, name, modifiers = []) {
  const codes = { Enter: 13, Escape: 27, ArrowDown: 40, ArrowUp: 38, Tab: 9, F: 70, A: 65, a: 65 };
  const mask = modifiers.reduce((result, modifier) => result | ({ alt: 1, control: 2, meta: 4, shift: 8 })[modifier], 0);
  const client = win.webContents.debugger;
  if (!client.isAttached()) client.attach("1.3");
  const input = { key: name, code: name.length === 1 ? "Key" + name.toUpperCase() : name, windowsVirtualKeyCode: codes[name], modifiers: mask };
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyDown", ...input, ...(name === "Enter" ? { text: "\r" } : {}) });
  await client.sendCommand("Input.dispatchKeyEvent", { type: "keyUp", ...input });
}
async function activate(win, selector) {
  await js(win, `document.querySelector(${JSON.stringify(selector)}).focus()`);
  await key(win, "Enter");
}
async function screenshot(win, name) {
  if (!output) return;
  fs.mkdirSync(output, { recursive: true });
  fs.writeFileSync(path.join(output, name + ".png"), (await win.webContents.capturePage()).toPNG());
}
function list(params, forSearch) {
  let matches = rows.filter(row => (!params.accountId || row.accountId === params.accountId)
    && (!params.folderId || row.folderId === params.folderId));
  if (!forSearch && (params.folderKey || params.mailboxes)) matches = matches.filter(row => row.folderId === "INBOX");
  if (params.listFilter) matches = matches.filter(row => row.subject.toLowerCase().includes(params.listFilter.toLowerCase()));
  if (params.filterAttachments) matches = matches.filter(row => row.hasAttachments);
  if (params.exactRecipient) matches = matches.filter(row => (params.exactRecipient.field === "to" ? row.to
    : params.exactRecipient.field === "cc" ? row.cc : [...row.to, ...row.cc]).includes(params.exactRecipient.address));
  if (params.query) matches = matches.filter(row => row.subject.toLowerCase().includes(params.query.toLowerCase())
    && (!params.dateFrom || row.date.slice(0, 10) >= params.dateFrom)
    && (!params.dateThrough || row.date.slice(0, 10) <= params.dateThrough));
  return forSearch ? matches : { emails: matches, total: matches.length, initialSyncDone: true };
}

async function measure(win) {
  return js(win, `(() => {
    const list = $("message-list").getBoundingClientRect(), card = $("messages").getBoundingClientRect();
    const visibleRows = [...$("message-list").querySelectorAll("button.message")].filter(row => {
      const box = row.getBoundingClientRect();
      return box.top >= Math.max(list.top, card.top) && box.bottom <= Math.min(list.bottom, card.bottom, innerHeight);
    }).length;
    const body = $("reader").querySelector(".body p");
    const toolbar = $("reader").querySelector(".reader-actions");
    const buttons = [...toolbar.querySelectorAll("button,select")].filter(row => row.getClientRects().length);
    return { viewport: [innerWidth,innerHeight], rows: visibleRows, listTop: Number(list.top.toFixed(2)),
      bodyTop: Number((body.getBoundingClientRect().top - $("reader").getBoundingClientRect().top).toFixed(2)),
      toolbarRows: new Set(buttons.map(row => Math.round(row.getBoundingClientRect().top / 8))).size,
      toolbarWidth: toolbar.clientWidth, toolbarScroll: toolbar.scrollWidth };
  })()`);
}

app.whenReady().then(async () => {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  const host = createReaderHost({ htmlFile: html, preloadFile: preload, mode: "bundled" });
  host.register();
  const compose = createComposeHost({ htmlFile: html, preloadFile: preload, mode: "bundled" }).register();
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel) || COMPOSE_CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (_event, params = {}) => {
      calls.push({ channel, params });
      if (channel === "morrow:configGetOnboarding") return { status: "existing" };
      if (channel === "app:getVersion" || channel === "morrow:configGetChangelogSeen") return "1.0.0";
      if (channel === "morrow:configGetMailView") return { layout: "right" };
      if (channel === "morrow:configGetMailHiddenColumns") return ["recipient", "date"];
      if (channel === "config:getTheme") return "light";
      if (channel === "mail:listAccounts") return ok(accounts);
      if (channel === "mail:localFolders") return ok(local);
      if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") return ok(list(params, false));
      if (channel === "mail:searchLocal") return ok(list(params, true));
      if (channel === "mail:openEmail") return ok({ email: rows.find(row => row.id === params.emailId) });
      if (channel === "mail:listSnoozed") return ok({ records: [] });
      return ok([]);
    });
  }
  const win = new BrowserWindow({ show: false, width: 1430, height: 880, useContentSize: true, webPreferences: { preload,
    sandbox: true, contextIsolation: true, backgroundThrottling: false } });
  await win.loadFile(html);
  await wait(win, "notificationShellReady && state.accounts.length === 2");
  await js(win, 'showMail(); selectFolder("office", "INBOX")');
  await wait(win, 'state.listTotal === 32 && !state.listLoading');
  await delay(150);
  await js(win, 'openMessage("box-0", false)');
  await wait(win, 'state.email?.id === "box-0" && document.querySelector("#reader .body p")');
  const name = baseline ? "before" : "after";
  const defaultLayout = await measure(win);
  console.log(name + "-default", JSON.stringify(defaultLayout));
  await screenshot(win, name + "-default");
  assert.equal(await js(win, "state.email?.id"), "box-0", "the screenshot still shows the measured message");
  if (baseline) {
    await js(win, 'for (const name of ["search-dates","search-scope","recipient-filter"]) $(name).open = true');
    console.log("before-expanded", JSON.stringify(await measure(win)));
    await screenshot(win, "before-expanded");
    return;
  }
  assert(defaultLayout.rows >= 6 && defaultLayout.toolbarWidth >= defaultLayout.toolbarScroll);
  assert.equal(await js(win, 'document.querySelector(".compact-menu:popover-open")'), null);
  assert.equal(await js(win, '["retrieval-status","retrieval-cancel-reveal"].every(name => $(name).parentElement.id === "list-head")'), true);
  assert.equal(await js(win, '$("list-head").textContent.includes("nullnull")'), false);
  await js(win, '$("list-filter").value="venue"; $("list-filter").dispatchEvent(new Event("input"))');
  await wait(win, "state.listTotal === 1");
  await js(win, '$("filter-chip").click()');
  await wait(win, 'state.listTotal === 32 && document.activeElement.id === "list-filter"');

  await activate(win, "#compact-filters-open");
  await wait(win, '$("compact-filters").matches(":popover-open")');
  await js(win, '$("recipient-filter-address").value = "events@fixture.invalid"; $("recipient-filter-form").requestSubmit()');
  await wait(win, 'state.listTotal === 1 && !$("compact-clear-recipient").hidden');
  await activate(win, "#compact-clear-recipient");
  await wait(win, 'state.listTotal === 32 && document.activeElement.id === "list-filter"');
  await activate(win, "#compact-filters-open");
  await wait(win, '$("compact-filters").matches(":popover-open")');
  await activate(win, "#list-has-files");
  await wait(win, 'state.listTotal === 1 && !$("compact-clear-files").hidden');
  await key(win, "Escape");
  await wait(win, '!$("compact-filters").matches(":popover-open") && document.activeElement.id === "compact-filters-open"');
  await activate(win, "#compact-clear-files");
  await wait(win, "state.listTotal === 32");

  // Search controls use the original form and submit the existing scope/date fields.
  await activate(win, "#compact-search-open");
  await wait(win, '$("compact-search").matches(":popover-open") && document.activeElement.id === "search-query"');
  await screenshot(win, "after-search-open");
  await js(win, `$("search-account").value="club"; $("search-account").dispatchEvent(new Event("change"));
    $("search-folder").value="Reports"; $("search-folder").dispatchEvent(new Event("change"));
    $("search-dates").open=true; $("search-date-from").value="2026-11-01"; $("search-date-through").value="2026-11-30";
    $("search-query").value="venue"; $("search-query").focus()`);
  await key(win, "Enter");
  await wait(win, 'state.query === "venue" && state.emails[0]?.id === "searched" && !$("compact-search").matches(":popover-open")');
  assert.match(await js(win, '$("list-coverage").textContent'), /club@fixture\.invalid.*Reports.*1 returned/);
  assert(calls.some(({ channel, params }) => channel === "mail:searchLocal" && params.accountId === "club" && params.folderId === "Reports"
    && params.dateFrom === "2026-11-01" && params.dateThrough === "2026-11-30"));
  await js(win, 'selectFolder("office","INBOX")');
  await wait(win, "state.listTotal === 32");
  await js(win, 'openMessage("box-0", false)');
  const checkDraft = async (kind, activateAction) => {
    const existing = new Set(compose.records.keys());
    await activateAction();
    for (let i = 0; i < 80 && compose.records.size === existing.size; i++) await delay(25);
    const opened = [...compose.records].filter(([id]) => !existing.has(id));
    assert.equal(opened.length, 1, "one Compose window opens");
    const { win: draft, seed } = opened[0][1];
    assert.equal(seed.kind, kind);
    assert.equal(seed.sourceMessageId, "box-0");
    await wait(draft, '$("compose-to")?.value.includes("alex@fixture.invalid")');
    const addresses = field => js(draft, `$(${JSON.stringify(field)}).value.match(/[^\\s<>,]+@[^\\s<>,]+/g) || []`);
    assert.deepEqual(await addresses("compose-to"), ["alex@fixture.invalid"]);
    assert.deepEqual(await addresses("compose-cc"), kind === "all"
      ? ["events@fixture.invalid", "reviewer@fixture.invalid"] : []);
    draft.destroy();
  };
  const reply = '#reader .compact-reader > [data-action="reply"]';
  const replyAll = '#reader .compact-reader > [data-action="reply-all"]';
  const testReplies = async (reader, label, narrow = false) => {
    await wait(reader, `document.querySelector(${JSON.stringify(replyAll)})`);
    await wait(reader, `document.querySelector("#reader .compact-reader").clientWidth ${narrow ? "<" : ">="} 375`);
    if (narrow) await wait(reader, '["forward", "move"].every(action => $("compact-reader-more").querySelector("[data-action=" + action + "]"))');
    const layout = await measure(reader);
    assert(layout.toolbarScroll <= layout.toolbarWidth, label + " " + JSON.stringify(layout));
    assert.equal(await js(reader, `(() => {
      const first = document.querySelector(${JSON.stringify(reply)});
      const next = document.querySelector(${JSON.stringify(replyAll)});
      const a = first.getBoundingClientRect(), b = next.getBoundingClientRect();
      return first.nextElementSibling === next && a.width > 0 && b.width > 0 && a.right <= b.left
        && a.top === b.top && b.right <= innerWidth
        && document.querySelectorAll("#reader [data-action=reply-all]").length === 1
        && !document.querySelector("#compact-reader-replies, #compact-reader-replies-open");
    })()`), true);
    await checkDraft("reply", () => activate(reader, reply));
    await checkDraft("all", async () => {
      await js(reader, `document.querySelector(${JSON.stringify(reply)}).focus()`);
      await key(reader, "Tab");
      await wait(reader, 'document.activeElement.dataset.action === "reply-all"');
      await key(reader, "Enter");
    });
    console.log(label, JSON.stringify(await measure(reader)));
  };
  const testReaderMenus = async reader => {
    await activate(reader, "#compact-reader-view-open");
    await wait(reader, '$("compact-reader-view").matches(":popover-open")');
    for (let i = 0; i < 8 && !(await js(reader, 'document.activeElement.textContent === "Find in this email"')); i++) {
      await key(reader, "ArrowDown");
    }
    await wait(reader, 'document.activeElement.textContent === "Find in this email"');
    await key(reader, "Enter");
    await wait(reader, 'document.activeElement === document.querySelector(".reader-find input")');
    await key(reader, "Escape");
    await wait(reader, '!document.querySelector(".reader-find") && document.activeElement.id === "compact-reader-view-open"');
    await activate(reader, "#compact-reader-more-open");
    await wait(reader, '$("compact-reader-more").matches(":popover-open")');
    assert.equal(await js(reader, '$("compact-reader-more").querySelector(".compact-delete [data-action=trash]") !== null'), true);
    await key(reader, "Escape");
    await wait(reader, '!$("compact-reader-more").matches(":popover-open") && document.activeElement.id === "compact-reader-more-open"');
  };
  await testReplies(win, "main-wide");
  await testReaderMenus(win);
  const detached = host.records.get(host.open({ accountId: "office", messageId: "box-0" }).id).win;
  await testReplies(detached, "detached-wide");
  await testReaderMenus(detached);
  await checkDraft("all", async () => {
    await js(win, '$("reader").querySelector(".body").focus()');
    await key(win, "a");
  });
  await js(win, 'state.suggestions = { emailId: state.email.id, pending: true }; renderReader(false)');
  await activate(win, "#compact-reader-more-open");
  await wait(win, '$("compact-reader-more").matches(":popover-open")');
  assert.equal(await js(win, '$("compact-reader-more").querySelector("[data-action=suggest]").disabled'), true);
  assert.equal(await js(win, 'document.activeElement.dataset.action !== "suggest"'), true);
  await key(win, "Escape");
  await wait(win, 'document.activeElement.id === "compact-reader-more-open"');
  assert.equal(await js(detached, '$("reader").querySelector("[data-action=close-reader]").getClientRects().length > 0'), true);

  win.setContentSize(1000, 880);
  await wait(win, "innerWidth === 1000");
  await testReplies(win, "main-narrow", true);
  detached.setContentSize(640, 700);
  await testReplies(detached, "detached-minimum");
  detached.setMinimumSize(320, 420);
  detached.setContentSize(390, 700);
  await wait(detached, "innerWidth === 390");
  await testReplies(detached, "detached-390", true);
  await screenshot(detached, "after-narrow-reader");
  await js(win, `state.email = { ...state.email, accountId: ${JSON.stringify(local.id)}, folderId: "local-folder:archive" }; renderReader(false)`);
  await wait(win, 'document.querySelector("#reader .local-reader-note")');
  assert.equal(await js(win, 'document.querySelector("#reader [data-action=reply], #reader [data-action=reply-all]")'), null);
  await js(win, 'document.getElementById("rail-shortcuts").click()');
  await wait(win, '!$("features-panel").hidden && [...$("features-catalog").querySelectorAll(".feature-card-blurb")].some(node => node.textContent.includes("Reply All sits next to Reply"))');
  assert.equal(calls.some(({ channel }) => /mail:send|mail:scheduleSend/.test(channel)), false);
  assert.deepEqual(outbound, []);
}).finally(() => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(profile, { force: true, recursive: true });
}).then(() => app.exit(0), error => { console.error(error.stack || error); app.exit(1); });
