"use strict";

// Run with Electron and a matching better-sqlite3 binding. The native picker
// and snapshot volume capacities are injected; all import and storage is real.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { app, BrowserWindow, dialog, ipcMain, session } = require("electron");

const root = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-import-electron-"));
process.env.MORROW_MAIL_DIR = root;
process.env.MORROW_MAIL_SECRETS = "memory";
app.setPath("userData", path.join(root, "profile"));
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});
const engine = require("../host/mail/engine");
const local = require("../host/mail/local-folders");

const sourceDir = path.join(root, "exports");
fs.mkdirSync(sourceDir);
const file = (name, bytes) => {
  const target = path.join(sourceDir, name);
  fs.writeFileSync(target, bytes);
  return target;
};
const mime = subject => Buffer.from([
  "From: Synthetic <sender@fixture.invalid>", "To: archive@fixture.invalid",
  `Subject: ${subject}`, "Message-ID: <shared@fixture.invalid>", "MIME-Version: 1.0",
  'Content-Type: multipart/mixed; boundary="fixture"', "",
  "--fixture", "Content-Type: text/html", "", '<p>Offline original<img src="cid:badge"></p>',
  "--fixture", 'Content-Type: image/png; name="badge.png"', "Content-ID: <badge>",
  "Content-Disposition: inline", "Content-Transfer-Encoding: base64", "", "iVBORw0KGgo=",
  "--fixture", 'Content-Type: application/octet-stream; name="diagnostic.bin"',
  "Content-Disposition: attachment", "Content-Transfer-Encoding: base64", "", "AP8qDQo=",
  "--fixture--", "",
].join("\r\n"));
const originals = [mime("Volunteer confirmation"), mime("Delivery failure diagnostics")];
const emlFiles = [file("確認郵件.eml", originals[0]), file("bounce.EML", originals[1])];
const malformed = file("invalid.eml", "This does not have headers");
const oversized = file("oversized.eml", "");
fs.truncateSync(oversized, 32 * 1024 ** 2 + 1);
const spare = file("unselected.eml", mime("Never selected"));
const cancellable = [file("commit.eml", mime("First checkpoint")), file("wait.eml", mime("Second checkpoint"))];
const mboxes = originals.map((raw, index) => file("mailbox-" + index, Buffer.concat([
  Buffer.from("From - Thu Nov  5 10:00:00 2026\n"), raw,
])));
const chosen = { files: [] };
let available = 0n, statCalls = 0, exportFile, latch, readingSecond = false;
const nativeStatfs = fs.statfsSync;
fs.statfsSync = function (target, options) {
  if (target === root || target === path.join(root, "mbox-imports")) {
    statCalls++;
    if (available === null) throw new Error("Fixture capacity unavailable");
    return { bavail: available, bsize: 1n };
  }
  return nativeStatfs(target, options);
};
const nativeOpen = fs.promises.open;
fs.promises.open = async function (target, ...args) {
  if (target === cancellable[1] && latch) {
    readingSecond = true;
    await latch.promise;
  }
  assert.notEqual(target, spare, "unselected files are not opened");
  return nativeOpen(target, ...args);
};
dialog.showOpenDialog = async (_win, options) => {
  assert(options.properties.includes("multiSelections"));
  assert(!options.properties.includes("openDirectory"));
  assert.equal(options.filters[0].extensions[0], chosen.files[0]?.toLowerCase().endsWith(".eml") ? "eml" : "*");
  return { canceled: false, filePaths: chosen.files };
};
dialog.showSaveDialog = async () => ({ canceled: false, filePath: exportFile });

async function until(assertion) {
  for (let i = 0; i < 250; i++) {
    if (await assertion()) return;
    await delay(25);
  }
  throw new Error("Electron condition did not complete: " + assertion);
}

app.whenReady().then(async () => {
  const network = [], calls = [];
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] },
    (request, reply) => { network.push(request.url); reply({ cancel: true }); });
  await engine.init();
  const store = local.createLocalStore(path.join(root, "local-folders.sqlite"));
  const intake = store.manageFolder({ action: "create", name: "Event and diagnostics" }).id;
  const interrupted = store.manageFolder({ action: "create", name: "Checkpoint" }).id;
  const mboxFolder = store.manageFolder({ action: "create", name: "MBOX fixture" }).id;
  const preload = path.resolve(__dirname, "../renderer/preload.js");
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) ipcMain.handle(channel, (event, params) => {
    calls.push(channel);
    if (channel === "morrow:configGetOnboarding") return { status: "existing" };
    if (channel === "app:getVersion" || channel === "morrow:configGetChangelogSeen") return "1.0.0";
    if (channel === "morrow:configGetMailView") return { layout: "right" };
    if (/^mail:(mbox|emlPick|localFolders|listFromCache|listWindowRead|openEmail|exportLocalMessage|fetchAttachmentBytes)/.test(channel)) {
      return engine.answer(channel, [params], event);
    }
    return { success: true, data: [] };
  });
  const win = new BrowserWindow({ show: false, width: 1120, height: 850,
    webPreferences: { preload, sandbox: true, contextIsolation: true, backgroundThrottling: false } });
  const run = code => win.webContents.executeJavaScript(code);
  const wait = async expression => {
    try { await until(() => run(`Boolean(${expression})`)); }
    catch (failure) { throw new Error("Electron condition did not complete: " + expression, { cause: failure }); }
  };
  const pick = async files => {
    chosen.files = files;
    const prior = await run("mboxReview.job?.id || ''");
    await run('$("mbox-pick").click()');
    await wait(`mboxReview.job?.id && mboxReview.job.id !== ${JSON.stringify(prior)}`);
  };
  const open = async kind => {
    await run(`{ const trigger = document.querySelector(".local-${kind}-open"); trigger.focus(); trigger.click(); }`);
    await wait('$("mbox-import").open');
  };
  const close = async () => {
    await run('$("mbox-close").click()');
    await wait('!$("mbox-import").open');
  };
  const start = async folder => {
    await run(`$("mbox-folder").value = ${JSON.stringify(folder)}; $("mbox-start").click()`);
  };
  const done = () => wait('["completed", "completed_with_errors", "cancelled", "failed"].includes(mboxReview.job?.status) && !mboxReview.job.running');
  try {
    await win.loadFile(path.resolve(__dirname, "../renderer/index.html"));
    await wait('document.querySelector(".local-eml-open")');
    await open("eml");
    assert.match(await run('$("mbox-title").textContent'), /Import EML/);
    assert.equal(await run('$("mbox-format").hidden'), true);
    await pick([...emlFiles, malformed, oversized]);
    assert.match(await run('$("mbox-files").textContent'), /確認郵件\.eml.*bounce\.EML/);
    assert.equal(store.list({ folderId: intake }).total, 0);
    const jobId = await run("mboxReview.job.id");
    const emlStarted = performance.now();
    await start(intake);
    await until(async () => {
      const { data } = await run(`morrow.invoke("mail:mboxStatus", ${JSON.stringify({ jobId })})`);
      return data?.status === "completed_with_errors" && !data.running;
    });
    console.log(`eml-import-first-batch-ms: ${(performance.now() - emlStarted).toFixed(1)}`);
    await done();
    assert.match(await run('$("mbox-status").textContent'), /2 imported · 0 duplicates skipped · 2 failed/);
    assert.match(await run('$("mbox-errors").textContent'), /invalid\.eml: Invalid.*oversized\.eml: EML exceeds/);
    for (const [index, subject] of ["Volunteer confirmation", "Delivery failure diagnostics"].entries()) {
      const row = store.list({ folderId: intake }).emails.find(item => item.subject === subject);
      const opened = (await run(`morrow.invoke("mail:openEmail", ${JSON.stringify({ emailId: row.id, accountId: local.ACCOUNT_ID })})`)).data.email;
      assert.equal(opened.messageId, "<shared@fixture.invalid>");
      assert.match(opened.htmlBody, /Offline original/);
      assert.deepEqual(opened.attachments.map(part => [part.filename, part.isInlineFromApi]), [["badge.png", true], ["diagnostic.bin", false]]);
      exportFile = path.join(root, "exported.eml");
      if (index === 1) {
        assert((await run(`morrow.invoke("mail:exportLocalMessage", ${JSON.stringify({ emailId: row.id, accountId: local.ACCOUNT_ID })})`)).success);
        assert.deepEqual(fs.readFileSync(exportFile), originals[index]);
      }
      const attachmentId = opened.attachments[1].id;
      const downloaded = await run(`morrow.invoke("mail:fetchAttachmentBytes", ${JSON.stringify({
        emailId: row.id, accountId: local.ACCOUNT_ID, attachmentId, requestId: "fixture-original" })})`);
      assert.deepEqual(Buffer.from(downloaded.data), Buffer.from([0, 255, 42, 13, 10]));
      assert.deepEqual(store.raw(row.id), originals[index]);
      assert.deepEqual(fs.readFileSync(emlFiles[index]), originals[index]);
    }
    await pick(emlFiles);
    await start(intake);
    await done();
    assert.match(await run('$("mbox-status").textContent'), /0 imported · 2 duplicates skipped/);
    const empty = Buffer.from("From: sender@fixture.invalid\r\nTo: archive@fixture.invalid\r\nSubject: Empty body original\r\nX-Fixture: folded\r\n\tvalue\r\n");
    const emptyPath = file("header-only.eml", empty);
    const damaged = file("damaged-header-only.eml", "From: sender@fixture.invalid\r\nBroken header\r\n");
    const truncated = file("truncated-multipart.eml", mime("Truncated").subarray(0, -Buffer.byteLength("--fixture--\r\n")));
    const emptyMultipart = file("header-only-multipart.eml",
      'From: sender@fixture.invalid\r\nContent-Type: multipart/mixed; boundary="fixture"\r\n');
    await pick([emptyPath, damaged, truncated, emptyMultipart]);
    await start(intake);
    await done();
    assert.match(await run('$("mbox-status").textContent'), /1 imported · 0 duplicates skipped · 3 failed/,
      "a complete CRLF-terminated header-only EML should import; damaged headers and truncated multipart should fail");
    const emptyErrors = await run('$("mbox-errors").textContent');
    assert.match(emptyErrors, /damaged-header-only\.eml: Invalid/);
    assert.match(emptyErrors, /truncated-multipart\.eml: MIME could not be safely parsed/);
    assert.match(emptyErrors, /header-only-multipart\.eml: MIME could not be safely parsed/);
    const emptyRow = store.list({ folderId: intake }).emails.find(item => item.subject === "Empty body original");
    assert(emptyRow);
    await engine.stopLocalImports();
    engine.closeLocalArchiveForTest();
    const emptyParams = JSON.stringify({ emailId: emptyRow.id, accountId: local.ACCOUNT_ID });
    const reopened = (await run(`morrow.invoke("mail:openEmail", ${emptyParams})`)).data.email;
    assert.equal(reopened.subject, "Empty body original");
    assert.equal(reopened.textBody, "");
    assert.deepEqual(reopened.attachments, []);
    exportFile = path.join(root, "header-only-export.eml");
    assert((await run(`morrow.invoke("mail:exportLocalMessage", ${emptyParams})`)).success);
    assert.deepEqual(fs.readFileSync(exportFile), empty);
    assert.deepEqual(fs.readFileSync(emptyPath), empty);

    let release;
    await pick(cancellable);
    latch = { promise: new Promise(resolve => { release = resolve; }), release };
    await start(interrupted);
    await until(() => readingSecond);
    assert.equal(store.list({ folderId: interrupted }).total, 1);
    await wait('$("mbox-close").textContent === "Stop import"');
    await run('$("mbox-close").click()');
    await until(() => calls.includes("mail:mboxCancel"));
    release();
    await done();
    assert.match(await run('$("mbox-status").textContent'), /^cancelled\. 1 imported/);
    assert.equal(store.list({ folderId: interrupted }).total, 1);
    await close();
    await wait('!mboxReview && document.activeElement?.classList.contains("local-eml-open")');
    assert.equal(fs.existsSync(path.join(root, "mbox-imports")), false);

    await open("mbox");
    available = 0n;
    await pick(mboxes);
    assert.match(await run('$("mbox-space").textContent'), /not enough space/);
    assert.equal(await run('$("mbox-start").disabled'), true);
    assert.equal(fs.existsSync(path.join(root, "mbox-imports")), false);
    const both = await run("mboxReview.job.space.required");
    available = null;
    await pick([mboxes[0]]);
    assert.match(await run('$("mbox-space").textContent'), /unknown.*database can grow further/);
    assert.equal(await run('$("mbox-start").disabled'), false);
    const one = await run("mboxReview.job.space.required");
    assert.equal(one, fs.statSync(mboxes[0]).size);
    assert.equal(both, one + fs.statSync(mboxes[1]).size);
    available = BigInt(both);
    await pick(mboxes);
    assert.match(await run('$("mbox-space").textContent'), /Available disk space: /);
    assert.equal(await run('$("mbox-start").disabled'), false);
    available = 0n;
    const atReview = statCalls;
    await start(mboxFolder);
    await done();
    assert(statCalls > atReview, "host checked the volume again before any private copy");
    assert.match(await run('$("mbox-status").textContent'), /Not enough free space/);
    assert.equal(fs.existsSync(path.join(root, "mbox-imports")), false);
    assert.equal(store.list({ folderId: mboxFolder }).total, 0);
    available = BigInt(both);
    await pick(mboxes);
    await start(mboxFolder);
    await done();
    assert.match(await run('$("mbox-status").textContent'), /2 imported/);
    assert.equal(store.list({ folderId: mboxFolder }).total, 2);
    assert.deepEqual(network, []);
    assert(!calls.some(channel => /:send|^ai:|^emailBrain:|^mail:sync|^mail:connect/.test(channel)));
    console.log("local-import-electron-ok: two EML use cases, exact export/MIME, header-only reopen and byte export, duplicate/cancellation/invalid/oversize, three capacities, recheck before copies, zero network");
  } finally {
    latch?.release();
    await engine.stopLocalImports();
    engine.closeLocalArchiveForTest();
    await require("../host/mail/db").close();
    store.close();
    win.destroy();
  }
}).finally(() => {
  fs.statfsSync = nativeStatfs;
  fs.promises.open = nativeOpen;
  fs.rmSync(root, { recursive: true, force: true });
}).then(() => app.exit(0), failure => { console.error(failure); app.exit(1); });
