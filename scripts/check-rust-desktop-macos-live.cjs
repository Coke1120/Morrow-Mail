"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { createLocalMessageLinks } = require("./fixtures/rust-parity/local-message-link");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

assert.equal(process.platform, "darwin", "Run in a graphical macOS session");
assert.equal(process.arch, "arm64", "Run on macOS ARM64 with native Node.js");

const root = path.resolve(__dirname, "..");
const crate = "rust/desktop-macos";
const manifest = path.join(crate, "Cargo.toml");
const target = resolveTargetDir(root, crate);
const env = { ...process.env, CARGO_TARGET_DIR: target };
const binary = path.join(target, "debug", "morrow-desktop-macos");

function run(file, args, extraEnv = env) {
  return execFileSync(file, args, { cwd: root, env: extraEnv, stdio: "inherit" });
}

function runCaptured(file, args) {
  const result = spawnSync(file, args, { cwd: root, env, encoding: "utf8" });
  if (result.stdout) process.stdout.write(result.stdout);
  if (result.stderr) process.stderr.write(result.stderr);
  assert.equal(result.status, 0, `Command failed: ${file} ${args.join(" ")}`);
  return result;
}

function sha256(file) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function seedSyntheticMailbox(dbPath) {
  const py = `
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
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
  is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
);
CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
INSERT INTO messages VALUES (
  'msg-1', 'syn-live', 'INBOX', 'Quarterly Invoice — 東京 🌱',
  'alice@example.invalid', 'alice@example.invalid', 'Alice',
  '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
  'thr-live', 'Invoice attached', 'Please review invoice #42.\nSecond line.', NULL,
  '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m1@example.invalid>', NULL
);
INSERT INTO messages VALUES (
  'msg-2', 'syn-live', 'Archive', 'Followup Notes 東京',
  'bob@example.invalid', 'bob@example.invalid', 'Bob',
  '2026-08-05T12:00:00Z', 'header', 1785931200000, 0, 1, 1, '',
  'thr-live', 'Archived body', 'Archived item body.', NULL,
  '["someone-else@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m2@example.invalid>', NULL
);
INSERT INTO messages VALUES (
  'msg-3', 'syn-live', 'INBOX', 'Incomplete Message',
  'carol@example.invalid', 'carol@example.invalid', 'Carol',
  '2026-07-15T09:00:00Z', 'header', 1784106000000, 1, 0, 0, '',
  NULL, '', '', NULL,
  '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m3@example.invalid>', NULL
);
INSERT INTO message_fts VALUES ('quarterly', 'msg-1', 'subject');
INSERT INTO message_fts VALUES ('invoice', 'msg-1', 'subject');
INSERT INTO message_fts VALUES ('東京', 'msg-1', 'subject');
INSERT INTO message_fts VALUES ('東京', 'msg-2', 'subject');
INSERT INTO message_fts VALUES ('followup', 'msg-2', 'subject');
""")
db.commit()
db.close()
`;
  execFileSync("python3", ["-c", py, dbPath], { stdio: "inherit" });
}

function loadMacOsPreload(href, { reply } = {}) {
  const preload = ["rust/desktop-fixture/events.js", "rust/desktop-macos/src/preload.js"]
    .map(file => fs.readFileSync(path.join(root, file), "utf8")).join("\n");
  const listeners = new Map();
  const calls = [];
  const window = {
    webkit: {
      messageHandlers: {
        morrow: {
          postMessage(body) {
            calls.push(structuredClone(body));
            if (reply) return Promise.resolve(reply(body));
            return Promise.resolve(body?.operation === "subscribe" ? { subscriptionId: 7 } : true);
          },
        },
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
  vm.runInNewContext(preload, { window, location: { href }, reportError: assert.fail });
  return { window, calls };
}

async function checkMacOsPreload() {
  const entry = "morrow://local/renderer/index.html";
  const { window, calls } = loadMacOsPreload(entry);
  assert.ok(Object.isFrozen(window.morrow));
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
  await Promise.resolve();
  assert.ok(calls.some(c => c.operation === "send" && c.channel === "host:updateStartupReady"));
  assert.ok(calls.some(c => c.operation === "send" && c.channel === "host:updatePrepared" && c.payload?.nonce === "n-1"));
  assert.ok(calls.some(c => c.operation === "send" && c.channel === "app:quitScheduledShown" && c.payload?.nonce === "q-1"));
  assert.ok(calls.some(c => c.operation === "send" && c.channel === "app:quitScheduledChoice" && c.payload?.choice === "quit"));

  const brainEvents = [];
  const offBrain = window.morrow.on("emailBrain:scheduleFired", d => brainEvents.push(d));
  window.__morrowDeliverEvents([{ channel: "emailBrain:scheduleFired", payload: { id: "s1" } }]);
  offBrain();
  window.__morrowDeliverEvents([{ channel: "emailBrain:scheduleFired", payload: { id: "s2" } }]);
  window.dispatchEvent("pagehide");
  assert.deepEqual(brainEvents, [{ id: "s1" }]);
  assert.ok(calls.some(c => c.operation === "navigate"));

  // Verify per-channel reference counting prevents N^2 duplicate upstream subscriptions
  const refDoc = loadMacOsPreload(entry);
  const aEvents = [], bEvents = [];
  const offA = refDoc.window.morrow.on("host:updatePrepareForInstall", d => aEvents.push(d));
  const offB = refDoc.window.morrow.on("host:updatePrepareForInstall", d => bEvents.push(d));
  await Promise.resolve();
  assert.equal(refDoc.calls.filter(c => c.operation === "subscribe" && c.channel === "host:updatePrepareForInstall").length, 1);
  refDoc.window.__morrowDeliverEvents([{ subscriptionId: 7, channel: "host:updatePrepareForInstall", payload: { nonce: "n1" } }]);
  assert.deepEqual(aEvents, [{ nonce: "n1" }]);
  assert.deepEqual(bEvents, [{ nonce: "n1" }]);
  offA();
  assert.equal(refDoc.calls.filter(c => c.operation === "unsubscribe").length, 0);
  offB();
  assert.deepEqual(refDoc.calls.filter(c => c.operation === "unsubscribe"), [{ operation: "unsubscribe", subscriptionId: 7 }]);

  const setupDoc = loadMacOsPreload("morrow://local/renderer/ai-setup.html");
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
  const legacySetupDoc = loadMacOsPreload("morrow://local/host/ai-setup.html");
  assert.equal(legacySetupDoc.window.aiSetup, undefined);
  assert.equal(legacySetupDoc.window.morrow, undefined);
  assert.equal(legacySetupDoc.window.receiptPdf, undefined);

  // Verify secondary window.close() override applies strictly to ?role=reader and ?role=translate.
  for (const role of ["reader", "translate"]) {
    const secDoc = loadMacOsPreload(`morrow://local/renderer/index.html?role=${role}`);
    assert.equal(typeof secDoc.window.close, "function", `Expected window.close override on ?role=${role}`);
    secDoc.window.close();
    await Promise.resolve();
    assert.ok(
      secDoc.calls.some(c => c.operation === "invoke" && c.channel === "host:closeSecondaryWindow"),
      `?role=${role} window.close() did not invoke host:closeSecondaryWindow`,
    );
  }
  const composeDoc = loadMacOsPreload("morrow://local/renderer/index.html?role=compose");
  assert.equal(composeDoc.window.close, undefined, "?role=compose must not install secondary window.close override");
  assert.equal(window.close, undefined, "Main window must not install secondary window.close override");
}

async function main() {
await checkMacOsPreload();
run(process.execPath, ["scripts/check-boot-path/feature-catalog.js"]);
run("cargo", ["build", "--locked", "--manifest-path", manifest, "--bins"]);
run("cargo", ["test", "--locked", "--manifest-path", manifest]);

const tempRoot = fs.realpathSync.native(os.tmpdir());
const profile = fs.mkdtempSync(path.join(tempRoot, "morrow-dev-profile-"));
const linkProfile = path.join(tempRoot, `morrow-dev-profile-link-${process.pid}`);

try {
  fs.writeFileSync(
    path.join(profile, "settings.json"),
    JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
    "utf8",
  );
  const mailDb = path.join(profile, "mail.sqlite");
  seedSyntheticMailbox(mailDb);
  const beforeMailSha = sha256(mailDb);

  // Refuse paths outside temp or symlinked profile directories.
  const badHome = spawnSync(binary, [root, "--live-profile", os.homedir(), "--smoke"], {
    cwd: root, env, encoding: "utf8",
  });
  assert.notEqual(badHome.status, 0, "Expected non-temp profile path to be rejected");

  fs.symlinkSync(profile, linkProfile);
  const badLink = spawnSync(binary, [root, "--live-profile", linkProfile, "--smoke"], {
    cwd: root, env, encoding: "utf8",
  });
  assert.notEqual(badLink.status, 0, "Expected symlink profile path to be rejected");
  fs.unlinkSync(linkProfile);

  // Run full WKWebView live non-credential Rust IPC smoke against isolated synthetic profile.
  run(binary, [root, "--live-profile", profile, "--smoke"]);

  assert.equal(sha256(mailDb), beforeMailSha, "Synthetic mail.sqlite must remain untouched");

  const savedSettings = JSON.parse(fs.readFileSync(path.join(profile, "settings.json"), "utf8"));
  assert.equal(savedSettings.theme, "dark");
  assert.equal(savedSettings.accent, "#112233");
  assert.equal(savedSettings.undoSendDelaySeconds, 15);
  assert.equal(savedSettings.translateTargetLanguage, "ja");

  const shellState = JSON.parse(fs.readFileSync(path.join(profile, "window-state.json"), "utf8"));
  assert.equal(shellState.width, 860);
  assert.equal(shellState.height, 560);

  // Verify Z2-03 + W1-B single-instance lock & persistent WKWebsiteDataStore in isolated HOME:
  // killing morrow-desktop-macos (SIGTERM -> stdin EOF) exits morrow-webview with zero orphan GUI process.
  const z203Profile = fs.mkdtempSync(path.join(tempRoot, "morrow-dev-profile-z203-"));
  const z203Home = fs.mkdtempSync(path.join(tempRoot, "morrow-z203-home-"));
  const canonicalZ203 = fs.realpathSync.native(z203Profile);
  const storeDigest = createHash("sha256")
    .update("morrow-mail-wkwebsitedatastore-v1:")
    .update(canonicalZ203)
    .digest();
  storeDigest[6] = (storeDigest[6] & 0x0f) | 0x50;
  storeDigest[8] = (storeDigest[8] & 0x3f) | 0x80;
  const expectedStoreHex = storeDigest.subarray(0, 16).toString("hex");
  const expectedStoreUuid = [
    expectedStoreHex.slice(0, 8),
    expectedStoreHex.slice(8, 12),
    expectedStoreHex.slice(12, 16),
    expectedStoreHex.slice(16, 20),
    expectedStoreHex.slice(20, 32),
  ].join("-");
  try {
    const z203Env = { ...env, HOME: z203Home, MORROW_MAIL_SECRETS: "memory" };
    let prevHandoffText = "";
    await new Promise((resolve, reject) => {
      const proc = spawn(binary, [root, "--live-profile", z203Profile], {
        cwd: root,
        env: z203Env,
        stdio: ["ignore", "pipe", "pipe"],
      });
      let settled = false;
      const finish = (err) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        if (err) reject(err);
        else resolve();
      };
      const timer = setTimeout(() => {
        try { proc.kill("SIGKILL"); } catch {}
        finish(new Error("Timed out waiting for Z2-03 / single-instance check"));
      }, 12000);
      setTimeout(() => {
        let webviewPid = null;
        try {
          const out = execFileSync("pgrep", ["-P", String(proc.pid)], { encoding: "utf8" }).trim();
          const pids = out.split(/\s+/).filter(Boolean);
          assert.equal(pids.length, 1, `Expected 1 morrow-webview child, got ${pids.length}`);
          webviewPid = Number(pids[0]);
        } catch (err) {
          try { proc.kill("SIGKILL"); } catch {}
          finish(new Error(`Failed to locate morrow-webview child of ${proc.pid}: ${err.message}`));
          return;
        }
        if (!Number.isInteger(webviewPid) || webviewPid <= 0) {
          try { proc.kill("SIGKILL"); } catch {}
          finish(new Error(`Invalid morrow-webview pid: ${webviewPid}`));
          return;
        }
        try {
          const lockStat = fs.lstatSync(path.join(z203Profile, "morrow-instance.lock"));
          const handoffPath = path.join(z203Profile, "morrow-instance.handoff");
          const handoffStat = fs.lstatSync(handoffPath);
          assert.equal(lockStat.mode & 0o777, 0o600, "Expected 0o600 morrow-instance.lock");
          assert.equal(handoffStat.mode & 0o777, 0o600, "Expected 0o600 morrow-instance.handoff");
          prevHandoffText = fs.readFileSync(handoffPath, "utf8");

          // Second instance against same --live-profile must forward and exit 0 without opening a 2nd window.
          const second = spawnSync(binary, [root, "--live-profile", z203Profile], {
            cwd: root,
            env: z203Env,
            encoding: "utf8",
            timeout: 5000,
          });
          assert.equal(second.status, 0, `Second instance failed: ${second.stderr}`);
          const afterPids = execFileSync("pgrep", ["-P", String(proc.pid)], { encoding: "utf8" })
            .trim()
            .split(/\s+/)
            .filter(Boolean);
          assert.equal(afterPids.length, 1, "Second instance spawned an extra morrow-webview child");
        } catch (err) {
          try { proc.kill("SIGKILL"); } catch {}
          finish(err);
          return;
        }

        try { proc.kill("SIGTERM"); } catch {}
        const deadline = Date.now() + 3000;
        const poll = () => {
          let alive = false;
          try { process.kill(webviewPid, 0); alive = true; } catch {}
          if (!alive) {
            finish();
            return;
          }
          if (Date.now() >= deadline) {
            try { process.kill(webviewPid, "SIGKILL"); } catch {}
            finish(new Error(`morrow-webview pid ${webviewPid} remained alive as orphan after parent SIGTERM`));
            return;
          }
          setTimeout(poll, 50);
        };
        setTimeout(poll, 100);
      }, 1500);
    });
    // Stale crash recovery + Drop cleanup: after primary SIGTERM leaves stale handoff with released flock,
    // a fresh primary acquires the lock cleanly, overwrites handoff, and cleans handoff when main() returns.
    await new Promise((resolve, reject) => {
      const proc2 = spawn(binary, [root, "--live-profile", z203Profile], {
        cwd: root,
        env: z203Env,
        stdio: ["ignore", "pipe", "pipe"],
      });
      let settled = false;
      const finish2 = (err) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer2);
        if (err) reject(err);
        else resolve();
      };
      const timer2 = setTimeout(() => {
        try { proc2.kill("SIGKILL"); } catch {}
        finish2(new Error("Timed out waiting for stale handoff recovery primary"));
      }, 12000);
      proc2.on("exit", () => finish2());
      setTimeout(() => {
        try {
          const children = execFileSync("pgrep", ["-P", String(proc2.pid)], { encoding: "utf8" })
            .trim()
            .split(/\s+/)
            .filter(Boolean);
          assert.equal(children.length, 1, `Expected 1 morrow-webview child on recovery launch, got ${children.length}`);
          const handoffText = fs.readFileSync(path.join(z203Profile, "morrow-instance.handoff"), "utf8");
          const parsedHandoff = JSON.parse(handoffText);
          assert.ok(
            handoffText !== prevHandoffText
              && Number.isInteger(parsedHandoff.port)
              && parsedHandoff.port > 0
              && typeof parsedHandoff.token === "string"
              && parsedHandoff.token.length === 64,
            "Recovery launch did not overwrite stale handoff with fresh port+token",
          );
          process.kill(Number(children[0]), "SIGTERM");
        } catch (err) {
          try { proc2.kill("SIGKILL"); } catch {}
          finish2(err);
        }
      }, 1500);
    });
    assert.ok(
      !fs.existsSync(path.join(z203Profile, "morrow-instance.handoff")),
      "Primary normal return / child exit must clean morrow-instance.handoff via Drop",
    );
    const webkitRoots = [
      path.join(z203Home, "Library", "WebKit"),
      path.join(os.homedir(), "Library", "WebKit", "morrow-webview"),
    ];
    const hasUuidStore = (dir) => {
      if (!fs.existsSync(dir)) return false;
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        if (entry.name.toLowerCase() === expectedStoreUuid) return true;
        if (entry.isDirectory() && hasUuidStore(path.join(dir, entry.name))) return true;
      }
      return false;
    };
    assert.ok(
      webkitRoots.some(hasUuidStore),
      `Expected persistent WKWebsiteDataStore folder ${expectedStoreUuid} under ${webkitRoots.join(" or ")}`,
    );
  } finally {
    const storeParent = path.join(os.homedir(), "Library", "WebKit", "morrow-webview", "WebsiteDataStore");
    if (fs.existsSync(storeParent)) {
      for (const entry of fs.readdirSync(storeParent, { withFileTypes: true })) {
        if (entry.name.toLowerCase() === expectedStoreUuid) {
          fs.rmSync(path.join(storeParent, entry.name), { recursive: true, force: true });
        }
      }
    }
    fs.rmSync(z203Profile, { recursive: true, force: true });
    fs.rmSync(z203Home, { recursive: true, force: true });
  }

  // Verify Quit guard intercepts pending scheduled_sends (#quit-scheduled Stay open -> Quit anyway)
  // without mutating synthetic mail.sqlite.
  const schedProfile = fs.mkdtempSync(path.join(tempRoot, "morrow-dev-profile-sched-"));
  try {
    fs.writeFileSync(
      path.join(schedProfile, "settings.json"),
      JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
      "utf8",
    );
    const schedDb = path.join(schedProfile, "mail.sqlite");
    seedSyntheticMailbox(schedDb);
    execFileSync(
      "python3",
      [
        "-c",
        `import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
db.execute("""CREATE TABLE scheduled_sends (
  id TEXT PRIMARY KEY, account_id TEXT NOT NULL, payload_json TEXT NOT NULL,
  send_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending',
  error TEXT, message_id TEXT, receipt_json TEXT, created_at INTEGER NOT NULL
)""")
db.execute("""INSERT INTO scheduled_sends VALUES (
  'sched-smoke-1', 'syn-live', '{"subject":"Pending Smoke"}', 1893456000000, 'pending', NULL, NULL, NULL, 1700000000000
)""")
db.commit()
db.close()`,
        schedDb,
      ],
      { stdio: "inherit" },
    );
    const beforeSchedSha = sha256(schedDb);
    const schedRun = runCaptured(binary, [root, "--live-profile", schedProfile, "--smoke"]);
    assert.ok(
      schedRun.stderr.includes("WKWebView Live pending scheduled quit guard passed"),
      `Scheduled quit guard smoke output missing:\n${schedRun.stderr}`,
    );
    assert.equal(sha256(schedDb), beforeSchedSha, "Scheduled quit guard check modified mail.sqlite");
  } finally {
    fs.rmSync(schedProfile, { recursive: true, force: true });
  }

  const readerState = JSON.parse(fs.readFileSync(path.join(profile, "reader-window-state.json"), "utf8"));
  assert.equal(readerState.width, 780);
  assert.equal(readerState.height, 520);

  // Verify local-message-link.key minted by Rust SEC-03 sealing has strict 0o600 permissions and AEAD parity.
  const keyPath = path.join(profile, "local-message-link.key");
  const keyStat = fs.lstatSync(keyPath);
  assert.ok(keyStat.isFile() && !keyStat.isSymbolicLink() && keyStat.size === 32, "Expected 32-byte regular local-message-link.key");
  assert.equal(keyStat.mode & 0o777, 0o600, "Expected 0o600 permissions on local-message-link.key");

  let activeProof = "11".repeat(32);
  const jsLinks = createLocalMessageLinks({
    profileDir: profile,
    readProof: (target) => (target.accountId === "syn-live" && target.messageId === "msg-1" ? activeProof : null),
  });
  const sealed = jsLinks.mint({ accountId: "syn-live", messageId: "msg-1" });
  assert.ok(sealed?.startsWith("morrow-message://open/v1/"), "Expected AEAD URI minted with Rust profile key");
  assert.deepEqual(jsLinks.resolve(sealed), { accountId: "syn-live", messageId: "msg-1" });

  const tampered = `${sealed.slice(0, -3)}${sealed.at(-3) === "A" ? "B" : "A"}${sealed.slice(-2)}`;
  assert.equal(jsLinks.resolve(tampered), null, "Tampered ciphertext must be rejected");

  activeProof = "22".repeat(32);
  assert.equal(jsLinks.resolve(sealed), null, "Wrong/rotated proof must be rejected");

  const wrongProfile = fs.mkdtempSync(path.join(tempRoot, "morrow-dev-profile-other-"));
  try {
    fs.copyFileSync(keyPath, path.join(wrongProfile, "local-message-link.key"));
    fs.chmodSync(path.join(wrongProfile, "local-message-link.key"), 0o600);
    activeProof = "11".repeat(32);
    const otherLinks = createLocalMessageLinks({
      profileDir: wrongProfile,
      readProof: (target) => (target.accountId === "syn-live" && target.messageId === "msg-1" ? activeProof : null),
    });
    assert.equal(otherLinks.resolve(sealed), null, "Copied key in wrong profile directory must be rejected");
  } finally {
    fs.rmSync(wrongProfile, { recursive: true, force: true });
  }

  // Exercise startup .morrow-update-*/journal.json swap recovery + cold-start morrow-message:// argv activation.
  const canonProfile = fs.realpathSync.native(profile);
  const stagingDir = path.join(canonProfile, ".morrow-update-v9.9.9");
  const targetApp = path.join(canonProfile, "Morrow Mail Rust Dev.app");
  const backupContents = path.join(stagingDir, "previous.app", "Contents");
  fs.mkdirSync(backupContents, { recursive: true });
  fs.chmodSync(stagingDir, 0o700);
  fs.writeFileSync(path.join(backupContents, "marker.txt"), "restored", "utf8");
  fs.writeFileSync(
    path.join(stagingDir, "journal.json"),
    JSON.stringify({
      state: "swapping",
      version: "9.9.9",
      target: targetApp,
      sha256: "00".repeat(32),
      size: 100,
      bytesWritten: 100,
    }),
    { mode: 0o600 },
  );

  const dbProof = createHash("sha256")
    .update(JSON.stringify([
      "syn-live",
      "msg-1",
      "INBOX",
      "<m1@example.invalid>",
      "Quarterly Invoice — 東京 🌱",
      "Please review invoice #42.\nSecond line.",
      null,
    ]))
    .digest("hex");
  const coldStartLinks = createLocalMessageLinks({
    profileDir: profile,
    readProof: (target) => (target.accountId === "syn-live" && target.messageId === "msg-1" ? dbProof : null),
  });
  const coldStartValidUri = coldStartLinks.mint({ accountId: "syn-live", messageId: "msg-1" });
  assert.ok(coldStartValidUri?.startsWith("morrow-message://open/v1/"), "Expected DB-proof-bound cold-start URI");

  const validCold = runCaptured(binary, [root, "--live-profile", profile, "--smoke", coldStartValidUri]);
  assert.ok(
    validCold.stderr.includes("WKWebView PDF preview, navigation and cancel passed")
      && validCold.stderr.includes("Live cold-start URL and journal recovery passed"),
    "Cold-start valid morrow-message:// URL did not open and complete native Reader",
  );
  assert.equal(sha256(mailDb), beforeMailSha, "Cold-start recovery must leave mail.sqlite untouched");
  assert.equal(
    fs.readFileSync(path.join(targetApp, "Contents", "marker.txt"), "utf8"),
    "restored",
    "Startup recovery did not restore previous.app",
  );
  const updatedJournal = JSON.parse(fs.readFileSync(path.join(stagingDir, "journal.json"), "utf8"));
  assert.equal(updatedJournal.state, "rolled-back", "Startup recovery did not update journal.json state");

  // Tampered cold-start morrow-message:// + ignored https:// URL must fail closed without touching mail.sqlite.
  const invalidCold = runCaptured(binary, [
    root, "--live-profile", profile, "--smoke", tampered, "https://example.invalid/ignored",
  ]);
  assert.ok(
    invalidCold.stderr.includes("Live cold-start invalid URL rejection passed"),
    "Tampered cold-start morrow-message:// URL did not report generic rejection",
  );
  assert.equal(sha256(mailDb), beforeMailSha, "Invalid cold-start URL check must leave mail.sqlite untouched");

  // Exercise default live smoke path (without --live-profile) using isolated MORROW_USER_DATA + MORROW_MAIL_SECRETS=memory.
  const defaultProfile = fs.mkdtempSync(path.join(tempRoot, "morrow-default-live-"));
  const defaultLink = path.join(tempRoot, `morrow-default-live-link-${process.pid}`);
  try {
    fs.writeFileSync(
      path.join(defaultProfile, "settings.json"),
      JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
      "utf8",
    );
    const defaultDb = path.join(defaultProfile, "mail.sqlite");
    seedSyntheticMailbox(defaultDb);
    const beforeDefaultSha = sha256(defaultDb);

    fs.symlinkSync(defaultProfile, defaultLink);
    const badDefaultLink = spawnSync(binary, [root, "--default-live-smoke"], {
      cwd: root,
      env: { ...env, MORROW_USER_DATA: defaultLink, MORROW_MAIL_SECRETS: "memory" },
      encoding: "utf8",
    });
    assert.notEqual(badDefaultLink.status, 0, "Expected symlink MORROW_USER_DATA to be rejected");
    fs.unlinkSync(defaultLink);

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
    );
    assert.equal(sha256(defaultDb), beforeDefaultSha, "Default live smoke must leave mail.sqlite untouched");
  } finally {
    if (fs.existsSync(defaultLink)) fs.unlinkSync(defaultLink);
    fs.rmSync(defaultProfile, { recursive: true, force: true });
  }

  // Exercise legacy morrow-mail fallback via isolated fake HOME (no MORROW_* override) over shell-only Morrow Mail.
  const fakeHome = fs.mkdtempSync(path.join(tempRoot, "morrow-fake-home-"));
  try {
    const appSupport = path.join(fakeHome, "Library", "Application Support");
    const standardDir = path.join(appSupport, "Morrow Mail");
    const legacyDir = path.join(appSupport, "morrow-mail");
    fs.mkdirSync(standardDir, { recursive: true });
    fs.mkdirSync(legacyDir, { recursive: true });
    fs.writeFileSync(path.join(standardDir, "window-state.json"), JSON.stringify({ width: 900, height: 600 }), "utf8");
    fs.writeFileSync(
      path.join(legacyDir, "settings.json"),
      JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
      "utf8",
    );
    const legacyDb = path.join(legacyDir, "mail.sqlite");
    seedSyntheticMailbox(legacyDb);
    const beforeLegacySha = sha256(legacyDb);

    const legacyEnv = { ...env, HOME: fakeHome, MORROW_MAIL_SECRETS: "memory" };
    delete legacyEnv.MORROW_USER_DATA;
    delete legacyEnv.MORROW_MAIL_DIR;
    delete legacyEnv.MORROW_AI_CONFIG_DIR;
    run(binary, [root, "--default-live-smoke"], legacyEnv);

    assert.equal(sha256(legacyDb), beforeLegacySha, "Fake-HOME default live smoke must leave mail.sqlite untouched");
    const legacySettings = JSON.parse(fs.readFileSync(path.join(legacyDir, "settings.json"), "utf8"));
    assert.equal(legacySettings.theme, "dark", "Expected default live smoke to resolve legacy morrow-mail profile");
    assert.ok(!fs.existsSync(path.join(standardDir, "settings.json")), "Shell-only Morrow Mail must not receive settings.json");
  } finally {
    fs.rmSync(fakeHome, { recursive: true, force: true });
  }

  console.log("Live non-credential Rust WKWebView check passed.");
} finally {
  if (fs.existsSync(linkProfile)) fs.unlinkSync(linkProfile);
  fs.rmSync(profile, { recursive: true, force: true });
}
}

main().catch(error => { console.error(error); process.exitCode = 1; });
