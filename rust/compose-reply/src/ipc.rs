#![forbid(unsafe_code)]

use crate::drafts_scheduled;
use crate::forward_dsn_followups;
use crate::templates_signatures;
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_ipc_dispatcher::Window;
use serde_json::Value;

/// Handles all 20 Wave 2 B2-3 IPC channels owned by `morrow-compose-reply`:
/// forward originals, compose context, sent followups, draft & forward prep,
/// DSN redraft, draft save & wording, scheduled sends, templates, and signatures.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    let window = host.window();
    if window == Window::Reader {
        if channel == "mail:prepareDraft"
            && (payload.get("inboxAttachmentReview").is_some()
                || payload.get("strictLocal").is_some())
        {
            return None;
        }
        if !matches!(
            channel,
            "mail:prepareForward"
                | "mail:reviewForwardOriginals"
                | "mail:stageForwardOriginals"
                | "mail:prepareDraft"
                | "mail:readDraftWording"
                | "mail:getComposeContext"
                | "mail:dsnRedraft"
                | "mail:sentFollowups"
        ) {
            return None;
        }
        if let Err(err) = check_reader_scope(host, channel, payload) {
            return Some(err);
        }
    } else if !matches!(window, Window::Main | Window::Compose) {
        return None;
    }
    if channel == "mail:sentFollowups" && window == Window::Compose {
        return None;
    }
    if matches!(channel, "mail:saveTemplate" | "mail:deleteTemplate") && window != Window::Main {
        return None;
    }
    let reply = match channel {
        "mail:reviewForwardOriginals" => {
            forward_dsn_followups::handle_review_forward_originals(host, payload)
        }
        "mail:stageForwardOriginals" => {
            forward_dsn_followups::handle_stage_forward_originals(host, payload)
        }
        "mail:getComposeContext" => drafts_scheduled::handle_get_compose_context(host, payload),
        "mail:sentFollowups" => forward_dsn_followups::handle_sent_followups(host, payload),
        "mail:prepareDraft" => drafts_scheduled::handle_prepare_draft(host, payload),
        "mail:prepareForward" => forward_dsn_followups::handle_prepare_forward(host, payload),
        "mail:dsnRedraft" => forward_dsn_followups::handle_dsn_redraft(host, payload),
        "mail:upsertDraft" => drafts_scheduled::handle_upsert_draft(host, payload),
        "mail:readDraftWording" => drafts_scheduled::handle_read_draft_wording(host, payload),
        "mail:scheduleSend" => drafts_scheduled::handle_schedule_send(host, payload),
        "mail:listScheduled" => drafts_scheduled::handle_list_scheduled(host, payload),
        "mail:cancelScheduled" => drafts_scheduled::handle_cancel_scheduled(host, payload),
        "mail:restoreScheduled" => drafts_scheduled::handle_restore_scheduled(host, payload),
        "mail:editScheduled" => drafts_scheduled::handle_edit_scheduled(host, payload),
        "mail:listTemplates" => templates_signatures::handle_list_templates(host, payload),
        "mail:saveTemplate" => templates_signatures::handle_save_template(host, payload),
        "mail:deleteTemplate" => templates_signatures::handle_delete_template(host, payload),
        "mail:listSignatures" => templates_signatures::handle_list_signatures(host, payload),
        "mail:upsertSignature" => templates_signatures::handle_upsert_signature(host, payload),
        "mail:deleteSignature" => templates_signatures::handle_delete_signature(host, payload),
        _ => return None,
    };
    Some(reply)
}

fn check_reader_scope(host: &dyn SpokeHost, channel: &str, payload: &Value) -> Result<(), Value> {
    let deny = |code: &'static str, msg: &str| {
        serde_json::json!({
            "value": {
                "success": false,
                "error": {
                    "code": code,
                    "message": msg,
                    "status": 0,
                    "retryable": false
                }
            }
        })
    };
    let Some(seed) = host.reader_seed() else {
        return Err(deny("invalid", "Reader window is not bound."));
    };
    let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
    if seed_acc.is_empty() || seed_msg.is_empty() {
        return Err(deny("invalid", "Reader window is not bound."));
    }
    let req_acc = payload.get("accountId").and_then(Value::as_str);
    let ok = match channel {
        "mail:prepareForward" => {
            payload.get("emailId").and_then(Value::as_str) == Some(seed_msg)
                && req_acc.is_none_or(|a| a == seed_acc)
        }
        "mail:reviewForwardOriginals" | "mail:stageForwardOriginals" => {
            seed_acc == "__morrow_local__"
                && req_acc == Some("__morrow_local__")
                && payload
                    .get("sources")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|s| s.get("id").and_then(Value::as_str) == Some(seed_msg))
                    })
        }
        "mail:prepareDraft" => {
            payload.get("inboxAttachmentReview").is_none()
                && payload.get("strictLocal").is_none()
                && payload.get("emailId").and_then(Value::as_str) == Some(seed_msg)
                && req_acc.is_none_or(|a| a == seed_acc)
        }
        "mail:readDraftWording" | "mail:dsnRedraft" => {
            req_acc == Some(seed_acc)
                && payload.get("emailId").and_then(Value::as_str) == Some(seed_msg)
        }
        "mail:getComposeContext" => {
            req_acc == Some(seed_acc)
                && payload.get("sourceMessageId").and_then(Value::as_str) == Some(seed_msg)
        }
        "mail:sentFollowups" => {
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let base_ok = matches!(
                action,
                "inspect"
                    | "save"
                    | "inspectPersonal"
                    | "savePersonal"
                    | "openPersonal"
                    | "completePersonal"
            ) && req_acc == Some(seed_acc)
                && payload.get("emailId").and_then(Value::as_str) == Some(seed_msg);
            if !base_ok {
                false
            } else if action == "save" {
                if payload.get("threadReminder").is_some() {
                    return Err(deny("invalid", "Action does not belong to this reader."));
                }
                if let Some(raw_msg_id) = payload.get("messageId") {
                    let Some(req_rfc) =
                        forward_dsn_followups::normalize_message_id(Some(raw_msg_id))
                    else {
                        return Err(deny("invalid", "Action does not belong to this reader."));
                    };
                    let db_rfc: Option<String> = match crate::storage::with_mail_read_if_present(
                        host,
                        |conn| {
                            Ok(conn
                                .query_row(
                                    "SELECT rfc_message_id FROM messages WHERE id = ?1 AND account_id = ?2",
                                    rusqlite::params![seed_msg, seed_acc],
                                    |r| r.get::<_, Option<String>>(0),
                                )
                                .ok()
                                .flatten())
                        },
                    ) {
                        Ok(Some(rfc)) => rfc,
                        _ => return Err(deny("invalid", "Action does not belong to this reader.")),
                    };
                    db_rfc
                        .as_deref()
                        .and_then(|raw| {
                            forward_dsn_followups::normalize_message_id(Some(&Value::String(
                                raw.to_owned(),
                            )))
                        })
                        .is_some_and(|expected| expected == req_rfc)
                } else {
                    true
                }
            } else {
                true
            }
        }
        _ => false,
    };
    if !ok {
        return Err(deny("invalid", "Action does not belong to this reader."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sha256_hex;
    use morrow_ipc_dispatcher::Window;
    use morrow_mail_rules::confirmed_writes::INTENT_JOURNAL_MAGIC;
    use rusqlite::{params, Connection};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestHost {
        dir: PathBuf,
        events: Vec<(String, Value)>,
        window: Window,
    }

    impl Drop for TestHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl SpokeHost for TestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn window(&self) -> Window {
            self.window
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

    fn setup_fixture_profile(name: &str) -> TestHost {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-b23-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        mail.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
             CREATE TABLE mail_templates (account_id TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL, subject TEXT NOT NULL, html_body TEXT NOT NULL, PRIMARY KEY (account_id, id));
             CREATE TABLE signatures (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, name TEXT NOT NULL, body_text TEXT, body_html TEXT, is_default INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE signature_domains (account_id TEXT NOT NULL, domain TEXT NOT NULL, signature_id TEXT NOT NULL, PRIMARY KEY (account_id, domain));
             CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, payload_json TEXT NOT NULL, send_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', error TEXT, message_id TEXT, receipt_json TEXT, summary_json TEXT, created_at INTEGER NOT NULL);
             CREATE TABLE sent_followups (account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, due_at INTEGER NOT NULL, source_json TEXT NOT NULL, PRIMARY KEY (account_id, rfc_id));
             CREATE TABLE personal_followups (account_id TEXT NOT NULL, message_id TEXT NOT NULL, due_at INTEGER NOT NULL, label TEXT NOT NULL, source_json TEXT NOT NULL, PRIMARY KEY (account_id, message_id));
             CREATE TABLE sent_followup_history (account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, cleared_at INTEGER NOT NULL, subject TEXT NOT NULL, reply_json TEXT NOT NULL, PRIMARY KEY (account_id, rfc_id));",
        )
        .unwrap();
        mail.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
             VALUES ('acct-1', 'owner@example.test', 'owner@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 1000, 'Owner Name', '{\"email\":\"owner@example.test\",\"identities\":[{\"email\":\"owner@example.test\",\"name\":\"Owner Name\",\"verified\":true}]}')",
            [],
        )
        .unwrap();
        mail.execute(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox'), ('acct-1', 'Drafts', 'Drafts', 'drafts'), ('acct-1', 'Sent', 'Sent', 'sentitems')",
            [],
        )
        .unwrap();
        TestHost {
            dir,
            events: Vec::new(),
            window: Window::Main,
        }
    }

    #[test]
    fn drafts_and_scheduled_enforce_sender_identity_and_morrowj1_recovery() {
        let mut host = setup_fixture_profile("drafts");
        assert!(dispatch(&mut host, "unknown:channel", &json!({})).is_none());

        let spoofed = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "spoof@evil.invalid",
                "fromDisplayName": "Boss",
                "to": ["alice@example.test"],
                "subject": "Test",
                "body": "<p>Hello</p>"
            }),
        )
        .unwrap();
        assert_eq!(spoofed["value"]["error"]["code"], "invalid_from");

        let crlf_name = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "fromDisplayName": "Bad\r\nName",
                "subject": "Hi",
                "body": "<p>Body</p>"
            }),
        )
        .unwrap();
        assert_eq!(crlf_name["value"]["error"]["code"], "invalid_from");

        let saved = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Quarterly",
                "body": "<p>First wording</p>"
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true);
        let draft_id = saved["value"]["data"]["draftId"]
            .as_str()
            .unwrap()
            .to_owned();
        let rev1 = saved["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();

        let mail = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let drafts_total: i64 = mail
            .query_row(
                "SELECT total FROM folders WHERE account_id = 'acct-1' AND path = 'Drafts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(drafts_total, 1);
        drop(mail);
        assert!(host
            .events
            .iter()
            .any(|(ch, pl)| { ch == "mail:accountsUpdated" && pl["accountId"] == "acct-1" }));
        host.events.clear();

        let reused = dispatch(
            &mut host,
            "mail:readDraftWording",
            &json!({
                "accountId": "acct-1",
                "emailId": draft_id,
                "bodyEpoch": 0,
                "purpose": "reuse"
            }),
        )
        .unwrap();
        assert_eq!(reused["value"]["success"], true);
        assert_eq!(reused["value"]["data"]["revision"], rev1);

        let prepared = dispatch(
            &mut host,
            "mail:prepareDraft",
            &json!({ "emailId": draft_id, "draftRevision": rev1 }),
        )
        .unwrap();
        assert_eq!(prepared["value"]["success"], true);

        let future_ms = crate::storage::now_ms() + 120_000;
        let scheduled = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["bob@example.test"],
                "subject": "Scheduled",
                "body": "<p>Later</p>",
                "sendAt": future_ms
            }),
        )
        .unwrap();
        assert_eq!(scheduled["value"]["success"], true);
        assert!(host
            .events
            .iter()
            .any(|(ch, pl)| { ch == "mail:accountsUpdated" && pl["scheduledUpdated"] == true }));
        let sched_id = scheduled["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let canceled = dispatch(
            &mut host,
            "mail:cancelScheduled",
            &json!({ "id": sched_id }),
        )
        .unwrap();
        assert_eq!(canceled["value"]["success"], true);
        let restored = dispatch(
            &mut host,
            "mail:restoreScheduled",
            &json!({ "snapshot": canceled["value"]["data"]["snapshot"] }),
        )
        .unwrap();
        assert_eq!(restored["value"]["success"], true);

        // Unknown scheduled rows must require delivery acknowledgement before edit/recovery.
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute(
            "UPDATE scheduled_sends SET status = 'unknown' WHERE id = ?1",
            [&sched_id],
        )
        .unwrap();
        let blocked_edit =
            dispatch(&mut host, "mail:editScheduled", &json!({ "id": sched_id })).unwrap();
        assert_eq!(blocked_edit["value"]["error"]["code"], "delivery_review");
        let recovered = dispatch(
            &mut host,
            "mail:editScheduled",
            &json!({ "id": sched_id, "acknowledgeDelivery": true }),
        )
        .unwrap();
        assert_eq!(recovered["value"]["success"], true);
        assert!(!recovered["value"]["data"]["warning"]
            .as_str()
            .unwrap()
            .is_empty());

        let journal_bytes = std::fs::read(host.dir.join("mail-writes.morrowj1")).unwrap();
        assert!(journal_bytes.starts_with(INTENT_JOURNAL_MAGIC));
    }

    #[test]
    fn templates_signatures_forward_dsn_and_followups_work_end_to_end() {
        let mut host = setup_fixture_profile("full");
        let xss = dispatch(
            &mut host,
            "mail:saveTemplate",
            &json!({
                "accountId": "acct-1",
                "name": "Bad",
                "subject": "Subj",
                "htmlBody": "<p>Hi</p><script>alert(1)</script>"
            }),
        )
        .unwrap();
        assert_eq!(xss["value"]["error"]["code"], "template_markup");

        for bypass in [
            "<p title=x\"><script>alert(1)</script>x=\">Hello</p>",
            "<p style=\"background:url&#40;https://example.com&#41;\">Hello</p>",
            "<p style=\"background:url&#x28;https://example.com&#x29;\">Hello</p>",
            "<p style=\"background:url&lpar;https://example.com&rpar;\">Hello</p>",
        ] {
            let blocked = dispatch(
                &mut host,
                "mail:saveTemplate",
                &json!({
                    "accountId": "acct-1",
                    "name": "BadBypass",
                    "subject": "Subj",
                    "htmlBody": bypass
                }),
            )
            .unwrap();
            assert_eq!(
                blocked["value"]["error"]["code"], "template_markup",
                "{bypass}"
            );
        }

        let tpl = dispatch(
            &mut host,
            "mail:saveTemplate",
            &json!({
                "accountId": "acct-1",
                "name": "Welcome",
                "subject": "Hello",
                "htmlBody": "<p><a href=\"https://example.test\">Link</a></p>"
            }),
        )
        .unwrap();
        assert_eq!(tpl["value"]["success"], true);
        let tpl_id = tpl["value"]["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(
            dispatch(
                &mut host,
                "mail:deleteTemplate",
                &json!({ "accountId": "acct-1", "id": tpl_id }),
            )
            .unwrap()["value"]["data"],
            true
        );

        let sig1 = dispatch(
            &mut host,
            "mail:upsertSignature",
            &json!({
                "accountId": "acct-1",
                "name": "Work",
                "text": "-- Owner",
                "isDefault": true,
                "domains": ["Work.Example"]
            }),
        )
        .unwrap();
        assert_eq!(sig1["value"]["success"], true);
        let sig_clash = dispatch(
            &mut host,
            "mail:upsertSignature",
            &json!({
                "accountId": "acct-1",
                "name": "Second",
                "text": "-- Two",
                "domains": ["work.example"]
            }),
        )
        .unwrap();
        assert_eq!(sig_clash["value"]["success"], false);
        assert_eq!(
            dispatch(
                &mut host,
                "mail:listSignatures",
                &json!({ "accountId": "acct-1" }),
            )
            .unwrap()["value"]["data"]["defaultSignatureId"],
            sig1["value"]["data"]["id"]
        );

        // Seed local-folders.sqlite + Sent/Report/Incoming messages for forward, DSN & followups.
        let local = Connection::open(host.dir.join("local-folders.sqlite")).unwrap();
        local
            .execute_batch(
                "CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, info_sha TEXT NOT NULL, body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL, raw_size INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL);
                 CREATE TABLE attachments (message_id TEXT NOT NULL, id TEXT NOT NULL, data BLOB NOT NULL, sha TEXT NOT NULL, PRIMARY KEY(message_id, id));
                 CREATE TABLE transfers (source_key TEXT NOT NULL, destination TEXT NOT NULL, message_id TEXT NOT NULL, status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', PRIMARY KEY(source_key, destination));",
            )
            .unwrap();
        let raw_a = b"From: a@example.test\r\nSubject: A\r\n\r\nAlpha";
        let raw_b = b"From: b@example.test\r\nSubject: B\r\n\r\nBeta";
        for (id, subj, raw) in [
            ("local-message:1", "A", &raw_a[..]),
            ("local-message:2", "B", &raw_b[..]),
        ] {
            local
                .execute(
                    "INSERT INTO messages (id, folder_id, info, info_sha, body, body_sha, raw, raw_sha, raw_size, unread, starred, sort_ts, created_at)
                     VALUES (?1, 'local-folder:archive', ?2, '0', '{}', '0', ?3, ?4, ?5, 0, 0, 1, 1)",
                    params![
                        id,
                        serde_json::to_string(&json!({ "from": "a@example.test", "subject": subj, "date": "2026-01-01T00:00:00Z" })).unwrap(),
                        raw,
                        sha256_hex(raw),
                        raw.len() as i64
                    ],
                )
                .unwrap();
        }
        let sources = json!([
            { "id": "local-message:1", "folderId": "local-folder:archive" },
            { "id": "local-message:2", "folderId": "local-folder:archive" }
        ]);
        let reviewed = dispatch(
            &mut host,
            "mail:reviewForwardOriginals",
            &json!({ "accountId": "__morrow_local__", "sources": sources }),
        )
        .unwrap();
        assert_eq!(reviewed["value"]["success"], true);
        let proof = reviewed["value"]["data"]["proof"]
            .as_str()
            .unwrap()
            .to_owned();
        let staged = dispatch(
            &mut host,
            "mail:stageForwardOriginals",
            &json!({ "accountId": "__morrow_local__", "sources": sources, "proof": proof }),
        )
        .unwrap();
        assert_eq!(staged["value"]["success"], true);
        let blob_att = staged["value"]["data"]["attachments"][0].clone();

        let mail = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        mail.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, from_address, from_display_name, to_json, date_iso, date_source, list_sort_ts, attachments_json, body_complete, dsn_redraft_json)
             VALUES ('sent-1', 'acct-1', 'Sent', 10, 1, 'sent-1', '<orig-1@example.test>', 'Contract', 'owner@example.test', 'owner@example.test', 'Owner Name', '[\"typo@bad.invalid\"]', '2026-01-01T00:00:00Z', 'header', 1000, '[]', 1, '{\"kind\":\"original\",\"body\":\"text\",\"recipients\":[\"typo@bad.invalid\"]}'),
                    ('report-1', 'acct-1', 'INBOX', 11, 1, 'report-1', '<dsn-1@mailer.invalid>', 'Undelivered', 'postmaster@mailer.invalid', 'postmaster@mailer.invalid', '', '[\"owner@example.test\"]', '2026-01-02T00:00:00Z', 'received', 2000, '[]', 1, '{\"kind\":\"report\",\"id\":\"<orig-1@example.test>\",\"failed\":\"typo@bad.invalid\",\"notified\":\"owner@example.test\"}'),
                    ('fwd-src', 'acct-1', 'INBOX', 12, 1, 'fwd-src', '<fwd@example.test>', 'FwdSrc', 'alice@example.test', 'alice@example.test', '', '[\"owner@example.test\"]', '2026-01-02T00:00:00Z', 'header', 2500, ?1, 1, NULL)",
            [serde_json::to_string(&json!([blob_att])).unwrap()],
        )
        .unwrap();
        mail.execute(
            "UPDATE messages SET text_body = 'Please see contract.' WHERE id = 'sent-1'",
            [],
        )
        .unwrap();

        let prep_fwd = dispatch(
            &mut host,
            "mail:prepareForward",
            &json!({ "emailId": "fwd-src", "attachmentIds": [blob_att["id"]] }),
        )
        .unwrap();
        assert_eq!(prep_fwd["value"]["success"], true);

        let dsn_rev = dispatch(
            &mut host,
            "mail:dsnRedraft",
            &json!({ "action": "review", "accountId": "acct-1", "emailId": "report-1", "bodyEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(dsn_rev["value"]["success"], true);
        let dsn_saved = dispatch(
            &mut host,
            "mail:dsnRedraft",
            &json!({
                "action": "save",
                "accountId": "acct-1",
                "emailId": "report-1",
                "bodyEpoch": 0,
                "review": dsn_rev["value"]["data"]["review"],
                "to": "fixed@good.invalid",
                "confirmed": true
            }),
        )
        .unwrap();
        assert_eq!(dsn_saved["value"]["success"], true);

        let future = crate::storage::now_ms() + 60_000;
        let save_fu = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({
                "action": "save",
                "accountId": "acct-1",
                "emailId": "sent-1",
                "messageId": "<orig-1@example.test>",
                "dueAt": future,
                "expectedDueAt": null
            }),
        )
        .unwrap();
        assert_eq!(save_fu["value"]["success"], true);
        let overview = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({ "action": "overview" }),
        )
        .unwrap();
        assert_eq!(
            overview["value"]["data"]["sent"].as_array().unwrap().len(),
            1
        );

        let opened_sent = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({
                "action": "open",
                "accountId": "acct-1",
                "messageId": "<orig-1@example.test>",
                "expectedDueAt": future
            }),
        )
        .unwrap();
        assert_eq!(opened_sent["value"]["success"], true, "{opened_sent}");
        assert_eq!(opened_sent["value"]["data"]["email"]["id"], "sent-1");
        assert_eq!(opened_sent["value"]["data"]["email"]["accountId"], "acct-1");
        assert_eq!(opened_sent["value"]["data"]["email"]["folderId"], "Sent");
        assert_eq!(opened_sent["value"]["data"]["email"]["subject"], "Contract");
        assert_eq!(
            opened_sent["value"]["data"]["email"]["textBody"],
            "Please see contract."
        );
        assert_eq!(opened_sent["value"]["data"]["email"]["bodyComplete"], true);

        let save_personal = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({
                "action": "savePersonal",
                "accountId": "acct-1",
                "emailId": "fwd-src",
                "dueAt": future,
                "label": "Call back",
                "expectedDueAt": null,
                "expectedLabel": ""
            }),
        )
        .unwrap();
        assert_eq!(save_personal["value"]["success"], true, "{save_personal}");
        let open_personal = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({
                "action": "openPersonal",
                "accountId": "acct-1",
                "emailId": "fwd-src",
                "expectedDueAt": future,
                "expectedLabel": "Call back"
            }),
        )
        .unwrap();
        assert_eq!(open_personal["value"]["success"], true, "{open_personal}");
        assert_eq!(open_personal["value"]["data"]["email"]["id"], "fwd-src");
        assert_eq!(
            open_personal["value"]["data"]["email"]["bodyComplete"],
            true
        );

        let mail = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        mail.execute(
            "INSERT INTO sent_followup_history (account_id, rfc_id, cleared_at, subject, reply_json)
             VALUES ('acct-1', '<orig-1@example.test>', ?1, 'Re: Contract', ?2)",
            params![crate::storage::now_ms(), json!({ "identity": ["fwd-src", "acct-1", "INBOX"] }).to_string()],
        )
        .unwrap();
        let cleared_at: i64 = mail
            .query_row(
                "SELECT cleared_at FROM sent_followup_history WHERE account_id = 'acct-1' AND rfc_id = '<orig-1@example.test>'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        drop(mail);
        let open_receipt = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({
                "action": "openReceipt",
                "accountId": "acct-1",
                "messageId": "<orig-1@example.test>",
                "expectedClearedAt": cleared_at
            }),
        )
        .unwrap();
        assert_eq!(open_receipt["value"]["success"], true, "{open_receipt}");
        assert_eq!(open_receipt["value"]["data"]["email"]["id"], "fwd-src");
        assert_eq!(open_receipt["value"]["data"]["email"]["subject"], "FwdSrc");
        assert_eq!(open_receipt["value"]["data"]["email"]["bodyComplete"], true);

        // openPersonal accepts empty string body_warning ('') and rejects non-empty body_warning ('truncated').
        let mail = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        mail.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, from_address, from_display_name, to_json, date_iso, date_source, list_sort_ts, text_body, attachments_json, body_complete, body_warning)
             VALUES
               ('pers-empty-warn', 'acct-1', 'INBOX', 13, 1, 'pers-empty-warn', '<pew@example.test>', 'EmptyWarn', 'alice@example.test', 'alice@example.test', '', '[\"owner@example.test\"]', '2026-01-03T00:00:00Z', 'header', 2600, 'Clean body', '[]', 1, ''),
               ('pers-trunc-warn', 'acct-1', 'INBOX', 14, 1, 'pers-trunc-warn', '<ptw@example.test>', 'TruncWarn', 'alice@example.test', 'alice@example.test', '', '[\"owner@example.test\"]', '2026-01-03T00:01:00Z', 'header', 2700, 'Partial body', '[]', 1, 'truncated');",
        )
        .unwrap();
        drop(mail);
        for id in ["pers-empty-warn", "pers-trunc-warn"] {
            let saved_p = dispatch(
                &mut host,
                "mail:sentFollowups",
                &json!({
                    "action": "savePersonal",
                    "accountId": "acct-1",
                    "emailId": id,
                    "dueAt": future,
                    "label": "WarnCheck",
                    "expectedDueAt": null,
                    "expectedLabel": ""
                }),
            )
            .unwrap();
            assert_eq!(saved_p["value"]["success"], true, "{id}: {saved_p}");
        }
        let open_empty_warn = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({
                "action": "openPersonal",
                "accountId": "acct-1",
                "emailId": "pers-empty-warn",
                "expectedDueAt": future,
                "expectedLabel": "WarnCheck"
            }),
        )
        .unwrap();
        assert_eq!(
            open_empty_warn["value"]["success"], true,
            "{open_empty_warn}"
        );
        assert_eq!(
            open_empty_warn["value"]["data"]["email"]["textBody"],
            "Clean body"
        );
        let open_trunc_warn = dispatch(
            &mut host,
            "mail:sentFollowups",
            &json!({
                "action": "openPersonal",
                "accountId": "acct-1",
                "emailId": "pers-trunc-warn",
                "expectedDueAt": future,
                "expectedLabel": "WarnCheck"
            }),
        )
        .unwrap();
        assert_eq!(
            open_trunc_warn["value"]["success"], false,
            "{open_trunc_warn}"
        );
        assert_eq!(open_trunc_warn["value"]["error"]["code"], "sent_followup");
    }

    #[test]
    fn non_compose_windows_and_compose_template_writes_are_rejected() {
        const CHANNELS: [&str; 20] = [
            "mail:reviewForwardOriginals",
            "mail:stageForwardOriginals",
            "mail:getComposeContext",
            "mail:sentFollowups",
            "mail:prepareDraft",
            "mail:prepareForward",
            "mail:dsnRedraft",
            "mail:upsertDraft",
            "mail:readDraftWording",
            "mail:scheduleSend",
            "mail:listScheduled",
            "mail:cancelScheduled",
            "mail:restoreScheduled",
            "mail:editScheduled",
            "mail:listTemplates",
            "mail:saveTemplate",
            "mail:deleteTemplate",
            "mail:listSignatures",
            "mail:upsertSignature",
            "mail:deleteSignature",
        ];

        let mut host = setup_fixture_profile("window-guard");
        for blocked in [Window::AiSetup, Window::Translate, Window::ReceiptPdf] {
            host.window = blocked;
            for ch in CHANNELS {
                assert!(
                    dispatch(&mut host, ch, &json!({})).is_none(),
                    "{blocked:?} should reject {ch}"
                );
            }
        }

        host.window = Window::Reader;
        for blocked_reader in [
            "mail:upsertDraft",
            "mail:scheduleSend",
            "mail:listScheduled",
            "mail:cancelScheduled",
            "mail:restoreScheduled",
            "mail:editScheduled",
            "mail:listTemplates",
            "mail:saveTemplate",
            "mail:deleteTemplate",
            "mail:listSignatures",
            "mail:upsertSignature",
            "mail:deleteSignature",
        ] {
            assert!(
                dispatch(&mut host, blocked_reader, &json!({})).is_none(),
                "Reader must reject {blocked_reader}"
            );
        }
        // Unbound Reader rejects all 8 Reader-eligible compose-reply channels fail-closed.
        for allowed_reader in [
            "mail:prepareForward",
            "mail:reviewForwardOriginals",
            "mail:stageForwardOriginals",
            "mail:prepareDraft",
            "mail:readDraftWording",
            "mail:getComposeContext",
            "mail:dsnRedraft",
            "mail:sentFollowups",
        ] {
            let res = dispatch(&mut host, allowed_reader, &json!({})).unwrap();
            assert_eq!(res["value"]["success"], false);
            assert_eq!(res["value"]["error"]["code"], "invalid");
        }
        assert!(dispatch(
            &mut host,
            "mail:prepareDraft",
            &json!({ "inboxAttachmentReview": {}, "strictLocal": true }),
        )
        .is_none());

        // Bound Reader permits seed-scoped calls and blocks cross-account / cross-message / global overview.
        {
            let mail = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            mail.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, to_json, date_iso, list_sort_ts, body_complete, recipient_headers_json)
                 VALUES ('seed-msg', 'acct-1', 'INBOX', 1, 1, 'thr-seed', '<seed@example.test>', 'Hi', 'Alice <alice@example.test>', '[\"owner@example.test\"]', '2026-12-09T00:00:00Z', 1000, 1, '{\"replyTo\":[]}'),
                        ('other-sent', 'acct-1', 'Sent', 2, 1, 'thr-other', '<other-sent@example.test>', 'Other', 'owner@example.test', '[\"bob@example.test\"]', '2026-12-09T00:00:00Z', 1001, 1, '{\"replyTo\":[]}')",
                [],
            )
            .unwrap();
        }
        struct ScopedComposeReader<'a>(&'a Path, Value);
        impl SpokeHost for ScopedComposeReader<'_> {
            fn profile_dir(&self) -> Option<&Path> {
                Some(self.0)
            }
            fn window(&self) -> Window {
                Window::Reader
            }
            fn reader_seed(&self) -> Option<&Value> {
                Some(&self.1)
            }
            fn emit_event(&mut self, _ch: &str, _p: Value) {}
            fn read_secret(&self, _a: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _a: &str, _s: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _a: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _s: &str, _m: &str) {}
        }
        let mut rhost = ScopedComposeReader(
            &host.dir,
            json!({ "accountId": "acct-1", "messageId": "seed-msg" }),
        );
        let ok_ctx = dispatch(
            &mut rhost,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "seed-msg", "kind": "reply" }),
        )
        .unwrap();
        assert_eq!(ok_ctx["value"]["success"], true, "{ok_ctx}");
        for bad_call in [
            (
                "mail:getComposeContext",
                json!({ "accountId": "acct-other", "sourceMessageId": "seed-msg", "kind": "reply" }),
            ),
            (
                "mail:getComposeContext",
                json!({ "accountId": "acct-1", "sourceMessageId": "other-msg", "kind": "reply" }),
            ),
            ("mail:prepareForward", json!({ "emailId": "other-msg" })),
            (
                "mail:prepareDraft",
                json!({ "emailId": "other-msg", "draftRevision": "x" }),
            ),
            (
                "mail:readDraftWording",
                json!({ "accountId": "acct-1", "emailId": "other-msg", "bodyEpoch": 0 }),
            ),
            (
                "mail:dsnRedraft",
                json!({ "action": "review", "accountId": "acct-other", "emailId": "seed-msg", "bodyEpoch": 0 }),
            ),
            ("mail:sentFollowups", json!({ "action": "overview" })),
            (
                "mail:sentFollowups",
                json!({ "action": "inspect", "accountId": "acct-1", "emailId": "other-msg" }),
            ),
            (
                "mail:sentFollowups",
                json!({ "action": "open", "accountId": "acct-1", "emailId": "seed-msg", "messageId": "<other-sent@example.test>", "expectedDueAt": null }),
            ),
            (
                "mail:sentFollowups",
                json!({ "action": "dismiss", "accountId": "acct-1", "emailId": "seed-msg", "messageId": "<other-sent@example.test>", "expectedDueAt": null }),
            ),
            (
                "mail:sentFollowups",
                json!({ "action": "openReceipt", "accountId": "acct-1", "emailId": "seed-msg", "messageId": "<other-sent@example.test>", "expectedClearedAt": 0 }),
            ),
            (
                "mail:sentFollowups",
                json!({
                    "action": "save",
                    "accountId": "acct-1",
                    "emailId": "seed-msg",
                    "messageId": "<other-sent@example.test>",
                    "dueAt": crate::storage::now_ms() + 60_000,
                    "expectedDueAt": null
                }),
            ),
            (
                "mail:sentFollowups",
                json!({
                    "action": "save",
                    "accountId": "acct-1",
                    "emailId": "seed-msg",
                    "messageId": null,
                    "dueAt": crate::storage::now_ms() + 60_000,
                    "expectedDueAt": null
                }),
            ),
        ] {
            let denied = dispatch(&mut rhost, bad_call.0, &bad_call.1).unwrap();
            assert_eq!(
                denied["value"]["success"], false,
                "{} {:?}",
                bad_call.0, bad_call.1
            );
            assert_eq!(denied["value"]["error"]["code"], "invalid");
        }
        let ok_inspect = dispatch(
            &mut rhost,
            "mail:sentFollowups",
            &json!({ "action": "inspect", "accountId": "acct-1", "emailId": "seed-msg" }),
        )
        .unwrap();
        assert_eq!(ok_inspect["value"]["success"], true);
        let ok_save = dispatch(
            &mut rhost,
            "mail:sentFollowups",
            &json!({
                "action": "save",
                "accountId": "acct-1",
                "emailId": "seed-msg",
                "messageId": "<seed@example.test>",
                "dueAt": crate::storage::now_ms() + 60_000,
                "expectedDueAt": null
            }),
        )
        .unwrap();
        assert_eq!(ok_save["value"]["success"], true, "{ok_save}");

        assert!(dispatch(
            &mut rhost,
            "mail:prepareDraft",
            &json!({ "emailId": "seed-msg", "inboxAttachmentReview": {}, "strictLocal": true }),
        )
        .is_none());

        host.window = Window::Compose;
        for ch in ["mail:saveTemplate", "mail:deleteTemplate"] {
            assert!(
                dispatch(&mut host, ch, &json!({})).is_none(),
                "Compose must reject {ch}"
            );
        }
        assert!(dispatch(
            &mut host,
            "mail:listScheduled",
            &json!({ "summary": true, "outbox": false, "includeRows": false, "offset": 0, "limit": 20 })
        )
        .is_some());
        assert!(dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1" })
        )
        .is_some());
        assert!(dispatch(
            &mut host,
            "mail:listTemplates",
            &json!({ "accountId": "acct-1" })
        )
        .is_some());

        host.window = Window::Main;
        assert!(dispatch(
            &mut host,
            "mail:saveTemplate",
            &json!({ "accountId": "acct-1", "name": "Welcome", "subject": "Hi", "htmlBody": "<p>Hi</p>" })
        )
        .is_some());
        assert!(dispatch(
            &mut host,
            "mail:deleteTemplate",
            &json!({ "accountId": "acct-1", "id": "missing" })
        )
        .is_some());
    }

    #[test]
    fn bug06_bug07_bug08_compose_context_settings_nested_angles_and_draft_recipients() {
        let mut host = setup_fixture_profile("w1-s1-repro");
        std::fs::write(
            host.dir.join("settings.json"),
            serde_json::to_string(&json!({
                "ccByDomain": { "work.invalid": ["team@work.invalid"] },
                "bccByDomain": { "work.invalid": ["audit@work.invalid"] },
                "accounts": {
                    "acct-1": {
                        "aliases": [{ "address": "owner@example.test", "domain": "work.invalid" }]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, to_json, cc_json, date_iso, list_sort_ts, recipient_headers_json)
             VALUES ('src-angle', 'acct-1', 'INBOX', 1, 1, 'thr-angle', '<src@example.test>', 'Nested', 'Team <Ops> <ops@example.test>', '[\"owner@example.test\", \"Lead <Dev> <lead@example.test>\"]', '[\"\\\"Ops <inner@wrong.test>\\\" <cc@example.test>\"]', '2026-12-09T00:00:00Z', 1000, '{\"replyTo\":[]}')",
            [],
        )
        .unwrap();

        // BUG-06: mail:getComposeContext must include normalized settings for changeComposeFrom.
        // BUG-07: reply-all seed must keep Team <Ops> <ops@example.test>, Lead <Dev> <lead@example.test>, and quoted angle names.
        let ctx = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "src-angle", "kind": "all" }),
        )
        .unwrap();
        assert_eq!(ctx["value"]["success"], true);
        let data = &ctx["value"]["data"];
        assert_eq!(
            data["settings"]["ccByDomain"]["work.invalid"],
            json!(["team@work.invalid"])
        );
        assert_eq!(
            data["settings"]["accounts"]["acct-1"]["aliases"][0]["domain"],
            "work.invalid"
        );
        assert_eq!(data["seed"]["to"], "Team <Ops> <ops@example.test>");
        assert_eq!(
            data["seed"]["cc"],
            "Lead <Dev> <lead@example.test>, \"Ops <inner@wrong.test>\" <cc@example.test>"
        );

        // BUG-08: upsertDraft must preserve recipient display names and unfinished tokens.
        let saved = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["Alice Smith <alice@example.test>", "bob@"],
                "cc": [{ "name": "Ops, Team", "address": "ops@example.test" }],
                "bcc": "Carol <carol@example.test>",
                "subject": "Draft recipients",
                "body": "<p>Body</p>"
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true);
        let draft_id = saved["value"]["data"]["draftId"].as_str().unwrap();
        let rev = saved["value"]["data"]["draftRevision"].as_str().unwrap();
        let prepared = dispatch(
            &mut host,
            "mail:prepareDraft",
            &json!({ "emailId": draft_id, "draftRevision": rev }),
        )
        .unwrap();
        let email = &prepared["value"]["data"]["email"];
        assert_eq!(
            email["to"],
            json!(["Alice Smith <alice@example.test>", "bob@"])
        );
        assert_eq!(email["cc"], json!(["\"Ops, Team\" <ops@example.test>"]));
        assert_eq!(email["bcc"], json!(["Carol <carol@example.test>"]));

        // Control characters (\r/\n/\0) in draft recipients must be rejected.
        let crlf_draft = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["Bad\r\nUser <bad@example.test>"],
                "subject": "Bad",
                "body": "<p>Body</p>"
            }),
        )
        .unwrap();
        assert_eq!(crlf_draft["value"]["success"], false);
        assert_eq!(crlf_draft["value"]["error"]["code"], "invalid");

        // editScheduled -> draft recovery must also preserve display names.
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + 180_000;
        let sched = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["Sched Display <sched@example.test>"],
                "cc": ["CC Name <cc@example.test>"],
                "subject": "Scheduled",
                "body": "<p>Later</p>",
                "sendAt": future
            }),
        )
        .unwrap();
        assert_eq!(sched["value"]["success"], true);
        let sched_id = sched["value"]["data"]["id"].as_str().unwrap();
        let recovered =
            dispatch(&mut host, "mail:editScheduled", &json!({ "id": sched_id })).unwrap();
        assert_eq!(recovered["value"]["success"], true);
        let recovered_id = recovered["value"]["data"]["emailId"].as_str().unwrap();
        let recovered_row = crate::storage::get_message(&conn, recovered_id).unwrap();
        let recovered_rev = crate::storage::draft_revision(&recovered_row);
        let recovered_open = dispatch(
            &mut host,
            "mail:prepareDraft",
            &json!({ "emailId": recovered_id, "draftRevision": recovered_rev }),
        )
        .unwrap();
        assert_eq!(recovered_open["value"]["success"], true);
        assert_eq!(
            recovered_open["value"]["data"]["email"]["to"],
            json!(["Sched Display <sched@example.test>"])
        );
        assert_eq!(
            recovered_open["value"]["data"]["email"]["cc"],
            json!(["CC Name <cc@example.test>"])
        );
    }

    #[test]
    fn list_scheduled_supports_summary_pagination_outbox_and_id_queries() {
        let mut host = setup_fixture_profile("list-sched");
        let now = crate::storage::now_ms();
        let sched = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["sched@example.test"],
                "subject": "Future Scheduled",
                "body": "<p>Scheduled body</p>",
                "sendAt": now + 120_000
            }),
        )
        .unwrap();
        assert_eq!(sched["value"]["success"], true);
        let sched_id = sched["value"]["data"]["id"].as_str().unwrap().to_owned();

        let outbox = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["undo@example.test"],
                "subject": "Undo Send Item",
                "body": "<p>Undo body</p>",
                "outbox": true,
                "sendAt": now + 10_000
            }),
        )
        .unwrap();
        assert_eq!(outbox["value"]["success"], true);
        let outbox_id = outbox["value"]["data"]["id"].as_str().unwrap().to_owned();

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, created_at)
             VALUES ('sched-unknown', 'acct-1', '{\"to\":[\"u@example.test\"],\"subject\":\"Uncertain\",\"body\":\"<p>U</p>\"}', ?1, 'unknown', 'Check Sent', ?2)",
            params![now - 5_000, now - 10_000],
        )
        .unwrap();

        let sum_sched = dispatch(
            &mut host,
            "mail:listScheduled",
            &json!({ "summary": true, "outbox": false, "includeRows": true, "offset": 0, "limit": 1 }),
        )
        .unwrap();
        assert_eq!(sum_sched["value"]["success"], true);
        assert_eq!(sum_sched["value"]["data"]["outboxTotal"], 1);
        assert_eq!(sum_sched["value"]["data"]["reviewCount"], 1);
        assert_eq!(sum_sched["value"]["data"]["hasMore"], true);
        assert_eq!(
            sum_sched["value"]["data"]["rows"].as_array().unwrap().len(),
            1
        );
        assert_eq!(sum_sched["value"]["data"]["rows"][0]["id"], "sched-unknown");

        let sum_outbox = dispatch(
            &mut host,
            "mail:listScheduled",
            &json!({ "summary": true, "outbox": true, "includeRows": true, "offset": 0, "limit": 200, "selectedId": outbox_id }),
        )
        .unwrap();
        assert_eq!(sum_outbox["value"]["success"], true);
        assert_eq!(
            sum_outbox["value"]["data"]["rows"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(sum_outbox["value"]["data"]["rows"][0]["id"], outbox_id);
        assert_eq!(
            sum_outbox["value"]["data"]["rows"][0]["htmlBody"],
            "<p>Undo body</p>"
        );
        assert_eq!(sum_outbox["value"]["data"]["selected"]["id"], outbox_id);

        let full_by_id = dispatch(
            &mut host,
            "mail:listScheduled",
            &json!({ "id": sched_id, "accountId": "acct-1" }),
        )
        .unwrap();
        assert_eq!(full_by_id["value"]["success"], true);
        let arr = full_by_id["value"]["data"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], sched_id);
        assert_eq!(arr[0]["htmlBody"], "<p>Scheduled body</p>");
    }

    #[test]
    fn get_compose_context_resolves_alias_from_recipient_headers_and_allows_empty_reply_to() {
        let mut host = setup_fixture_profile("alias-reply-headers");
        std::fs::write(
            host.dir.join("settings.json"),
            serde_json::to_string(&json!({
                "accounts": {
                    "acct-1": {
                        "aliases": [
                            { "address": "support@alias.example.test", "domain": "" },
                            { "address": "billing@alias.example.test", "domain": "" }
                        ]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, to_json, cc_json, date_iso, list_sort_ts, recipient_headers_json)
             VALUES
             ('msg-delivered-alias', 'acct-1', 'INBOX', 1, 1, 'thr-1', '<m1@sender.test>', 'Support ticket', 'Customer <cust@sender.test>', '[\"list@external.test\"]', '[]', '2026-12-09T00:00:00Z', 1000, '{\"originalTo\":[],\"deliveredTo\":[\"support@alias.example.test\"],\"envelopeTo\":[],\"replyTo\":[]}'),
             ('msg-original-alias', 'acct-1', 'INBOX', 2, 1, 'thr-2', '<m2@sender.test>', 'Billing ticket', 'Vendor <vendor@sender.test>', '[\"list@external.test\"]', '[]', '2026-12-09T00:01:00Z', 2000, '{\"originalTo\":[\"billing@alias.example.test\"],\"deliveredTo\":[],\"envelopeTo\":[],\"replyTo\":[]}'),
             ('msg-missing-headers', 'acct-1', 'INBOX', 3, 1, 'thr-3', '<m3@sender.test>', 'No headers', 'Peer <peer@sender.test>', '[\"owner@example.test\"]', '[]', '2026-12-09T00:02:00Z', 3000, NULL)",
            [],
        )
        .unwrap();

        let delivered_ctx = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "msg-delivered-alias", "kind": "reply" }),
        )
        .unwrap();
        assert_eq!(delivered_ctx["value"]["success"], true);
        assert_eq!(
            delivered_ctx["value"]["data"]["fromAddress"],
            "support@alias.example.test"
        );
        assert_eq!(delivered_ctx["value"]["data"]["replyTo"], json!([]));
        assert_eq!(
            delivered_ctx["value"]["data"]["seed"]["to"],
            "Customer <cust@sender.test>"
        );

        let original_ctx = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "msg-original-alias", "kind": "all" }),
        )
        .unwrap();
        assert_eq!(original_ctx["value"]["success"], true);
        assert_eq!(
            original_ctx["value"]["data"]["fromAddress"],
            "billing@alias.example.test"
        );
        assert_eq!(
            original_ctx["value"]["data"]["seed"]["to"],
            "Vendor <vendor@sender.test>"
        );

        let missing_ctx = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "msg-missing-headers", "kind": "reply" }),
        )
        .unwrap();
        assert_eq!(missing_ctx["value"]["success"], false);
        assert_eq!(missing_ctx["value"]["error"]["code"], "read");
    }

    fn setup_minimal_accounts_only_profile(name: &str) -> TestHost {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-b23-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mail = Connection::open(dir.join("mail.sqlite")).unwrap();
        mail.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
             INSERT INTO accounts (id, email) VALUES ('acct-1', 'owner@example.test');",
        )
        .unwrap();
        TestHost {
            dir,
            events: Vec::new(),
            window: Window::Main,
        }
    }

    #[test]
    fn missing_template_and_signature_tables_allow_readonly_reads_and_auto_create_on_writes() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let empty_dir = std::env::temp_dir().join(format!("morrow-b23-empty-dir-{nanos}"));
        std::fs::create_dir_all(&empty_dir).unwrap();
        let mut empty_host = TestHost {
            dir: empty_dir,
            events: Vec::new(),
            window: Window::Main,
        };
        let empty_tpl_res = templates_signatures::handle_list_templates(
            &mut empty_host,
            &json!({ "accountId": "acct-1" }),
        );
        assert_eq!(empty_tpl_res["value"]["success"], false);
        assert_eq!(empty_tpl_res["value"]["error"]["code"], "mail_not_ready");
        let empty_sig_res =
            templates_signatures::handle_list_signatures(&mut empty_host, &json!({}));
        assert_eq!(empty_sig_res["value"]["success"], true);
        assert_eq!(empty_sig_res["value"]["data"]["signatures"], json!([]));
        assert!(!empty_host.dir.join("mail.sqlite").exists());

        let mut host = setup_minimal_accounts_only_profile("minimal-tpl-sig");
        let mail_path = host.dir.join("mail.sqlite");
        let before_sha = sha256_hex(&std::fs::read(&mail_path).unwrap());

        let list_tpls = templates_signatures::handle_list_templates(
            &mut host,
            &json!({ "accountId": "acct-1" }),
        );
        assert_eq!(list_tpls["value"]["success"], true);
        assert_eq!(list_tpls["value"]["data"], json!([]));

        let list_sigs = templates_signatures::handle_list_signatures(
            &mut host,
            &json!({ "accountId": "acct-1" }),
        );
        assert_eq!(list_sigs["value"]["success"], true);
        assert_eq!(list_sigs["value"]["data"]["signatures"], json!([]));
        assert_eq!(
            list_sigs["value"]["data"]["defaultSignatureId"],
            Value::Null
        );
        assert_eq!(
            list_sigs["value"]["data"]["defaultSignaturePerAccount"],
            json!({})
        );
        assert_eq!(
            list_sigs["value"]["data"]["signatureByDomainPerAccount"],
            json!({})
        );

        let missing_sig_del = templates_signatures::handle_delete_signature(
            &mut host,
            &json!({ "accountId": "acct-1", "id": "sig-missing" }),
        );
        assert_eq!(missing_sig_del["value"]["success"], false);
        assert_eq!(missing_sig_del["value"]["error"]["code"], "not-found");

        assert_eq!(
            sha256_hex(&std::fs::read(&mail_path).unwrap()),
            before_sha,
            "Read-only template/signature listing must not modify mail.sqlite"
        );
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!host.dir.join(format!("mail.sqlite{suffix}")).exists());
        }

        // Verify deleteTemplate works on a minimal DB with no mail_templates table.
        let mut del_first_host = setup_minimal_accounts_only_profile("del-first");
        let del_missing_tpl = templates_signatures::handle_delete_template(
            &mut del_first_host,
            &json!({ "accountId": "acct-1", "id": "11111111-2222-4333-8444-555555555555" }),
        );
        assert_eq!(del_missing_tpl["value"]["success"], true);
        assert_eq!(del_missing_tpl["value"]["data"], true);

        // Save, list, update, and delete template on the minimal accounts-only DB.
        let created_tpl = templates_signatures::handle_save_template(
            &mut host,
            &json!({
                "accountId": "acct-1",
                "name": "Status Update",
                "subject": "Weekly Report",
                "htmlBody": "<p>All green</p>"
            }),
        );
        assert_eq!(created_tpl["value"]["success"], true);
        let tpl_id = created_tpl["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let listed_after_save = dispatch(
            &mut host,
            "mail:listTemplates",
            &json!({ "accountId": "acct-1" }),
        )
        .unwrap();
        assert_eq!(listed_after_save["value"]["success"], true);
        assert_eq!(
            listed_after_save["value"]["data"],
            json!([{
                "id": tpl_id,
                "name": "Status Update",
                "subject": "Weekly Report",
                "htmlBody": "<p>All green</p>"
            }])
        );

        let updated_tpl = templates_signatures::handle_save_template(
            &mut host,
            &json!({
                "accountId": "acct-1",
                "id": tpl_id,
                "name": "Status Update v2",
                "subject": "Weekly Report v2",
                "htmlBody": "<p>Updated</p>"
            }),
        );
        assert_eq!(updated_tpl["value"]["success"], true);
        assert_eq!(updated_tpl["value"]["data"]["id"], tpl_id);
        assert_eq!(updated_tpl["value"]["data"]["name"], "Status Update v2");

        let deleted_tpl = templates_signatures::handle_delete_template(
            &mut host,
            &json!({ "accountId": "acct-1", "id": tpl_id }),
        );
        assert_eq!(deleted_tpl["value"]["success"], true);
        assert_eq!(deleted_tpl["value"]["data"], true);
        let listed_after_del = templates_signatures::handle_list_templates(
            &mut host,
            &json!({ "accountId": "acct-1" }),
        );
        assert_eq!(listed_after_del["value"]["data"], json!([]));

        // Save, list, update, and delete signature + signature_domains on minimal DB.
        let created_sig = templates_signatures::handle_upsert_signature(
            &mut host,
            &json!({
                "accountId": "acct-1",
                "name": "Primary",
                "text": "-- Owner",
                "isDefault": true,
                "domains": ["Work.Example"]
            }),
        );
        assert_eq!(created_sig["value"]["success"], true);
        let sig_id = created_sig["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let listed_sigs = templates_signatures::handle_list_signatures(
            &mut host,
            &json!({ "accountId": "acct-1" }),
        );
        assert_eq!(listed_sigs["value"]["success"], true);
        assert_eq!(listed_sigs["value"]["data"]["defaultSignatureId"], sig_id);
        assert_eq!(
            listed_sigs["value"]["data"]["signatureByDomainPerAccount"]["acct-1"]["work.example"],
            sig_id
        );

        let updated_sig = templates_signatures::handle_upsert_signature(
            &mut host,
            &json!({
                "accountId": "acct-1",
                "id": sig_id,
                "name": "Primary HTML",
                "html": "<p>-- Owner</p>",
                "isDefault": false,
                "domains": ["ops.example"]
            }),
        );
        assert_eq!(updated_sig["value"]["success"], true);
        assert_eq!(updated_sig["value"]["data"]["html"], "<p>-- Owner</p>");

        let deleted_sig = templates_signatures::handle_delete_signature(
            &mut host,
            &json!({ "accountId": "acct-1", "id": sig_id }),
        );
        assert_eq!(deleted_sig["value"]["success"], true);
        assert_eq!(deleted_sig["value"]["data"], true);
        let listed_sigs_after = templates_signatures::handle_list_signatures(
            &mut host,
            &json!({ "accountId": "acct-1" }),
        );
        assert_eq!(listed_sigs_after["value"]["data"]["signatures"], json!([]));

        // Verify exact legacy Electron columns and index exist.
        let conn = Connection::open(&mail_path).unwrap();
        assert_eq!(crate::storage::list_accounts(&conn).len(), 1);
        let col_names = |table: &str| -> Vec<String> {
            let mut st = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            st.query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            col_names("mail_templates"),
            vec!["account_id", "id", "name", "subject", "html_body"]
        );
        assert_eq!(
            col_names("signatures"),
            vec![
                "id",
                "account_id",
                "name",
                "body_text",
                "body_html",
                "is_default",
                "created_at",
                "updated_at"
            ]
        );
        assert_eq!(
            col_names("signature_domains"),
            vec!["account_id", "domain", "signature_id"]
        );
        let idx_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'signatures_account')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(idx_exists);
    }

    #[test]
    fn schedule_send_splits_comma_recipients_and_rejects_invalid_recipients() {
        let mut host = setup_fixture_profile("sched-rcpt");
        let future = crate::storage::now_ms() + 180_000;

        for (label, payload) in [
            (
                "invalid cc",
                json!({
                    "accountId": "acct-1",
                    "fromAddress": "owner@example.test",
                    "to": "alice@example.test",
                    "cc": "not-an-email",
                    "subject": "Bad Cc",
                    "body": "<p>Hi</p>",
                    "sendAt": future
                }),
            ),
            (
                "invalid outbox to",
                json!({
                    "accountId": "acct-1",
                    "fromAddress": "owner@example.test",
                    "to": "alice@example.test, not-an-email",
                    "subject": "Bad Outbox",
                    "body": "<p>Hi</p>",
                    "outbox": true,
                    "sendAt": crate::storage::now_ms() + 10_000
                }),
            ),
        ] {
            let res = dispatch(&mut host, "mail:scheduleSend", &payload).unwrap();
            assert_eq!(res["value"]["success"], false, "{label}: {res}");
            assert_eq!(res["value"]["error"]["code"], "invalid", "{label}");
        }

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let count_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM scheduled_sends", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_before, 0);

        let ok_res = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": "\"Doe, Jane\" <jane@example.com>, bob@example.com",
                "cc": "Carol <carol@example.com>",
                "subject": "Multi Scheduled",
                "body": "<p>Multi</p>",
                "sendAt": future
            }),
        )
        .unwrap();
        assert_eq!(ok_res["value"]["success"], true, "{ok_res}");
        assert_eq!(
            ok_res["value"]["data"]["to"],
            json!(["\"Doe, Jane\" <jane@example.com>", "bob@example.com"])
        );
        assert_eq!(
            ok_res["value"]["data"]["cc"],
            json!(["Carol <carol@example.com>"])
        );
    }

    #[test]
    fn reply_context_populates_seed_references_and_missing_reply_to_fallback() {
        let mut host = setup_fixture_profile("reply-refs-fallback");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, from_address, to_json, cc_json, date_iso, list_sort_ts, recipient_headers_json)
             VALUES
               ('src-with-refs', 'acct-1', 'INBOX', 10, 1, 'thr-1', '<cur@example.test>', '<parent@example.test>', 'Re: Hello', 'Sender <sender@example.test>', 'sender@example.test', '[\"owner@example.test\"]', '[]', '2026-12-09T01:00:00Z', 1000, '{\"references\":[\"<root@example.test>\",\"<cur@example.test>\",\"<bad\\r\\n@evil.test>\"]}'),
               ('src-inreplyto', 'acct-1', 'INBOX', 11, 1, 'thr-2', '<cur2@example.test>', '<parent2@example.test>', 'Re: Fallback', '', 'fallback-only@example.test', '[\"owner@example.test\"]', '[]', '2026-12-09T02:00:00Z', 1100, '{}'),
               ('src-null-rh', 'acct-1', 'INBOX', 12, 1, 'thr-3', '<cur3@example.test>', NULL, 'Null RH', 'Peer <peer@example.test>', 'peer@example.test', '[\"owner@example.test\"]', '[]', '2026-12-09T03:00:00Z', 1200, NULL);",
        )
        .unwrap();

        let with_refs = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "src-with-refs", "kind": "reply" }),
        )
        .unwrap();
        assert_eq!(with_refs["value"]["success"], true, "{with_refs}");
        assert_eq!(with_refs["value"]["data"]["replyTo"], json!([]));
        assert_eq!(
            with_refs["value"]["data"]["seed"]["to"],
            "Sender <sender@example.test>"
        );
        assert_eq!(
            with_refs["value"]["data"]["seed"]["references"],
            json!(["<root@example.test>", "<cur@example.test>"])
        );

        let fallback = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "src-inreplyto", "kind": "all" }),
        )
        .unwrap();
        assert_eq!(fallback["value"]["success"], true, "{fallback}");
        assert_eq!(fallback["value"]["data"]["replyTo"], json!([]));
        assert_eq!(
            fallback["value"]["data"]["seed"]["to"],
            "fallback-only@example.test"
        );
        assert_eq!(
            fallback["value"]["data"]["seed"]["references"],
            json!(["<parent2@example.test>", "<cur2@example.test>"])
        );

        let fwd = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "src-with-refs", "kind": "forward" }),
        )
        .unwrap();
        assert_eq!(fwd["value"]["success"], true, "{fwd}");
        assert!(fwd["value"]["data"]["seed"].get("references").is_none());

        let null_rh = dispatch(
            &mut host,
            "mail:getComposeContext",
            &json!({ "accountId": "acct-1", "sourceMessageId": "src-null-rh", "kind": "reply" }),
        )
        .unwrap();
        assert_eq!(null_rh["value"]["success"], false);
        assert_eq!(null_rh["value"]["error"]["code"], "read");
    }

    #[test]
    fn local_blob_attachments_enforce_account_and_draft_ownership() {
        let mut host = setup_fixture_profile("blob-ownership");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
             VALUES ('acct-2', 'other@example.test', 'other@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 2000, 'Other', '{\"email\":\"other@example.test\",\"identities\":[{\"email\":\"other@example.test\",\"name\":\"Other\",\"verified\":true}]}');
             INSERT INTO folders (account_id, path, name, well_known)
             VALUES ('acct-1', 'Archive', 'Archive', 'archive'), ('acct-2', 'INBOX', 'Inbox', 'inbox'), ('acct-2', 'Drafts', 'Drafts', 'drafts');
             INSERT INTO blobs (id, filename, mime, data) VALUES
               ('blob-upload', 'upload.txt', 'text/plain', X'75706c6f6164'),
               ('legacy-upload', 'legacy.txt', 'text/plain', X'6c6567616379'),
               ('blob-inbox-1', 'inbox.pdf', 'application/pdf', X'696e626f78'),
               ('blob-arch-1', 'arch.txt', 'text/plain', X'61726368'),
               ('blob-acct2-inbox', 'secret2.txt', 'text/plain', X'73656332'),
               ('blob-acct2-draft', 'draft2.txt', 'text/plain', X'647261667432'),
               ('blob-acct2-sched', 'sched2.txt', 'text/plain', X'73636832');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, is_draft, attachments_json, body_complete)
             VALUES
               ('m-inbox-1', 'acct-1', 'INBOX', 1, 1, 't1', 'In', '2026-12-09T00:00:00Z', 100, 0, '[{\"id\":\"p1\",\"filename\":\"inbox.pdf\",\"mimeType\":\"application/pdf\",\"size\":5,\"storageUrl\":\"local:blob-inbox-1\"}]', 1),
               ('m-arch-1', 'acct-1', 'Archive', 2, 1, 't2', 'Arch', '2026-12-09T00:00:00Z', 101, 0, '[{\"id\":\"p2\",\"filename\":\"arch.txt\",\"mimeType\":\"text/plain\",\"size\":4,\"storageUrl\":\"local:blob-arch-1\"}]', 1),
               ('m-acct2-in', 'acct-2', 'INBOX', 1, 1, 't3', 'In2', '2026-12-09T00:00:00Z', 102, 0, '[{\"id\":\"p3\",\"filename\":\"secret2.txt\",\"mimeType\":\"text/plain\",\"size\":4,\"storageUrl\":\"local:blob-acct2-inbox\"}]', 1),
               ('m-acct2-dr', 'acct-2', 'Drafts', 0, 0, 't4', 'Dr2', '2026-12-09T00:00:00Z', 103, 1, '[{\"id\":\"p4\",\"filename\":\"draft2.txt\",\"mimeType\":\"text/plain\",\"size\":6,\"storageUrl\":\"local:blob-acct2-draft\"}]', 1);
             INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
             VALUES ('sched-acct2', 'acct-2', '{\"fromAddress\":\"other@example.test\",\"to\":[\"x@example.test\"],\"subject\":\"S2\",\"body\":\"<p>B</p>\",\"attachments\":[{\"id\":\"p5\",\"filename\":\"sched2.txt\",\"mimeType\":\"text/plain\",\"size\":4,\"storageUrl\":\"local:blob-acct2-sched\"}]}', 9999999999999, 'pending', 1000);",
        )
        .unwrap();

        let future = crate::storage::now_ms() + 180_000;
        for bad_blob in [
            "blob-inbox-1",
            "blob-arch-1",
            "blob-acct2-inbox",
            "blob-acct2-draft",
            "blob-acct2-sched",
        ] {
            let att = json!([{
                "id": bad_blob,
                "filename": "hijack.txt",
                "mimeType": "text/plain",
                "size": 4,
                "storageUrl": format!("local:{bad_blob}")
            }]);
            let bad_draft = dispatch(
                &mut host,
                "mail:upsertDraft",
                &json!({
                    "accountId": "acct-1",
                    "fromAddress": "owner@example.test",
                    "to": ["alice@example.test"],
                    "subject": "Hijack",
                    "body": "<p>Body</p>",
                    "attachments": att
                }),
            )
            .unwrap();
            assert_eq!(bad_draft["value"]["success"], false, "{bad_blob} draft");
            assert_eq!(bad_draft["value"]["error"]["code"], "invalid", "{bad_blob}");

            let bad_sched = dispatch(
                &mut host,
                "mail:scheduleSend",
                &json!({
                    "accountId": "acct-1",
                    "fromAddress": "owner@example.test",
                    "to": ["alice@example.test"],
                    "subject": "Hijack Sched",
                    "body": "<p>Body</p>",
                    "sendAt": future,
                    "attachments": att
                }),
            )
            .unwrap();
            assert_eq!(bad_sched["value"]["success"], false, "{bad_blob} sched");
            assert_eq!(bad_sched["value"]["error"]["code"], "invalid", "{bad_blob}");
        }

        // An uploaded attachment remains usable when reopening and saving its draft.
        let up_att = json!([
            {
                "id": "blob-upload",
                "filename": "upload.txt",
                "mimeType": "text/plain",
                "size": 6,
                "storageUrl": "local:blob-upload"
            },
            {
                "id": "legacy-upload",
                "filename": "legacy.txt",
                "mimeType": "text/plain",
                "size": 6
            }
        ]);
        let ok_draft = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Legit",
                "body": "<p>Body</p>",
                "attachments": up_att
            }),
        )
        .unwrap();
        assert_eq!(ok_draft["value"]["success"], true, "{ok_draft}");
        let draft_id = ok_draft["value"]["data"]["draftId"]
            .as_str()
            .unwrap()
            .to_owned();
        let draft_rev = ok_draft["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();

        let prepared = dispatch(
            &mut host,
            "mail:prepareDraft",
            &json!({ "emailId": draft_id, "draftRevision": draft_rev }),
        )
        .unwrap();
        assert_eq!(prepared["value"]["success"], true, "{prepared}");
        let attachments = &prepared["value"]["data"]["email"]["attachments"];
        assert_eq!(attachments[0]["storageUrl"], "local:blob-upload");
        let hydrated_id = attachments[1]["id"].as_str().unwrap();
        assert_ne!(hydrated_id, "legacy-upload");
        assert_eq!(attachments[1]["storageUrl"], format!("local:{hydrated_id}"));
        let staged_bytes: Vec<u8> = conn
            .query_row(
                "SELECT data FROM blobs WHERE id = ?1",
                [hydrated_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(staged_bytes, b"legacy");

        let resave = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "emailId": draft_id,
                "draftRevision": draft_rev,
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Legit v2",
                "body": "<p>Body 2</p>",
                "attachments": up_att
            }),
        )
        .unwrap();
        assert_eq!(resave["value"]["success"], true, "{resave}");

        // Forward of an INBOX message with local blob mints a fresh blob that works in upsertDraft/scheduleSend.
        let fwd = dispatch(
            &mut host,
            "mail:prepareForward",
            &json!({ "accountId": "acct-1", "emailId": "m-inbox-1", "attachmentIds": ["p1"] }),
        )
        .unwrap();
        assert_eq!(fwd["value"]["success"], true, "{fwd}");
        let fwd_atts = fwd["value"]["data"]["attachments"].clone();
        assert_ne!(fwd_atts[0]["storageUrl"], "local:blob-inbox-1");
        let fwd_sched = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Fwd",
                "body": "<p>Fwd</p>",
                "sendAt": future,
                "attachments": fwd_atts
            }),
        )
        .unwrap();
        assert_eq!(fwd_sched["value"]["success"], true, "{fwd_sched}");
    }

    #[test]
    fn restore_scheduled_enforces_identity_headers_attachments_and_status_whitelist() {
        let mut host = setup_fixture_profile("restore-sched-sec");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name)
             VALUES ('acct-2', 'other@example.test', 'other@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 2000, 'Other');
             INSERT INTO blobs (id, filename, mime, data) VALUES
               ('blob-ok', 'ok.txt', 'text/plain', X'6f6b'),
               ('blob-other-msg', 'secret.txt', 'text/plain', X'736563');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, is_draft, attachments_json, body_complete)
             VALUES ('m-other', 'acct-2', 'INBOX', 1, 1, 't1', 'Other', '2026-12-09T00:00:00Z', 100, 0, '[{\"id\":\"p1\",\"filename\":\"secret.txt\",\"mimeType\":\"text/plain\",\"size\":3,\"storageUrl\":\"local:blob-other-msg\"}]', 1);",
        )
        .unwrap();

        let future = crate::storage::now_ms() + 180_000;
        let base_payload = json!({
            "fromAddress": "owner@example.test",
            "fromDisplayName": "Owner Name",
            "to": ["alice@example.test"],
            "cc": [],
            "bcc": [],
            "subject": "Safe",
            "body": "<p>Hi</p>"
        });

        let make_snap = |id: &str, status: Value, payload: Value| {
            json!({
                "snapshot": {
                    "id": id,
                    "accountId": "acct-1",
                    "payloadJson": serde_json::to_string(&payload).unwrap(),
                    "sendAt": future,
                    "status": status,
                    "createdAt": 1000
                }
            })
        };

        // Unknown / empty / non-string status must be rejected, never fallback to "pending".
        for (idx, bad_status) in [json!("bogus"), json!(""), json!(null), json!(42)]
            .into_iter()
            .enumerate()
        {
            let res = dispatch(
                &mut host,
                "mail:restoreScheduled",
                &make_snap(
                    &format!("sched-bad-st-{idx}"),
                    bad_status,
                    base_payload.clone(),
                ),
            )
            .unwrap();
            assert_eq!(res["value"]["success"], false);
            assert_eq!(res["value"]["error"]["code"], "invalid");
        }

        // Spoofed fromAddress, CRLF displayName, CRLF recipient, invalid recipient, CRLF subject, CRLF inReplyTo.
        let mut p_spoof = base_payload.clone();
        p_spoof["fromAddress"] = json!("spoof@evil.invalid");
        let r_spoof = dispatch(
            &mut host,
            "mail:restoreScheduled",
            &make_snap("sched-spoof", json!("pending"), p_spoof),
        )
        .unwrap();
        assert_eq!(r_spoof["value"]["error"]["code"], "invalid_from");

        let mut p_name = base_payload.clone();
        p_name["fromDisplayName"] = json!("Boss\r\nBcc: evil@evil.invalid");
        let r_name = dispatch(
            &mut host,
            "mail:restoreScheduled",
            &make_snap("sched-name", json!("pending"), p_name),
        )
        .unwrap();
        assert_eq!(r_name["value"]["error"]["code"], "invalid_from");

        for (tag, mut payload) in [
            ("crlf-rcpt", {
                let mut p = base_payload.clone();
                p["to"] = json!(["Bad\r\nUser <alice@example.test>"]);
                p
            }),
            ("bad-rcpt", {
                let mut p = base_payload.clone();
                p["cc"] = json!(["not-an-email"]);
                p
            }),
            ("ctrl-subject", {
                let mut p = base_payload.clone();
                p["subject"] = json!("Hi\r\nX-Injected: 1");
                p
            }),
            ("ctrl-irt", {
                let mut p = base_payload.clone();
                p["inReplyTo"] = json!("<id@ex>\r\nBcc: x@y.test");
                p
            }),
            ("too-many-atts", {
                let mut p = base_payload.clone();
                p["attachments"] = Value::Array(
                    (0..26)
                        .map(|i| json!({ "id": format!("a{i}"), "filename": "ok.txt", "mimeType": "text/plain", "size": 2, "storageUrl": "local:blob-ok" }))
                        .collect(),
                );
                p
            }),
            ("cross-acct-blob", {
                let mut p = base_payload.clone();
                p["attachments"] = json!([{ "id": "p1", "filename": "secret.txt", "mimeType": "text/plain", "size": 3, "storageUrl": "local:blob-other-msg" }]);
                p
            }),
        ] {
            let res = dispatch(
                &mut host,
                "mail:restoreScheduled",
                &make_snap(&format!("sched-{tag}"), json!("pending"), payload.take()),
            )
            .unwrap();
            assert_eq!(res["value"]["success"], false, "{tag}: {res}");
            assert_eq!(res["value"]["error"]["code"], "invalid", "{tag}");
        }

        // >25 MiB blob total is rejected with attachment_limit.
        conn.execute(
            "INSERT INTO blobs (id, filename, mime, data) VALUES ('blob-big', 'big.bin', 'application/octet-stream', zeroblob(13107201))",
            [],
        )
        .unwrap();
        let mut p_big = base_payload.clone();
        p_big["attachments"] = json!([
            { "id": "b1", "filename": "big1.bin", "mimeType": "application/octet-stream", "size": 1, "storageUrl": "local:blob-big" },
            { "id": "b2", "filename": "big2.bin", "mimeType": "application/octet-stream", "size": 1, "storageUrl": "local:blob-big" }
        ]);
        let r_big = dispatch(
            &mut host,
            "mail:restoreScheduled",
            &make_snap("sched-big", json!("pending"), p_big),
        )
        .unwrap();
        assert_eq!(r_big["value"]["success"], false);
        assert_eq!(r_big["value"]["error"]["code"], "attachment_limit");

        // Valid snapshot with legitimate uploaded blob restores cleanly.
        let mut p_ok = base_payload;
        p_ok["attachments"] = json!([{ "id": "blob-ok", "filename": "ok.txt", "mimeType": "text/plain", "size": 1, "storageUrl": "local:blob-ok" }]);
        let r_ok = dispatch(
            &mut host,
            "mail:restoreScheduled",
            &make_snap("sched-good", json!("pending"), p_ok),
        )
        .unwrap();
        assert_eq!(r_ok["value"]["success"], true, "{r_ok}");
        assert_eq!(r_ok["value"]["data"]["status"], "pending");
    }

    #[test]
    fn r10_prepare_forward_and_draft_read_cached_attachment_bytes() {
        let mut host = setup_fixture_profile("r10-att-bytes");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS attachment_bytes (
                account_id TEXT NOT NULL,
                email_id TEXT NOT NULL,
                attachment_id TEXT NOT NULL,
                filename TEXT,
                mime TEXT,
                data BLOB NOT NULL,
                PRIMARY KEY (account_id, email_id, attachment_id)
            );",
        )
        .unwrap();

        let fwd_bytes = b"remote-forward-pdf-bytes";
        let draft_bytes = b"remote-draft-xlsx-bytes";
        let other_bytes = b"other-account-secret-bytes";

        // Add another non-draft message with attachment id "1" so naive `blobs` ownership would fail.
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, is_draft, has_attachments, attachments_json, body_complete)
             VALUES ('m-inbox-collide', 'acct-1', 'INBOX', 10, 1, 't-col', 'Collision', 'a@example.test', '2026-12-14T01:00:00Z', 100, 0, 1, '[{\"id\":\"1\",\"filename\":\"col.txt\",\"mimeType\":\"text/plain\",\"size\":3}]', 1)",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, is_draft, has_attachments, attachments_json, body_complete)
             VALUES ('m-remote-fwd', 'acct-1', 'INBOX', 11, 1, 't-fwd', 'Remote Fwd', 'sender@example.test', 'sender@example.test', '[\"owner@example.test\"]', '2026-12-14T02:00:00Z', 200, 0, 1, ?1, 1)",
            [json!([{ "id": "1", "partId": "1", "filename": "report.pdf", "mimeType": "application/pdf", "size": fwd_bytes.len() }]).to_string()],
        )
        .unwrap();

        let draft_atts = json!([{ "id": "1", "partId": "1", "filename": "sheet.xlsx", "mimeType": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "size": draft_bytes.len() }]).to_string();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, is_draft, has_attachments, attachments_json, body_complete)
             VALUES ('m-remote-draft', 'acct-1', 'Drafts', 12, 1, 't-dft', '<dft@example.test>', 'Remote Draft', 'owner@example.test', 'owner@example.test', '[\"to@example.test\"]', '2026-12-14T03:00:00Z', 300, 1, 1, ?1, 1)",
            [&draft_atts],
        )
        .unwrap();

        // Cross-account cached attachment row must never satisfy acct-1's lookup.
        conn.execute(
            "INSERT INTO attachment_bytes (account_id, email_id, attachment_id, filename, mime, data)
             VALUES ('acct-other', 'm-remote-fwd', '1', 'secret.txt', 'text/plain', ?1)",
            [other_bytes.as_slice()],
        )
        .unwrap();

        let missing_fwd = dispatch(
            &mut host,
            "mail:prepareForward",
            &json!({ "accountId": "acct-1", "emailId": "m-remote-fwd", "attachmentIds": ["1"] }),
        )
        .unwrap();
        assert_eq!(missing_fwd["value"]["success"], false);
        assert_eq!(missing_fwd["value"]["error"]["code"], "forward_prepare");

        let draft_row = crate::storage::get_message(&conn, "m-remote-draft").unwrap();
        let draft_rev = crate::storage::draft_revision(&draft_row);
        let missing_draft = dispatch(
            &mut host,
            "mail:prepareDraft",
            &json!({ "emailId": "m-remote-draft", "draftRevision": draft_rev }),
        )
        .unwrap();
        assert_eq!(missing_draft["value"]["success"], false);
        assert_eq!(missing_draft["value"]["error"]["code"], "draft_prepare");

        // Now populate attachment_bytes for both remote messages and verify hydration into local blobs.
        conn.execute(
            "INSERT INTO attachment_bytes (account_id, email_id, attachment_id, filename, mime, data)
             VALUES ('acct-1', 'm-remote-fwd', '1', 'report.pdf', 'application/pdf', ?1),
                    ('acct-1', 'm-remote-draft', '1', 'sheet.xlsx', 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet', ?2)",
            params![fwd_bytes.as_slice(), draft_bytes.as_slice()],
        )
        .unwrap();

        let ok_fwd = dispatch(
            &mut host,
            "mail:prepareForward",
            &json!({ "accountId": "acct-1", "emailId": "m-remote-fwd", "attachmentIds": ["1"] }),
        )
        .unwrap();
        assert_eq!(ok_fwd["value"]["success"], true, "{ok_fwd}");
        let fwd_att = &ok_fwd["value"]["data"]["attachments"][0];
        let fwd_blob_id = fwd_att["id"].as_str().unwrap();
        assert_eq!(fwd_att["storageUrl"], format!("local:{fwd_blob_id}"));
        assert_eq!(fwd_att["size"], fwd_bytes.len());
        let stored_fwd: Vec<u8> = conn
            .query_row("SELECT data FROM blobs WHERE id = ?1", [fwd_blob_id], |r| r.get(0))
            .unwrap();
        assert_eq!(stored_fwd, fwd_bytes);

        let ok_draft = dispatch(
            &mut host,
            "mail:prepareDraft",
            &json!({ "emailId": "m-remote-draft", "draftRevision": draft_rev }),
        )
        .unwrap();
        assert_eq!(ok_draft["value"]["success"], true, "{ok_draft}");
        let dft_att = &ok_draft["value"]["data"]["email"]["attachments"][0];
        let dft_blob_id = dft_att["id"].as_str().unwrap();
        assert_eq!(dft_att["storageUrl"], format!("local:{dft_blob_id}"));
        assert_eq!(dft_att["size"], draft_bytes.len());
        let stored_dft: Vec<u8> = conn
            .query_row("SELECT data FROM blobs WHERE id = ?1", [dft_blob_id], |r| r.get(0))
            .unwrap();
        assert_eq!(stored_dft, draft_bytes);
    }

    #[test]
    fn r10_failed_outbox_review_count_and_cancel_recover_reuses_source_draft() {
        let mut host = setup_fixture_profile("r10-outbox-dedup");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();

        // 1. Save an ordinary draft D1, then queue an Outbox send referencing D1.
        let saved = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Initial Draft",
                "body": "<p>V1</p>"
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true, "{saved}");
        let draft_id = saved["value"]["data"]["draftId"].as_str().unwrap().to_owned();
        let draft_rev = saved["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();

        let now = crate::storage::now_ms();
        let queued = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Edited Before Send",
                "body": "<p>V2</p>",
                "draftId": draft_id,
                "emailId": draft_id,
                "draftRevision": draft_rev,
                "outbox": true,
                "sendAt": now + 10_000
            }),
        )
        .unwrap();
        assert_eq!(queued["value"]["success"], true, "{queued}");
        let sched_id = queued["value"]["data"]["id"].as_str().unwrap().to_owned();

        // 2. Simulate failed Outbox settlement: listScheduled must keep outboxTotal=0, count reviewCount=1, and show the row.
        conn.execute(
            "UPDATE scheduled_sends SET status = 'failed', error = 'Connect to the internet to send email.' WHERE id = ?1",
            [&sched_id],
        )
        .unwrap();
        let summary = dispatch(
            &mut host,
            "mail:listScheduled",
            &json!({ "summary": true, "outbox": false, "includeRows": true }),
        )
        .unwrap();
        assert_eq!(summary["value"]["success"], true, "{summary}");
        assert_eq!(summary["value"]["data"]["outboxTotal"], 0);
        assert_eq!(summary["value"]["data"]["reviewCount"], 1);
        let rows = summary["value"]["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], sched_id);
        assert_eq!(rows[0]["status"], "failed");
        assert_eq!(rows[0]["outbox"], true);

        // 3. cancelScheduled { recoverDraft: true } must reuse D1 in place with zero duplicate drafts.
        let recovered = dispatch(
            &mut host,
            "mail:cancelScheduled",
            &json!({ "id": sched_id, "recoverDraft": true }),
        )
        .unwrap();
        assert_eq!(recovered["value"]["success"], true, "{recovered}");
        assert_eq!(recovered["value"]["data"]["emailId"], draft_id);
        let draft_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'acct-1' AND is_draft = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(draft_count, 1, "recovering scheduled send must not duplicate D1");
        let recovered_row = crate::storage::get_message(&conn, &draft_id).unwrap();
        assert_eq!(recovered_row.subject, "Edited Before Send");
        assert_eq!(recovered_row.html_body.as_deref(), Some("<p>V2</p>"));

        // 4. If D1 was modified independently after scheduling (stale draftRevision), editScheduled must not clobber newer D1.
        let new_rev = crate::storage::draft_revision(&recovered_row);
        let queued2 = dispatch(
            &mut host,
            "mail:scheduleSend",
            &json!({
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Queued Copy",
                "body": "<p>Queued</p>",
                "draftId": draft_id,
                "emailId": draft_id,
                "draftRevision": new_rev,
                "sendAt": now + 120_000
            }),
        )
        .unwrap();
        let sched_id_2 = queued2["value"]["data"]["id"].as_str().unwrap().to_owned();
        let newer_save = dispatch(
            &mut host,
            "mail:upsertDraft",
            &json!({
                "accountId": "acct-1",
                "emailId": draft_id,
                "draftRevision": new_rev,
                "fromAddress": "owner@example.test",
                "to": ["alice@example.test"],
                "subject": "Newer Concurrent Draft",
                "body": "<p>Keep me</p>"
            }),
        )
        .unwrap();
        assert_eq!(newer_save["value"]["success"], true, "{newer_save}");

        let recovered2 = dispatch(
            &mut host,
            "mail:editScheduled",
            &json!({ "id": sched_id_2 }),
        )
        .unwrap();
        assert_eq!(recovered2["value"]["success"], true, "{recovered2}");
        assert!(host.events.iter().any(|(ch, pl)| {
            ch == "mail:accountsUpdated"
                && pl["accountId"] == "acct-1"
                && pl["scheduledUpdated"] == true
        }));
        let rec2_id = recovered2["value"]["data"]["emailId"].as_str().unwrap();
        assert_ne!(rec2_id, draft_id);
        let kept_d1 = crate::storage::get_message(&conn, &draft_id).unwrap();
        assert_eq!(kept_d1.subject, "Newer Concurrent Draft");
        let draft_count_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'acct-1' AND is_draft = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(draft_count_after, 2);
    }

    #[test]
    fn w4b_live_mail_db_engine_end_to_end_write_read_and_shutdown() {
        use morrow_ipc_dispatcher::runtime_seam::StorageHandle;
        use morrow_storage_core::{MailDbConfig, MailDbEngine};
        use std::sync::Arc;

        struct LiveEngineHost {
            base: TestHost,
            storage: StorageHandle,
        }

        impl SpokeHost for LiveEngineHost {
            fn profile_dir(&self) -> Option<&Path> {
                self.base.profile_dir()
            }
            fn window(&self) -> Window {
                self.base.window()
            }
            fn reader_seed(&self) -> Option<&Value> {
                self.base.reader_seed()
            }
            fn emit_event(&mut self, channel: &str, payload: Value) {
                self.base.emit_event(channel, payload);
            }
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                self.base.read_secret(account)
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.base.write_secret(account, secret_json)
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                self.base.delete_secret(account)
            }
            fn diagnostics_note(&mut self, stage: &str, message: &str) {
                self.base.diagnostics_note(stage, message);
            }
            fn storage_handle(&self) -> Option<StorageHandle> {
                Some(self.storage.clone())
            }
        }

        let base = setup_fixture_profile("w4b-live-engine");
        let engine = Arc::new(
            MailDbEngine::open(MailDbConfig::new(&base.dir, "mail.sqlite"))
                .expect("MailDbEngine should open"),
        );
        let mut host = LiveEngineHost {
            base,
            storage: Arc::clone(&engine).into_storage_handle(),
        };

        let saved = dispatch(
            &mut host,
            "mail:saveTemplate",
            &json!({
                "accountId": "acct-1",
                "name": "Engine Greeting",
                "subject": "Hello",
                "htmlBody": "<p>Hi via MailDbEngine</p>"
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true, "{saved}");

        let listed = dispatch(
            &mut host,
            "mail:listTemplates",
            &json!({ "accountId": "acct-1" }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true, "{listed}");
        let items = listed["value"]["data"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "Engine Greeting");

        engine.shutdown().expect("MailDbEngine shutdown");
        let stats = engine.stats();
        assert!(stats.is_shut_down);
        assert!(
            stats.writer.foreground_completed >= 1,
            "expected foreground write via MailDbEngine, got {:?}",
            stats.writer
        );

        let after_shutdown = dispatch(
            &mut host,
            "mail:listTemplates",
            &json!({ "accountId": "acct-1" }),
        )
        .unwrap();
        assert_eq!(after_shutdown["value"]["success"], false);
        assert_eq!(
            after_shutdown["value"]["error"]["code"], "mail_shutdown",
            "{after_shutdown}"
        );
    }
}
