use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use serde_json::Value;

use crate::store;

/// Handles IPC channels owned by the attachment store spoke (`B2-2`).
/// Returns `None` when the channel belongs elsewhere.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if !matches!(
        host.window(),
        Window::Main | Window::Reader | Window::Compose
    ) {
        return None;
    }

    let result = match channel {
        "mail:downloadAttachment" => store::handle_download_attachment(host, payload),
        "mail:revealSavedAttachment" => store::handle_reveal_saved_attachment(host, payload),
        "mail:downloadAttachmentsZip" => store::handle_download_attachments_zip(host, payload),
        "mail:attachmentSaveList" => store::handle_attachment_save_list(host, payload),
        "mail:fetchAttachmentBytes" => store::handle_fetch_attachment_bytes(host, payload),
        "mail:previewAttachedMessage" => store::handle_preview_attached_message(host, payload),
        "mail:cancelAttachmentRequest" => store::handle_cancel_attachment_request(host, payload),
        "mail:uploadAttachment" => store::handle_upload_attachment(host, payload),
        "mail:openAttachmentExternally" => store::handle_open_attachment_externally(host, payload),
        _ => return None,
    };

    Some(wrap_live_result(
        result.map_err(|e| error_envelope(e.code, e.message)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::WindowRole;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use rusqlite::Connection;
    use serde_json::json;
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use zip::ZipArchive;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-b2-2-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(fs::canonicalize(&dir).unwrap_or(dir))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Ok(entries) = fs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Ok(meta) = fs::symlink_metadata(&path) {
                        let mut perms = meta.permissions();
                        if perms.readonly() {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                perms.set_mode(0o600);
                            }
                            #[cfg(windows)]
                            perms.set_readonly(false);
                            let _ = fs::set_permissions(&path, perms);
                        }
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct StubHost {
        profile: PathBuf,
        window: Window,
        seed: Option<Value>,
        events: Vec<(String, Value)>,
        notes: Vec<(String, String)>,
    }

    impl StubHost {
        fn new(profile: PathBuf, window: Window, seed: Option<Value>) -> Self {
            Self {
                profile,
                window,
                seed,
                events: Vec::new(),
                notes: Vec::new(),
            }
        }
    }

    impl SpokeHost for StubHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
        }
        fn window(&self) -> Window {
            self.window
        }
        fn reader_seed(&self) -> Option<&Value> {
            self.seed.as_ref()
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
        fn diagnostics_note(&mut self, stage: &str, message: &str) {
            self.notes.push((stage.to_string(), message.to_string()));
        }
    }

    fn seed_test_db(profile: &Path, eml_raw: &[u8]) {
        let db = Connection::open(profile.join("mail.sqlite")).unwrap();
        let attachments = json!([
            { "id": "att-1", "filename": "report.txt", "mimeType": "text/plain", "size": 11, "storageUrl": "local:blob-1" },
            { "id": "att-2", "filename": "notes.eml", "mimeType": "message/rfc822", "size": eml_raw.len() },
            { "id": "att-3", "filename": "sub/extra.bin", "mimeType": "application/octet-stream", "size": 4 }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
             CREATE TABLE zip_attachments (account_id TEXT, email_id TEXT, attachment_id TEXT, filename TEXT, data BLOB);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'Q4: Summary/Draft', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [attachments],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('blob-1', 'report.txt', 'text/plain', ?1)",
            [b"hello world".as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO zip_attachments VALUES ('acct-1', 'msg-1', 'att-2', 'notes.eml', ?1)",
            [eml_raw],
        )
        .unwrap();
        db.execute(
            "INSERT INTO zip_attachments VALUES ('acct-1', 'msg-1', 'att-3', 'extra.bin', ?1)",
            [[1u8, 2, 3, 4].as_slice()],
        )
        .unwrap();
    }

    #[test]
    fn upload_fetch_download_reveal_single_use_and_replacement_checks() {
        let dir = TempDirGuard::new("reveal");
        let dest = dir.path().join("downloads");
        fs::create_dir_all(&dest).unwrap();
        seed_test_db(dir.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");
        let mut host = StubHost::new(dir.path().to_path_buf(), Window::Main, None);

        // 1. uploadAttachment + fetchAttachmentBytes
        let up = dispatch(
            &mut host,
            "mail:uploadAttachment",
            &json!({
                "filename": "../evil/upload.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"uploaded-bytes")
            }),
        )
        .unwrap();
        assert_eq!(up["value"]["success"], true);
        let storage_url = up["value"]["data"]["storageUrl"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(storage_url.starts_with("local:"));

        let fetched = dispatch(
            &mut host,
            "mail:fetchAttachmentBytes",
            &json!({ "accountId": "acct-1", "emailId": "msg-1", "attachmentId": "att-1" }),
        )
        .unwrap();
        assert_eq!(fetched["value"]["success"], true);
        assert_eq!(fetched["value"]["data"]["type"], "Buffer");
        assert_eq!(fetched["value"]["data"]["encoding"], "base64");
        assert_eq!(
            STANDARD
                .decode(fetched["value"]["data"]["data"].as_str().unwrap())
                .unwrap(),
            b"hello world"
        );

        // 2. downloadAttachment with renameStem -> SavedLocation single-use + replacement rejection
        let saved = dispatch(
            &mut host,
            "mail:downloadAttachment",
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "folderId": "INBOX",
                "filename": "report.txt",
                "renameStem": "clean-report",
                "targetPath": dest.join("clean-report.txt"),
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true);
        let token = saved["value"]["data"]["savedLocation"]["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            saved["value"]["data"]["savedLocation"]["expiresInMs"],
            300_000
        );

        // Another window cannot reveal Main's token
        let mut reader = StubHost::new(
            dir.path().to_path_buf(),
            Window::Reader,
            Some(json!({ "accountId": "acct-1", "messageId": "msg-1" })),
        );
        let wrong_win = dispatch(
            &mut reader,
            "mail:revealSavedAttachment",
            &json!({ "token": token }),
        )
        .unwrap();
        assert_eq!(wrong_win["value"]["success"], false);

        // Valid single-use reveal on Main succeeds, second use fails
        let ok_reveal = dispatch(
            &mut host,
            "mail:revealSavedAttachment",
            &json!({ "token": token }),
        )
        .unwrap();
        assert_eq!(ok_reveal["value"]["success"], true);
        assert_eq!(ok_reveal["value"]["data"]["revealed"], true);
        let second_reveal = dispatch(
            &mut host,
            "mail:revealSavedAttachment",
            &json!({ "token": token }),
        )
        .unwrap();
        assert_eq!(second_reveal["value"]["success"], false);

        // Replacement detection: swap file on disk -> reveal rejects!
        let target2 = dest.join("replace-me.txt");
        let saved2 = dispatch(
            &mut host,
            "mail:downloadAttachment",
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "targetPath": &target2,
            }),
        )
        .unwrap();
        let token2 = saved2["value"]["data"]["savedLocation"]["token"]
            .as_str()
            .unwrap()
            .to_string();
        fs::remove_file(&target2).unwrap();
        fs::write(&target2, b"tampered-replacement!").unwrap();
        let tampered_reveal = dispatch(
            &mut host,
            "mail:revealSavedAttachment",
            &json!({ "token": token2 }),
        )
        .unwrap();
        assert_eq!(tampered_reveal["value"]["success"], false);
        assert_eq!(
            tampered_reveal["value"]["error"]["code"],
            "saved-location-unavailable"
        );

        // 300s TTL expiry: receipt expires after 300_000 ms
        let target3 = dest.join("ttl-check.txt");
        let saved3 = dispatch(
            &mut host,
            "mail:downloadAttachment",
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "targetPath": &target3,
            }),
        )
        .unwrap();
        let token3 = saved3["value"]["data"]["savedLocation"]["token"]
            .as_str()
            .unwrap()
            .to_string();
        store::advance_clock_for_test(dir.path(), 300_001.0);
        let expired_reveal = dispatch(
            &mut host,
            "mail:revealSavedAttachment",
            &json!({ "token": token3 }),
        )
        .unwrap();
        assert_eq!(expired_reveal["value"]["success"], false);
        assert_eq!(
            expired_reveal["value"]["error"]["code"],
            "saved-location-unavailable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nofollow_rejects_symlinks_and_zip_and_save_list_work() {
        use std::os::unix::fs::symlink;
        let dir = TempDirGuard::new("nofollow-zip");
        seed_test_db(dir.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");
        let mut host = StubHost::new(dir.path().to_path_buf(), Window::Main, None);

        let real_dir = dir.path().join("real");
        let real_file = dir.path().join("secret.txt");
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(&real_file, b"keep-me").unwrap();
        let symlink_dir = dir.path().join("link-dir");
        symlink(&real_dir, &symlink_dir).unwrap();
        let symlink_file = real_dir.join("link.txt");
        symlink(&real_file, &symlink_file).unwrap();

        let bad_dir = dispatch(
            &mut host,
            "mail:downloadAttachment",
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "directory": &symlink_dir,
            }),
        )
        .unwrap();
        assert_eq!(bad_dir["value"]["success"], false);

        let bad_target = dispatch(
            &mut host,
            "mail:downloadAttachment",
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "targetPath": &symlink_file,
            }),
        )
        .unwrap();
        assert_eq!(bad_target["value"]["success"], false);
        assert_eq!(fs::read(&real_file).unwrap(), b"keep-me");

        // Multi-attachment ZIP packing
        let zip_path = real_dir.join("bundle.zip");
        let zip_res = dispatch(
            &mut host,
            "mail:downloadAttachmentsZip",
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentIds": ["att-1", "att-3"],
                "targetPath": &zip_path,
            }),
        )
        .unwrap();
        assert_eq!(zip_res["value"]["success"], true);
        let zip_bytes = fs::read(&zip_path).unwrap();
        let archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        assert_eq!(archive.len(), 2);

        // save list add -> prepare -> save
        let add1 = dispatch(
            &mut host,
            "mail:attachmentSaveList",
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "folderId": "INBOX",
                "filename": "report.txt",
            }),
        )
        .unwrap();
        assert_eq!(add1["value"]["data"]["items"].as_array().unwrap().len(), 1);
        let save_dest = dir.path().join("save-list-dest");
        fs::create_dir_all(&save_dest).unwrap();
        let prep = dispatch(
            &mut host,
            "mail:attachmentSaveList",
            &json!({ "action": "prepare", "directory": &save_dest }),
        )
        .unwrap();
        let review_id = prep["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let saved = dispatch(
            &mut host,
            "mail:attachmentSaveList",
            &json!({ "action": "save", "reviewId": review_id }),
        )
        .unwrap();
        assert_eq!(saved["value"]["data"]["files"][0]["status"], "saved");
        assert_eq!(
            fs::read(save_dest.join("report.txt")).unwrap(),
            b"hello world"
        );
    }

    #[test]
    fn preview_attached_message_open_externally_and_cancel_work() {
        let dir = TempDirGuard::new("eml-cancel");
        let eml = concat!(
            "From: =?UTF-8?B?QWxpY2U=?= <alice@example.invalid>\r\n",
            "Subject: =?UTF-8?Q?Re:_Q4_?= =?UTF-8?Q?Notes?=\r\n",
            "Date: Fri, 10 Jul 2026 10:00:00 +0000\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Plain body line\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n\r\n",
            "PDFBYTES\r\n",
            "--b1--\r\n"
        );
        seed_test_db(dir.path(), eml.as_bytes());

        let mut reader = StubHost::new(
            dir.path().to_path_buf(),
            Window::Reader,
            Some(json!({ "accountId": "acct-1", "messageId": "msg-1" })),
        );
        let preview = dispatch(
            &mut reader,
            "mail:previewAttachedMessage",
            &json!({ "accountId": "acct-1", "emailId": "msg-1", "attachmentId": "att-2" }),
        )
        .unwrap();
        assert_eq!(preview["value"]["success"], true);
        let data = &preview["value"]["data"];
        assert_eq!(data["subject"], "Re: Q4 Notes");
        assert_eq!(data["date"], "2026-07-10T10:00:00.000Z");
        assert!(data["textBody"]
            .as_str()
            .unwrap()
            .contains("Plain body line"));
        assert_eq!(data["files"], json!(["invoice.pdf"]));

        // openAttachmentExternally writes isolated temp file
        let temp_open = dir.path().join("open-tmp");
        let opened = dispatch(
            &mut reader,
            "mail:openAttachmentExternally",
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "tempDir": &temp_open,
            }),
        )
        .unwrap();
        assert_eq!(opened["value"]["success"], true);
        let open_path = PathBuf::from(opened["value"]["data"]["path"].as_str().unwrap());
        assert_eq!(fs::read(&open_path).unwrap(), b"hello world");

        // cancelAttachmentRequest sets active slot flag & slot release restores capacity
        let flag = store::insert_test_request_slot(dir.path(), WindowRole::Reader, "req-42");
        assert_eq!(
            store::active_request_count(dir.path(), WindowRole::Reader),
            1
        );
        let cancelled = dispatch(
            &mut reader,
            "mail:cancelAttachmentRequest",
            &json!({ "requestId": "req-42" }),
        )
        .unwrap();
        assert_eq!(cancelled["value"]["data"], true);
        assert!(flag.load(Ordering::SeqCst));
        store::clear_test_request_slot(dir.path(), WindowRole::Reader, "req-42");
        assert_eq!(
            store::active_request_count(dir.path(), WindowRole::Reader),
            0
        );

        // Unknown requestId returns false cleanly
        let missing = dispatch(
            &mut reader,
            "mail:cancelAttachmentRequest",
            &json!({ "requestId": "nonexistent" }),
        )
        .unwrap();
        assert_eq!(missing["value"]["data"], false);
    }

    #[test]
    fn window_boundaries_uploaded_blob_roundtrip_and_eml_limits() {
        let dir = TempDirGuard::new("bounds");
        let malformed_eml = b"From: ada@example.invalid\r\nContent-Type: multipart/mixed; boundary=\"open\"\r\n\r\n--open\r\ntruncated";
        seed_test_db(dir.path(), malformed_eml);

        // Non-mail windows return None
        let mut translate = StubHost::new(dir.path().to_path_buf(), Window::Translate, None);
        assert!(dispatch(&mut translate, "mail:uploadAttachment", &json!({})).is_none());

        // Compose admits uploadAttachment + fetchAttachmentBytes + cancelAttachmentRequest, rejects reader actions
        let mut compose = StubHost::new(dir.path().to_path_buf(), Window::Compose, None);
        let up = dispatch(
            &mut compose,
            "mail:uploadAttachment",
            &json!({
                "filename": "draft.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"draft-bytes")
            }),
        )
        .unwrap();
        assert_eq!(up["value"]["success"], true);
        let url = up["value"]["data"]["storageUrl"].as_str().unwrap();
        let fetched = dispatch(
            &mut compose,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": url }),
        )
        .unwrap();
        assert_eq!(fetched["value"]["success"], true);
        assert_eq!(fetched["value"]["data"]["type"], "Buffer");
        assert_eq!(fetched["value"]["data"]["encoding"], "base64");
        assert_eq!(
            STANDARD
                .decode(fetched["value"]["data"]["data"].as_str().unwrap())
                .unwrap(),
            b"draft-bytes"
        );

        for blocked in [
            "mail:attachmentSaveList",
            "mail:previewAttachedMessage",
            "mail:downloadAttachment",
            "mail:revealSavedAttachment",
            "mail:downloadAttachmentsZip",
            "mail:openAttachmentExternally",
        ] {
            let reply = dispatch(&mut compose, blocked, &json!({})).unwrap();
            assert_eq!(
                reply["value"]["success"], false,
                "expected reject on compose for {blocked}"
            );
        }

        // Unclosed multipart boundary in EML preview rejects cleanly
        let mut reader = StubHost::new(
            dir.path().to_path_buf(),
            Window::Reader,
            Some(json!({ "accountId": "acct-1", "messageId": "msg-1" })),
        );
        let bad_eml = dispatch(
            &mut reader,
            "mail:previewAttachedMessage",
            &json!({ "accountId": "acct-1", "emailId": "msg-1", "attachmentId": "att-2" }),
        )
        .unwrap();
        assert_eq!(bad_eml["value"]["success"], false);
        assert_eq!(bad_eml["value"]["error"]["code"], "invalid-message-preview");
    }

    #[test]
    fn reader_cannot_upload_or_bypass_seed_via_storage_url_and_open_ignores_temp_dir_in_prod() {
        let dir = TempDirGuard::new("reader-sec-fixes");
        seed_test_db(dir.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");

        let mut compose = StubHost::new(dir.path().to_path_buf(), Window::Compose, None);
        let up = dispatch(
            &mut compose,
            "mail:uploadAttachment",
            &json!({
                "filename": "secret.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"compose-secret-blob")
            }),
        )
        .unwrap();
        assert_eq!(up["value"]["success"], true);
        let storage_url = up["value"]["data"]["storageUrl"].as_str().unwrap();

        let mut reader = StubHost::new(
            dir.path().to_path_buf(),
            Window::Reader,
            Some(json!({ "accountId": "acct-1", "messageId": "msg-1" })),
        );

        // 1. Reader cannot upload attachments into mail.sqlite
        let reader_upload = dispatch(
            &mut reader,
            "mail:uploadAttachment",
            &json!({
                "filename": "evil.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"bad")
            }),
        )
        .unwrap();
        assert_eq!(reader_upload["value"]["success"], false);
        assert_eq!(reader_upload["value"]["error"]["code"], "invalid");

        // 2. Reader cannot bypass check_reader_seed_scope using storageUrl without matching accountId+emailId
        let bypass_storage_only = dispatch(
            &mut reader,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": storage_url }),
        )
        .unwrap();
        assert_eq!(bypass_storage_only["value"]["success"], false);
        assert_eq!(bypass_storage_only["value"]["error"]["code"], "invalid");

        let bypass_wrong_acct = dispatch(
            &mut reader,
            "mail:fetchAttachmentBytes",
            &json!({ "accountId": "", "emailId": "msg-1", "attachmentId": "att-1" }),
        )
        .unwrap();
        assert_eq!(bypass_wrong_acct["value"]["success"], false);
        assert_eq!(bypass_wrong_acct["value"]["error"]["code"], "invalid");

        // 3. Non-test builds ignore any renderer-supplied tempDir on openAttachmentExternally
        let prod_dir =
            store::resolve_external_open_base(&json!({ "tempDir": "/tmp/attacker-dir" }), false);
        assert_eq!(
            prod_dir,
            std::env::temp_dir().join("morrow-mail-attachments")
        );
    }

    #[test]
    fn reader_can_fetch_from_readonly_mail_sqlite() {
        let dir = TempDirGuard::new("readonly-mail-db");
        seed_test_db(dir.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");
        let db_path = dir.path().join("mail.sqlite");
        let mut perms = fs::metadata(&db_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&db_path, perms).unwrap();

        let mut reader = StubHost::new(
            dir.path().to_path_buf(),
            Window::Reader,
            Some(json!({ "accountId": "acct-1", "messageId": "msg-1" })),
        );
        let fetched = dispatch(
            &mut reader,
            "mail:fetchAttachmentBytes",
            &json!({ "accountId": "acct-1", "emailId": "msg-1", "attachmentId": "att-1" }),
        )
        .unwrap();
        assert_eq!(fetched["value"]["success"], true);
        assert_eq!(fetched["value"]["data"]["type"], "Buffer");
        assert_eq!(fetched["value"]["data"]["encoding"], "base64");
        assert_eq!(
            STANDARD
                .decode(fetched["value"]["data"]["data"].as_str().unwrap())
                .unwrap(),
            b"hello world"
        );
    }

    #[test]
    fn upload_attachment_fails_explicitly_on_readonly_or_locked_sqlite_without_orphan_upload() {
        // Case A: read-only mail.sqlite must fail explicitly and not retain an in-memory upload.
        let dir_ro = TempDirGuard::new("upload-ro");
        seed_test_db(dir_ro.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");
        let db_ro = dir_ro.path().join("mail.sqlite");
        let mut perms = fs::metadata(&db_ro).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&db_ro, perms).unwrap();

        let mut compose_ro = StubHost::new(dir_ro.path().to_path_buf(), Window::Compose, None);
        let res_ro = dispatch(
            &mut compose_ro,
            "mail:uploadAttachment",
            &json!({
                "filename": "ro.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"readonly-should-fail")
            }),
        )
        .unwrap();
        assert_eq!(
            res_ro["value"]["success"], false,
            "upload to read-only mail.sqlite must fail: {res_ro}"
        );
        assert_eq!(res_ro["value"]["error"]["code"], "mail_db");
        assert_eq!(
            store::uploaded_blob_count(dir_ro.path()),
            0,
            "failed upload must not leave orphan entry in uploads map"
        );

        // Case B: SQLite locked by another EXCLUSIVE writer must fail explicitly without orphan upload.
        let dir_lock = TempDirGuard::new("upload-locked");
        seed_test_db(dir_lock.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");
        let locker = Connection::open(dir_lock.path().join("mail.sqlite")).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let mut compose_lock = StubHost::new(dir_lock.path().to_path_buf(), Window::Compose, None);
        let res_lock = dispatch(
            &mut compose_lock,
            "mail:uploadAttachment",
            &json!({
                "filename": "locked.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"locked-should-fail")
            }),
        )
        .unwrap();
        drop(locker);
        assert_eq!(
            res_lock["value"]["success"], false,
            "upload to locked mail.sqlite must fail: {res_lock}"
        );
        assert_eq!(res_lock["value"]["error"]["code"], "mail_db");
        assert_eq!(
            store::uploaded_blob_count(dir_lock.path()),
            0,
            "locked upload failure must not leave orphan entry in uploads map"
        );
    }

    #[test]
    fn r4_w1_bug4_db_persisted_upload_not_retained_and_nondb_uploads_bounded() {
        // 1. Persisted to blobs in mail.sqlite -> must NOT stay resident in ProfileRuntime.uploads.
        let dir_db = TempDirGuard::new("upload-persisted-no-leak");
        seed_test_db(dir_db.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");
        let mut compose_db = StubHost::new(dir_db.path().to_path_buf(), Window::Compose, None);
        let up_db = dispatch(
            &mut compose_db,
            "mail:uploadAttachment",
            &json!({
                "filename": "persisted.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"persisted-payload-bytes")
            }),
        )
        .unwrap();
        assert_eq!(up_db["value"]["success"], true);
        let url_db = up_db["value"]["data"]["storageUrl"].as_str().unwrap();
        assert_eq!(
            store::uploaded_blob_count(dir_db.path()),
            0,
            "persisted blob must not remain resident in ProfileRuntime.uploads"
        );
        let fetched_db = dispatch(
            &mut compose_db,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": url_db }),
        )
        .unwrap();
        assert_eq!(fetched_db["value"]["success"], true);

        // 2. No-DB mode (no mail.sqlite) -> ProfileRuntime.uploads enforces capacity bound & evicts oldest.
        let dir_nodb = TempDirGuard::new("upload-nodb-cap");
        let mut compose_nodb = StubHost::new(dir_nodb.path().to_path_buf(), Window::Compose, None);
        let chunk_24mb = STANDARD.encode(vec![b'x'; 24 * 1024 * 1024]);
        let mut urls = Vec::new();
        for i in 0..3 {
            let up = dispatch(
                &mut compose_nodb,
                "mail:uploadAttachment",
                &json!({
                    "filename": format!("big-{i}.bin"),
                    "mimeType": "application/octet-stream",
                    "fileBytes": &chunk_24mb
                }),
            )
            .unwrap();
            assert_eq!(up["value"]["success"], true);
            urls.push(up["value"]["data"]["storageUrl"].as_str().unwrap().to_owned());
        }
        // 3 * 24 MiB = 72 MiB > 64 MiB cap -> oldest upload must be evicted.
        assert!(
            store::uploaded_blob_count(dir_nodb.path()) <= 2,
            "no-DB uploads map exceeded 64 MiB capacity cap: count={}",
            store::uploaded_blob_count(dir_nodb.path())
        );
        let evicted = dispatch(
            &mut compose_nodb,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": &urls[0] }),
        )
        .unwrap();
        assert_eq!(evicted["value"]["success"], false);
        let kept = dispatch(
            &mut compose_nodb,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": &urls[2] }),
        )
        .unwrap();
        assert_eq!(kept["value"]["success"], true);

        // 3. Explicit send/discard & invalidate_account cleanup in no-DB mode.
        let up_acct = dispatch(
            &mut compose_nodb,
            "mail:uploadAttachment",
            &json!({
                "accountId": "acct-x",
                "filename": "acct-x.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"acct-x-bytes")
            }),
        )
        .unwrap();
        let url_acct = up_acct["value"]["data"]["storageUrl"]
            .as_str()
            .unwrap()
            .to_owned();
        store::release_uploads_from_payload(
            Some(dir_nodb.path()),
            &json!({ "attachments": [{ "storageUrl": &urls[2] }] }),
            true,
        );
        let after_send = dispatch(
            &mut compose_nodb,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": &urls[2] }),
        )
        .unwrap();
        assert_eq!(after_send["value"]["success"], false);

        store::invalidate_account(Some(dir_nodb.path()), "acct-x");
        let after_inv = dispatch(
            &mut compose_nodb,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": &url_acct }),
        )
        .unwrap();
        assert_eq!(after_inv["value"]["success"], false);
    }

    #[test]
    fn fetch_attachment_bytes_10mib_base64_wire_size_and_roundtrip() {
        let dir = TempDirGuard::new("base64-10mib");
        seed_test_db(dir.path(), b"From: a@b\r\nSubject: Hi\r\n\r\nBody");
        let mut compose = StubHost::new(dir.path().to_path_buf(), Window::Compose, None);

        const TEN_MIB: usize = 10 * 1024 * 1024;
        let payload: Vec<u8> = (0..TEN_MIB)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(17)) & 0xff) as u8)
            .collect();

        // Upload using the canonical base64 envelope object to verify decode_upload_bytes roundtrip.
        let up = dispatch(
            &mut compose,
            "mail:uploadAttachment",
            &json!({
                "filename": "ten-mib.pdf",
                "mimeType": "application/pdf",
                "fileBytes": crate::encode_ipc_bytes(&payload),
            }),
        )
        .unwrap();
        assert_eq!(up["value"]["success"], true);
        assert_eq!(up["value"]["data"]["size"], TEN_MIB);
        let storage_url = up["value"]["data"]["storageUrl"].as_str().unwrap();

        let fetched = dispatch(
            &mut compose,
            "mail:fetchAttachmentBytes",
            &json!({ "storageUrl": storage_url }),
        )
        .unwrap();
        assert_eq!(fetched["value"]["success"], true);
        assert_eq!(fetched["value"]["data"]["type"], "Buffer");
        assert_eq!(fetched["value"]["data"]["encoding"], "base64");

        let wire_json = serde_json::to_string(&fetched).unwrap();
        assert!(
            wire_json.len() < 14_100_000,
            "10 MiB Base64 wire JSON exceeded 14.1M bytes: {}",
            wire_json.len()
        );
        let decoded = STANDARD
            .decode(fetched["value"]["data"]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, payload);

        // Also accept { encoding: "base64", data } without "type" and reject invalid base64 fail-closed.
        let up_minimal = dispatch(
            &mut compose,
            "mail:uploadAttachment",
            &json!({
                "filename": "mini.bin",
                "mimeType": "application/octet-stream",
                "fileBytes": { "encoding": "base64", "data": STANDARD.encode(b"ok-bytes") },
            }),
        )
        .unwrap();
        assert_eq!(up_minimal["value"]["success"], true);

        let bad_b64 = dispatch(
            &mut compose,
            "mail:uploadAttachment",
            &json!({
                "filename": "bad.bin",
                "mimeType": "application/octet-stream",
                "fileBytes": { "encoding": "base64", "data": "!!!not-base64!!!" },
            }),
        )
        .unwrap();
        assert_eq!(bad_b64["value"]["success"], false);
        assert_eq!(bad_b64["value"]["error"]["code"], "invalid");
    }
}
