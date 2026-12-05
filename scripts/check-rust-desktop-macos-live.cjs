"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

assert.equal(process.platform, "darwin", "Run in a graphical macOS session");
assert.equal(process.arch, "arm64", "Run on macOS ARM64 with native Node.js");

const root = path.resolve(__dirname, "..");
const crate = "rust/desktop-macos";
const manifest = path.join(crate, "Cargo.toml");
const target = path.join(root, crate, "target");
const env = { ...process.env, CARGO_TARGET_DIR: target };
const binary = path.join(target, "debug", "morrow-desktop-macos");

function run(file, args) {
  return execFileSync(file, args, { cwd: root, env, stdio: "inherit" });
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

run(process.execPath, ["scripts/check-boot-path/feature-catalog.js"]);
run("cargo", ["build", "--locked", "--manifest-path", manifest, "--bins"]);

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
  assert.equal(shellState.width, 1040);
  assert.equal(shellState.height, 710);

  const readerState = JSON.parse(fs.readFileSync(path.join(profile, "reader-window-state.json"), "utf8"));
  assert.equal(readerState.width, 900);
  assert.equal(readerState.height, 680);

  console.log("Live non-credential Rust WKWebView check passed.");
} finally {
  if (fs.existsSync(linkProfile)) fs.unlinkSync(linkProfile);
  fs.rmSync(profile, { recursive: true, force: true });
}
