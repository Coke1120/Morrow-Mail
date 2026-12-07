use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use serde_json::Value;

use crate::actions::{handle_action, StateError};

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
    let mut emitted = Vec::<(String, Value)>::new();
    let result = handle_action(&profile_dir, channel, payload, &mut |ch, pl| {
        emitted.push((ch.to_string(), pl));
    });
    for (ev_ch, ev_pl) in emitted {
        host.emit_event(&ev_ch, ev_pl);
    }
    Some(wrap_live_result(result.map_err(
        |StateError { code, message }| error_envelope(code, &message),
    )))
}

fn check_reader_scope(
    host: &dyn SpokeHost,
    channel: &str,
    payload: &Value,
) -> Result<(), StateError> {
    if !matches!(
        channel,
        "mail:markRead" | "mail:toggleStar" | "mail:archive" | "mail:delete" | "mail:moveToFolder"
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
    if let Some(req_acc) = payload.get("accountId").and_then(Value::as_str) {
        if req_acc != seed_account {
            return Err(StateError::new(
                "invalid",
                "Action does not belong to this reader.",
            ));
        }
    }
    let req_msg = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
    if req_msg != seed_message {
        return Err(StateError::new(
            "invalid",
            "Action does not belong to this reader.",
        ));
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

        // Reader must reject snoozeThread / unsnoozeThread (even for its own accountId/threadId).
        let reader_snooze = dispatch(
            &mut reader_host,
            "mail:snoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1", "snoozedUntil": valid_iso }),
        )
        .unwrap();
        assert_eq!(reader_snooze["value"]["success"], false);
        assert_eq!(reader_snooze["value"]["error"]["code"], "invalid");

        let reader_unsnooze = dispatch(
            &mut reader_host,
            "mail:unsnoozeThread",
            &json!({ "accountId": "a1", "threadId": "t1" }),
        )
        .unwrap();
        assert_eq!(reader_unsnooze["value"]["success"], false);
        assert_eq!(reader_unsnooze["value"]["error"]["code"], "invalid");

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
}
