"use strict";

const assert = require("node:assert/strict");
const childProcess = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");

const prefix = "morrow-local-folder-parity-";
const channel = "mail:localFolders";
const optIn = "MORROW_LOCAL_FOLDER_LIST_RUST";
const binary = path.resolve(__dirname, "../rust/local-folder-list/target/release/morrow-local-folder-list" +
  (process.platform === "win32" ? ".exe" : ""));

async function exercise() {
  const { app, BrowserWindow, session } = require("electron");
  const profile = fs.realpathSync(app.getPath("userData"));
  assert.equal(path.dirname(profile), fs.realpathSync(os.tmpdir()));
  assert.ok(path.basename(profile).startsWith(prefix));
  for (const key of ["MORROW_USER_DATA", "MORROW_MAIL_DIR", "MORROW_AI_CONFIG_DIR"]) {
    assert.equal(fs.realpathSync(process.env[key]), profile);
  }
  assert.equal(process.env.MORROW_MAIL_SECRETS, "memory");
  const archivePath = path.join(profile, "local-folders.sqlite");
  assert.equal(fs.existsSync(archivePath), false);

  app.disableHardwareAcceleration();
  app.commandLine.appendSwitch("disable-background-networking");
  const outbound = [];
  app.once("ready", () => {
    session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
      (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  });

  let holdRead, releaseRead;
  const executions = [];
  const execFile = childProcess.execFile;
  childProcess.execFile = (file, args, options, callback) => execFile(file, args, options, (error, output, stderr) => {
    if (file === binary || file === binary + ".missing") {
      assert.equal(fs.realpathSync(args[0]), archivePath);
      executions.push({ error: error?.code ?? null, rows: error ? null : JSON.parse(output) });
    }
    if (holdRead && file === binary && !error) {
      const readComplete = holdRead;
      holdRead = null;
      releaseRead = () => callback(error, output, stderr);
      readComplete(executions.at(-1).rows);
      return;
    }
    callback(error, output, stderr);
  });
  require("../host/main");
  const { ARCHIVE_ID, TRASH_ID, ACCOUNT_ID, createLocalStore, parseArchive } = require("../host/mail/local-folders");
  const Database = require("better-sqlite3");
  let window;
  const deadline = Date.now() + 10000;
  while (!window && Date.now() < deadline) {
    const candidate = BrowserWindow.getAllWindows().find(w => w.webContents.getURL().endsWith("/renderer/index.html"));
    if (candidate && !candidate.webContents.isLoading() &&
        await candidate.webContents.executeJavaScript('typeof notificationShellReady !== "undefined" && notificationShellReady')) window = candidate;
    else await delay(40);
  }
  assert.ok(window, "Main renderer did not become ready");
  const invoke = (accountId = ACCOUNT_ID) => window.webContents.executeJavaScript(
    `window.morrow.invoke(${JSON.stringify(channel)}, ${JSON.stringify({ accountId })})`);
  const entries = reply => {
    assert.equal(reply.success, true);
    assert.deepEqual(reply.data.folders.more, []);
    return reply.data.folders.primary.map(f => [f.id, f.name, f.parentId, f.totalCount, f.unreadCount]);
  };
  const native = async (expected, file = binary) => {
    const before = executions.length;
    process.env[optIn] = file;
    try {
      assert.deepEqual(await invoke(), expected);
      assert.equal(executions.length, before + 1);
      return executions.at(-1);
    } finally {
      delete process.env[optIn];
    }
  };

  const initial = await invoke();
  assert.deepEqual(entries(initial), [[ARCHIVE_ID, "Archive", null, 0, 0], [TRASH_ID, "Trash", null, 0, 0]]);
  assert.deepEqual(executions, [], "Default must not start a helper");
  const fixture = new Database(archivePath, { fileMustExist: true });
  try {
    // Exercise a literal empty result on the open disposable database.
    fixture.exec("DELETE FROM folders");
    const empty = await invoke();
    assert.deepEqual(entries(empty), []);
    assert.deepEqual(await native(empty), { error: null, rows: [] });
  } finally {
    fixture.close();
  }

  const store = createLocalStore(archivePath);
  let zulu, alpha, unicode, firstReceipt, secondReceipt;
  try {
    zulu = store.manageFolder({ action: "create", name: "Zulu" }).id;
    alpha = store.manageFolder({ action: "create", name: "alpha" }).id;
    unicode = store.manageFolder({ action: "create", name: "香港 🌱 e\u0301", parentId: alpha }).id;
    firstReceipt = store.manageFolder({ action: "create", name: "Receipts", parentId: alpha }).id;
    secondReceipt = store.manageFolder({ action: "create", name: "rECEIPTS", parentId: zulu }).id;
    for (const unread of [true, false]) {
      const message = await parseArchive(Buffer.from("From: sender@fixture.invalid\r\nSubject: Synthetic archive\r\n\r\nFixture"));
      store.save(String(unread), unicode, message, { unread });
    }
  } finally {
    store.close();
  }
  const baseline = await invoke();
  const tied = [[firstReceipt, "Receipts", alpha, 0, 0], [secondReceipt, "rECEIPTS", zulu, 0, 0]];
  assert.deepEqual(entries(baseline).slice(3, 5).sort(), tied.sort());
  assert.deepEqual(entries(baseline), [
    [ARCHIVE_ID, "Archive", null, 0, 0], [TRASH_ID, "Trash", null, 0, 0],
    [alpha, "alpha", null, 0, 0], ...entries(baseline).slice(3, 5),
    [zulu, "Zulu", null, 0, 0], [unicode, "香港 🌱 e\u0301", alpha, 2, 1],
  ]);
  const bytes = fs.readFileSync(archivePath);
  const mode = fs.statSync(archivePath).mode;
  const result = await native(baseline);
  assert.deepEqual(result, { error: null, rows: baseline.data.folders.primary.map(folder => ({
    id: folder.id, name: folder.name, parent_id: folder.parentId, system: Number(folder.system),
    total: folder.totalCount, unread: folder.unreadCount,
  })) });
  assert.equal((await native(baseline, binary + ".missing")).error, "ENOENT");
  process.env[optIn] = binary;
  const beforeRejected = executions.length;
  const rejected = await invoke("wrong-account");
  assert.equal(rejected.error.code, "email-gone");
  assert.equal(executions.length, beforeRejected);
  assert.deepEqual(fs.readFileSync(archivePath), bytes);
  assert.equal(fs.statSync(archivePath).mode, mode);
  assert.equal(fs.existsSync(archivePath + "-journal"), false);
  const missingArchive = path.join(profile, "missing.sqlite");
  const absent = childProcess.spawnSync(binary, [missingArchive], { timeout: 2000 });
  assert.ifError(absent.error);
  assert.equal(absent.status, 1);
  assert.equal(fs.existsSync(missingArchive), false);
  const js = expression => window.webContents.executeJavaScript(expression);
  const name = "Synthetic concurrent folder";
  const visible = () => js(`[...document.querySelectorAll(".folder .name")].some(label => label.textContent === ${JSON.stringify(name)})`);
  const doneReading = new Promise(resolve => { holdRead = resolve; });
  await js("window.__reviewRead = loadLocalFolders().then(renderAccounts); true");
  const oldRows = await doneReading;
  assert.ok(!oldRows.some(row => row.name === name));
  const changed = await js(`window.morrow.invoke("mail:manageLocalFolder", { action: "create", name: ${JSON.stringify(name)} })`);
  assert.equal(changed.success, true);
  for (let i = 0; i < 100 && !await visible(); i++) await delay(20);
  assert.equal(await visible(), true, "The actual renderer must show the folder before the held read returns");
  releaseRead();
  await js("window.__reviewRead.then(() => true)");
  const persisted = new Database(archivePath, { readonly: true, fileMustExist: true });
  try {
    assert.deepEqual(persisted.prepare("SELECT id, name, parent_id FROM folders WHERE id = ?").get(changed.data.id),
      { id: changed.data.id, name, parent_id: null });
    assert.equal(persisted.pragma("integrity_check", { simple: true }), "ok");
  } finally {
    persisted.close();
  }
  assert.equal(await visible(), true, "The late Rust snapshot must preserve the newly published folder");
  console.log("Held Rust read → IPC folder creation → sidebar update → release passed. The folder stayed visible and SQLite integrity_check returned ok.");
  assert.deepEqual(outbound, []);
  console.log("Local Folders Electron IPC passed (default, empty/populated Rust, missing helper, rejected mailbox, archive unchanged).");
  app.quit();
}

if (process.versions.electron) {
  exercise().catch(error => { console.error(error); require("electron").app.exit(1); });
} else {
  fs.accessSync(binary, fs.constants.X_OK);
  const profile = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), prefix)));
  try {
    const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(MORROW_|ELECTRON_|NODE_OPTIONS$)/.test(key)));
    Object.assign(env, {
      HOME: profile, USERPROFILE: profile, APPDATA: profile, LOCALAPPDATA: profile,
      XDG_CONFIG_HOME: profile, XDG_DATA_HOME: profile, XDG_CACHE_HOME: profile,
      MORROW_USER_DATA: profile, MORROW_MAIL_DIR: profile, MORROW_AI_CONFIG_DIR: profile, MORROW_MAIL_SECRETS: "memory",
    });
    const result = childProcess.spawnSync(require("electron"), ["--user-data-dir=" + profile, __filename], {
      env, stdio: "inherit", timeout: 30000, killSignal: "SIGKILL",
    });
    if (result.error) throw result.error;
    assert.equal(result.status, 0);
  } finally {
    fs.rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
  }
}
