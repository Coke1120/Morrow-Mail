"use strict";

// Run against the normal Electron entry point, or pass a locally built macOS
// .app. The loopback inspector observes only the process started by this test.
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { realpathSync } = require("node:fs");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");

const bundle = process.argv[2];
const root = path.join(__dirname, "..");
const baseline = process.env.MORROW_BASELINE === "1";
const isElectron = Boolean(process.versions.electron);
const executable = bundle ? path.resolve(bundle, "Contents/MacOS/Morrow Mail") : !isElectron && require("electron");
const args = bundle ? [] : [root];
const profilePrefix = "morrow-electron-startup-";
const folder = "Synthetic startup folder";
const channel = "mail-list:copyAsTable";
const expectedText = "From\tSubject\tReceived\tMorrow link\r\nFixture sender\t'=Synthetic\t2026-01-02T00:00:00.000Z\t";
const appPath = bundle ? path.resolve(bundle, "Contents/Resources/app.asar") : root;
const electron = `process.getBuiltinModule('module').createRequire(${JSON.stringify(path.join(appPath, "host/main.js"))})('electron')`;

async function launch(profile, existing) {
  const env = { ...process.env };
  for (const key of Object.keys(env)) {
    if (/^(MORROW_|ELECTRON_|NODE_OPTIONS$)/.test(key)) delete env[key];
  }
  Object.assign(env, {
    HOME: profile, USERPROFILE: profile, APPDATA: profile, LOCALAPPDATA: profile,
    XDG_CONFIG_HOME: profile, XDG_DATA_HOME: profile, XDG_CACHE_HOME: profile,
    MORROW_USER_DATA: profile, MORROW_MAIL_DIR: profile, MORROW_MAIL_SECRETS: "memory",
  });
  if (baseline) {
    assert.equal(bundle, undefined, "The baseline runs from source");
    const startedAt = Date.now();
    Object.assign(env, {
      MORROW_BASELINE: "1",
      MORROW_BASELINE_PROFILE: profile,
      MORROW_BASELINE_RESTART: String(existing),
    });
    const child = spawn(executable, [`--user-data-dir=${profile}`, __filename], {
      env, stdio: ["ignore", "pipe", "inherit"],
    });
    let output = "";
    child.stdout.setEncoding("utf8").on("data", chunk => { output += chunk; });
    const closed = new Promise((resolve, reject) => {
      child.once("error", reject);
      child.once("close", (code, signal) => resolve({ code, signal }));
    });
    const timer = setTimeout(() => child.kill("SIGKILL"), 60_000);
    try {
      assert.deepEqual(await closed, { code: 0, signal: null });
      const row = output.split("\n").find(line => line.startsWith("MORROW_BASELINE "));
      assert.ok(row, "The first-party shell did not publish a baseline");
      const { loadedAt, ...metrics } = JSON.parse(row.slice("MORROW_BASELINE ".length));
      const loadMs = loadedAt - startedAt;
      assert.ok(Number.isFinite(loadMs) && loadMs > 0 && metrics.mainRssBytes > 0);
      await fs.access(path.join(profile, "mail.sqlite"));
      console.log(JSON.stringify({ profile: existing ? "restart" : "fresh", loadMs, ...metrics }));
      return;
    } finally {
      clearTimeout(timer);
    }
  }
  const child = spawn(executable, ["--inspect=127.0.0.1:0", `--user-data-dir=${profile}`, ...args], {
    env, stdio: ["ignore", "ignore", "pipe"],
  });
  let diagnostics = "";
  let spawnError;
  const exited = new Promise(resolve => child.once("exit", (code, signal) => resolve({ code, signal })));
  child.once("error", error => { spawnError = error; });
  child.stderr.setEncoding("utf8").on("data", chunk => { diagnostics += chunk; });
  let socket;
  try {
    const deadline = Date.now() + 20_000;
    const url = await until(() => diagnostics.match(/Debugger listening on (ws:\/\/127\.0\.0\.1:\d+\/\S+)/)?.[1]);
    socket = new WebSocket(url);
    await new Promise((resolve, reject) => {
      socket.addEventListener("open", resolve, { once: true });
      socket.addEventListener("error", reject, { once: true });
      setTimeout(() => reject(new Error("Inspector connection timed out")), 3000).unref();
    });
    let id = 0;
    function evaluate(expression) {
      const request = ++id;
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => { socket.removeEventListener("message", receive); reject(new Error("Electron evaluation timed out")); }, 3000);
        function receive(event) {
          const reply = JSON.parse(event.data);
          if (reply.id !== request) return;
          clearTimeout(timer);
          socket.removeEventListener("message", receive);
          if (reply.error || reply.result.exceptionDetails) {
            reject(new Error(reply.error?.message || reply.result.exceptionDetails.exception?.description || reply.result.exceptionDetails.text));
          } else resolve(reply.result.result.value);
        }
        socket.addEventListener("message", receive);
        socket.send(JSON.stringify({ id: request, method: "Runtime.evaluate", params: { expression, returnByValue: true } }));
      });
    }
    await delay(750);
    await until(() => evaluate(`typeof process !== 'undefined' && typeof process.getBuiltinModule === 'function' &&
      ${electron}.BrowserWindow.getAllWindows().some(w => w.webContents.getURL().endsWith('/renderer/index.html') && !w.webContents.isLoading())`));
    await evaluate(`void (async () => {
      const { app, BrowserWindow, clipboard } = ${electron};
      const window = BrowserWindow.getAllWindows().find(w => w.webContents.getURL().endsWith('/renderer/index.html'));
      const invoke = (channel, data) => window.webContents.executeJavaScript(
        'window.morrow.invoke(' + JSON.stringify(channel) + ',' + JSON.stringify(data) + ')'
      );
      const folders = await invoke('mail:localFolders', {});
      const create = ${existing} ? null : await invoke('mail:manageLocalFolder', { action: 'create', name: ${JSON.stringify(folder)} });
      const writeText = clipboard.writeText;
      let text;
      // Capture the write at the clipboard API without touching the system pasteboard.
      clipboard.writeText = value => { text = value; };
      try {
        const copied = await invoke(${JSON.stringify(channel)}, [{ from: 'Fixture sender', subject: '=Synthetic', received: '2026-01-02' }]);
        return { packaged: app.isPackaged, appPath: app.getAppPath(), renderer: window.webContents.getURL(), folders, create, copied, text };
      } finally {
        clipboard.writeText = writeText;
      }
    })().then(value => { globalThis.startupCheck = { value }; },
      error => { globalThis.startupCheck = { error: String(error) }; })`);
    const outcome = await until(() => evaluate("globalThis.startupCheck"));
    assert.equal(outcome.error, undefined);
    const result = outcome.value;
    assert.equal(result.packaged, Boolean(bundle));
    assert.equal(result.appPath, appPath);
    assert.match(result.renderer, /\/renderer\/index\.html$/);
    assert.equal(result.folders.success, true);
    assert.equal(result.folders.data.folders.primary.some(item => item.name === folder), existing);
    if (!existing) assert.equal(result.create.success, true);
    assert.deepEqual(result.copied, { ok: true, count: 1 });
    assert.equal(result.text, expectedText);
    await fs.access(path.join(profile, "mail.sqlite"));
    assert.doesNotMatch(diagnostics, /Attempted to register a second handler/);
    await evaluate(`setTimeout(() => ${electron}.app.quit(), 100); true`);
    socket.close();
    assert.deepEqual(await Promise.race([exited, delay(5000, "quit timed out", { ref: false })]), { code: 0, signal: null });
    console.log(`Electron ${bundle ? "packaged" : "source"} ${existing ? "existing profile after restart" : "fresh profile"}: shell and copyAsTable OK`);

    async function until(read) {
      while (Date.now() < deadline) {
        if (spawnError) throw spawnError;
        if (/Attempted to register a second handler/.test(diagnostics) || child.exitCode !== null || child.signalCode) break;
        const value = await read();
        if (value) return value;
        await delay(100);
      }
      throw new Error("Normal Electron startup did not reach the shell");
    }
  } catch (error) {
    if (diagnostics) console.error(diagnostics);
    throw error;
  } finally {
    socket?.close();
    if (child.pid && child.exitCode === null && child.signalCode === null) {
      child.kill("SIGKILL");
      await exited;
    }
  }
}

async function observeSource() {
  assert.ok(baseline);
  const { app } = require("electron");
  app.setAppPath(root);
  app.setName(require("../package.json").name);
  const profile = process.env.MORROW_BASELINE_PROFILE;
  assert.ok(profile && path.dirname(profile) === realpathSync(os.tmpdir()) &&
    path.basename(profile).startsWith(profilePrefix) && realpathSync(profile) === profile &&
    app.getPath("userData") === profile && os.homedir() === profile &&
    process.env.MORROW_USER_DATA === profile && process.env.MORROW_MAIL_DIR === profile &&
    process.env.MORROW_MAIL_SECRETS === "memory", "Baseline requires the launcher temporary profile");
  app.on("web-contents-created", (_event, contents) => {
    contents.once("did-finish-load", async () => {
      if (!contents.getURL().endsWith("/renderer/index.html")) return;
      try {
        const result = {
          loadedAt: Date.now(),
          mainRssBytes: process.memoryUsage.rss(),
          processes: app.getAppMetrics().map(({ type, memory }) => ({ type, workingSetKiB: memory?.workingSetSize })),
          versions: { electron: process.versions.electron, node: process.versions.node, chrome: process.versions.chrome },
        };
        const invoke = (channel, params) => contents.executeJavaScript(
          `window.morrow.invoke(${JSON.stringify(channel)}, ${JSON.stringify(params)})`
        );
        const existing = process.env.MORROW_BASELINE_RESTART === "true";
        const folders = await invoke("mail:localFolders", {});
        assert.equal(folders.success, true);
        assert.equal(folders.data.folders.primary.some(item => item.name === folder), existing);
        if (!existing) assert.equal((await invoke("mail:manageLocalFolder", { action: "create", name: folder })).success, true);
        process.stdout.write(`MORROW_BASELINE ${JSON.stringify(result)}\n`, () => app.quit());
      } catch (error) {
        console.error(error);
        app.exit(1);
      }
    });
  });
  require("../host/main.js");
}

async function check() {
  const profile = await fs.mkdtemp(path.join(realpathSync(os.tmpdir()), profilePrefix));
  try {
    await launch(profile, false);
    await launch(profile, true);
  } finally {
    await fs.rm(profile, { recursive: true, force: true, maxRetries: 3 });
  }
}

(isElectron ? observeSource() : check()).catch(error => {
  console.error(error);
  if (isElectron) require("electron").app.exit(1);
  else process.exitCode = 1;
});
