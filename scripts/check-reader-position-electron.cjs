"use strict";

// Real main and detached Reader, preload and body-update listener.
// Mail bodies are synthetic and outbound requests are blocked.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");

const temp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-reader-position-"));
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const accounts = ["events", "residents"].map(id => ({ id, email: id + "@fixture.invalid", bodyEpoch: 0,
  platform: "imap", folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } }));
const anchor = "Collection timetable: the shuttle leaves the east entrance at nine.";
const decoy = "An invisible preview that disappears on refresh.";
const clipped = text => `<div style="height:1px;overflow:hidden"><p style="margin:36px 0 0">${text}</p></div>`;
const selfClipped = `<p style="height:1px;overflow:hidden"><br>${anchor}</p>`;
const before = Array.from({ length: 18 }, (_row, index) => `Earlier instructions for checkpoint ${index}.`);
const after = Array.from({ length: 35 }, (_row, index) => `Later instructions for checkpoint ${index}.`);
const header = { folderId: "INBOX", bodyEpoch: 0, bodyVersion: 1, bodyComplete: true, unread: false,
  date: "2026-12-02T01:00:00Z", from: "Coordinator <sender@fixture.invalid>" };
function message(accountId, id, printable, subject) {
  const paragraphs = [...before, anchor, ...after];
  return { ...header, accountId, id, subject, ...(printable ? { textBody: paragraphs.join("\n\n") }
    : { htmlBody: paragraphs.map(value => (value === anchor ? clipped(decoy) : "") + `<p>${value}</p>`).join("") }) };
}
const itinerary = message("events", "itinerary", false, "Event itinerary");
const notice = message("events", "notice", true, "Collection notice");
const alternate = message("residents", "notice", true, "Other mailbox notice");
const rows = [itinerary, notice, alternate];
const readers = new Map(rows.map(row => [`${row.accountId}:${row.id}`, row]));
const network = [];
const ok = data => ({ success: true, data });
const run = (win, code) => win.webContents.executeJavaScript(code);

async function wait(win, expression) {
  for (let i = 0; i < 250; i++) {
    if (await run(win, `Boolean(${expression})`)) return;
    await delay(25);
  }
  throw new Error("Reader condition timed out: " + expression);
}

async function offset(win, move = false) {
  return run(win, `(() => {
    const reader = document.getElementById("reader");
    const target = [...reader.querySelectorAll(".body > p")].find(node => node.textContent === ${JSON.stringify(anchor)} && !node.querySelector("br") && node.getClientRects().length);
    const top = reader.getBoundingClientRect().top + reader.clientTop;
    if (${move}) reader.scrollTop += target.getBoundingClientRect().top - top - 4;
    return { expected: 4, offset: target.getBoundingClientRect().top - top, scroll: reader.scrollTop, height: reader.clientHeight };
  })()`);
}

function edit(row, version, ambiguous = false) {
  const added = Array.from({ length: row.htmlBody ? 40 : 8 }, (_item, index) => "New background paragraph " + index + ".");
  if (row.htmlBody) {
    const prefix = '<p style="display:none">' + anchor + '</p>' + added.map(text => `<p>${text}</p>`).join("");
    const withoutPreview = row.htmlBody.replace(clipped(decoy), "");
    return { ...row, bodyVersion: version, htmlBody: prefix + clipped(anchor) + selfClipped + withoutPreview + (ambiguous ? `<p>${anchor}</p>` : "") };
  }
  return { ...row, bodyVersion: version, textBody: [...added, row.textBody, ...(ambiguous ? [anchor] : [])].join("\n\n") };
}

async function positioned(win, label) {
  const measured = await offset(win);
  assert(measured.scroll > 0 && Math.abs(measured.offset - measured.expected) < 2,
    label + ": " + JSON.stringify(measured));
  return measured;
}

async function exercise(win, row, useReload) {
  await wait(win, `state.email?.id === ${JSON.stringify(row.id)} && document.querySelector("#reader .body p")`);
  await offset(win, true);
  const initial = await positioned(win, "fixture begins mid-message");
  if (row.htmlBody) {
    const geometry = await run(win, `(() => {
      const reader = $("reader");
      const preview = [...reader.querySelectorAll(".body p")].find(node => node.textContent === ${JSON.stringify(decoy)});
      const box = preview.getBoundingClientRect(), clip = preview.parentElement.getBoundingClientRect();
      const viewport = reader.getBoundingClientRect();
      return { textTop: box.top, clipBottom: clip.bottom, viewportTop: viewport.top, viewportBottom: viewport.bottom };
    })()`);
    assert(geometry.textTop >= geometry.clipBottom && geometry.textTop >= geometry.viewportTop
      && geometry.textTop < geometry.viewportBottom, JSON.stringify(geometry));
    console.log("clipped-preview-before", JSON.stringify({ ...geometry, ...initial }));
  }
  const refreshed = edit(row, 2);
  if (useReload) {
    readers.set(`${row.accountId}:${row.id}`, refreshed);
    await run(win, '$("reader").querySelector("[data-action=retry-body]").click()');
  } else {
    win.webContents.send("mail:bodyUpdated", { email: refreshed });
  }
  await wait(win, "state.email?.bodyVersion === 2 && !pendingOpenId");
  await delay(50);
  if (row.htmlBody) {
    const clippedText = await run(win, `(() => {
      const paragraph = [...$("reader").querySelectorAll(".body > p")].find(node => node.querySelector("br")
        && node.textContent === ${JSON.stringify(anchor)});
      const range = document.createRange();
      range.selectNodeContents(paragraph.lastChild);
      const box = paragraph.getBoundingClientRect();
      const text = range.getBoundingClientRect();
      return { boxTop: box.top, clipBottom: box.top + paragraph.clientTop + paragraph.clientHeight,
        textTop: text.top, textBottom: text.bottom, overflow: getComputedStyle(paragraph).overflowY };
    })()`);
    assert(clippedText.boxTop < clippedText.clipBottom && clippedText.textTop >= clippedText.clipBottom
      && clippedText.textBottom > clippedText.textTop && clippedText.overflow === "hidden", JSON.stringify(clippedText));
    console.log("self-clipped-range", JSON.stringify({ ...clippedText, ...await offset(win) }));
  }
  const restored = await positioned(win, useReload ? "explicit reload holds the anchor offset" : "bodyUpdated holds the anchor offset");
  if (row.htmlBody) {
    assert(restored.scroll - initial.scroll > initial.height, "the target was outside the old Reader viewport");
    console.log("clipped-duplicate-after", JSON.stringify(restored));
  }
  const ambiguous = edit(row, 3, true);
  win.webContents.send("mail:bodyUpdated", { email: ambiguous });
  await wait(win, "state.email?.bodyVersion === 3");
  await delay(50);
  assert.equal(await run(win, '$("reader").scrollTop'), 0);
  assert.match(await run(win, '$("reader").querySelector(".reader-position-status").textContent'), /Showing the start/);
}

app.whenReady().then(async () => {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] },
    (request, reply) => { network.push(request.url); reply({ cancel: true }); });
  const readersHost = createReaderHost({ htmlFile: html, preloadFile: preload, mode: "bundled" });
  readersHost.register();
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (_event, params) => {
      if (channel === "morrow:configGetOnboarding") return { status: "existing" };
      if (channel === "app:getVersion" || channel === "morrow:configGetChangelogSeen") return "1.0.0";
      if (channel === "morrow:configGetMailView") return { layout: "right" };
      if (channel === "mail:listAccounts") return ok(accounts);
      if (channel === "mail:openEmail") return ok({ email: readers.get(`${params.accountId || "events"}:${params.emailId}`) });
      if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") {
        const emails = rows.filter(row => !params?.accountId || row.accountId === params.accountId);
        return ok({ emails, total: emails.length, initialSyncDone: true });
      }
      if (channel === "mail:listSnoozed") return ok({ records: [] });
      return ok([]);
    });
  }
  const main = new BrowserWindow({ show: false, width: 1080, height: 800, webPreferences: { preload,
    sandbox: true, contextIsolation: true, backgroundThrottling: false } });
  await main.loadFile(html);
  await wait(main, "notificationShellReady");
  await run(main, 'showMail(); selectFolder("events", "INBOX")');
  await run(main, 'openMessage("itinerary", true)');
  await exercise(main, itinerary, false);
  await offset(main, true);
  await run(main, 'openMessage("notice", false)');
  assert.equal(await run(main, '$("reader").scrollTop'), 0);
  assert.equal(await run(main, '!!$("reader").querySelector(".reader-position-status")'), false);
  await offset(main, true);
  await run(main, 'selectFolder("residents", "INBOX")');
  await run(main, 'openMessage("notice", false)');
  assert.equal(await run(main, "state.email.accountId"), alternate.accountId);
  assert.equal(await run(main, '$("reader").scrollTop'), 0);
  assert.equal(await run(main, '!!$("reader").querySelector(".reader-position-status")'), false);
  main.webContents.send("mail:bodyUpdated", { email: edit(notice, 4) });
  await delay(50);
  assert.equal(await run(main, "state.email.bodyVersion"), 1);
  assert.equal(await run(main, '$("reader").scrollTop'), 0);

  const detached = readersHost.records.get(readersHost.open({ accountId: "events", messageId: "notice" }).id).win;
  await exercise(detached, notice, true);
  const independent = readersHost.records.get(readersHost.open({ accountId: "residents", messageId: "notice" }).id).win;
  await wait(independent, 'state.email?.accountId === "residents"');
  independent.webContents.send("mail:bodyUpdated", { email: edit(notice, 5) });
  await delay(50);
  assert.equal(await run(independent, "state.email.bodyVersion"), 1);
  assert.equal(await run(independent, '$("reader").scrollTop'), 0);
  assert.deepEqual(network, []);
  console.log("reader-position-electron-ok: main HTML update, detached plain reload, unique offset, ambiguous fallback, different message/account and zero network");
}).finally(() => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  fs.rmSync(temp, { recursive: true, force: true });
}).then(() => app.exit(0), failure => { console.error(failure); app.exit(1); });
