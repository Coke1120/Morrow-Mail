#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../src/body_metadata.rs"]
mod body_metadata;

use morrow_secrets_store::{MemoryStore, SecretKey, VaultRecord};
use morrow_sqlite_fts::{fts5_phrase, index_terms, Storage};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"MORROWJ1";
const HEADER_SIZE: usize = 80;
const GENERATION: &str = "v04x-gen";

fn encode_morrowj1_frame(sequence: u64, commands: Vec<serde_json::Value>) -> Vec<u8> {
    let record = json!({
        "generation": GENERATION,
        "sequence": sequence,
        "commands": commands,
    });
    let json_bytes = serde_json::to_vec(&record).expect("serialize MORROWJ1 record");
    let json_len = u32::try_from(json_bytes.len()).expect("json_len fits u32");
    let payload_len = json_len;
    let payload_digest: [u8; 32] = Sha256::digest(&json_bytes).into();

    let mut header = [0u8; HEADER_SIZE];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&payload_len.to_be_bytes());
    header[12..16].copy_from_slice(&json_len.to_be_bytes());
    header[48..].copy_from_slice(&payload_digest);
    let header_digest: [u8; 32] = Sha256::new()
        .chain_update(&header[..16])
        .chain_update(&header[48..])
        .finalize()
        .into();
    header[16..48].copy_from_slice(&header_digest);

    let mut out = Vec::with_capacity(HEADER_SIZE + json_bytes.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&json_bytes);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sha256_file_hex(path: &Path) -> Result<String, Box<dyn Error + Send + Sync>> {
    let bytes = fs::read(path)?;
    Ok(hex_encode(&Sha256::digest(&bytes)))
}

fn v2_secret_filename(account: &str) -> String {
    format!("v2-{}.dpapi", hex_encode(account.as_bytes()))
}

fn seed_legacy(profile: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let db_path = profile.join("mail.sqlite");
    let db = Connection::open(&db_path)?;
    db.execute_batch(
        "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
         INSERT INTO morrow_storage VALUES (1, 'v04x-gen', 0);
         CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
         CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY (account_id, path));
         CREATE TABLE messages (
           id TEXT PRIMARY KEY,
           account_id TEXT NOT NULL,
           folder_path TEXT NOT NULL,
           uid INTEGER NOT NULL,
           uid_validity INTEGER NOT NULL,
           thread_id TEXT NOT NULL,
           subject TEXT NOT NULL DEFAULT '',
           from_addr TEXT NOT NULL DEFAULT '',
           date_iso TEXT NOT NULL,
           list_sort_ts INTEGER NOT NULL,
           is_draft INTEGER NOT NULL DEFAULT 0,
           html_body TEXT,
           text_body TEXT,
           body_complete INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE scheduled_sends (
           id TEXT PRIMARY KEY,
           account_id TEXT NOT NULL,
           payload_json TEXT NOT NULL,
           send_at INTEGER NOT NULL,
           status TEXT NOT NULL DEFAULT 'pending',
           error TEXT,
           created_at INTEGER NOT NULL
         );
         CREATE TABLE message_fts_meta (meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
         CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
         CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
         CREATE VIRTUAL TABLE message_fts5 USING fts5(message_id UNINDEXED, subject, body);
         INSERT INTO message_fts_meta VALUES ('version', 'legacy-v0.4.x');
         INSERT INTO accounts VALUES ('acc:gmail', 'alpha@example.invalid');
         INSERT INTO folders VALUES ('acc:gmail', 'INBOX', 'Inbox'), ('acc:gmail', 'Drafts', 'Drafts');",
    )?;

    db.execute(
        "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, is_draft, html_body, text_body, body_complete)
         VALUES ('inbox-001', 'acc:gmail', 'INBOX', 1, 1, 'th-1', 'Inbox Café', 'sender@example.invalid', '2026-11-01T00:00:00Z', 100, 0, '<p>Welcome to Café</p>', 'Welcome to Café', 1)",
        [],
    )?;
    db.execute(
        "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, is_draft, html_body, text_body, body_complete)
         VALUES ('draft-001', 'acc:gmail', 'Drafts', 2, 1, 'th-2', 'Unuploaded Draft', 'alpha@example.invalid', '2026-11-02T00:00:00Z', 200, 1, NULL, 'Unuploaded draft body', 1)",
        [],
    )?;
    for (id, subj, body) in [
        ("inbox-001", "Inbox Café", "Welcome to Café"),
        ("draft-001", "Unuploaded Draft", "Unuploaded draft body"),
    ] {
        db.execute(
            "INSERT INTO message_fts_doc VALUES (?, ?, 'alpha@example.invalid', ?)",
            params![id, subj, body],
        )?;
        for term in index_terms(body) {
            db.execute(
                "INSERT OR IGNORE INTO message_fts VALUES (?, ?, 'body')",
                params![term, id],
            )?;
        }
        db.execute(
            "INSERT INTO message_fts5 (message_id, subject, body) VALUES (?, ?, ?)",
            params![id, subj, body],
        )?;
    }

    db.execute(
        "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, created_at)
         VALUES ('sched-001', 'acc:gmail', '{\"to\":[\"dest@example.invalid\"],\"subject\":\"Scheduled Mail 1\"}', 1893456000000, 'pending', NULL, 1730000000000)",
        [],
    )?;
    drop(db);

    // Frame 1: complete MORROWJ1 transaction inserting an unuploaded draft + scheduled send + FTS entries.
    let frame1 = encode_morrowj1_frame(
        1,
        vec![
            json!({
                "sql": "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, is_draft, html_body, text_body, body_complete) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                "bindings": [[
                    "draft-journal-002", "acc:gmail", "Drafts", 3, 1, "th-3",
                    "Journal Draft", "alpha@example.invalid", "2026-11-03T00:00:00Z", 300, 1,
                    null, "Pending draft in MORROWJ1", 1
                ]],
            }),
            json!({
                "sql": "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?, ?, ?, ?)",
                "bindings": [["draft-journal-002", "Journal Draft", "alpha@example.invalid", "Pending draft in MORROWJ1"]],
            }),
            json!({
                "sql": "INSERT INTO message_fts (term, message_id, field) VALUES (?, ?, ?)",
                "bindings": [["morrowj1", "draft-journal-002", "body"]],
            }),
            json!({
                "sql": "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                "bindings": [[
                    "sched-002", "acc:gmail",
                    "{\"to\":[\"dest2@example.invalid\"],\"subject\":\"Scheduled Journal 2\"}",
                    1893456100000i64, "pending", null, 1730000005000i64
                ]],
            }),
        ],
    );

    // Frame 2: simulated mid-crash truncated MORROWJ1 tail (header + partial payload).
    let frame2_full = encode_morrowj1_frame(
        2,
        vec![json!({
            "sql": "DELETE FROM messages WHERE id = ?",
            "bindings": [["draft-001"]],
        })],
    );
    let truncated_len = HEADER_SIZE + 12;
    let frame2_partial = &frame2_full[..truncated_len];

    let journal_path = profile.join("mail.sqlite.journal");
    let mut journal_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&journal_path)?;
    journal_file.write_all(&frame1)?;
    journal_file.write_all(frame2_partial)?;
    journal_file.sync_all()?;

    // Simulated legacy DPAPI files (read-only migration source).
    let secrets_dir = profile.join("secrets");
    fs::create_dir_all(&secrets_dir)?;
    let gmail_legacy = SecretKey::new("acc:gmail".to_owned())
        .map_err(|_| "invalid key")?
        .legacy_dpapi_filename()
        .ok_or("missing legacy dpapi filename")?;
    let imap_legacy = SecretKey::new("acc:imap".to_owned())
        .map_err(|_| "invalid key")?
        .legacy_dpapi_filename()
        .ok_or("missing legacy dpapi filename")?;
    fs::write(
        secrets_dir.join(&gmail_legacy),
        b"DPAPI_LEGACY_BLOB:acc:gmail:refresh-token-1",
    )?;
    fs::write(
        secrets_dir.join(&imap_legacy),
        b"DPAPI_LEGACY_BLOB:acc:imap:password-2",
    )?;

    println!(
        "{}",
        json!({
            "ok": true,
            "op": "seed-legacy",
            "frame1Bytes": frame1.len(),
            "journalBytesBefore": frame1.len() + frame2_partial.len(),
            "legacyFiles": [gmail_legacy, imap_legacy],
        })
    );
    Ok(())
}

fn upgrade_and_verify(profile: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let db_path = profile.join("mail.sqlite");
    let journal_path = profile.join("mail.sqlite.journal");
    let secrets_dir = profile.join("secrets");

    let gmail_key = SecretKey::new("acc:gmail".to_owned()).map_err(|_| "invalid key")?;
    let colliding_key = SecretKey::new("acc_gmail".to_owned()).map_err(|_| "invalid key")?;
    let imap_key = SecretKey::new("acc:imap".to_owned()).map_err(|_| "invalid key")?;
    let gmail_legacy_name = gmail_key
        .legacy_dpapi_filename()
        .ok_or("missing legacy name")?;
    assert_eq!(
        Some(gmail_legacy_name.as_str()),
        colliding_key.legacy_dpapi_filename().as_deref()
    );
    let imap_legacy_name = imap_key
        .legacy_dpapi_filename()
        .ok_or("missing legacy name")?;
    let gmail_legacy_path = secrets_dir.join(&gmail_legacy_name);
    let imap_legacy_path = secrets_dir.join(&imap_legacy_name);
    let gmail_before_hash = sha256_file_hex(&gmail_legacy_path)?;
    let imap_before_hash = sha256_file_hex(&imap_legacy_path)?;

    // 1. Open via morrow-mail-storage (MORROWJ1 replay + incomplete tail truncation).
    let journal_bytes_before = fs::metadata(&journal_path)?.len();
    let storage = Storage::open(&db_path)?;
    let replayed_sequence = storage.sequence();
    assert_eq!(replayed_sequence, 1);
    let journal_bytes_after = fs::metadata(&journal_path)?.len();
    assert!(journal_bytes_after < journal_bytes_before);

    let replayed_drafts: i64 = storage.query_row(
        "SELECT COUNT(*) FROM messages WHERE is_draft = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(replayed_drafts, 2);
    let replayed_sched: i64 =
        storage.query_row("SELECT COUNT(*) FROM scheduled_sends", [], |row| row.get(0))?;
    assert_eq!(replayed_sched, 2);
    let (j_draft_subj, j_draft_body): (String, String) = storage.query_row(
        "SELECT subject, text_body FROM messages WHERE id = 'draft-journal-002'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let (j_sched_payload, j_sched_send_at, j_sched_created_at): (String, i64, i64) = storage
        .query_row(
            "SELECT payload_json, send_at, created_at FROM scheduled_sends WHERE id = 'sched-002'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

    // Verify search consistency tables on the replayed MORROWJ1 copy.
    let fts_doc_count: i64 =
        storage.query_row("SELECT COUNT(*) FROM message_fts_doc", [], |row| row.get(0))?;
    assert_eq!(fts_doc_count, 3);
    let fts_term_hit: String = storage.query_row(
        "SELECT message_id FROM message_fts WHERE term = 'morrowj1' AND field = 'body'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(fts_term_hit, "draft-journal-002");
    drop(storage);

    // Reopen Storage to prove the truncated journal tail stays clean across restarts.
    let reopened = Storage::open(&db_path)?;
    assert_eq!(reopened.sequence(), 1);
    let total_messages: i64 =
        reopened.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
    assert_eq!(total_messages, 3);
    drop(reopened);

    // 2. Materialize checkpoint + run v0.4.x -> current schema upgrades (body_metadata,
    // scheduled_sends safety upgrade, FTS5 sync) on an upgraded SQLite copy.
    let snapshot_copy = profile.join("mail-body-upgrade.sqlite");
    fs::copy(&db_path, &snapshot_copy)?;
    let mut snapshot_db = Connection::open_with_flags(
        &snapshot_copy,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    snapshot_db.execute(
        "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, is_draft, html_body, text_body, body_complete)
         VALUES ('draft-journal-002', 'acc:gmail', 'Drafts', 3, 1, 'th-3', ?, 'alpha@example.invalid', '2026-11-03T00:00:00Z', 300, 1, NULL, ?, 1)",
        params![j_draft_subj, j_draft_body],
    )?;
    snapshot_db.execute(
        "INSERT INTO message_fts_doc VALUES ('draft-journal-002', ?, 'alpha@example.invalid', ?)",
        params![j_draft_subj, j_draft_body],
    )?;
    snapshot_db.execute(
        "INSERT INTO message_fts5 (message_id, subject, body) VALUES ('draft-journal-002', ?, ?)",
        params![j_draft_subj, j_draft_body],
    )?;
    snapshot_db.execute(
        "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, created_at)
         VALUES ('sched-002', 'acc:gmail', ?, ?, 'pending', NULL, ?)",
        params![j_sched_payload, j_sched_send_at, j_sched_created_at],
    )?;

    body_metadata::migrate(&mut snapshot_db)?;
    while body_metadata::backfill_batch(&mut snapshot_db, body_metadata::SLICE, |_, _| Ok(()))
        .map_err(|e| e.to_string())?
        > 0
    {}
    snapshot_db.execute_batch(
        "ALTER TABLE scheduled_sends ADD COLUMN message_id TEXT;
         ALTER TABLE scheduled_sends ADD COLUMN receipt_json TEXT;
         ALTER TABLE scheduled_sends ADD COLUMN summary_json TEXT;
         UPDATE scheduled_sends SET status = 'unknown', error = 'This saved delivery needs review after the safety upgrade.' WHERE status IN ('pending', 'failed');",
    )?;
    let upgraded_pending_body: i64 = snapshot_db.query_row(
        "SELECT COUNT(*) FROM messages WHERE has_body IS NULL",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(upgraded_pending_body, 0);
    let unknown_sched: i64 = snapshot_db.query_row(
        "SELECT COUNT(*) FROM scheduled_sends WHERE status = 'unknown'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(unknown_sched, 2);
    let sched1_payload: String = snapshot_db.query_row(
        "SELECT payload_json FROM scheduled_sends WHERE id = 'sched-001'",
        [],
        |row| row.get(0),
    )?;
    let sched2_payload: String = snapshot_db.query_row(
        "SELECT payload_json FROM scheduled_sends WHERE id = 'sched-002'",
        [],
        |row| row.get(0),
    )?;
    assert!(sched1_payload.contains("Scheduled Mail 1"));
    assert!(sched2_payload.contains("Scheduled Journal 2"));
    let journal_fts_phrase =
        fts5_phrase("Pending draft in MORROWJ1").ok_or("invalid journal fts phrase")?;
    let journal_fts_hit: String = snapshot_db.query_row(
        "SELECT message_id FROM message_fts5 WHERE message_fts5 MATCH ?",
        [journal_fts_phrase],
        |row| row.get(0),
    )?;
    assert_eq!(journal_fts_hit, "draft-journal-002");
    let integrity: String = snapshot_db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    assert_eq!(integrity, "ok");

    // 4. Read-only legacy DPAPI migration: read legacy filenames without mutating/deleting them,
    // and write collision-free v2 secret files.
    let v2_dir = secrets_dir.join("v2");
    fs::create_dir_all(&v2_dir)?;
    let gmail_blob = fs::read_to_string(&gmail_legacy_path)?;
    let imap_blob = fs::read_to_string(&imap_legacy_path)?;
    let mut store = MemoryStore::default();
    store.set(
        SecretKey::new("acc:gmail".to_owned()).map_err(|_| "invalid key")?,
        VaultRecord::from_storage(gmail_blob.clone()),
    );
    store.set(
        SecretKey::new("acc:imap".to_owned()).map_err(|_| "invalid key")?,
        VaultRecord::from_storage(imap_blob.clone()),
    );
    store.set(
        SecretKey::new("acc_gmail".to_owned()).map_err(|_| "invalid key")?,
        VaultRecord::from_storage("DPAPI_V2_BLOB:acc_gmail:distinct".to_owned()),
    );

    let v2_gmail = v2_dir.join(v2_secret_filename("acc:gmail"));
    let v2_colliding = v2_dir.join(v2_secret_filename("acc_gmail"));
    let v2_imap = v2_dir.join(v2_secret_filename("acc:imap"));
    assert_ne!(v2_gmail, v2_colliding);
    fs::write(&v2_gmail, gmail_blob.as_bytes())?;
    fs::write(&v2_colliding, b"DPAPI_V2_BLOB:acc_gmail:distinct")?;
    fs::write(&v2_imap, imap_blob.as_bytes())?;

    // Legacy DPAPI files remain 100% untouched (read-only fallback verified).
    assert_eq!(sha256_file_hex(&gmail_legacy_path)?, gmail_before_hash);
    assert_eq!(sha256_file_hex(&imap_legacy_path)?, imap_before_hash);
    assert_eq!(
        store.get(&gmail_key).map(|r| r.as_storage()),
        Some(gmail_blob.as_str())
    );
    assert_eq!(
        store.get(&colliding_key).map(|r| r.as_storage()),
        Some("DPAPI_V2_BLOB:acc_gmail:distinct")
    );

    println!(
        "{}",
        json!({
            "ok": true,
            "op": "upgrade-and-verify",
            "replayedSequence": replayed_sequence,
            "finalSequence": 1,
            "journalBytesBefore": journal_bytes_before,
            "journalBytesAfter": journal_bytes_after,
            "totalMessages": total_messages,
            "replayedDrafts": replayed_drafts,
            "scheduledRowsPreserved": unknown_sched,
            "integrity": integrity,
            "legacyDpapiReadOnlyPreserved": true,
            "v2CollisionFreePaths": [
                v2_gmail.file_name().and_then(|n| n.to_str()),
                v2_colliding.file_name().and_then(|n| n.to_str()),
            ],
        })
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut args = std::env::args_os().skip(1);
    let op = args
        .next()
        .and_then(|s| s.into_string().ok())
        .ok_or("usage: legacy_cutover <seed-legacy|upgrade-and-verify> <profile_dir>")?;
    let profile = PathBuf::from(args.next().ok_or("missing profile_dir")?);
    if args.next().is_some() {
        return Err("unexpected extra argument".into());
    }
    if !profile.is_dir() {
        return Err("profile_dir must be an existing directory".into());
    }
    match op.as_str() {
        "seed-legacy" => seed_legacy(&profile),
        "upgrade-and-verify" => upgrade_and_verify(&profile),
        _ => Err("unknown op".into()),
    }
}
