#![forbid(unsafe_code)]

use crate::identity;
use crate::reply;
use crate::storage::{
    append_morrowj1_record, draft_revision, encode_hex, fail, folder_by_well_known, format_iso_utc,
    get_account, get_message, insert_message_row, json_string_array, load_settings, message_detail,
    now_iso, now_ms, ok, outgoing_has_file_attachments,
    parse_timestamp_ms, profile_dir, random_hex, rfc_message_id, sha256_hex, strip_html_plain,
    table_has_column, with_mail_read, with_mail_read_if_present, with_mail_write, AccountRow,
    ATTACHMENT_CAP,
};
use morrow_ipc_dispatcher::recipients::{
    parse_outgoing_recipients, OutgoingRecipient, MAX_OUTGOING_RECIPIENTS,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_ipc_dispatcher::Window;
use morrow_mail_rules::confirmed_writes::MutationState;
use morrow_mail_rules::queue::{Enqueue, Queue};
use morrow_storage_core::WritePriority;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_WORDING_BYTES: usize = 500_000;
const MAX_OUTBOX_DELAY_MS: i64 = 31_000;
const DRAFT_INBOX_PAGE_FILES: usize = 40;

fn draft_recipient_list(input: Option<&Value>) -> Result<Vec<String>, Value> {
    let Some(val) = input else {
        return Ok(Vec::new());
    };
    let items: Vec<&Value> = if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else if !val.is_null() {
        vec![val]
    } else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(s) = item.as_str() {
            if s.contains(['\r', '\n', '\0']) {
                return Err(fail(
                    "invalid",
                    "Recipients cannot contain control characters.",
                ));
            }
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_addr = obj
            .get("address")
            .or_else(|| obj.get("email"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let raw_name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        if raw_addr.contains(['\r', '\n', '\0']) || raw_name.contains(['\r', '\n', '\0']) {
            return Err(fail(
                "invalid",
                "Recipients cannot contain control characters.",
            ));
        }
        let addr = raw_addr.trim();
        if addr.is_empty() {
            continue;
        }
        let name = raw_name.trim();
        let quoted;
        let label = if name.contains(['"', '<', '>', ',', ';', '\\', '@', ':', '(', ')', '[', ']'])
        {
            quoted = format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
            &quoted
        } else {
            name
        };
        out.push(crate::sender_preview(addr, label));
    }
    Ok(out)
}

fn normalize_agent_todo(value: Option<&Value>) -> Option<Value> {
    let obj = value?.as_object()?;
    let message_id = obj
        .get("messageId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 512 && !has_forbidden_control_char(s))?;
    let account_id = obj
        .get("accountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.len() <= 256 && !has_forbidden_control_char(s))
        .unwrap_or("");
    Some(json!({
        "messageId": message_id,
        "accountId": account_id,
    }))
}

fn extract_normalized_recipient_key(value: &Value) -> Option<String> {
    if let Ok(parsed) = parse_outgoing_recipients(value, "Recipient") {
        if let Some(first) = parsed.first() {
            return Some(first.bare_email.clone());
        }
    }
    let raw = if let Some(s) = value.as_str() {
        s
    } else if let Some(obj) = value.as_object() {
        obj.get("address")
            .or_else(|| obj.get("email"))
            .and_then(Value::as_str)
            .unwrap_or("")
    } else {
        ""
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n', '\0']) {
        return None;
    }
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty() {
        return None;
    }
    Some(inner.to_ascii_lowercase())
}

fn filter_partial_rejected_recipients(parsed_payload: &mut Value, receipt: &Value) {
    let Some(rejected_arr) = receipt.get("rejected").and_then(Value::as_array) else {
        return;
    };
    let accepted_set: HashSet<String> = receipt
        .get("accepted")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(extract_normalized_recipient_key)
                .collect()
        })
        .unwrap_or_default();

    let mut rejected_keys = HashSet::new();
    let mut rejected_entries: Vec<(String, Value)> = Vec::new();
    for item in rejected_arr {
        if let Some(key) = extract_normalized_recipient_key(item) {
            if !accepted_set.contains(&key) && rejected_keys.insert(key.clone()) {
                rejected_entries.push((key, item.clone()));
            }
        }
    }

    let mut selected = HashSet::new();
    let mut filter_field = |field: &str| -> Vec<Value> {
        let Some(val) = parsed_payload.get(field) else {
            return Vec::new();
        };
        let items: Vec<&Value> = if let Some(arr) = val.as_array() {
            arr.iter().collect()
        } else if !val.is_null() {
            vec![val]
        } else {
            return Vec::new();
        };
        let mut kept = Vec::new();
        for item in items {
            if let Some(key) = extract_normalized_recipient_key(item) {
                if rejected_keys.contains(&key) && selected.insert(key) {
                    kept.push(item.clone());
                }
            }
        }
        kept
    };

    let to_kept = filter_field("to");
    let cc_kept = filter_field("cc");
    let mut bcc_kept = filter_field("bcc");

    // Any verified rejected address not matched in original To/Cc/Bcc falls back
    // to Bcc so it is never exposed in visible To/Cc headers.
    for (key, item) in rejected_entries {
        if selected.insert(key) {
            bcc_kept.push(item);
        }
    }

    parsed_payload["to"] = Value::Array(to_kept);
    parsed_payload["cc"] = Value::Array(cc_kept);
    parsed_payload["bcc"] = Value::Array(bcc_kept);
}

fn has_forbidden_control_char(s: &str) -> bool {
    s.chars()
        .any(|c| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}'))
}

struct BlobOwnership {
    other_account: bool,
    same_account_draft_or_scheduled: bool,
    same_account_nondraft: bool,
}

fn blob_ownership(
    conn: &Connection,
    account_id: &str,
    blob_id: &str,
) -> rusqlite::Result<BlobOwnership> {
    let storage_url = format!("local:{blob_id}");
    let mut ownership = BlobOwnership {
        other_account: false,
        same_account_draft_or_scheduled: false,
        same_account_nondraft: false,
    };
    // Include escaped JSON in the prefilter so encoded IDs are checked after decoding.
    let mut stmt = conn.prepare(
        "SELECT account_id, is_draft, attachments_json FROM main.messages
         WHERE instr(attachments_json, ?1) > 0 OR instr(attachments_json, char(92)) > 0",
    )?;
    let rows = stmt.query_map([blob_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (msg_account_id, is_draft, attachments_json) = row?;
        for item in json_string_array(&attachments_json) {
            let item_url = item.get("storageUrl").and_then(Value::as_str).unwrap_or("");
            let matches_url = item_url == storage_url;
            let matches_legacy_id =
                item_url.is_empty() && item.get("id").and_then(Value::as_str) == Some(blob_id);
            if !matches_url && !matches_legacy_id {
                continue;
            }
            if msg_account_id != account_id {
                ownership.other_account = true;
            } else if is_draft == 0 {
                ownership.same_account_nondraft = true;
            } else if matches_url {
                // A draft's legacy ID alone cannot grant access to an existing blob.
                ownership.same_account_draft_or_scheduled = true;
            }
        }
    }
    if table_exists(conn, "scheduled_sends")? {
        let mut stmt = conn.prepare(
            "SELECT account_id, payload_json FROM main.scheduled_sends
             WHERE instr(payload_json, ?1) > 0 OR instr(payload_json, char(92)) > 0",
        )?;
        let rows = stmt.query_map([storage_url.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (sched_account_id, payload_json) = row?;
            let Ok(payload) = serde_json::from_str::<Value>(&payload_json) else {
                continue;
            };
            let matches_url = payload["attachments"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("storageUrl").and_then(Value::as_str) == Some(storage_url.as_str())
                })
            });
            if !matches_url {
                continue;
            }
            if sched_account_id != account_id {
                ownership.other_account = true;
            } else {
                ownership.same_account_draft_or_scheduled = true;
            }
        }
    }
    Ok(ownership)
}

fn valid_blob_id(blob_id: &str) -> bool {
    (1..=200).contains(&blob_id.len()) && !blob_id.chars().any(char::is_control)
}

fn can_use_local_blob(conn: &Connection, account_id: &str, blob_id: &str) -> Result<bool, Value> {
    let ownership = blob_ownership(conn, account_id, blob_id)
        .map_err(|_| fail("mail_db", "Could not verify local attachment ownership."))?;
    Ok(!ownership.other_account
        && (!ownership.same_account_nondraft || ownership.same_account_draft_or_scheduled))
}

#[cfg(test)]
mod blob_ownership_tests {
    use super::*;

    #[test]
    fn encodes_standard_rfc4648_base64() {
        assert_eq!(encode_standard_base64(b""), "");
        assert_eq!(encode_standard_base64(b"f"), "Zg==");
        assert_eq!(encode_standard_base64(b"fo"), "Zm8=");
        assert_eq!(encode_standard_base64(b"foo"), "Zm9v");
        assert_eq!(encode_standard_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_standard_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_standard_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_standard_base64(b"fixture"), "Zml4dHVyZQ==");
        assert_eq!(encode_standard_base64(&[0x00, 0xfb, 0xff]), "APv/");
    }

    #[test]
    fn checks_legacy_and_explicit_attachment_owners() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE messages (account_id TEXT, is_draft INTEGER, attachments_json TEXT);
               INSERT INTO messages VALUES
                 ('owner', 0, '[{"storageUrl":"local:inbox"}]'),
                 ('owner', 0, '[{"id":"\u0061rchive"}]'),
                 ('owner', 1, '[{"id":"inbox"},{"id":"archive"},{"id":"legacy-draft"}]'),
                 ('other', 0, '[{"id":"other-inbox"}]'),
                 ('other', 1, '[{"id":"other-draft"}]'),
                 ('owner', 1, '[{"storageUrl":"local:attached"}]'),
                 ('owner', 0, '[{"storageUrl":"local:attached"},{"storageUrl":"local:pending"}]');
               CREATE TABLE scheduled_sends (account_id TEXT, payload_json TEXT);
               INSERT INTO scheduled_sends VALUES
                 ('owner', '{"attachments":[{"storageUrl":"local:pending"}]}'),
                 ('other', '{"attachments":[{"storageUrl":"local:attached"}]}');"#,
        )
        .unwrap();
        for id in ["inbox", "archive", "other-inbox", "other-draft", "attached"] {
            assert!(!can_use_local_blob(&conn, "owner", id).unwrap(), "{id}");
        }
        for id in ["legacy-draft", "pending", "new-upload"] {
            assert!(can_use_local_blob(&conn, "owner", id).unwrap(), "{id}");
        }
    }

    #[test]
    fn denies_access_when_ownership_rows_cannot_be_read() {
        let conn = Connection::open_in_memory().unwrap();
        let check = || can_use_local_blob(&conn, "owner", "attachment");
        assert_eq!(check().unwrap_err()["value"]["error"]["code"], "mail_db");
        conn.execute_batch(
            "CREATE TABLE messages (account_id TEXT, is_draft INTEGER, attachments_json TEXT);
             CREATE TABLE scheduled_sends (account_id TEXT, payload_json TEXT);
             INSERT INTO scheduled_sends VALUES (NULL, '{\"attachments\":[{\"storageUrl\":\"local:attachment\"}]}');",
        )
        .unwrap();
        assert_eq!(check().unwrap_err()["value"]["error"]["code"], "mail_db");
    }

    struct DraftTestHost {
        dir: std::path::PathBuf,
        events: Vec<(String, Value)>,
    }

    impl DraftTestHost {
        fn new(dir: std::path::PathBuf) -> Self {
            Self {
                dir,
                events: Vec::new(),
            }
        }
    }

    impl Drop for DraftTestHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl SpokeHost for DraftTestHost {
        fn profile_dir(&self) -> Option<&std::path::Path> {
            Some(&self.dir)
        }
        fn window(&self) -> Window {
            Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, channel: &str, payload: Value) {
            self.events.push((channel.to_owned(), payload));
        }
        fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    #[test]
    fn r13_s9_upsert_draft_quotes_at_specials_and_rejects_crlf_in_reply_to() {
        let formatted = draft_recipient_list(Some(&json!([
            { "name": "Alice @ Ops", "address": "alice@example.test" },
            { "name": "Team: Ops (HQ) [1] \\ \"X\"", "address": "team@example.test" }
        ])))
        .unwrap();
        assert_eq!(
            formatted,
            vec![
                "\"Alice @ Ops\" <alice@example.test>".to_owned(),
                "\"Team: Ops (HQ) [1] \\\\ \\\"X\\\"\" <team@example.test>".to_owned()
            ]
        );
        let reparsed = parse_outgoing_recipients(&json!(formatted), "To").unwrap();
        assert_eq!(reparsed.len(), 2);
        assert_eq!(reparsed[0].display_name, "Alice @ Ops");
        assert_eq!(reparsed[0].bare_email, "alice@example.test");
        assert_eq!(reparsed[1].display_name, "Team: Ops (HQ) [1] \\ \"X\"");
        assert_eq!(reparsed[1].bare_email, "team@example.test");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r13-s9-draft-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        mail.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
             CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, payload_json TEXT NOT NULL, send_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', error TEXT, message_id TEXT, receipt_json TEXT, summary_json TEXT, created_at INTEGER NOT NULL);
             INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
             VALUES ('acct-1', 'owner@example.test', 'owner@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 1000, 'Owner Name', '{\"email\":\"owner@example.test\",\"identities\":[{\"email\":\"owner@example.test\",\"name\":\"Owner Name\",\"verified\":true}]}');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'Drafts', 'Drafts', 'drafts');",
        )
        .unwrap();
        drop(mail);

        let mut host = DraftTestHost::new(dir);
        for bad_irt in ["<id@ex>\r\nBcc: x@y.test", "<id@ex>\nX-Bad: 1", "<id@ex>\0"] {
            let res = crate::ipc::dispatch(
                &mut host,
                "mail:upsertDraft",
                &json!({
                    "accountId": "acct-1",
                    "fromAddress": "owner@example.test",
                    "to": [{ "name": "Alice @ Ops", "address": "alice@example.test" }],
                    "subject": "Re: Hello",
                    "inReplyTo": bad_irt,
                    "body": "<p>Hi</p>"
                }),
            )
            .unwrap();
            assert_eq!(res["value"]["error"]["code"], "invalid");
        }
    }

    #[test]
    fn upsert_draft_rejects_resurrection_of_deleted_draft_with_conflict() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-draft-resurrect-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        mail.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
             CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, payload_json TEXT NOT NULL, send_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', error TEXT, message_id TEXT, receipt_json TEXT, summary_json TEXT, created_at INTEGER NOT NULL);
             INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
             VALUES ('acct-1', 'owner@example.test', 'owner@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 1000, 'Owner Name', '{\"email\":\"owner@example.test\",\"identities\":[{\"email\":\"owner@example.test\",\"name\":\"Owner Name\",\"verified\":true}]}');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'Drafts', 'Drafts', 'drafts');",
        )
        .unwrap();
        drop(mail);

        let mut host = DraftTestHost::new(dir.clone());

        // 1. Create a brand-new draft (no emailId / draftRevision).
        let created = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Initial",
                "body": "<p>v1</p>"
            }),
        )
        .unwrap();
        assert_eq!(created["value"]["success"], true);
        let draft_id = created["value"]["data"]["draftId"]
            .as_str()
            .unwrap()
            .to_owned();
        let rev1 = created["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();

        // 2. Normal update of existing draft with matching emailId + draftRevision succeeds.
        let updated = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "emailId": draft_id,
                "draftRevision": rev1,
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Updated",
                "body": "<p>v2</p>"
            }),
        )
        .unwrap();
        assert_eq!(updated["value"]["success"], true);
        let rev2 = updated["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(rev1, rev2);

        // 3. Simulate Window A sending or deleting the draft so get_message returns None.
        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        mail.execute("DELETE FROM messages WHERE id = ?1", [&draft_id])
            .unwrap();
        drop(mail);

        // 4. Window B saves the deleted draft with stale emailId + draftRevision -> must fail with draft_conflict and NOT resurrect.
        let conflict = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "emailId": draft_id,
                "draftRevision": rev2,
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Window B edit",
                "body": "<p>v3</p>"
            }),
        )
        .unwrap();
        assert_eq!(conflict["value"]["success"], false);
        assert_eq!(conflict["value"]["error"]["code"], "draft_conflict");

        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        let count: i64 = mail
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = ?1",
                [&draft_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "deleted draft must not be resurrected");
        drop(mail);

        // 5. Creating a new draft with explicit emailId but without draftRevision still succeeds.
        let explicit_new = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "emailId": "m-draft-explicit-new",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Explicit new",
                "body": "<p>fresh</p>"
            }),
        )
        .unwrap();
        assert_eq!(explicit_new["value"]["success"], true);
        assert_eq!(
            explicit_new["value"]["data"]["draftId"],
            "m-draft-explicit-new"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn setup_scheduled_test_profile(prefix: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-{prefix}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        mail.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
             CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, payload_json TEXT NOT NULL, send_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', error TEXT, message_id TEXT, receipt_json TEXT, summary_json TEXT, created_at INTEGER NOT NULL);
             INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
             VALUES ('acct-1', 'owner@example.test', 'owner@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 1000, 'Owner Name', '{\"email\":\"owner@example.test\",\"identities\":[{\"email\":\"owner@example.test\",\"name\":\"Owner Name\",\"verified\":true}]}');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'Drafts', 'Drafts', 'drafts');",
        )
        .unwrap();
        dir
    }

    #[test]
    fn edit_scheduled_partial_preserves_recipient_roles_and_never_leaks_bcc() {
        let dir = setup_scheduled_test_profile("partial-bcc-leak");
        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        let payload_json = json!({
            "to": ["Alice <Alice@Example.Test>", "bob@example.test"],
            "cc": ["Carol <carol@example.test>", "dave@example.test"],
            "bcc": ["Secret <SECRET@Example.Test>", "hidden-ok@example.test"],
            "subject": "Partial delivery",
            "body": "<p>Body</p>",
            "fromAddress": "owner@example.test",
            "fromDisplayName": "Owner Name"
        })
        .to_string();
        let receipt_json = json!({
            "accepted": ["alice@example.test", "dave@example.test", "hidden-ok@example.test"],
            "rejected": ["BOB@example.test", "carol@example.test", "secret@example.test", "unmatched-bounce@example.test"]
        })
        .to_string();
        mail.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, receipt_json, created_at)
             VALUES ('sched-partial-1', 'acct-1', ?1, ?2, 'partial', ?3, ?4)",
            params![payload_json, now_ms() + 60_000, receipt_json, now_ms()],
        )
        .unwrap();
        drop(mail);

        let mut host = DraftTestHost::new(dir.clone());
        let res = crate::ipc::dispatch(
            &mut host,
            "mail:editScheduled",
            &json!({ "id": "sched-partial-1", "acknowledgeDelivery": true }),
        )
        .unwrap();
        assert_eq!(res["value"]["success"], true);
        let email_id = res["value"]["data"]["emailId"].as_str().unwrap().to_owned();

        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (to_raw, cc_raw, bcc_raw): (String, String, String) = mail
            .query_row(
                "SELECT to_json, cc_json, bcc_json FROM messages WHERE id = ?1",
                [&email_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let to_vals: Vec<String> = serde_json::from_str(&to_raw).unwrap();
        let cc_vals: Vec<String> = serde_json::from_str(&cc_raw).unwrap();
        let bcc_vals: Vec<String> = serde_json::from_str(&bcc_raw).unwrap();

        assert_eq!(to_vals, vec!["bob@example.test".to_owned()]);
        assert_eq!(cc_vals, vec!["Carol <carol@example.test>".to_owned()]);
        assert_eq!(
            bcc_vals,
            vec![
                "Secret <SECRET@Example.Test>".to_owned(),
                "unmatched-bounce@example.test".to_owned(),
            ]
        );
    }

    #[test]
    fn schedule_send_preserves_agent_todo_through_edit_recovery() {
        let dir = setup_scheduled_test_profile("sched-agent-todo");
        let mut host = DraftTestHost::new(dir.clone());
        let future_ms = now_ms() + 120_000;
        let expected_todo = json!({ "messageId": "m-orig-42", "accountId": "acct-1" });

        let scheduled = crate::ipc::dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Follow-up",
                "body": "<p>Hi</p>",
                "sendAt": future_ms,
                "agentTodo": expected_todo,
            }),
        )
        .unwrap();
        assert_eq!(scheduled["value"]["success"], true);
        let sched_id = scheduled["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        let stored_raw: String = mail
            .query_row(
                "SELECT payload_json FROM scheduled_sends WHERE id = ?1",
                [&sched_id],
                |r| r.get(0),
            )
            .unwrap();
        drop(mail);
        let stored: Value = serde_json::from_str(&stored_raw).unwrap();
        assert_eq!(stored["agentTodo"], expected_todo);

        let edited =
            crate::ipc::dispatch(&mut host, "mail:editScheduled", &json!({ "id": sched_id }))
                .unwrap();
        assert_eq!(edited["value"]["success"], true);
        assert_eq!(edited["value"]["data"]["agentTodo"], expected_todo);
    }

    #[test]
    fn restore_scheduled_emits_accounts_updated_event() {
        let dir = setup_scheduled_test_profile("restore-accounts-updated");
        let mut host = DraftTestHost::new(dir);
        let future_ms = now_ms() + 120_000;

        let scheduled = crate::ipc::dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Restore me",
                "body": "<p>Hi</p>",
                "sendAt": future_ms,
            }),
        )
        .unwrap();
        assert_eq!(scheduled["value"]["success"], true);
        let sched_id = scheduled["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let canceled = crate::ipc::dispatch(
            &mut host,
            "mail:cancelScheduled",
            &json!({ "id": sched_id }),
        )
        .unwrap();
        assert_eq!(canceled["value"]["success"], true);
        let snapshot = canceled["value"]["data"]["snapshot"].clone();

        host.events.clear();
        let restored = crate::ipc::dispatch(
            &mut host,
            "mail:restoreScheduled",
            &json!({ "snapshot": snapshot }),
        )
        .unwrap();
        assert_eq!(restored["value"]["success"], true);
        assert!(
            host.events
                .iter()
                .any(|(ch, pl)| ch == "mail:accountsUpdated" && pl["scheduledUpdated"] == true),
            "expected mail:accountsUpdated event on restore, got {:?}",
            host.events
        );
    }

    struct NonDroppingDraftHost {
        dir: std::path::PathBuf,
    }

    impl SpokeHost for NonDroppingDraftHost {
        fn profile_dir(&self) -> Option<&std::path::Path> {
            Some(&self.dir)
        }
        fn window(&self) -> Window {
            Window::Compose
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, _channel: &str, _payload: Value) {}
        fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    fn wait_for_journal_growth(profile: &std::path::Path, baseline_len: u64) {
        let journal = profile.join("mail.morrowj1");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok(meta) = std::fs::metadata(&journal) {
                if meta.len() > baseline_len {
                    // Give the worker thread a brief moment to enter the SQLite write lock wait.
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn upsert_draft_toctou_concurrent_stale_revision_returns_conflict_without_overwrite() {
        let dir = setup_scheduled_test_profile("draft-toctou-stale");
        let mut host = DraftTestHost::new(dir.clone());

        let created = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Initial",
                "body": "<p>v1</p>"
            }),
        )
        .unwrap();
        assert_eq!(created["value"]["success"], true);
        let draft_id = created["value"]["data"]["draftId"]
            .as_str()
            .unwrap()
            .to_owned();
        let rev1 = created["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();

        let journal_baseline = std::fs::metadata(dir.join("mail.morrowj1"))
            .map(|m| m.len())
            .unwrap_or(0);

        // Hold SQLite RESERVED lock so Worker B passes pre-check (reads rev1) then blocks on write.
        let blocker = Connection::open(dir.join("mail.sqlite")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let dir_b = dir.clone();
        let id_b = draft_id.clone();
        let rev_b = rev1.clone();
        let worker_b = std::thread::spawn(move || {
            let mut host_b = NonDroppingDraftHost { dir: dir_b };
            crate::ipc::dispatch(
                &mut host_b,
                "mail:upsertDraft",
                &json!({
                    "accountId": "acct-1",
                    "emailId": id_b,
                    "draftRevision": rev_b,
                    "fromAddress": "owner@example.test",
                    "to": ["alice@example.test"],
                    "subject": "Window B stale edit",
                    "body": "<p>B</p>"
                }),
            )
            .unwrap()
        });

        wait_for_journal_growth(&dir, journal_baseline);

        // Simulate Window A winning the write lock and updating the draft first.
        blocker
            .execute(
                "UPDATE messages SET subject = 'Window A committed', html_body = '<p>A</p>', text_body = 'A' WHERE id = ?1",
                [&draft_id],
            )
            .unwrap();
        blocker.execute_batch("COMMIT;").unwrap();
        drop(blocker);

        let res_b = worker_b.join().unwrap();
        assert_eq!(
            res_b["value"]["success"], false,
            "concurrent stale save must fail with draft_conflict, got {res_b:?}"
        );
        assert_eq!(res_b["value"]["error"]["code"], "draft_conflict");

        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        let subject: String = mail
            .query_row(
                "SELECT subject FROM messages WHERE id = ?1",
                [&draft_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            subject, "Window A committed",
            "stale concurrent save must not overwrite committed draft"
        );
    }

    #[test]
    fn upsert_draft_toctou_midflight_delete_returns_conflict_not_mail_db() {
        let dir = setup_scheduled_test_profile("draft-toctou-delete");
        let mut host = DraftTestHost::new(dir.clone());

        let created = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Initial",
                "body": "<p>v1</p>"
            }),
        )
        .unwrap();
        assert_eq!(created["value"]["success"], true);
        let draft_id = created["value"]["data"]["draftId"]
            .as_str()
            .unwrap()
            .to_owned();
        let rev1 = created["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();

        let journal_baseline = std::fs::metadata(dir.join("mail.morrowj1"))
            .map(|m| m.len())
            .unwrap_or(0);

        let blocker = Connection::open(dir.join("mail.sqlite")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let dir_b = dir.clone();
        let id_b = draft_id.clone();
        let rev_b = rev1.clone();
        let worker_b = std::thread::spawn(move || {
            let mut host_b = NonDroppingDraftHost { dir: dir_b };
            crate::ipc::dispatch(
                &mut host_b,
                "mail:upsertDraft",
                &json!({
                    "accountId": "acct-1",
                    "emailId": id_b,
                    "draftRevision": rev_b,
                    "fromAddress": "owner@example.test",
                    "to": ["alice@example.test"],
                    "subject": "Window B after delete",
                    "body": "<p>B</p>"
                }),
            )
            .unwrap()
        });

        wait_for_journal_growth(&dir, journal_baseline);

        // Simulate Window A deleting/sending the draft before Worker B enters write tx.
        blocker
            .execute("DELETE FROM messages WHERE id = ?1", [&draft_id])
            .unwrap();
        blocker.execute_batch("COMMIT;").unwrap();
        drop(blocker);

        let res_b = worker_b.join().unwrap();
        assert_eq!(res_b["value"]["success"], false);
        assert_eq!(
            res_b["value"]["error"]["code"], "draft_conflict",
            "mid-flight deleted draft must return draft_conflict, got {res_b:?}"
        );

        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        let count: i64 = mail
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = ?1",
                [&draft_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "deleted draft must not be resurrected");
    }

    #[test]
    fn upsert_draft_sequential_incrementing_revisions_succeed() {
        let dir = setup_scheduled_test_profile("draft-seq-rev");
        let mut host = DraftTestHost::new(dir);

        let r1 = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Rev 1",
                "body": "<p>1</p>"
            }),
        )
        .unwrap();
        assert_eq!(r1["value"]["success"], true);
        let draft_id = r1["value"]["data"]["draftId"].as_str().unwrap().to_owned();
        let rev1 = r1["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();

        let r2 = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "emailId": draft_id,
                "draftRevision": rev1,
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Rev 2",
                "body": "<p>2</p>"
            }),
        )
        .unwrap();
        assert_eq!(r2["value"]["success"], true);
        let rev2 = r2["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(rev1, rev2);

        let r3 = crate::ipc::dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "emailId": draft_id,
                "draftRevision": rev2,
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Rev 3",
                "body": "<p>3</p>"
            }),
        )
        .unwrap();
        assert_eq!(r3["value"]["success"], true);
        let rev3 = r3["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(rev2, rev3);
    }

    #[test]
    fn cancel_scheduled_db_locked_returns_mail_db_instead_of_not_found() {
        let dir = setup_scheduled_test_profile("cancel-sched-locked");
        let mut host = DraftTestHost::new(dir.clone());
        let future_ms = now_ms() + 120_000;

        let scheduled = crate::ipc::dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Locked cancel",
                "body": "<p>Body</p>",
                "sendAt": future_ms,
            }),
        )
        .unwrap();
        assert_eq!(scheduled["value"]["success"], true);
        let sched_id = scheduled["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let blocker = Connection::open(dir.join("mail.sqlite")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let mut conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let mut events = Vec::new();
        let res =
            handle_cancel_scheduled_inner(&dir, &mut conn, &json!({ "id": sched_id }), &mut events);
        assert_eq!(res["value"]["success"], false);
        assert_eq!(
            res["value"]["error"]["code"], "mail_db",
            "locked DB cancel must return mail_db instead of not-found, got {res:?}"
        );
        assert!(events.is_empty());

        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(blocker);
        drop(conn);

        let canceled = crate::ipc::dispatch(
            &mut host,
            "mail:cancelScheduled",
            &json!({ "id": sched_id }),
        )
        .unwrap();
        assert_eq!(canceled["value"]["success"], true);
    }

    #[test]
    fn edit_scheduled_db_locked_returns_mail_db_instead_of_sending() {
        let dir = setup_scheduled_test_profile("edit-sched-locked");
        let mut host = DraftTestHost::new(dir.clone());
        let future_ms = now_ms() + 120_000;

        let scheduled = crate::ipc::dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Locked edit",
                "body": "<p>Body</p>",
                "sendAt": future_ms,
            }),
        )
        .unwrap();
        assert_eq!(scheduled["value"]["success"], true);
        let sched_id = scheduled["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let blocker = Connection::open(dir.join("mail.sqlite")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let mut conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let mut events = Vec::new();
        let res =
            handle_edit_scheduled_inner(&dir, &mut conn, &json!({ "id": sched_id }), &mut events);
        assert_eq!(res["value"]["success"], false);
        assert_eq!(
            res["value"]["error"]["code"], "mail_db",
            "locked DB edit must return mail_db instead of sending, got {res:?}"
        );
        assert!(events.is_empty());

        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(blocker);

        // Also verify DELETE error inside the Immediate transaction maps to mail_db and rolls back.
        conn.execute_batch(
            "CREATE TEMP TRIGGER fail_sched_delete BEFORE DELETE ON scheduled_sends BEGIN SELECT RAISE(ABORT, 'delete failed'); END;",
        )
        .unwrap();
        let res_del =
            handle_edit_scheduled_inner(&dir, &mut conn, &json!({ "id": sched_id }), &mut events);
        assert_eq!(res_del["value"]["success"], false);
        assert_eq!(
            res_del["value"]["error"]["code"], "mail_db",
            "DELETE error in edit must return mail_db instead of sending, got {res_del:?}"
        );
        let draft_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages WHERE is_draft = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(draft_count, 0, "failed DELETE must roll back draft insert");
        drop(conn);

        let edited =
            crate::ipc::dispatch(&mut host, "mail:editScheduled", &json!({ "id": sched_id }))
                .unwrap();
        assert_eq!(edited["value"]["success"], true);
    }
}

struct ValidatedRecipients {
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
}

fn parse_and_validate_recipients(payload: &Value) -> Result<ValidatedRecipients, Value> {
    let to_recipients = parse_outgoing_recipients(payload.get("to").unwrap_or(&Value::Null), "To")
        .map_err(|msg| fail("invalid", &msg))?;
    let cc_recipients = parse_outgoing_recipients(payload.get("cc").unwrap_or(&Value::Null), "Cc")
        .map_err(|msg| fail("invalid", &msg))?;
    let bcc_recipients =
        parse_outgoing_recipients(payload.get("bcc").unwrap_or(&Value::Null), "Bcc")
            .map_err(|msg| fail("invalid", &msg))?;
    let total_recipients = to_recipients.len() + cc_recipients.len() + bcc_recipients.len();
    if total_recipients == 0 {
        return Err(fail("invalid", "Add a recipient."));
    }
    if total_recipients > MAX_OUTGOING_RECIPIENTS {
        return Err(fail("invalid", "Add at most 1000 recipients per message."));
    }
    Ok(ValidatedRecipients {
        to: to_recipients
            .iter()
            .map(OutgoingRecipient::canonical)
            .collect(),
        cc: cc_recipients
            .iter()
            .map(OutgoingRecipient::canonical)
            .collect(),
        bcc: bcc_recipients
            .iter()
            .map(OutgoingRecipient::canonical)
            .collect(),
    })
}

fn resolve_attachments(
    conn: &Connection,
    account_id: &str,
    attachments: Option<&Value>,
    hydrate_email_id: Option<&str>,
) -> Result<(Vec<Value>, u64), Value> {
    let Some(items) = attachments.and_then(Value::as_array) else {
        return Ok((Vec::new(), 0));
    };
    if items.len() > 25 {
        return Err(fail("invalid", "Attach at most 25 files per message."));
    }
    let mut resolved = Vec::with_capacity(items.len());
    let mut total: u64 = 0;
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(fail("invalid", "Each attachment must be an object."));
        };
        let storage_url = obj.get("storageUrl").and_then(Value::as_str).unwrap_or("");
        let mut entry = Value::Object(obj.clone());
        let size = if let Some(blob_id) = storage_url.strip_prefix("local:") {
            if !valid_blob_id(blob_id) {
                return Err(fail(
                    "invalid",
                    "An attachment has an invalid local storage reference.",
                ));
            }
            let blob_len: Option<i64> = conn
                .query_row(
                    "SELECT length(data) FROM blobs WHERE id COLLATE BINARY = ?1",
                    [blob_id],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten();
            match blob_len {
                Some(len) if len > 0 => {
                    if !can_use_local_blob(conn, account_id, blob_id)? {
                        return Err(fail(
                            "invalid",
                            "That attachment cannot be used with this draft or mailbox.",
                        ));
                    }
                    let len_u = u64::try_from(len).unwrap_or(0);
                    entry["size"] = json!(len_u);
                    len_u
                }
                Some(_) => {
                    return Err(fail(
                        "invalid",
                        "An attachment file is empty. Reattach the file before continuing.",
                    ));
                }
                None => {
                    return Err(fail(
                        "attachment_missing",
                        "An attachment file could not be found in local storage. Reopen the draft to retry.",
                    ));
                }
            }
        } else if let Some(source_email_id) = hydrate_email_id {
            let raw_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            if raw_id.is_empty() || raw_id.chars().any(char::is_control) {
                return Err(fail(
                    "draft_prepare",
                    "A draft attachment is unavailable locally. Reload the draft to retry.",
                ));
            }
            let cached_bytes: Option<Vec<u8>> = if has_table(conn, "attachment_bytes") {
                conn.query_row(
                    "SELECT data FROM main.attachment_bytes
                     WHERE account_id COLLATE BINARY = ?1
                       AND email_id COLLATE BINARY = ?2
                       AND attachment_id COLLATE BINARY = ?3
                     LIMIT 1",
                    params![account_id, source_email_id, raw_id],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten()
            } else {
                None
            };
            let data_bytes: Option<Vec<u8>> =
                if cached_bytes.as_ref().is_some_and(|b| !b.is_empty()) {
                    cached_bytes
                } else {
                    if !valid_blob_id(raw_id) || !can_use_local_blob(conn, account_id, raw_id)? {
                        return Err(fail(
                            "draft_prepare",
                            "A draft attachment is unavailable locally. Reload the draft to retry.",
                        ));
                    }
                    conn.query_row(
                        "SELECT data FROM blobs WHERE id COLLATE BINARY = ?1",
                        [raw_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                };
            let Some(bytes) = data_bytes.filter(|b| !b.is_empty()) else {
                return Err(fail(
                    "draft_prepare",
                    "A draft attachment is unavailable locally. Reload the draft to retry.",
                ));
            };
            let new_id = random_hex(9);
            let filename = obj
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("attachment");
            let mime = obj
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream");
            if !has_table(conn, "blobs")
                && conn
                    .execute_batch(
                        "CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
                    )
                    .is_err()
            {
                return Err(fail("mail_db", "Could not stage attachment blob."));
            }
            conn.execute(
                "INSERT INTO blobs (id, filename, mime, data) VALUES (?1, ?2, ?3, ?4)",
                params![new_id, filename, mime, bytes],
            )
            .map_err(|_| fail("mail_db", "Could not stage attachment blob."))?;
            let len_u = bytes.len() as u64;
            entry["id"] = json!(new_id);
            entry["storageUrl"] = json!(format!("local:{new_id}"));
            entry["size"] = json!(len_u);
            len_u
        } else {
            let stated = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
            if stated == 0 {
                return Err(fail(
                    "invalid",
                    "An attachment has invalid metadata. Reattach it before saving.",
                ));
            }
            stated
        };
        total = total.saturating_add(size);
        if total > ATTACHMENT_CAP {
            return Err(fail(
                "attachment_limit",
                "Attachments exceed the 25 MiB outgoing limit.",
            ));
        }
        resolved.push(entry);
    }
    Ok((resolved, total))
}

fn validate_outgoing_identity(
    account: &AccountRow,
    settings: &Value,
    payload: &Value,
) -> Result<(String, String), Value> {
    let requested_from = payload
        .get("fromAddress")
        .and_then(Value::as_str)
        .unwrap_or("");
    let requested_name = payload.get("fromDisplayName").filter(|v| !v.is_null());
    if let Some(name_val) = requested_name {
        let Some(name_str) = name_val.as_str() else {
            return Err(fail(
                "invalid_from",
                "Use text on one line for your sender name.",
            ));
        };
        if let Err(msg) = identity::display_name(name_str) {
            return Err(fail("invalid_from", msg));
        }
    }
    let resolved = identity::outgoing_identity(
        &account.to_identity_input(),
        settings,
        requested_from,
        requested_name,
    )
    .map_err(|msg| fail("invalid_from", msg))?;
    Ok((
        resolved["fromAddress"].as_str().unwrap_or("").to_owned(),
        resolved["fromDisplayName"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
    ))
}

pub fn handle_get_compose_context(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    match with_mail_read(host, |conn| {
        Ok(handle_get_compose_context_inner(&profile, conn, payload))
    }) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_get_compose_context_inner(profile: &Path, conn: &Connection, payload: &Value) -> Value {
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail("not-found", "Choose a connected mailbox.");
    };
    let Some(account) = get_account(conn, account_id) else {
        return fail("not-found", "Choose a connected mailbox.");
    };
    let settings = load_settings(profile);
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("new");
    let explicit_from = payload
        .get("fromAddress")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !explicit_from.is_empty() {
        if let Err(err) = identity::outgoing_identity(
            &account.to_identity_input(),
            &settings,
            explicit_from,
            None,
        ) {
            return fail("invalid_from", err);
        }
    }
    let message = match payload.get("sourceMessageId").and_then(Value::as_str) {
        Some(source_id) if !source_id.is_empty() => {
            let Some(row) = get_message(conn, source_id) else {
                return fail(
                    "invalid",
                    "The source message does not belong to this mailbox.",
                );
            };
            if row.account_id != account.id {
                return fail(
                    "invalid",
                    "The source message does not belong to this mailbox.",
                );
            }
            if matches!(kind, "reply" | "all") {
                let rh = row
                    .recipient_headers_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .filter(Value::is_object);
                let Some(rh) = rh else {
                    return fail(
                        "read",
                        "Reply headers could not be downloaded. Reopen the message to retry before replying.",
                    );
                };
                if !rh
                    .get("replyTo")
                    .is_none_or(|v| v.is_null() || v.is_array())
                {
                    return fail(
                        "read",
                        "Reply headers could not be downloaded. Reopen the message to retry before replying.",
                    );
                }
            }
            let mut detail = message_detail(&row);
            if !detail["replyTo"].is_array() {
                detail["replyTo"] = json!([]);
            }
            if detail["from"].as_str().unwrap_or("").trim().is_empty()
                && !row.from_address.trim().is_empty()
            {
                detail["from"] = json!(row.from_address);
            }
            Some(detail)
        }
        _ => None,
    };
    let msg_val = message.clone().unwrap_or(Value::Null);
    let mut resolved = identity::resolve(
        &account.to_view_value(),
        &msg_val,
        &settings,
        kind,
        explicit_from,
    );
    if let Some(msg) = message {
        resolved["replyTo"] = if msg["replyTo"].is_array() {
            msg["replyTo"].clone()
        } else {
            json!([])
        };
        if matches!(kind, "reply" | "all" | "forward") {
            let mut seed = reply::seed(&msg, kind, &resolved["selfAddresses"]);
            if matches!(kind, "reply" | "all") {
                let refs = reply::reply_references(&msg);
                if !refs.is_empty() {
                    seed["references"] = json!(refs);
                }
            }
            resolved["seed"] = seed;
        }
    }
    resolved["settings"] = settings;
    ok(resolved)
}

pub fn handle_prepare_draft(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    if payload.get("inboxAttachmentReview").is_some() || payload.get("strictLocal").is_some() {
        return handle_prepare_draft_inbox_attachments(host, payload);
    }
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |conn| {
        Ok(handle_prepare_draft_inner(conn, &payload_owned))
    }) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_prepare_draft_inner(conn: &mut Connection, payload: &Value) -> Value {
    let Some(email_id) = payload.get("emailId").and_then(Value::as_str) else {
        return fail("draft_prepare", "That draft is no longer available.");
    };
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(_) => return fail("mail_db", "Could not start draft preparation."),
    };
    let Some(row) = get_message(&tx, email_id) else {
        return fail("draft_prepare", "That draft is no longer available.");
    };
    if let Some(req_acc) = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if req_acc != row.account_id {
            return fail(
                "draft_prepare",
                "That draft does not belong to this mailbox.",
            );
        }
    }
    if row.is_draft == 0
        || row.body_complete != 1
        || row.body_warning.as_deref().is_some_and(|w| !w.is_empty())
    {
        return fail(
            "draft_prepare",
            "The complete draft body could not be downloaded. Reopen it to retry. The saved draft was retained. Retry from Drafts; nothing was sent.",
        );
    }
    let revision = draft_revision(&row);
    if payload.get("draftRevision").and_then(Value::as_str) != Some(revision.as_str()) {
        return fail(
            "draft_prepare",
            "This draft changed. Reopen the current revision before editing.",
        );
    }
    let raw_attachments = Value::Array(json_string_array(&row.attachments_json));
    let attachments =
        match resolve_attachments(&tx, &row.account_id, Some(&raw_attachments), Some(&row.id)) {
            Ok((list, _)) => list,
            Err(err) => return err,
        };
    if tx.commit().is_err() {
        return fail("mail_db", "Could not finish draft preparation.");
    }
    let mut detail = message_detail(&row);
    detail["attachments"] = Value::Array(attachments);
    ok(json!({ "email": detail }))
}

pub fn handle_upsert_draft(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    let (reply, events) = match with_mail_write(host, WritePriority::Foreground, move |conn| {
        let mut events = Vec::new();
        let reply = handle_upsert_draft_inner(&profile, conn, &payload_owned, &mut events);
        Ok((reply, events))
    }) {
        Ok(res) => res,
        Err(err) => return err,
    };
    for (channel, event_payload) in events {
        host.emit_event(channel, event_payload);
    }
    reply
}

fn handle_upsert_draft_inner(
    profile: &Path,
    conn: &mut Connection,
    payload: &Value,
    events: &mut Vec<(&'static str, Value)>,
) -> Value {
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail("not-found", "Choose an account before saving a draft.");
    };
    let Some(account) = get_account(conn, account_id) else {
        return fail("not-found", "Choose an account before saving a draft.");
    };
    let settings = load_settings(profile);
    let (from_address, from_display_name) =
        match validate_outgoing_identity(&account, &settings, payload) {
            Ok(pair) => pair,
            Err(err) => return err,
        };
    let Some(drafts_path) = folder_by_well_known(conn, &account.id, "drafts") else {
        return fail("not-found", "This account has no Drafts folder.");
    };
    let requested_email_id = payload
        .get("emailId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let requested_revision = payload
        .get("draftRevision")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let email_id =
        requested_email_id.map_or_else(|| format!("m-draft-{}", random_hex(9)), str::to_owned);
    let existing = get_message(conn, &email_id);
    if let Some(ref row) = existing {
        if row.account_id != account.id || row.is_draft == 0 {
            return fail("invalid", "That draft does not belong to this mailbox.");
        }
        if let Some(req_rev) = requested_revision {
            if req_rev != draft_revision(row) {
                return fail(
                    "draft_conflict",
                    "This draft changed in another window. Your text is still here; keep a copy before reopening the saved draft.",
                );
            }
        }
    } else if requested_email_id.is_some() && requested_revision.is_some() {
        return fail(
            "draft_conflict",
            "This draft changed or was removed in another window. Your text is still here; keep a copy before reopening the saved draft.",
        );
    }

    let (attachments, _) =
        match resolve_attachments(conn, &account.id, payload.get("attachments"), None) {
            Ok(v) => v,
            Err(err) => return err,
        };
    let subject = payload
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if subject.contains(['\r', '\n', '\0']) {
        return fail("invalid", "Subject cannot contain control characters.");
    }
    let html = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let text = strip_html_plain(&html);
    let snippet: String = text.chars().take(180).collect();
    let to_list = match draft_recipient_list(payload.get("to")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let cc_list = match draft_recipient_list(payload.get("cc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let bcc_list = match draft_recipient_list(payload.get("bcc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let date_iso = now_iso();
    let sort_ts = now_ms();
    let message_id = rfc_message_id(&account.email);
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&email_id)
        .to_owned();
    let in_reply_to = payload
        .get("inReplyTo")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if in_reply_to
        .as_deref()
        .is_some_and(|s| s.contains(['\r', '\n', '\0']))
    {
        return fail("invalid", "Reply header cannot contain control characters.");
    }
    let attachments_json = serde_json::to_string(&attachments).unwrap_or_else(|_| "[]".to_owned());
    let to_json = serde_json::to_string(&to_list).unwrap_or_else(|_| "[]".to_owned());
    let cc_json = serde_json::to_string(&cc_list).unwrap_or_else(|_| "[]".to_owned());
    let bcc_json = serde_json::to_string(&bcc_list).unwrap_or_else(|_| "[]".to_owned());
    let has_attachments = outgoing_has_file_attachments(&attachments);

    let intent_payload = serde_json::to_vec(&json!({
        "emailId": email_id,
        "fromAddress": from_address,
        "to": to_list,
        "cc": cc_list,
        "bcc": bcc_list,
        "subject": subject,
        "messageId": message_id,
    }))
    .unwrap_or_default();
    if let Err(err) = append_morrowj1_record(
        profile,
        &format!("draft:{email_id}:{message_id}"),
        &account.id,
        "mail.upsertDraft",
        &intent_payload,
        MutationState::IntentLogged,
        None,
    ) {
        return err;
    }

    let (revision, detached_gmail) = {
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(t) => t,
            Err(_) => return fail("mail_db", "Could not start draft transaction."),
        };
        let current = get_message(&tx, &email_id);
        let detached_gmail = if let Some(ref row) = current {
            if row.account_id != account.id || row.is_draft == 0 {
                return fail("invalid", "That draft does not belong to this mailbox.");
            }
            if let Some(req_rev) = requested_revision {
                if req_rev != draft_revision(row) {
                    return fail(
                        "draft_conflict",
                        "This draft changed in another window. Your text is still here; keep a copy before reopening the saved draft.",
                    );
                }
            }
            let detached = account.mail_transport == "gmail_api" && row.uid > 0;
            if let Err(err) = update_draft_row_in_tx(
                &tx,
                &DraftSaveParams {
                    email_id: &email_id,
                    drafts_path: &drafts_path,
                    thread_id: &thread_id,
                    subject: &subject,
                    snippet: &snippet,
                    from_address: &from_address,
                    from_display_name: &from_display_name,
                    message_id: &message_id,
                    to_json: &to_json,
                    cc_json: &cc_json,
                    bcc_json: &bcc_json,
                    date_iso: &date_iso,
                    sort_ts,
                    has_attachments,
                    attachments_json: &attachments_json,
                    html: &html,
                    text: &text,
                    in_reply_to: in_reply_to.as_deref(),
                    detached_gmail: detached,
                },
            ) {
                return err;
            }
            detached
        } else if (requested_email_id.is_some() && requested_revision.is_some())
            || existing.is_some()
        {
            return fail(
                "draft_conflict",
                "This draft changed or was removed in another window. Your text is still here; keep a copy before reopening the saved draft.",
            );
        } else {
            let rec = json!({
                "id": email_id,
                "accountId": account.id,
                "folderPath": drafts_path,
                "uid": 0,
                "uidValidity": 0,
                "threadId": thread_id,
                "rfcMessageId": message_id,
                "inReplyTo": in_reply_to,
                "subject": subject,
                "snippet": snippet,
                "from": from_address,
                "fromDisplayName": from_display_name,
                "toJson": to_json,
                "ccJson": cc_json,
                "bccJson": bcc_json,
                "date": date_iso,
                "listSortTs": sort_ts,
                "unread": false,
                "starred": false,
                "isDraft": true,
                "draftPending": true,
                "hasAttachments": has_attachments,
                "htmlBody": html,
                "textBody": text,
                "attachmentsJson": attachments_json,
                "bodyComplete": true,
            });
            if let Err(err) = insert_message_row(&tx, &rec) {
                return err;
            }
            false
        };

        let updated = match get_message(&tx, &email_id) {
            Some(row) => row,
            None => return fail("mail_db", "Saved draft could not be read back."),
        };
        let revision = draft_revision(&updated);
        let _ = tx.execute(
            "UPDATE folders SET total = (SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND folder_path = ?2)
             WHERE account_id = ?1 AND path = ?2",
            params![account.id, drafts_path],
        );
        if tx.commit().is_err() {
            return fail("mail_db", "Could not commit draft update.");
        }
        (revision, detached_gmail)
    };
    let _ = append_morrowj1_record(
        profile,
        &format!("draft:{email_id}:{message_id}"),
        &account.id,
        "mail.upsertDraft",
        &intent_payload,
        MutationState::Confirmed,
        Some(revision.clone()),
    );
    events.push((
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": drafts_path }),
    ));
    events.push(("mail:accountsUpdated", json!({ "accountId": account.id })));
    ok(json!({
        "emailId": email_id,
        "draftId": email_id,
        "draftRevision": revision,
        "fromAddress": from_address,
        "fromDisplayName": from_display_name,
        "remoteSaved": false,
        "warning": if detached_gmail {
            "The earlier Gmail draft could not be linked safely and was retained on the server. This Save creates a new server copy."
        } else {
            ""
        }
    }))
}

struct DraftSaveParams<'a> {
    email_id: &'a str,
    drafts_path: &'a str,
    thread_id: &'a str,
    subject: &'a str,
    snippet: &'a str,
    from_address: &'a str,
    from_display_name: &'a str,
    message_id: &'a str,
    to_json: &'a str,
    cc_json: &'a str,
    bcc_json: &'a str,
    date_iso: &'a str,
    sort_ts: i64,
    has_attachments: bool,
    attachments_json: &'a str,
    html: &'a str,
    text: &'a str,
    in_reply_to: Option<&'a str>,
    detached_gmail: bool,
}

fn update_draft_row_in_tx(tx: &Connection, p: &DraftSaveParams<'_>) -> Result<(), Value> {
    let changed = tx
        .execute(
            "UPDATE messages SET
               folder_path = ?1, thread_id = ?2, subject = ?3, snippet = ?4,
               from_addr = ?5, rfc_message_id = ?6, to_json = ?7, cc_json = ?8,
               bcc_json = ?9, date_iso = ?10, list_sort_ts = ?11, is_draft = 1,
               has_attachments = ?12, attachments_json = ?13, html_body = ?14,
               text_body = ?15, body_complete = 1, in_reply_to = ?16
             WHERE id = ?17 AND is_draft = 1",
            params![
                p.drafts_path,
                p.thread_id,
                p.subject,
                p.snippet,
                p.from_address,
                p.message_id,
                p.to_json,
                p.cc_json,
                p.bcc_json,
                p.date_iso,
                p.sort_ts,
                i64::from(p.has_attachments),
                p.attachments_json,
                p.html,
                p.text,
                p.in_reply_to,
                p.email_id,
            ],
        )
        .map_err(|_| fail("mail_db", "Failed updating local draft."))?;
    if changed != 1 {
        return Err(fail(
            "draft_conflict",
            "This draft changed or was removed in another window. Your text is still here; keep a copy before reopening the saved draft.",
        ));
    }
    if table_has_column(tx, "messages", "from_address") {
        let _ = tx.execute(
            "UPDATE messages SET from_address = ?1, from_display_name = ?2 WHERE id = ?3",
            params![p.from_address, p.from_display_name, p.email_id],
        );
    }
    if table_has_column(tx, "messages", "body_warning") {
        let _ = tx.execute(
            "UPDATE messages SET body_warning = NULL WHERE id = ?1",
            [p.email_id],
        );
    }
    if table_has_column(tx, "messages", "draft_pending") {
        let _ = tx.execute(
            "UPDATE messages SET draft_pending = 1 WHERE id = ?1",
            [p.email_id],
        );
    }
    if p.detached_gmail {
        let _ = tx.execute(
            "UPDATE messages SET uid = 0, uid_validity = 0 WHERE id = ?1",
            [p.email_id],
        );
    }
    Ok(())
}

pub fn handle_read_draft_wording(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    match with_mail_read(host, |conn| Ok(handle_read_draft_wording_inner(conn, payload))) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_read_draft_wording_inner(conn: &Connection, payload: &Value) -> Value {
    let email_id = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(row) = get_message(conn, email_id) else {
        return fail(
            "draft_unavailable",
            "That draft is no longer available in this mailbox.",
        );
    };
    let drafts_path = folder_by_well_known(conn, &row.account_id, "drafts").unwrap_or_default();
    if row.is_draft == 0
        || row.account_id != account_id
        || get_account(conn, account_id).is_none()
        || row.folder_path != drafts_path
    {
        return fail(
            "draft_unavailable",
            "That draft is no longer available in this mailbox.",
        );
    }
    let body_epoch = payload
        .get("bodyEpoch")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if row.body_complete != 1 || row.body_warning.as_deref().is_some_and(|w| !w.is_empty()) {
        return fail(
            "draft_unavailable",
            "The complete wording is not available on this computer. Open the draft to finish downloading it.",
        );
    }
    let revision = draft_revision(&row);
    let purpose = payload.get("purpose").and_then(Value::as_str).unwrap_or("");
    match purpose {
        "compare" => {
            let req_rev = payload
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or("");
            let valid_hex = req_rev.len() == 64
                && req_rev
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !valid_hex || req_rev == revision {
                return fail(
                    "draft_unavailable",
                    "A newer saved draft is no longer available for comparison.",
                );
            }
        }
        "reuse" => {
            let own_root = row
                .rfc_message_id
                .as_deref()
                .map(|id| {
                    id.replace(['<', '>'], "")
                        .split_whitespace()
                        .collect::<String>()
                })
                .unwrap_or_default();
            let ordinary_thread = row.thread_id.is_empty()
                || row.thread_id == row.id
                || (!own_root.is_empty() && row.thread_id == format!("thr:{own_root}"));
            if !ordinary_thread
                || row.in_reply_to.as_deref().is_some_and(|s| !s.is_empty())
                || row
                    .dsn_redraft_json
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
                || row
                    .disposition_json
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
            {
                return fail(
                    "draft_unavailable",
                    "Only ordinary new-message drafts can be reused. Copy the wording manually.",
                );
            }
        }
        _ => return fail("invalid", "Choose how to read the draft."),
    }

    let total_len = row.subject.len()
        + row.text_body.as_deref().map_or(0, str::len)
        + row.html_body.as_deref().map_or(0, str::len)
        + row.to_json.len()
        + row.cc_json.len()
        + row.bcc_json.len();
    if total_len > MAX_WORDING_BYTES {
        return fail(
            "draft_unavailable",
            "This draft is too large for this action. Copy the wording manually.",
        );
    }

    let mut wording = json!({
        "id": row.id,
        "accountId": row.account_id,
        "bodyEpoch": body_epoch,
        "revision": revision,
        "subject": row.subject,
        "textBody": row.text_body.as_deref().unwrap_or(""),
        "htmlBody": row.html_body.as_deref().unwrap_or(""),
    });
    if purpose == "compare" {
        let join_addrs = |raw: &str| {
            json_string_array(raw)
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        wording["to"] = json!(join_addrs(&row.to_json));
        wording["cc"] = json!(join_addrs(&row.cc_json));
        wording["bcc"] = json!(join_addrs(&row.bcc_json));
    } else {
        let has_embedded = json_string_array(&row.attachments_json).iter().any(|item| {
            item.get("contentId").is_some_and(|v| !v.is_null())
                || item.get("inline").and_then(Value::as_bool) == Some(true)
        });
        wording["hasEmbeddedContent"] = json!(has_embedded);
    }
    ok(wording)
}

#[derive(Debug, Clone)]
struct ScheduledRow {
    id: String,
    account_id: String,
    payload_json: String,
    send_at: i64,
    status: String,
    error: Option<String>,
    message_id: Option<String>,
    receipt_json: Option<String>,
    created_at: i64,
}

fn map_scheduled(row: &Row<'_>) -> rusqlite::Result<ScheduledRow> {
    Ok(ScheduledRow {
        id: row.get(0)?,
        account_id: row.get(1)?,
        payload_json: row.get(2)?,
        send_at: row.get(3)?,
        status: row.get(4)?,
        error: row.get(5)?,
        message_id: row.get(6)?,
        receipt_json: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn query_scheduled(conn: &Connection, id: &str) -> Option<ScheduledRow> {
    conn.query_row(
        "SELECT id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at
         FROM scheduled_sends WHERE id = ?1",
        [id],
        map_scheduled,
    )
    .optional()
    .ok()
    .flatten()
}

fn scheduled_snapshot(row: &ScheduledRow) -> Value {
    let normalized_status = match row.status.as_str() {
        "failed" | "unknown" | "sent" | "partial" => row.status.as_str(),
        "sending" => "unknown",
        _ => "pending",
    };
    json!({
        "id": row.id,
        "accountId": row.account_id,
        "payloadJson": row.payload_json,
        "sendAt": row.send_at,
        "status": normalized_status,
        "messageId": row.message_id,
        "receiptJson": row.receipt_json,
        "error": row.error.as_deref().unwrap_or(""),
        "createdAt": row.created_at,
    })
}

fn public_scheduled(row: &ScheduledRow) -> Value {
    let payload: Value = serde_json::from_str(&row.payload_json).unwrap_or_default();
    let attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(|arr| outgoing_has_file_attachments(arr))
        .or_else(|| payload.get("hasFileAttachments").and_then(Value::as_bool))
        .unwrap_or(false);
    json!({
        "id": row.id,
        "accountId": row.account_id,
        "to": payload.get("to").cloned().unwrap_or_else(|| json!([])),
        "cc": payload.get("cc").cloned().unwrap_or_else(|| json!([])),
        "bcc": payload.get("bcc").cloned().unwrap_or_else(|| json!([])),
        "subject": payload.get("subject").and_then(Value::as_str).unwrap_or(""),
        "fromAddress": payload.get("fromAddress").and_then(Value::as_str).unwrap_or(""),
        "fromDisplayName": payload.get("fromDisplayName").and_then(Value::as_str).unwrap_or(""),
        "sendAt": format_iso_utc(row.send_at),
        "sendAtMs": row.send_at,
        "status": row.status,
        "error": row.error,
        "messageId": row.message_id,
        "outbox": payload.get("outbox").and_then(Value::as_bool).unwrap_or(false),
        "hasFileAttachments": attachments,
        "createdAt": row.created_at,
    })
}

fn scheduled_list_item(row: &ScheduledRow, include_body: bool) -> Value {
    let mut item = public_scheduled(row);
    if !include_body {
        return item;
    }
    let payload: Value = serde_json::from_str(&row.payload_json).unwrap_or_default();
    if let Some(obj) = item.as_object_mut() {
        let html_body = payload.get("body").and_then(Value::as_str).unwrap_or("");
        obj.insert("htmlBody".to_owned(), json!(html_body));
        let has_file = obj
            .get("hasFileAttachments")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        obj.insert("hasAttachments".to_owned(), json!(has_file));
        if let Some(atts) = payload.get("attachments").filter(|v| v.is_array()) {
            obj.insert("attachments".to_owned(), atts.clone());
        }
        for key in [
            "draftId",
            "draftRevision",
            "sourceMessageId",
            "kind",
            "inReplyTo",
            "threadId",
        ] {
            if let Some(val) = payload.get(key).filter(|v| !v.is_null()) {
                obj.insert(key.to_owned(), val.clone());
            }
        }
    }
    item
}

fn is_active_outbox_row(row: &ScheduledRow) -> bool {
    if !matches!(row.status.as_str(), "pending" | "sending") {
        return false;
    }
    serde_json::from_str::<Value>(&row.payload_json)
        .ok()
        .and_then(|v| v.get("outbox").and_then(Value::as_bool))
        == Some(true)
}

fn has_scheduled_sends_table(conn: &Connection) -> bool {
    has_table(conn, "scheduled_sends")
}

fn empty_list_scheduled_reply(summary_mode: bool) -> Value {
    if summary_mode {
        ok(json!({
            "rows": [],
            "outboxTotal": 0,
            "reviewCount": 0,
            "hasMore": false,
            "selected": Value::Null,
        }))
    } else {
        ok(json!([]))
    }
}

pub fn handle_list_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let summary_mode = payload.get("summary").and_then(Value::as_bool) == Some(true);
    match with_mail_read_if_present(host, |conn| {
        Ok(handle_list_scheduled_inner(conn, payload, summary_mode))
    }) {
        Ok(Some(v)) => v,
        Ok(None) => empty_list_scheduled_reply(summary_mode),
        Err(err) => err,
    }
}

fn handle_list_scheduled_inner(conn: &Connection, payload: &Value, summary_mode: bool) -> Value {
    if !has_scheduled_sends_table(conn) {
        return empty_list_scheduled_reply(summary_mode);
    }

    if !summary_mode {
        let filter_id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let filter_acct = payload
            .get("accountId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at
             FROM scheduled_sends
             WHERE (?1 IS NULL OR id = ?1)
               AND (?2 IS NULL OR account_id = ?2)
             ORDER BY send_at ASC, created_at ASC, id ASC",
        ) else {
            return fail("mail_db", "Could not query scheduled sends.");
        };
        let Ok(rows) = stmt.query_map(params![filter_id, filter_acct], map_scheduled) else {
            return fail("mail_db", "Could not query scheduled sends.");
        };
        let items: Vec<Value> = rows
            .flatten()
            .map(|row| scheduled_list_item(&row, true))
            .collect();
        return ok(Value::Array(items));
    }

    let outbox_only = payload.get("outbox").and_then(Value::as_bool) == Some(true);
    let include_rows = payload.get("includeRows").and_then(Value::as_bool) == Some(true);
    let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(200)
        .clamp(1, 500) as usize;
    let selected_id = payload
        .get("selectedId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let has_summary_col = table_has_column(conn, "scheduled_sends", "summary_json");
    let json_col = if has_summary_col && !outbox_only {
        "COALESCE(NULLIF(summary_json, ''), payload_json)"
    } else {
        "payload_json"
    };
    let sql = format!(
        "SELECT id, account_id, {json_col}, send_at, status, error, message_id, receipt_json, created_at
         FROM scheduled_sends
         ORDER BY send_at ASC, created_at ASC, id ASC"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return fail("mail_db", "Could not query scheduled sends.");
    };
    let Ok(mapped) = stmt.query_map([], map_scheduled) else {
        return fail("mail_db", "Could not query scheduled sends.");
    };
    let all_rows: Vec<ScheduledRow> = mapped.flatten().collect();

    let mut outbox_total = 0usize;
    let mut review_count = 0usize;
    let mut matching_indices = Vec::new();
    for (idx, row) in all_rows.iter().enumerate() {
        let active_outbox = is_active_outbox_row(row);
        if active_outbox {
            outbox_total += 1;
        } else if matches!(
            row.status.as_str(),
            "unknown" | "sent" | "partial" | "failed"
        ) {
            review_count += 1;
        }
        if include_rows && ((outbox_only && active_outbox) || (!outbox_only && !active_outbox)) {
            matching_indices.push(idx);
        }
    }

    let mut rows_out = Vec::new();
    let mut has_more = false;
    if include_rows && offset < matching_indices.len() {
        let end = offset.saturating_add(limit).min(matching_indices.len());
        has_more = end < matching_indices.len();
        for &idx in &matching_indices[offset..end] {
            rows_out.push(scheduled_list_item(&all_rows[idx], outbox_only));
        }
    }

    let selected = selected_id
        .and_then(|sel_id| query_scheduled(conn, sel_id))
        .map(|row| scheduled_list_item(&row, true))
        .unwrap_or(Value::Null);

    ok(json!({
        "rows": rows_out,
        "outboxTotal": outbox_total,
        "reviewCount": review_count,
        "hasMore": has_more,
        "selected": selected,
    }))
}

fn scheduled_summary_json(raw: &str) -> String {
    let Ok(mut payload) = serde_json::from_str::<Value>(raw) else {
        return "{}".to_owned();
    };
    let attachments = payload.get("attachments").cloned();
    if let Some(obj) = payload.as_object_mut() {
        obj.remove("body");
        obj.remove("attachments");
        if obj.get("outbox").and_then(Value::as_bool) == Some(true) {
            let has_files = attachments
                .as_ref()
                .and_then(Value::as_array)
                .is_some_and(|a| outgoing_has_file_attachments(a));
            obj.insert("hasFileAttachments".to_owned(), json!(has_files));
        }
    }
    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
}

pub fn handle_schedule_send(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    let (reply, events) = match with_mail_write(host, WritePriority::Foreground, move |conn| {
        let mut events = Vec::new();
        let reply = handle_schedule_send_inner(&profile, conn, &payload_owned, &mut events);
        Ok((reply, events))
    }) {
        Ok(res) => res,
        Err(err) => return err,
    };
    for (channel, event_payload) in events {
        host.emit_event(channel, event_payload);
    }
    reply
}

fn handle_schedule_send_inner(
    profile: &Path,
    conn: &Connection,
    payload: &Value,
    events: &mut Vec<(&'static str, Value)>,
) -> Value {
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail("not-found", "Choose an account before scheduling.");
    };
    let Some(account) = get_account(conn, account_id) else {
        return fail("not-found", "Choose an account before scheduling.");
    };
    let settings = load_settings(profile);
    let (from_address, from_display_name) =
        match validate_outgoing_identity(&account, &settings, payload) {
            Ok(pair) => pair,
            Err(err) => return err,
        };
    let ValidatedRecipients { to, cc, bcc } = match parse_and_validate_recipients(payload) {
        Ok(v) => v,
        Err(err) => return err,
    };

    let outbox = payload.get("outbox").and_then(Value::as_bool) == Some(true);
    let Some(send_at) = payload.get("sendAt").and_then(parse_timestamp_ms) else {
        return fail(
            "send_at_in_past",
            if outbox {
                "Undo send could not be queued."
            } else {
                "Pick a time in the future."
            },
        );
    };
    let now = now_ms();
    if outbox {
        if send_at < now {
            return fail("send_at_in_past", "Undo send could not be queued.");
        }
        if send_at > now + MAX_OUTBOX_DELAY_MS {
            return fail("invalid", "Undo send waits at most 30 seconds.");
        }
    } else if send_at <= now + 1000 {
        return fail("send_at_in_past", "Pick a time in the future.");
    }

    let (attachments, _) =
        match resolve_attachments(conn, &account.id, payload.get("attachments"), None) {
            Ok(v) => v,
            Err(err) => return err,
        };
    let subject = payload
        .get("subject")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    if subject.contains(['\r', '\n', '\0']) {
        return fail("invalid", "Subject cannot contain control characters.");
    }
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
    let mut stored_payload = json!({
        "sourceMessageId": payload.get("sourceMessageId").cloned().unwrap_or(Value::Null),
        "kind": payload.get("kind").cloned().unwrap_or(Value::Null),
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "subject": subject,
        "body": body,
        "fromAddress": from_address,
        "fromDisplayName": from_display_name,
    });
    for opt_key in [
        "draftId",
        "emailId",
        "draftRevision",
        "inReplyTo",
        "threadId",
        "references",
    ] {
        if let Some(v) = payload.get(opt_key).filter(|v| !v.is_null()) {
            stored_payload[opt_key] = v.clone();
        }
    }
    if let Some(todo) = normalize_agent_todo(payload.get("agentTodo")) {
        stored_payload["agentTodo"] = todo;
    }
    if outbox {
        stored_payload["outbox"] = json!(true);
    }
    if !attachments.is_empty() {
        stored_payload["attachments"] = Value::Array(attachments);
    }

    let sched_id = format!("sched-{}", random_hex(8));
    let payload_json = serde_json::to_string(&stored_payload).unwrap_or_else(|_| "{}".to_owned());
    let summary_json = scheduled_summary_json(&payload_json);

    // Validate scheduled enqueue invariant via shared `morrow-mail-rules::queue`.
    let mut rules_queue = Queue::default();
    if let Err(err) = rules_queue.enqueue(Enqueue {
        caller: "compose-reply".to_owned(),
        id: sched_id.clone(),
        account_id: account.id.clone(),
        idempotency_key: sha256_hex(payload_json.as_bytes()),
        payload_json: payload_json.clone(),
        send_at,
        created_at: now,
    }) {
        return fail(&err.code.to_ascii_lowercase(), err.message);
    }

    if let Err(err) = append_morrowj1_record(
        profile,
        &sched_id,
        &account.id,
        "mail.scheduleSend",
        payload_json.as_bytes(),
        MutationState::IntentLogged,
        None,
    ) {
        return err;
    }

    let has_summary = table_has_column(conn, "scheduled_sends", "summary_json");
    let inserted = if has_summary {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, summary_json, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5, ?6)",
            params![sched_id, account.id, payload_json, send_at, summary_json, now],
        )
    } else {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5)",
            params![sched_id, account.id, payload_json, send_at, now],
        )
    };
    if inserted.is_err() {
        return fail("mail_db", "Could not persist scheduled send.");
    }
    let _ = append_morrowj1_record(
        profile,
        &sched_id,
        &account.id,
        "mail.scheduleSend",
        payload_json.as_bytes(),
        MutationState::Confirmed,
        Some(sched_id.clone()),
    );
    events.push(("mail:accountsUpdated", json!({ "scheduledUpdated": true })));
    match query_scheduled(conn, &sched_id) {
        Some(row) => ok(public_scheduled(&row)),
        None => fail("mail_db", "Scheduled send could not be read back."),
    }
}

pub fn handle_cancel_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    let (reply, events) = match with_mail_write(host, WritePriority::Foreground, move |conn| {
        let mut events = Vec::new();
        let reply = handle_cancel_scheduled_inner(&profile, conn, &payload_owned, &mut events);
        Ok((reply, events))
    }) {
        Ok(res) => res,
        Err(err) => return err,
    };
    for (channel, event_payload) in events {
        host.emit_event(channel, event_payload);
    }
    reply
}

fn handle_cancel_scheduled_inner(
    profile: &Path,
    conn: &mut Connection,
    payload: &Value,
    events: &mut Vec<(&'static str, Value)>,
) -> Value {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let Some(row) = query_scheduled(conn, id) else {
        return fail("not-found", "That scheduled send is gone.");
    };
    if row.status == "sending" {
        return fail(
            "sending",
            "Delivery has started. It can no longer be canceled or edited. Check Sent before retrying.",
        );
    }
    let snapshot = scheduled_snapshot(&row);
    if payload.get("recoverDraft").and_then(Value::as_bool) == Some(true) {
        let recovered = handle_edit_scheduled_inner(profile, conn, payload, events);
        if recovered["value"]["success"] != true {
            return recovered;
        }
        let mut combined = recovered["value"]["data"].clone();
        if let Some(obj) = combined.as_object_mut() {
            obj.insert("id".to_owned(), json!(id));
            obj.insert("snapshot".to_owned(), snapshot);
        }
        return ok(combined);
    }
    let changes = match conn.execute(
        "DELETE FROM scheduled_sends WHERE id = ?1 AND status <> 'sending'",
        [id],
    ) {
        Ok(n) => n,
        Err(_) => return fail("mail_db", "Could not cancel scheduled send."),
    };
    if changes == 0 {
        return fail("not-found", "That scheduled send is gone.");
    }
    let parsed: Value = serde_json::from_str(&row.payload_json).unwrap_or_default();
    if parsed.get("outbox").and_then(Value::as_bool) == Some(true) {
        events.push(("mail:accountsUpdated", json!({ "scheduledUpdated": true })));
    }
    ok(json!({ "id": id, "snapshot": snapshot }))
}

fn is_valid_sched_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub fn handle_restore_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    let (reply, events) = match with_mail_write(host, WritePriority::Foreground, move |conn| {
        let mut events = Vec::new();
        let reply = handle_restore_scheduled_inner(&profile, conn, &payload_owned, &mut events);
        Ok((reply, events))
    }) {
        Ok(res) => res,
        Err(err) => return err,
    };
    for (channel, event_payload) in events {
        host.emit_event(channel, event_payload);
    }
    reply
}

fn handle_restore_scheduled_inner(
    profile: &Path,
    conn: &Connection,
    payload: &Value,
    events: &mut Vec<(&'static str, Value)>,
) -> Value {
    let Some(snap) = payload.get("snapshot").filter(|v| v.is_object()) else {
        return fail("invalid", "That scheduled send cannot be restored.");
    };
    let id = snap.get("id").and_then(Value::as_str).unwrap_or("");
    if !is_valid_sched_id(id) {
        return fail("invalid", "That scheduled send cannot be restored.");
    }
    let account_id = snap.get("accountId").and_then(Value::as_str).unwrap_or("");
    let Some(account) = get_account(conn, account_id) else {
        return fail("not-found", "That mailbox is no longer connected.");
    };
    if query_scheduled(conn, id).is_some() {
        return fail("conflict", "That scheduled send is already queued.");
    }
    let raw = snap
        .get("payloadJson")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(mut parsed_payload) = serde_json::from_str::<Value>(raw) else {
        return fail("invalid", "That scheduled send cannot be restored.");
    };
    if !parsed_payload.is_object() {
        return fail("invalid", "That scheduled send cannot be restored.");
    }
    let Some(send_at) = snap.get("sendAt").and_then(parse_timestamp_ms) else {
        return fail("invalid", "That scheduled send cannot be restored.");
    };
    let status = match snap.get("status").and_then(Value::as_str) {
        Some("pending") => "pending",
        Some("failed") => "failed",
        Some("unknown") => "unknown",
        Some("sent") => "sent",
        Some("partial") => "partial",
        Some("sending") => "unknown",
        _ => return fail("invalid", "That scheduled send cannot be restored."),
    };
    let settings = load_settings(profile);
    let (from_address, from_display_name) =
        match validate_outgoing_identity(&account, &settings, &parsed_payload) {
            Ok(pair) => pair,
            Err(err) => return err,
        };
    let ValidatedRecipients { to, cc, bcc } = match parse_and_validate_recipients(&parsed_payload) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let subject = match parsed_payload.get("subject") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(_) => return fail("invalid", "Subject cannot contain control characters."),
    };
    if has_forbidden_control_char(&subject) {
        return fail("invalid", "Subject cannot contain control characters.");
    }
    match parsed_payload.get("inReplyTo") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if !has_forbidden_control_char(s) => {}
        _ => return fail("invalid", "Reply header cannot contain control characters."),
    }
    match parsed_payload.get("references") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if !has_forbidden_control_char(s) => {}
        Some(Value::Array(items))
            if items
                .iter()
                .all(|v| v.as_str().is_some_and(|s| !has_forbidden_control_char(s))) => {}
        _ => {
            return fail(
                "invalid",
                "References header cannot contain control characters.",
            )
        }
    }
    let (attachments, _) =
        match resolve_attachments(conn, &account.id, parsed_payload.get("attachments"), None) {
            Ok(v) => v,
            Err(err) => return err,
        };
    if let Some(obj) = parsed_payload.as_object_mut() {
        obj.insert("fromAddress".to_owned(), json!(from_address));
        obj.insert("fromDisplayName".to_owned(), json!(from_display_name));
        obj.insert("to".to_owned(), json!(to));
        obj.insert("cc".to_owned(), json!(cc));
        obj.insert("bcc".to_owned(), json!(bcc));
        obj.insert("subject".to_owned(), json!(subject));
        if attachments.is_empty() {
            obj.remove("attachments");
        } else {
            obj.insert("attachments".to_owned(), Value::Array(attachments));
        }
    }
    let normalized_json =
        serde_json::to_string(&parsed_payload).unwrap_or_else(|_| "{}".to_owned());
    let error = if status != "pending" {
        Some(
            snap.get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Check Sent before recovering this delivery."),
        )
    } else {
        None
    };
    let created_at = snap
        .get("createdAt")
        .and_then(Value::as_i64)
        .unwrap_or_else(now_ms);
    let message_id = snap.get("messageId").and_then(Value::as_str);
    let receipt_json = snap.get("receiptJson").and_then(Value::as_str);
    let summary_json = scheduled_summary_json(&normalized_json);

    if let Err(err) = append_morrowj1_record(
        profile,
        id,
        account_id,
        "mail.restoreScheduled",
        normalized_json.as_bytes(),
        MutationState::IntentLogged,
        None,
    ) {
        return err;
    }

    let has_summary = table_has_column(conn, "scheduled_sends", "summary_json");
    let inserted = if has_summary {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, summary_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                account_id,
                normalized_json,
                send_at,
                status,
                error,
                message_id,
                receipt_json,
                summary_json,
                created_at
            ],
        )
    } else {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                account_id,
                normalized_json,
                send_at,
                status,
                error,
                message_id,
                receipt_json,
                created_at
            ],
        )
    };
    if inserted.is_err() {
        return fail("mail_db", "Could not restore scheduled send.");
    }
    let _ = append_morrowj1_record(
        profile,
        id,
        account_id,
        "mail.restoreScheduled",
        normalized_json.as_bytes(),
        MutationState::Confirmed,
        Some(id.to_owned()),
    );
    events.push(("mail:accountsUpdated", json!({ "scheduledUpdated": true })));
    match query_scheduled(conn, id) {
        Some(row) => ok(public_scheduled(&row)),
        None => fail("mail_db", "Restored scheduled send missing."),
    }
}

pub fn handle_edit_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    let (reply, events) = match with_mail_write(host, WritePriority::Foreground, move |conn| {
        let mut events = Vec::new();
        let reply = handle_edit_scheduled_inner(&profile, conn, &payload_owned, &mut events);
        Ok((reply, events))
    }) {
        Ok(res) => res,
        Err(err) => return err,
    };
    for (channel, event_payload) in events {
        host.emit_event(channel, event_payload);
    }
    reply
}

fn handle_edit_scheduled_inner(
    _profile: &Path,
    conn: &mut Connection,
    payload: &Value,
    events: &mut Vec<(&'static str, Value)>,
) -> Value {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let Some(row) = query_scheduled(conn, id) else {
        return fail(
            "not-found",
            "That scheduled send is gone. Refresh the queue and check Sent.",
        );
    };
    if row.status == "sending" {
        return fail(
            "sending",
            "Delivery has started. Check Sent before retrying.",
        );
    }
    let needs_review = matches!(row.status.as_str(), "unknown" | "sent" | "partial");
    if needs_review && payload.get("acknowledgeDelivery").and_then(Value::as_bool) != Some(true) {
        return fail(
            "delivery_review",
            "Check Sent first. Recovering this copy and sending it may duplicate an earlier delivery.",
        );
    }
    let Some(account) = get_account(conn, &row.account_id) else {
        return fail(
            "not-found",
            "This mailbox has no Drafts folder. The queued message is unchanged.",
        );
    };
    let Some(drafts_path) = folder_by_well_known(conn, &account.id, "drafts") else {
        return fail(
            "not-found",
            "This mailbox has no Drafts folder. The queued message is unchanged.",
        );
    };
    let Ok(mut parsed_payload) = serde_json::from_str::<Value>(&row.payload_json) else {
        return fail(
            "invalid",
            "The queued content cannot be read. It has not been changed.",
        );
    };
    let mut partial_warning = "";
    if row.status == "partial" {
        partial_warning = "This draft includes only verified rejected recipients; accepted recipients were removed. Review before explicitly sending.";
        if let Some(receipt) = row
            .receipt_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        {
            filter_partial_rejected_recipients(&mut parsed_payload, &receipt);
        }
    }
    let (attachments, _) =
        match resolve_attachments(conn, &account.id, parsed_payload.get("attachments"), None) {
            Ok(v) => v,
            Err(err) => return err,
        };
    let subject = parsed_payload
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("");
    let html = parsed_payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = strip_html_plain(html);
    let snippet: String = text.chars().take(180).collect();
    let from = parsed_payload
        .get("fromAddress")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&account.email);
    let from_name = parsed_payload
        .get("fromDisplayName")
        .and_then(Value::as_str)
        .unwrap_or("");
    let date_iso = now_iso();
    let sort_ts = now_ms();
    let to_list = match draft_recipient_list(parsed_payload.get("to")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let cc_list = match draft_recipient_list(parsed_payload.get("cc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let bcc_list = match draft_recipient_list(parsed_payload.get("bcc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let attachments_json = serde_json::to_string(&attachments).unwrap_or_else(|_| "[]".to_owned());
    let has_attachments = outgoing_has_file_attachments(&attachments);
    let to_json = serde_json::to_string(&to_list).unwrap_or_else(|_| "[]".to_owned());
    let cc_json = serde_json::to_string(&cc_list).unwrap_or_else(|_| "[]".to_owned());
    let bcc_json = serde_json::to_string(&bcc_list).unwrap_or_else(|_| "[]".to_owned());
    let in_reply_to = parsed_payload
        .get("inReplyTo")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let source_draft_id = ["draftId", "sourceDraftId", "source_draft_id", "emailId"]
        .into_iter()
        .find_map(|key| {
            parsed_payload
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let expected_draft_rev = parsed_payload
        .get("draftRevision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(_) => return fail("mail_db", "Could not recover scheduled draft."),
    };
    let existing_draft = source_draft_id
        .and_then(|did| get_message(&tx, did))
        .filter(|msg| {
            msg.account_id == account.id
                && msg.is_draft != 0
                && msg.folder_path == drafts_path
                && expected_draft_rev.is_none_or(|rev| rev == draft_revision(msg))
        });
    let email_id = if let Some(ref existing) = existing_draft {
        let message_id = rfc_message_id(&account.email);
        let thread_id = parsed_payload
            .get("threadId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if existing.thread_id.is_empty() {
                    &existing.id
                } else {
                    &existing.thread_id
                }
            });
        let detached_gmail = account.mail_transport == "gmail_api" && existing.uid > 0;
        if let Err(err) = update_draft_row_in_tx(
            &tx,
            &DraftSaveParams {
                email_id: &existing.id,
                drafts_path: &drafts_path,
                thread_id,
                subject,
                snippet: &snippet,
                from_address: from,
                from_display_name: from_name,
                message_id: &message_id,
                to_json: &to_json,
                cc_json: &cc_json,
                bcc_json: &bcc_json,
                date_iso: &date_iso,
                sort_ts,
                has_attachments,
                attachments_json: &attachments_json,
                html,
                text: &text,
                in_reply_to,
                detached_gmail,
            },
        ) {
            return err;
        }
        existing.id.clone()
    } else {
        let new_id = format!("m-sched-draft-{}", random_hex(8));
        let rec = json!({
            "id": new_id,
            "accountId": account.id,
            "folderPath": drafts_path,
            "uid": 0,
            "uidValidity": 0,
            "threadId": parsed_payload.get("threadId").and_then(Value::as_str).unwrap_or(&new_id),
            "rfcMessageId": rfc_message_id(&account.email),
            "inReplyTo": parsed_payload.get("inReplyTo").cloned().unwrap_or(Value::Null),
            "subject": subject,
            "snippet": snippet,
            "from": from,
            "fromDisplayName": from_name,
            "toJson": to_json,
            "ccJson": cc_json,
            "bccJson": bcc_json,
            "date": date_iso,
            "listSortTs": sort_ts,
            "unread": false,
            "starred": false,
            "isDraft": true,
            "hasAttachments": has_attachments,
            "htmlBody": html,
            "textBody": text,
            "attachmentsJson": attachments_json,
            "bodyComplete": true,
        });
        if let Err(err) = insert_message_row(&tx, &rec) {
            return err;
        }
        new_id
    };
    let deleted = match tx.execute(
        "DELETE FROM scheduled_sends WHERE id = ?1 AND status <> 'sending'",
        [id],
    ) {
        Ok(n) => n,
        Err(_) => return fail("mail_db", "Could not recover scheduled draft."),
    };
    if deleted == 0 {
        return fail(
            "sending",
            "Delivery has started. Check Sent before retrying.",
        );
    }
    if tx.commit().is_err() {
        return fail("mail_db", "Could not commit scheduled recovery.");
    }
    let _ = conn.execute(
        "UPDATE folders SET total = (SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND folder_path = ?2)
         WHERE account_id = ?1 AND path = ?2",
        params![account.id, drafts_path],
    );
    events.push((
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": drafts_path }),
    ));
    events.push((
        "mail:accountsUpdated",
        json!({ "accountId": account.id, "scheduledUpdated": true }),
    ));
    let warning = if !partial_warning.is_empty() {
        partial_warning
    } else if matches!(row.status.as_str(), "unknown" | "sent") {
        "This message may already have been delivered. Check Sent before explicitly sending or scheduling this recovered draft."
    } else {
        ""
    };
    let mut data = json!({
        "emailId": email_id,
        "accountId": account.id,
        "sendAt": format_iso_utc(row.send_at),
        "warning": warning,
    });
    if let Some(todo) = normalize_agent_todo(parsed_payload.get("agentTodo")) {
        data["agentTodo"] = todo;
    }
    ok(data)
}

fn is_inbox_review_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 200
}

fn is_lower_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(idx, &b)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                matches!(b, b'0'..=b'9' | b'a'..=b'f')
            }
        })
}

fn is_lower_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn valid_local_storage_blob_id(storage_url: &str) -> Option<&str> {
    let blob_id = storage_url.strip_prefix("local:")?;
    if !(1..=200).contains(&blob_id.len())
        || !blob_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(blob_id)
}

fn has_table(conn: &Connection, name: &str) -> bool {
    table_exists(conn, name).unwrap_or(false)
}

fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list(?1) WHERE schema = 'main' AND type = 'table')",
        [name],
        |row| row.get::<_, bool>(0),
    )
}

struct InboxReviewInput {
    id: String,
    draft_id: String,
    account_id: String,
    body_epoch: i64,
    draft_revision: String,
    recipients: [String; 3],
}

struct InboxPartRequest {
    email_id: String,
    part_id: String,
    proof: String,
    content_proof: String,
}

struct InboxAccountMeta {
    id: String,
    created_at: i64,
    auth_kind: String,
    mail_transport: String,
    gmail_generation: Option<i64>,
    username: String,
    imap_host: String,
    imap_port: i64,
    imap_tls: i64,
}

struct InboxFolderMeta {
    path: String,
    uid_validity: Option<i64>,
}

struct InboxSourceRow {
    id: String,
    account_id: String,
    folder_path: String,
    uid: i64,
    uid_validity: i64,
    gmail_id: Option<String>,
    rfc_message_id: Option<String>,
    from_addr: String,
    from_display_name: String,
    subject: String,
    date_iso: String,
    attachments_json: String,
    is_draft: i64,
    draft_pending: i64,
}

fn parse_inbox_review_payload(payload: &Value) -> Result<InboxReviewInput, Value> {
    let invalid = || {
        fail(
            "inbox_attachment",
            "The Inbox attachment review is invalid. Open it again from the draft.",
        )
    };
    if payload.get("strictLocal").and_then(Value::as_bool) != Some(true) {
        return Err(invalid());
    }
    let Some(review) = payload
        .get("inboxAttachmentReview")
        .and_then(Value::as_object)
    else {
        return Err(invalid());
    };
    let id = review.get("id").and_then(Value::as_str).unwrap_or("");
    let draft_id = review.get("draftId").and_then(Value::as_str).unwrap_or("");
    let account_id = review
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let draft_revision = review
        .get("draftRevision")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(body_epoch) = review.get("bodyEpoch").and_then(Value::as_i64) else {
        return Err(invalid());
    };
    if !is_lower_uuid(id)
        || !is_inbox_review_id(draft_id)
        || !is_inbox_review_id(account_id)
        || !is_inbox_review_id(draft_revision)
        || body_epoch < 0
    {
        return Err(invalid());
    }
    let Some(recips) = review.get("recipients").and_then(Value::as_array) else {
        return Err(invalid());
    };
    if recips.len() != 3 {
        return Err(invalid());
    }
    let mut recip_arr = [String::new(), String::new(), String::new()];
    for (idx, val) in recips.iter().enumerate() {
        let Some(s) = val.as_str() else {
            return Err(invalid());
        };
        if s.len() > 32_768 {
            return Err(invalid());
        }
        recip_arr[idx] = s.to_owned();
    }
    Ok(InboxReviewInput {
        id: id.to_owned(),
        draft_id: draft_id.to_owned(),
        account_id: account_id.to_owned(),
        body_epoch,
        draft_revision: draft_revision.to_owned(),
        recipients: recip_arr,
    })
}

fn parse_inbox_parts_request(payload: &Value) -> Result<(bool, u64, Vec<InboxPartRequest>), Value> {
    let invalid = || {
        fail(
            "inbox_attachment",
            "Review the Inbox files again before confirming.",
        )
    };
    let request_id = payload
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_inbox_review_id(request_id) {
        return Err(invalid());
    }
    let pin = match payload.get("pinSelection") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return Err(invalid()),
    };
    let Some(existing_bytes) = payload.get("existingBytes").and_then(Value::as_u64) else {
        return Err(invalid());
    };
    if existing_bytes > ATTACHMENT_CAP {
        return Err(invalid());
    }
    let Some(parts_arr) = payload.get("parts").and_then(Value::as_array) else {
        return Err(invalid());
    };
    if parts_arr.is_empty()
        || parts_arr.len() > DRAFT_INBOX_PAGE_FILES
        || (pin && parts_arr.len() != 1)
    {
        return Err(invalid());
    }
    let mut out = Vec::with_capacity(parts_arr.len());
    for item in parts_arr {
        let Some(obj) = item.as_object() else {
            return Err(invalid());
        };
        let email_id = obj.get("emailId").and_then(Value::as_str).unwrap_or("");
        let part_id = obj.get("partId").and_then(Value::as_str).unwrap_or("");
        let proof = obj.get("proof").and_then(Value::as_str).unwrap_or("");
        if !is_inbox_review_id(email_id)
            || !is_inbox_review_id(part_id)
            || !is_lower_sha256_hex(proof)
        {
            return Err(invalid());
        }
        let content_proof = if pin {
            String::new()
        } else {
            let cp = obj
                .get("contentProof")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !is_lower_sha256_hex(cp) {
                return Err(invalid());
            }
            cp.to_owned()
        };
        out.push(InboxPartRequest {
            email_id: email_id.to_owned(),
            part_id: part_id.to_owned(),
            proof: proof.to_owned(),
            content_proof,
        });
    }
    Ok((pin, existing_bytes, out))
}

fn load_inbox_review_target(
    conn: &Connection,
    review: &InboxReviewInput,
) -> Result<(InboxAccountMeta, InboxFolderMeta), Value> {
    if review.body_epoch != 0 {
        return Err(fail(
            "account_removed",
            "This account is no longer connected.",
        ));
    }
    let acct_sql = format!(
        "SELECT {created_at}, {auth_kind}, {mail_transport}, {gmail_gen}, {username}, {imap_host}, {imap_port}, {imap_tls}
         FROM accounts WHERE id COLLATE BINARY = ?1 LIMIT 1",
        created_at = if table_has_column(conn, "accounts", "created_at") {
            "COALESCE(created_at, 0)"
        } else {
            "0"
        },
        auth_kind = if table_has_column(conn, "accounts", "auth_kind") {
            "COALESCE(auth_kind, 'password')"
        } else {
            "'password'"
        },
        mail_transport = if table_has_column(conn, "accounts", "mail_transport") {
            "COALESCE(mail_transport, 'imap')"
        } else {
            "'imap'"
        },
        gmail_gen = if table_has_column(conn, "accounts", "gmail_generation") {
            "gmail_generation"
        } else {
            "NULL"
        },
        username = if table_has_column(conn, "accounts", "username") {
            "COALESCE(username, '')"
        } else {
            "''"
        },
        imap_host = if table_has_column(conn, "accounts", "imap_host") {
            "COALESCE(imap_host, '')"
        } else {
            "''"
        },
        imap_port = if table_has_column(conn, "accounts", "imap_port") {
            "COALESCE(imap_port, 0)"
        } else {
            "0"
        },
        imap_tls = if table_has_column(conn, "accounts", "imap_tls") {
            "COALESCE(imap_tls, 0)"
        } else {
            "0"
        },
    );
    let account: Option<InboxAccountMeta> = conn
        .query_row(&acct_sql, [&review.account_id], |row| {
            Ok(InboxAccountMeta {
                id: review.account_id.clone(),
                created_at: row.get(0)?,
                auth_kind: row.get(1)?,
                mail_transport: row.get(2)?,
                gmail_generation: row.get(3)?,
                username: row.get(4)?,
                imap_host: row.get(5)?,
                imap_port: row.get(6)?,
                imap_tls: row.get(7)?,
            })
        })
        .optional()
        .map_err(|_| fail("mail_db", "Account lookup failed."))?;
    let Some(account) = account else {
        return Err(fail(
            "account_removed",
            "This account is no longer connected.",
        ));
    };

    let draft_conflict = || {
        fail(
            "draft_conflict",
            "This saved draft changed or was removed. Reopen it before attaching Inbox files.",
        )
    };
    let Some(draft) = get_message(conn, &review.draft_id) else {
        return Err(draft_conflict());
    };
    if draft.is_draft == 0 || draft.account_id != account.id {
        return Err(draft_conflict());
    }
    let in_drafts: bool = conn
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM folders f
                WHERE f.account_id COLLATE BINARY = ?1
                  AND f.path COLLATE BINARY = ?2
                  AND lower(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', '')) = 'drafts'
            )",
            params![account.id, draft.folder_path],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !in_drafts {
        return Err(draft_conflict());
    }
    if has_table(conn, "mail_actions") {
        let held: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM mail_actions WHERE message_id COLLATE BINARY = ?1 AND phase <> 'closed')",
                [&draft.id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if held {
            return Err(draft_conflict());
        }
    }
    if draft_revision(&draft) != review.draft_revision {
        return Err(draft_conflict());
    }

    let has_provider_id = table_has_column(conn, "folders", "provider_id");
    let has_uid_validity = table_has_column(conn, "folders", "uid_validity");
    let inbox_sql = format!(
        "SELECT path, {pid}, {uv} FROM folders
         WHERE account_id COLLATE BINARY = ?1
           AND lower(replace(replace(COALESCE(well_known, ''), '-', ''), '_', '')) = 'inbox'
         LIMIT 1",
        pid = if has_provider_id {
            "provider_id"
        } else {
            "NULL"
        },
        uv = if has_uid_validity {
            "uid_validity"
        } else {
            "NULL"
        },
    );
    let inbox_row: Option<(String, Option<String>, Option<i64>)> = conn
        .query_row(&inbox_sql, [&account.id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()
        .map_err(|_| fail("mail_db", "Inbox folder lookup failed."))?;
    let Some(inbox) = inbox_row.and_then(|(path, provider_id, uid_validity)| {
        let is_all_mail = provider_id.as_deref() == Some("__gmail_all__");
        let gmail_ok = !has_provider_id
            || account.mail_transport != "gmail_api"
            || provider_id.as_deref() == Some("INBOX");
        if path.is_empty() || is_all_mail || !gmail_ok {
            None
        } else {
            Some(InboxFolderMeta { path, uid_validity })
        }
    }) else {
        return Err(fail(
            "inbox_attachment",
            "An Inbox message or attachment changed. Open the picker again to review its files.",
        ));
    };
    Ok((account, inbox))
}

fn load_inbox_source_row(
    conn: &Connection,
    email_id: &str,
) -> Result<Option<InboxSourceRow>, Value> {
    let msg_col = |name: &str, fallback: &str| -> String {
        if table_has_column(conn, "messages", name) {
            name.to_owned()
        } else {
            fallback.to_owned()
        }
    };
    let sql = format!(
        "SELECT id, account_id, folder_path, {uid}, {uid_val}, {gmail_id}, {rfc_id},
                from_addr, {from_display_name}, subject, date_iso, {attachments_json},
                {is_draft}, {draft_pending}
         FROM messages WHERE id COLLATE BINARY = ?1 LIMIT 1",
        uid = msg_col("uid", "0"),
        uid_val = msg_col("uid_validity", "0"),
        gmail_id = msg_col("gmail_id", "NULL"),
        rfc_id = msg_col("rfc_message_id", "NULL"),
        from_display_name = msg_col("from_display_name", "NULL"),
        attachments_json = msg_col("attachments_json", "'[]'"),
        is_draft = msg_col("is_draft", "0"),
        draft_pending = msg_col("draft_pending", "0"),
    );
    conn.query_row(&sql, [email_id], |row| {
        Ok(InboxSourceRow {
            id: row.get(0)?,
            account_id: row.get(1)?,
            folder_path: row.get(2)?,
            uid: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            uid_validity: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            gmail_id: row.get(5)?,
            rfc_message_id: row.get(6)?,
            from_addr: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            from_display_name: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
            subject: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
            date_iso: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
            attachments_json: row
                .get::<_, Option<String>>(11)?
                .unwrap_or_else(|| "[]".to_owned()),
            is_draft: row.get::<_, Option<i64>>(12)?.unwrap_or(0),
            draft_pending: row.get::<_, Option<i64>>(13)?.unwrap_or(0),
        })
    })
    .optional()
    .map_err(|_| fail("mail_db", "Inbox message lookup failed."))
}

fn extract_part_id(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if is_inbox_review_id(s) => Some(s.clone()),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                let s = i.to_string();
                is_inbox_review_id(&s).then_some(s)
            } else if let Some(u) = n.as_u64() {
                let s = u.to_string();
                is_inbox_review_id(&s).then_some(s)
            } else {
                None
            }
        }
        _ => None,
    }
}

struct InboxBlobPartMeta<'a> {
    part_id: &'a str,
    storage_url: &'a str,
    blob_rowid: i64,
    blob_size: u64,
    blob_filename: &'a str,
    blob_mime: &'a str,
}

fn compute_inbox_attachment_proof(
    review: &InboxReviewInput,
    account: &InboxAccountMeta,
    msg: &InboxSourceRow,
    part: &InboxBlobPartMeta<'_>,
) -> String {
    let proof_input = json!([
        "morrow-inbox-attachment-proof-v1",
        [
            review.id,
            review.draft_id,
            review.account_id,
            review.body_epoch,
            review.draft_revision,
            review.recipients,
        ],
        [
            account.created_at,
            account.auth_kind,
            account.mail_transport,
            account.gmail_generation,
            account.username,
            account.imap_host,
            account.imap_port,
            account.imap_tls,
        ],
        [
            msg.id,
            msg.folder_path,
            msg.uid,
            msg.uid_validity,
            msg.gmail_id,
            msg.rfc_message_id,
            msg.from_addr,
            msg.from_display_name,
            msg.subject,
            msg.date_iso,
            msg.attachments_json,
        ],
        [
            part.part_id,
            part.storage_url,
            part.blob_rowid,
            part.blob_size,
            part.blob_filename,
            part.blob_mime,
        ]
    ]);
    let bytes = serde_json::to_vec(&proof_input).unwrap_or_default();
    sha256_hex(&bytes)
}

fn compute_inbox_content_proof(proof: &str, bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"morrow-inbox-content-proof-v1\0");
    hasher.update(proof.as_bytes());
    hasher.update(b"\0");
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
    encode_hex(&hasher.finalize())
}

fn handle_prepare_draft_inbox_attachments(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    if !matches!(host.window(), Window::Main | Window::Compose) {
        return fail(
            "forbidden",
            "Open the Inbox attachment picker from the draft editor.",
        );
    }
    let review = match parse_inbox_review_payload(payload) {
        Ok(r) => r,
        Err(err) => return err,
    };
    let (pin, existing_bytes, parts) = match parse_inbox_parts_request(payload) {
        Ok(v) => v,
        Err(err) => return err,
    };
    match with_mail_read_if_present(host, |conn| {
        Ok(handle_prepare_draft_inbox_attachments_inner(
            conn,
            &review,
            pin,
            existing_bytes,
            &parts,
        ))
    }) {
        Ok(Some(v)) => v,
        Ok(None) => fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ),
        Err(err) => err,
    }
}

fn handle_prepare_draft_inbox_attachments_inner(
    conn: &Connection,
    review: &InboxReviewInput,
    pin: bool,
    existing_bytes: u64,
    parts: &[InboxPartRequest],
) -> Value {
    let (account, inbox) = match load_inbox_review_target(conn, review) {
        Ok(v) => v,
        Err(err) => return err,
    };
    if !has_table(conn, "blobs") {
        return fail(
            "inbox_attachment",
            "An Inbox message or attachment changed. Open the picker again to review its files.",
        );
    }

    let changed = || {
        fail(
            "inbox_attachment",
            "An Inbox message or attachment changed. Open the picker again to review its files.",
        )
    };
    let has_gmail_messages =
        table_has_column(conn, "messages", "gmail_id") && has_table(conn, "gmail_messages");
    let expected_validity = if account.mail_transport == "gmail_api" {
        account.gmail_generation.unwrap_or(0)
    } else {
        inbox.uid_validity.unwrap_or(0)
    };

    struct ResolvedSelection {
        part_id: String,
        blob_id: String,
        blob_rowid: i64,
        blob_size: u64,
        filename: String,
        mime_type: String,
        expected_proof: String,
        expected_content_proof: String,
    }

    let mut source_cache: HashMap<String, InboxSourceRow> = HashMap::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut resolved: Vec<ResolvedSelection> = Vec::with_capacity(parts.len());
    let mut total_bytes: u64 = existing_bytes;

    for req in parts {
        if !source_cache.contains_key(&req.email_id) {
            let row = match load_inbox_source_row(conn, &req.email_id) {
                Ok(Some(r)) => r,
                Ok(None) => return changed(),
                Err(err) => return err,
            };
            if row.account_id != account.id
                || row.folder_path != inbox.path
                || row.is_draft != 0
                || row.draft_pending != 0
            {
                return changed();
            }
            if row.uid > 0 && expected_validity > 0 && row.uid_validity != expected_validity {
                return changed();
            }
            if account.mail_transport == "gmail_api" {
                let Some(gid) = row.gmail_id.as_deref().filter(|s| !s.is_empty()) else {
                    return changed();
                };
                if has_gmail_messages {
                    let labels_raw: Option<String> = conn
                        .query_row(
                            "SELECT labels_json FROM gmail_messages WHERE account_id COLLATE BINARY = ?1 AND provider_id COLLATE BINARY = ?2 LIMIT 1",
                            params![account.id, gid],
                            |r| r.get(0),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    let labels: Vec<String> = labels_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                        .unwrap_or_default();
                    let in_inbox = labels.iter().any(|l| l == "INBOX")
                        && !labels.iter().any(|l| l == "TRASH" || l == "SPAM");
                    if !in_inbox {
                        return changed();
                    }
                }
            }
            source_cache.insert(req.email_id.clone(), row);
        }
        let msg = &source_cache[&req.email_id];
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&msg.attachments_json) else {
            return changed();
        };
        let mut id_counts: HashMap<String, usize> = HashMap::new();
        let mut matched_item: Option<&Value> = None;
        for item in &items {
            if let Some(pid) = extract_part_id(item.get("id")) {
                *id_counts.entry(pid.clone()).or_insert(0) += 1;
                if pid == req.part_id {
                    matched_item = Some(item);
                }
            }
        }
        if id_counts.get(&req.part_id).copied() != Some(1) {
            return changed();
        }
        let Some(item) = matched_item else {
            return changed();
        };
        let Some(storage_url) = item.get("storageUrl").and_then(Value::as_str) else {
            return changed();
        };
        let Some(blob_id) = valid_local_storage_blob_id(storage_url) else {
            return changed();
        };
        if !seen_urls.insert(storage_url.to_owned()) {
            return changed();
        }
        let blob_meta: Option<(i64, i64, String, String)> = conn
            .query_row(
                "SELECT rowid, length(data), filename, mime FROM blobs WHERE id COLLATE BINARY = ?1",
                [blob_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((blob_rowid, blob_len_i64, blob_filename, blob_mime)) = blob_meta else {
            return changed();
        };
        let Ok(blob_size) = u64::try_from(blob_len_i64) else {
            return changed();
        };
        if blob_size == 0 || blob_size > ATTACHMENT_CAP {
            return changed();
        }
        if let Some(stated) = item.get("size").filter(|v| !v.is_null()) {
            if stated.as_u64() != Some(blob_size) {
                return changed();
            }
        }
        let expected_proof = compute_inbox_attachment_proof(
            review,
            &account,
            msg,
            &InboxBlobPartMeta {
                part_id: &req.part_id,
                storage_url,
                blob_rowid,
                blob_size,
                blob_filename: &blob_filename,
                blob_mime: &blob_mime,
            },
        );
        if !ct_eq_str(&expected_proof, &req.proof) {
            return changed();
        }
        total_bytes = total_bytes.saturating_add(blob_size);
        if total_bytes > ATTACHMENT_CAP {
            return fail(
                "inbox_attachment",
                "These files exceed the draft's 25 MiB outgoing attachment limit.",
            );
        }
        let filename = item
            .get("filename")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let trimmed = blob_filename.trim();
                if trimmed.is_empty() {
                    "attachment"
                } else {
                    trimmed
                }
            })
            .to_owned();
        let mime_type = item
            .get("mimeType")
            .or_else(|| item.get("contentType"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let trimmed = blob_mime.trim();
                if trimmed.is_empty() {
                    "application/octet-stream"
                } else {
                    trimmed
                }
            })
            .to_owned();

        resolved.push(ResolvedSelection {
            part_id: req.part_id.clone(),
            blob_id: blob_id.to_owned(),
            blob_rowid,
            blob_size,
            filename,
            mime_type,
            expected_proof,
            expected_content_proof: req.content_proof.clone(),
        });
    }

    let mut attachments = Vec::with_capacity(resolved.len());
    for sel in resolved {
        let bytes: Option<Vec<u8>> = conn
            .query_row(
                "SELECT data FROM blobs WHERE id COLLATE BINARY = ?1 AND rowid = ?2 AND length(data) = ?3",
                params![sel.blob_id, sel.blob_rowid, sel.blob_size as i64],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        let Some(bytes) = bytes.filter(|b| (b.len() as u64) == sel.blob_size && !b.is_empty())
        else {
            return fail(
                "inbox_attachment",
                "The stored Inbox file changed. Select it again.",
            );
        };
        let content_proof = compute_inbox_content_proof(&sel.expected_proof, &bytes);
        if pin {
            attachments.push(json!({ "contentProof": content_proof }));
        } else {
            if !ct_eq_str(&content_proof, &sel.expected_content_proof) {
                return fail(
                    "inbox_attachment",
                    "The stored Inbox file changed. Select it again.",
                );
            }
            attachments.push(json!({
                "id": sel.part_id,
                "filename": sel.filename,
                "mimeType": sel.mime_type,
                "size": bytes.len(),
                "bytes": {
                    "type": "Buffer",
                    "encoding": "base64",
                    "data": encode_standard_base64(&bytes),
                },
                "contentProof": content_proof,
            }));
        }
    }

    ok(json!({ "attachments": attachments }))
}

fn encode_standard_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if bytes.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3).saturating_mul(4));
    let (chunks, remainder) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match remainder {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}
