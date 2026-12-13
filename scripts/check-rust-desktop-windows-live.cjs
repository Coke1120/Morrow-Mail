"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");
const crate = "rust/desktop-windows";
const manifest = path.join(crate, "Cargo.toml");
const entry = "https://morrow.localhost/renderer/index.html";
const preload = ["rust/desktop-fixture/events.js", "rust/desktop-windows/src/preload.js"]
  .map(file => fs.readFileSync(path.join(root, file), "utf8")).join("\n");

function run(file, args, extraEnv = process.env, timeout = 120_000) {
  const result = spawnSync(file, args, { cwd: root, env: extraEnv, stdio: "inherit", timeout });
  assert.ifError(result.error);
  assert.equal(result.status, 0, [file, ...args].join(" "));
}

function sha256(file) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function loadLivePreload(href, { reply } = {}) {
  const sent = [];
  const listeners = new Map();
  const calls = [];
  const window = {
    ipc: {
      postMessage(message) {
        const [id, body] = JSON.parse(message);
        const request = JSON.parse(body);
        if (id === null) {
          sent.push(request);
          return;
        }
        calls.push({ id, ...request });
        if (id && reply) window.__morrowFixtureReply(id, reply(request));
      },
    },
    addEventListener(name, callback) {
      if (!listeners.has(name)) listeners.set(name, []);
      listeners.get(name).push(callback);
    },
    dispatchEvent(name) {
      for (const cb of listeners.get(name) || []) cb();
      return true;
    },
  };
  window.top = window;
  vm.runInNewContext(preload, {
    window, location: { href }, TextEncoder, reportError: assert.fail,
  });
  return { window, calls, sent };
}

async function checkLivePreload() {
  const { window, calls, sent } = loadLivePreload(entry, { reply: () => ({ value: true }) });
  assert.ok(Object.isFrozen(window.morrow));
  assert.equal(typeof window.__morrowLiveTranslateEvent, "function");
  assert.equal(typeof window.__morrowLiveDraftWriteEvent, "function");
  assert.equal(typeof window.__morrowLiveUpdateState, "function");
  assert.equal(typeof window.__morrowLiveUpdatePrepareForInstall, "function");
  assert.equal(typeof window.__morrowLiveUpdateResume, "function");

  const received = [];
  const offTr = window.morrow.on("mail:translate:event", data => received.push(["tr", data]));
  const offDraft = window.morrow.on("aiDraftWrite:event", data => received.push(["draft", data]));
  const offUpd = window.morrow.on("host:updateState", data => received.push(["upd", data]));
  window.__morrowLiveTranslateEvent({ reqId: "tr-1", type: "progress" });
  window.__morrowLiveDraftWriteEvent({ reqId: "d-1", type: "error" });
  window.__morrowLiveUpdateState({ platform: "win32", installing: false });
  offTr();
  window.__morrowLiveTranslateEvent({ reqId: "tr-1", type: "done" });
  window.__morrowLiveDraftWriteEvent({ reqId: "d-1", type: "done" });
  window.dispatchEvent("pagehide");
  window.__morrowLiveDraftWriteEvent({ reqId: "d-1", type: "after-hide" });
  window.__morrowLiveUpdateState({ platform: "win32", installing: true });
  offDraft();
  offUpd();

  assert.deepEqual(received, [
    ["tr", { reqId: "tr-1", type: "progress" }],
    ["draft", { reqId: "d-1", type: "error" }],
    ["upd", { platform: "win32", installing: false }],
    ["draft", { reqId: "d-1", type: "done" }],
  ]);

  // Verify 15 dedicated renderer methods (including openEmailForReader injecting bindReaderLocalLink)
  for (const method of [
    "reportUpdateReady", "replyUpdatePreparation", "replyQuitScheduledShown", "replyQuitScheduled",
    "openComposeWindow", "pullComposeSeed", "allowComposeClose", "setComposeTitle",
    "openReaderWindow", "openEmailForReader", "pullReaderSeed", "arrangeReaderPair",
    "openTranslateWindow", "pullTranslateSeed", "reportTranslate",
  ]) {
    assert.equal(typeof window.morrow[method], "function", `Missing window.morrow.${method}`);
  }
  await window.morrow.openEmailForReader({ accountId: "syn-live", emailId: "msg-1" });
  assert.deepEqual(calls.at(-1).payload, {
    accountId: "syn-live", emailId: "msg-1", bindReaderLocalLink: true,
  });

  window.morrow.reportUpdateReady();
  window.morrow.replyUpdatePreparation({ nonce: "n-1", ok: true });
  window.morrow.replyQuitScheduledShown({ nonce: "q-1" });
  window.morrow.replyQuitScheduled({ nonce: "q-1", choice: "quit" });
  assert.deepEqual(sent, [
    { operation: "navigate" },
    { operation: "send", channel: "host:updateStartupReady" },
    { operation: "send", channel: "host:updatePrepared", payload: { nonce: "n-1", ok: true } },
    { operation: "send", channel: "app:quitScheduledShown", payload: { nonce: "q-1" } },
    { operation: "send", channel: "app:quitScheduledChoice", payload: { nonce: "q-1", choice: "quit" } },
  ]);

  // Verify unified 27-channel EventBus batch delivery and navigation cleanup
  const subDoc = loadLivePreload(entry, { reply: () => ({ value: { subscriptionId: 7 } }) });
  const brainEvents = [];
  const offBrain = subDoc.window.morrow.on("emailBrain:scheduleFired", d => brainEvents.push(d));
  subDoc.window.__morrowDeliverEvents([{ subscriptionId: 7, channel: "emailBrain:scheduleFired", payload: { id: "s1" } }]);
  offBrain();
  subDoc.window.__morrowDeliverEvents([{ subscriptionId: 7, channel: "emailBrain:scheduleFired", payload: { id: "s2" } }]);
  assert.deepEqual(brainEvents, [{ id: "s1" }]);

  // Verify per-channel reference counting prevents N^2 duplicate upstream subscriptions
  const refDoc = loadLivePreload(entry, { reply: () => ({ value: { subscriptionId: 9 } }) });
  const aEvents = [], bEvents = [];
  const offA = refDoc.window.morrow.on("host:updatePrepareForInstall", d => aEvents.push(d));
  const offB = refDoc.window.morrow.on("host:updatePrepareForInstall", d => bEvents.push(d));
  await Promise.resolve();
  assert.equal(refDoc.calls.filter(c => c.operation === "subscribe" && c.channel === "host:updatePrepareForInstall").length, 1);
  refDoc.window.__morrowDeliverEvents([{ subscriptionId: 9, channel: "host:updatePrepareForInstall", payload: { nonce: "n1" } }]);
  assert.deepEqual(aEvents, [{ nonce: "n1" }]);
  assert.deepEqual(bEvents, [{ nonce: "n1" }]);
  offA();
  assert.equal(refDoc.sent.filter(s => s.operation === "unsubscribe").length, 0);
  offB();
  assert.deepEqual(refDoc.sent.filter(s => s.operation === "unsubscribe"), [{ operation: "unsubscribe", subscriptionId: 9 }]);

  // Verify ai-setup.html exposes isolated window.aiSetup (15 methods) without window.morrow
  const setupDoc = loadLivePreload("https://morrow.localhost/renderer/ai-setup.html", { reply: () => ({ value: true }) });
  assert.equal(setupDoc.window.morrow, undefined);
  assert.equal(setupDoc.window.receiptPdf, undefined);
  assert.ok(Object.isFrozen(setupDoc.window.aiSetup));
  for (const method of [
    "get", "save", "test", "listModels", "consentStatus", "consentGrant", "consentRevoke",
    "chatgptStatus", "chatgptStart", "chatgptCallback", "chatgptCancel", "chatgptSignOut",
    "chatgptSelect", "chatgptPreferences", "chatgptResumeUsage",
  ]) {
    assert.equal(typeof setupDoc.window.aiSetup[method], "function", `Missing window.aiSetup.${method}`);
  }
  const legacySetupDoc = loadLivePreload("https://morrow.localhost/host/ai-setup.html", { reply: () => ({ value: true }) });
  assert.equal(legacySetupDoc.window.aiSetup, undefined);
  assert.equal(legacySetupDoc.window.morrow, undefined);
  assert.equal(legacySetupDoc.window.receiptPdf, undefined);

  // >4KB large-request admission + 32MB transport ceiling
  for (const [channel, payload] of [
    ["mail:translateStart", { reqId: "tr-big", targetLanguage: "en", nodes: [{ node_id: "n1", text: "a".repeat(10_000) }] }],
    ["compose:translateSelection", { action: "prepare", text: "b".repeat(10_000), source: "auto", target: "en" }],
    ["aiDraftWrite:start", { reqId: "d-big", body: { mode: "custom", user_prompt: "c".repeat(10_000) } }],
    ["mail-list:copyAsTable", [{ from: "a", subject: "d".repeat(10_000) }]],
  ]) {
    const before = calls.length;
    assert.equal(await window.morrow.invoke(channel, payload), true);
    assert.equal(calls.length, before + 1);
  }
  await assert.rejects(
    window.morrow.invoke("mail:translateStart", "x".repeat(32_000_000)),
    /Invalid bridge request/,
  );

  const liveSmoke = fs.readFileSync(path.join(root, crate, "src", "live-smoke.js"), "utf8");
  new vm.Script(`(async () => {\n${liveSmoke}\n})`);
  console.log("Windows live preload contract passed");
}

function minimalZipBytes() {
  const name = Buffer.from("hello.txt", "utf8");
  const local = Buffer.alloc(30 + name.length);
  local.writeUInt32LE(0x04034b50, 0);
  local.writeUInt16LE(20, 4);
  local.writeUInt16LE(0x0800, 6);
  local.writeUInt16LE(name.length, 26);
  name.copy(local, 30);

  const cd = Buffer.alloc(46 + name.length);
  cd.writeUInt32LE(0x02014b50, 0);
  cd.writeUInt16LE(20, 4);
  cd.writeUInt16LE(20, 6);
  cd.writeUInt16LE(0x0800, 8);
  cd.writeUInt32LE(5, 24);
  cd.writeUInt16LE(name.length, 28);
  name.copy(cd, 46);

  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(1, 8);
  eocd.writeUInt16LE(1, 10);
  eocd.writeUInt32LE(cd.length, 12);
  eocd.writeUInt32LE(local.length, 16);
  return Buffer.concat([local, cd, eocd]);
}

function seedSyntheticProfile(mailDbPath, templatesDbPath) {
  const zipHex = minimalZipBytes().toString("hex");
  const py = `
import sqlite3, sys
mail_db, tpl_db, zip_hex = sys.argv[1], sys.argv[2], sys.argv[3]
db = sqlite3.connect(mail_db)
db.executescript("""
CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
INSERT INTO morrow_storage VALUES (1, '01234567-89ab-cdef-0123-456789abcdef', 1);
CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
INSERT INTO accounts VALUES ('syn-live', 'owner@example.invalid', 'Synthetic Live', 'custom');
INSERT INTO accounts VALUES ('syn-other', 'other@example.invalid', 'Other Account', 'custom');
CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
INSERT INTO folders VALUES ('syn-live', 'INBOX', 'Inbox', 'inbox');
INSERT INTO folders VALUES ('syn-live', 'Archive', 'Archive', 'archive');
INSERT INTO folders VALUES ('syn-other', 'INBOX', 'Inbox', 'inbox');
CREATE TABLE messages (
  id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
  from_addr TEXT, from_address TEXT, from_display_name TEXT,
  date_iso TEXT, date_source TEXT, list_sort_ts INTEGER, unread INTEGER,
  has_body INTEGER, body_complete INTEGER, body_warning TEXT,
  thread_id TEXT, snippet TEXT, text_body TEXT, html_body TEXT,
  to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
  is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT,
  list_unsubscribe_json TEXT
);
CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
CREATE TABLE zip_attachments (account_id TEXT, email_id TEXT, attachment_id TEXT, filename TEXT, data BLOB);
INSERT INTO messages VALUES (
  'msg-1', 'syn-live', 'INBOX', 'Quarterly Invoice — 東京 🌱',
  'alice@example.invalid', 'alice@example.invalid', 'Alice',
  '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
  'thr-live', 'Invoice attached', 'Please review invoice #42.\\nSecond line.', NULL,
  '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m1@example.invalid>', NULL, NULL
);
INSERT INTO messages VALUES (
  'msg-2', 'syn-live', 'Archive', 'Followup Notes 東京',
  'bob@example.invalid', 'bob@example.invalid', 'Bob',
  '2026-08-05T12:00:00Z', 'header', 1785931200000, 0, 1, 1, '',
  'thr-live', 'Archived body', 'Archived item body.', NULL,
  '["someone-else@example.invalid"]', '[]', '[]',
  '[{"id":"att-txt","filename":"notes.txt","size":11,"contentType":"text/plain"},{"id":"att-bat","filename":"script.bat","size":9,"contentType":"application/x-bat"},{"id":"att-lnk","filename":"shortcut.lnk","size":9,"contentType":"application/octet-stream"}]',
  0, 0, '<m2@example.invalid>', NULL,
  '{"urls":["https://unsubscribe.example.invalid/optout","mailto:leave@example.invalid?subject=Bye"],"oneClick":true}'
);
INSERT INTO messages VALUES (
  'msg-3', 'syn-live', 'INBOX', 'Incomplete Message',
  'carol@example.invalid', 'carol@example.invalid', 'Carol',
  '2026-07-15T09:00:00Z', 'header', 1784106000000, 1, 0, 0, '',
  NULL, '', '', NULL,
  '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m3@example.invalid>', NULL, NULL
);
INSERT INTO message_fts VALUES ('quarterly', 'msg-1', 'subject');
INSERT INTO message_fts VALUES ('invoice', 'msg-1', 'subject');
INSERT INTO message_fts VALUES ('東京', 'msg-1', 'subject');
INSERT INTO message_fts VALUES ('東京', 'msg-2', 'subject');
INSERT INTO message_fts VALUES ('followup', 'msg-2', 'subject');
""")
db.execute("INSERT INTO zip_attachments VALUES ('syn-live', 'msg-1', 'att-zip', 'bundle.zip', ?)", (bytes.fromhex(zip_hex),))
db.execute("INSERT INTO zip_attachments VALUES ('syn-live', 'msg-2', 'att-txt', 'notes.txt', ?)", (b"hello notes",))
db.execute("INSERT INTO zip_attachments VALUES ('syn-live', 'msg-2', 'att-bat', 'script.bat', ?)", (b"@echo off",))
db.execute("INSERT INTO zip_attachments VALUES ('syn-live', 'msg-2', 'att-lnk', 'shortcut.lnk', ?)", (b"fake-lnk!",))
db.commit()
db.close()

tdb = sqlite3.connect(tpl_db)
tdb.executescript("""
CREATE TABLE accounts (id TEXT PRIMARY KEY);
INSERT INTO accounts VALUES ('syn-live');
CREATE TABLE mail_templates (id TEXT PRIMARY KEY, account_id TEXT, name TEXT, subject TEXT, html_body TEXT);
INSERT INTO mail_templates VALUES ('tpl-1', 'syn-live', 'Greeting', 'Hello', '<p>Hi</p>');
""")
tdb.commit()
tdb.close()
`;
  const python = ["python3", "python"].find(candidate => {
    const probe = spawnSync(candidate, ["-c", "import sqlite3"], { stdio: "ignore" });
    return !probe.error && probe.status === 0;
  });
  assert.ok(python, "Expected python3 or python with sqlite3 support");
  execFileSync(python, ["-c", py, mailDbPath, templatesDbPath, zipHex], { stdio: "inherit" });
}

function hasWebView2() {
  if (process.env.WEBVIEW2_BROWSER_EXECUTABLE_FOLDER) return true;
  const client = "\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
  return ["HKLM\\SOFTWARE\\WOW6432Node", "HKCU\\SOFTWARE"].some(key => {
    const result = spawnSync("reg.exe", ["query", key + client, "/v", "pv"], { encoding: "utf8", timeout: 5_000 });
    assert.ifError(result.error);
    assert.ok(result.status === 0 || result.status === 1, "WebView2 registry query failed");
    const version = result.stdout.match(/\bpv\s+REG_SZ\s+(\d+(?:\.\d+){3})/i)?.[1];
    return result.status === 0 && !!version && version !== "0.0.0.0";
  });
}

function checkWindowsLive() {
  const target = "x86_64-pc-windows-msvc";
  const output = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-win-live-"));
  const env = { ...process.env, CARGO_TARGET_DIR: output };
  const binary = path.join(output, target, "debug", "morrow-desktop-windows.exe");
  const tempRoot = fs.realpathSync.native(os.tmpdir());
  const profile = fs.mkdtempSync(path.join(tempRoot, "morrow-dev-profile-"));
  const linkProfile = path.join(tempRoot, `morrow-dev-profile-link-${process.pid}`);

  try {
    run(process.execPath, ["scripts/check-boot-path/feature-catalog.js"], env);
    run("cargo", ["test", "--locked", "--target", target, "--manifest-path", manifest], env, 600_000);
    run("cargo", ["build", "--locked", "--target", target, "--manifest-path", manifest, "--bins"], env, 240_000);

    fs.writeFileSync(
      path.join(profile, "settings.json"),
      JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
      "utf8",
    );
    const mailDb = path.join(profile, "mail.sqlite");
    const templatesDb = path.join(profile, "templates.sqlite");
    seedSyntheticProfile(mailDb, templatesDb);
    const beforeMailSha = sha256(mailDb);
    const beforeTemplatesSha = sha256(templatesDb);

    // Refuse paths outside temp or junction/symlink profile directories.
    const badHome = spawnSync(binary, [root, "--live-profile", os.homedir(), "--smoke"], {
      cwd: root, env, encoding: "utf8",
    });
    assert.notEqual(badHome.status, 0, "Expected non-temp profile path to be rejected");

    fs.symlinkSync(profile, linkProfile, "junction");
    const badLink = spawnSync(binary, [root, "--live-profile", linkProfile, "--smoke"], {
      cwd: root, env, encoding: "utf8",
    });
    assert.notEqual(badLink.status, 0, "Expected junction profile path to be rejected");
    fs.rmSync(linkProfile, { recursive: true, force: true });

    if (hasWebView2()) {
      const canonProfile = fs.realpathSync.native(profile);
      const swapStaging = path.join(canonProfile, ".morrow-update-0.9.9");
      const swapBackup = path.join(swapStaging, "previous.app");
      const swapTarget = path.join(canonProfile, "app-target");
      fs.mkdirSync(swapBackup, { recursive: true });
      fs.writeFileSync(path.join(swapBackup, "sentinel.txt"), "restored-win-live", "utf8");
      fs.writeFileSync(
        path.join(swapStaging, "journal.json"),
        JSON.stringify({
          state: "swapping",
          version: "0.9.9",
          target: swapTarget,
          sha256: "0".repeat(64),
          size: 128,
        }),
        "utf8",
      );

      run(binary, [root, "--live-profile", profile, "--smoke"], env, 90_000);
      assert.equal(sha256(mailDb), beforeMailSha, "Synthetic mail.sqlite must remain untouched");
      assert.equal(sha256(templatesDb), beforeTemplatesSha, "Synthetic templates.sqlite must remain untouched");
      assert.equal(
        fs.readFileSync(path.join(swapTarget, "sentinel.txt"), "utf8"),
        "restored-win-live",
        "Interrupted swap backup was not restored on startup",
      );

      const savedSettings = JSON.parse(fs.readFileSync(path.join(profile, "settings.json"), "utf8"));
      assert.equal(savedSettings.theme, "dark");
      assert.equal(savedSettings.accent, "#112233");
      assert.equal(savedSettings.undoSendDelaySeconds, 15);
      assert.equal(savedSettings.translateTargetLanguage, "ja");

      const shellState = JSON.parse(fs.readFileSync(path.join(profile, "window-state.json"), "utf8"));
      assert.equal(shellState.width, 1040);
      assert.equal(shellState.height, 710);

      const readerState = JSON.parse(fs.readFileSync(path.join(profile, "reader-window-state.json"), "utf8"));
      assert.equal(readerState.width, 900);
      assert.equal(readerState.height, 680);

      // Exercise default live smoke path (without --live-profile) using isolated MORROW_USER_DATA + MORROW_MAIL_SECRETS=memory.
      const defaultProfile = fs.mkdtempSync(path.join(tempRoot, "morrow-default-live-"));
      const defaultLink = path.join(tempRoot, `morrow-default-live-link-${process.pid}`);
      try {
        fs.writeFileSync(
          path.join(defaultProfile, "settings.json"),
          JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
          "utf8",
        );
        const defaultMailDb = path.join(defaultProfile, "mail.sqlite");
        const defaultTemplatesDb = path.join(defaultProfile, "templates.sqlite");
        seedSyntheticProfile(defaultMailDb, defaultTemplatesDb);
        const beforeDefaultMailSha = sha256(defaultMailDb);
        const beforeDefaultTemplatesSha = sha256(defaultTemplatesDb);

        fs.symlinkSync(defaultProfile, defaultLink, "junction");
        const badDefaultLink = spawnSync(binary, [root, "--default-live-smoke"], {
          cwd: root,
          env: { ...env, MORROW_USER_DATA: defaultLink, MORROW_MAIL_SECRETS: "memory" },
          encoding: "utf8",
        });
        assert.notEqual(badDefaultLink.status, 0, "Expected junction MORROW_USER_DATA to be rejected");
        fs.rmSync(defaultLink, { recursive: true, force: true });

        const defaultCanon = fs.realpathSync.native(defaultProfile);
        const defaultSwapStaging = path.join(defaultCanon, ".morrow-update-0.9.9");
        const defaultSwapBackup = path.join(defaultSwapStaging, "previous.app");
        const defaultSwapTarget = path.join(defaultCanon, "app-target");
        fs.mkdirSync(defaultSwapBackup, { recursive: true });
        fs.writeFileSync(path.join(defaultSwapBackup, "sentinel.txt"), "restored-win-default-live", "utf8");
        fs.writeFileSync(
          path.join(defaultSwapStaging, "journal.json"),
          JSON.stringify({
            state: "swapping",
            version: "0.9.9",
            target: defaultSwapTarget,
            sha256: "0".repeat(64),
            size: 128,
          }),
          "utf8",
        );

        run(
          binary,
          [root, "--default-live-smoke"],
          {
            ...env,
            MORROW_USER_DATA: defaultProfile,
            MORROW_MAIL_DIR: defaultProfile,
            MORROW_AI_CONFIG_DIR: defaultProfile,
            MORROW_MAIL_SECRETS: "memory",
          },
          90_000,
        );
        assert.equal(sha256(defaultMailDb), beforeDefaultMailSha, "Default live smoke must leave mail.sqlite untouched");
        assert.equal(sha256(defaultTemplatesDb), beforeDefaultTemplatesSha, "Default live smoke must leave templates.sqlite untouched");
        assert.equal(
          fs.readFileSync(path.join(defaultSwapTarget, "sentinel.txt"), "utf8"),
          "restored-win-default-live",
          "Interrupted swap backup was not restored on default live startup",
        );
      } finally {
        if (fs.existsSync(defaultLink)) fs.rmSync(defaultLink, { recursive: true, force: true, maxRetries: 3 });
        fs.rmSync(defaultProfile, { recursive: true, force: true, maxRetries: 3 });
      }

      // Exercise legacy morrow-mail fallback via isolated fake APPDATA over shell-only Morrow Mail (with WebView2 UDF).
      const fakeAppData = fs.mkdtempSync(path.join(tempRoot, "morrow-fake-appdata-"));
      try {
        const standardDir = path.join(fakeAppData, "Morrow Mail");
        const legacyDir = path.join(fakeAppData, "morrow-mail");
        fs.mkdirSync(path.join(standardDir, "webview2-ebwebview"), { recursive: true });
        fs.writeFileSync(path.join(standardDir, "window-state.json"), JSON.stringify({ width: 900, height: 600 }), "utf8");
        fs.writeFileSync(path.join(standardDir, "morrow-instance.lock"), "999", "utf8");
        fs.mkdirSync(legacyDir, { recursive: true });
        fs.writeFileSync(
          path.join(legacyDir, "settings.json"),
          JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
          "utf8",
        );
        const legacyMailDb = path.join(legacyDir, "mail.sqlite");
        const legacyTemplatesDb = path.join(legacyDir, "templates.sqlite");
        seedSyntheticProfile(legacyMailDb, legacyTemplatesDb);
        const beforeLegacyMailSha = sha256(legacyMailDb);
        const beforeLegacyTemplatesSha = sha256(legacyTemplatesDb);

        const legacyCanon = fs.realpathSync.native(legacyDir);
        const legacySwapStaging = path.join(legacyCanon, ".morrow-update-0.9.9");
        const legacySwapBackup = path.join(legacySwapStaging, "previous.app");
        const legacySwapTarget = path.join(legacyCanon, "app-target");
        fs.mkdirSync(legacySwapBackup, { recursive: true });
        fs.writeFileSync(path.join(legacySwapBackup, "sentinel.txt"), "restored-win-legacy-live", "utf8");
        fs.writeFileSync(
          path.join(legacySwapStaging, "journal.json"),
          JSON.stringify({
            state: "swapping",
            version: "0.9.9",
            target: legacySwapTarget,
            sha256: "0".repeat(64),
            size: 128,
          }),
          "utf8",
        );

        const legacyEnv = { ...env, APPDATA: fakeAppData, MORROW_MAIL_SECRETS: "memory" };
        delete legacyEnv.MORROW_USER_DATA;
        delete legacyEnv.MORROW_MAIL_DIR;
        delete legacyEnv.MORROW_AI_CONFIG_DIR;
        delete legacyEnv.PORTABLE_EXECUTABLE_DIR;
        run(binary, [root, "--default-live-smoke"], legacyEnv, 90_000);

        assert.equal(sha256(legacyMailDb), beforeLegacyMailSha, "Fake-APPDATA default live smoke must leave mail.sqlite untouched");
        assert.equal(sha256(legacyTemplatesDb), beforeLegacyTemplatesSha, "Fake-APPDATA default live smoke must leave templates.sqlite untouched");
        assert.equal(
          fs.readFileSync(path.join(legacySwapTarget, "sentinel.txt"), "utf8"),
          "restored-win-legacy-live",
          "Interrupted swap backup was not restored on legacy default live startup",
        );
        const legacySettings = JSON.parse(fs.readFileSync(path.join(legacyDir, "settings.json"), "utf8"));
        assert.equal(legacySettings.theme, "dark", "Expected default live smoke to resolve legacy morrow-mail profile");
        assert.ok(!fs.existsSync(path.join(standardDir, "settings.json")), "Shell-only Morrow Mail must not receive settings.json");
      } finally {
        fs.rmSync(fakeAppData, { recursive: true, force: true, maxRetries: 3 });
      }
      console.log("Live non-credential Rust WebView2 check passed.");
    } else {
      console.log("WebView2 live smoke skipped: Evergreen Runtime is unavailable");
    }
  } finally {
    if (fs.existsSync(linkProfile)) fs.rmSync(linkProfile, { recursive: true, force: true });
    fs.rmSync(profile, { recursive: true, force: true, maxRetries: 3 });
    fs.rmSync(output, { recursive: true, force: true, maxRetries: 3 });
  }
}

checkLivePreload().then(() => {
  if (process.platform === "win32") {
    checkWindowsLive();
  } else {
    run("cargo", ["fmt", "--check", "--manifest-path", manifest]);
    run("cargo", ["test", "--locked", "--manifest-path", manifest]);
    console.log("Host Rust tests passed (WebView2 live launch requires Windows).");
  }
}).catch(error => {
  console.error(error);
  process.exitCode = 1;
});
