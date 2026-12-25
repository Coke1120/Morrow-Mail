use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use morrow_storage_core::MailDbEngine;
use serde_json::Value;

use crate::actions::{handle_action_with_engine, StateError};

/// Handles all 14 mailbox state IPC channels with window isolation and fail-closed admission.
/// Returns `None` when the channel belongs elsewhere or comes from a non-mail window.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if !matches!(
        channel,
        "mail:markRead"
            | "mail:markReadBatch"
            | "mail:toggleStar"
            | "mail:toggleStarBatch"
            | "mail:archive"
            | "mail:archiveBatch"
            | "mail:threadArchive"
            | "mail:delete"
            | "mail:deleteBatch"
            | "mail:threadTrash"
            | "mail:moveToFolder"
            | "mail:undoRemoval"
            | "mail:snoozeThread"
            | "mail:unsnoozeThread"
    ) {
        return None;
    }

    match host.window() {
        Window::Main => {}
        Window::Reader => {
            if let Err(StateError { code, message }) = check_reader_scope(host, channel, payload) {
                return Some(wrap_live_result(Err(error_envelope(code, &message))));
            }
        }
        Window::Compose | Window::Translate | Window::AiSetup | Window::ReceiptPdf => {
            return None;
        }
    }

    let Some(profile_dir) = host.profile_dir().map(|p| p.to_path_buf()) else {
        return Some(wrap_live_result(Err(error_envelope(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ))));
    };
    let engine = host
        .storage_handle()
        .and_then(|handle| MailDbEngine::from_storage_handle(&handle));
    let cancel = host.request_cancel_token();
    let mut emitted = Vec::<(String, Value)>::new();
    let result = handle_action_with_engine(&profile_dir, engine, cancel, channel, payload, &mut |ch, pl| {
        emitted.push((ch.to_string(), pl));
    });
    for (ev_ch, ev_pl) in emitted {
        host.emit_event(&ev_ch, ev_pl);
    }
    Some(wrap_live_result(result.map_err(
        |StateError { code, message }| error_envelope(code, &message),
    )))
}

fn reader_scope_error() -> StateError {
    StateError::new("invalid", "Action does not belong to this reader.")
}

fn check_reader_scope(
    host: &dyn SpokeHost,
    channel: &str,
    payload: &Value,
) -> Result<(), StateError> {
    if !matches!(
        channel,
        "mail:markRead"
            | "mail:markReadBatch"
            | "mail:toggleStar"
            | "mail:archive"
            | "mail:delete"
            | "mail:moveToFolder"
            | "mail:snoozeThread"
            | "mail:unsnoozeThread"
    ) {
        return Err(StateError::new("invalid", "Unsupported window."));
    }
    let Some(seed) = host.reader_seed() else {
        return Err(StateError::new("invalid", "Reader window is not bound."));
    };
    let seed_account = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let seed_message = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
    if seed_account.is_empty() || seed_message.is_empty() {
        return Err(StateError::new("invalid", "Reader window is not bound."));
    }
    if matches!(channel, "mail:snoozeThread" | "mail:unsnoozeThread") {
        if payload.get("accountId").and_then(Value::as_str) != Some(seed_account) {
            return Err(reader_scope_error());
        }
        return Ok(());
    }
    if let Some(req_acc) = payload.get("accountId").filter(|v| !v.is_null()) {
        if req_acc.as_str() != Some(seed_account) {
            return Err(reader_scope_error());
        }
    }

    let mut saw_id = false;
    if let Some(items_val) = payload.get("items").filter(|v| !v.is_null()) {
        let items = items_val.as_array().ok_or_else(reader_scope_error)?;
        if items.len() != 1 {
            return Err(reader_scope_error());
        }
        let item = &items[0];
        if let Some(item_acc) = item.get("accountId").filter(|v| !v.is_null()) {
            if item_acc.as_str() != Some(seed_account) {
                return Err(reader_scope_error());
            }
        }
        let item_email_id = item.get("emailId").filter(|v| !v.is_null());
        let item_id = item.get("id").filter(|v| !v.is_null());
        if (item_email_id.is_none() && item_id.is_none())
            || item_email_id.is_some_and(|v| v.as_str() != Some(seed_message))
            || item_id.is_some_and(|v| v.as_str() != Some(seed_message))
        {
            return Err(reader_scope_error());
        }
        saw_id = true;
    }
    if let Some(ids_val) = payload.get("emailIds").filter(|v| !v.is_null()) {
        let ids = ids_val.as_array().ok_or_else(reader_scope_error)?;
        if ids.len() != 1 || ids[0].as_str() != Some(seed_message) {
            return Err(reader_scope_error());
        }
        saw_id = true;
    }
    if let Some(single_val) = payload.get("emailId").filter(|v| !v.is_null()) {
        if single_val.as_str() != Some(seed_message) {
            return Err(reader_scope_error());
        }
        saw_id = true;
    }
    if let Some(msg_val) = payload.get("messageId").filter(|v| !v.is_null()) {
        if msg_val.as_str() != Some(seed_message) {
            return Err(reader_scope_error());
        }
        saw_id = true;
    }
    if !saw_id {
        return Err(reader_scope_error());
    }
    if channel != "mail:markReadBatch"
        && payload.get("emailId").and_then(Value::as_str) != Some(seed_message)
    {
        return Err(reader_scope_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::Window;
    use rusqlite::Connection;
    use serde_json::json;
    use std::{
        fs,
        path::{Path, PathBuf},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    struct TestHost {
        dir: PathBuf,
        events: Vec<(String, Value)>,
    }

    impl TestHost {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("morrow-state-test-{name}-{unique}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                CREATE TABLE folders (account_id TEXT, path TEXT, well_known TEXT DEFAULT '');
                CREATE TABLE messages (
                    id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                    uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                    gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER
                );
                INSERT INTO accounts (id, mail_transport) VALUES ('a1', 'imap');
                INSERT INTO folders (account_id, path, well_known)
                    VALUES ('a1', 'INBOX', 'inbox'),
                           ('a1', 'Archive', 'archive'),
                           ('a1', 'Trash', 'deleteditems');
                INSERT INTO messages VALUES
                    ('m_uid0', 'a1', 'INBOX', 0, 0, 't1', '<m0@x>', '', 1, 0, 0),
                    ('m_uid5', 'a1', 'INBOX', 5, 1, 't2', '<m5@x>', '', 1, 0, 0),
                    ('m_trash', 'a1', 'Trash', 0, 0, 't3', '<m3@x>', '', 0, 0, 0);",
            )
            .unwrap();
            Self {
                dir,
                events: Vec::new(),
            }
        }
    }

    impl Drop for TestHost {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    impl SpokeHost for TestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn window(&self) -> Window {
            Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, channel: &str, payload: Value) {
            self.events.push((channel.to_string(), payload));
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
    fn unread_deferred_removal_restore_generation_and_undo_removal_race() {
        let mut host = TestHost::new("unread-undo-race");

        // 1. Mark unread uid=5 message as read -> accepted generation=1, readUndoable=true.
        let r1 = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_uid5", "isRead": true }),
        )
        .unwrap();
        let gen1 = r1["value"]["data"]["pending"][0]["generation"]
            .as_i64()
            .unwrap();
        assert_eq!(r1["value"]["data"]["pending"][0]["readUndoable"], true);

        // Stale generation restore is ignored; exact generation restores unread=1 & closes cleanly!
        let stale = dispatch(
            &mut host,
            "mail:markReadBatch",
            &json!({ "restoreRead": true, "items": [{ "emailId": "m_uid5", "accountId": "a1", "generation": gen1 + 99 }] }),
        )
        .unwrap();
        assert!(stale["value"]["data"]["outcomes"]
            .as_array()
            .unwrap()
            .is_empty());

        let restored = dispatch(
            &mut host,
            "mail:markReadBatch",
            &json!({ "restoreRead": true, "items": [{ "emailId": "m_uid5", "accountId": "a1", "generation": gen1 }] }),
        )
        .unwrap();
        assert_eq!(
            restored["value"]["data"]["outcomes"][0]["status"],
            "completed"
        );

        // 2. Race: archive m_uid0 -> produces opId, then move m_uid0 elsewhere -> undoRemoval MUST fail safely!
        let arch = dispatch(&mut host, "mail:archive", &json!({ "emailId": "m_uid0" })).unwrap();
        let op_id = arch["value"]["data"]["opIds"][0]
            .as_str()
            .unwrap()
            .to_string();

        let mv = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "emailId": "m_uid0", "targetFolderId": "Trash" }),
        )
        .unwrap();
        assert_eq!(mv["value"]["success"], true);

        let raced_undo =
            dispatch(&mut host, "mail:undoRemoval", &json!({ "opIds": [op_id] })).unwrap();
        assert_eq!(
            raced_undo["value"]["data"]["outcomes"][0]["status"],
            "failed"
        );
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let folder: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'm_uid0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(folder, "Trash");
    }

    #[test]
    fn guards_block_virtual_folder_move_already_trash_and_out_of_bounds_snooze() {
        let mut host = TestHost::new("guards-snooze");

        // Virtual folder rejection
        let virt = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "emailId": "m_uid0", "targetFolderId": "__morrow_all__" }),
        )
        .unwrap();
        assert_eq!(virt["value"]["success"], false);
        assert_eq!(virt["value"]["error"]["code"], "move");

        // moveToTrashOnly guard blocks Trash message
        let trash_guard = dispatch(
            &mut host,
            "mail:delete",
            &json!({ "emailId": "m_trash", "moveToTrashOnly": true }),
        )
        .unwrap();
        assert_eq!(trash_guard["value"]["error"]["code"], "already-trash");

        // Snooze bounds: past rejected, >365d rejected, valid accepted & unsnooze cleans up
        let past = dispatch(
            &mut host,
            "mail:snoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1", "snoozedUntil": "2020-01-01T00:00:00Z" }),
        )
        .unwrap();
        assert_eq!(past["value"]["error"]["code"], "snoozed_until_in_past");

        let future_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .saturating_add(Duration::from_secs(3600))
            .as_millis() as i64;
        let valid_iso = crate::actions::format_iso8601_millis(future_ms);
        let too_far_iso = crate::actions::format_iso8601_millis(future_ms + 370 * 86_400_000);
        let far = dispatch(
            &mut host,
            "mail:snoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1", "snoozedUntil": too_far_iso }),
        )
        .unwrap();
        assert_eq!(far["value"]["error"]["code"], "snoozed_until_too_far");

        let ok_res = dispatch(
            &mut host,
            "mail:snoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1", "snoozedUntil": valid_iso }),
        )
        .unwrap();
        assert_eq!(ok_res["value"]["success"], true);
        let unsnooze = dispatch(
            &mut host,
            "mail:unsnoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1" }),
        )
        .unwrap();
        assert_eq!(unsnooze["value"]["success"], true);

        // Destructive/state channels fail closed on empty {} payload (smoke boundary contract)
        for empty_ch in [
            "mail:delete",
            "mail:archive",
            "mail:markRead",
            "mail:toggleStar",
            "mail:deleteBatch",
            "mail:undoRemoval",
            "mail:snoozeThread",
            "mail:unsnoozeThread",
        ] {
            let res = dispatch(&mut host, empty_ch, &json!({})).unwrap();
            assert_eq!(
                res["value"]["success"], false,
                "expected fail closed on {empty_ch} {{}}"
            );
        }

        // Window isolation: non-Main/Reader windows return None; Reader rejects cross-message/batch
        let mut ai_host = StubWindowHost {
            dir: host.dir.clone(),
            win: Window::AiSetup,
            seed: None,
        };
        assert!(dispatch(&mut ai_host, "mail:delete", &json!({ "emailId": "m_uid0" })).is_none());
        let mut reader_host = StubWindowHost {
            dir: host.dir.clone(),
            win: Window::Reader,
            seed: Some(json!({ "accountId": "a1", "messageId": "m_uid0" })),
        };
        let cross_del = dispatch(
            &mut reader_host,
            "mail:delete",
            &json!({ "emailId": "m_uid5" }),
        )
        .unwrap();
        assert_eq!(cross_del["value"]["success"], false);

        // Reader allows single-item [seed_message] markReadBatch and rejects multi/cross-message batches.
        let batch_ok = dispatch(
            &mut reader_host,
            "mail:markReadBatch",
            &json!({ "items": [{ "emailId": "m_uid0", "accountId": "a1" }], "isRead": true }),
        )
        .unwrap();
        assert_eq!(batch_ok["value"]["success"], true);

        let batch_multi = dispatch(
            &mut reader_host,
            "mail:markReadBatch",
            &json!({ "items": [{ "emailId": "m_uid0" }, { "emailId": "m_uid5" }], "isRead": true }),
        )
        .unwrap();
        assert_eq!(batch_multi["value"]["success"], false);
        assert_eq!(batch_multi["value"]["error"]["code"], "invalid");

        let batch_cross = dispatch(
            &mut reader_host,
            "mail:markReadBatch",
            &json!({ "items": [{ "emailId": "m_uid5" }], "isRead": true }),
        )
        .unwrap();
        assert_eq!(batch_cross["value"]["success"], false);
        assert_eq!(batch_cross["value"]["error"]["code"], "invalid");

        // Reader allows seed_account-scoped snoozeThread / unsnoozeThread and rejects cross-account calls.
        let cross_snooze = dispatch(
            &mut reader_host,
            "mail:snoozeThread",
            &json!({ "accountId": "a_other", "threadId": "t1", "snoozedUntil": valid_iso }),
        )
        .unwrap();
        assert_eq!(cross_snooze["value"]["success"], false);
        assert_eq!(cross_snooze["value"]["error"]["code"], "invalid");

        let cross_unsnooze = dispatch(
            &mut reader_host,
            "mail:unsnoozeThread",
            &json!({ "accountId": "a_other", "threadId": "t1" }),
        )
        .unwrap();
        assert_eq!(cross_unsnooze["value"]["success"], false);
        assert_eq!(cross_unsnooze["value"]["error"]["code"], "invalid");

        let reader_snooze = dispatch(
            &mut reader_host,
            "mail:snoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1", "snoozedUntil": valid_iso }),
        )
        .unwrap();
        assert_eq!(reader_snooze["value"]["success"], true);

        let reader_unsnooze = dispatch(
            &mut reader_host,
            "mail:unsnoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1" }),
        )
        .unwrap();
        assert_eq!(reader_unsnooze["value"]["success"], true);

        // SQLite hardening: symlinked sidecar must fail closed.
        #[cfg(unix)]
        {
            let target = host.dir.join("evil-wal");
            fs::write(&target, b"x").unwrap();
            std::os::unix::fs::symlink(&target, host.dir.join("mail.sqlite-wal")).unwrap();
            let sidecar_fail = dispatch(
                &mut host,
                "mail:markRead",
                &json!({ "emailId": "m_uid0", "isRead": true }),
            )
            .unwrap();
            assert_eq!(sidecar_fail["value"]["success"], false);
            assert_eq!(sidecar_fail["value"]["error"]["code"], "mail_db");
            let _ = fs::remove_file(host.dir.join("mail.sqlite-wal"));
        }
    }

    #[test]
    fn mark_read_move_and_undo_recompute_folder_unread_and_total() {
        let mut host = TestHost::new("folder-unread-counts");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER NOT NULL DEFAULT 0;
             UPDATE folders SET unread = 2, total = 2 WHERE account_id = 'a1' AND path = 'INBOX';
             UPDATE folders SET unread = 0, total = 0 WHERE account_id = 'a1' AND path = 'Archive';",
        )
        .unwrap();
        drop(conn);

        // 1. markRead updates INBOX unread from 2 -> 1 while total stays 2
        let r1 = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_uid5", "isRead": true }),
        )
        .unwrap();
        let gen1 = r1["value"]["data"]["pending"][0]["generation"]
            .as_i64()
            .unwrap();
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let inbox_counts: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'a1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inbox_counts, (1, 2));
        drop(conn);

        // 2. restoreRead toggles INBOX unread back to 2
        let r2 = dispatch(
            &mut host,
            "mail:markReadBatch",
            &json!({ "restoreRead": true, "items": [{ "emailId": "m_uid5", "accountId": "a1", "generation": gen1 }] }),
        )
        .unwrap();
        assert_eq!(r2["value"]["data"]["outcomes"][0]["status"], "completed");

        // 3. moveToFolder moves unread m_uid0 from INBOX -> Archive, updating both folders
        let mv = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "emailId": "m_uid0", "targetFolderId": "Archive" }),
        )
        .unwrap();
        assert_eq!(mv["value"]["success"], true);
        let op_id = mv["value"]["data"]["opIds"][0]
            .as_str()
            .unwrap()
            .to_string();

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let inbox_after_mv: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'a1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let arch_after_mv: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'a1' AND path = 'Archive'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inbox_after_mv, (1, 1));
        assert_eq!(arch_after_mv, (1, 1));
        drop(conn);

        // 4. undoRemoval restores m_uid0 to INBOX and recomputes both folders back to (2,2) and (0,0)
        let undo = dispatch(&mut host, "mail:undoRemoval", &json!({ "opIds": [op_id] })).unwrap();
        assert_eq!(undo["value"]["data"]["outcomes"][0]["status"], "completed");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let inbox_after_undo: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'a1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let arch_after_undo: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'a1' AND path = 'Archive'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inbox_after_undo, (2, 2));
        assert_eq!(arch_after_undo, (0, 0));
    }

    #[test]
    fn gmail_move_to_folder_and_undo_sync_gmail_messages_labels_json() {
        let mut host = TestHost::new("gmail-move-labels-json");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN provider_id TEXT DEFAULT '';
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             INSERT INTO accounts (id, mail_transport) VALUES ('g1', 'gmail_api');
             INSERT INTO folders (account_id, path, well_known, provider_id)
                VALUES ('g1', 'INBOX', 'inbox', 'INBOX'),
                       ('g1', 'Projects', '', 'Label_Projects');
             INSERT INTO messages
                VALUES ('gm_local', 'g1', 'INBOX', 0, 0, 'tg1', '<gm1@x>', 'g_msg_1', 1, 0, 0);
             INSERT INTO gmail_messages (account_id, provider_id, labels_json)
                VALUES ('g1', 'g_msg_1', '[\"INBOX\",\"UNREAD\"]');",
        )
        .unwrap();
        drop(conn);

        let mv = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "emailId": "gm_local", "targetFolderId": "Projects" }),
        )
        .unwrap();
        assert_eq!(mv["value"]["success"], true, "{mv}");
        let op_id = mv["value"]["data"]["opIds"][0]
            .as_str()
            .unwrap()
            .to_string();

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (folder_after_mv, labels_after_mv): (String, String) = conn
            .query_row(
                "SELECT m.folder_path, gm.labels_json
                 FROM messages m JOIN gmail_messages gm
                   ON gm.account_id = m.account_id AND gm.provider_id = m.gmail_id
                 WHERE m.id = 'gm_local'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(folder_after_mv, "Projects");
        let parsed_mv: Vec<String> = serde_json::from_str(&labels_after_mv).unwrap();
        assert!(!parsed_mv.contains(&"INBOX".to_string()));
        assert!(parsed_mv.contains(&"Label_Projects".to_string()));
        assert!(parsed_mv.contains(&"UNREAD".to_string()));
        drop(conn);

        let undo = dispatch(&mut host, "mail:undoRemoval", &json!({ "opIds": [op_id] })).unwrap();
        assert_eq!(undo["value"]["data"]["outcomes"][0]["status"], "completed");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (folder_after_undo, labels_after_undo): (String, String) = conn
            .query_row(
                "SELECT m.folder_path, gm.labels_json
                 FROM messages m JOIN gmail_messages gm
                   ON gm.account_id = m.account_id AND gm.provider_id = m.gmail_id
                 WHERE m.id = 'gm_local'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(folder_after_undo, "INBOX");
        let parsed_undo: Vec<String> = serde_json::from_str(&labels_after_undo).unwrap();
        assert!(parsed_undo.contains(&"INBOX".to_string()));
        assert!(!parsed_undo.contains(&"Label_Projects".to_string()));
    }

    struct StubWindowHost {
        dir: PathBuf,
        win: Window,
        seed: Option<Value>,
    }

    impl SpokeHost for StubWindowHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn window(&self) -> Window {
            self.win
        }
        fn reader_seed(&self) -> Option<&Value> {
            self.seed.as_ref()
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

    #[test]
    fn move_to_folder_missing_junk_and_settle_imap_move_completed_and_rollback() {
        let mut host = TestHost::new("imap-settle-junk");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER NOT NULL DEFAULT 0;
             UPDATE folders SET unread = 1, total = 1 WHERE account_id = 'a1' AND path = 'INBOX';",
        )
        .unwrap();
        drop(conn);

        // 1. Missing Junk folder returns exact non-destructive error and leaves m_uid5 untouched.
        let missing_junk = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "emailId": "m_uid5", "targetFolderId": "Junk" }),
        )
        .unwrap();
        assert_eq!(missing_junk["value"]["success"], false);
        assert_eq!(missing_junk["value"]["error"]["code"], "no_junk_folder");
        assert!(missing_junk["value"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Create a “Junk” folder"));

        // 2. Add Junk folder; move m_uid5 -> pending accepted; settle Failed rolls back projection & closes action.
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO folders (account_id, path, well_known, unread, total) VALUES ('a1', 'Junk', 'junkemail', 0, 0)",
            [],
        )
        .unwrap();
        drop(conn);

        let accepted = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "emailId": "m_uid5", "targetFolderId": "Junk" }),
        )
        .unwrap();
        assert_eq!(accepted["value"]["success"], true, "{accepted}");
        let action_id = accepted["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let info = crate::actions::read_accepted_imap_move_info(&host.dir, &action_id)
            .unwrap()
            .unwrap();
        assert_eq!(info.src_folder, "INBOX");
        assert_eq!(info.dest_folder, "Junk");
        assert_eq!(info.uid, 5);

        let mut settled_events = Vec::new();
        let fail_outcome = crate::actions::settle_imap_move_action(
            &host.dir,
            &action_id,
            crate::actions::ImapMoveSettlementKind::Failed {
                error: "Server lacks MOVE/UIDPLUS".into(),
            },
            &mut |ch, pl| settled_events.push((ch.to_owned(), pl)),
        )
        .unwrap();
        assert_eq!(fail_outcome["status"], "failed");

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (fp, uid): (String, i64) = conn
            .query_row(
                "SELECT folder_path, uid FROM messages WHERE id = 'm_uid5'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((fp.as_str(), uid), ("INBOX", 5));
        let pending_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE account_id = 'a1' AND phase IN ('accepted', 'publishing')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending_count, 0);
        drop(conn);

        // 3. Retry move and settle Completed with [COPYUID] (uv=77, uid=901) -> creates opId for undoRemoval.
        let accepted2 = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "emailId": "m_uid5", "targetFolderId": "Junk" }),
        )
        .unwrap();
        let action_id2 = accepted2["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let ok_outcome = crate::actions::settle_imap_move_action(
            &host.dir,
            &action_id2,
            crate::actions::ImapMoveSettlementKind::Completed {
                new_uid: 901,
                new_uid_validity: 77,
            },
            &mut |ch, pl| settled_events.push((ch.to_owned(), pl)),
        )
        .unwrap();
        assert_eq!(ok_outcome["status"], "completed");
        let op_id = ok_outcome["opId"].as_str().unwrap().to_owned();

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (fp2, uid2, uv2): (String, i64, i64) = conn
            .query_row(
                "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm_uid5'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((fp2.as_str(), uid2, uv2), ("Junk", 901, 77));
        let junk_counts: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'a1' AND path = 'Junk'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(junk_counts, (1, 1));
        drop(conn);

        // 4. undoRemoval creates accepted undo action pointing Junk (uid=901) -> INBOX.
        let undo_acc =
            dispatch(&mut host, "mail:undoRemoval", &json!({ "opIds": [op_id] })).unwrap();
        let undo_action_id = undo_acc["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let undo_info = crate::actions::read_accepted_imap_move_info(&host.dir, &undo_action_id)
            .unwrap()
            .unwrap();
        assert_eq!(undo_info.kind, "undo");
        assert_eq!(undo_info.src_folder, "Junk");
        assert_eq!(undo_info.dest_folder, "INBOX");
        assert_eq!(undo_info.uid, 901);
        let undo_ok = crate::actions::settle_imap_move_action(
            &host.dir,
            &undo_action_id,
            crate::actions::ImapMoveSettlementKind::Completed {
                new_uid: 902,
                new_uid_validity: 1,
            },
            &mut |ch, pl| settled_events.push((ch.to_owned(), pl)),
        )
        .unwrap();
        assert_eq!(undo_ok["status"], "completed");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (fp3, uid3): (String, i64) = conn
            .query_row(
                "SELECT folder_path, uid FROM messages WHERE id = 'm_uid5'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((fp3.as_str(), uid3), ("INBOX", 902));
    }

    #[test]
    fn claim_supersede_release_and_gmail_settle_preserves_uid_and_labels() {
        let mut host = TestHost::new("claim-settle-all");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN provider_id TEXT DEFAULT '';
             ALTER TABLE folders ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             INSERT INTO accounts (id, mail_transport) VALUES ('g1', 'gmail_api');
             INSERT INTO folders (account_id, path, well_known, provider_id, unread, total)
                VALUES ('g1', 'INBOX', 'inbox', 'INBOX', 1, 1),
                       ('g1', '[Gmail]/All Mail', 'all', '__gmail_all__', 0, 0),
                       ('g1', 'Trash', 'deleteditems', 'TRASH', 0, 0);
             INSERT INTO messages
                VALUES ('g_m1', 'g1', 'INBOX', 12345, 1, 'tg1', '<g1@x>', 'gid-1', 1, 0, 0);
             INSERT INTO gmail_messages (account_id, provider_id, labels_json)
                VALUES ('g1', 'gid-1', '[\"INBOX\",\"UNREAD\"]');",
        )
        .unwrap();
        drop(conn);

        // 1. Mark read (accepted), claim, release -> returns to accepted, then re-claim and settle Failed -> rolls back unread=1.
        let r_read = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "g_m1", "isRead": true }),
        )
        .unwrap();
        let read_aid = r_read["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let claimed =
            match crate::actions::claim_pending_action(&host.dir, &read_aid, &mut |_, _| {})
                .unwrap()
            {
                crate::actions::ClaimActionOutcome::Claimed(act) => *act,
                other => panic!("expected Claimed, got {other:?}"),
            };
        assert_eq!(claimed.kind, "read");
        assert_eq!(claimed.unread, Some(0));
        assert_eq!(claimed.gmail_id, "gid-1");

        crate::actions::release_claimed_action(&host.dir, &read_aid).unwrap();
        let pending_ids =
            crate::actions::list_pending_action_ids_for_account(&host.dir, "g1").unwrap();
        assert_eq!(pending_ids, vec![read_aid.clone()]);

        // Re-claim and settle Failed -> restores unread=1.
        let _ = crate::actions::claim_pending_action(&host.dir, &read_aid, &mut |_, _| {}).unwrap();
        let failed = crate::actions::settle_claimed_action(
            &host.dir,
            &read_aid,
            crate::actions::MailActionSettlementKind::Failed {
                error: "rejected".into(),
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["projection"]["unread"], true);

        // 2. Gmail archive (INBOX -> [Gmail]/All Mail) preserves uid > 0 so subsequent star/undo works!
        let arch = dispatch(&mut host, "mail:archive", &json!({ "emailId": "g_m1" })).unwrap();
        let arch_aid = arch["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let claimed_arch =
            match crate::actions::claim_pending_action(&host.dir, &arch_aid, &mut |_, _| {})
                .unwrap()
            {
                crate::actions::ClaimActionOutcome::Claimed(act) => *act,
                other => panic!("expected Claimed, got {other:?}"),
            };
        assert_eq!(claimed_arch.src_label_id, "INBOX");
        assert_eq!(claimed_arch.dest_label_id, "__gmail_all__");
        assert_eq!(claimed_arch.well.as_deref(), Some("archive"));

        let settled_arch = crate::actions::settle_claimed_action(
            &host.dir,
            &arch_aid,
            crate::actions::MailActionSettlementKind::Completed {
                new_uid: None,
                new_uid_validity: None,
                gmail_labels: Some(vec!["UNREAD".into()]),
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(settled_arch["status"], "completed");
        let undo_op_id = settled_arch["opId"].as_str().unwrap().to_owned();

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (fp, uid, labels): (String, i64, String) = conn
            .query_row(
                "SELECT m.folder_path, m.uid, gm.labels_json
                 FROM messages m JOIN gmail_messages gm ON gm.account_id = m.account_id AND gm.provider_id = m.gmail_id
                 WHERE m.id = 'g_m1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(fp, "[Gmail]/All Mail");
        assert_eq!(uid, 12345);
        assert_eq!(labels, "[\"UNREAD\"]");
        drop(conn);

        // 3. Same-family superseding: claim star gen=1, insert star gen=2 while publishing -> inspect_post_publish_state reports newer_pending=true.
        let s1 = dispatch(
            &mut host,
            "mail:toggleStar",
            &json!({ "emailId": "g_m1", "isStarred": true }),
        )
        .unwrap();
        let s1_aid = s1["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let s1_claimed =
            match crate::actions::claim_pending_action(&host.dir, &s1_aid, &mut |_, _| {}).unwrap()
            {
                crate::actions::ClaimActionOutcome::Claimed(act) => *act,
                other => panic!("expected Claimed, got {other:?}"),
            };
        let s2 = dispatch(
            &mut host,
            "mail:toggleStar",
            &json!({ "emailId": "g_m1", "isStarred": false }),
        )
        .unwrap();
        let s2_aid = s2["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(s1_aid, s2_aid);
        let (exists, newer) = crate::actions::inspect_post_publish_state(
            &host.dir,
            &s1_aid,
            &s1_claimed.message_id,
            s1_claimed.generation,
            &s1_claimed.kind,
        )
        .unwrap();
        assert!(exists);
        assert!(newer);

        let sup = crate::actions::settle_claimed_action(
            &host.dir,
            &s1_aid,
            crate::actions::MailActionSettlementKind::Superseded,
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(sup["status"], "superseded");
        // Newer generation's starred=false projection is preserved.
        assert_eq!(sup["projection"]["isStarred"], false);

        // Settle s2 & undoRemoval so 0 open actions remain.
        let _ = crate::actions::claim_pending_action(&host.dir, &s2_aid, &mut |_, _| {}).unwrap();
        let _ = crate::actions::settle_claimed_action(
            &host.dir,
            &s2_aid,
            crate::actions::MailActionSettlementKind::Completed {
                new_uid: None,
                new_uid_validity: None,
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap();
        let undo_res = dispatch(
            &mut host,
            "mail:undoRemoval",
            &json!({ "opIds": [undo_op_id] }),
        )
        .unwrap();
        assert_eq!(
            undo_res["value"]["data"]["pending"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn w2a_verify_permanent_delete_failed_and_unknown_restore_full_row() {
        let mut host = TestHost::new("perm-delete-rollback");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE messages ADD COLUMN subject TEXT NOT NULL DEFAULT '';
             ALTER TABLE messages ADD COLUMN text_body TEXT DEFAULT '';
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, gmail_id, unread, starred, is_draft, subject, text_body)
             VALUES ('m_perm_fail', 'a1', 'Trash', 55, 1, 't55', '<55@x>', '', 1, 1, 0, 'Keep On Fail', 'Important receipt body'),
                    ('m_perm_unk', 'a1', 'Trash', 56, 1, 't56', '<56@x>', '', 1, 0, 0, 'Keep On Unknown', 'Important unknown body');
             UPDATE folders SET unread = 2, total = 3 WHERE account_id = 'a1' AND path = 'Trash';",
        )
        .unwrap();
        drop(conn);

        let res = dispatch(
            &mut host,
            "mail:deleteBatch",
            &json!({
                "folderWellKnownName": "deleteditems",
                "items": [
                    { "emailId": "m_perm_fail" },
                    { "emailId": "m_perm_unk" }
                ]
            }),
        )
        .unwrap();
        assert_eq!(res["value"]["success"], true, "{res}");
        let pending = res["value"]["data"]["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 2);
        let fail_aid = pending[0]["actionId"].as_str().unwrap().to_owned();
        let unk_aid = pending[1]["actionId"].as_str().unwrap().to_owned();

        // While pending, optimistic projection removes rows from Trash and snapshots prior_row_json.
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let remaining_trash: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id IN ('m_perm_fail', 'm_perm_unk')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_trash, 0);
        drop(conn);

        // Settle first as Failed (e.g. server rejected or lacks UIDPLUS) and second as Unknown (UID EXPUNGE disconnect).
        let _ = crate::actions::claim_pending_action(&host.dir, &fail_aid, &mut |_, _| {}).unwrap();
        let fail_out = crate::actions::settle_claimed_action(
            &host.dir,
            &fail_aid,
            crate::actions::MailActionSettlementKind::Failed {
                error: "Server does not support UIDPLUS".into(),
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(fail_out["status"], "failed");

        let _ = crate::actions::claim_pending_action(&host.dir, &unk_aid, &mut |_, _| {}).unwrap();
        let unk_out = crate::actions::settle_claimed_action(
            &host.dir,
            &unk_aid,
            crate::actions::MailActionSettlementKind::Unknown {
                error: "UID EXPUNGE disconnected".into(),
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(unk_out["status"], "unknown");

        // Both rows must be restored with full metadata/body and Trash counts!
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (fp1, uid1, subj1, body1, star1): (String, i64, String, String, i64) = conn
            .query_row(
                "SELECT folder_path, uid, subject, text_body, starred FROM messages WHERE id = 'm_perm_fail'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .expect("m_perm_fail must be restored after Failed permanent delete");
        assert_eq!(
            (fp1.as_str(), uid1, subj1.as_str(), body1.as_str(), star1),
            ("Trash", 55, "Keep On Fail", "Important receipt body", 1)
        );
        let (fp2, uid2, subj2, body2): (String, i64, String, String) = conn
            .query_row(
                "SELECT folder_path, uid, subject, text_body FROM messages WHERE id = 'm_perm_unk'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("m_perm_unk must be restored after Unknown permanent delete");
        assert_eq!(
            (fp2.as_str(), uid2, subj2.as_str(), body2.as_str()),
            ("Trash", 56, "Keep On Unknown", "Important unknown body")
        );
        let (trash_unread, trash_total): (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'a1' AND path = 'Trash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((trash_unread, trash_total), (2, 3));
    }

    #[test]
    fn w2a_permanent_delete_completed_and_reconciled_identity_guards() {
        let mut host = TestHost::new("perm-ok-and-guards");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, gmail_id, unread, starred, is_draft)
             VALUES ('m_trash_ok', 'a1', 'Trash', 77, 1, 't77', '<77@x>', '', 0, 0, 0);",
        )
        .unwrap();
        drop(conn);

        // 1. Permanent delete Completed keeps message deleted and clears prior_row_json snapshot.
        let del = dispatch(
            &mut host,
            "mail:deleteBatch",
            &json!({
                "folderWellKnownName": "deleteditems",
                "items": [{ "emailId": "m_trash_ok" }]
            }),
        )
        .unwrap();
        let del_aid = del["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        {
            let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            let has_snap: bool = conn
                .query_row(
                    "SELECT prior_row_json IS NOT NULL FROM mail_actions WHERE id = ?1",
                    [&del_aid],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(has_snap, "prior_row_json must be saved while pending");
        }
        let _ = crate::actions::claim_pending_action(&host.dir, &del_aid, &mut |_, _| {}).unwrap();
        let ok_out = crate::actions::settle_claimed_action(
            &host.dir,
            &del_aid,
            crate::actions::MailActionSettlementKind::Completed {
                new_uid: None,
                new_uid_validity: None,
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok_out["status"], "completed");
        {
            let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            let exists_msg: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE id = 'm_trash_ok')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!exists_msg);
            let snap_cleared: bool = conn
                .query_row(
                    "SELECT prior_row_json IS NULL FROM mail_actions WHERE id = ?1",
                    [&del_aid],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(snap_cleared, "prior_row_json must be cleared on Completed");
        }

        // 2. Unknown move blocks m_uid5 BEFORE reconciliation, and unblocks once reconciled_at > 0.
        let mv = dispatch(&mut host, "mail:archive", &json!({ "emailId": "m_uid5" })).unwrap();
        let mv_aid = mv["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = crate::actions::claim_pending_action(&host.dir, &mv_aid, &mut |_, _| {}).unwrap();
        let _ = crate::actions::settle_claimed_action(
            &host.dir,
            &mv_aid,
            crate::actions::MailActionSettlementKind::Unknown {
                error: "dropped".into(),
            },
            &mut |_, _| {},
        )
        .unwrap();

        let blocked_before = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_uid5", "isRead": true }),
        )
        .unwrap();
        assert_eq!(
            blocked_before["value"]["data"]["outcomes"][0]["status"],
            "failed"
        );
        assert!(blocked_before["value"]["data"]["outcomes"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Refresh the source and destination folders"));

        // Mark reconciled_at -> m_uid5 is unblocked!
        {
            let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            conn.execute(
                "UPDATE mail_actions SET reconciled_at = 12345 WHERE id = ?1",
                [&mv_aid],
            )
            .unwrap();
        }
        let unblocked_after = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_uid5", "isRead": true }),
        )
        .unwrap();
        assert_eq!(
            unblocked_after["value"]["data"]["pending"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "reconciled unknown move must unblock subsequent actions: {unblocked_after}"
        );

        // 3. Active publishing move NEVER bypassed even if reconciled_at > 0, and superseded + newer completed unblocks.
        {
            let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, gmail_id, unread, starred, is_draft)
                 VALUES ('m_sup_ok', 'a1', 'INBOX', 88, 1, 't88', '<88@x>', '', 1, 0, 0),
                        ('m_pub_lock', 'a1', 'INBOX', 89, 1, 't89', '<89@x>', '', 1, 0, 0);
                 INSERT INTO mail_actions VALUES
                    ('sup-1', 'b1', 'm_sup_ok', 'a1', 1, '{\"kind\":\"remove\",\"destPath\":\"Archive\"}', '{}', NULL, '{}', 'closed', 'superseded', NULL, NULL, 10, NULL),
                    ('cmp-2', 'b2', 'm_sup_ok', 'a1', 2, '{\"kind\":\"remove\",\"destPath\":\"Archive\"}', '{}', NULL, '{}', 'closed', 'completed', NULL, NULL, 11, NULL),
                    ('pub-1', 'b3', 'm_pub_lock', 'a1', 1, '{\"kind\":\"remove\",\"destPath\":\"Archive\"}', '{}', NULL, '{}', 'publishing', NULL, NULL, NULL, 12, 999);",
            )
            .unwrap();
        }
        let sup_unblocked = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_sup_ok", "isRead": true }),
        )
        .unwrap();
        assert_eq!(
            sup_unblocked["value"]["data"]["pending"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "superseded move resolved by newer completed move must not lock message"
        );
        let pub_blocked = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_pub_lock", "isRead": true }),
        )
        .unwrap();
        assert_eq!(
            pub_blocked["value"]["data"]["outcomes"][0]["status"], "failed",
            "active publishing move must remain blocked even if reconciled_at were set"
        );
    }

    #[test]
    fn w2b_verify_accept_all_blocks_permanent_delete_while_soft_delete_accepted() {
        let mut host = TestHost::new("soft-then-perm-accepted");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, gmail_id, unread, starred, is_draft)
             VALUES ('m_soft_1', 'a1', 'INBOX', 91, 1, 't91', '<91@x>', '', 1, 0, 0);",
        )
        .unwrap();
        drop(conn);

        let soft = dispatch(
            &mut host,
            "mail:delete",
            &json!({ "emailId": "m_soft_1", "moveToTrashOnly": true }),
        )
        .unwrap();
        assert_eq!(soft["value"]["success"], true, "{soft}");
        let soft_aid = soft["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();

        // While soft delete is still 'accepted', permanent delete must be rejected by assert_identity_ready
        // rather than coalescing into the accepted soft-delete row without prior_row_json.
        let perm = dispatch(
            &mut host,
            "mail:deleteBatch",
            &json!({
                "folderWellKnownName": "deleteditems",
                "items": [{ "emailId": "m_soft_1" }]
            }),
        )
        .unwrap();
        assert_eq!(perm["value"]["success"], true, "{perm}");
        assert_eq!(perm["value"]["data"]["pending"].as_array().unwrap().len(), 0);
        assert_eq!(perm["value"]["data"]["outcomes"][0]["status"], "failed");

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (msg_fp, act_phase, act_perm): (String, String, Option<bool>) = conn
            .query_row(
                "SELECT m.folder_path, a.phase, json_extract(a.intent_json, '$.permanent')
                 FROM messages m JOIN mail_actions a ON a.message_id = m.id
                 WHERE m.id = 'm_soft_1' AND a.id = ?1",
                [&soft_aid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?.map(|v| v != 0))),
            )
            .unwrap();
        assert_eq!(msg_fp, "Trash");
        assert_eq!(act_phase, "accepted");
        assert_eq!(act_perm, Some(false));
    }

    #[test]
    fn w2b_recover_interrupted_actions_settles_publishing_rows() {
        let mut host = TestHost::new("recover-publishing");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, gmail_id, unread, starred, is_draft)
             VALUES ('m_pub_soft', 'a1', 'INBOX', 51, 1, 't51', '<51@x>', '', 1, 0, 0),
                    ('m_pub_perm', 'a1', 'Trash', 54, 1, 't54', '<54@x>', '', 1, 0, 0),
                    ('m_pub_read', 'a1', 'INBOX', 52, 1, 't52', '<52@x>', '', 1, 0, 0),
                    ('m_sup_read', 'a1', 'INBOX', 53, 1, 't53', '<53@x>', '', 1, 0, 0);",
        )
        .unwrap();
        drop(conn);

        let r_soft = dispatch(
            &mut host,
            "mail:delete",
            &json!({ "emailId": "m_pub_soft", "moveToTrashOnly": true }),
        )
        .unwrap();
        let aid_soft = r_soft["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = crate::actions::claim_pending_action(&host.dir, &aid_soft, &mut |_, _| {}).unwrap();

        let r_perm = dispatch(
            &mut host,
            "mail:deleteBatch",
            &json!({
                "folderWellKnownName": "deleteditems",
                "items": [{ "emailId": "m_pub_perm" }]
            }),
        )
        .unwrap();
        let aid_perm = r_perm["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = crate::actions::claim_pending_action(&host.dir, &aid_perm, &mut |_, _| {}).unwrap();

        let r_read = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_pub_read", "isRead": true }),
        )
        .unwrap();
        let aid_read = r_read["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = crate::actions::claim_pending_action(&host.dir, &aid_read, &mut |_, _| {}).unwrap();

        let r_sup_old = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_sup_read", "isRead": true }),
        )
        .unwrap();
        let aid_sup_old = r_sup_old["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = crate::actions::claim_pending_action(&host.dir, &aid_sup_old, &mut |_, _| {}).unwrap();
        let r_sup_new = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_sup_read", "isRead": false }),
        )
        .unwrap();
        let aid_sup_new = r_sup_new["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();

        let restored_removes = crate::actions::recover_interrupted_actions(&host.dir).unwrap();
        assert_eq!(restored_removes, vec!["m_pub_soft", "m_pub_perm"]);

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let phase_of = |id: &str| -> (String, String) {
            conn.query_row(
                "SELECT phase, COALESCE(receipt, '') FROM mail_actions WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(phase_of(&aid_soft), ("closed".into(), "unknown".into()));
        assert_eq!(phase_of(&aid_perm), ("closed".into(), "unknown".into()));
        assert_eq!(phase_of(&aid_read), ("closed".into(), "unknown".into()));
        assert_eq!(
            phase_of(&aid_sup_old),
            ("closed".into(), "superseded".into())
        );
        assert_eq!(phase_of(&aid_sup_new), ("accepted".into(), "".into()));

        // m_pub_soft rolled back to INBOX; m_pub_perm restored into Trash; m_pub_read rolled back to unread=1.
        let soft_fp: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'm_pub_soft'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(soft_fp, "INBOX");
        let perm_fp: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'm_pub_perm'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(perm_fp, "Trash");
        let read_unread: i64 = conn
            .query_row(
                "SELECT unread FROM messages WHERE id = 'm_pub_read'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(read_unread, 1);

        // Recovered read (unknown) no longer permanently blocks subsequent actions!
        drop(conn);
        let mark_after = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_pub_read", "isRead": true }),
        )
        .unwrap();
        assert_eq!(mark_after["value"]["data"]["pending"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn r7_accept_all_rolls_back_projection_and_fails_when_mail_actions_insert_aborts() {
        let mut host = TestHost::new("accept-all-tx-rollback");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mail_actions (
                id TEXT PRIMARY KEY, batch_id TEXT NOT NULL, message_id TEXT NOT NULL,
                account_id TEXT NOT NULL, generation INTEGER NOT NULL, intent_json TEXT NOT NULL,
                prior_json TEXT NOT NULL, prior_row_json TEXT, source_json TEXT NOT NULL,
                phase TEXT NOT NULL, receipt TEXT, error TEXT, undo_op_id TEXT,
                created_at INTEGER NOT NULL, reconciled_at INTEGER
            );
            CREATE TRIGGER abort_mail_actions_insert
            BEFORE INSERT ON mail_actions
            BEGIN
                SELECT RAISE(ABORT, 'injected mail_actions insert failure');
            END;",
        )
        .unwrap();
        drop(conn);

        let reply = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_uid5", "isRead": true }),
        )
        .unwrap();
        assert_ne!(
            reply["value"]["success"], true,
            "failed mail_actions insert must not return success: true: {reply}"
        );
        assert!(
            host.events.is_empty(),
            "rolled-back accept_all must emit no events: {:?}",
            host.events
        );

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let unread: i64 = conn
            .query_row("SELECT unread FROM messages WHERE id = 'm_uid5'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(unread, 1, "messages.unread must roll back to 1");
        let action_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM mail_actions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(action_count, 0);

        let extreme = dispatch(
            &mut host,
            "mail:snoozeThread",
            &json!({
                "accountId": "a1",
                "threadId": "t2",
                "snoozedUntil": "292278994-08-17T07:12:56Z"
            }),
        )
        .unwrap();
        assert_eq!(extreme["value"]["success"], false);
        assert_eq!(extreme["value"]["error"]["code"], "snoozed_until_in_past");
    }

    #[test]
    fn r11_reader_window_blocks_items_bypass_across_all_channels() {
        let mut host = TestHost::new("r11-reader-items");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, mail_transport) VALUES ('a2', 'imap');
             INSERT INTO folders (account_id, path, well_known)
                VALUES ('a2', 'INBOX', 'inbox'),
                       ('a2', 'Archive', 'archive'),
                       ('a2', 'Trash', 'deleteditems');
             INSERT INTO messages VALUES
                ('m_a2_del', 'a2', 'INBOX', 10, 1, 'ta1', '<a2del@x>', '', 1, 0, 0),
                ('m_a2_flag', 'a2', 'INBOX', 11, 1, 'ta2', '<a2flag@x>', '', 1, 0, 0);",
        )
        .unwrap();
        drop(conn);

        let mut reader_host = StubWindowHost {
            dir: host.dir.clone(),
            win: Window::Reader,
            seed: Some(json!({ "accountId": "a1", "messageId": "m_uid0" })),
        };

        let payloads = [
            ("mail:delete", json!({ "emailId": "m_uid0", "items": [{ "accountId": "a2", "emailId": "m_a2_del" }] })),
            ("mail:archive", json!({ "emailId": "m_uid0", "items": [{ "accountId": "a2", "emailId": "m_a2_del" }] })),
            ("mail:moveToFolder", json!({ "emailId": "m_uid0", "targetFolderId": "Archive", "items": [{ "accountId": "a2", "emailId": "m_a2_del" }] })),
            ("mail:markRead", json!({ "emailId": "m_uid0", "isRead": true, "items": [{ "emailId": "m_a2_flag" }] })),
            ("mail:toggleStar", json!({ "emailId": "m_uid0", "isStarred": true, "items": [{ "emailId": "m_a2_flag" }] })),
            ("mail:delete", json!({ "items": [{ "accountId": "a2", "emailId": "m_a2_del" }] })),
            ("mail:delete", json!({ "emailId": "m_uid0", "items": [] })),
            ("mail:markReadBatch", json!({ "items": [{ "emailId": "m_uid0", "id": "m_a2_flag" }], "isRead": true })),
            ("mail:markReadBatch", json!({ "items": [{ "accountId": "a2", "emailId": "m_uid0" }], "isRead": true })),
        ];
        for (channel, payload) in payloads {
            let res = dispatch(&mut reader_host, channel, &payload).unwrap();
            assert_eq!(
                res["value"]["success"], false,
                "reader must reject {channel} with {payload}: {res}"
            );
            assert_eq!(res["value"]["error"]["code"], "invalid");
        }

        // Main window single-message channel also ignores injected items array.
        let main_single = dispatch(
            &mut host,
            "mail:delete",
            &json!({
                "accountId": "a1",
                "emailId": "m_uid0",
                "items": [{ "accountId": "a2", "emailId": "m_a2_del" }]
            }),
        )
        .unwrap();
        assert_eq!(main_single["value"]["success"], true);

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let del_state: (String, i64, i64) = conn
            .query_row(
                "SELECT folder_path, unread, starred FROM messages WHERE id = 'm_a2_del'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(del_state, ("INBOX".into(), 1, 0));
        let flag_state: (String, i64, i64) = conn
            .query_row(
                "SELECT folder_path, unread, starred FROM messages WHERE id = 'm_a2_flag'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(flag_state, ("INBOX".into(), 1, 0));
    }

    #[test]
    fn r11_mark_read_and_toggle_star_enforce_account_id() {
        let mut host = TestHost::new("r11-account-check");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, mail_transport) VALUES ('a2', 'imap');
             INSERT INTO folders (account_id, path, well_known) VALUES ('a2', 'INBOX', 'inbox');
             INSERT INTO messages VALUES ('m_a2', 'a2', 'INBOX', 20, 1, 'ta2', '<a2@x>', '', 1, 0, 0);",
        )
        .unwrap();
        drop(conn);

        for (channel, payload) in [
            ("mail:markRead", json!({ "accountId": "a1", "emailId": "m_a2", "isRead": true })),
            ("mail:markReadBatch", json!({ "accountId": "a1", "items": [{ "emailId": "m_uid5" }, { "emailId": "m_a2" }], "isRead": true })),
            ("mail:markReadBatch", json!({ "items": [{ "accountId": "a1", "emailId": "m_a2" }], "isRead": true })),
            ("mail:toggleStar", json!({ "accountId": "a1", "emailId": "m_a2", "isStarred": true })),
            ("mail:toggleStarBatch", json!({ "accountId": "a1", "items": [{ "emailId": "m_a2" }], "isStarred": true })),
            ("mail:toggleStarBatch", json!({ "items": [{ "accountId": "a1", "emailId": "m_a2" }], "isStarred": true })),
        ] {
            let res = dispatch(&mut host, channel, &payload).unwrap();
            assert_eq!(
                res["value"]["success"], false,
                "mismatched accountId must fail on {channel}: {res}"
            );
            assert_eq!(res["value"]["error"]["code"], "email-gone");
        }

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let a2_state: (i64, i64) = conn
            .query_row(
                "SELECT unread, starred FROM messages WHERE id = 'm_a2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(a2_state, (1, 0));
        let a1_unread: i64 = conn
            .query_row("SELECT unread FROM messages WHERE id = 'm_uid5'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(a1_unread, 1);
        drop(conn);

        // Matching accountId succeeds across markRead / toggleStar and restoreRead rejects mismatched top-level accountId.
        let ok_read = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "accountId": "a2", "emailId": "m_a2", "isRead": true }),
        )
        .unwrap();
        assert_eq!(ok_read["value"]["success"], true);
        let gen = ok_read["value"]["data"]["pending"][0]["generation"]
            .as_i64()
            .unwrap();

        let bad_restore = dispatch(
            &mut host,
            "mail:markReadBatch",
            &json!({ "restoreRead": true, "accountId": "a1", "items": [{ "emailId": "m_a2", "generation": gen }] }),
        )
        .unwrap();
        assert!(bad_restore["value"]["data"]["outcomes"]
            .as_array()
            .unwrap()
            .is_empty());

        let ok_star = dispatch(
            &mut host,
            "mail:toggleStar",
            &json!({ "accountId": "a2", "emailId": "m_a2", "isStarred": true }),
        )
        .unwrap();
        assert_eq!(ok_star["value"]["success"], true);
        assert_eq!(ok_star["value"]["data"]["isStarred"], true);
    }

    #[test]
    fn r11_stop_batch_halts_on_command_error_and_identity_not_ready() {
        let mut host = TestHost::new("r11-stop-batch");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mail_actions (
                id TEXT PRIMARY KEY, batch_id TEXT NOT NULL, message_id TEXT NOT NULL,
                account_id TEXT NOT NULL, generation INTEGER NOT NULL, intent_json TEXT NOT NULL,
                prior_json TEXT NOT NULL, prior_row_json TEXT, source_json TEXT NOT NULL,
                phase TEXT NOT NULL, receipt TEXT, error TEXT, undo_op_id TEXT,
                created_at INTEGER NOT NULL, reconciled_at INTEGER
            );
            INSERT INTO messages VALUES
                ('m_good_1', 'a1', 'INBOX', 21, 1, 'tg1', '<g1@x>', '', 1, 0, 0),
                ('m_good_2', 'a1', 'INBOX', 22, 1, 'tg2', '<g2@x>', '', 1, 0, 0),
                ('m_locked', 'a1', 'INBOX', 23, 1, 'tl1', '<l1@x>', '', 1, 0, 0);
            INSERT INTO mail_actions VALUES (
                'act_unk', 'b0', 'm_locked', 'a1', 1, '{\"kind\":\"remove\"}', '{}', NULL,
                '{\"folderPath\":\"INBOX\",\"uid\":23,\"uidValidity\":1}',
                'closed', 'unknown', NULL, NULL, 1000, NULL
            );",
        )
        .unwrap();
        drop(conn);

        // Case A: cmd.error on first item stops batch before m_good_1 and before a second cmd.error item.
        let res_a = dispatch(
            &mut host,
            "mail:deleteBatch",
            &json!({
                "items": [
                    { "emailId": "missing_1" },
                    { "emailId": "m_good_1" },
                    { "emailId": "missing_2" }
                ]
            }),
        )
        .unwrap();
        assert_eq!(res_a["value"]["success"], true);
        let outcomes_a = res_a["value"]["data"]["outcomes"].as_array().unwrap();
        assert_eq!(outcomes_a.len(), 3);
        assert_eq!(outcomes_a[0]["id"], "missing_1");
        assert_eq!(outcomes_a[0]["status"], "failed");
        assert_eq!(outcomes_a[1]["id"], "m_good_1");
        assert_eq!(outcomes_a[1]["status"], "not_attempted");
        assert_eq!(outcomes_a[2]["id"], "missing_2");
        assert_eq!(outcomes_a[2]["status"], "not_attempted");
        assert!(res_a["value"]["data"]["pending"].as_array().unwrap().is_empty());

        // Case B: assert_identity_ready failure on m_locked stops batch before m_good_2.
        let res_b = dispatch(
            &mut host,
            "mail:deleteBatch",
            &json!({
                "items": [
                    { "emailId": "m_locked" },
                    { "emailId": "m_good_2" }
                ]
            }),
        )
        .unwrap();
        assert_eq!(res_b["value"]["success"], true);
        let outcomes_b = res_b["value"]["data"]["outcomes"].as_array().unwrap();
        assert_eq!(outcomes_b.len(), 2);
        assert_eq!(outcomes_b[0]["id"], "m_locked");
        assert_eq!(outcomes_b[0]["status"], "failed");
        assert_eq!(outcomes_b[1]["id"], "m_good_2");
        assert_eq!(outcomes_b[1]["status"], "not_attempted");
        assert!(res_b["value"]["data"]["pending"].as_array().unwrap().is_empty());

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        for id in ["m_good_1", "m_good_2"] {
            let folder: String = conn
                .query_row("SELECT folder_path FROM messages WHERE id = ?1", [id], |r| r.get(0))
                .unwrap();
            assert_eq!(folder, "INBOX", "{id} must remain untouched");
        }
        let new_actions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE id != 'act_unk'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_actions, 0);
    }

    #[test]
    fn move_to_folder_batch_moves_multiple_messages_and_enforces_account_isolation() {
        let mut host = TestHost::new("move-to-folder-batch");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, mail_transport) VALUES ('a2', 'imap');
             INSERT INTO folders (account_id, path, well_known) VALUES
                 ('a2', 'INBOX', 'inbox'),
                 ('a2', 'Archive', 'archive');
             INSERT INTO messages VALUES ('m_a2', 'a2', 'INBOX', 20, 1, 'ta2', '<a2@x>', '', 1, 0, 0);",
        )
        .unwrap();
        drop(conn);

        // 1. Account isolation: mismatched item accountId or top-level accountId must fail with email-gone
        //    and leave all messages untouched.
        for bad_payload in [
            json!({
                "targetFolderId": "Archive",
                "items": [
                    { "emailId": "m_uid0", "accountId": "a1", "folderId": "INBOX" },
                    { "emailId": "m_a2", "accountId": "a1", "folderId": "INBOX" }
                ]
            }),
            json!({
                "accountId": "a1",
                "targetFolderId": "Archive",
                "items": [
                    { "emailId": "m_uid0", "folderId": "INBOX" },
                    { "emailId": "m_a2", "folderId": "INBOX" }
                ]
            }),
        ] {
            let bad = dispatch(&mut host, "mail:moveToFolder", &bad_payload).unwrap();
            assert_eq!(bad["value"]["success"], false, "expected account mismatch failure: {bad}");
            assert_eq!(bad["value"]["error"]["code"], "email-gone");
        }

        // 2. Empty items array must fail with invalid.
        let empty = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({ "targetFolderId": "Archive", "items": [] }),
        )
        .unwrap();
        assert_eq!(empty["value"]["success"], false);
        assert_eq!(empty["value"]["error"]["code"], "invalid");

        // 3. Reader window must still reject batch mail:moveToFolder without emailId.
        let mut reader_host = StubWindowHost {
            dir: host.dir.clone(),
            win: Window::Reader,
            seed: Some(json!({ "accountId": "a1", "messageId": "m_uid0" })),
        };
        let reader_batch = dispatch(
            &mut reader_host,
            "mail:moveToFolder",
            &json!({
                "targetFolderId": "Archive",
                "items": [{ "emailId": "m_uid0", "accountId": "a1", "folderId": "INBOX" }]
            }),
        )
        .unwrap();
        assert_eq!(reader_batch["value"]["success"], false);
        assert_eq!(reader_batch["value"]["error"]["code"], "invalid");

        // 4. Batch move of 2 IMAP messages (renderer coalesceProviderCalls payload shape) succeeds.
        let mv = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({
                "targetFolderId": "Archive",
                "items": [
                    { "emailId": "m_uid0", "accountId": "a1", "folderId": "INBOX" },
                    { "emailId": "m_uid5", "accountId": "a1", "folderId": "INBOX" }
                ]
            }),
        )
        .unwrap();
        assert_eq!(mv["value"]["success"], true, "bulk moveToFolder failed: {mv}");
        let outcomes = mv["value"]["data"]["outcomes"].as_array().unwrap();
        let pending = mv["value"]["data"]["pending"].as_array().unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0]["id"], "m_uid0");
        assert_eq!(outcomes[0]["status"], "completed");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["id"], "m_uid5");
        let imap_action_id = pending[0]["actionId"].as_str().unwrap();
        let imap_info = crate::actions::read_accepted_imap_move_info(&host.dir, imap_action_id)
            .unwrap()
            .unwrap();
        assert_eq!(imap_info.src_folder, "INBOX");
        assert_eq!(imap_info.dest_folder, "Archive");
        assert_eq!(imap_info.uid, 5);

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let moved_folders: Vec<String> = ["m_uid0", "m_uid5"]
            .iter()
            .map(|id| {
                conn.query_row("SELECT folder_path FROM messages WHERE id = ?1", [id], |r| r.get(0))
                    .unwrap()
            })
            .collect();
        assert_eq!(moved_folders, vec!["Archive".to_string(), "Archive".to_string()]);
        let a2_folder: String = conn
            .query_row("SELECT folder_path FROM messages WHERE id = 'm_a2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(a2_folder, "INBOX");
        drop(conn);

        // 5. Main window single-message moveToFolder ignores injected items array.
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO messages VALUES ('m_single', 'a1', 'INBOX', 30, 1, 'ts1', '<s1@x>', '', 1, 0, 0)",
            [],
        )
        .unwrap();
        drop(conn);
        let single_with_items = dispatch(
            &mut host,
            "mail:moveToFolder",
            &json!({
                "emailId": "m_single",
                "accountId": "a1",
                "targetFolderId": "Archive",
                "items": [{ "accountId": "a2", "emailId": "m_a2" }]
            }),
        )
        .unwrap();
        assert_eq!(single_with_items["value"]["success"], true);
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let single_folder: String = conn
            .query_row("SELECT folder_path FROM messages WHERE id = 'm_single'", [], |r| r.get(0))
            .unwrap();
        let a2_folder_after: String = conn
            .query_row("SELECT folder_path FROM messages WHERE id = 'm_a2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(single_folder, "Archive");
        assert_eq!(a2_folder_after, "INBOX");
    }

    #[test]
    fn dispatch_routes_foreground_actions_through_mail_db_engine_without_forcing_delete() {
        use morrow_ipc_dispatcher::runtime_seam::StorageHandle;
        use morrow_storage_core::{EffectiveJournalMode, JournalPolicy, MailDbConfig, ReadLane};
        use std::sync::Arc;

        struct EngineTestHost {
            inner: TestHost,
            engine: Arc<MailDbEngine>,
        }

        impl SpokeHost for EngineTestHost {
            fn profile_dir(&self) -> Option<&Path> {
                self.inner.profile_dir()
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, channel: &str, payload: Value) {
                self.inner.emit_event(channel, payload);
            }
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                self.inner.read_secret(account)
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.inner.write_secret(account, secret_json)
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                self.inner.delete_secret(account)
            }
            fn diagnostics_note(&mut self, stage: &str, message: &str) {
                self.inner.diagnostics_note(stage, message);
            }
            fn storage_handle(&self) -> Option<StorageHandle> {
                Some(Arc::clone(&self.engine).into_storage_handle())
            }
        }

        let inner = TestHost::new("engine-fg");
        let engine = Arc::new(
            MailDbEngine::open(
                MailDbConfig::new(&inner.dir, "mail.sqlite").with_policy(JournalPolicy::LiveWal),
            )
            .expect("open MailDbEngine"),
        );
        let mut host = EngineTestHost {
            inner,
            engine: Arc::clone(&engine),
        };

        let mark = dispatch(
            &mut host,
            "mail:markRead",
            &json!({ "emailId": "m_uid0", "isRead": true }),
        )
        .unwrap();
        assert_eq!(mark["value"]["success"], true);

        let arch = dispatch(&mut host, "mail:archive", &json!({ "emailId": "m_uid0" })).unwrap();
        assert_eq!(arch["value"]["success"], true);

        let del = dispatch(&mut host, "mail:delete", &json!({ "emailId": "m_uid5" })).unwrap();
        assert_eq!(del["value"]["success"], true);

        let future_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + 3_600_000;
        let future_iso = crate::actions::format_iso8601_millis(future_ms);
        let snooze = dispatch(
            &mut host,
            "mail:snoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1", "snoozedUntil": future_iso }),
        )
        .unwrap();
        assert_eq!(snooze["value"]["success"], true);

        let unsnooze = dispatch(
            &mut host,
            "mail:unsnoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1" }),
        )
        .unwrap();
        assert_eq!(unsnooze["value"]["success"], true);

        let pre_stats = engine.stats();
        assert!(
            pre_stats.readers.fast_open,
            "expected fast reader slot opened via MailDbEngine, got {:?}",
            pre_stats.readers
        );
        assert!(!host.inner.events.is_empty());

        if pre_stats.effective_mode == EffectiveJournalMode::LiveWal {
            let mode: String = engine
                .read(ReadLane::Fast, None, |conn| {
                    Ok(conn
                        .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                        .unwrap_or_default())
                })
                .unwrap();
            assert!(
                mode.eq_ignore_ascii_case("wal"),
                "mailbox-state must not downgrade WAL to DELETE; got {mode}"
            );
        }

        // Join writer thread before asserting writer stats to avoid fetch_add timing race.
        let _ = engine.shutdown();
        let stats = engine.stats();
        assert!(
            stats.writer.foreground_completed >= 5,
            "expected foreground writes via MailDbEngine, got {:?}",
            stats.writer
        );
        assert_eq!(stats.writer.background_completed, 0);
    }
}
