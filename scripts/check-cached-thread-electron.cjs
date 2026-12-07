"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { performance } = require("node:perf_hooks");
const prefix = "morrow-cached-thread-";
if (!process.versions.electron) {
  require("./run-electron-mail-smoke.cjs")(__filename, prefix);
  return;
}
const temp = require("./run-electron-mail-smoke.cjs").fixturePath(prefix);
const { app, BrowserWindow, ipcMain, session } = require("electron");
const fixture = require("./mail-performance-fixture");
const file = path.join(temp, "mail.sqlite");
const toggle = "MORROW_CACHED_MAIL_THREAD_RUST";
const binary = process.env[toggle];

Object.assign(process.env, { MORROW_MAIL_DIR: temp, MORROW_USER_DATA: temp,
  MORROW_AI_CONFIG_DIR: temp, MORROW_MAIL_SECRETS: "memory" });
delete process.env[toggle];
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});

const reads = [], outbound = [];
let afterRead;
const child = require("node:child_process");
const execFile = child.execFile;
child.execFile = (executable, args, options, callback) => {
  if (!binary || ![binary, binary + ".missing"].includes(executable)) {
    return execFile(executable, args, options, callback);
  }
  return execFile(executable, args, options, (error, stdout, stderr) => {
    assert.equal(args[0], file + ".live");
    if (!error) reads.push(JSON.parse(stdout).length);
    else if (stderr.includes("exceeds 4 MiB")) reads.push("byte-limit");
    else if (stderr.includes("exceeds 2048 rows")) reads.push("row-limit");
    else reads.push(error.code);
    afterRead?.();
    callback(error, stdout, stderr);
  });
};

const engine = require("../host/mail/engine");
const db = require("../host/mail/db");
const ipc = require("../host/ipc").createIpc(path.join(temp, "ipc.log"));
const remote = require("../host/mail/remote");
global.fetch = async () => { outbound.push("fetch"); throw new Error("Unexpected provider request"); };
remote.withClient = async () => { outbound.push("mail client"); throw new Error("Unexpected provider client"); };
const primary = "mail:listThreadMessages";
const alias = "mail:getLocalThreadMembers";
const root = path.join(__dirname, "..");
const preload = path.join(root, "renderer", "preload.js");
const make = (id, uid, extra = {}) => fixture.message(uid, { id, threadId: "shared", ...extra });

async function seedLegacy() {
  await db.open(file);
  for (const id of ["a", "b"]) {
    db.insertAccount({ ...fixture.account, id, email: id + "@fixture.invalid" });
    db.replaceFolders(id, fixture.folders);
  }
  const large = "正文 𠮷 ".repeat(50000);
  const oversized = "large-fallback ".repeat(290000);
  db.applyFolderSync("a", "INBOX", fixture.report([
    make("latest", 8, { subject: "後一封 𠮷" }),
    make("first", 1, { textBody: "先收到" }),
    make("copy-inbox", 3, { textBody: "Inbox copy" }),
    make("large", 10, { threadId: "bounded", textBody: large }),
    make("oversized", 11, { threadId: "overflow", textBody: oversized }),
    make("whitespace", 12, { threadId: "bounded", textBody: " \t\u00a0\ufeff" }),
  ]));
  db.applyFolderSync("a", "Sent", fixture.report([make("copy-sent", 4, { textBody: "Selected copy" })]));
  db.applyFolderSync("b", "INBOX", fixture.report([make("other-account", 2)]));
  for (const id of ["copy-inbox", "copy-sent", "other-account"]) db.updateMessage(id, { gmail_id: "provider-copy" });
  await db.checkpoint();
  await db.close();

  const raw = new (require("better-sqlite3"))(file);
  try {
    raw.exec("DROP TRIGGER message_body_metadata_insert; DROP TRIGGER message_body_metadata_update; DROP INDEX messages_body_metadata_pending; ALTER TABLE messages DROP COLUMN has_body");
    assert.ok(!raw.pragma("table_info(messages)").some(column => column.name === "has_body"));
  } finally {
    raw.close();
  }
  return { large, oversized };
}

async function run() {
  if (binary) assert.ok(path.isAbsolute(binary) && fs.existsSync(binary));
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (_request, reply) => { outbound.push("renderer network"); reply({ cancel: true }); });
  const { large, oversized } = await seedLegacy();
  await engine.init();
  assert.ok(db.isReady());
  const channels = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of channels) {
    ipcMain.handle(channel, (event, params) => {
      if (channel === "morrow:configGetOnboarding") return { status: "existing" };
      if (channel === "app:getVersion" || channel === "morrow:configGetChangelogSeen") return "1.0.0";
      return ipc.handle(event, channel, params);
    });
  }
  // Exercise the host-only alias via a fixture preload, without widening production IPC.
  const fixturePreload = path.join(temp, "alias-preload.cjs");
  fs.writeFileSync(fixturePreload, `const { contextBridge, ipcRenderer } = require("electron");
    contextBridge.exposeInMainWorld("invokeThreadAlias", params => ipcRenderer.invoke(${JSON.stringify(alias)}, params));`);
  assert.ok(!channels.has(alias));
  ipcMain.handle(alias, (event, params) => ipc.handle(event, alias, params));
  const window = new BrowserWindow({ show: false, webPreferences: { preload, sandbox: true, contextIsolation: true } });
  const aliasWindow = new BrowserWindow({ show: false, webPreferences: { preload: fixturePreload, sandbox: true, contextIsolation: true } });
  await window.loadFile(path.join(root, "renderer", "index.html"));
  await aliasWindow.loadURL("about:blank");
  await assert.rejects(window.webContents.executeJavaScript(`window.morrow.invoke(${JSON.stringify(alias)}, {})`), /Unsupported channel/);

  async function read(channel, params, executable) {
    const before = reads.length;
    if (executable) process.env[toggle] = executable;
    try {
      const start = performance.now();
      const reply = channel === primary
        ? await window.webContents.executeJavaScript(`window.morrow.invoke(${JSON.stringify(channel)}, ${JSON.stringify(params)})`)
        : await aliasWindow.webContents.executeJavaScript(`window.invokeThreadAlias(${JSON.stringify(params)})`);
      assert.equal(reply.success, true);
      return { data: reply.data, ms: performance.now() - start, reads: reads.slice(before) };
    } finally {
      delete process.env[toggle];
    }
  }

  let cases = 0;
  async function parity(channel, params, expected, executable = binary) {
    const js = await read(channel, params);
    assert.deepEqual(js.reads, []);
    if (binary) {
      const rust = await read(channel, params, executable);
      assert.deepEqual(rust.reads, expected);
      assert.deepEqual(rust.data, js.data);
    }
    cases++;
    return js.data;
  }
  const headers = { threadId: "shared", accountId: "a", headersOnly: true };
  const ids = rows => rows.map(row => row.id);
  for (const channel of [primary, alias]) {
    const all = await parity(channel, headers, [4]);
    assert.deepEqual(ids(all), ["first", "copy-inbox", "latest"]);
    assert.equal(all.at(-1).subject, "後一封 𠮷");
    assert.ok(all.every(row => row.hasBody && !Object.hasOwn(row, "textBody")));
    const selected = await parity(channel, { ...headers, emailId: "copy-sent", headersOnly: false }, [4]);
    assert.deepEqual(ids(selected), ["first", "copy-sent", "latest"]);
    assert.equal(selected[1].folderId, "Sent");
    assert.equal(selected[1].textBody, "Selected copy");
    assert.deepEqual(ids(await parity(channel, { ...headers, accountId: "b", emailId: "copy-sent" }, [1])), ["other-account"]);
    assert.deepEqual(await parity(channel, { ...headers, accountId: "' OR 1=1 --" }, [0]), []);
    assert.deepEqual(await parity(channel, { accountId: "a", headersOnly: true }, []), []);
    const unscoped = await parity(channel, { ...headers, accountId: undefined }, []);
    assert.ok(unscoped.some(row => row.id === "other-account"));
    const bounded = { ...headers, threadId: "bounded" };
    assert.deepEqual((await parity(channel, bounded, [2])).map(row => row.hasBody), [true, false]);
    assert.equal((await parity(channel, { ...bounded, headersOnly: false }, [2]))[0].textBody, large);
    const overflow = { ...headers, threadId: "overflow" };
    assert.equal((await parity(channel, overflow, [1]))[0].hasBody, true);
    assert.equal((await parity(channel, { ...overflow, headersOnly: false }, ["byte-limit"]))[0].textBody, oversized);
    if (binary) await parity(channel, headers, ["ENOENT"], binary + ".missing");
  }
  db.applyFolderSync("a", "INBOX", fixture.report(Array.from({ length: 2049 }, (_, index) =>
    make("wide-" + index, 20 + index, { threadId: "wide" }))));
  const wide = await parity(primary, { ...headers, threadId: "wide" }, ["row-limit"]);
  assert.equal(wide.length, 2049);
  assert.equal(wide.at(-1).id, "wide-2048");
  if (binary) {
    afterRead = () => db.updateMessage("first", { subject: "Changed while reading" });
    const raced = await read(primary, headers, binary);
    afterRead = undefined;
    assert.deepEqual(raced.reads, [4]);
    assert.equal(raced.data[0].subject, "Changed while reading");
    cases++;
  }

  const timings = { js: [], rust: [] };
  const rounds = 15;
  for (let i = 0; binary && i < rounds; i++) {
    for (const mode of i % 2 ? ["rust", "js"] : ["js", "rust"]) {
      timings[mode].push((await read(primary, headers, mode === "rust" ? binary : undefined)).ms);
    }
  }
  const percentiles = samples => Object.fromEntries([50, 95].map(p => {
    const sorted = samples.toSorted((a, b) => a - b);
    return [`p${p}Ms`, Number(sorted[Math.ceil(sorted.length * p / 100) - 1].toFixed(2))];
  }));
  assert.deepEqual(outbound, []);
  console.log(JSON.stringify({ cachedThreadParity: "passed", cases, legacySchema: true, outbound: 0,
    ...(binary && { rounds, js: percentiles(timings.js), rust: percentiles(timings.rust) }) }));
}

app.whenReady().then(run).catch(error => {
  console.error(error.stack || error);
  process.exitCode = 1;
}).finally(async () => {
  for (const window of BrowserWindow.getAllWindows()) window.destroy();
  await db.close();
  app.exit(process.exitCode || 0);
});
