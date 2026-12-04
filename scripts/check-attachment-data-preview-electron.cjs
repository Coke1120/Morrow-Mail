"use strict";

// Real sandboxed renderer, preload, attachment handler, local SQLite and parser worker.
const assert = require("node:assert/strict");
const { randomUUID } = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const runElectron = require("./run-electron-mail-smoke.cjs");
const prefix = "morrow-attachment-data-";
if (!process.versions.electron) {
  runElectron(__filename, prefix);
  return;
}
const { setTimeout: delay } = require("node:timers/promises");
const { app, BrowserWindow, ipcMain, session } = require("electron");
const { createReaderHost, CHANNELS } = require("../host/reader-window");
const { crc32, zipFiles } = require("../host/mail/zip-bytes");
const fixture = require("./mail-performance-fixture");
const testHelper = process.env.MORROW_ZIP_PREVIEW_TEST_HELPER;
const directoryHelper = process.env.MORROW_ZIP_DIRECTORY_TEST_HELPER;
const checksumRuns = [];
const directoryRuns = [];
let overrideChecksumReply;
let overrideDirectoryReply, holdDirectoryInput;
if (testHelper || directoryHelper) {
  const childProcess = require("node:child_process");
  const execFile = childProcess.execFile;
  childProcess.execFile = (...parameters) => {
    const [file, args, options, callback] = parameters;
    if (options?.encoding !== "buffer" || typeof callback !== "function") return execFile(...parameters);
    const directory = directoryHelper && file === process.env.MORROW_RUST_ZIP_DIRECTORY && options.env;
    if (!directory && !(testHelper && [testHelper, process.env.MORROW_RUST_ZIP_CRC32].includes(file))) {
      return execFile(...parameters);
    }
    const run = { file };
    (directory ? directoryRuns : checksumRuns).push(run);
    const child = execFile(file, args, options, (error, stdout, stderr) => {
      Object.assign(run, { error: error?.code ?? null, bytes: stdout.length, pid: child.pid });
      if (directory) run.stdout = stdout;
      callback(error, (directory ? overrideDirectoryReply : overrideChecksumReply) ?? stdout, stderr);
    });
    if (directory) {
      child.once("exit", (code, signal) => Object.assign(run, { code, signal }));
      run.pid = child.pid;
      if (holdDirectoryInput) {
        // Keep the real helper waiting for stdin while the renderer cancels.
        const { Writable } = require("node:stream");
        const stdin = child.stdin;
        child.once("exit", () => stdin.destroy());
        child.stdin = new Writable({ write(_chunk, _encoding, next) { next(); } });
      }
    }
    return child;
  };
}

const root = runElectron.fixturePath(prefix);
Object.assign(process.env, { MORROW_MAIL_DIR: root, MORROW_USER_DATA: root, MORROW_AI_CONFIG_DIR: root, MORROW_MAIL_SECRETS: "memory" });
app.setPath("userData", root);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});
const engine = require("../host/mail/engine");
const db = require("../host/mail/db");
const parser = require("../host/mail/attachment-data-preview");
const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const accountId = fixture.account.id;
const previewChannel = "mail:previewAttachmentData";
const ok = data => ({ success: true, data });
const panel = '$("attachment-preview-data")';
const status = '$("attachment-preview-status")';
const dialog = '$("attachment-preview")';

// Use the production ZIP writer for compression/CRC fields, then substitute
// fixture-specific path names and offsets to exercise nested/duplicate entries.
function archive(entries, encrypted = false) {
  const local = [], directory = [];
  let offset = 0;
  for (const [name, content, extra = Buffer.alloc(0)] of entries) {
    const original = zipFiles([{ name: "x", data: Buffer.from(content) }]);
    const end = original.length - 22;
    const centralAt = original.readUInt32LE(end + 16);
    const entry = Buffer.from(original.subarray(centralAt, centralAt + 46));
    const header = Buffer.from(original.subarray(0, 30));
    const bytes = Buffer.from(name);
    header.writeUInt16LE(bytes.length, 26);
    header.writeUInt16LE(extra.length, 28);
    entry.writeUInt16LE(bytes.length, 28);
    entry.writeUInt16LE(extra.length, 30);
    entry.writeUInt32LE(offset, 42);
    if (extra.length) {
      header.writeUInt16LE(header.readUInt16LE(6) & ~0x800, 6);
      entry.writeUInt16LE(entry.readUInt16LE(8) & ~0x800, 8);
    }
    if (encrypted) entry.writeUInt16LE(entry.readUInt16LE(8) | 1, 8);
    const part = Buffer.concat([header, bytes, extra, original.subarray(31, centralAt)]);
    offset += part.length;
    local.push(part);
    directory.push(Buffer.concat([entry, bytes, extra]));
  }
  const central = Buffer.concat(directory);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(central.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...local, central, end]);
}

function unicodePath(name, crc, version = 1) {
  const value = Buffer.from(name);
  const header = Buffer.alloc(9);
  header.writeUInt16LE(0x7075, 0);
  header.writeUInt16LE(5 + value.length, 2);
  header[4] = version;
  header.writeUInt32LE(crc, 5);
  return Buffer.concat([header, value]);
}

// Fixed CRCs computed independently from the original filename bytes.
const unicodeArchive = archive([
  ["contacts/contacts.csv", "data", unicodePath("contacts/聯絡表.csv", 0x9c2478f1)],
  [Buffer.from("contacts/caf\x82.csv", "latin1"), "data", unicodePath("contacts/咖啡.csv", 0x51f7250d)],
  ["contacts/crc.csv", "data", unicodePath("contacts/wrong.csv", 0x2ebae6d5)],
  ["contacts/version.csv", "data", unicodePath("contacts/wrong.csv", 0xbf5646a5, 2)],
  ["contacts/utf8.csv", "data", unicodePath([0xff], 0x84b2be7d)],
  ["contacts/truncated.csv", "data", unicodePath("contacts/wrong.csv", 0xe4ea9a08).subarray(0, -1)],
]);
const expectedPaths = ["contacts/聯絡表.csv", "contacts/咖啡.csv", "contacts/crc.csv", "contacts/version.csv",
  "contacts/utf8.csv", "contacts/truncated.csv"];
const contacts = ["unicode", "contacts.zip", "application/zip", unicodeArchive];
const nearLimit = (testHelper || directoryHelper) && archive(Array.from({ length: 250 }, (_, i) => {
  const name = `photos/${i}-${"x".repeat(4096)}.jpg`;
  return [name, "x", unicodePath(`photos/相片-${i}.jpg`, crc32(Buffer.from(name)))];
}));
const legacyZipName = Buffer.from(Array.from({ length: 255 }, (_, i) => i + 1));

const photo = [["finals/a.jpg", "one"], ["finals/b.jpg", "two!"], ["finals/c.jpg", "three"],
  ["review/a.jpg", "draft"], ["聯絡表.jpg", "contact sheet"]];
const tender = [["Drawings/", ""], ["Drawings/Rev B.pdf", "revision"], ["Signed/Schedule.pdf", "signed"],
  ["Other/Schedule.pdf", "draft"], ["../<escape>.txt", "inert"]];
const registrations = '\uFEFFName,Contact,Notes\r\n"Chan, Kei",,"午飯\n後到"\r\nLau,,"He said ""yes"""\r\nNg,team@example.test,=SUM(1+2)\r\n';
const stock = "Code\tCount\tNotes\n00072\t6\t=1+1\n00027\t3\t<img src=https://fixture.invalid/test>\n";
const files = [
  ["registration", "registration.csv", "text/csv", Buffer.from(registrations)],
  ["stock", "supplier.TSV", "application/octet-stream", Buffer.from(stock)],
  ["photos", "portfolio.zip", "application/zip", archive(photo)],
  ["tender", "tender.zip", "application/x-zip-compressed", archive(tender)],
  ["long", "large.csv", "text/csv", Buffer.from(Array.from({ length: 137 }, (_, index) => index + ",data").join("\n"))],
  ["malformed-csv", "malformed.csv", "text/csv", Buffer.from('a,b\n"unfinished')],
  ["encoding", "legacy.tsv", "text/tab-separated-values", Buffer.from([0xff, 0xfe, 0x41, 0])],
  ["encrypted", "encrypted.zip", "application/zip", archive(tender, true)],
  ["malformed-zip", "broken.zip", "application/zip", archive(photo).subarray(0, -1)],
  ["entry-cap", "many.zip", "application/zip", archive(Array.from({ length: 251 }, (_, i) => [i + ".txt", "x"]))],
  ["byte-cap", "over.csv", "text/csv", Buffer.alloc(1024 * 1024 + 1, 97)],
  ["ordinary", "ordinary.txt", "text/plain", Buffer.from("plain text")],
  contacts,
  ...(nearLimit ? [["zip-near-limit", "near-limit.zip", "application/zip", nearLimit]] : []),
  ...(directoryHelper ? [
    ["legacy-zip", "legacy.zip", "application/zip", archive([[legacyZipName, "x", Buffer.alloc(4)]])],
    ["nul-zip", "nul.zip", "application/zip", archive([[Buffer.from([0]), "x", Buffer.alloc(4)]])],
  ] : []),
];
const part = ([id, filename, mimeType, bytes]) => ({ id, filename, mimeType, size: bytes.length, storageUrl: "local:" + id });
const messages = [
  fixture.message(1, { subject: "Venue registration and photographer delivery", attachments: files.filter(file => file[0] !== "stock" && file[0] !== "tender").map(part) }),
  fixture.message(2, { subject: "Supplier reorder and signed tender", attachments: [part(files[1]), part(files[3]), part(contacts)] }),
];
const account = { id: accountId, email: fixture.account.email, platform: "imap", bodyEpoch: 0,
  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
const mail = row => ({ ...row, accountId, folderId: "INBOX", unread: false, bodyEpoch: 0 });
const run = (win, code) => win.webContents.executeJavaScript(code);
async function wait(win, expression) {
  for (let i = 0; i < 180; i++) {
    if (await run(win, `Boolean(${expression})`)) return;
    await delay(25);
  }
  throw new Error("Timed out: " + expression + " // " + await run(win, status + ".textContent"));
}
const activate = (win, label) => run(win, `document.querySelector(${JSON.stringify('.attachment-actions button[aria-label="' + label + '"]')}).click()`);
const expand = win => run(win, 'document.querySelector(".attachment-toggle[aria-expanded=false]")?.click()');
async function view(win, name) {
  await activate(win, "Preview " + name);
  await wait(win, `!${panel}.hidden`);
  return run(win, `[...${panel}.querySelectorAll("tbody tr")].map(row => [...row.cells].map(cell => cell.textContent))`);
}
async function close(win) {
  await run(win, '$("attachment-preview-close").click()');
  await wait(win, `!${dialog}.open && !${panel}.childNodes.length`);
}

async function checkZipDirectoryHelper(win) {
  const setting = "MORROW_RUST_ZIP_DIRECTORY";
  const previous = process.env[setting];
  const invoke = (channel, params) => run(win, `window.morrow.invoke(${JSON.stringify(channel)}, ${JSON.stringify(params)})`);
  const request = (attachmentId, requestId = randomUUID()) =>
    invoke(previewChannel, { emailId: messages[0].id, accountId, attachmentId, requestId });
  try {
    delete process.env[setting];
    const ids = ["unicode", "zip-near-limit", "photos", "legacy-zip", "nul-zip", "malformed-zip", "encrypted", "entry-cap"];
    const expected = [];
    for (const id of ids) expected.push(await request(id));
    assert.deepEqual(expected[3], ok({ type: "zip", entries: [
      { name: require("iconv-lite").decode(legacyZipName, "cp437"), bytes: 1 },
    ] }));
    assert.deepEqual(expected.slice(4).map(reply => reply.error.code), Array(4).fill("invalid-data-preview"));

    process.env[setting] = directoryHelper;
    for (const [i, id] of ids.entries()) {
      const before = directoryRuns.length;
      assert.deepEqual(await request(id), expected[i], id);
      assert.equal(directoryRuns.length - before, 1, id);
      const child = directoryRuns.at(-1);
      assert.deepEqual([child.error, child.code, child.signal], [null, 0, null], id);
      assert.deepEqual(JSON.parse(child.stdout), expected[i].data ?? { error: expected[i].error.message }, id);
    }
    const before = directoryRuns.length;
    assert.deepEqual(await view(win, "contacts.zip"), expectedPaths.map(name => [name, "4"]));
    await close(win);
    assert.equal(directoryRuns.length - before, 1);

    // A known error reply must reach IPC even when the JavaScript fallback would succeed.
    overrideDirectoryReply = Buffer.from(JSON.stringify({ error: expected[5].error.message }));
    assert.deepEqual(await request("unicode"), expected[5]);
    overrideDirectoryReply = undefined;
    process.env[setting] = path.join(root, "missing-zip-directory");
    assert.deepEqual(await request("unicode"), expected[0]);
    assert.equal(directoryRuns.at(-1).error, "ENOENT");
    process.env[setting] = directoryHelper;
    const sample = { type: "zip", entries: [{ name: "helper-result.txt", bytes: 4 }] };
    overrideDirectoryReply = Buffer.from(JSON.stringify(sample));
    assert.deepEqual(await request("unicode"), ok(sample));
    overrideDirectoryReply = Buffer.from('{"error":"unexpected error"}');
    assert.deepEqual(await request("unicode"), expected[0]);
    overrideDirectoryReply = Buffer.from('{"type":"zip","entries":[{"name":"x","bytes":-1}]}');
    assert.deepEqual(await request("unicode"), expected[0]);
    overrideDirectoryReply = undefined;

    holdDirectoryInput = true;
    assert.deepEqual(await request("unicode"), expected[0]);
    assert.equal(directoryRuns.at(-1).signal, "SIGKILL");
    const requestId = randomUUID();
    const start = directoryRuns.length;
    const pending = request("unicode", requestId);
    for (let i = 0; i < 200 && directoryRuns.length === start; i++) await delay(1);
    assert.equal(directoryRuns.length, start + 1);
    const child = directoryRuns.at(-1);
    await invoke("mail:cancelAttachmentRequest", { requestId });
    assert.deepEqual(await pending, { success: false, error: {
      code: "cancelled", message: "cancelled", status: 0, retryable: false,
    } });
    assert.equal(child.signal, "SIGKILL");
    assert.throws(() => process.kill(child.pid, 0), { code: "ESRCH" });
    assert.deepEqual(Buffer.from(db.readBlob("unicode").data), unicodeArchive);
    console.log("zip-directory-helper-ok: real exits, exact replies, CP437 parity, fallback and cancelled child reaped");
  } finally {
    overrideDirectoryReply = undefined;
    holdDirectoryInput = false;
    if (previous) process.env[setting] = previous;
    else delete process.env[setting];
  }
}

async function checkZipHelper(win) {
  const setting = "MORROW_RUST_ZIP_CRC32";
  const previous = process.env[setting];
  const quote = value => "'" + value.replaceAll("'", "'\\''") + "'";
  const helper = (name, commands) => {
    const file = path.join(root, name);
    fs.writeFileSync(file, "#!/bin/sh\n" + commands + "\n", { mode: 0o700 });
    return file;
  };
  const invoke = (channel, params) => run(win, `window.morrow.invoke(${JSON.stringify(channel)}, ${JSON.stringify(params)})`);
  const request = (attachmentId, requestId = randomUUID()) =>
    invoke(previewChannel, { emailId: messages[0].id, accountId, attachmentId, requestId });
  const select = executable => {
    if (executable) process.env[setting] = executable;
    else delete process.env[setting];
  };
  const ids = ["unicode", "zip-near-limit", "photos", "malformed-zip", "encrypted", "entry-cap", "byte-cap"];
  const pidFile = path.join(root, "zip-preview-child.pid");
  const readPid = () => Number(fs.readFileSync(pidFile, "utf8"));
  const reaped = pid => assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
  const late = helper("late-crc", `printf '%s' "$$" > ${quote(pidFile)}\nexec /bin/sleep 10`);
  try {
    select();
    const expected = [];
    for (const id of ids) expected.push(await request(id));
    assert.deepEqual(expected[0], ok({ type: "zip", entries: expectedPaths.map(name => ({ name, bytes: 4 })) }));
    assert.deepEqual(expected[1], ok({ type: "zip", entries: Array.from({ length: 250 }, (_, i) =>
      ({ name: `photos/相片-${i}.jpg`, bytes: 1 })) }));
    assert.deepEqual(expected.slice(3).map(reply => reply.error.code),
      ["invalid-data-preview", "invalid-data-preview", "invalid-data-preview", "too-large"]);
    for (const [index, executable] of [testHelper, path.join(root, "missing-crc"), testHelper, late].entries()) {
      select(executable);
      overrideChecksumReply = index === 2 ? Buffer.alloc(1) : undefined;
      for (const [i, id] of ids.entries()) {
        const before = checksumRuns.length;
        const reply = await request(id);
        assert.deepEqual(reply, expected[i], `mode ${index}, ${id}: ${JSON.stringify(checksumRuns.slice(before))}`);
        assert.equal(checksumRuns.length - before, i < 2 ? 1 : 0, id);
        if (i < 2) {
          const child = checksumRuns.at(-1);
          if (index === 0) assert.deepEqual([child.error, child.bytes], [null, i === 0 ? 16 : 1000], id);
          if (index === 1) assert.equal(child.error, "ENOENT");
          if (executable === late) reaped(child.pid);
        }
      }
    }
    select(testHelper);
    overrideChecksumReply = Buffer.alloc(16);
    const changed = await request("unicode");
    assert.deepEqual(changed.data.entries.map(entry => entry.name),
      ["contacts/contacts.csv", "contacts/café.csv", ...expectedPaths.slice(2)]);

    overrideChecksumReply = undefined;
    const requestId = randomUUID();
    fs.unlinkSync(pidFile);
    select(late);
    const pending = request("unicode", requestId);
    for (let i = 0; i < 200 && !fs.existsSync(pidFile); i++) await delay(1);
    const pid = readPid();
    await invoke("mail:cancelAttachmentRequest", { requestId });
    assert.deepEqual(await pending, { success: false, error: {
      code: "cancelled", message: "cancelled", status: 0, retryable: false,
    } });
    reaped(pid);
    select(testHelper);
    assert.deepEqual(await request("unicode"), expected[0]);

    const measured = Number(process.env.MORROW_ZIP_PREVIEW_BENCH_RUNS || 0);
    if (measured) {
      const timings = { js: {}, rust: {} };
      for (const [i, id] of ids.slice(0, 2).entries()) {
        const samples = { js: [], rust: [] };
        for (let run = -3; run < measured; run++) {
          for (const mode of (run % 2 ? ["rust", "js"] : ["js", "rust"])) {
            select(mode === "rust" ? testHelper : undefined);
            const before = checksumRuns.length;
            const start = performance.now();
            const reply = await request(id);
            if (run >= 0) samples[mode].push(performance.now() - start);
            assert.deepEqual(reply, expected[i]);
            assert.equal(checksumRuns.length - before, mode === "rust" ? 1 : 0, id);
            if (mode === "rust") assert.equal(checksumRuns.at(-1).error, null, id);
          }
        }
        for (const mode of Object.keys(samples)) timings[mode][id] = samples[mode];
      }
      console.log(JSON.stringify({ zipPreviewMs: timings }));
    }
    for (const [id, bytes] of [[contacts[0], unicodeArchive], ["zip-near-limit", nearLimit]]) {
      assert.deepEqual(Buffer.from(db.readBlob(id).data), bytes);
    }
    console.log("zip-preview-helper-ok: real CRC output, exact replies, absent/short/late fallback and cancelled child reaped");
  } finally {
    overrideChecksumReply = undefined;
    select(previous);
  }
}

app.whenReady().then(async () => {
  const outbound = [], writes = [], previews = [], cancellations = [];
  const deny = () => { outbound.push("provider"); throw new Error("Unexpected provider request"); };
  global.fetch = deny;
  require("../host/mail/remote").withClient = deny;
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  await engine.init();
  db.insertAccount(fixture.account);
  db.replaceFolders(accountId, fixture.folders);
  for (const [id, filename, mime, bytes] of files) db.saveBlob(id, filename, mime, bytes);
  db.applyFolderSync(accountId, "INBOX", fixture.report(messages));
  const readers = createReaderHost({ htmlFile: html, preloadFile: preload, mode: "bundled" });
  readers.register();

  let holdRegistration = false, releaseRegistration, pendingSignal, cancelledPreview;
  const parse = parser.parse;
  parser.parse = async (bytes, type, signal) => {
    const result = parse(bytes, type, signal);
    if (holdRegistration && type === "csv") {
      holdRegistration = false;
      pendingSignal = signal;
      const gate = new Promise(resolve => { releaseRegistration = resolve; });
      const parsed = await result;
      await gate;
      return parsed;
    }
    return result;
  };
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    if (CHANNELS.includes(channel)) continue;
    ipcMain.handle(channel, (event, params) => {
      if (channel === previewChannel) {
        previews.push(params.attachmentId);
        const reply = engine.answer(channel, [params], event);
        if (holdRegistration && params.attachmentId === "registration") cancelledPreview = reply;
        return reply;
      }
      if (channel === "mail:cancelAttachmentRequest") {
        cancellations.push(params.requestId);
        return engine.answer(channel, [params], event);
      }
      if (/^mail:(?:send|scheduleSend|downloadAttachment|openAttachmentExternally)/.test(channel)) writes.push(channel);
      if (channel === "app:getVersion" || channel === "morrow:configGetChangelogSeen") return "1.0.0";
      if (channel === "morrow:configGetOnboarding") return { status: "existing" };
      if (channel === "morrow:configGetMailView") return { layout: "right" };
      if (channel === "mail:listAccounts") return ok([account]);
      if (channel === "mail:openEmail") return ok({ email: mail(messages.find(row => row.id === params.emailId)) });
      if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") return ok({ emails: messages.map(mail), total: 2, initialSyncDone: true });
      if (channel === "mail:listSnoozed") return ok({ records: [] });
      return ok([]);
    });
  }

  const main = new BrowserWindow({ show: false, width: 1080, height: 820,
    webPreferences: { preload, sandbox: true, contextIsolation: true, backgroundThrottling: false } });
  await main.loadFile(html);
  await wait(main, "notificationShellReady");
  await run(main, `showMail(); state.accounts = [${JSON.stringify(account)}]; state.accountId = ${JSON.stringify(accountId)}; openMessage(${JSON.stringify(messages[0].id)}, true);`);
  await wait(main, '!!document.querySelector(".attachment-toggle")');
  await expand(main);
  assert.deepEqual(previews, []);

  assert.deepEqual(await view(main, "registration.csv"), [
    ["Name", "Contact", "Notes"], ["Chan, Kei", "", "午飯\n後到"], ["Lau", "", 'He said "yes"'],
    ["Ng", "team@example.test", "=SUM(1+2)"],
  ]);
  assert.match(await run(main, `${panel}.querySelector("caption").textContent`), /Delimiter: comma/);
  await close(main);
  for (const verb of ["Save", "Open"]) {
    assert.equal(await run(main, `!!document.querySelector('[aria-label="${verb} registration.csv"]')`), true);
  }
  const photoRows = await view(main, "portfolio.zip");
  assert.deepEqual(photoRows, photo.map(([name, bytes]) => [name, String(Buffer.byteLength(bytes))]));
  await close(main);
  assert.deepEqual(await view(main, "contacts.zip"), expectedPaths.map(name => [name, "4"]));
  await close(main);
  assert.equal((await view(main, "large.csv")).length, 100);
  assert.match(await run(main, status + ".textContent"), /Showing 100 of 137 rows/);
  await close(main);
  for (const [file, error] of [["malformed.csv", "not a supported UTF-8"], ["legacy.tsv", "not a supported UTF-8"],
    ["encrypted.zip", "Encrypted, split and ZIP64"], ["broken.zip", "missing or malformed"],
    ["many.zip", "250 entries"], ["over.csv", "1 MiB preview limit"]]) {
    await activate(main, "Preview " + file);
    await wait(main, `${status}.textContent.includes(${JSON.stringify(error)})`);
    assert.equal(await run(main, panel + ".hidden"), true);
    await close(main);
  }

  const { id } = readers.open({ accountId, messageId: messages[1].id });
  const detached = readers.records.get(id).win;
  await wait(detached, '!!document.querySelector(".attachment-toggle")');
  await expand(detached);
  assert.deepEqual(await view(detached, "supplier.TSV"), [
    ["Code", "Count", "Notes"], ["00072", "6", "=1+1"], ["00027", "3", "<img src=https://fixture.invalid/test>"],
  ]);
  assert.match(await run(detached, `${panel}.querySelector("caption").textContent`), /Delimiter: tab/);
  assert.equal(await run(detached, `${panel}.querySelectorAll("img").length`), 0);
  await close(detached);
  assert.deepEqual(await view(detached, "tender.zip"), tender.map(([name, bytes]) => [name, String(Buffer.byteLength(bytes))]));
  assert.equal(await run(detached, `${panel}.querySelectorAll("a, button, escape").length`), 0);
  await close(detached);
  assert.deepEqual(await view(detached, "contacts.zip"), expectedPaths.map(name => [name, "4"]));
  await close(detached);

  holdRegistration = true;
  await activate(main, "Preview registration.csv");
  for (let i = 0; !pendingSignal && i < 180; i++) await delay(25);
  assert.ok(pendingSignal);
  await close(main);
  const current = await view(main, "portfolio.zip");
  releaseRegistration();
  assert.equal(pendingSignal.aborted, true);
  assert.equal((await cancelledPreview).error.code, "cancelled");
  assert.equal(cancellations.length, 1);
  assert.match(await run(main, `${panel}.textContent`), /聯絡表/);
  assert.doesNotMatch(await run(main, `${panel}.textContent`), /Chan, Kei/);
  assert.deepEqual(current, photoRows);
  if (testHelper) await checkZipHelper(main);
  if (directoryHelper) {
    await close(main);
    await checkZipDirectoryHelper(main);
  }
  assert.deepEqual(Buffer.from(db.readBlob("registration").data), files[0][3]);
  assert.deepEqual(Buffer.from(db.readBlob("tender").data), files[3][3]);
  assert.deepEqual([outbound, writes], [[], []]);
  assert.equal(fs.existsSync(path.join(root, "<escape>.txt")), false);
  assert.equal(fs.existsSync(path.join(root, "Drawings")), false);
  assert.equal(fs.existsSync(path.join(root, "contacts")), false);
  const features = await run(main, 'window.morrowFeaturesCatalog.items.map(row => row.id)');
  assert(features.includes("tabular-attachment-preview") && features.includes("zip-directory-preview"));
  console.log("attachment-data-preview-electron-ok: exact CSV/TSV cells, limits, ZIP directories and Unicode Path fallback in both Readers, inert paths, cancelled stale preview, originals unchanged, zero outbound or save/open calls");
}).catch(error => { console.error(error); process.exitCode = 1; }).finally(async () => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  await db.close();
  app.exit(process.exitCode || 0);
});
