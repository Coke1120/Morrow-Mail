use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use serde_json::Value;

use crate::ops::{
    handle_create_provider_folder, handle_cross_mailbox_copy, handle_cross_mailbox_move,
    handle_folder_management, handle_list_provider_folders, handle_modify_message_labels,
    handle_move_folder, handle_move_provider_folder, handle_move_provider_message,
    handle_rename_provider_folder, OpError,
};

/// Handles all 11 mailbox transfer & folder management IPC channels with strict window isolation.
/// Returns `None` when the channel belongs elsewhere or comes from a non-mail window.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if !matches!(
        channel,
        "mail:deleteProviderFolder"
            | "mail:listProviderFolders"
            | "mail:createProviderFolder"
            | "mail:renameProviderFolder"
            | "mail:moveProviderFolder"
            | "mail:folderManagement"
            | "mail:moveFolder"
            | "mail:modifyMessageLabels"
            | "mail:moveProviderMessage"
            | "mail:crossMailboxCopy"
            | "mail:crossMailboxMove"
    ) {
        return None;
    }

    match host.window() {
        Window::Main => {}
        Window::Reader => {
            if !matches!(
                channel,
                "mail:modifyMessageLabels" | "mail:moveProviderMessage"
            ) {
                return Some(wrap_live_result(Err(error_envelope(
                    "invalid",
                    "Unsupported window.",
                ))));
            }
            let Some(seed) = host.reader_seed() else {
                return Some(wrap_live_result(Err(error_envelope(
                    "invalid",
                    "Reader window is not bound.",
                ))));
            };
            let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
            let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
            let req_msg = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
            if seed_acc.is_empty() || seed_msg.is_empty() || req_msg != seed_msg {
                return Some(wrap_live_result(Err(error_envelope(
                    "invalid",
                    "Action does not belong to this reader.",
                ))));
            }
            if let Some(req_acc) = payload.get("accountId").and_then(Value::as_str) {
                if req_acc != seed_acc {
                    return Some(wrap_live_result(Err(error_envelope(
                        "invalid",
                        "Action does not belong to this reader.",
                    ))));
                }
            }
        }
        Window::Compose | Window::Translate | Window::AiSetup | Window::ReceiptPdf => {
            return None;
        }
    }

    match channel {
        "mail:deleteProviderFolder" => Some(wrap_live_result(Err(error_envelope(
            "unsupported",
            "Direct folder deletion is disabled. Use the reviewed recoverable folder action in Folders & labels.",
        )))),
        "mail:listProviderFolders"
        | "mail:createProviderFolder"
        | "mail:renameProviderFolder"
        | "mail:moveProviderFolder"
        | "mail:folderManagement"
        | "mail:moveFolder"
        | "mail:modifyMessageLabels"
        | "mail:moveProviderMessage"
        | "mail:crossMailboxCopy"
        | "mail:crossMailboxMove" => Some(dispatch_profile(host, channel, payload)),
        _ => None,
    }
}

fn dispatch_profile(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Value {
    let Some(profile_dir) = host.profile_dir().map(|p| p.to_path_buf()) else {
        return wrap_live_result(Err(error_envelope(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        )));
    };
    let mut emitted = Vec::<(String, Value)>::new();
    let result = {
        let read_secret = |account: &str| host.read_secret(account);
        let mut emit = |ev_channel: &str, ev_payload: Value| {
            emitted.push((ev_channel.to_string(), ev_payload));
        };
        match channel {
            "mail:listProviderFolders" => {
                handle_list_provider_folders(&profile_dir, payload, &read_secret)
            }
            "mail:createProviderFolder" => {
                handle_create_provider_folder(&profile_dir, payload, &read_secret)
            }
            "mail:renameProviderFolder" => {
                handle_rename_provider_folder(&profile_dir, payload, &read_secret)
            }
            "mail:moveProviderFolder" => {
                handle_move_provider_folder(&profile_dir, payload, &read_secret)
            }
            "mail:folderManagement" => {
                handle_folder_management(&profile_dir, payload, &read_secret, &mut emit)
            }
            "mail:moveFolder" => handle_move_folder(&profile_dir, payload, &read_secret, &mut emit),
            "mail:modifyMessageLabels" => {
                handle_modify_message_labels(&profile_dir, payload, &read_secret, &mut emit)
            }
            "mail:moveProviderMessage" => {
                handle_move_provider_message(&profile_dir, payload, &read_secret, &mut emit)
            }
            "mail:crossMailboxCopy" => {
                handle_cross_mailbox_copy(&profile_dir, payload, &read_secret)
            }
            "mail:crossMailboxMove" => {
                handle_cross_mailbox_move(&profile_dir, payload, &read_secret, &mut emit)
            }
            _ => unreachable!(),
        }
    };
    for (ev_channel, ev_payload) in emitted {
        host.emit_event(&ev_channel, ev_payload);
    }
    wrap_live_result(result.map_err(|OpError { code, message }| error_envelope(code, &message)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::sha256_hex;
    use morrow_ipc_dispatcher::Window;
    use rusqlite::Connection;
    use serde_json::json;
    use std::{
        collections::HashMap,
        fs,
        io::{Read, Write},
        net::TcpListener,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
        thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TestHost {
        dir: PathBuf,
        secrets: HashMap<String, String>,
        events: Vec<(String, Value)>,
    }

    impl TestHost {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("morrow-transfer-test-{name}-{unique}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                    id TEXT PRIMARY KEY, email TEXT, profile TEXT, auth_kind TEXT,
                    delimiter TEXT DEFAULT '/', mail_transport TEXT, gmail_generation INTEGER DEFAULT 0
                );
                CREATE TABLE folders (
                    account_id TEXT, path TEXT, name TEXT, well_known TEXT DEFAULT '',
                    provider_id TEXT DEFAULT '', uid_validity INTEGER DEFAULT 1,
                    PRIMARY KEY (account_id, path)
                );
                CREATE TABLE messages (
                    id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                    uid_validity INTEGER, rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '',
                    unread INTEGER DEFAULT 1, starred INTEGER DEFAULT 0, is_draft INTEGER DEFAULT 0,
                    draft_pending INTEGER DEFAULT 0, date_iso TEXT DEFAULT '2026-01-01T00:00:00.000Z',
                    raw_mime BLOB
                );
                CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
                INSERT INTO accounts (id, email, profile, auth_kind, mail_transport)
                    VALUES ('src', 'src@gmail.com', 'gmail', 'oauth2', 'gmail_api'),
                           ('dst', 'dst@outlook.com', 'outlook', 'oauth2', 'graph');
                INSERT INTO folders (account_id, path, name, well_known)
                    VALUES ('src', 'INBOX', 'Inbox', 'inbox'),
                           ('src', '[Gmail]/Trash', 'Trash', 'deleteditems'),
                           ('src', 'Projects', 'Projects', ''),
                           ('dst', 'Inbox', 'Inbox', 'inbox'),
                           ('dst', 'Archive', 'Archive', '');
                INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred, raw_mime)
                    VALUES ('m1', 'src', 'INBOX', 101, 1, '<m1@example>', 'g1', 1, 1, X'46726F6D3A206140620D0A0D0A4869');",
            )
            .unwrap();
            Self {
                dir,
                secrets: HashMap::new(),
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
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .insert(account.to_string(), secret_json.to_string());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.remove(account).is_some())
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    fn spawn_transfer_mock(
        drop_trash_response: Arc<AtomicBool>,
    ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let imports = Arc::new(AtomicUsize::new(0));
        let trashes = Arc::new(AtomicUsize::new(0));
        let stored: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let imp_c = imports.clone();
        let tr_c = trashes.clone();
        let st_c = stored.clone();

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 16384];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let req_line = req.lines().next().unwrap_or("");
                let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");

                let reply_json = |code: &str, body: Value| -> Vec<u8> {
                    let s = body.to_string();
                    format!("HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", s.len(), s).into_bytes()
                };

                if req_line.starts_with("POST /importMessage ") {
                    imp_c.fetch_add(1, Ordering::SeqCst);
                    let v: Value = serde_json::from_str(body_str).unwrap_or_default();
                    let saved = json!({
                        "id": "dst-msg-1",
                        "rawText": v["rawText"],
                        "rawSha": v["rawSha"],
                        "unread": v["unread"],
                        "starred": v["starred"],
                    });
                    *st_c.lock().unwrap() = Some(saved.clone());
                    let _ = stream.write_all(&reply_json("200 OK", saved));
                } else if req_line.starts_with("GET /messages/dst-msg-1 ") {
                    let body = st_c.lock().unwrap().clone().unwrap_or(json!({}));
                    let _ = stream.write_all(&reply_json("200 OK", body));
                } else if req_line.starts_with("POST /messages/g1/trash ") {
                    tr_c.fetch_add(1, Ordering::SeqCst);
                    if drop_trash_response.load(Ordering::SeqCst) {
                        // Drop socket abruptly -> ambiguous failure!
                        continue;
                    }
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "providerId": "g1", "trashed": true }),
                    ));
                } else if req_line.starts_with("GET /labels ") {
                    let _ = stream.write_all(&reply_json("200 OK", json!({
                        "labels": [{ "id": "Projects", "name": "Projects", "editable": true, "type": "user", "wellKnown": "" }]
                    })));
                } else if req_line.starts_with("POST /imap/renameFolder ") {
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "ok": true })));
                } else if req_line.starts_with("GET /imap/folders ") {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({
                            "folders": [{ "path": "Archive/Projects" }]
                        }),
                    ));
                } else if req_line.starts_with("POST /messages/g1/modify ") {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "messageId": "g1", "labelIds": ["STARRED"] }),
                    ));
                } else if req_line.starts_with("POST /messages/move ") {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "m2", "destinationId": "Archive" }),
                    ));
                } else {
                    let _ = stream.write_all(&reply_json(
                        "404 Not Found",
                        json!({ "error": "not found" }),
                    ));
                }
            }
        });
        (port, imports, trashes)
    }

    #[test]
    fn cross_mailbox_writes_destination_first_verifies_then_handles_ambiguous_trash_without_replay()
    {
        let drop_trash = Arc::new(AtomicBool::new(true));
        let (port, imports, trashes) = spawn_transfer_mock(drop_trash.clone());
        let mut host = TestHost::new("copy-move-loopback");
        let secret = json!({
            "accessToken": "tok",
            "apiBaseUrl": format!("http://127.0.0.1:{port}"),
        })
        .to_string();
        host.secrets.insert("src".into(), secret.clone());
        host.secrets.insert("dst".into(), secret);

        // 1. Move before verified Copy must be rejected without touching source or network.
        let m_rev = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "m1" }], "destinationAccountId": "dst", "destinationFolderId": "Archive" }),
        )
        .unwrap();
        let move_review_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let early_move = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": move_review_id, "emailId": "m1", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(early_move["value"]["success"], false);
        assert_eq!(trashes.load(Ordering::SeqCst), 0);

        // 2. Destination-first Copy + Readback verification -> Verified, source remains intact.
        let c_rev = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "review", "items": [{ "emailId": "m1" }], "destinationAccountId": "dst", "destinationFolderId": "Archive" }),
        )
        .unwrap();
        let copy_review_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let copy_res = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": copy_review_id, "emailId": "m1" }),
        )
        .unwrap();
        assert_eq!(copy_res["value"]["data"]["status"], "copied");
        assert_eq!(copy_res["value"]["data"]["phase"], "verified");
        assert_eq!(imports.load(Ordering::SeqCst), 1);

        // Calling Copy again for the exact same pair without verifyExisting MUST report Unknown/not re-upload!
        let replay_copy = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": copy_review_id, "emailId": "m1" }),
        )
        .unwrap();
        assert_eq!(replay_copy["value"]["data"]["status"], "unknown");
        assert_eq!(imports.load(Ordering::SeqCst), 1);

        // 3. Move drops socket -> SourceUnknown; retry is blocked automatically even after server recovers!
        let ambig_move = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": move_review_id, "emailId": "m1", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(ambig_move["value"]["data"]["status"], "unknown");
        assert_eq!(trashes.load(Ordering::SeqCst), 1);

        drop_trash.store(false, Ordering::SeqCst);
        let blocked_retry = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": move_review_id, "emailId": "m1", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(blocked_retry["value"]["success"], false);
        assert_eq!(trashes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn interrupted_recovery_escalates_prepared_copy_to_unknown_and_folder_grace_undo_blocks_after_commit(
    ) {
        let mut host = TestHost::new("crash-recovery");
        let secret =
            json!({ "accessToken": "tok", "apiBaseUrl": "http://127.0.0.1:9" }).to_string();
        host.secrets.insert("src".into(), secret.clone());
        host.secrets.insert("dst".into(), secret);

        // Simulate crashed in-flight Copy row in copy-recovery.sqlite ("unverified").
        let copy_db = Connection::open(host.dir.join("copy-recovery.sqlite")).unwrap();
        copy_db.execute_batch(
            "CREATE TABLE mailbox_copies (id TEXT PRIMARY KEY, copy_key TEXT UNIQUE, source_key TEXT, destination_key TEXT, phase TEXT, updated_at INTEGER, body TEXT, sha TEXT);
             PRAGMA user_version = 1;"
        ).unwrap();
        let body =
            json!({ "id": "crash-copy-1", "phase": "unverified", "updatedAt": 1 }).to_string();
        let sha = sha256_hex(body.as_bytes());
        copy_db.execute(
            "INSERT INTO mailbox_copies VALUES ('crash-copy-1', 'ck1', 'sk1', 'dk1', 'unverified', 1, ?1, ?2)",
            rusqlite::params![body, sha],
        ).unwrap();
        drop(copy_db);

        // Querying destinations triggers startup recovery of crashed Unverified -> Unknown.
        let _ = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "destinations", "sourceAccountId": "src" }),
        )
        .unwrap();
        let verify_db = Connection::open(host.dir.join("copy-recovery.sqlite")).unwrap();
        let recovered_phase: String = verify_db
            .query_row(
                "SELECT phase FROM mailbox_copies WHERE id = 'crash-copy-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(recovered_phase, "unknown");

        // Folder management: direct deleteProviderFolder is disabled; recoverable label-grace can undo cleanly before commit.
        let direct_del = dispatch(
            &mut host,
            "mail:deleteProviderFolder",
            &json!({ "accountId": "src", "folderId": "Projects" }),
        )
        .unwrap();
        assert_eq!(direct_del["value"]["success"], false);
        assert_eq!(direct_del["value"]["error"]["code"], "unsupported");

        let rev = dispatch(&mut host, "mail:folderManagement", &json!({ "action": "review", "accountId": "src", "folderId": "Projects", "expectedEpoch": 0 })).unwrap();
        let rev_id = rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let del = dispatch(&mut host, "mail:folderManagement", &json!({ "action": "delete", "accountId": "src", "reviewId": rev_id, "confirmation": "confirm", "expectedEpoch": 0 })).unwrap();
        let op_id = del["value"]["data"]["id"].as_str().unwrap().to_string();
        assert_eq!(del["value"]["data"]["phase"], "pending");

        let undo = dispatch(&mut host, "mail:folderManagement", &json!({ "action": "undo", "accountId": "src", "operationId": op_id, "expectedEpoch": 0 })).unwrap();
        assert_eq!(undo["value"]["data"]["cancelled"], true);
    }

    #[test]
    fn provider_folder_ops_and_message_label_or_move_enforce_backend_and_rfc_id() {
        let drop_trash = Arc::new(AtomicBool::new(false));
        let (port, _, _) = spawn_transfer_mock(drop_trash);
        let mut host = TestHost::new("provider-ops");
        let secret =
            json!({ "accessToken": "tok", "apiBaseUrl": format!("http://127.0.0.1:{port}") })
                .to_string();
        host.secrets.insert("src".into(), secret.clone());
        host.secrets.insert("dst".into(), secret);
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES ('src', 'Archive', 'Archive', '');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, unread, starred)
                VALUES ('m2', 'dst', 'Inbox', 201, 1, '<m2@example>', 1, 0),
                       ('m_no_rfc', 'dst', 'Inbox', 202, 1, '', 1, 0);",
        ).unwrap();
        drop(conn);

        let list = dispatch(
            &mut host,
            "mail:listProviderFolders",
            &json!({ "accountId": "src" }),
        )
        .unwrap();
        assert_eq!(list["value"]["data"]["api"], true);

        let labels = dispatch(
            &mut host,
            "mail:modifyMessageLabels",
            &json!({ "emailId": "m1", "addLabelIds": ["STARRED"] }),
        )
        .unwrap();
        assert_eq!(labels["value"]["data"]["messageId"], "g1");

        // Microsoft move rejects message without rfc_message_id, succeeds with valid rfc_message_id
        let no_rfc = dispatch(
            &mut host,
            "mail:moveProviderMessage",
            &json!({ "emailId": "m_no_rfc", "destinationId": "Archive" }),
        )
        .unwrap();
        assert_eq!(no_rfc["value"]["error"]["code"], "invalid");

        let moved_msg = dispatch(
            &mut host,
            "mail:moveProviderMessage",
            &json!({ "emailId": "m2", "destinationId": "Archive" }),
        )
        .unwrap();
        assert_eq!(moved_msg["value"]["data"]["destinationId"], "Archive");

        // IMAP hierarchy move rewrites folder & message path cleanly
        let mv_folder = dispatch(
            &mut host,
            "mail:moveFolder",
            &json!({ "accountId": "src", "folderId": "Projects", "destinationId": "Archive" }),
        )
        .unwrap();
        assert_eq!(mv_folder["value"]["data"]["id"], "Archive/Projects");

        // Window isolation: non-Main/Reader windows return None
        struct WindowStub(PathBuf, Window);
        impl SpokeHost for WindowStub {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.0)
            }
            fn window(&self) -> Window {
                self.1
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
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
        let mut comp = WindowStub(host.dir.clone(), Window::Compose);
        assert!(dispatch(&mut comp, "mail:crossMailboxCopy", &json!({})).is_none());

        // SQLite hardening: symlinked sidecar must fail closed in mailbox-transfer too.
        #[cfg(unix)]
        {
            let target = host.dir.join("evil-journal");
            fs::write(&target, b"x").unwrap();
            std::os::unix::fs::symlink(&target, host.dir.join("mail.sqlite-journal")).unwrap();
            let sidecar_fail = dispatch(
                &mut host,
                "mail:listProviderFolders",
                &json!({ "accountId": "src" }),
            )
            .unwrap();
            assert_eq!(sidecar_fail["value"]["success"], false);
            assert_eq!(sidecar_fail["value"]["error"]["code"], "mail_db");
            let _ = fs::remove_file(host.dir.join("mail.sqlite-journal"));
        }
    }

    #[test]
    fn modify_message_labels_preserves_local_uid_and_prunes_removed_label_rows() {
        let drop_trash = Arc::new(AtomicBool::new(false));
        let (port, _, _) = spawn_transfer_mock(drop_trash);
        let mut host = TestHost::new("modify-labels-prune");
        let secret = json!({
            "accessToken": "tok",
            "apiBaseUrl": format!("http://127.0.0.1:{port}"),
        })
        .to_string();
        host.secrets.insert("src".into(), secret);

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "DROP TABLE gmail_messages;
             CREATE TABLE gmail_messages (
                account_id TEXT,
                provider_id TEXT,
                local_uid INTEGER,
                labels_json TEXT,
                PRIMARY KEY (account_id, provider_id)
             );
             UPDATE folders SET provider_id = 'INBOX' WHERE account_id = 'src' AND path = 'INBOX';
             UPDATE folders SET provider_id = 'Label_Projects' WHERE account_id = 'src' AND path = 'Projects';
             INSERT INTO gmail_messages (account_id, provider_id, local_uid, labels_json)
                VALUES ('src', 'g1', 42, '[\"INBOX\",\"Label_Projects\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred)
                VALUES ('m1-projects', 'src', 'Projects', 42, 1, '<m1@example>', 'g1', 0, 1);",
        )
        .unwrap();
        drop(conn);

        // Mock returns labelIds: ["STARRED"] for g1/modify, so both INBOX and Projects were removed.
        let res = dispatch(
            &mut host,
            "mail:modifyMessageLabels",
            &json!({
                "accountId": "src",
                "emailId": "m1-projects",
                "addLabelIds": ["STARRED"],
                "removeLabelIds": ["Label_Projects", "INBOX"]
            }),
        )
        .unwrap();
        assert_eq!(res["value"]["success"], true, "{res}");

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (local_uid, labels_json): (i64, String) = conn
            .query_row(
                "SELECT local_uid, labels_json FROM gmail_messages WHERE account_id = 'src' AND provider_id = 'g1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(local_uid, 42, "local_uid must be preserved on label modify");
        assert_eq!(labels_json, "[\"STARRED\"]");

        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'src' AND gmail_id = 'g1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining, 0,
            "stale folder rows for removed labels must be deleted"
        );
    }
}
