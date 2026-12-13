"use strict";

const fs = require("node:fs");
const path = require("node:path");
const Database = require("../fixtures/rust-parity/sqlite-db");

const SYNTHETIC_MSG1_SUBJECT = "Quarterly Invoice — 東京 🌱";
const SYNTHETIC_MSG1_BODY = "Please review invoice #42.\nSecond line.";
const SYNTHETIC_MSG1_RFC_ID = "<m1@example.invalid>";

function resolveHostPlatform() {
  if (process.platform === "darwin") return "macos";
  if (process.platform === "win32") return "windows";
  return "linux";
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

function seedWindowsLiveExtras(profileDir, { includeSecondAccount = false, includeMessages = false } = {}) {
  const dbPath = path.join(profileDir, "mail.sqlite");
  const db = new Database(dbPath);
  const msg2Attachments = [
    { id: "att-txt", filename: "notes.txt", size: 11, contentType: "text/plain" },
    { id: "att-bat", filename: "script.bat", size: 9, contentType: "application/x-bat" },
    { id: "att-lnk", filename: "shortcut.lnk", size: 9, contentType: "application/octet-stream" },
  ];
  const msg2ListUnsubscribe = JSON.stringify({
    urls: [
      "https://unsubscribe.example.invalid/optout",
      "mailto:leave@example.invalid?subject=Bye",
    ],
    oneClick: true,
  });
  try {
    db.exec(`
      CREATE TABLE IF NOT EXISTS zip_attachments (account_id TEXT, email_id TEXT, attachment_id TEXT, filename TEXT, data BLOB);
    `);
    const extraZipRows = [
      ["msg-1", "att-zip", "bundle.zip", minimalZipBytes()],
      ["msg-2", "att-txt", "notes.txt", Buffer.from("hello notes", "utf8")],
      ["msg-2", "att-bat", "script.bat", Buffer.from("@echo off", "utf8")],
      ["msg-2", "att-lnk", "shortcut.lnk", Buffer.from("fake-lnk!", "utf8")],
    ];
    const existingZipKeys = new Set(
      db.prepare("SELECT email_id, attachment_id FROM zip_attachments WHERE account_id = 'syn-live'")
        .all()
        .map((row) => `${row.email_id}\0${row.attachment_id}`),
    );
    const missingZipRows = extraZipRows.filter(
      ([emailId, attachmentId]) => !existingZipKeys.has(`${emailId}\0${attachmentId}`),
    );
    if (missingZipRows.length > 0) {
      const insertZipRow = db.prepare("INSERT INTO zip_attachments VALUES ('syn-live', ?, ?, ?, ?)");
      const insertAll = db.transaction((rows) => {
        for (const [emailId, attachmentId, filename, data] of rows) {
          insertZipRow.run(emailId, attachmentId, filename, data);
        }
      });
      insertAll(missingZipRows);
    }
    const messageColumns = db.prepare("PRAGMA table_info(messages)").all();
    if (!messageColumns.some((col) => col.name === "list_unsubscribe_json")) {
      db.exec("ALTER TABLE messages ADD COLUMN list_unsubscribe_json TEXT");
    }
    if (includeSecondAccount) {
      db.exec(`
        INSERT OR IGNORE INTO accounts VALUES ('syn-other', 'other@example.invalid', 'Other Account', 'custom');
        INSERT OR IGNORE INTO folders VALUES ('syn-live', 'Archive', 'Archive', 'archive');
        INSERT OR IGNORE INTO folders VALUES ('syn-other', 'INBOX', 'Inbox', 'inbox');
      `);
    }
    if (includeMessages) {
      db.exec(`
        INSERT OR IGNORE INTO messages (
          id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
          date_iso, date_source, list_sort_ts, unread, has_body, body_complete, body_warning,
          thread_id, snippet, text_body, html_body, to_json, cc_json, bcc_json, attachments_json,
          is_draft, draft_pending, rfc_message_id, in_reply_to, list_unsubscribe_json
        ) VALUES (
          'msg-2', 'syn-live', 'Archive', 'Followup Notes 東京',
          'bob@example.invalid', 'bob@example.invalid', 'Bob',
          '2026-08-05T12:00:00Z', 'header', 1785931200000, 0, 1, 1, '',
          'thr-live', 'Archived body', 'Archived item body.', NULL,
          '["someone-else@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m2@example.invalid>', NULL, NULL
        ), (
          'msg-3', 'syn-live', 'INBOX', 'Incomplete Message',
          'carol@example.invalid', 'carol@example.invalid', 'Carol',
          '2026-07-15T09:00:00Z', 'header', 1784106000000, 1, 0, 0, '',
          NULL, '', '', NULL,
          '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m3@example.invalid>', NULL, NULL
        );
        INSERT OR IGNORE INTO message_fts VALUES
          ('quarterly', 'msg-1', 'subject'),
          ('invoice', 'msg-1', 'subject'),
          ('東京', 'msg-1', 'subject'),
          ('東京', 'msg-2', 'subject'),
          ('followup', 'msg-2', 'subject');
      `);
    }
    const msg2Row = db.prepare("SELECT attachments_json FROM messages WHERE id = 'msg-2'").get();
    if (msg2Row) {
      let existingAttachments = [];
      try {
        const parsed = JSON.parse(msg2Row.attachments_json || "[]");
        if (Array.isArray(parsed)) existingAttachments = parsed;
      } catch {
        existingAttachments = [];
      }
      const existingIds = new Set(existingAttachments.map((item) => item && item.id));
      const mergedAttachments = [
        ...existingAttachments,
        ...msg2Attachments.filter((att) => !existingIds.has(att.id)),
      ];
      db.prepare("UPDATE messages SET attachments_json = ?, list_unsubscribe_json = ? WHERE id = 'msg-2'")
        .run(JSON.stringify(mergedAttachments), msg2ListUnsubscribe);
    }
  } finally {
    db.close();
  }

  const tplDbPath = path.join(profileDir, "templates.sqlite");
  if (!fs.existsSync(tplDbPath)) {
    const tdb = new Database(tplDbPath);
    try {
      tdb.exec(`
        CREATE TABLE accounts (id TEXT PRIMARY KEY);
        INSERT INTO accounts VALUES ('syn-live');
        CREATE TABLE mail_templates (id TEXT PRIMARY KEY, account_id TEXT, name TEXT, subject TEXT, html_body TEXT);
        INSERT INTO mail_templates VALUES ('tpl-1', 'syn-live', 'Greeting', 'Hello', '<p>Hi</p>');
      `);
    } finally {
      tdb.close();
    }
  }

  const settingsPath = path.join(profileDir, "settings.json");
  if (!fs.existsSync(settingsPath)) {
    fs.writeFileSync(
      settingsPath,
      JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
      { mode: 0o600 },
    );
  }
}

function seedSyntheticLiveProfile(profileDir, targetPlatform = resolveHostPlatform()) {
  fs.mkdirSync(profileDir, { recursive: true, mode: 0o700 });
  const dbPath = path.join(profileDir, "mail.sqlite");
  const db = new Database(dbPath);
  try {
    db.exec(`
      CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
      INSERT INTO morrow_storage VALUES (1, '01234567-89ab-cdef-0123-456789abcdef', 1);
      CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
      INSERT INTO accounts VALUES ('syn-live', 'owner@example.invalid', 'Synthetic Live', 'custom');
      CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
      INSERT INTO folders VALUES ('syn-live', 'INBOX', 'Inbox', 'inbox');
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
    `);
    db.prepare(`
      INSERT INTO messages VALUES (
        'msg-1', 'syn-live', 'INBOX', ?,
        'alice@example.invalid', 'alice@example.invalid', 'Alice',
        '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
        'thr-live', 'Invoice attached', ?, NULL,
        '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, ?, NULL, NULL
      )
    `).run(SYNTHETIC_MSG1_SUBJECT, SYNTHETIC_MSG1_BODY, SYNTHETIC_MSG1_RFC_ID);
    db.exec("INSERT INTO message_fts VALUES ('synthetic', 'msg-1', 'subject');");
  } finally {
    db.close();
  }
  if (targetPlatform === "windows") {
    seedWindowsLiveExtras(profileDir, { includeSecondAccount: true, includeMessages: true });
  }
  return dbPath;
}

module.exports = {
  SYNTHETIC_MSG1_BODY,
  SYNTHETIC_MSG1_RFC_ID,
  SYNTHETIC_MSG1_SUBJECT,
  minimalZipBytes,
  resolveHostPlatform,
  seedSyntheticLiveProfile,
  seedWindowsLiveExtras,
};
