#!/usr/bin/env node
"use strict";

const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");

const ROOT = path.resolve(__dirname, "..");

const FIXTURE_FLAGS = new Set([
  "--dev-profile",
  "--isolated-mail-profile",
  "--writer-snapshot",
  "--startup-upgrade-fixture",
  "--receipt-pdf-fixture",
  "--live-profile",
]);

function resolveTarget() {
  if (process.platform === "darwin") {
    const crate = path.join("rust", "desktop-macos");
    const targetDir = process.env.CARGO_TARGET_DIR || path.join(ROOT, crate, "target");
    return {
      manifest: path.join(ROOT, crate, "Cargo.toml"),
      targetDir,
      binary: path.join(targetDir, "debug", "morrow-desktop-macos"),
    };
  }
  if (process.platform === "win32") {
    const crate = path.join("rust", "desktop-windows");
    const targetDir = process.env.CARGO_TARGET_DIR || path.join(ROOT, crate, "target");
    return {
      manifest: path.join(ROOT, crate, "Cargo.toml"),
      targetDir,
      binary: path.join(targetDir, "debug", "morrow-desktop-windows.exe"),
    };
  }
  throw new Error(`Unsupported platform for native Rust desktop launcher: ${process.platform}`);
}

function minimalZipHex() {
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
  return Buffer.concat([local, cd, eocd]).toString("hex");
}

function seedSyntheticSmokeProfile(profileDir) {
  fs.mkdirSync(profileDir, { recursive: true, mode: 0o700 });
  const settingsPath = path.join(profileDir, "settings.json");
  const mailDbPath = path.join(profileDir, "mail.sqlite");
  const templatesDbPath = path.join(profileDir, "templates.sqlite");
  if (!fs.existsSync(settingsPath)) {
    fs.writeFileSync(
      settingsPath,
      JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
      { encoding: "utf8", mode: 0o600 },
    );
  }
  if (process.platform === "win32") {
    const canonProfile = fs.realpathSync.native(profileDir);
    const swapStaging = path.join(canonProfile, ".morrow-update-0.9.9");
    const journalPath = path.join(swapStaging, "journal.json");
    if (!fs.existsSync(journalPath)) {
      const swapBackup = path.join(swapStaging, "previous.app");
      const swapTarget = path.join(canonProfile, "app-target");
      fs.mkdirSync(swapBackup, { recursive: true });
      fs.writeFileSync(path.join(swapBackup, "sentinel.txt"), "restored-start-rust-smoke", "utf8");
      fs.writeFileSync(
        journalPath,
        JSON.stringify({
          state: "swapping",
          version: "0.9.9",
          target: swapTarget,
          sha256: "0".repeat(64),
          size: 128,
        }),
        "utf8",
      );
    }
  }
  if (fs.existsSync(mailDbPath)) return;

  const zipHex = minimalZipHex();
  const templatesDbArg = process.platform === "win32" ? templatesDbPath : "";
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
  is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
);
CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
CREATE TABLE zip_attachments (account_id TEXT, email_id TEXT, attachment_id TEXT, filename TEXT, data BLOB);
INSERT INTO messages VALUES (
  'msg-1', 'syn-live', 'INBOX', 'Quarterly Invoice — 東京 🌱',
  'alice@example.invalid', 'alice@example.invalid', 'Alice',
  '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
  'thr-live', 'Invoice attached', 'Please review invoice #42.\\nSecond line.', NULL,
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
db.execute("INSERT INTO zip_attachments VALUES ('syn-live', 'msg-1', 'att-zip', 'bundle.zip', ?)", (bytes.fromhex(zip_hex),))
db.commit()
db.close()

if tpl_db:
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
  const python = ["python3", "python"].find((candidate) => {
    const probe = spawnSync(candidate, ["-c", "import sqlite3"], { stdio: "ignore" });
    return !probe.error && probe.status === 0;
  });
  if (!python) {
    throw new Error("Expected python3 or python with sqlite3 support to seed synthetic smoke profile");
  }
  execFileSync(python, ["-c", py, mailDbPath, templatesDbArg, zipHex], { stdio: "inherit" });
}

function main() {
  const { manifest, targetDir, binary } = resolveTarget();
  generateFeatureCatalog(
    path.join(ROOT, "renderer", "features"),
    path.join(ROOT, "renderer", "features-catalog.js"),
  );
  execFileSync("cargo", ["build", "--locked", "--manifest-path", manifest, "--bins"], {
    cwd: ROOT,
    env: { ...process.env, CARGO_TARGET_DIR: targetDir },
    stdio: "inherit",
  });

  const userArgs = process.argv.slice(2);
  const hasExplicitMode = userArgs.some((arg) => FIXTURE_FLAGS.has(arg));
  const wantsSmoke =
    !hasExplicitMode
    && userArgs.some((arg) => arg === "--smoke" || arg === "--default-live-smoke" || arg === "--live-smoke");

  if (wantsSmoke) {
    const extraArgs = userArgs.filter(
      (arg) => arg !== "--smoke" && arg !== "--default-live-smoke" && arg !== "--live-smoke",
    );
    if (extraArgs.length > 0) {
      throw new Error(`Unsupported arguments with --smoke: ${extraArgs.join(" ")}`);
    }
    const configuredDir = (
      process.env.MORROW_USER_DATA
      || process.env.MORROW_MAIL_DIR
      || process.env.MORROW_AI_CONFIG_DIR
      || ""
    ).trim();
    const tempDir = configuredDir
      ? null
      : fs.mkdtempSync(path.join(fs.realpathSync.native(os.tmpdir()), "morrow-start-rust-smoke-"));
    const profileDir = configuredDir || tempDir;
    try {
      seedSyntheticSmokeProfile(profileDir);
      const childEnv = {
        ...process.env,
        CARGO_TARGET_DIR: targetDir,
        MORROW_USER_DATA: profileDir,
        MORROW_MAIL_DIR: profileDir,
        MORROW_AI_CONFIG_DIR: profileDir,
        MORROW_MAIL_SECRETS: "memory",
      };
      const res = spawnSync(binary, [ROOT, "--default-live-smoke"], {
        cwd: ROOT,
        env: childEnv,
        stdio: "inherit",
      });
      if (res.error) throw res.error;
      process.exitCode = res.status ?? 1;
      return;
    } finally {
      if (tempDir) {
        fs.rmSync(tempDir, { recursive: true, force: true });
      }
    }
  }

  const res = spawnSync(binary, [ROOT, ...userArgs], {
    cwd: ROOT,
    env: { ...process.env, CARGO_TARGET_DIR: targetDir },
    stdio: "inherit",
  });
  if (res.error) throw res.error;
  process.exitCode = res.status ?? 1;
}

main();
