"use strict";

const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const Database = require("./fixtures/rust-parity/sqlite-db");
const { loadParityFixture } = require("./fixtures/rust-parity/load-fixture");
const { requests, expected, wires, b23Local } = loadParityFixture("compose-reply.json.gz");

const root = path.resolve(__dirname, "..");
const owner = "primary@example.invalid";

function splitAddressList(rawList) {
  const out = [];
  for (const item of rawList || []) {
    let cur = "";
    let inQuotes = false;
    let escaped = false;
    for (const ch of String(item || "")) {
      if (escaped) { cur += ch; escaped = false; continue; }
      if (ch === "\\" && inQuotes) { cur += ch; escaped = true; continue; }
      if (ch === '"') { inQuotes = !inQuotes; cur += ch; continue; }
      if (ch === "," && !inQuotes && cur.includes("@")) {
        if (cur.trim()) out.push(cur.trim());
        cur = "";
        continue;
      }
      cur += ch;
    }
    if (cur.trim()) out.push(cur.trim());
  }
  return out.map((entry) => {
    const match = /^(.*?)<([^<>]+)>\s*$/.exec(entry);
    if (!match) return { address: entry.trim(), name: "" };
    let name = match[1].trim();
    if (name.startsWith('"') && name.endsWith('"') && name.length >= 2) {
      name = name.slice(1, -1).replace(/\\(.)/g, "$1");
    }
    return { address: match[2].trim(), name };
  });
}

function normalizeMessageIdToken(token) {
  const compact = String(token || "").trim().replace(/\s+/g, "");
  if (!compact) return "";
  return compact.startsWith("<") && compact.endsWith(">") ? compact : `<${compact.replace(/^<|>$/g, "")}>`;
}

async function wireFields(options) {
  const out = {};
  const to = splitAddressList(options.to);
  if (to.length) out.to = to;
  const cc = splitAddressList(options.cc);
  if (cc.length) out.cc = cc;
  if (options.inReplyTo) out.inReplyTo = normalizeMessageIdToken(options.inReplyTo);
  const refs = (options.references || []).flatMap((line) => {
    const cleaned = String(line || "").replace(/<\s*([^<>]+?)\s*>/g, (_, inner) => `<${inner.replace(/\s+/g, "")}>`);
    return cleaned.trim().split(/\s+/).filter(Boolean).map(normalizeMessageIdToken);
  });
  if (refs.length) out.references = refs;
  return out;
}

function invokeB23(profileDir, calls) {
  const result = spawnSync("cargo", [
    "run", "--quiet", "--locked", "--manifest-path",
    "rust/compose-reply/Cargo.toml", "--example", "parity", "--", "--b2-3-ipc",
  ], {
    cwd: root,
    input: JSON.stringify({ profileDir, calls }),
    encoding: "utf8",
    maxBuffer: 8 * 1024 * 1024,
  });
  if (result.error) throw result.error;
  assert.equal(result.status, 0, result.stderr);
  return JSON.parse(result.stdout).map(row => row.reply);
}

function seedLocalFoldersDb(dbPath) {
  const sql = new Database(dbPath);
  try {
    sql.pragma("foreign_keys = ON");
    sql.pragma("journal_mode = DELETE");
    sql.transaction(() => {
      sql.exec(`CREATE TABLE IF NOT EXISTS folders (
        id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT REFERENCES folders(id), system INTEGER NOT NULL DEFAULT 0
      );
      CREATE UNIQUE INDEX IF NOT EXISTS local_folder_names ON folders(COALESCE(parent_id,''), name COLLATE NOCASE);
      CREATE TABLE IF NOT EXISTS messages (
        id TEXT PRIMARY KEY, folder_id TEXT NOT NULL REFERENCES folders(id), info TEXT NOT NULL, info_sha TEXT NOT NULL,
        body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL, raw_size INTEGER NOT NULL,
        unread INTEGER NOT NULL, starred INTEGER NOT NULL, sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
      );
      CREATE INDEX IF NOT EXISTS local_message_folder ON messages(folder_id, sort_ts DESC, id);
      CREATE TABLE IF NOT EXISTS attachments (
        message_id TEXT NOT NULL REFERENCES messages(id), id TEXT NOT NULL, data BLOB NOT NULL, sha TEXT NOT NULL,
        PRIMARY KEY(message_id,id)
      );
      CREATE TABLE IF NOT EXISTS transfers (
        source_key TEXT NOT NULL, destination TEXT NOT NULL, message_id TEXT NOT NULL REFERENCES messages(id),
        status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', PRIMARY KEY(source_key,destination)
      );`);
      const insFolder = sql.prepare("INSERT OR IGNORE INTO folders(id, name, parent_id, system) VALUES(?,?,?,?)");
      for (const f of b23Local.folders) insFolder.run(f.id, f.name, f.parent_id, f.system);
      const insMsg = sql.prepare("INSERT INTO messages VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)");
      for (const m of b23Local.messages) {
        insMsg.run(m.id, m.folder_id, m.info, m.info_sha, m.body, m.body_sha, Buffer.from(m.raw_b64, "base64"),
          m.raw_sha, m.raw_size, m.unread, m.starred, m.sort_ts, m.created_at);
      }
      const insAtt = sql.prepare("INSERT INTO attachments VALUES(?,?,?,?)");
      for (const a of b23Local.attachments) {
        insAtt.run(a.message_id, a.id, Buffer.from(a.data_b64, "base64"), a.sha);
      }
      const insTransfer = sql.prepare("INSERT INTO transfers(source_key, destination, message_id, status, detail) VALUES(?,?,?,?,?)");
      for (const t of b23Local.transfers) {
        insTransfer.run(t.source_key, t.destination, t.message_id, t.status, t.detail || "");
      }
      sql.pragma("user_version = 1");
    })();
  } finally {
    sql.close();
  }
}

function checkB23Ipc(b23Dir) {
  const mailDb = new Database(path.join(b23Dir, "mail.sqlite"));
  mailDb.exec(`
    CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap');
    CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
    CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
    CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
    CREATE TABLE mail_templates (account_id TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL, subject TEXT NOT NULL, html_body TEXT NOT NULL, PRIMARY KEY (account_id, id));
    CREATE TABLE signatures (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, name TEXT NOT NULL, body_text TEXT, body_html TEXT, is_default INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
    CREATE TABLE signature_domains (account_id TEXT NOT NULL, domain TEXT NOT NULL, signature_id TEXT NOT NULL, PRIMARY KEY (account_id, domain));
    CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, payload_json TEXT NOT NULL, send_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', error TEXT, message_id TEXT, receipt_json TEXT, summary_json TEXT, created_at INTEGER NOT NULL);
    CREATE TABLE sent_followups (account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, due_at INTEGER NOT NULL, source_json TEXT NOT NULL, PRIMARY KEY (account_id, rfc_id));
    CREATE TABLE personal_followups (account_id TEXT NOT NULL, message_id TEXT NOT NULL, due_at INTEGER NOT NULL, label TEXT NOT NULL, source_json TEXT NOT NULL, PRIMARY KEY (account_id, message_id));
    CREATE TABLE sent_followup_history (account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, cleared_at INTEGER NOT NULL, subject TEXT NOT NULL, reply_json TEXT NOT NULL, PRIMARY KEY (account_id, rfc_id));
  `);
  mailDb.prepare(`INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
    VALUES ('a', ?, ?, 'custom', 'imap.example.invalid', 993, 1, 'smtp.example.invalid', 587, 1, 1000, 'Owner Name', ?)`).run(
    owner, owner, JSON.stringify({ email: owner, identities: [{ email: owner, name: "Owner Name", verified: true }] })
  );
  mailDb.prepare("INSERT INTO folders (account_id, path, name, well_known) VALUES ('a', 'INBOX', 'Inbox', 'inbox'), ('a', 'Drafts', 'Drafts', 'drafts'), ('a', 'Sent', 'Sent', 'sentitems')").run();

  seedLocalFoldersDb(path.join(b23Dir, "local-folders.sqlite"));
  const b23Sources = b23Local.sourceIds.map(id => ({ id, folderId: b23Local.archiveId }));

  mailDb.prepare(`INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, from_address, from_display_name, to_json, date_iso, date_source, list_sort_ts, text_body, attachments_json, body_complete, dsn_redraft_json)
    VALUES ('sent-orig', 'a', 'Sent', 10, 1, 'sent-orig', '<orig@example.invalid>', 'Agreement', ?, ?, 'Owner Name', '["bad@typo.invalid"]', '2026-01-01T00:00:00Z', 'header', 1000, 'Hello body', '[]', 1, '{"kind":"original","body":"text","recipients":["bad@typo.invalid"]}'),
           ('dsn-rep', 'a', 'INBOX', 11, 1, 'dsn-rep', '<dsn@mailer.invalid>', 'Bounce', 'postmaster@mailer.invalid', 'postmaster@mailer.invalid', '', ?, '2026-01-02T00:00:00Z', 'received', 2000, 'Bounce body', '[]', 1, ?)`)
    .run(owner, owner, JSON.stringify([owner]), JSON.stringify({ kind: "report", id: "<orig@example.invalid>", failed: "bad@typo.invalid", notified: owner }));

  const future = Date.now() + 180_000;
  const phase1 = invokeB23(b23Dir, [
    { channel: "mail:reviewForwardOriginals", payload: { accountId: b23Local.accountId, sources: b23Sources } },
    { channel: "mail:getComposeContext", payload: { accountId: "a", kind: "new" } },
    { channel: "mail:getComposeContext", payload: { accountId: "a", kind: "new", fromAddress: "spoof@evil.invalid" } },
    { channel: "mail:upsertDraft", payload: { accountId: "a", fromAddress: "spoof@evil.invalid", to: ["x@y.invalid"], subject: "S", body: "<p>B</p>" } },
    { channel: "mail:upsertDraft", payload: { accountId: "a", fromAddress: owner, to: ["Display <x@y.invalid>", "pending@"], subject: "Draft 1", body: "<p>Wording</p>" } },
    { channel: "mail:scheduleSend", payload: { accountId: "a", fromAddress: owner, to: ["x@y.invalid"], subject: "Sched", body: "<p>Later</p>", sendAt: future } },
    { channel: "mail:scheduleSend", payload: { accountId: "a", fromAddress: owner, to: "\"Doe, Jane\" <jane@example.test>, bob@example.test", subject: "Multi Sched", body: "<p>Multi</p>", sendAt: future } },
    { channel: "mail:scheduleSend", payload: { accountId: "a", fromAddress: owner, to: "alice@example.test", cc: "not-an-email", subject: "Bad Sched", body: "<p>Bad</p>", sendAt: future } },
    { channel: "mail:saveTemplate", payload: { accountId: "a", name: "Xss", subject: "S", htmlBody: "<p onclick=\"alert(1)\">bad</p>" } },
    { channel: "mail:saveTemplate", payload: { accountId: "a", name: "Good", subject: "Greeting", htmlBody: "<p>Hi</p>" } },
    { channel: "mail:upsertSignature", payload: { accountId: "a", name: "Main", text: "-- Owner", isDefault: true, domains: ["work.invalid"] } },
    { channel: "mail:listSignatures", payload: { accountId: "a" } },
    { channel: "mail:dsnRedraft", payload: { action: "review", accountId: "a", emailId: "dsn-rep", bodyEpoch: 0 } },
    { channel: "mail:sentFollowups", payload: { action: "save", accountId: "a", emailId: "sent-orig", messageId: "<orig@example.invalid>", dueAt: future, expectedDueAt: null } },
  ]);

  assert.equal(phase1[0].value.success, true);
  assert.equal(phase1[1].value.success, true);
  assert.ok(phase1[1].value.data.settings && typeof phase1[1].value.data.settings === "object");
  assert.equal(phase1[2].value.error.code, "invalid_from");
  assert.equal(phase1[3].value.error.code, "invalid_from");
  assert.equal(phase1[4].value.success, true);
  assert.equal(mailDb.prepare("SELECT total FROM folders WHERE account_id = 'a' AND path = 'Drafts'").get().total, 1);
  assert.equal(phase1[5].value.success, true);
  assert.equal(phase1[6].value.success, true);
  assert.deepEqual(phase1[6].value.data.to, ["\"Doe, Jane\" <jane@example.test>", "bob@example.test"]);
  assert.equal(phase1[7].value.success, false);
  assert.equal(phase1[7].value.error.code, "invalid");
  assert.equal(phase1[8].value.error.code, "template_markup");
  assert.equal(phase1[9].value.success, true);
  assert.equal(phase1[10].value.success, true);
  assert.equal(phase1[11].value.data.defaultSignatureId, phase1[10].value.data.id);
  assert.equal(phase1[12].value.success, true);
  assert.equal(phase1[13].value.data, true);

  const forwardProof = phase1[0].value.data.proof;
  const draftId = phase1[4].value.data.draftId;
  const draftRev = phase1[4].value.data.draftRevision;
  const schedId = phase1[5].value.data.id;
  const multiSchedId = phase1[6].value.data.id;
  const tplId = phase1[9].value.data.id;
  const sigId = phase1[10].value.data.id;
  const dsnReview = phase1[12].value.data.review;

  const phase2 = invokeB23(b23Dir, [
    { channel: "mail:stageForwardOriginals", payload: { accountId: b23Local.accountId, sources: b23Sources, proof: forwardProof } },
    { channel: "mail:prepareDraft", payload: { emailId: draftId, draftRevision: draftRev } },
    { channel: "mail:readDraftWording", payload: { accountId: "a", emailId: draftId, bodyEpoch: 0, purpose: "reuse" } },
    { channel: "mail:listScheduled", payload: { summary: true, outbox: false, includeRows: true, offset: 0, limit: 200 } },
    { channel: "mail:cancelScheduled", payload: { id: schedId } },
    { channel: "mail:cancelScheduled", payload: { id: multiSchedId } },
    { channel: "mail:dsnRedraft", payload: { action: "save", accountId: "a", emailId: "dsn-rep", bodyEpoch: 0, review: dsnReview, to: "fixed@good.invalid", confirmed: true } },
    { channel: "mail:sentFollowups", payload: { action: "overview" } },
    { channel: "mail:deleteTemplate", payload: { accountId: "a", id: tplId } },
    { channel: "mail:deleteSignature", payload: { accountId: "a", id: sigId } },
  ]);
  assert.equal(phase2[0].value.success, true);
  assert.equal(phase2[3].value.success, true);
  assert.equal(phase2[3].value.data.rows.length, 2);
  assert.equal(phase2[3].value.data.rows[0].id, schedId);
  const stagedAtt = phase2[0].value.data.attachments[0];
  mailDb.prepare(`INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, attachments_json, body_complete)
    VALUES ('fwd-src', 'a', 'INBOX', 12, 1, 'fwd-src', 'Src', '2026-01-02T00:00:00Z', 2500, ?, 1)`).run(JSON.stringify([stagedAtt]));

  const phase3 = invokeB23(b23Dir, [
    { channel: "mail:prepareForward", payload: { emailId: "fwd-src", attachmentIds: [stagedAtt.id] } },
    { channel: "mail:restoreScheduled", payload: { snapshot: phase2[4].value.data.snapshot } },
    { channel: "mail:editScheduled", payload: { id: schedId } },
  ]);
  assert.equal(phase2[1].value.data.email.id, draftId);
  assert.deepEqual(phase2[1].value.data.email.to, ["Display <x@y.invalid>", "pending@"]);
  assert.equal(phase2[2].value.data.revision, draftRev);
  assert.equal(phase2[6].value.success, true);
  assert.equal(phase2[7].value.data.sent.length, 1);
  assert.equal(phase2[8].value.data, true);
  assert.equal(phase2[9].value.data, true);
  assert.equal(phase3[0].value.success, true);
  assert.equal(phase3[1].value.success, true);
  assert.equal(phase3[2].value.success, true);

  const followupsOpen = invokeB23(b23Dir, [
    { channel: "mail:sentFollowups", payload: { action: "open", accountId: "a", messageId: "<orig@example.invalid>", expectedDueAt: future } },
    { channel: "mail:sentFollowups", payload: { action: "savePersonal", accountId: "a", emailId: "fwd-src", dueAt: future, label: "Ping", expectedDueAt: null, expectedLabel: "" } },
    { channel: "mail:sentFollowups", payload: { action: "openPersonal", accountId: "a", emailId: "fwd-src", expectedDueAt: future, expectedLabel: "Ping" } },
  ]);
  assert.equal(followupsOpen[0].value.success, true);
  assert.equal(followupsOpen[0].value.data.email.id, "sent-orig");
  assert.equal(followupsOpen[0].value.data.email.textBody, "Hello body");
  assert.equal(followupsOpen[0].value.data.email.bodyComplete, true);
  assert.equal(followupsOpen[1].value.success, true);
  assert.equal(followupsOpen[2].value.success, true);
  assert.equal(followupsOpen[2].value.data.email.id, "fwd-src");
  assert.equal(followupsOpen[2].value.data.email.bodyComplete, true);

  const inboxBytes = Buffer.from("fixture");
  mailDb.prepare("INSERT INTO blobs (id, filename, mime, data) VALUES ('inbox-blob-1', 'quote.pdf', 'application/pdf', ?)").run(inboxBytes);
  mailDb.prepare(`INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, attachments_json, body_complete)
    VALUES ('inbox-src-1', 'a', 'INBOX', 20, 0, 'inbox-src-1', 'Quote', 'Source <source@example.invalid>', '2026-01-03T00:00:00Z', 3000, ?, 1)`)
    .run(JSON.stringify([{ id: "2", filename: "Inbox quote.pdf", size: inboxBytes.length, mimeType: "application/pdf", storageUrl: "local:inbox-blob-1" }]));
  const blobMeta = mailDb.prepare("SELECT rowid, length(data) AS len, filename, mime FROM blobs WHERE id = 'inbox-blob-1'").get();
  const inboxReview = {
    id: "11111111-2222-4333-8444-555555555555",
    draftId,
    accountId: "a",
    bodyEpoch: 0,
    draftRevision: draftRev,
    recipients: ["Display <x@y.invalid>, pending@", "", ""],
  };
  const inboxProof = crypto.createHash("sha256").update(JSON.stringify([
    "morrow-inbox-attachment-proof-v1",
    [inboxReview.id, inboxReview.draftId, inboxReview.accountId, inboxReview.bodyEpoch, inboxReview.draftRevision, inboxReview.recipients],
    [1000, "password", "imap", null, owner, "imap.example.invalid", 993, 1],
    ["inbox-src-1", "INBOX", 20, 0, null, null, "Source <source@example.invalid>", "", "Quote", "2026-01-03T00:00:00Z", JSON.stringify([{ id: "2", filename: "Inbox quote.pdf", size: inboxBytes.length, mimeType: "application/pdf", storageUrl: "local:inbox-blob-1" }])],
    ["2", "local:inbox-blob-1", blobMeta.rowid, blobMeta.len, blobMeta.filename, blobMeta.mime],
  ])).digest("hex");

  const pinPhase = invokeB23(b23Dir, [
    {
      channel: "mail:prepareDraft",
      payload: {
        strictLocal: true,
        pinSelection: true,
        inboxAttachmentReview: inboxReview,
        requestId: "b23-pin-1",
        existingBytes: 0,
        parts: [{ emailId: "inbox-src-1", partId: "2", proof: inboxProof }],
      },
    },
    {
      channel: "mail:prepareDraft",
      payload: {
        strictLocal: true,
        pinSelection: true,
        inboxAttachmentReview: inboxReview,
        requestId: "b23-pin-bad",
        existingBytes: 0,
        parts: [{ emailId: "inbox-src-1", partId: "2", proof: `${inboxProof[0] === "0" ? "1" : "0"}${inboxProof.slice(1)}` }],
      },
    },
  ]);
  assert.equal(pinPhase[0].value.success, true, JSON.stringify(pinPhase[0]));
  assert.equal(pinPhase[1].value.success, false);
  const contentProof = pinPhase[0].value.data.attachments[0].contentProof;
  assert.match(contentProof, /^[a-f0-9]{64}$/);

  const confirmPhase = invokeB23(b23Dir, [
    {
      channel: "mail:prepareDraft",
      payload: {
        strictLocal: true,
        inboxAttachmentReview: inboxReview,
        requestId: "b23-confirm-1",
        existingBytes: 0,
        parts: [{ emailId: "inbox-src-1", partId: "2", proof: inboxProof, contentProof }],
      },
    },
    {
      channel: "mail:prepareDraft",
      payload: {
        strictLocal: true,
        inboxAttachmentReview: inboxReview,
        requestId: "b23-confirm-bad-cp",
        existingBytes: 0,
        parts: [{ emailId: "inbox-src-1", partId: "2", proof: inboxProof, contentProof: `${contentProof[0] === "0" ? "1" : "0"}${contentProof.slice(1)}` }],
      },
    },
    {
      channel: "mail:prepareDraft",
      payload: {
        strictLocal: true,
        inboxAttachmentReview: inboxReview,
        requestId: "b23-confirm-oversize",
        existingBytes: 25 * 1024 * 1024,
        parts: [{ emailId: "inbox-src-1", partId: "2", proof: inboxProof, contentProof }],
      },
    },
  ]);
  assert.equal(confirmPhase[0].value.success, true);
  assert.equal(confirmPhase[0].value.data.attachments[0].filename, "Inbox quote.pdf");
  assert.equal(confirmPhase[0].value.data.attachments[0].mimeType, "application/pdf");
  assert.equal(confirmPhase[0].value.data.attachments[0].size, inboxBytes.length);
  assert.equal(confirmPhase[0].value.data.attachments[0].bytes.type, "Buffer");
  assert.equal(confirmPhase[0].value.data.attachments[0].bytes.encoding, "base64");
  assert.equal(Buffer.from(confirmPhase[0].value.data.attachments[0].bytes.data, "base64").toString(), "fixture");
  assert.equal(confirmPhase[1].value.success, false);
  assert.equal(confirmPhase[2].value.success, false);

  const journal = fs.readFileSync(path.join(b23Dir, "mail-writes.morrowj1"));
  assert.equal(journal.subarray(0, 8).toString("utf8"), "MORROWJ1");

  fs.writeFileSync(path.join(b23Dir, "settings.json"), JSON.stringify({
    accounts: {
      a: {
        aliases: [
          { address: "support@alias.example.invalid", domain: "" },
          { address: "billing@alias.example.invalid", domain: "" },
        ],
      },
    },
  }));
  mailDb.prepare(`INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, to_json, cc_json, date_iso, list_sort_ts, recipient_headers_json)
    VALUES ('alias-delivered', 'a', 'INBOX', 30, 1, 'thr-alias-1', '<alias1@sender.invalid>', NULL, 'Alias delivered', 'Sender <sender@example.invalid>', '["external@example.invalid"]', '[]', '2026-12-09T00:00:00Z', 4000, '{"originalTo":[],"deliveredTo":["support@alias.example.invalid"],"envelopeTo":[],"replyTo":[]}'),
           ('alias-original', 'a', 'INBOX', 31, 1, 'thr-alias-2', '<alias2@sender.invalid>', '<root2@sender.invalid>', 'Alias original', 'Vendor <vendor@example.invalid>', '["external@example.invalid"]', '[]', '2026-12-09T00:01:00Z', 4100, '{"originalTo":["billing@alias.example.invalid"],"deliveredTo":[],"envelopeTo":[],"references":["<root2@sender.invalid>"]}'),
           ('missing-rh', 'a', 'INBOX', 32, 1, 'thr-missing', '<missing@sender.invalid>', NULL, 'Missing headers', 'Peer <peer@example.invalid>', ?, '[]', '2026-12-09T00:02:00Z', 4200, NULL)`)
    .run(JSON.stringify([owner]));

  const aliasPhase = invokeB23(b23Dir, [
    { channel: "mail:getComposeContext", payload: { accountId: "a", sourceMessageId: "alias-delivered", kind: "reply" } },
    { channel: "mail:getComposeContext", payload: { accountId: "a", sourceMessageId: "alias-original", kind: "all" } },
    { channel: "mail:getComposeContext", payload: { accountId: "a", sourceMessageId: "missing-rh", kind: "reply" } },
  ]);
  assert.equal(aliasPhase[0].value.success, true);
  assert.equal(aliasPhase[0].value.data.fromAddress, "support@alias.example.invalid");
  assert.deepEqual(aliasPhase[0].value.data.replyTo, []);
  assert.equal(aliasPhase[0].value.data.seed.to, "Sender <sender@example.invalid>");
  assert.deepEqual(aliasPhase[0].value.data.seed.references, ["<alias1@sender.invalid>"]);
  assert.equal(aliasPhase[1].value.success, true);
  assert.equal(aliasPhase[1].value.data.fromAddress, "billing@alias.example.invalid");
  assert.deepEqual(aliasPhase[1].value.data.replyTo, []);
  assert.equal(aliasPhase[1].value.data.seed.to, "Vendor <vendor@example.invalid>");
  assert.deepEqual(aliasPhase[1].value.data.seed.references, ["<root2@sender.invalid>", "<alias2@sender.invalid>"]);
  assert.equal(aliasPhase[2].value.success, false);
  assert.equal(aliasPhase[2].value.error.code, "read");

  mailDb.prepare(`INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, text_body, body_complete)
    VALUES ('sent-reply-1', 'a', 'INBOX', 33, 1, 'sent-orig', '<reply-orig@typo.invalid>', '<orig@example.invalid>', 'Re: Agreement', 'bad@typo.invalid', 'bad@typo.invalid', ?, '2026-01-02T00:00:00Z', 4300, 'Reply text', 1)`).run(JSON.stringify([owner]));

  const clearedOverview = invokeB23(b23Dir, [
    { channel: "mail:sentFollowups", payload: { action: "overview" } },
  ]);
  assert.equal(clearedOverview[0].value.success, true);
  assert.equal(clearedOverview[0].value.data.sent.length, 0);
  assert.equal(clearedOverview[0].value.data.history.length, 1);
  assert.equal(clearedOverview[0].value.data.history[0].messageId, "<orig@example.invalid>");
  assert.equal(clearedOverview[0].value.data.history[0].canOpen, true);

  const clearedAt = clearedOverview[0].value.data.history[0].clearedAt;
  const openClearedReceipt = invokeB23(b23Dir, [
    { channel: "mail:sentFollowups", payload: { action: "openReceipt", accountId: "a", messageId: "<orig@example.invalid>", expectedClearedAt: clearedAt } },
  ]);
  assert.equal(openClearedReceipt[0].value.success, true);
  assert.equal(openClearedReceipt[0].value.data.email.id, "sent-reply-1");

  mailDb.close();
}

function checkMissingTemplateSignatureSchema(minimalDir, deleteOnlyDir) {
  const seedAccountsOnly = (dir) => {
    const dbPath = path.join(dir, "mail.sqlite");
    const db = new Database(dbPath);
    db.exec(`
      CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
      INSERT INTO accounts (id, email) VALUES ('a', '${owner}');
    `);
    db.close();
    return dbPath;
  };

  const mailDbPath = seedAccountsOnly(minimalDir);
  const sha256 = (p) => crypto.createHash("sha256").update(fs.readFileSync(p)).digest("hex");
  const beforeSha = sha256(mailDbPath);

  const readPhase = invokeB23(minimalDir, [
    { channel: "mail:listTemplates", payload: { accountId: "a" } },
    { channel: "mail:listSignatures", payload: { accountId: "a" } },
  ]);
  assert.equal(readPhase[0].value.success, true);
  assert.deepEqual(readPhase[0].value.data, []);
  assert.equal(readPhase[1].value.success, true);
  assert.deepEqual(readPhase[1].value.data.signatures, []);
  assert.equal(readPhase[1].value.data.defaultSignatureId, null);
  assert.equal(sha256(mailDbPath), beforeSha, "Read-only list calls must not mutate mail.sqlite");
  for (const suffix of ["-wal", "-shm", "-journal"]) {
    assert.equal(fs.existsSync(`${mailDbPath}${suffix}`), false);
  }

  seedAccountsOnly(deleteOnlyDir);
  const deleteFirst = invokeB23(deleteOnlyDir, [
    { channel: "mail:deleteTemplate", payload: { accountId: "a", id: "11111111-2222-4333-8444-555555555555" } },
  ]);
  assert.equal(deleteFirst[0].value.success, true);
  assert.equal(deleteFirst[0].value.data, true);

  const writePhase = invokeB23(minimalDir, [
    { channel: "mail:saveTemplate", payload: { accountId: "a", name: "Welcome", subject: "Greeting", htmlBody: "<p>Hi</p>" } },
    { channel: "mail:listTemplates", payload: { accountId: "a" } },
    { channel: "mail:upsertSignature", payload: { accountId: "a", name: "Main", text: "-- Owner", isDefault: true, domains: ["work.invalid"] } },
    { channel: "mail:listSignatures", payload: { accountId: "a" } },
  ]);
  assert.equal(writePhase[0].value.success, true);
  const tplId = writePhase[0].value.data.id;
  assert.equal(writePhase[1].value.success, true);
  assert.equal(writePhase[1].value.data.length, 1);
  assert.equal(writePhase[1].value.data[0].id, tplId);
  assert.equal(writePhase[2].value.success, true);
  const sigId = writePhase[2].value.data.id;
  assert.equal(writePhase[3].value.success, true);
  assert.equal(writePhase[3].value.data.defaultSignatureId, sigId);
  assert.equal(writePhase[3].value.data.signatureByDomainPerAccount.a["work.invalid"], sigId);

  const cleanupPhase = invokeB23(minimalDir, [
    { channel: "mail:saveTemplate", payload: { accountId: "a", id: tplId, name: "Welcome v2", subject: "Hi", htmlBody: "<p>Updated</p>" } },
    { channel: "mail:deleteTemplate", payload: { accountId: "a", id: tplId } },
    { channel: "mail:listTemplates", payload: { accountId: "a" } },
    { channel: "mail:deleteSignature", payload: { accountId: "a", id: sigId } },
    { channel: "mail:listSignatures", payload: { accountId: "a" } },
  ]);
  assert.equal(cleanupPhase[0].value.success, true);
  assert.equal(cleanupPhase[1].value.data, true);
  assert.deepEqual(cleanupPhase[2].value.data, []);
  assert.equal(cleanupPhase[3].value.data, true);
  assert.deepEqual(cleanupPhase[4].value.data.signatures, []);
}

async function main() {
  let directory;
  try {
    directory = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-rust-compose-"));
    const result = spawnSync("cargo", ["run", "--quiet", "--locked", "--manifest-path",
      "rust/compose-reply/Cargo.toml", "--example", "parity"], {
      cwd: root, input: JSON.stringify(requests), encoding: "utf8", maxBuffer: 8 * 1024 * 1024,
    });
    if (result.error) throw result.error;
    assert.equal(result.status, 0, result.stderr);
    const actual = JSON.parse(result.stdout);
    assert.equal(actual.length, expected.length);
    for (const [i, request] of requests.entries()) {
      assert.deepEqual(actual[i], expected[i], `case ${i + 1} (${request.op})`);
      if (wires[i]) assert.deepEqual(await wireFields(actual[i]), wires[i], `case ${i + 1} (emitted MIME)`);
    }
    let b23Ran = false;
    if (directory) {
      const b23Dir = path.join(directory, "b23-profile");
      const minimalDir = path.join(directory, "b23-minimal-schema");
      const deleteOnlyDir = path.join(directory, "b23-delete-only-schema");
      fs.mkdirSync(b23Dir, { recursive: true });
      fs.mkdirSync(minimalDir, { recursive: true });
      fs.mkdirSync(deleteOnlyDir, { recursive: true });
      checkB23Ipc(b23Dir);
      checkMissingTemplateSignatureSchema(minimalDir, deleteOnlyDir);
      b23Ran = true;
    }
    const unitRes = spawnCargo(["test", "--locked", "--manifest-path", path.join(root, "rust/compose-reply/Cargo.toml")], {
      encoding: "utf8",
      timeout: 180_000,
    });
    if (unitRes.error) throw unitRes.error;
    assert.equal(unitRes.status, 0, unitRes.stdout + unitRes.stderr);
    console.log(`Rust compose/reply parity passed (${requests.length} cases${b23Ran ? ", 20 B2-3 IPC channels + MORROWJ1 + minimal-schema + unit tests" : ""}).`);
  } finally {
    if (directory) fs.rmSync(directory, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
