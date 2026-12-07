"use strict";

const Database = require("better-sqlite3");
const addressparser = require("nodemailer/lib/addressparser");
const { loadParityFixture } = require("./load-fixture");
const ftsFixture = loadParityFixture("sqlite-fts.json.gz");

const SEARCH_ACCOUNT = "fixture'account";
const BENCH_FORMS = [
  'Ｃafé 東京タワー 한글 ＭＡＩＬ αΣ ΑΣΑ',
  'NOT OR NEAR a b c café CAFÉ',
  '서울 카페 東京 invoice',
  'synthetic archive notice',
];
const SEARCH_FORMS = [
  'Ｃafé 東京タワー 한글 ＭＡＩＬ αΣ ΑΣΑ 𠮷野家 e\u0301',
  'NOT OR NEAR("a") a* b:c %_ café CAFÉ 😺',
  '𠮷'.repeat(40) + ' ' + '𠮷'.repeat(41) + ' ' + 'x'.repeat(81),
  '서울 카페 東京 ㍿ Ⅻ ① ² \u034f𐐀 𑽂 \u{2EBF0}',
  'i İ I ı a\u0903b a\u20DDb \u{10fffd}',
];
const BENCH_PHRASES = ['a "b"', 'OR', 'a*b', 'body:東京', '-café', '"', '', 'x\0OR y'];
const SEARCH_PHRASES = ['a "b"', 'OR', 'a*b', 'body:東京', '-café', '(a+ b)', '"', '', 'x\0OR y'];
const SEARCH_DOCS = ['a b', 'a bait b', 'a:b', 'body 東京', 'café OR', '東京タワー', '"a" "b"', 'x y'];

function calendarDay(value) {
  if (typeof value !== "string" || !/^[0-9]{4}-[0-9]{2}-[0-9]{2}$/.test(value)) {
    throw new Error("Enter a valid search date.");
  }
  const day = new Date(value + "T00:00:00");
  const [year, month, date] = value.split("-").map(Number);
  if (day.getFullYear() !== year || day.getMonth() + 1 !== month || day.getDate() !== date) {
    throw new Error("Enter a valid search date.");
  }
  return day;
}

function dateBounds({ dateFrom, dateThrough }) {
  const from = dateFrom == null || dateFrom === "" ? null : calendarDay(dateFrom);
  const through = dateThrough == null || dateThrough === "" ? null : calendarDay(dateThrough);
  if (from && through && from > through) throw new Error("Start date must be on or before end date.");
  let before;
  if (through) {
    const nextDay = new Date(dateThrough + "T00:00:00Z");
    nextDay.setUTCDate(nextDay.getUTCDate() + 1);
    before = new Date(nextDay.toISOString().slice(0, -1)).toISOString();
  }
  return { from: from?.toISOString(), before };
}

function bareAddress(value) {
  const raw = String(value || "").trim().toLowerCase();
  return /^[^\s<>@]+@[^\s<>@]+\.[^\s<>@]+$/.test(raw) ? raw : "";
}

function matchesToMe(toJson, accountEmail) {
  const owner = bareAddress(accountEmail);
  if (!owner) return 0;
  let recipients;
  try { recipients = JSON.parse(toJson); } catch { return 0; }
  if (!Array.isArray(recipients)) return 0;
  return Number(recipients.some(recipient => {
    if (recipient && typeof recipient === "object") return bareAddress(recipient.address) === owner;
    if (typeof recipient !== "string") return false;
    const direct = bareAddress(recipient);
    if (direct) return direct === owner;
    const terminal = /<([^<>]+)>\s*$/.exec(recipient);
    if (terminal) return bareAddress(terminal[1]) === owner;
    if (/[<>]/.test(recipient)) return false;
    return addressparser(recipient, { flatten: true }).some(row => bareAddress(row.address) === owner);
  }));
}

function firstDraftTo(json) {
  let value;
  try { value = JSON.parse(json); } catch { return ""; }
  const first = (Array.isArray(value) ? value : [value])[0];
  if (typeof first === "string") return first.trim();
  const address = typeof first?.address === "string" ? first.address.trim() : typeof first?.email === "string" ? first.email.trim() : "";
  if (!address) return "";
  const name = typeof first?.name === "string" ? first.name.trim() : "";
  if (!name) return address;
  const label = /["<>,;]/.test(name) ? `"${name.replace(/["\\]/g, "\\$&")}"` : name;
  return `${label} <${address}>`;
}

function seedMailSearchDb(searchDbFile, count, { includeIndexSampleRow2 = false, formsVariant = "parity" } = {}) {
  const raw = new Database(searchDbFile);
  try {
    raw.pragma("journal_mode = OFF");
    raw.pragma("synchronous = OFF");
    raw.exec("BEGIN");
    for (const stmt of ftsFixture.schemaSql) raw.exec(stmt);
    const insAccount = raw.prepare(`INSERT INTO accounts (
      id, email, username, profile, created_at, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls
    ) VALUES (?, 'owner@example.invalid', 'fixture', 'custom', 1, 'imap.invalid', 993, 1, 'smtp.invalid', 465, 1)`);
    const insFolder = raw.prepare("INSERT INTO folders (account_id, path, name, well_known) VALUES (?, ?, ?, ?)");
    for (const id of [SEARCH_ACCOUNT, "large", "small"]) {
      insAccount.run(id);
      insFolder.run(id, "INBOX", "Inbox", "inbox");
      insFolder.run(id, "Archive", "Archive", null);
    }
    const insertMessage = raw.prepare(`INSERT INTO messages (
      id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr,
      to_json, cc_json, bcc_json, date_iso, list_sort_ts, unread, starred, is_draft,
      has_attachments, text_body, attachments_json, body_complete, recipient_headers_json,
      draft_pending, from_display_name, from_address, date_source
    ) VALUES (?, ?, ?, ?, 1, ?, ?, '', ?, ?, '[]', '[]', ?, ?, 0, 0, 0, 0, ?, '[]', 1, '{}', 0, ?, 'sender@example.invalid', ?)`);
    const insertDoc = raw.prepare("INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?, ?, ?, ?)");
    const insertFts = raw.prepare("INSERT INTO message_fts (term, message_id, field) VALUES (?, ?, ?)");

    const { formsCommon, invoice, senderA, senderB, bodyA, bodyB, indexSample } = ftsFixture.seederTokens;
    const activeForms = formsVariant === "bench" ? BENCH_FORMS : SEARCH_FORMS;
    const activeFormTokens = formsVariant === "bench" ? ftsFixture.benchFormsCommon : formsCommon;
    const indexSampleText = includeIndexSampleRow2 ? Array.from({ length: 4001 }, (_, i) => `郵件${i}`).join(" ") : null;
    const accountBoundary = count >= 10_000 ? Math.floor(count * 0.24) : Math.max(4, Math.floor(count * 0.6));

    for (let index = 0; index < count; index++) {
      const id = `fixture-${index}`;
      const accountId = index < 2 ? "small" : index < accountBoundary ? SEARCH_ACCOUNT : "large";
      const folderPath = index % 3 ? "INBOX" : "Archive";
      const subject = includeIndexSampleRow2 && index === 2 ? indexSampleText
        : index % 7 ? "common " + activeForms[index % 4] : "common invoice";
      const fromAddr = index % 11 ? "common <sender@example.invalid>" : "東京 sender";
      const fromDisplay = index % 13 ? "" : "Display sender";
      const textBody = index % 103 ? "common 東京タワー café alpha" : "common rare 東京";
      const dateIso = index % 5 ? "2026-07-01T00:00:00Z" : "2026-08-01T00:00:00Z";
      const dateSource = index % 17 ? "header" : "unknown";
      const toJson = formsVariant === "bench" || index % 3 ? '["owner@example.invalid"]' : '["Zed <another@example.invalid>"]';
      insertMessage.run(id, accountId, folderPath, index + 1, id, subject, fromAddr, toJson, dateIso, Math.floor(index / 4), textBody, fromDisplay, dateSource);
      insertDoc.run(id, subject, fromAddr, textBody);

      const subjToks = includeIndexSampleRow2 && index === 2 ? indexSample
        : index % 7 ? activeFormTokens[index % 4] : invoice;
      for (const term of subjToks) insertFts.run(term, id, "subject");
      for (const term of index % 11 ? senderA : senderB) insertFts.run(term, id, "sender");
      for (const term of index % 103 ? bodyA : bodyB) insertFts.run(term, id, "body");
    }
    raw.exec("COMMIT");
    raw.pragma("journal_mode = DELETE");
  } finally {
    raw.close();
  }
}

module.exports = { SEARCH_ACCOUNT, BENCH_FORMS, BENCH_PHRASES, SEARCH_FORMS, SEARCH_PHRASES, SEARCH_DOCS, dateBounds, matchesToMe, firstDraftTo, seedMailSearchDb };
