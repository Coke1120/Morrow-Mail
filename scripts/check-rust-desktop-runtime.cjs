"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { EventEmitter } = require("node:events");

const root = path.join(__dirname, "..");
const crate = path.join(root, "rust", "desktop-runtime");
const source = file => fs.readFileSync(path.join(root, file), "utf8");
const requests = [], expected = [];
const jsonValue = value => JSON.parse(JSON.stringify(value));
function compare(request, outcome) {
  requests.push(request);
  expected.push(outcome);
}

function host(name, dependencies = {}, globals = {}) {
  const file = path.join(root, "host", name + ".js");
  const module = { exports: {} };
  vm.runInNewContext(fs.readFileSync(file, "utf8"), {
    module, __dirname: path.dirname(file), Date, Promise, process,
    require(key) {
      if (!Object.hasOwn(dependencies, key)) throw new Error("Unexpected dependency " + key);
      return dependencies[key];
    },
    ...globals,
  }, { filename: file });
  return module.exports;
}

function paths() {
  for (const platform of ["win32", "darwin", "linux"]) {
    const semantics = platform === "win32" ? path.win32 : path.posix;
    const home = platform === "win32" ? "C:\\Users\\Fixture" : "/home/fixture";
    for (const fixture of [
      {}, { fallback: "../Alternate/" }, { fallback: "" }, { electron: " available " },
      { electron: "ignored", ready: false },
      { env: { MORROW_USER_DATA: " \uFEFF ", MORROW_MAIL_DIR: "/ignored" }, electron: "/electron" },
      { env: { MORROW_USER_DATA: "  ./first  ", MORROW_MAIL_DIR: "second", MORROW_AI_CONFIG_DIR: "third" }, electron: "ignored" },
      { env: { MORROW_USER_DATA: "", MORROW_MAIL_DIR: " ./second ", MORROW_AI_CONFIG_DIR: "third" } },
      { env: { MORROW_AI_CONFIG_DIR: " ./legacy/../old/ " } },
      { env: { APPDATA: "//server/share/appdata" } },
      { env: { APPDATA: " " } }, { home: "" }, { env: { MORROW_MAIL_DIR: "C:relative" } },
    ]) {
      const env = fixture.env || {};
      const injectedHome = fixture.home ?? home;
      const electron = fixture.ready === false ? null : fixture.electron;
      const api = host("paths", {
        fs: {}, os: { homedir: () => injectedHome }, path: semantics,
        electron: { app: { isReady: () => fixture.ready !== false, getPath(key) {
          assert.equal(key, "userData");
          return fixture.electron;
        } } },
      }, { process: { platform, env } });
      compare({
        op: "paths", platform, home: injectedHome, fallback: fixture.fallback, electron,
        env: { morrow_user_data: env.MORROW_USER_DATA, morrow_mail_dir: env.MORROW_MAIL_DIR,
          morrow_ai_config_dir: env.MORROW_AI_CONFIG_DIR, appdata: env.APPDATA },
      }, { userData: api.userDataDir(fixture.fallback), preload: api.preloadPath() });
    }
    for (const parts of [
      [], ["", ""], ["/", "..", "a"], ["a", "/b", "..", "c/"], ["../../", "./"],
      ["//", "server", "share"], ["///server", "share"], ["//server", "share", "..", "leaf"],
      ["//server//share"], ["//server", "share/"], ["C:", "..", "leaf"], ["C:foo", "../"],
      ["α/../名", "🌔"], ["C:foo/.."], ["a", "..", "a:b"], ["b:foo", "..", "a:b"],
      [":"], ["//?/C:/fixture", "..", "leaf"],
    ]) {
      compare({ op: "join", platform, parts }, semantics.join(...parts));
    }
  }
  // Electron 33 and CI use Node 20. Newer Node releases handle DOS device names differently.
  const platform = "win32";
  for (const [parts, node20, newer] of [
    [["NUL:"], ".\\NUL:.", "NUL:"],
    [["a", "NUL:", "..", "leaf"], ".\\a\\leaf", "a\\NUL:\\..\\leaf"],
    [["C:\\Users\\fixture", "NUL:", "..", "leaf"], "C:\\Users\\fixture\\leaf", "C:\\Users\\fixture\\NUL:\\..\\leaf"],
  ]) {
    const host = path.win32.join(...parts);
    if (process.versions.node.startsWith("20.")) assert.equal(host, node20);
    else assert.ok([node20, newer].includes(host), host);
    compare({ op: "join", platform, parts }, node20);
  }
}

function stores(dir) {
  const settings = require("../host/settings");
  const shell = require("../host/window-state");
  const reader = require("../host/reader-window-state");
  const gets = [...source("host/settings.js").split("const GET = {")[1].split("};")[0].matchAll(/"([^"]+)": "([^"]+)"/g)];
  function file(name, body) {
    const target = path.join(dir, name);
    fs.rmSync(target, { force: true });
    if (body != null) fs.writeFileSync(target, body);
  }
  const saved = {
    accent: "#aabbcc", theme: "  DARK\uFEFF", timeFormat: " 24h ", dateFormat: " dd/mmmm/yyyy ",
    translateTargetLanguage: " Traditional\t Chinese ", conversationView: false, remoteImages: false,
    undoSendDelaySeconds: 7, snooze: true, aiWriteAutoOpenOnReply: false, markReadCompletesAgentTodos: true,
    showFolderChips: false, sidebarGmailFoldersExpanded: false, sidebarOutlookFoldersExpanded: true,
    sidebarCollapsedFolders: JSON.parse('{"a":[" x ","x","constructor"," y "]," a ":["other"]," spaced ":["ignored"],"__proto__":["bad"]}'),
    sidebarAccountFoldersExpanded: { " a ": true, a: false, b: true, c: "false" },
    composeQuoteWidth: 300, brainRefreshCadence: "weekly", syncHorizonDays: 365,
    compactMessageList: false, mailNotificationsEnabled: false, mailNotificationPreview: "sender",
    defaultScheduleDelayMinutes: 10080, layoutPanes: { folders: 140, list: 200, reading: 4000, unexpected: 7 },
    mailView: { layout: "window", listHeight: 1600, unexpected: 7 },
    changelogSeen: " 2.10.0-rc.1 ", onboarding: { status: "active", step: 4, accountId: "a".repeat(300) },
    mailColumnOrder: ["subject", "unknown", "location", "star", "location"],
    mailHiddenColumns: ["location", "subject", "star", "sender"], mailColumnWidths: { star: 30, recipient: 275.5, sender: "140", location: 700 },
    brainCompose: { ccByDomain: { "@Example.Invalid": ["Ada <ADA@example.invalid>", "ada@example.invalid"] },
      accounts: { box: { aliases: [{ address: "Me@alias.invalid" }], senderNames: { "Me@alias.invalid": "  " } } } },
  };
  const folders = Object.fromEntries([...Array.from({ length: 84 }, (_, n) => [`box-${n}`, ["a"]]), ["1", ["old"]], ["2", ["old"]]]);
  folders["box-83"] = Array.from({ length: 305 }, (_, n) => `folder-${n}`);
  for (const body of [
    null, "", "{", "[]", "null", "true", "{}", '{"brainRefreshCadence":null}', '{"brainRefreshCadence":"DAILY"}',
    '{"accent":"#7c3aed","syncHorizonDays":180.0,"unknown":true}',
    '{"theme":"dark","undoSendDelaySeconds":1e400,"brainRefreshCadence":"weekly"}',
    JSON.stringify(saved),
    JSON.stringify({ ...saved, accent: false, theme: {}, composeQuoteWidth: 720.5, syncHorizonDays: "180",
      undoSendDelaySeconds: -1, mailView: { layout: "window", listHeight: 199 }, layoutPanes: { folders: 260, list: 360 },
      brainCompose: { ccByDomain: { "bad": [] } }, onboarding: { status: "wrong", step: 1 },
      changelogSeen: "1.2.3 invalid", translateTargetLanguage: "ES", mailNotificationPreview: "bad" }),
    JSON.stringify({ sidebarCollapsedFolders: folders, sidebarAccountFoldersExpanded: Object.fromEntries(
      Object.keys(folders).map(key => [key, true])) }),
  ]) {
    file("settings.json", body);
    const values = Object.fromEntries(gets.map(([, channel, key]) => [key, settings.answer(channel)]));
    assert.equal(settings.syncHorizonDays(), values.syncHorizonDays);
    assert.deepEqual(settings.notificationPreferences(), { enabled: values.mailNotificationsEnabled, preview: values.mailNotificationPreview });
    compare({ op: "settings", file: body }, values);
  }
  file("settings.json", null);
  const accountId = "a".repeat(255);
  settings.answer("morrow:configSetAutoLoadRemoteImages", [false]);
  settings.answer("morrow:configSetOnboarding", [{ status: "active", step: 4, accountId: accountId + "😀" }]);
  const body = fs.readFileSync(path.join(dir, "settings.json"), "utf8");
  const values = Object.fromEntries(gets.map(([, channel, key]) => [key, settings.answer(channel)]));
  assert.match(body, /\\ud83d/i);
  assert.equal(values.remoteImages, false);
  assert.deepEqual(values.onboarding, { status: "active", step: 4, accountId: accountId + "\uD83D" });
  // Rust strings represent the unpaired UTF-16 unit as U+FFFD.
  values.onboarding.accountId = accountId + "\uFFFD";
  compare({ op: "settings", file: body }, values);

  for (const [shellFile, readerFile, shellPatch, readerPatch] of [
    [null, null, { width: 901, fullscreen: true }, { x: 40, y: -30, width: 960, height: 760, zoomLevel: 8 }],
    ["{", "null", { width: "0x300", height: [480], x: "-0.5", y: "0x10", zoomLevel: -2.125 }, ["ignored"]],
    ['{"x":-5,"y":6,"maximized":true,"zoomLevel":2}', '{"width":900,"height":700,"x":29,"y":30,"fullscreen":true}',
      { width: 639.49, height: 480, y: "", zoomLevel: 9.88 }, { y: 100001, width: null, height: 15999.8, maximized: true }],
    ["[]", '{"x":[],"y":false,"width":16001,"height":true}', null, { x: " \uFEFF ", width: "640.5" }],
  ]) {
    file("window-state.json", shellFile);
    file("reader-window-state.json", readerFile);
    const before = { shell: shell.read(), reader: reader.read() };
    const shellUpdate = shell.update(shellPatch);
    assert.deepEqual(reader.read(), before.reader);
    const readerUpdate = reader.update(readerPatch);
    assert.deepEqual(shell.read(), jsonValue(shellUpdate));
    assert.deepEqual(reader.read(), jsonValue(readerUpdate));
    compare({ op: "windows", shell: shellFile, reader: readerFile, shellPatch, readerPatch },
      { ...before, shellUpdate, readerUpdate });
  }
  const display = (x, y, width, height) => ({ workArea: { x, y, width, height } });
  const first = display(0, 0, 800, 600);
  const second = display(-900, 0, 900, 900);
  for (const [saved, displays, fallback, platform = "win32"] of [
    [{ x: -500, y: 80, width: 1200, height: 500, maximized: true }, [first, second]],
    [{ x: -60, y: 80, width: 1600, height: 1000, fullscreen: true, zoomLevel: 5.579 }, [first, second]],
    [{ x: 754, y: 5, width: 640, height: 480 }, [first]],
    [{ x: 752, y: 552, width: 640, height: 480 }, [first]],
    [{ x: -9800, y: 10 }, [first, second]],
    [{ x: null, y: null }, [null, {}, display(0, 0, 510, 400)], { width: 960, height: 760 }],
    [{}, [], { width: 960, height: 760 }, "darwin"],
    [null, null, undefined, "linux"],
    [{ x: -20, y: 7, width: 640, height: 480 }, [display("-50", "0", "700", "500")]],
  ]) {
    const placed = shell.place(saved, displays, fallback);
    compare({ op: "placement", saved, displays, fallback, platform }, { placed, minimum: shell.shellMinimumSize(placed.bounds, platform) });
  }
}

function cron() {
  const api = require("../host/cron");
  for (const [expr, iso, dst = false] of [
    [" \uFEFF*/15 \t 9-17/2  *  1,12  1-5 ", "2026-12-04T09:15:23.456Z"],
    ["0 10 13 * 7", "2026-12-06T10:00:00Z"], ["0 10 13 * 0", "2026-12-13T10:00:00Z"],
    ["0 10 31 * 7", "2026-12-06T10:00:00Z"], ["0 10 1 * 1", "2026-12-01T10:00:00Z"],
    ["5 6 */2 12 7", "2026-12-06T06:05:00Z"], ["5 6 */2,2 12 */7", "2026-12-06T06:05:00Z"],
    ["*/99999999999999999999999 * * * 0-7/7", "2026-12-06T06:00:00Z"],
    ["59 23 31 2 *", "2026-12-01T10:00:00Z"], ["0 0 29 2 *", "2027-03-01T00:00:00Z"],
    ["", ""], ["* * * * *", "invalid"], ["60 1 * * *", ""], ["1/2 * * * *", ""],
    ["*/0 * * * *", ""], ["*,1 * * * *", ""], ["1,,2 * * * *", ""], ["1 2 3 4 8", ""],
    ["0 2 * * *", "2026-03-08T06:59:59Z", true], ["30 1 * * *", "2026-11-01T05:35:00Z", true],
    ["30 1 * * *", "2026-11-01T06:15:30Z", true], ["0 3 * * *", "2026-03-08T06:59:00Z", true],
  ]) {
    process.env.TZ = dst ? "America/New_York" : "UTC";
    const from = new Date(iso);
    compare({ op: "cron", expr, from: from.getTime(), zone: dst ? "EST5EDT,M3.2.0,M11.1.0" : undefined },
      { parsed: api.parseCron(expr), matches: api.cronMatches(expr, from), next: api.nextCron(expr, from)?.getTime() ?? null });
  }
}

const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};
const flush = () => new Promise(resolve => setImmediate(resolve));

async function quitting() {
  const timers = [];
  const api = host("quit-scheduled", {}, { setTimeout(callback) { timers.push(callback); } });
  const rows = [null, { status: "failed" }, { subject: "  ", status: "sending", sendAt: "2026-12-05T12:00:00Z" },
    { subject: " Fixture ", sendAt: "invalid" }, ...Array.from({ length: 4 }, (_, i) => ({ subject: "message " + i }))];
  for (const input of [undefined, [], rows, rows.slice(0, 3), [{ subject: 12, sendAt: 1 }]]) {
    const prompt = input === undefined ? api.uncertainPrompt() : api.quitPrompt(input, date => date.toISOString());
    const observed = prompt && {
      count: prompt.count, hidden: prompt.hidden, uncertain: prompt.uncertain === true,
      items: prompt.items.map(({ time, ...item }) => item),
    };
    compare({ op: "prompt", rows: input }, observed);
  }

  async function scenario(platform, steps) {
    let trace = [], choice, cleanup, beforeExit, signal, list = rows, failQuit = false;
    const failure = new Error("synthetic failure");
    const aborted = new Error("synthetic abort");
    const controller = api.createQuitController({
      platform, listRows() { if (list === null) throw failure; return list; }, format: date => date.toISOString(),
      requestChoice() { trace.push("prompt"); choice = deferred(); return choice.promise; },
      cleanup(options) {
        trace.push(options?.forUpdate ? "cleanupForUpdate" : "cleanup");
        cleanup = deferred(); return cleanup.promise;
      },
      quitApp() { trace.push("quitApp"); if (failQuit) throw failure; },
    });
    const outcomes = [];
    const commands = [];
    for (const step of steps) {
      const events = Array.isArray(step) ? step : [step];
      commands.push(events);
      for (const event of events) {
        if (event.warning !== undefined) list = event.warning === "error" ? null : event.warning ? rows : [];
        switch (event.action) {
          case "close":
          case "beforeQuit": {
            const method = event.action === "close" ? "onClose" : "onBeforeQuit";
            let prevented = false;
            const result = controller[method]({ preventDefault() { prevented = true; } });
            trace.push([event.action, result, prevented]);
            break;
          }
          case "ordinaryChoice":
          case "updateChoice":
            if (event.aborted && !signal.signal.aborted) signal.abort(aborted);
            choice.resolve(event.quit ? "quit" : "stay");
            break;
          case "ordinaryCleanupFinished":
            cleanup.reject(failure);
            await flush();
            assert.equal(timers.length, 1);
            timers.shift()();
            break;
          case "startUpdate": {
            const attempt = new AbortController();
            const previous = signal;
            if (event.aborted) attempt.abort(aborted);
            if (!event.busy) signal = attempt;
            controller.requestUpdateQuit({ signal: attempt.signal, beforeExit() {
              trace.push("beforeExit");
              beforeExit = deferred();
              return beforeExit.promise;
            } }).then(quit => trace.push(quit ? "updated" : "stayed"), error => {
              if (error === aborted) trace.push("aborted");
              else if (error === failure) trace.push("failed");
              else {
                assert.equal(error.message, "A quit request is already in progress.");
                assert.equal(signal, previous);
                trace.push("busy");
              }
            });
            break;
          }
          case "abortUpdatePrompt": signal.abort(aborted); break;
          case "updateCleanupFinished":
          case "updateBeforeExitFinished": {
            if (event.aborted) signal.abort(aborted);
            failQuit = event.failQuit === true;
            const pending = event.action === "updateCleanupFinished" ? cleanup : beforeExit;
            if (event.ok) pending.resolve();
            else pending.reject(failure);
            break;
          }
          case "updateQuitFinished": break; // The host emits its result when quitApp returns.
          case "resumeUpdate": controller.resumeAfterUpdateQuit(); break;
          default: throw new Error(event.action);
        }
      }
      await flush();
      const { confirmed, cleaning, updateReady } = controller;
      outcomes.push({ trace, state: { confirmed, cleaning, updateReady } });
      trace = [];
    }
    compare({ op: "quit", platform, steps: commands.map(events => events.map(event => ({
      ...event, warning: Boolean(event.warning),
    }))) }, outcomes);
    assert.equal(timers.length, 0);
  }

  const event = (action, properties) => ({ action, ...properties });
  const close = warning => event("close", { warning });
  const before = warning => event("beforeQuit", { warning });
  const start = (warning, properties) => event("startUpdate", { warning, aborted: false, ...properties });
  const choice = (quit, aborted = false) => event("updateChoice", { quit, aborted });
  const clean = (ok = true, aborted = false) => event("updateCleanupFinished", { ok, aborted });
  const ready = (ok = true, aborted = false, failQuit = false) => event("updateBeforeExitFinished", { ok, aborted, failQuit });
  const finish = ok => event("updateQuitFinished", { ok });
  const resume = event("resumeUpdate");
  const done = event("ordinaryCleanupFinished");
  await scenario("darwin", [
    close(true), before("error"), close(true), start(true, { busy: true }),
    event("ordinaryChoice", { quit: false }), close(true), before(true), event("ordinaryChoice", { quit: true }),
    close(true), before(true), before(true), close(false), done, before(true), close(true),
  ]);
  await scenario("win32", [close(false), close(true), close(true), before(false),
    event("ordinaryChoice", { quit: true }), done, resume, close(true)]);
  await scenario("darwin", [
    start(true, { aborted: true }), start(true), close(false), before(false), choice(false),
    start(true), event("abortUpdatePrompt"), start(false, { busy: true }), choice(true, true), close(true),
    start(false), close(false), clean(true, true), close(true),
    start(false), clean(false), start(false), clean(), ready(true, true), close(true),
    start(false), clean(), ready(false), start(false), clean(), [ready(true, false, true), finish(false)], close(true),
    start(true), choice(true), before(true), clean(), [ready(), finish(true)], before(true), close(true),
    resume, close(true), before(false), done,
  ]);
}

function diagnostics(dir) {
  const realIpc = require("../host/ipc-diagnostics");
  const preload = source("renderer/preload.js");
  const events = [
    { type: "ipc", kind: "send", channel: "mail:listFromCache", argc: 2 },
    { type: "ipc", kind: "send", channel: "mail:listFromCache", argc: 9 },
    { type: "ipc", kind: "unexpected", channel: "mail:listFromCache", argc: 1000001 },
    { type: "ipc", kind: "send", channel: "mail:private@example.invalid", argc: 0 },
    { type: "ipc", kind: "send", channel: "mail:unlisted", argc: 4 },
    { type: "ipc", kind: "invoke", channel: 123, argc: "2" },
    { type: "ipc", kind: "invoke", channel: "mail:openEmail", argc: 1000000 },
    ...[[1, 0], [2, 10000000], [3, 10000001], [4, -1], ["2", 1.1], [null, 0]].map(([level, line]) => ({ type: "console", level, line })),
    ...[-65535, 65535, -65536, "42", 1.2].map(code => ({ type: "loadFailure", code })),
  ];
  const missingIpc = host("ipc-diagnostics", {
    path, fs: { ...fs, readFileSync() { throw new Error("missing preload"); } },
  });
  for (const [api, preloadSource] of [[realIpc, preload], [missingIpc, null]]) {
    const file = path.join(dir, "ipc.log");
    fs.rmSync(file, { force: true });
    const ipc = api.createDiagnostics(file);
    const contents = new EventEmitter(), error = [], note = [];
    api.attachRendererDiagnostics(contents, ipc, {
      error: line => error.push(line),
      note: (source, line) => { assert.equal(source, "console"); note.push(line); },
    });
    for (const event of events) {
      if (event.type === "ipc") ipc.ipc(event.kind, event.channel, event.argc);
      else if (event.type === "console") contents.emit("console-message", {}, event.level, "secret-message", event.line, "secret-source");
      else contents.emit("did-fail-load", {}, event.code, "secret-description", "secret-url");
    }
    const lines = fs.readFileSync(file, "utf8").trimEnd().split("\n");
    assert.ok(lines.every(line => !line.includes("secret") && !line.includes("example.invalid")));
    if (preloadSource) assert.ok(lines.includes("send mail:listFromCache argc=2"));
    compare({ op: "ipc", source: preloadSource, events }, { lines, error, note });
  }

  const stages = [
    ["db.search", 50], ["db.search", 50.001], ["startup.mail", 0], ["db.search", 100],
    ["db.search", 100.001], ["db.search", 100.129], ["private@example.invalid", 70], ["db.search", -1],
    ["db.search", null], ["db.search", "10"], ["ipc.other", 4, 1_000_001],
  ].map(([stage, duration, repeat]) => ({ type: "stage", stage, duration, repeat }));
  const knownIpc = ["mail:listFromCache", "mail:listFromCacheAggregate", "mail:listWindowRead", "mail:loadMoreAggregate",
    "mail:openEmail", "mail:readEmail", "mail:readCachedBody", "mail:listThreadMessages", "mail:getLocalThreadMembers",
    "mail:listFromNetwork", "mail:synthetic@example.invalid"];
  const snapshot = reset => ({ type: "snapshot", reset });
  const samples = [...knownIpc.map((channel, index) => ({ type: "ipc", channel, duration: index + 0.125 })),
    ...stages, snapshot(false), snapshot(true), snapshot(false), stages[0], snapshot(false)];
  const perf = require("../host/performance-diagnostics");
  for (const enabled of [true, false]) {
    let clock = 0;
    const recorder = perf.createRecorder({ enabled, now: () => clock });
    const snapshots = [];
    for (const event of samples) {
      if (event.type === "snapshot") snapshots.push(recorder.snapshot(event.reset));
      else if (event.type === "ipc") recorder.ipc(event.channel, () => { clock += event.duration; });
      else for (let i = 0; i < (event.repeat ?? 1); i++) recorder.record(event.stage, event.duration);
    }
    compare({ op: "performance", enabled, events: samples }, snapshots);
  }
  let tick, reported;
  const monitor = { mean: 1635000, max: 40010000, percentile(n) { assert.equal(n, 99); return 20000000; },
    enable() {}, reset() {}, disable() {} };
  const api = host("performance-diagnostics", {
    "node:perf_hooks": { monitorEventLoopDelay(options) { assert.equal(options.resolution, 20); return monitor; } },
    "./debug-log": { note(key, data) { assert.equal(key, "performance"); reported = JSON.parse(data); } },
  }, { process: { env: { MORROW_PERF: "1" } }, setInterval(callback) { tick = callback; return { unref() {} }; }, clearInterval() {} });
  for (const [stage, event] of [["startup.mail", "complete"], ["ipc.other", "cancelled"], ["secret", "start"], ["db.search", "secret"]]) {
    reported = null;
    api.phase(stage, event);
    compare({ op: "phase", enabled: true, stage, event }, reported);
  }
  api.startMonitoring(data => { reported = JSON.parse(data); });
  tick();
  api.stopMonitoring();
  compare({ op: "eventLoop", mean: monitor.mean, p99: monitor.percentile(99), max: monitor.max }, reported);
}

function windowModules() {
  const rwMod = { exports: {} };
  vm.runInNewContext(`${source("host/reader-window.js")}\nmodule.exports.readerPairBounds = readerPairBounds;`, {
    module: rwMod,
    require: key => (key === "./window-state" ? require("../host/window-state") : key === "./reader-window-state" ? require("../host/reader-window-state") : {}),
  }, { filename: "host/reader-window.js" });
  const rw = rwMod.exports;
  const cw = require("../host/compose-window");
  const tw = require("../host/translate-window");

  const displays = [{ workArea: { x: 0, y: 0, width: 1600, height: 1000 } }];
  for (const [subject, seed, parent, index, saved, bounds, originShift, pairLeft, pairRight, pairArea] of [
    [
      "  Quarterly Report \u00a0 ",
      { accountId: "acc-1", messageId: "msg-1", keepUnread: true },
      { x: 100, y: 80 },
      2,
      { x: 120, y: 90, width: 980, height: 780 },
      { x: 176, y: 146, width: 980, height: 780 },
      56,
      { x: 20, y: 30, width: 960, height: 760 },
      { x: 500, y: 40, width: 900, height: 720 },
      { x: 0, y: 0, width: 1400, height: 800 },
    ],
    [
      "",
      { accountId: "", messageId: "msg-1" },
      null,
      7,
      { x: null, y: "", width: 700 },
      { x: "bad", y: 10, width: 700, height: 500 },
      0,
      { x: 0, y: 0, width: 800, height: 600 },
      { x: 100, y: 0, width: 800, height: 600 },
      { x: 0, y: 0, width: 1200, height: 800 },
    ],
  ]) {
    let seedOut;
    try { seedOut = { ok: true, seed: rw.sanitizeReaderSeed(seed) }; }
    catch (err) { seedOut = { ok: false, error: err.message }; }
    compare({
      op: "readerWindow", subject, seed, parent, index, saved, displays, bounds, originShift,
      pairLeft, pairRight, pairArea,
    }, {
      title: rw.readerWindowTitle(subject),
      seed: seedOut,
      bounds: rw.readerWindowBounds(parent, index, saved, displays),
      canonical: rw.canonicalReaderBounds(bounds, originShift),
      pair: rw.readerPairBounds(pairLeft, pairRight, pairArea),
    });
  }

  for (const [seed, parent, index, workArea] of [
    [{ title: "  Follow up  ", to: ["a@example.invalid"] }, { x: 40, y: 50 }, 1, { x: 0, y: 0, width: 1280, height: 900 }],
    [null, null, 0, { x: 0, y: 0, width: 1000, height: 700 }],
    [["not-an-object"], null, 0, null],
  ]) {
    let seedOut;
    try { seedOut = { ok: true, seed: cw.sanitizeComposeSeed(seed) }; }
    catch (err) { seedOut = { ok: false, error: err.message }; }
    compare({ op: "composeWindow", seed, parent, index, workArea }, {
      title: cw.composeWindowTitle(seed),
      seed: seedOut,
      bounds: cw.composeWindowBounds(parent, index, workArea),
    });
  }

  const translateSeed = {
    reqId: "tr-1",
    subject: "Hello\n\tWorld",
    language: "zh-Hant",
    original: "Line 1\nLine 2\u0007",
    nodeIds: ["n1", "n1", "n2"],
  };
  const cleanTSeed = tw.sanitizeTranslateSeed(translateSeed);
  const rec = {
    seq: 1, reqId: cleanTSeed.reqId, subject: cleanTSeed.subject, language: cleanTSeed.language,
    original: cleanTSeed.original, nodeIds: cleanTSeed.nodeIds, texts: {}, translated: "", error: "",
    pending: true, current: 0, total: cleanTSeed.nodeIds.length,
  };
  const events = [
    { reqId: "tr-1", type: "progress", current: 1, total: 2 },
    { reqId: "tr-1", type: "node", nodeId: "n1", status: "success", translatedText: "第一段" },
    { reqId: "tr-1", type: "node", nodeId: "n2", status: "success", translatedText: null, error: "Node failed" },
    { reqId: "tr-1", type: "node", nodeId: "n2", status: "success", translatedText: "第二段" },
    { reqId: "tr-1", type: "done" },
  ];
  const snapshots = [tw.publicSnapshot(rec)];
  for (const ev of events) {
    tw.applyTranslateEvent(rec, ev);
    snapshots.push({
      title: tw.translateWindowTitle(rec.subject, rec.language),
      snapshot: tw.publicSnapshot(rec),
    });
  }
  compare({
    op: "translateWindow",
    subject: translateSeed.subject,
    language: translateSeed.language,
    seed: translateSeed,
    parent: { x: 10, y: 20 },
    index: 3,
    events,
  }, {
    title: tw.translateWindowTitle(translateSeed.subject, translateSeed.language),
    seed: { ok: true, seed: cleanTSeed },
    bounds: tw.translateWindowBounds({ x: 10, y: 20 }, 3),
    snapshots,
  });
}

function tableAndChecklist() {
  const { createCopyMailListTable } = require("../host/mail-list-table");
  for (const rows of [
    [
      {
        from: "\u200b=CMD()",
        subject: "Line1\nLine2 \"Quote\"",
        received: "2026-12-05T12:00:00Z",
        link: { accountId: "a1", messageId: "m1", bodyEpoch: 2 },
      },
      {
        from: "＋Danger",
        subject: "Normal",
        received: 1764936000000,
        link: { accountId: "a1", messageId: "m2", bodyEpoch: -1 },
      },
    ],
    [],
    [{ from: 123, subject: "bad" }],
  ]) {
    let written = null;
    const handler = createCopyMailListTable({
      allowed: () => true,
      mint: target => `morrow-message://open/v1/${target.accountId}/${target.messageId}/${target.bodyEpoch}`,
      canOpenLinks: () => true,
      writeText: value => { written = value; },
    });
    const reply = handler({}, rows);
    compare({ op: "mailListTable", rows }, { reply, text: written });
  }

  const { readerChecklist } = require("../host/mail/reader-checklist");
  let nextIdx = 0;
  let stored = [];
  const fakeDb = {
    messageById: id => ({ id, account_id: "a1", gmail_id: "g1", is_draft: 0, draft_pending: 0, body_complete: 1 }),
    accountById: () => ({ id: "a1" }),
    readerChecklistItems: (_owner, limit) => stored.slice(0, limit),
    addReaderChecklistItem: (_owner, _id, text) => {
      nextIdx += 1;
      stored.push({ item_id: `00000000-0000-4000-8000-${String(nextIdx).padStart(12, "0")}`, excerpt: text, done: 0 });
    },
    setReaderChecklistItem: (_owner, id, done) => {
      stored = stored.map(row => (row.item_id === id ? { ...row, done: done ? 1 : 0 } : row));
    },
    removeReaderChecklistItem: (_owner, id) => {
      stored = stored.filter(row => row.item_id !== id);
    },
  };
  const actions = [
    { action: "list" },
    { action: "add", text: "  Check invoice  " },
    { action: "add", text: "Check invoice" },
    { action: "set", id: "00000000-0000-4000-8000-000000000001", done: true },
    { action: "remove", id: "00000000-0000-4000-8000-000000000001" },
    { action: "add", text: "" },
    { action: "bogus" },
  ];
  const outcomes = actions.map(params => {
    try {
      return { ok: true, items: readerChecklist(fakeDb, { accountId: "a1", messageId: "m1", bodyEpoch: 0 }, params, () => 0) };
    } catch (err) {
      return { ok: false, message: err.message };
    }
  });
  compare({ op: "privateChecklist", actions }, outcomes);
}

async function main() {
  const target = path.join(crate, "target");
  fs.mkdirSync(target, { recursive: true });
  const dir = fs.mkdtempSync(path.join(target, "desktop-parity-"));
  process.env.MORROW_USER_DATA = dir;
  try {
    paths();
    stores(dir);
    cron();
    diagnostics(dir);
    windowModules();
    tableAndChecklist();
    await quitting();
    const result = spawnSync(process.env.CARGO || "cargo", [
      "run", "--locked", "--offline", "--quiet", "--manifest-path", path.join(crate, "Cargo.toml"), "--example", "parity",
    ], { input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 8 * 1024 * 1024, timeout: 90_000 });
    if (result.error) throw result.error;
    assert.equal(result.status, 0, result.stderr);
    const actual = JSON.parse(result.stdout);
    assert.equal(actual.length, expected.length);
    for (const [index, value] of actual.entries()) {
      assert.deepEqual(jsonValue(value), jsonValue(expected[index]), `${requests[index].op} fixture ${index + 1}`);
    }
    console.log(`Matched ${actual.length} Morrow desktop host fixtures.`);
    const unit = spawnSync(process.env.CARGO || "cargo", [
      "test", "--locked", "--offline", "--manifest-path", path.join(crate, "Cargo.toml"),
    ], { cwd: root, stdio: "inherit", timeout: 120_000 });
    if (unit.error) throw unit.error;
    assert.equal(unit.status, 0, "desktop-runtime unit tests failed");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
