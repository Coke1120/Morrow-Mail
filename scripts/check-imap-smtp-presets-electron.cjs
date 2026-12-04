"use strict";

// Run with Node and optionally pass an absolute path to the compiled Rust binary.
const assert = require("node:assert/strict");
const childProcess = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const net = require("node:net");
const path = require("node:path");
const { promisify } = require("node:util");
const runElectron = require("./run-electron-mail-smoke.cjs");
const prefix = "morrow-presets-";
const helperArg = "MORROW_PRESETS_SMOKE_HELPER";
if (!process.versions.electron) {
  if (process.argv[2]) process.env[helperArg] = process.argv[2];
  else delete process.env[helperArg];
  runElectron(__filename, prefix);
  return;
}
const temp = runElectron.fixturePath(prefix);
const { app, BrowserWindow, ipcMain, session } = require("electron");

const channel = "mail:listImapSmtpPresets";
const optIn = "MORROW_RUST_IMAP_SMTP_PRESETS";
const rust = process.env[helperArg];
delete process.env[helperArg];
if (rust) {
  assert.ok(path.isAbsolute(rust) && fs.statSync(rust).isFile());
  assert.equal(fs.existsSync(rust + ".missing"), false);
}
delete process.env[optIn];

const root = path.resolve(__dirname, "..");
const outbound = [];
let db;
let win;
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});
Object.assign(process.env, {
  MORROW_MAIL_DIR: temp, MORROW_USER_DATA: temp, MORROW_AI_CONFIG_DIR: temp,
  MORROW_MAIL_SECRETS: "memory",
});

// Observe real helper launches and inject two bad replies at the stdout boundary.
const attempts = [];
const execFile = childProcess.execFile;
let faultyReply;
childProcess.execFile = (file, args, options, callback) => execFile(file, args, options, (error, stdout, stderr) => {
  if (rust && (file === rust || file === rust + ".missing")) {
    attempts.push({ file, code: error?.code, stdout: stdout?.toString() });
    if (!error && faultyReply === "malformed") stdout = "{";
    if (!error && faultyReply === "changed") {
      const cards = JSON.parse(stdout);
      cards[4].displayName = "Unexpected";
      stdout = JSON.stringify(cards);
    }
  }
  callback(error, stdout, stderr);
});
childProcess.execFile[promisify.custom] = (file, args, options) =>
  new Promise((resolve, reject) => childProcess.execFile(file, args, options, (error, stdout, stderr) =>
    error ? reject(error) : resolve({ stdout, stderr })));

function hash(value) {
  return createHash("sha256").update(JSON.stringify(value)).digest("hex");
}

async function run() {
  const connect = net.Socket.prototype.connect;
  net.Socket.prototype.connect = function (...args) {
    const options = Array.isArray(args[0]) ? args[0][0] : args[0];
    if (typeof options === "number" || options?.port != null) {
      outbound.push("TCP");
      throw new Error("Unexpected TCP connection");
    }
    return connect.apply(this, args);
  };
  global.fetch = async () => { outbound.push("fetch"); throw new Error("Unexpected fetch"); };
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });

  const engine = require("../host/mail/engine");
  db = require("../host/mail/db");
  const ipc = require("../host/ipc").createIpc(path.join(temp, "ipc.log"));
  await engine.init();
  const preload = path.join(root, "renderer/preload.js");
  const invokeNames = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  const { CARDS } = require("../host/mail/presets");
  const usesJsCatalog = [];
  for (const name of invokeNames) ipcMain.handle(name, async (event, args) => {
    if (name === channel) {
      const reply = await ipc.handle(event, name, args);
      usesJsCatalog.push(reply.data === CARDS);
      return reply;
    }
    if (name === "app:getVersion") return "1.0.0";
    if (name === "config:getTheme") return "light";
    if (name === "morrow:configGetChangelogSeen") return "1.0.0";
    if (name === "morrow:configGetOnboarding") return { status: "existing" };
    if (/^mail:(discoverMail|connectImapSmtp|addAccount|listFromNetwork)$/.test(name)) outbound.push(name);
    return { success: true, data: [] };
  });

  win = new BrowserWindow({ show: false, webPreferences: { preload, contextIsolation: true, sandbox: true } });
  await win.loadFile(path.join(root, "renderer/index.html"));
  const js = (code) => win.webContents.executeJavaScript(code);
  for (let attempt = 0; attempt < 200 && !await js('document.querySelector("#profile").options.length === 14'); attempt++) {
    await new Promise(resolve => setTimeout(resolve, 25));
  }
  assert.equal(await js('document.querySelector("#profile").options.length'), 14);
  assert.deepEqual(usesJsCatalog, [true], "Renderer boot loaded the production catalog IPC");

  async function read() {
    return js(`(async () => {
      const start = performance.now();
      const reply = await window.morrow.invoke(${JSON.stringify(channel)});
      return { reply, elapsed: performance.now() - start };
    })()`);
  }
  const { reply: baseline } = await read();
  assert.deepEqual(Object.keys(baseline).sort(), ["data", "success"]);
  assert.equal(baseline.success, true);
  assert.equal(baseline.data.length, 13);
  assert.equal(baseline.data.find(card => card.profile === "yahoo_jp")?.displayName, "Yahoo! Japan");
  // Ordered catalog from the unmodified JS baseline at e7357de.
  assert.equal(hash(baseline.data), "dbe3fce717216fab51a6f8f9a790dff137ec2093481f0db096c01d49c49ddfb0");

  await js(`openSettings(); revealSettingsFold("mailbox");
    document.querySelector("#connect-open").click();
    document.querySelector("#connect-imap > summary").click();`);
  assert.equal(await js('document.querySelector("#connect").open && document.querySelector("#connect-imap").open'), true);
  const expectedOptions = baseline.data.map(({ profile, displayName }) => [profile, displayName]);
  expectedOptions.push(["custom", "Custom IMAP / SMTP"]);

  const modes = rust ? ["js", "rust", "missing", "malformed", "changed"] : ["js"];
  const timings = Object.fromEntries(modes.map(mode => [mode, []]));
  for (let sample = 0; sample < 21; sample++) {
    for (const mode of modes) {
      const count = attempts.length;
      faultyReply = mode;
      if (mode === "js") delete process.env[optIn];
      else process.env[optIn] = mode === "missing" ? rust + ".missing" : rust;
      const { reply, elapsed } = await read();
      assert.deepEqual(reply, baseline, mode);
      assert.equal(usesJsCatalog.at(-1), mode !== "rust", JSON.stringify({ mode, attempts: attempts.slice(count) }));
      if (mode === "js") assert.equal(attempts.length, count);
      else {
        assert.equal(attempts.length, count + 1);
        const actual = attempts.at(-1);
        if (mode === "missing") assert.equal(actual.code, "ENOENT");
        else {
          assert.equal(actual.code, undefined);
          assert.deepEqual(JSON.parse(actual.stdout), baseline.data);
        }
      }
      if (sample === 0) {
        assert.equal(engine.answer(channel, []).data, CARDS, "Direct self-test lookup stays synchronous");
        await js("loadPresets()");
        assert.equal(usesJsCatalog.at(-1), mode !== "rust", JSON.stringify({ mode, attempts: attempts.slice(count) }));
        assert.deepEqual(await js('Array.from(document.querySelector("#profile").options, o => [o.value, o.textContent])'),
          expectedOptions, mode);
      }
      timings[mode].push(elapsed);
    }
  }
  assert.deepEqual(outbound, []);
  const p50 = Object.fromEntries(modes.map(mode => [mode, Number(timings[mode].sort((a, b) => a - b)[10].toFixed(2))]));
  console.log(JSON.stringify({ catalog: 13, custom: 1, samplesPerMode: 21, outbound: outbound.length, p50Ms: p50 }));
}

const timeout = setTimeout(() => { console.error("Preset smoke timed out"); app.exit(1); }, 30000);
app.whenReady().then(run).catch(error => {
  console.error(error);
  process.exitCode = 1;
}).finally(async () => {
  clearTimeout(timeout);
  win?.destroy();
  await db?.close();
  app.exit(process.exitCode || 0);
});
