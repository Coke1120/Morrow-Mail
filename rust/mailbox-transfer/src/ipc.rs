use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use serde_json::Value;

use crate::ops::{
    handle_create_provider_folder, handle_cross_mailbox_copy,
    handle_cross_mailbox_copy_with_transport, handle_cross_mailbox_move,
    handle_cross_mailbox_move_with_transport, handle_folder_management,
    handle_list_provider_folders, handle_modify_message_labels, handle_move_folder,
    handle_move_provider_folder, handle_move_provider_message, handle_rename_provider_folder,
    with_host_context,
};
pub use crate::ops::{
    CrossMailboxImapTransport, ImapConnectRequest, ImapStream, ImapStreamSession, OpError,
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
                "mail:modifyMessageLabels"
                    | "mail:moveProviderMessage"
                    | "mail:listProviderFolders"
            ) {
                return Some(wrap_live_result(Err(error_envelope(
                    "invalid",
                    "Unsupported window.",
                ))));
            }
            if let Err(err_reply) = check_reader_scope(host.reader_seed(), channel, payload) {
                return Some(err_reply);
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

fn check_reader_scope(seed: Option<&Value>, channel: &str, payload: &Value) -> Result<(), Value> {
    let deny = |msg: &str| wrap_live_result(Err(error_envelope("invalid", msg)));
    let Some(seed) = seed else {
        return Err(deny("Reader window is not bound."));
    };
    let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
    if seed_acc.is_empty() || seed_msg.is_empty() {
        return Err(deny("Reader window is not bound."));
    }
    let allowed = match channel {
        "mail:listProviderFolders" => {
            payload.get("accountId").and_then(Value::as_str) == Some(seed_acc)
        }
        "mail:modifyMessageLabels" | "mail:moveProviderMessage" => {
            payload.get("emailId").and_then(Value::as_str) == Some(seed_msg)
                && payload
                    .get("accountId")
                    .and_then(Value::as_str)
                    .is_none_or(|a| a == seed_acc)
        }
        _ => false,
    };
    if !allowed {
        return Err(deny("Action does not belong to this reader."));
    }
    Ok(())
}

/// Dispatches `mail:crossMailboxCopy` or `mail:crossMailboxMove` on `Window::Main` with an
/// injected IMAP transport (for live TLS + OAuth refresh via `mail-engine`).
/// Preserves strict `Window::Main`-only isolation (`None` for all other windows).
pub fn dispatch_cross_mailbox_with_transport(
    host: &mut dyn SpokeHost,
    channel: &str,
    payload: &Value,
    transport: &mut dyn CrossMailboxImapTransport,
) -> Option<Value> {
    if host.window() != Window::Main
        || !matches!(channel, "mail:crossMailboxCopy" | "mail:crossMailboxMove")
    {
        return None;
    }
    let Some(profile_dir) = host.profile_dir().map(|p| p.to_path_buf()) else {
        return Some(wrap_live_result(Err(error_envelope(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ))));
    };
    let mut emitted = Vec::<(String, Value)>::new();
    let result = with_host_context(host, || {
        let read_secret = |account: &str| host.read_secret(account);
        let mut emit = |ev_channel: &str, ev_payload: Value| {
            emitted.push((ev_channel.to_string(), ev_payload));
        };
        match channel {
            "mail:crossMailboxCopy" => handle_cross_mailbox_copy_with_transport(
                &profile_dir,
                payload,
                &read_secret,
                transport,
            ),
            "mail:crossMailboxMove" => handle_cross_mailbox_move_with_transport(
                &profile_dir,
                payload,
                &read_secret,
                &mut emit,
                transport,
            ),
            _ => unreachable!(),
        }
    });
    for (ev_channel, ev_payload) in emitted {
        host.emit_event(&ev_channel, ev_payload);
    }
    Some(wrap_live_result(result.map_err(
        |OpError { code, message }| error_envelope(code, &message),
    )))
}

fn dispatch_profile(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Value {
    let Some(profile_dir) = host.profile_dir().map(|p| p.to_path_buf()) else {
        return wrap_live_result(Err(error_envelope(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        )));
    };
    let mut emitted = Vec::<(String, Value)>::new();
    let result = with_host_context(host, || {
        let read_secret = |account: &str| host.read_secret(account);
        let mut emit = |ev_channel: &str, ev_payload: Value| {
            emitted.push((ev_channel.to_string(), ev_payload));
        };
        match channel {
            "mail:listProviderFolders" => {
                handle_list_provider_folders(&profile_dir, payload, &read_secret)
            }
            "mail:createProviderFolder" => {
                handle_create_provider_folder(&profile_dir, payload, &read_secret, &mut emit)
            }
            "mail:renameProviderFolder" => {
                handle_rename_provider_folder(&profile_dir, payload, &read_secret, &mut emit)
            }
            "mail:moveProviderFolder" => {
                handle_move_provider_folder(&profile_dir, payload, &read_secret, &mut emit)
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
    });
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
        io::{BufRead as _, Read, Write},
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
        drop_modify_response: Arc<AtomicBool>,
    ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let imports = Arc::new(AtomicUsize::new(0));
        let trashes = Arc::new(AtomicUsize::new(0));
        let modifies = Arc::new(AtomicUsize::new(0));
        let stored: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let imp_c = imports.clone();
        let tr_c = trashes.clone();
        let mod_c = modifies.clone();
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
                    mod_c.fetch_add(1, Ordering::SeqCst);
                    if drop_modify_response.load(Ordering::SeqCst) {
                        // Drop socket abruptly -> ambiguous failure!
                        continue;
                    }
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "messageId": "g1", "labelIds": ["STARRED"] }),
                    ));
                } else if req_line.starts_with("GET /messages/g1?format=metadata ") {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "g1", "labelIds": ["STARRED"] }),
                    ));
                } else if req_line.starts_with("GET /messages?") {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "value": [{ "id": "graph-m2", "parentFolderId": "Inbox" }] }),
                    ));
                } else if req_line.starts_with("POST /messages/graph-m2/move ") {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "graph-m2", "parentFolderId": "Archive" }),
                    ));
                } else {
                    let _ = stream.write_all(&reply_json(
                        "404 Not Found",
                        json!({ "error": "not found" }),
                    ));
                }
            }
        });
        (port, imports, trashes, modifies)
    }

    #[test]
    fn cross_mailbox_writes_destination_first_verifies_then_handles_ambiguous_unlabel_without_replay(
    ) {
        let drop_modify = Arc::new(AtomicBool::new(true));
        let (port, imports, trashes, modifies) = spawn_transfer_mock(drop_modify.clone());
        let mut host = TestHost::new("copy-move-loopback");
        // Use legacy HTTP mock transport via IMAP apiBaseUrl rather than Graph, which is blocked
        // from cross-mailbox Copy destinations.
        Connection::open(host.dir.join("mail.sqlite"))
            .unwrap()
            .execute(
                "UPDATE accounts SET mail_transport = 'imap' WHERE id = 'dst'",
                [],
            )
            .unwrap();
        let secret = json!({
            "accessToken": "tok",
            "apiBaseUrl": format!("http://127.0.0.1:{port}"),
        })
        .to_string();
        host.secrets.insert("src".into(), secret.clone());
        host.secrets.insert("dst:bundle".into(), secret);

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
        assert_eq!(modifies.load(Ordering::SeqCst), 0);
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
        assert_eq!(copy_res["value"]["data"]["destination"]["accountId"], "dst");
        assert_eq!(
            copy_res["value"]["data"]["destination"]["folderId"],
            "Archive"
        );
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

        // 3. Move drops socket during single-label modify -> SourceUnknown; retry is blocked and /trash is NEVER called!
        let ambig_move = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": move_review_id, "emailId": "m1", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(ambig_move["value"]["data"]["status"], "unknown");
        assert_eq!(modifies.load(Ordering::SeqCst), 1);
        assert_eq!(trashes.load(Ordering::SeqCst), 0);

        drop_modify.store(false, Ordering::SeqCst);
        let blocked_retry = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": move_review_id, "emailId": "m1", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(blocked_retry["value"]["success"], false);
        assert_eq!(modifies.load(Ordering::SeqCst), 1);
        assert_eq!(trashes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn interrupted_recovery_escalates_prepared_copy_to_unknown_and_folder_grace_undo_blocks_after_commit(
    ) {
        let _lock = LOOPBACK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut host = TestHost::new("crash-recovery");
        let secret =
            json!({ "accessToken": "tok", "apiBaseUrl": "http://127.0.0.1:9" }).to_string();
        host.secrets.insert("src".into(), secret.clone());
        host.secrets.insert("dst:bundle".into(), secret);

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
        let (port, _, _, _) = spawn_transfer_mock(drop_trash);
        let mut host = TestHost::new("provider-ops");
        let secret =
            json!({ "accessToken": "tok", "apiBaseUrl": format!("http://127.0.0.1:{port}") })
                .to_string();
        host.secrets.insert("src".into(), secret.clone());
        host.secrets.insert("dst:bundle".into(), secret);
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

        struct ScopedTransferReader(PathBuf, Value, HashMap<String, String>);
        impl SpokeHost for ScopedTransferReader {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.0)
            }
            fn window(&self) -> Window {
                Window::Reader
            }
            fn reader_seed(&self) -> Option<&Value> {
                Some(&self.1)
            }
            fn emit_event(&mut self, _ch: &str, _p: Value) {}
            fn read_secret(&self, a: &str) -> Result<Option<String>, String> {
                Ok(self.2.get(a).cloned())
            }
            fn write_secret(&mut self, _a: &str, _s: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _a: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _s: &str, _m: &str) {}
        }
        let mut rhost = ScopedTransferReader(
            host.dir.clone(),
            json!({ "accountId": "src", "messageId": "m1" }),
            host.secrets.clone(),
        );
        // Reader rejects folder-creation/management channels and cross-account listProviderFolders.
        let bad_create = dispatch(
            &mut rhost,
            "mail:createProviderFolder",
            &json!({ "accountId": "src", "name": "New" }),
        )
        .unwrap();
        assert_eq!(bad_create["value"]["error"]["code"], "invalid");
        let cross_list = dispatch(
            &mut rhost,
            "mail:listProviderFolders",
            &json!({ "accountId": "dst" }),
        )
        .unwrap();
        assert_eq!(cross_list["value"]["error"]["code"], "invalid");
        let ok_list = dispatch(
            &mut rhost,
            "mail:listProviderFolders",
            &json!({ "accountId": "src" }),
        )
        .unwrap();
        assert_eq!(ok_list["value"]["success"], true, "{ok_list}");
        assert_eq!(ok_list["value"]["data"]["api"], true);
        // Reader keeps crossMailboxCopy/Move strictly Window::Main-only (ADR 2026-12-08).
        for blocked_ch in ["mail:crossMailboxCopy", "mail:crossMailboxMove"] {
            let blocked_res = dispatch(
                &mut rhost,
                blocked_ch,
                &json!({ "action": "destinations", "items": [{ "emailId": "m1", "accountId": "src" }], "destinationAccountId": "dst" }),
            )
            .unwrap();
            assert_eq!(blocked_res["value"]["error"]["code"], "invalid");
        }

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
        let (port, _, _, _) = spawn_transfer_mock(drop_trash);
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

    static LOOPBACK_ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(val: &str) -> Self {
            let prev = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON").ok();
            std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", val);
            Self { prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", v),
                None => std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON"),
            }
        }
    }

    #[derive(Clone)]
    struct RecordedReq {
        method: String,
        path: String,
        body: Value,
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() >= 64 * 1024 {
                return None;
            }
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };

        let header_str = String::from_utf8_lossy(&buf[..header_end]);
        let req_line = header_str.lines().next()?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();

        let content_length = header_str
            .lines()
            .skip(1)
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case("content-length") {
                    val.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0)
            .min(1024 * 1024);

        let body_start = header_end + 4;
        while buf.len() < body_start + content_length {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        let body_end = (body_start + content_length).min(buf.len());
        Some((method, path, buf[body_start..body_end].to_vec()))
    }

    fn spawn_gmail_crud_loopback() -> (u16, Arc<Mutex<Vec<RecordedReq>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
        let labels: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(vec![
            ("INBOX".into(), "INBOX".into(), "system".into()),
            ("Label_Projects".into(), "Projects".into(), "user".into()),
            (
                "Label_Travel".into(),
                "Projects/Travel".into(),
                "user".into(),
            ),
            ("Label_Archive".into(), "Archive".into(), "user".into()),
        ]));
        let reqs_c = requests.clone();
        let labels_c = labels.clone();
        let seq = Arc::new(AtomicUsize::new(1));

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let Some((method, path, body_bytes)) = read_http_request(&mut stream) else {
                    continue;
                };
                let body_val: Value = if body_bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
                };
                reqs_c.lock().unwrap().push(RecordedReq {
                    method: method.clone(),
                    path: path.clone(),
                    body: body_val.clone(),
                });

                let reply_json = |code: &str, body: Value| -> Vec<u8> {
                    let s = body.to_string();
                    format!(
                        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        s.len(),
                        s
                    )
                    .into_bytes()
                };

                if method == "GET" && path == "/gmail/v1/users/me/labels" {
                    let arr: Vec<Value> = labels_c
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(id, name, kind)| json!({ "id": id, "name": name, "type": kind }))
                        .collect();
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "labels": arr })));
                } else if method == "POST" && path == "/gmail/v1/users/me/labels" {
                    let name = body_val["name"].as_str().unwrap_or("NewLabel").to_string();
                    let id = format!("Label_new_{}", seq.fetch_add(1, Ordering::SeqCst));
                    labels_c
                        .lock()
                        .unwrap()
                        .push((id.clone(), name.clone(), "user".into()));
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": id, "name": name, "type": "user" }),
                    ));
                } else if method == "PATCH" && path.starts_with("/gmail/v1/users/me/labels/") {
                    let id = path.trim_start_matches("/gmail/v1/users/me/labels/");
                    let next_name = body_val["name"].as_str().unwrap_or("").to_string();
                    let mut guard = labels_c.lock().unwrap();
                    if let Some(entry) = guard.iter_mut().find(|(lid, _, _)| lid == id) {
                        entry.1 = next_name.clone();
                        let _ = stream.write_all(&reply_json(
                            "200 OK",
                            json!({ "id": id, "name": next_name, "type": "user" }),
                        ));
                    } else {
                        let _ = stream
                            .write_all(&reply_json("404 Not Found", json!({ "error": "missing" })));
                    }
                } else if method == "DELETE" && path.starts_with("/gmail/v1/users/me/labels/") {
                    let id = path.trim_start_matches("/gmail/v1/users/me/labels/");
                    let mut guard = labels_c.lock().unwrap();
                    let before = guard.len();
                    guard.retain(|(lid, _, _)| lid != id);
                    if guard.len() < before {
                        let _ = stream.write_all(&reply_json("204 No Content", json!({})));
                    } else {
                        let _ = stream
                            .write_all(&reply_json("404 Not Found", json!({ "error": "missing" })));
                    }
                } else if method == "POST" && path == "/gmail/v1/users/me/messages/g1/modify" {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "g1", "labelIds": ["INBOX", "Label_Projects"] }),
                    ));
                } else {
                    let _ = stream.write_all(&reply_json(
                        "404 Not Found",
                        json!({ "error": "not found" }),
                    ));
                }
            }
        });
        (port, requests)
    }

    #[test]
    fn gmail_default_users_me_base_url_provider_crud_move_and_add_label_projection() {
        let _lock = LOOPBACK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (port, reqs) = spawn_gmail_crud_loopback();
        let _env = EnvGuard::set(&json!({ "gmailPort": port }).to_string());

        let mut host = TestHost::new("gmail-crud-users-me");
        // Omit apiBaseUrl so production default /gmail/v1/users/me routing is exercised.
        host.secrets.insert(
            "src".into(),
            json!({ "accessToken": "tok-live" }).to_string(),
        );

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN unread INTEGER DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER DEFAULT 0;
             UPDATE folders SET provider_id = 'INBOX', unread = 1, total = 1 WHERE account_id = 'src' AND path = 'INBOX';
             UPDATE folders SET provider_id = 'Label_Projects', unread = 0, total = 0 WHERE account_id = 'src' AND path = 'Projects';
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total)
                VALUES ('src', 'Projects/Travel', 'Projects/Travel', '', 'Label_Travel', 1, 1),
                       ('src', 'Archive', 'Archive', '', 'Label_Archive', 0, 0);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred)
                VALUES ('m_travel', 'src', 'Projects/Travel', 102, 1, '<t@example>', 'gt', 1, 0);",
        )
        .unwrap();
        drop(conn);

        // 1. listProviderFolders hits /gmail/v1/users/me/labels
        let listed = dispatch(
            &mut host,
            "mail:listProviderFolders",
            &json!({ "accountId": "src" }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true, "{listed}");

        // 2. createProviderFolder nested under Label_Projects sends name="Projects/NewSub" without parentId & syncs SQLite
        let created = dispatch(
            &mut host,
            "mail:createProviderFolder",
            &json!({ "accountId": "src", "name": "NewSub", "parentId": "Label_Projects" }),
        )
        .unwrap();
        assert_eq!(created["value"]["success"], true, "{created}");
        assert_eq!(created["value"]["data"]["name"], "Projects/NewSub");

        // 3. renameProviderFolder renames & updates SQLite folders
        let renamed = dispatch(
            &mut host,
            "mail:renameProviderFolder",
            &json!({ "accountId": "src", "folderId": "Label_Archive", "name": "Vault" }),
        )
        .unwrap();
        assert_eq!(renamed["value"]["success"], true, "{renamed}");

        // 4. moveProviderFolder moves Projects (+ child Projects/Travel) under Vault via PATCH /labels/{id}
        let moved = dispatch(
            &mut host,
            "mail:moveProviderFolder",
            &json!({ "accountId": "src", "folderId": "Label_Projects", "destinationId": "Label_Archive" }),
        )
        .unwrap();
        assert_eq!(moved["value"]["success"], true, "{moved}");
        assert_eq!(moved["value"]["data"]["name"], "Vault/Projects");

        // 5. modifyMessageLabels adding Label_Projects projects message into Projects (now Vault/Projects) and updates counts
        let labeled = dispatch(
            &mut host,
            "mail:modifyMessageLabels",
            &json!({ "accountId": "src", "emailId": "m1", "addLabelIds": ["Label_Projects"] }),
        )
        .unwrap();
        assert_eq!(labeled["value"]["success"], true, "{labeled}");

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let has_newsub: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'src' AND path = 'Vault/Projects/NewSub'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_newsub, 1);

        let moved_child_msg: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'src' AND folder_path = 'Vault/Projects/Travel' AND id = 'm_travel'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(moved_child_msg, 1);

        let (vp_unread, vp_total): (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'src' AND path = 'Vault/Projects'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((vp_unread, vp_total), (1, 1));

        let recorded = reqs.lock().unwrap();
        assert!(recorded
            .iter()
            .all(|r| r.path.starts_with("/gmail/v1/users/me/")));
        assert!(recorded.iter().any(|r| r.method == "POST"
            && r.path == "/gmail/v1/users/me/labels"
            && r.body["name"] == "Projects/NewSub"
            && r.body.get("parentId").is_none()));
        assert!(recorded.iter().any(|r| r.method == "PATCH"
            && r.path == "/gmail/v1/users/me/labels/Label_Projects"
            && r.body["name"] == "Vault/Projects"));
        assert!(recorded.iter().any(|r| r.method == "PATCH"
            && r.path == "/gmail/v1/users/me/labels/Label_Travel"
            && r.body["name"] == "Vault/Projects/Travel"));
        assert!(!recorded.iter().any(|r| r.path.ends_with("/move")));
    }

    #[test]
    fn folder_management_contract_create_grace_timer_undo_and_provider_id_delete() {
        let _lock = LOOPBACK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (port, reqs) = spawn_gmail_crud_loopback();
        let env = EnvGuard::set(&json!({ "gmailPort": port, "folderGraceMs": 80 }).to_string());

        let mut host = TestHost::new("fm-contract-grace");
        host.secrets.insert(
            "src".into(),
            json!({ "accessToken": "tok-live" }).to_string(),
        );

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "UPDATE folders SET provider_id = 'INBOX' WHERE account_id = 'src' AND path = 'INBOX';
             UPDATE folders SET provider_id = 'Label_Projects' WHERE account_id = 'src' AND path = 'Projects';
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
                VALUES ('src', 'Archive', 'Archive', '', 'Label_Archive');
             INSERT INTO gmail_messages (account_id, provider_id, labels_json)
                VALUES ('src', 'g1', '[\"INBOX\",\"Label_Projects\",\"Label_Archive\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred)
                VALUES ('m1-proj', 'src', 'Projects', 103, 1, '<m1@example>', 'g1', 1, 0);",
        )
        .unwrap();
        drop(conn);

        // 1. list exposes backend, canCreate, recoveryAvailable, operations, and Gmail id=provider_id / deletion
        let fm_list = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "list", "accountId": "src", "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(fm_list["value"]["success"], true, "{fm_list}");
        let list_data = &fm_list["value"]["data"];
        assert_eq!(list_data["backend"], "gmail");
        assert_eq!(list_data["canCreate"], true);
        assert_eq!(list_data["recoveryAvailable"], true);
        let proj_item = list_data["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "Label_Projects")
            .expect("Gmail folder item must expose provider_id as id");
        assert_eq!(proj_item["name"], "Projects");
        assert_eq!(proj_item["deletion"]["enabled"], true);
        assert_eq!(proj_item["deletion"]["mode"], "label-grace");

        // 2. Root review for create (without folderId) succeeds with parentName="Top level" & create writes Gmail + SQLite
        let root_rev = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "review", "accountId": "src", "intent": "create", "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(root_rev["value"]["success"], true, "{root_rev}");
        assert_eq!(root_rev["value"]["data"]["parentName"], "Top level");
        let create_rev_id = root_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let fm_created = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "create", "accountId": "src", "reviewId": create_rev_id, "name": "Clients", "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(fm_created["value"]["success"], true, "{fm_created}");
        assert_eq!(fm_created["value"]["data"]["path"], "Clients");
        let clients_pid = fm_created["value"]["data"]["id"]
            .as_str()
            .expect("created Clients label must return provider_id")
            .to_string();
        assert!(!clients_pid.is_empty());

        // 3. delete(commitNow:true) targets DELETE /labels/Label_Projects and cleans SQLite folders, label messages, & gmail_messages
        let del_rev = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "review", "accountId": "src", "intent": "delete", "folderId": "Label_Projects", "expectedEpoch": 0 }),
        )
        .unwrap();
        let del_rev_id = del_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let del_commit = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "delete", "accountId": "src", "reviewId": del_rev_id, "confirmation": "confirm", "commitNow": true, "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(del_commit["value"]["success"], true, "{del_commit}");
        assert_eq!(del_commit["value"]["data"]["phase"], "deleted");

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let proj_folders: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'src' AND path = 'Projects'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(proj_folders, 0);
        let proj_msgs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'src' AND folder_path = 'Projects'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(proj_msgs, 0);
        let inbox_msgs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'src' AND folder_path = 'INBOX' AND id = 'm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            inbox_msgs, 1,
            "INBOX message must stay when label is deleted"
        );
        let labels_after: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'src' AND provider_id = 'g1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(labels_after, "[\"INBOX\",\"Label_Archive\"]");
        drop(conn);

        // 4. Grace timer auto-commits after graceMs when not undone, and undo cancels cleanly before graceMs
        let arch_rev = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "review", "accountId": "src", "intent": "delete", "folderId": "Label_Archive", "expectedEpoch": 0 }),
        )
        .unwrap();
        let arch_rev_id = arch_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let arch_del = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "delete", "accountId": "src", "reviewId": arch_rev_id, "confirmation": "confirm", "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(arch_del["value"]["data"]["phase"], "pending");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut arch_phase = String::new();
        while std::time::Instant::now() < deadline {
            let ops_after = dispatch(
                &mut host,
                "mail:folderManagement",
                &json!({ "action": "operations", "accountId": "src", "expectedEpoch": 0 }),
            )
            .unwrap();
            arch_phase = ops_after["value"]["data"]["operations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["sourceId"] == "Label_Archive")
                .and_then(|o| o["phase"].as_str())
                .unwrap_or("")
                .to_string();
            if arch_phase == "deleted" {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(40));
        }
        assert_eq!(arch_phase, "deleted");

        // Undo before graceMs prevents DELETE on Clients (use generous 5000ms grace to avoid timer race).
        drop(env);
        let _env_undo =
            EnvGuard::set(&json!({ "gmailPort": port, "folderGraceMs": 5000 }).to_string());
        let cli_rev = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "review", "accountId": "src", "intent": "delete", "folderId": "Clients", "expectedEpoch": 0 }),
        )
        .unwrap();
        let cli_rev_id = cli_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let cli_del = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "delete", "accountId": "src", "reviewId": cli_rev_id, "confirmation": "confirm", "expectedEpoch": 0 }),
        )
        .unwrap();
        let cli_op_id = cli_del["value"]["data"]["id"].as_str().unwrap().to_string();
        let undo_res = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "undo", "accountId": "src", "operationId": cli_op_id, "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(undo_res["value"]["data"]["cancelled"], true);
        thread::sleep(std::time::Duration::from_millis(140));

        let recorded = reqs.lock().unwrap();
        assert!(recorded
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/gmail/v1/users/me/labels/Label_Projects"));
        assert!(recorded
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/gmail/v1/users/me/labels/Label_Archive"));
        let clients_delete_path = format!("/gmail/v1/users/me/labels/{clients_pid}");
        assert!(!recorded.iter().any(|r| r.method == "DELETE"
            && (r.path == clients_delete_path || r.path.ends_with("/Clients"))));
    }

    struct LoopbackGuard;
    impl LoopbackGuard {
        fn set(val: Value) -> Self {
            crate::ops::set_test_loopback(Some(val));
            Self
        }
    }
    impl Drop for LoopbackGuard {
        fn drop(&mut self) {
            crate::ops::set_test_loopback(None);
        }
    }

    #[test]
    fn loopback_gmail_move_removes_only_source_label_preserves_all_mail_and_blocks_special_views() {
        let raw_eml = b"From: Client <client@example.invalid>\r\nSubject: Contract\r\nMessage-ID: <c1@example.invalid>\r\nDate: Tue, 08 Dec 2026 10:00:00 +0000\r\n\r\nSigned PDF\r\n";
        let raw_b64 = {
            const T: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::new();
            let mut i = 0;
            while i + 3 <= raw_eml.len() {
                let n = ((raw_eml[i] as u32) << 16)
                    | ((raw_eml[i + 1] as u32) << 8)
                    | (raw_eml[i + 2] as u32);
                out.push(T[((n >> 18) & 63) as usize] as char);
                out.push(T[((n >> 12) & 63) as usize] as char);
                out.push(T[((n >> 6) & 63) as usize] as char);
                out.push(T[(n & 63) as usize] as char);
                i += 3;
            }
            if i + 1 == raw_eml.len() {
                let n = (raw_eml[i] as u32) << 16;
                out.push(T[((n >> 18) & 63) as usize] as char);
                out.push(T[((n >> 12) & 63) as usize] as char);
            } else if i + 2 == raw_eml.len() {
                let n = ((raw_eml[i] as u32) << 16) | ((raw_eml[i + 1] as u32) << 8);
                out.push(T[((n >> 18) & 63) as usize] as char);
                out.push(T[((n >> 12) & 63) as usize] as char);
                out.push(T[((n >> 6) & 63) as usize] as char);
            }
            out
        };

        let trash_calls = Arc::new(AtomicUsize::new(0));
        let trash_c = trash_calls.clone();
        let src_labels: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![
            "INBOX".into(),
            "Label_Clients".into(),
            "UNREAD".into(),
        ]));
        let src_labels_srv = src_labels.clone();
        type ImportedRawState = Option<(String, Vec<String>)>;
        let imported_raw: Arc<Mutex<ImportedRawState>> = Arc::new(Mutex::new(None));
        let imp_srv = imported_raw.clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Some((method, path, body_bytes)) = read_http_request(&mut stream) else {
                    continue;
                };
                let body_val: Value = if body_bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
                };
                let reply_json = |code: &str, body: Value| -> Vec<u8> {
                    let s = body.to_string();
                    format!(
                        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        s.len(),
                        s
                    )
                    .into_bytes()
                };
                if path.contains("/trash") {
                    trash_c.fetch_add(1, Ordering::SeqCst);
                }
                if method == "GET" && path == "/gmail/v1/users/me/messages/gm-src-1?format=raw" {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-src-1", "raw": raw_b64 }),
                    ));
                } else if method == "POST" && path.starts_with("/gmail/v1/users/me/messages/import")
                {
                    let raw_s = body_val["raw"].as_str().unwrap_or("").to_string();
                    let lbls: Vec<String> = body_val["labelIds"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    *imp_srv.lock().unwrap() = Some((raw_s, lbls));
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": "gm-dst-1" })));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-dst-1?format=raw"
                {
                    let raw_s = imp_srv
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|x| x.0.clone())
                        .unwrap_or_default();
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-dst-1", "raw": raw_s }),
                    ));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-dst-1?format=metadata"
                {
                    let lbls = imp_srv
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|x| x.1.clone())
                        .unwrap_or_default();
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-dst-1", "labelIds": lbls }),
                    ));
                } else if method == "POST" && path == "/gmail/v1/users/me/messages/gm-src-1/modify"
                {
                    let rem: Vec<String> = body_val["removeLabelIds"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    let mut guard = src_labels_srv.lock().unwrap();
                    guard.retain(|l| !rem.contains(l));
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-src-1", "labelIds": *guard }),
                    ));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-src-1?format=metadata"
                {
                    let guard = src_labels_srv.lock().unwrap().clone();
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-src-1", "labelIds": guard }),
                    ));
                } else {
                    let _ = stream.write_all(&reply_json(
                        "404 Not Found",
                        json!({ "error": "not found" }),
                    ));
                }
            }
        });

        let _guard = LoopbackGuard::set(json!({ "gmailPort": port, "destGmailPort": port }));
        let mut host = TestHost::new("gmail-unlabel-contract");
        host.secrets.insert(
            "g-src".into(),
            json!({ "accessToken": "tok-s" }).to_string(),
        );
        host.secrets.insert(
            "g-dst".into(),
            json!({ "accessToken": "tok-d" }).to_string(),
        );

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN unread INTEGER DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER DEFAULT 0;
             INSERT INTO accounts (id, email, profile, auth_kind, mail_transport)
               VALUES ('g-src', 'src@gmail.com', 'gmail', 'oauth2', 'gmail_api'),
                      ('g-dst', 'dst@gmail.com', 'gmail', 'oauth2', 'gmail_api');
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total)
               VALUES ('g-src', 'Clients', 'Clients', '', 'Label_Clients', 1, 1),
                      ('g-src', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1),
                      ('g-src', '[Gmail]/All Mail', 'All Mail', 'all', '__gmail_all__', 1, 1),
                      ('g-src', '[Gmail]/Sent Mail', 'Sent', 'sentitems', 'SENT', 0, 0),
                      ('g-dst', 'Archive', 'Archive', '', 'Label_Archive', 0, 0);
             INSERT INTO gmail_messages (account_id, provider_id, labels_json)
               VALUES ('g-src', 'gm-src-1', '[\"INBOX\",\"Label_Clients\",\"UNREAD\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred, raw_mime)
               VALUES ('m-clients', 'g-src', 'Clients', 10, 1, '<c1@example.invalid>', 'gm-src-1', 1, 0, NULL),
                      ('m-all', 'g-src', '[Gmail]/All Mail', 10, 1, '<c1@example.invalid>', 'gm-src-1', 1, 0, NULL),
                      ('m-inbox', 'g-src', 'INBOX', 10, 1, '<c1@example.invalid>', 'gm-src-1', 1, 0, NULL);",
        )
        .unwrap();
        drop(conn);

        // 1. All Mail source disables Move in capabilities and refuses Move review.
        let all_cap = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "capabilities", "items": [{ "emailId": "m-all", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        assert_eq!(all_cap["value"]["data"]["moveEnabled"], false);
        let all_rev = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "m-all", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        assert_eq!(all_rev["value"]["success"], false);

        // 2. Frontend contract: destinations + Copy review + copy + Move capabilities/review + unlabel move.
        let dest = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({
                "action": "destinations",
                "items": [{ "emailId": "m-clients", "accountId": "g-src" }],
                "contextOwners": [{ "emailId": "m-clients", "accountId": "g-src", "folderId": "Clients" }],
                "destinationAccountId": "g-dst",
                "destinationOwner": { "accountId": "g-dst" }
            }),
        )
        .unwrap();
        assert_eq!(dest["value"]["data"]["accountId"], "g-dst");
        assert_eq!(dest["value"]["data"]["copyEnabled"], true);
        assert!(dest["value"]["data"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "Archive" && f["enabled"] == true));

        let c_rev = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({
                "action": "review",
                "items": [{ "emailId": "m-clients", "accountId": "g-src" }],
                "destinationAccountId": "g-dst",
                "folderId": "Archive"
            }),
        )
        .unwrap();
        assert_eq!(c_rev["value"]["data"]["accountId"], "g-dst");
        assert_eq!(c_rev["value"]["data"]["folderId"], "Archive");
        assert_eq!(c_rev["value"]["data"]["sourceCount"], 1);
        let c_rev_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();

        let copy_res = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": c_rev_id, "emailId": "m-clients", "accountId": "g-src" }),
        )
        .unwrap();
        assert_eq!(copy_res["value"]["data"]["status"], "copied");
        assert_eq!(copy_res["value"]["data"]["sourceRetained"], true);
        let copy_receipt_id = copy_res["value"]["data"]["receiptId"]
            .as_str()
            .unwrap()
            .to_string();

        let m_cap = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "capabilities", "items": [{ "emailId": "m-clients", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        assert_eq!(m_cap["value"]["data"]["moveEnabled"], true);

        let m_rev = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "m-clients", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        assert_eq!(
            m_rev["value"]["data"]["entries"][0]["copyReceiptId"],
            copy_receipt_id
        );
        let m_rev_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();

        let move_res = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": m_rev_id, "emailId": "m-clients", "accountId": "g-src", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(move_res["value"]["data"]["status"], "moved");
        assert_eq!(move_res["value"]["data"]["sourceRemoved"], true);
        assert_eq!(move_res["value"]["data"]["sourceTrashed"], false);
        assert_eq!(move_res["value"]["data"]["sourceRetained"], false);
        assert_eq!(move_res["value"]["data"]["removedLabelId"], "Label_Clients");
        assert_eq!(trash_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            *src_labels.lock().unwrap(),
            vec!["INBOX".to_string(), "UNREAD".to_string()]
        );

        // Local mail.sqlite deleted ONLY 'm-clients', kept 'm-inbox' & 'm-all', updated labels_json & counts.
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let clients_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-clients'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let inbox_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-inbox'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let all_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-all'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels_after: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE provider_id = 'gm-src-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (clients_total, clients_unread): (i64, i64) = conn
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g-src' AND path = 'Clients'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((clients_left, inbox_left, all_left), (0, 1, 1));
        assert_eq!(labels_after, "[\"INBOX\",\"UNREAD\"]");
        assert_eq!((clients_total, clients_unread), (0, 0));
    }

    fn spawn_imap_loopback(caps: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        type StoredRawImap = Option<(Vec<u8>, String)>;
        let stored_raw: Arc<Mutex<StoredRawImap>> = Arc::new(Mutex::new(None));
        let log_c = log.clone();
        let raw_c = stored_raw.clone();

        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let _ = stream
                    .write_all(format!("* OK [CAPABILITY IMAP4rev1 {caps}] Ready\r\n").as_bytes());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    log_c.lock().unwrap().push(trimmed.clone());
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("M001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") || upper.starts_with("AUTHENTICATE XOAUTH2 ") {
                        let _ = stream.write_all(format!("{tag} OK AUTH completed\r\n").as_bytes());
                    } else if upper == "CAPABILITY" {
                        let _ = stream.write_all(format!("* CAPABILITY IMAP4rev1 {caps}\r\n{tag} OK CAPABILITY completed\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = stream.write_all(format!("* FLAGS (\\Seen \\Flagged)\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK [READ-WRITE] SELECT completed\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH 10 ") {
                        let msg =
                            b"From: old@example.invalid\r\nSubject: Legacy IMAP\r\n\r\nBody\r\n";
                        let _ = stream.write_all(format!("* 1 FETCH (UID 10 RFC822.SIZE {} FLAGS (\\Flagged) BODY[] {{{}}}\r\n", msg.len(), msg.len()).as_bytes());
                        let _ = stream.write_all(msg);
                        let _ = stream
                            .write_all(format!(")\r\n{tag} OK UID FETCH completed\r\n").as_bytes());
                    } else if upper.starts_with("APPEND ") {
                        let len = trimmed
                            .rsplit_once('{')
                            .and_then(|(_, r)| r.trim_end_matches('}').parse::<usize>().ok())
                            .unwrap_or(0);
                        let flags = trimmed
                            .split('(')
                            .nth(1)
                            .and_then(|s| s.split(')').next())
                            .unwrap_or("")
                            .to_string();
                        let _ = stream.write_all(b"+ Ready for literal data\r\n");
                        let mut buf = vec![0u8; len];
                        let _ = reader.read_exact(&mut buf);
                        let mut crlf = String::new();
                        let _ = reader.read_line(&mut crlf);
                        *raw_c.lock().unwrap() = Some((buf, flags));
                        let _ = stream.write_all(
                            format!("{tag} OK [APPENDUID 77 501] APPEND completed\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 501 ") {
                        let (msg, flags) = raw_c.lock().unwrap().clone().unwrap_or_default();
                        let _ = stream.write_all(format!("* 1 FETCH (UID 501 RFC822.SIZE {} FLAGS ({flags}) BODY[] {{{}}}\r\n", msg.len(), msg.len()).as_bytes());
                        let _ = stream.write_all(&msg);
                        let _ = stream
                            .write_all(format!(")\r\n{tag} OK UID FETCH completed\r\n").as_bytes());
                    } else if upper.starts_with("UID MOVE 10 ") {
                        let _ = stream.write_all(
                            format!("{tag} OK [COPYUID 77 10 901] UID MOVE completed\r\n")
                                .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = stream.write_all(
                            format!("* BYE\r\n{tag} OK LOGOUT completed\r\n").as_bytes(),
                        );
                        break;
                    } else {
                        let _ = stream.write_all(format!("{tag} BAD unsupported\r\n").as_bytes());
                    }
                }
            }
        });
        (port, log)
    }

    #[test]
    fn loopback_imap_copy_appenduid_readback_and_uid_move_without_expunge() {
        let (src_port, src_log) = spawn_imap_loopback("UIDPLUS MOVE");
        let (dst_port, dst_log) = spawn_imap_loopback("UIDPLUS MOVE");
        let (nomove_port, _) = spawn_imap_loopback("UIDPLUS");

        let _guard = LoopbackGuard::set(json!({ "imapPort": src_port, "destImapPort": dst_port }));
        let mut host = TestHost::new("imap-copy-move");
        host.secrets.insert("i-src".into(), "pw-src".into());
        host.secrets.insert("i-dst".into(), "pw-dst".into());
        host.secrets.insert("i-nomove".into(), "pw-nm".into());

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE accounts ADD COLUMN username TEXT;
             ALTER TABLE accounts ADD COLUMN imap_host TEXT;
             ALTER TABLE accounts ADD COLUMN imap_port INTEGER;
             ALTER TABLE accounts ADD COLUMN imap_tls INTEGER;
             ALTER TABLE folders ADD COLUMN unread INTEGER DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER DEFAULT 0;
             INSERT INTO accounts (id, email, username, profile, auth_kind, mail_transport, imap_host, imap_port, imap_tls)
               VALUES ('i-src', 's@imap.invalid', 's@imap.invalid', 'custom', 'password', 'imap', '127.0.0.1', 143, 0),
                      ('i-dst', 'd@imap.invalid', 'd@imap.invalid', 'custom', 'password', 'imap', '127.0.0.1', 143, 0),
                      ('i-nomove', 'n@imap.invalid', 'n@imap.invalid', 'custom', 'password', 'imap', '127.0.0.1', 143, 0);
             INSERT INTO folders (account_id, path, name, well_known, uid_validity, unread, total)
               VALUES ('i-src', 'Projects', 'Projects', '', 77, 1, 1),
                      ('i-src', 'Trash', 'Trash', 'deleteditems', 77, 0, 0),
                      ('i-dst', 'Archive', 'Archive', '', 77, 0, 0),
                      ('i-nomove', 'INBOX', 'Inbox', 'inbox', 77, 1, 1),
                      ('i-nomove', 'Trash', 'Trash', 'deleteditems', 77, 0, 0);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, unread, starred, raw_mime)
               VALUES ('im-1', 'i-src', 'Projects', 10, 77, '<im1@invalid>', 1, 1, NULL),
                      ('im-nm', 'i-nomove', 'INBOX', 10, 77, '<nm1@invalid>', 1, 0, NULL);",
        )
        .unwrap();
        drop(conn);

        // 1. IMAP source with MOVE capability succeeds in capabilities -> Copy APPENDUID + readback -> UID MOVE.
        let cap = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "capabilities", "items": [{ "emailId": "im-1", "accountId": "i-src" }], "destinationAccountId": "i-dst", "folderId": "Archive" }),
        )
        .unwrap();
        assert_eq!(cap["value"]["data"]["moveEnabled"], true);
        assert_eq!(cap["value"]["data"]["sourceBackend"], "imap");

        let c_rev = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "review", "items": [{ "emailId": "im-1", "accountId": "i-src" }], "destinationAccountId": "i-dst", "folderId": "Archive" }),
        )
        .unwrap();
        let c_rev_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let copy_res = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": c_rev_id, "emailId": "im-1", "accountId": "i-src" }),
        )
        .unwrap();
        assert_eq!(copy_res["value"]["data"]["status"], "copied", "{copy_res}");
        assert_eq!(copy_res["value"]["data"]["destination"]["uid"], 501);

        let m_rev = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "im-1", "accountId": "i-src" }], "destinationAccountId": "i-dst", "folderId": "Archive" }),
        )
        .unwrap();
        let m_rev_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let move_res = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": m_rev_id, "emailId": "im-1", "accountId": "i-src", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(move_res["value"]["data"]["status"], "moved", "{move_res}");
        assert_eq!(move_res["value"]["data"]["sourceRemoved"], true);
        assert_eq!(move_res["value"]["data"]["sourceTrashed"], true);

        let verify_conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let moved_count: i64 = verify_conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'im-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            moved_count, 0,
            "moved source row must be deleted instead of leaving a uid=0 orphan in Trash"
        );
        let orphan_count: i64 = verify_conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE uid = 0 OR uid_validity = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_count, 0, "must not leave uid=0/uid_validity=0 orphans");
        drop(verify_conn);

        let src_cmds = src_log.lock().unwrap();
        assert!(src_cmds.iter().any(|c| c.contains("UID MOVE 10 \"Trash\"")));
        assert!(!src_cmds.iter().any(|c| c.contains("EXPUNGE")));
        let dst_cmds = dst_log.lock().unwrap();
        assert!(dst_cmds.iter().any(|c| c.contains("APPEND \"Archive\"")));
        assert!(dst_cmds.iter().any(|c| c.contains("UID FETCH 501")));

        // 2. IMAP server lacking RFC 6851 MOVE disables Move without EXPUNGE fallback.
        drop(_guard);
        let _guard2 =
            LoopbackGuard::set(json!({ "imapPort": nomove_port, "destImapPort": dst_port }));
        let nm_cap = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "capabilities", "items": [{ "emailId": "im-nm", "accountId": "i-nomove" }], "destinationAccountId": "i-dst", "folderId": "Archive" }),
        )
        .unwrap();
        assert_eq!(nm_cap["value"]["data"]["moveEnabled"], false);
        assert!(nm_cap["value"]["data"]["moveReason"]
            .as_str()
            .unwrap()
            .contains("RFC 6851 MOVE"));
    }

    #[test]
    fn external_tls_imap_requires_injected_transport_and_supports_copy_move_oauth_and_readback_guards(
    ) {
        let (src_port, src_log) = spawn_imap_loopback("UIDPLUS MOVE AUTH=XOAUTH2");
        let (dst_port, dst_log) = spawn_imap_loopback("UIDPLUS MOVE");

        let mut host = TestHost::new("ext-tls-transport");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE accounts ADD COLUMN username TEXT;
             ALTER TABLE accounts ADD COLUMN imap_host TEXT;
             ALTER TABLE accounts ADD COLUMN imap_port INTEGER;
             ALTER TABLE accounts ADD COLUMN imap_tls INTEGER;
             ALTER TABLE folders ADD COLUMN unread INTEGER DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER DEFAULT 0;
             INSERT INTO accounts (id, email, username, profile, auth_kind, mail_transport, imap_host, imap_port, imap_tls)
               VALUES ('tls-src', 's@ext.example.test', 's@ext.example.test', 'outlook', 'oauth2', 'imap', 'imap.source.example.test', 993, 1),
                      ('tls-dst', 'd@ext.example.test', 'd@ext.example.test', 'custom', 'password', 'imap', 'imap.dest.example.test', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, uid_validity, unread, total)
               VALUES ('tls-src', 'Projects', 'Projects', '', 77, 1, 1),
                      ('tls-src', 'Trash', 'Trash', 'deleteditems', 77, 0, 0),
                      ('tls-dst', 'Archive', 'Archive', '', 77, 0, 0);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, unread, starred, raw_mime)
               VALUES ('tm-1', 'tls-src', 'Projects', 10, 77, '<tm1@invalid>', 1, 1, NULL);",
        )
        .unwrap();
        drop(conn);

        // 1. Without injected TLS transport, standalone dispatch fails closed with imap_tls_unsupported.
        let un_dest = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "destinations", "items": [{ "emailId": "tm-1", "accountId": "tls-src" }], "destinationAccountId": "tls-dst" }),
        )
        .unwrap();
        assert_eq!(un_dest["value"]["data"]["copyEnabled"], false);
        assert!(un_dest["value"]["data"]["copyReason"]
            .as_str()
            .unwrap()
            .contains("mail-engine TLS"));

        // 2. With injected CrossMailboxImapTransport, Window::Main routes external imap_tls=true cleanly.
        struct MockTlsTransport {
            src_port: u16,
            dst_port: u16,
            seen_tls_hosts: Vec<(String, u16, bool, bool)>,
        }
        impl CrossMailboxImapTransport for MockTlsTransport {
            fn connect_imap(
                &mut self,
                req: &ImapConnectRequest,
            ) -> Result<ImapStreamSession, OpError> {
                assert!(req.imap_tls);
                self.seen_tls_hosts.push((
                    req.imap_host.clone(),
                    req.imap_port,
                    req.is_dest,
                    req.force_oauth_refresh,
                ));
                let port = if req.is_dest {
                    self.dst_port
                } else {
                    self.src_port
                };
                let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                let cred = if req.auth_kind == "oauth2" {
                    "tok-tls-oauth".to_string()
                } else {
                    "pw-tls-dest".to_string()
                };
                Ok(ImapStreamSession {
                    stream: Box::new(stream),
                    credential: cred,
                    can_retry_oauth: req.auth_kind == "oauth2",
                })
            }
        }
        let mut transport = MockTlsTransport {
            src_port,
            dst_port,
            seen_tls_hosts: Vec::new(),
        };

        // Non-Main windows must remain rejected by dispatch_cross_mailbox_with_transport.
        struct ScopedLiveReader(PathBuf, Option<Value>, Window);
        impl SpokeHost for ScopedLiveReader {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.0)
            }
            fn window(&self) -> Window {
                self.2
            }
            fn reader_seed(&self) -> Option<&Value> {
                self.1.as_ref()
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
        let mut compose_host = ScopedLiveReader(host.dir.clone(), None, Window::Compose);
        assert!(dispatch_cross_mailbox_with_transport(
            &mut compose_host,
            "mail:crossMailboxCopy",
            &json!({}),
            &mut transport,
        )
        .is_none());

        let mut bound_reader = ScopedLiveReader(
            host.dir.clone(),
            Some(json!({ "accountId": "tls-src", "messageId": "tm-1" })),
            Window::Reader,
        );
        for blocked_ch in ["mail:crossMailboxCopy", "mail:crossMailboxMove"] {
            assert!(dispatch_cross_mailbox_with_transport(
                &mut bound_reader,
                blocked_ch,
                &json!({ "action": "destinations", "items": [{ "emailId": "tm-1", "accountId": "tls-src" }], "destinationAccountId": "tls-dst" }),
                &mut transport,
            )
            .is_none());
        }

        let dest = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "destinations", "items": [{ "emailId": "tm-1", "accountId": "tls-src" }], "destinationAccountId": "tls-dst" }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(dest["value"]["data"]["copyEnabled"], true, "{dest}");

        let c_rev = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "review", "items": [{ "emailId": "tm-1", "accountId": "tls-src" }], "destinationAccountId": "tls-dst", "folderId": "Archive" }),
            &mut transport,
        )
        .unwrap();
        let c_rev_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let copy_res = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": c_rev_id, "emailId": "tm-1", "accountId": "tls-src" }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(copy_res["value"]["data"]["status"], "copied", "{copy_res}");
        assert_eq!(copy_res["value"]["data"]["destination"]["uid"], 501);

        let m_rev = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "tm-1", "accountId": "tls-src" }], "destinationAccountId": "tls-dst", "folderId": "Archive" }),
            &mut transport,
        )
        .unwrap();
        let m_rev_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let move_res = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": m_rev_id, "emailId": "tm-1", "accountId": "tls-src", "confirmed": true }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(move_res["value"]["data"]["status"], "moved", "{move_res}");
        assert_eq!(move_res["value"]["data"]["sourceRemoved"], true);
        assert_eq!(move_res["value"]["data"]["sourceTrashed"], true);

        let verify_conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let moved_count: i64 = verify_conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'tm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            moved_count, 0,
            "moved source row must be deleted instead of leaving a uid=0 orphan in Trash"
        );
        let orphan_count: i64 = verify_conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE uid = 0 OR uid_validity = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_count, 0, "must not leave uid=0/uid_validity=0 orphans");
        drop(verify_conn);

        assert!(transport
            .seen_tls_hosts
            .iter()
            .any(|(h, p, is_d, _)| h == "imap.source.example.test" && *p == 993 && !is_d));
        assert!(transport
            .seen_tls_hosts
            .iter()
            .any(|(h, p, is_d, _)| h == "imap.dest.example.test" && *p == 993 && *is_d));
        let src_cmds = src_log.lock().unwrap();
        assert!(src_cmds.iter().any(|c| c.contains("AUTHENTICATE XOAUTH2")));
        assert!(src_cmds.iter().any(|c| c.contains("UID MOVE 10 \"Trash\"")));
        assert!(!src_cmds.iter().any(|c| c.contains("EXPUNGE")));
        let dst_cmds = dst_log.lock().unwrap();
        assert!(dst_cmds.iter().any(|c| c.contains("APPEND \"Archive\"")));
        assert!(dst_cmds.iter().any(|c| c.contains("UID FETCH 501")));
    }

    #[test]
    fn external_tls_imap_oauth_retry_crlf_guard_and_readback_failure_keep_source_intact() {
        // Server rejects first XOAUTH2 attempt with "+ <base64>" then accepts refreshed token;
        // destination tampers readback bytes so Copy ends in Unknown and Move refuses to remove source.
        let src_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let src_port = src_listener.local_addr().unwrap().port();
        let auth_attempts = Arc::new(AtomicUsize::new(0));
        let auth_c = auth_attempts.clone();
        let move_called = Arc::new(AtomicUsize::new(0));
        let move_c = move_called.clone();
        thread::spawn(move || {
            for mut stream in src_listener.incoming().flatten() {
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let _ =
                    stream.write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=XOAUTH2 MOVE] Ready\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("M001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("AUTHENTICATE XOAUTH2 ") {
                        let attempt = auth_c.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            let _ = stream.write_all(b"+ eyJzdGF0dXMiOiI0MDAifQ==\r\n");
                            let mut cont_ack = String::new();
                            let _ = reader.read_line(&mut cont_ack);
                            let _ = stream.write_all(
                                format!("{tag} NO [AUTHENTICATIONFAILED] expired\r\n").as_bytes(),
                            );
                        } else {
                            let _ = stream.write_all(format!("{tag} OK AUTH\r\n").as_bytes());
                        }
                    } else if upper.starts_with("SELECT ") {
                        let _ = stream.write_all(
                            format!("* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 10 ") {
                        let msg = b"From: a@ext.invalid\r\nSubject: Hi\r\n\r\nBody\r\n";
                        let _ = stream.write_all(
                            format!(
                                "* 1 FETCH (UID 10 RFC822.SIZE {} FLAGS () BODY[] {{{}}}\r\n",
                                msg.len(),
                                msg.len()
                            )
                            .as_bytes(),
                        );
                        let _ = stream.write_all(msg);
                        let _ = stream
                            .write_all(format!(")\r\n{tag} OK UID FETCH completed\r\n").as_bytes());
                    } else if upper.starts_with("UID MOVE ") {
                        move_c.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(format!("{tag} OK UID MOVE\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ =
                            stream.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                }
            }
        });

        let dst_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dst_port = dst_listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in dst_listener.incoming().flatten() {
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 UIDPLUS] Ready\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("M001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = stream.write_all(
                            format!("* OK [UIDVALIDITY 88] ok\r\n{tag} OK SELECT\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("APPEND ") {
                        let len = trimmed
                            .rsplit_once('{')
                            .and_then(|(_, r)| r.trim_end_matches('}').parse::<usize>().ok())
                            .unwrap_or(0);
                        let _ = stream.write_all(b"+ Ready\r\n");
                        let mut buf = vec![0u8; len];
                        let _ = reader.read_exact(&mut buf);
                        let mut crlf = String::new();
                        let _ = reader.read_line(&mut crlf);
                        let _ = stream.write_all(
                            format!("{tag} OK [APPENDUID 88 601] APPEND\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 601 ") {
                        let tampered = b"From: a@ext.invalid\r\nSubject: Tampered\r\n\r\nBad\r\n";
                        let _ = stream.write_all(
                            format!(
                                "* 1 FETCH (UID 601 RFC822.SIZE {} FLAGS () BODY[] {{{}}}\r\n",
                                tampered.len(),
                                tampered.len()
                            )
                            .as_bytes(),
                        );
                        let _ = stream.write_all(tampered);
                        let _ = stream
                            .write_all(format!(")\r\n{tag} OK UID FETCH completed\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ =
                            stream.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                }
            }
        });

        let mut host = TestHost::new("ext-tls-oauth-readback");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE accounts ADD COLUMN username TEXT;
             ALTER TABLE accounts ADD COLUMN imap_host TEXT;
             ALTER TABLE accounts ADD COLUMN imap_port INTEGER;
             ALTER TABLE accounts ADD COLUMN imap_tls INTEGER;
             INSERT INTO accounts (id, email, username, profile, auth_kind, mail_transport, imap_host, imap_port, imap_tls)
               VALUES ('oa-src', 'o@outlook.com', 'o@outlook.com', 'outlook', 'oauth2', 'imap', 'outlook.office365.com', 993, 1),
                      ('tls-dst', 'd@ext.example.test', 'd@ext.example.test', 'custom', 'password', 'imap', 'imap.dest.example.test', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, uid_validity)
               VALUES ('oa-src', 'INBOX', 'Inbox', 'inbox', 77),
                      ('oa-src', 'Bad\r\nFolder', 'Bad', '', 77),
                      ('oa-src', 'Trash', 'Trash', 'deleteditems', 77),
                      ('tls-dst', 'Archive', 'Archive', '', 88);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, unread, starred, raw_mime)
               VALUES ('m-ok', 'oa-src', 'INBOX', 10, 77, '<mok@invalid>', 1, 0, NULL),
                      ('m-crlf', 'oa-src', 'Bad\r\nFolder', 11, 77, '<mcrlf@invalid>', 1, 0, NULL);",
        )
        .unwrap();
        drop(conn);

        struct RetryTransport {
            src_port: u16,
            dst_port: u16,
            refresh_calls: usize,
        }
        impl CrossMailboxImapTransport for RetryTransport {
            fn connect_imap(
                &mut self,
                req: &ImapConnectRequest,
            ) -> Result<ImapStreamSession, OpError> {
                let port = if req.is_dest {
                    self.dst_port
                } else {
                    self.src_port
                };
                if req.force_oauth_refresh {
                    self.refresh_calls += 1;
                }
                let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                let cred = if req.auth_kind == "oauth2" {
                    if req.force_oauth_refresh {
                        "fresh-oauth".to_string()
                    } else {
                        "stale-oauth".to_string()
                    }
                } else {
                    "pw".to_string()
                };
                Ok(ImapStreamSession {
                    stream: Box::new(stream),
                    credential: cred,
                    can_retry_oauth: req.auth_kind == "oauth2" && !req.force_oauth_refresh,
                })
            }
        }
        let mut transport = RetryTransport {
            src_port,
            dst_port,
            refresh_calls: 0,
        };

        // CRLF folder_path is rejected before sending any IMAP bytes.
        let crlf_rev = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "review", "items": [{ "emailId": "m-crlf", "accountId": "oa-src" }], "destinationAccountId": "tls-dst", "folderId": "Archive" }),
            &mut transport,
        )
        .unwrap();
        let crlf_rev_id = crlf_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let crlf_copy = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": crlf_rev_id, "emailId": "m-crlf", "accountId": "oa-src" }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(crlf_copy["value"]["success"], false);
        assert_eq!(crlf_copy["value"]["error"]["code"], "invalid");

        // OAuth retry succeeds, destination readback mismatch returns status=unknown, and Move leaves source untouched.
        let c_rev = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "review", "items": [{ "emailId": "m-ok", "accountId": "oa-src" }], "destinationAccountId": "tls-dst", "folderId": "Archive" }),
            &mut transport,
        )
        .unwrap();
        let c_rev_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let copy_res = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": c_rev_id, "emailId": "m-ok", "accountId": "oa-src" }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(copy_res["value"]["data"]["status"], "unknown", "{copy_res}");
        assert_eq!(copy_res["value"]["data"]["sourceRetained"], true);
        assert_eq!(transport.refresh_calls, 1);
        assert!(auth_attempts.load(Ordering::SeqCst) >= 2);

        let m_rev = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "m-ok", "accountId": "oa-src" }], "destinationAccountId": "tls-dst", "folderId": "Archive" }),
            &mut transport,
        )
        .unwrap();
        let m_rev_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let move_res = dispatch_cross_mailbox_with_transport(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": m_rev_id, "emailId": "m-ok", "accountId": "oa-src", "confirmed": true }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(move_res["value"]["success"], false, "{move_res}");
        assert_eq!(move_called.load(Ordering::SeqCst), 0);
    }

    type GraphLoopbackHandle = (u16, Arc<Mutex<Vec<RecordedReq>>>, Arc<Mutex<Vec<Value>>>);

    fn spawn_graph_crud_loopback() -> GraphLoopbackHandle {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
        let lookup_results: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![
            json!({ "id": "graph-msg-1", "parentFolderId": "graph-inbox" }),
        ]));
        let reqs_c = requests.clone();
        let lookup_c = lookup_results.clone();
        let seq = Arc::new(AtomicUsize::new(1));

        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Some((method, path, body_bytes)) = read_http_request(&mut stream) else {
                    continue;
                };
                let body_val: Value = if body_bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
                };
                reqs_c.lock().unwrap().push(RecordedReq {
                    method: method.clone(),
                    path: path.clone(),
                    body: body_val.clone(),
                });

                let reply_json = |code: &str, body: Value| -> Vec<u8> {
                    let s = body.to_string();
                    format!(
                        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        s.len(),
                        s
                    )
                    .into_bytes()
                };

                if method == "GET" && path == "/v1.0/me/mailFolders" {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({
                            "value": [
                                { "id": "graph-inbox", "displayName": "Inbox", "wellKnownName": "inbox" },
                                { "id": "graph-proj", "displayName": "Projects" },
                                { "id": "graph-arch", "displayName": "Archive", "wellKnownName": "archive" }
                            ]
                        }),
                    ));
                } else if method == "POST" && path == "/v1.0/me/mailFolders" {
                    match body_val.get("displayName").and_then(Value::as_str) {
                        Some(name) if body_val.get("name").is_none() => {
                            let id = format!("graph-new-{}", seq.fetch_add(1, Ordering::SeqCst));
                            let _ = stream.write_all(&reply_json(
                                "201 Created",
                                json!({ "id": id, "displayName": name }),
                            ));
                        }
                        _ => {
                            let _ = stream.write_all(&reply_json(
                                "400 Bad Request",
                                json!({ "error": { "code": "ErrorInvalidRequest", "message": "displayName required" } }),
                            ));
                        }
                    }
                } else if method == "POST" && path == "/v1.0/me/mailFolders/graph-proj/childFolders"
                {
                    match body_val.get("displayName").and_then(Value::as_str) {
                        Some(name)
                            if body_val.get("name").is_none()
                                && body_val.get("parentId").is_none() =>
                        {
                            let id = format!("graph-child-{}", seq.fetch_add(1, Ordering::SeqCst));
                            let _ = stream.write_all(&reply_json(
                                "201 Created",
                                json!({ "id": id, "displayName": name, "parentFolderId": "graph-proj" }),
                            ));
                        }
                        _ => {
                            let _ = stream.write_all(&reply_json(
                                "400 Bad Request",
                                json!({ "error": { "code": "ErrorInvalidRequest", "message": "childFolders expects displayName only" } }),
                            ));
                        }
                    }
                } else if method == "PATCH" && path == "/v1.0/me/mailFolders/graph-proj" {
                    match body_val.get("displayName").and_then(Value::as_str) {
                        Some(name) if body_val.get("name").is_none() => {
                            let _ = stream.write_all(&reply_json(
                                "200 OK",
                                json!({ "id": "graph-proj", "displayName": name }),
                            ));
                        }
                        _ => {
                            let _ = stream.write_all(&reply_json(
                                "400 Bad Request",
                                json!({ "error": { "code": "ErrorInvalidRequest", "message": "displayName required" } }),
                            ));
                        }
                    }
                } else if method == "POST" && path == "/v1.0/me/mailFolders/graph-proj/move" {
                    let dest = body_val["destinationId"].as_str().unwrap_or("");
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "graph-proj", "displayName": "ActiveProjects", "parentFolderId": dest }),
                    ));
                } else if method == "GET" && path.starts_with("/v1.0/me/messages?") {
                    let vals = lookup_c.lock().unwrap().clone();
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "value": vals })));
                } else if method == "POST" && path == "/v1.0/me/messages/graph-msg-1/move" {
                    let dest = body_val["destinationId"].as_str().unwrap_or("");
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "graph-msg-moved-1", "parentFolderId": dest }),
                    ));
                } else {
                    let _ = stream.write_all(&reply_json(
                        "404 Not Found",
                        json!({ "error": "unexpected graph request", "method": method, "path": path }),
                    ));
                }
            }
        });
        (port, requests, lookup_results)
    }

    #[test]
    fn graph_default_v1_me_endpoints_display_name_token_isolation_and_message_move_zeroes_uid() {
        let _lock = LOOPBACK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (port, reqs, lookup_results) = spawn_graph_crud_loopback();
        let _env = EnvGuard::set(&json!({ "graphPort": port }).to_string());

        let mut host = TestHost::new("graph-z1-05");
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN unread INTEGER DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER DEFAULT 0;
             INSERT INTO accounts (id, email, profile, auth_kind, delimiter, mail_transport)
               VALUES ('ms-1', 'user@outlook.com', 'outlook', 'oauth2', '/', 'imap');
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total)
               VALUES ('ms-1', 'INBOX', 'Inbox', 'inbox', 'graph-inbox', 1, 1),
                      ('ms-1', 'Projects', 'Projects', '', 'graph-proj', 0, 0),
                      ('ms-1', 'Archive', 'Archive', 'archive', 'graph-arch', 0, 0);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, unread, starred)
               VALUES ('ms-m1', 'ms-1', 'INBOX', 42, 777, '<o''malley@example.invalid>', 1, 0);",
        )
        .unwrap();
        drop(conn);

        // 1. Primary IMAP/SMTP token (key = "ms-1") must NEVER be accepted for Microsoft Graph.
        host.secrets.insert(
            "ms-1".into(),
            json!({ "accessToken": "imap-primary-tok" }).to_string(),
        );
        let list_no_grant = dispatch(
            &mut host,
            "mail:listProviderFolders",
            &json!({ "accountId": "ms-1" }),
        )
        .unwrap();
        assert_eq!(list_no_grant["value"]["data"]["api"], false);
        assert_eq!(list_no_grant["value"]["data"]["reason"], "oauth_missing");

        let move_no_grant = dispatch(
            &mut host,
            "mail:moveProviderMessage",
            &json!({ "accountId": "ms-1", "emailId": "ms-m1", "destinationId": "graph-arch" }),
        )
        .unwrap();
        assert_eq!(move_no_grant["value"]["success"], false);
        assert_eq!(move_no_grant["value"]["error"]["code"], "oauth_missing");
        assert!(
            reqs.lock().unwrap().is_empty(),
            "Primary IMAP secret must never hit Graph endpoints"
        );

        // 2. Grant :bundle token -> list, create root, create child, rename all hit /v1.0/me with displayName.
        host.secrets.insert(
            "ms-1:bundle".into(),
            json!({ "accessToken": "graph-bundle-tok" }).to_string(),
        );

        let listed = dispatch(
            &mut host,
            "mail:listProviderFolders",
            &json!({ "accountId": "ms-1" }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true, "{listed}");
        assert_eq!(listed["value"]["data"]["api"], true);
        let proj_item = listed["value"]["data"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "graph-proj")
            .unwrap();
        assert_eq!(proj_item["name"], "Projects");
        assert_eq!(proj_item["editable"], true);

        let created_root = dispatch(
            &mut host,
            "mail:createProviderFolder",
            &json!({ "accountId": "ms-1", "name": "Clients", "parentId": "" }),
        )
        .unwrap();
        assert_eq!(created_root["value"]["success"], true, "{created_root}");

        let created_child = dispatch(
            &mut host,
            "mail:createProviderFolder",
            &json!({ "accountId": "ms-1", "name": "VIP", "parentId": "graph-proj" }),
        )
        .unwrap();
        assert_eq!(created_child["value"]["success"], true, "{created_child}");

        let renamed = dispatch(
            &mut host,
            "mail:renameProviderFolder",
            &json!({ "accountId": "ms-1", "folderId": "Projects", "name": "ActiveProjects" }),
        )
        .unwrap();
        assert_eq!(renamed["value"]["success"], true, "{renamed}");

        let sys_rename_denied = dispatch(
            &mut host,
            "mail:renameProviderFolder",
            &json!({ "accountId": "ms-1", "folderId": "Inbox", "name": "RenamedInbox" }),
        )
        .unwrap();
        assert_eq!(sys_rename_denied["value"]["success"], false);
        assert_eq!(sys_rename_denied["value"]["error"]["code"], "unsupported");

        let moved_folder = dispatch(
            &mut host,
            "mail:moveProviderFolder",
            &json!({ "accountId": "ms-1", "folderId": "graph-proj", "destinationId": "" }),
        )
        .unwrap();
        assert_eq!(moved_folder["value"]["success"], true, "{moved_folder}");

        // 3. Message move fail-closed on 0 matches and >1 matches.
        *lookup_results.lock().unwrap() = vec![];
        let zero_match = dispatch(
            &mut host,
            "mail:moveProviderMessage",
            &json!({ "accountId": "ms-1", "emailId": "ms-m1", "destinationId": "graph-arch" }),
        )
        .unwrap();
        assert_eq!(zero_match["value"]["success"], false);

        *lookup_results.lock().unwrap() = vec![
            json!({ "id": "graph-msg-1", "parentFolderId": "graph-inbox" }),
            json!({ "id": "graph-msg-2", "parentFolderId": "graph-inbox" }),
        ];
        let multi_match = dispatch(
            &mut host,
            "mail:moveProviderMessage",
            &json!({ "accountId": "ms-1", "emailId": "ms-m1", "destinationId": "graph-arch" }),
        )
        .unwrap();
        assert_eq!(multi_match["value"]["success"], false);

        // 4. Unique match resolves graph_id, calls POST /v1.0/me/messages/{id}/move, resolves local path "Archive", zeroes uid/uid_validity, updates counts.
        *lookup_results.lock().unwrap() =
            vec![json!({ "id": "graph-msg-1", "parentFolderId": "graph-inbox" })];
        let moved = dispatch(
            &mut host,
            "mail:moveProviderMessage",
            &json!({ "accountId": "ms-1", "emailId": "ms-m1", "destinationId": "graph-arch" }),
        )
        .unwrap();
        assert_eq!(moved["value"]["success"], true, "{moved}");
        assert_eq!(moved["value"]["data"]["destinationId"], "graph-arch");

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let child_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'ms-1' AND path = 'ActiveProjects/VIP'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(child_exists, 1);
        let stale_child_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'ms-1' AND path = 'Projects/VIP'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale_child_exists, 0);

        let (folder_path, uid, uid_validity): (String, i64, i64) = conn
            .query_row(
                "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'ms-m1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(folder_path, "Archive");
        assert_eq!(uid, 0);
        assert_eq!(uid_validity, 0);

        let inbox_counts: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'ms-1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inbox_counts, (0, 0));

        let arch_counts: (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'ms-1' AND path = 'Archive'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(arch_counts, (1, 1));

        let recorded = reqs.lock().unwrap();
        assert!(recorded.iter().all(|r| r.path.starts_with("/v1.0/me/")));
        assert!(recorded.iter().any(|r| {
            r.method == "GET"
                && r.path.contains(
                    "internetMessageId%20eq%20%27%3Co%27%27malley%40example.invalid%3E%27",
                )
                && r.path.contains("$select=id,parentFolderId")
        }));
        assert!(recorded.iter().any(|r| {
            r.method == "POST"
                && r.path == "/v1.0/me/messages/graph-msg-1/move"
                && r.body["destinationId"] == "graph-arch"
        }));
    }

    fn b64url_test_encode(bytes: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        let mut i = 0;
        while i + 3 <= bytes.len() {
            let n =
                ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            out.push(T[((n >> 6) & 63) as usize] as char);
            out.push(T[(n & 63) as usize] as char);
            i += 3;
        }
        if i + 1 == bytes.len() {
            let n = (bytes[i] as u32) << 16;
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
        } else if i + 2 == bytes.len() {
            let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            out.push(T[((n >> 6) & 63) as usize] as char);
        }
        out
    }

    #[test]
    fn w2b_gmail_move_without_raw_mime_preserves_verified_copy_when_dest_adds_transport_headers() {
        let raw_src =
            b"From: src@gmail.com\r\nSubject: Verify Move\r\nDate: Fri, 12 Dec 2026 10:00:00 +0000\r\n\r\nBody text\r\n";
        let raw_b64 = b64url_test_encode(raw_src);
        let mut with_transport =
            b"Delivered-To: dst@gmail.com\r\nReceived: by mx.google.com with SMTP id abc\r\n"
                .to_vec();
        with_transport.extend_from_slice(raw_src);
        let dst_b64_expected = b64url_test_encode(&with_transport);
        let src_labels = Arc::new(Mutex::new(vec![
            "INBOX".to_string(),
            "Label_Clients".to_string(),
            "UNREAD".to_string(),
        ]));
        let src_labels_srv = src_labels.clone();
        type ImportedState = Option<(String, Vec<String>)>;
        let imported: Arc<Mutex<ImportedState>> = Arc::new(Mutex::new(None));
        let imp_srv = imported.clone();
        let raw_b64_srv = raw_b64.clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Some((method, path, body_bytes)) = read_http_request(&mut stream) else {
                    continue;
                };
                let body_val: Value = if body_bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
                };
                let reply_json = |code: &str, body: Value| -> Vec<u8> {
                    let s = body.to_string();
                    format!(
                        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        s.len(),
                        s
                    )
                    .into_bytes()
                };
                if method == "GET" && path == "/gmail/v1/users/me/messages/gm-src-1?format=raw" {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-src-1", "raw": raw_b64_srv }),
                    ));
                } else if method == "POST" && path.starts_with("/gmail/v1/users/me/messages/import")
                {
                    assert_eq!(body_val["raw"].as_str(), Some(raw_b64_srv.as_str()));
                    let lbls: Vec<String> = body_val["labelIds"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    *imp_srv.lock().unwrap() = Some((dst_b64_expected.clone(), lbls));
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": "gm-dst-1" })));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-dst-1?format=raw"
                {
                    let dst_b64 = imp_srv
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|x| x.0.clone())
                        .unwrap_or_default();
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-dst-1", "raw": dst_b64 }),
                    ));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-dst-1?format=metadata"
                {
                    let lbls = imp_srv
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|x| x.1.clone())
                        .unwrap_or_default();
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-dst-1", "labelIds": lbls }),
                    ));
                } else if method == "POST" && path == "/gmail/v1/users/me/messages/gm-src-1/modify"
                {
                    let rem: Vec<String> = body_val["removeLabelIds"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    let mut guard = src_labels_srv.lock().unwrap();
                    guard.retain(|l| !rem.contains(l));
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-src-1", "labelIds": *guard }),
                    ));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-src-1?format=metadata"
                {
                    let guard = src_labels_srv.lock().unwrap().clone();
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-src-1", "labelIds": guard }),
                    ));
                } else {
                    let _ = stream.write_all(&reply_json(
                        "404 Not Found",
                        json!({ "error": "not found", "method": method, "path": path }),
                    ));
                }
            }
        });

        let _guard = LoopbackGuard::set(json!({ "gmailPort": port, "destGmailPort": port }));
        let mut host = TestHost::new("gmail-move-no-raw-mime");
        host.secrets.insert(
            "g-src".into(),
            json!({ "accessToken": "tok-s" }).to_string(),
        );
        host.secrets.insert(
            "g-dst".into(),
            json!({ "accessToken": "tok-d" }).to_string(),
        );

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN unread INTEGER DEFAULT 0;
             ALTER TABLE folders ADD COLUMN total INTEGER DEFAULT 0;
             DROP TABLE messages;
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                 uid_validity INTEGER, rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '',
                 unread INTEGER DEFAULT 1, starred INTEGER DEFAULT 0, is_draft INTEGER DEFAULT 0,
                 draft_pending INTEGER DEFAULT 0, date_iso TEXT DEFAULT '2026-01-01T00:00:00.000Z'
             );
             INSERT INTO accounts (id, email, profile, auth_kind, mail_transport)
               VALUES ('g-src', 'src@gmail.com', 'gmail', 'oauth2', 'gmail_api'),
                      ('g-dst', 'dst@gmail.com', 'gmail', 'oauth2', 'gmail_api');
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total)
               VALUES ('g-src', 'Clients', 'Clients', '', 'Label_Clients', 1, 1),
                      ('g-src', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1),
                      ('g-dst', 'Archive', 'Archive', '', 'Label_Archive', 0, 0);
             INSERT INTO gmail_messages (account_id, provider_id, labels_json)
               VALUES ('g-src', 'gm-src-1', '[\"INBOX\",\"Label_Clients\",\"UNREAD\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred)
               VALUES ('m-clients', 'g-src', 'Clients', 10, 1, '<c1@example.invalid>', 'gm-src-1', 1, 0);",
        )
        .unwrap();
        drop(conn);

        let c_rev = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "review", "items": [{ "emailId": "m-clients", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        let c_rev_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let copy_res = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": c_rev_id, "emailId": "m-clients", "accountId": "g-src" }),
        )
        .unwrap();
        assert_eq!(copy_res["value"]["data"]["status"], "copied", "{copy_res}");
        assert_eq!(copy_res["value"]["data"]["phase"], "verified", "{copy_res}");

        let m_rev = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "m-clients", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        let m_rev_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let move_res = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": m_rev_id, "emailId": "m-clients", "accountId": "g-src", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(move_res["value"]["success"], true, "{move_res}");
        assert_eq!(move_res["value"]["data"]["status"], "moved", "{move_res}");

        let copy_db = Connection::open(host.dir.join("copy-recovery.sqlite")).unwrap();
        let phase_after: String = copy_db
            .query_row("SELECT phase FROM mailbox_copies LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(phase_after, "verified");
    }

    #[test]
    fn w2b_gmail_move_without_raw_mime_keeps_verified_receipt_on_source_fetch_failure_and_blocks_tamper(
    ) {
        let raw_src =
            b"From: src@gmail.com\r\nSubject: Verify Guard\r\nDate: Fri, 12 Dec 2026 10:00:00 +0000\r\n\r\nOriginal body\r\n";
        let raw_b64 = b64url_test_encode(raw_src);
        let mut with_transport = b"Delivered-To: dst@gmail.com\r\n".to_vec();
        with_transport.extend_from_slice(raw_src);
        let dst_ok_b64 = b64url_test_encode(&with_transport);
        let dst_tampered_b64 = b64url_test_encode(
            b"From: src@gmail.com\r\nSubject: Verify Guard\r\nDate: Fri, 12 Dec 2026 10:00:00 +0000\r\n\r\nTampered body\r\n",
        );

        let fail_src_fetch = Arc::new(AtomicBool::new(false));
        let fail_src_srv = fail_src_fetch.clone();
        let tamper_dst_readback = Arc::new(AtomicBool::new(false));
        let tamper_dst_srv = tamper_dst_readback.clone();
        let modify_calls = Arc::new(AtomicUsize::new(0));
        let modify_srv = modify_calls.clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Some((method, path, _)) = read_http_request(&mut stream) else {
                    continue;
                };
                let reply_json = |code: &str, body: Value| -> Vec<u8> {
                    let s = body.to_string();
                    format!(
                        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        s.len(),
                        s
                    )
                    .into_bytes()
                };
                if method == "GET" && path == "/gmail/v1/users/me/messages/gm-src-1?format=raw" {
                    if fail_src_srv.load(Ordering::SeqCst) {
                        let _ = stream.write_all(&reply_json(
                            "503 Service Unavailable",
                            json!({ "error": "temporary source outage" }),
                        ));
                    } else {
                        let _ = stream.write_all(&reply_json(
                            "200 OK",
                            json!({ "id": "gm-src-1", "raw": raw_b64 }),
                        ));
                    }
                } else if method == "POST" && path.starts_with("/gmail/v1/users/me/messages/import")
                {
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": "gm-dst-1" })));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-dst-1?format=raw"
                {
                    let b64 = if tamper_dst_srv.load(Ordering::SeqCst) {
                        &dst_tampered_b64
                    } else {
                        &dst_ok_b64
                    };
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-dst-1", "raw": b64 }),
                    ));
                } else if method == "GET"
                    && path == "/gmail/v1/users/me/messages/gm-dst-1?format=metadata"
                {
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-dst-1", "labelIds": ["Label_Archive", "UNREAD"] }),
                    ));
                } else if method == "POST" && path == "/gmail/v1/users/me/messages/gm-src-1/modify"
                {
                    modify_srv.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(&reply_json(
                        "200 OK",
                        json!({ "id": "gm-src-1", "labelIds": ["INBOX", "UNREAD"] }),
                    ));
                } else {
                    let _ = stream.write_all(&reply_json("404 Not Found", json!({})));
                }
            }
        });

        let _guard = LoopbackGuard::set(json!({ "gmailPort": port, "destGmailPort": port }));
        let mut host = TestHost::new("gmail-move-guard-no-raw-mime");
        host.secrets.insert(
            "g-src".into(),
            json!({ "accessToken": "tok-s" }).to_string(),
        );
        host.secrets.insert(
            "g-dst".into(),
            json!({ "accessToken": "tok-d" }).to_string(),
        );

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "DROP TABLE messages;
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                 uid_validity INTEGER, rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '',
                 unread INTEGER DEFAULT 1, starred INTEGER DEFAULT 0, is_draft INTEGER DEFAULT 0,
                 draft_pending INTEGER DEFAULT 0, date_iso TEXT DEFAULT '2026-01-01T00:00:00.000Z'
             );
             INSERT INTO accounts (id, email, profile, auth_kind, mail_transport)
               VALUES ('g-src', 'src@gmail.com', 'gmail', 'oauth2', 'gmail_api'),
                      ('g-dst', 'dst@gmail.com', 'gmail', 'oauth2', 'gmail_api');
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
               VALUES ('g-src', 'Clients', 'Clients', '', 'Label_Clients'),
                      ('g-dst', 'Archive', 'Archive', '', 'Label_Archive');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred)
               VALUES ('m-clients', 'g-src', 'Clients', 10, 1, '<c1@example.invalid>', 'gm-src-1', 1, 0);",
        )
        .unwrap();
        drop(conn);

        let c_rev = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "review", "items": [{ "emailId": "m-clients", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        let c_rev_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let copy_res = dispatch(
            &mut host,
            "mail:crossMailboxCopy",
            &json!({ "action": "copy", "reviewId": c_rev_id, "emailId": "m-clients", "accountId": "g-src" }),
        )
        .unwrap();
        assert_eq!(copy_res["value"]["data"]["phase"], "verified", "{copy_res}");

        // 1. Transient source fetch failure during Move must NOT overwrite verified copy receipt to unknown.
        fail_src_fetch.store(true, Ordering::SeqCst);
        let m_rev = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "review", "items": [{ "emailId": "m-clients", "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
        )
        .unwrap();
        let m_rev_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let move_err = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": m_rev_id, "emailId": "m-clients", "accountId": "g-src", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(move_err["value"]["success"], false);
        let copy_db = Connection::open(host.dir.join("copy-recovery.sqlite")).unwrap();
        let phase_mid: String = copy_db
            .query_row("SELECT phase FROM mailbox_copies LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(phase_mid, "verified");

        // 2. Real destination tamper IS detected once source recovers, transitioning receipt to unknown without unlabeling source.
        fail_src_fetch.store(false, Ordering::SeqCst);
        tamper_dst_readback.store(true, Ordering::SeqCst);
        let move_tamper = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({ "action": "move", "reviewId": m_rev_id, "emailId": "m-clients", "accountId": "g-src", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(move_tamper["value"]["success"], false);
        assert_eq!(move_tamper["value"]["error"]["code"], "copy_unverified");
        let phase_tampered: String = copy_db
            .query_row("SELECT phase FROM mailbox_copies LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(phase_tampered, "unknown");
        assert_eq!(modify_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn w2b_verify_gmail_label_delete_401_does_not_lock_uncertain() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Some((method, path, _)) = read_http_request(&mut stream) else {
                    continue;
                };
                let body = json!({ "error": { "code": 401, "message": "Invalid Credentials" } }).to_string();
                let resp = if method == "DELETE" && path == "/gmail/v1/users/me/labels/Label_Stale" {
                    format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string()
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let _lock = LOOPBACK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::set(&json!({ "gmailPort": port, "folderGraceMs": 20 }).to_string());
        let mut host = TestHost::new("fm-401-not-uncertain");
        host.secrets.insert(
            "src".into(),
            json!({ "accessToken": "tok-expired" }).to_string(),
        );
        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "UPDATE folders SET provider_id = 'Label_Stale' WHERE account_id = 'src' AND path = 'Projects';",
        )
        .unwrap();
        drop(conn);

        let rev = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "review", "accountId": "src", "intent": "delete", "folderId": "Label_Stale", "expectedEpoch": 0 }),
        )
        .unwrap();
        let rev_id = rev["value"]["data"]["reviewId"].as_str().unwrap().to_string();
        let del = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "delete", "accountId": "src", "reviewId": rev_id, "confirmation": "confirm", "commitNow": true, "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(del["value"]["success"], false);

        let ops = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "operations", "accountId": "src", "expectedEpoch": 0 }),
        )
        .unwrap();
        let op = ops["value"]["data"]["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["sourceId"] == "Label_Stale")
            .unwrap()
            .clone();
        assert_eq!(op["phase"], "paused", "401 must pause instead of locking uncertain: {op}");
        assert_eq!(op["canUndo"], true, "paused op must remain cancellable: {op}");
        let op_id = op["id"].as_str().unwrap().to_string();
        let undo = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "undo", "accountId": "src", "operationId": op_id, "expectedEpoch": 0 }),
        )
        .unwrap();
        assert_eq!(undo["value"]["success"], true, "undo after 401 must unlock label: {undo}");
    }

    #[test]
    fn w2b_verify_cross_mailbox_move_review_null_raw_mime_matches_multiple_copies() {
        let raw_1 = b"From: a@gmail.com\r\nSubject: First\r\nDate: Fri, 12 Dec 2026 10:00:00 +0000\r\n\r\nBody 1\r\n";
        let raw_2 = b"From: a@gmail.com\r\nSubject: Second\r\nDate: Fri, 12 Dec 2026 10:01:00 +0000\r\n\r\nBody 2\r\n";
        let raw_1_b64 = b64url_test_encode(raw_1);
        let raw_2_b64 = b64url_test_encode(raw_2);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let mut seq = 0usize;
            for mut stream in listener.incoming().flatten() {
                let Some((method, path, _)) = read_http_request(&mut stream) else {
                    continue;
                };
                let reply_json = |code: &str, body: Value| -> Vec<u8> {
                    let s = body.to_string();
                    format!(
                        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        s.len(),
                        s
                    )
                    .into_bytes()
                };
                if method == "GET" && path == "/gmail/v1/users/me/messages/gm-1?format=raw" {
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": "gm-1", "raw": raw_1_b64 })));
                } else if method == "GET" && path == "/gmail/v1/users/me/messages/gm-2?format=raw" {
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": "gm-2", "raw": raw_2_b64 })));
                } else if method == "POST" && path.starts_with("/gmail/v1/users/me/messages/import") {
                    seq += 1;
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": format!("gm-dst-{seq}") })));
                } else if method == "GET" && path == "/gmail/v1/users/me/messages/gm-dst-1?format=raw" {
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": "gm-dst-1", "raw": raw_1_b64 })));
                } else if method == "GET" && path == "/gmail/v1/users/me/messages/gm-dst-2?format=raw" {
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": "gm-dst-2", "raw": raw_2_b64 })));
                } else if method == "GET" && path.starts_with("/gmail/v1/users/me/messages/gm-dst-") && path.ends_with("?format=metadata") {
                    let id = path.trim_start_matches("/gmail/v1/users/me/messages/").trim_end_matches("?format=metadata");
                    let _ = stream.write_all(&reply_json("200 OK", json!({ "id": id, "labelIds": ["Label_Archive", "UNREAD"] })));
                } else {
                    let _ = stream.write_all(&reply_json("404 Not Found", json!({})));
                }
            }
        });

        let _guard = LoopbackGuard::set(json!({ "gmailPort": port, "destGmailPort": port }));
        let mut host = TestHost::new("multi-copy-review-null-raw-mime");
        host.secrets.insert("g-src".into(), json!({ "accessToken": "tok-s" }).to_string());
        host.secrets.insert("g-dst".into(), json!({ "accessToken": "tok-d" }).to_string());

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "DROP TABLE messages;
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                 uid_validity INTEGER, rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '',
                 unread INTEGER DEFAULT 1, starred INTEGER DEFAULT 0, is_draft INTEGER DEFAULT 0,
                 draft_pending INTEGER DEFAULT 0, date_iso TEXT DEFAULT '2026-01-01T00:00:00.000Z'
             );
             INSERT INTO accounts (id, email, profile, auth_kind, mail_transport)
               VALUES ('g-src', 'src@gmail.com', 'gmail', 'oauth2', 'gmail_api'),
                      ('g-dst', 'dst@gmail.com', 'gmail', 'oauth2', 'gmail_api');
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
               VALUES ('g-src', 'Clients', 'Clients', '', 'Label_Clients'),
                      ('g-dst', 'Archive', 'Archive', '', 'Label_Archive');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred)
               VALUES ('m-1', 'g-src', 'Clients', 10, 1, '<c1@example.invalid>', 'gm-1', 1, 0),
                      ('m-2', 'g-src', 'Clients', 11, 1, '<c2@example.invalid>', 'gm-2', 1, 0);",
        )
        .unwrap();
        drop(conn);

        for email_id in ["m-1", "m-2"] {
            let c_rev = dispatch(
                &mut host,
                "mail:crossMailboxCopy",
                &json!({ "action": "review", "items": [{ "emailId": email_id, "accountId": "g-src" }], "destinationAccountId": "g-dst", "folderId": "Archive" }),
            )
            .unwrap();
            let c_rev_id = c_rev["value"]["data"]["reviewId"].as_str().unwrap().to_string();
            let copy_res = dispatch(
                &mut host,
                "mail:crossMailboxCopy",
                &json!({ "action": "copy", "reviewId": c_rev_id, "emailId": email_id, "accountId": "g-src" }),
            )
            .unwrap();
            assert_eq!(copy_res["value"]["data"]["phase"], "verified", "{copy_res}");
            thread::sleep(std::time::Duration::from_millis(5));
        }

        let m_rev = dispatch(
            &mut host,
            "mail:crossMailboxMove",
            &json!({
                "action": "review",
                "items": [
                    { "emailId": "m-1", "accountId": "g-src" },
                    { "emailId": "m-2", "accountId": "g-src" }
                ],
                "destinationAccountId": "g-dst",
                "folderId": "Archive"
            }),
        )
        .unwrap();
        assert_eq!(m_rev["value"]["success"], true, "{m_rev}");
        let entries = m_rev["value"]["data"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            !entries[0]["copyReceiptId"].as_str().unwrap_or("").is_empty(),
            "first raw_mime=NULL message must match its verified copy receipt: {m_rev}"
        );
        assert!(
            !entries[1]["copyReceiptId"].as_str().unwrap_or("").is_empty(),
            "second raw_mime=NULL message must match its verified copy receipt: {m_rev}"
        );
    }

    #[test]
    fn w2b_gmail_label_grace_wakeup_rereads_secret_provider_and_401_pauses() {
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured_auth: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_auth_srv = Arc::clone(&captured_auth);
        let mode_401 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mode_401_srv = Arc::clone(&mode_401);

        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let Some(header_end) = (loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos);
                    }
                    let Ok(n) = stream.read(&mut chunk) else {
                        break None;
                    };
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }) else {
                    continue;
                };
                let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let req_line = header_str.lines().next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let auth_val = header_str
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("authorization")
                            .then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();
                if method == "DELETE" && path.starts_with("/gmail/v1/users/me/labels/") {
                    captured_auth_srv.lock().unwrap().push(auth_val);
                    if mode_401_srv.load(Ordering::SeqCst) {
                        let body = json!({ "error": { "code": 401, "message": "Expired" } }).to_string();
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                            .as_bytes(),
                        );
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                } else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
                }
            }
        });

        struct SharedProvider {
            secret_json: Arc<Mutex<String>>,
            force_refresh_calls: std::sync::atomic::AtomicUsize,
        }
        impl crate::ops::FolderSecretProvider for SharedProvider {
            fn resolve_google_secret_json(
                &self,
                _account_id: &str,
                force_refresh: bool,
                _failed_token: Option<&str>,
            ) -> Result<String, OpError> {
                if force_refresh {
                    self.force_refresh_calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(self.secret_json.lock().unwrap().clone())
            }
        }

        let _lock = LOOPBACK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::set(&json!({ "gmailPort": port, "folderGraceMs": 60 }).to_string());
        let mut host = TestHost::new("fm-grace-wakeup-provider");
        let shared_secret = Arc::new(Mutex::new(json!({ "accessToken": "tok-pre-sleep" }).to_string()));
        let provider = Arc::new(SharedProvider {
            secret_json: Arc::clone(&shared_secret),
            force_refresh_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        host.secrets.insert("src".into(), json!({ "accessToken": "tok-pre-sleep" }).to_string());

        let conn = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "UPDATE folders SET provider_id = 'Label_Wakeup' WHERE account_id = 'src' AND path = 'Projects';
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
                VALUES ('src', 'Projects2', 'Projects2', '', 'Label_BadAuth');",
        )
        .unwrap();
        drop(conn);

        let rev = crate::ops::handle_folder_management_with_secret_provider(
            &host.dir,
            &json!({ "action": "review", "accountId": "src", "intent": "delete", "folderId": "Label_Wakeup", "expectedEpoch": 0 }),
            &|k| Ok(host.secrets.get(k).cloned()),
            Some(provider.clone()),
            &mut |_, _| {},
        )
        .unwrap();
        let rev_id = rev["reviewId"].as_str().unwrap().to_string();
        let _del = crate::ops::handle_folder_management_with_secret_provider(
            &host.dir,
            &json!({ "action": "delete", "accountId": "src", "reviewId": rev_id, "confirmation": "confirm", "expectedEpoch": 0 }),
            &|k| Ok(host.secrets.get(k).cloned()),
            Some(provider.clone()),
            &mut |_, _| {},
        )
        .unwrap();

        // Simulate OAuth token rotation while the grace timer is sleeping.
        *shared_secret.lock().unwrap() = json!({ "accessToken": "tok-post-sleep" }).to_string();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let ops = crate::ops::handle_folder_management_with_secret_provider(
                &host.dir,
                &json!({ "action": "operations", "accountId": "src", "expectedEpoch": 0 }),
                &|k| Ok(host.secrets.get(k).cloned()),
                Some(provider.clone()),
                &mut |_, _| {},
            )
            .unwrap();
            let phase = ops["operations"][0]["phase"].as_str().unwrap_or("");
            if phase == "deleted" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for grace wakeup delete completion: {ops}"
            );
            thread::sleep(std::time::Duration::from_millis(20));
        }

        assert_eq!(
            captured_auth.lock().unwrap().as_slice(),
            &["Bearer tok-post-sleep".to_string()],
            "background grace wakeup must re-read latest token instead of stale pre-sleep capture"
        );

        // Now verify background wakeup hitting persistent 401 calls force_refresh once and settles to paused (never uncertain).
        mode_401.store(true, Ordering::SeqCst);
        let rev2 = crate::ops::handle_folder_management_with_secret_provider(
            &host.dir,
            &json!({ "action": "review", "accountId": "src", "intent": "delete", "folderId": "Label_BadAuth", "expectedEpoch": 0 }),
            &|k| Ok(host.secrets.get(k).cloned()),
            Some(provider.clone()),
            &mut |_, _| {},
        )
        .unwrap();
        let rev2_id = rev2["reviewId"].as_str().unwrap().to_string();
        let op2 = crate::ops::handle_folder_management_with_secret_provider(
            &host.dir,
            &json!({ "action": "delete", "accountId": "src", "reviewId": rev2_id, "confirmation": "confirm", "expectedEpoch": 0 }),
            &|k| Ok(host.secrets.get(k).cloned()),
            Some(provider.clone()),
            &mut |_, _| {},
        )
        .unwrap();
        let op2_id = op2["id"].as_str().unwrap().to_string();

        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let settled_op2 = loop {
            let ops = crate::ops::handle_folder_management_with_secret_provider(
                &host.dir,
                &json!({ "action": "operations", "accountId": "src", "expectedEpoch": 0 }),
                &|k| Ok(host.secrets.get(k).cloned()),
                Some(provider.clone()),
                &mut |_, _| {},
            )
            .unwrap();
            let found = ops["operations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["id"] == op2_id)
                .unwrap()
                .clone();
            if found["phase"] != "pending" && found["phase"] != "running" {
                break found;
            }
            assert!(std::time::Instant::now() < deadline2, "timed out waiting for 401 pause");
            thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(settled_op2["phase"], "paused", "{settled_op2}");
        assert_eq!(settled_op2["canUndo"], true, "{settled_op2}");
        assert!(provider.force_refresh_calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn w4b_live_mail_db_engine_with_host_context_and_app_runtime() {
        use morrow_ipc_dispatcher::runtime_seam::{RuntimeHandle, StorageHandle};
        use morrow_storage_core::{MailDbConfig, MailDbEngine};
        use std::sync::Arc;

        struct LiveEngineHost {
            base: TestHost,
            storage: StorageHandle,
            runtime: RuntimeHandle,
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
            fn runtime_handle(&self) -> Option<RuntimeHandle> {
                Some(self.runtime.clone())
            }
        }

        let base = TestHost::new("w4b-live-engine");
        let engine = Arc::new(
            MailDbEngine::open(MailDbConfig::new(&base.dir, "mail.sqlite"))
                .expect("MailDbEngine should open"),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let host = LiveEngineHost {
            base,
            storage: Arc::clone(&engine).into_storage_handle(),
            runtime: RuntimeHandle::new(Arc::new(rt.handle().clone())),
        };

        let live_res = crate::ops::with_host_context(&host, || {
            crate::ops::handle_list_provider_folders(
                &host.base.dir,
                &json!({ "accountId": "src" }),
                &|k| host.read_secret(k),
            )
        });
        assert!(
            live_res.is_ok(),
            "live listProviderFolders via MailDbEngine should read account without DB error: {live_res:?}"
        );

        engine.shutdown().expect("MailDbEngine shutdown");
        let stats = engine.stats();
        assert!(stats.is_shut_down);

        let after_shutdown = crate::ops::with_host_context(&host, || {
            crate::ops::handle_list_provider_folders(
                &host.base.dir,
                &json!({ "accountId": "src" }),
                &|k| host.read_secret(k),
            )
        });
        let err = after_shutdown.expect_err("post-shutdown read must fail via MailDbEngine");
        assert_eq!(err.code, "mail_shutdown", "unexpected error: {err:?}");
    }
}
