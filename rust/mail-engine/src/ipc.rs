#![forbid(unsafe_code)]

use crate::oauth_google::google_oauth_status;
use crate::storage::ok;
use crate::transport::{
    add_account, cancel_oauth, clear_google_oauth_cmd, connect_imap_smtp, discover_mail,
    folder_management_imap, grant_purpose, import_google_oauth_cmd, list_from_network,
    migrate_gmail, move_imap_folder, oauth_status_cmd, remove_account_cmd, send_mail,
    set_account_label_cmd, set_online,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_ipc_dispatcher::Window;
use morrow_mail_client::oauth_flow::Purpose;
use serde_json::{json, Value};

/// Handles the 17 Wave 2 B4-2 IPC channels owned by `morrow-mail-engine`:
/// discovery, IMAP/SMTP connection, OAuth PKCE/grants/migration/status,
/// Google Desktop client management, account lifecycle, online state,
/// network folder sync, and confirmed delivery (`mail:send`).
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    let window = host.window();
    if channel == "mail:send" {
        if !matches!(window, Window::Main | Window::Compose) {
            return None;
        }
    } else if window != Window::Main {
        return None;
    }
    let reply = match channel {
        "mail:discoverMail" => discover_mail(payload),
        "mail:connectImapSmtp" => connect_imap_smtp(host, payload),
        "mail:addAccount" => add_account(host, payload),
        "mail:migrateGmail" => migrate_gmail(host, payload),
        "mail:cancelOAuth" => cancel_oauth(host),
        "mail:oauthStatus" => oauth_status_cmd(host),
        "mail:googleOauthStatus" => ok(google_oauth_status(host.profile_dir())),
        "mail:importGoogleOauth" => import_google_oauth_cmd(host, payload),
        "mail:clearGoogleOauth" => clear_google_oauth_cmd(host),
        "mail:removeAccount" => remove_account_cmd(host, payload),
        "mail:setAccountLabel" => set_account_label_cmd(host, payload),
        "mail:setOnline" => {
            let online = payload["online"].as_bool() != Some(false);
            let current = set_online(online);
            host.emit_event("mail:syncStatus", json!({ "online": current }));
            ok(json!({ "online": current }))
        }
        "mail:listFromNetwork" => list_from_network(host, payload),
        "mail:moveFolder" => move_imap_folder(host, payload),
        "mail:folderManagement" => folder_management_imap(host, payload),
        "mail:send" => send_mail(host, payload),
        "mail:grantOrganize" => grant_purpose(host, payload, Purpose::Organize),
        "mail:grantVacation" => grant_purpose(host, payload, Purpose::Vacation),
        "mail:grantRules" => grant_purpose(host, payload, Purpose::Rules),
        _ => return None,
    };
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use rusqlite::Connection;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    type OpenUrlCb = Box<dyn FnMut(&str) -> Result<(), String>>;

    struct TestHost {
        dir: PathBuf,
        secrets: Mutex<HashMap<String, String>>,
        events: Vec<(String, Value)>,
        window: Window,
        opened_urls: Vec<String>,
        open_url_cb: Option<OpenUrlCb>,
    }

    impl TestHost {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("morrow-b42-engine-{name}-{nanos}"));
            std::fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                    id TEXT PRIMARY KEY,
                    email TEXT NOT NULL,
                    username TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    imap_host TEXT NOT NULL,
                    imap_port INTEGER NOT NULL,
                    imap_tls INTEGER NOT NULL,
                    smtp_host TEXT NOT NULL,
                    smtp_port INTEGER NOT NULL,
                    smtp_tls INTEGER NOT NULL,
                    delimiter TEXT NOT NULL DEFAULT '/',
                    auth_error TEXT,
                    created_at INTEGER NOT NULL,
                    display_name TEXT,
                    label TEXT,
                    auth_kind TEXT NOT NULL DEFAULT 'password',
                    mail_transport TEXT NOT NULL DEFAULT 'imap',
                    gmail_generation INTEGER,
                    send_as_json TEXT
                 );
                 CREATE TABLE folders (
                    account_id TEXT NOT NULL,
                    path TEXT NOT NULL,
                    name TEXT NOT NULL,
                    well_known TEXT,
                    provider_id TEXT,
                    uid_validity INTEGER,
                    unread INTEGER NOT NULL DEFAULT 0,
                    total INTEGER NOT NULL DEFAULT 0,
                    synced_at INTEGER,
                    PRIMARY KEY (account_id, path)
                 );
                 CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    folder_path TEXT NOT NULL,
                    uid INTEGER NOT NULL,
                    uid_validity INTEGER NOT NULL,
                    thread_id TEXT NOT NULL,
                    rfc_message_id TEXT,
                    subject TEXT NOT NULL DEFAULT '',
                    snippet TEXT NOT NULL DEFAULT '',
                    from_addr TEXT NOT NULL DEFAULT '',
                    from_address TEXT,
                    from_display_name TEXT,
                    to_json TEXT NOT NULL DEFAULT '[]',
                    cc_json TEXT NOT NULL DEFAULT '[]',
                    bcc_json TEXT NOT NULL DEFAULT '[]',
                    date_iso TEXT NOT NULL,
                    list_sort_ts INTEGER NOT NULL,
                    unread INTEGER NOT NULL DEFAULT 0,
                    is_draft INTEGER NOT NULL DEFAULT 0,
                    draft_pending INTEGER NOT NULL DEFAULT 0,
                    html_body TEXT,
                    text_body TEXT,
                    body_complete INTEGER NOT NULL DEFAULT 1,
                    gmail_id TEXT
                 );
                 CREATE TABLE scheduled_sends (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    send_at INTEGER NOT NULL,
                    status TEXT NOT NULL DEFAULT 'pending',
                    error TEXT,
                    message_id TEXT,
                    receipt_json TEXT,
                    created_at INTEGER NOT NULL
                 );",
            )
            .unwrap();
            Self {
                dir,
                secrets: Mutex::new(HashMap::new()),
                events: Vec::new(),
                window: Window::Main,
                opened_urls: Vec::new(),
                open_url_cb: None,
            }
        }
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
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.lock().unwrap().get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .lock()
                .unwrap()
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.lock().unwrap().remove(account).is_some())
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        fn open_external_url(&mut self, url: &str) -> Result<(), String> {
            self.opened_urls.push(url.to_owned());
            if let Some(cb) = self.open_url_cb.as_mut() {
                cb(url)
            } else {
                Err("External browser unavailable in stub host".to_owned())
            }
        }
    }

    #[test]
    fn discovery_google_oauth_config_and_account_lifecycle() {
        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        let mut host = TestHost::new("lifecycle");
        assert!(dispatch(&mut host, "mail:unknown", &json!({})).is_none());

        let disc = dispatch(
            &mut host,
            "mail:discoverMail",
            &json!({ "email": "ada@gmail.com" }),
        )
        .unwrap();
        assert_eq!(disc["value"]["success"], true);
        assert_eq!(disc["value"]["data"]["source"], "known");
        assert_eq!(disc["value"]["data"]["profile"], "gmail");

        let status0 = dispatch(&mut host, "mail:googleOauthStatus", &json!({})).unwrap();
        assert_eq!(status0["value"]["data"]["ready"], false);

        let web_reject = dispatch(
            &mut host,
            "mail:importGoogleOauth",
            &json!({ "json": r#"{"web":{"client_id":"a.apps.googleusercontent.com","client_secret":"s"}}"# }),
        )
        .unwrap();
        assert_eq!(web_reject["value"]["success"], false);
        assert_eq!(web_reject["value"]["error"]["code"], "invalid_google_oauth");

        let valid_json = r#"{"installed":{"client_id":"demo.apps.googleusercontent.com","client_secret":"demo-sec"}}"#;
        let imported = dispatch(
            &mut host,
            "mail:importGoogleOauth",
            &json!({ "json": valid_json }),
        )
        .unwrap();
        assert_eq!(imported["value"]["success"], true);
        assert_eq!(imported["value"]["data"]["ready"], true);
        assert_eq!(imported["value"]["data"]["imported"], true);

        let cleared = dispatch(&mut host, "mail:clearGoogleOauth", &json!({})).unwrap();
        assert_eq!(cleared["value"]["success"], true);
        assert_eq!(cleared["value"]["data"]["ready"], false);

        let online_off =
            dispatch(&mut host, "mail:setOnline", &json!({ "online": false })).unwrap();
        assert_eq!(online_off["value"]["data"]["online"], false);
        let online_on = dispatch(&mut host, "mail:setOnline", &json!({ "online": true })).unwrap();
        assert_eq!(online_on["value"]["data"]["online"], true);
    }

    #[test]
    fn imap_smtp_connect_sync_send_unknown_quarantine_and_remove() {
        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        let mut host = TestHost::new("imap-smtp");

        let imap_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_srv.local_addr().unwrap().port();
        let smtp_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let smtp_port = smtp_srv.local_addr().unwrap().port();

        let imap_handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = imap_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                s.write_all(b"* OK loopback IMAP\r\n").unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    if cmd.starts_with("A001 LOGIN ") {
                        s.write_all(b"A001 OK LOGIN completed\r\n").unwrap();
                    } else if cmd.starts_with("A002 LIST ") {
                        s.write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\Sent) \"/\" \"Sent\"\r\n* LIST (\\Drafts) \"/\" \"Drafts\"\r\nA002 OK LIST completed\r\n").unwrap();
                    } else if cmd.starts_with("A002 SELECT ") {
                        s.write_all(b"* 0 EXISTS\r\nA002 OK [READ-WRITE] SELECT completed\r\n")
                            .unwrap();
                    } else if cmd == "A003 LOGOUT" {
                        s.write_all(b"* BYE\r\nA003 OK LOGOUT\r\n").unwrap();
                        break;
                    }
                }
            }
        });

        let smtp_handle = thread::spawn(move || {
            for idx in 0..3 {
                let (mut s, _) = smtp_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                s.write_all(b"220 loopback ESMTP\r\n").unwrap();
                let mut in_data = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    if in_data {
                        if line == ".\r\n" {
                            in_data = false;
                            if idx == 2 {
                                // Drop after DATA dot to trigger Unknown + quarantine!
                                break;
                            }
                            s.write_all(b"250 2.0.0 Ok: queued as Q-B42\r\n").unwrap();
                        }
                        continue;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    if cmd.starts_with("EHLO") {
                        s.write_all(b"250-loopback\r\n250 AUTH PLAIN\r\n").unwrap();
                    } else if cmd.starts_with("AUTH PLAIN") {
                        s.write_all(b"235 2.7.0 Auth ok\r\n").unwrap();
                    } else if cmd.starts_with("MAIL FROM") || cmd.starts_with("RCPT TO") {
                        s.write_all(b"250 2.1.0 Ok\r\n").unwrap();
                    } else if cmd == "DATA" {
                        in_data = true;
                        s.write_all(b"354 End data\r\n").unwrap();
                    } else if cmd == "QUIT" {
                        s.write_all(b"221 Bye\r\n").unwrap();
                        break;
                    }
                }
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": imap_port, "smtpPort": smtp_port, "nowMs": 5000 }).to_string(),
        );

        let conn_res = dispatch(
            &mut host,
            "mail:connectImapSmtp",
            &json!({
                "profile": "custom",
                "email": "ada@example.test",
                "password": "pw",
                "custom": {
                    "imap": { "host": "127.0.0.1", "port": imap_port, "tls": false },
                    "smtp": { "host": "127.0.0.1", "port": smtp_port, "tls": false }
                }
            }),
        )
        .unwrap();
        assert_eq!(conn_res["value"]["success"], true);
        let acct_id = conn_res["value"]["data"]["id"].as_str().unwrap().to_owned();

        let labeled = dispatch(
            &mut host,
            "mail:setAccountLabel",
            &json!({ "accountId": acct_id, "label": "Work Box" }),
        )
        .unwrap();
        assert_eq!(labeled["value"]["success"], true);
        assert_eq!(labeled["value"]["data"]["label"], "Work Box");

        let listed = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": acct_id, "folderId": "INBOX", "limit": 50 }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true);
        assert_eq!(listed["value"]["data"]["total"], 0);

        // Spoofed From must fail!
        let spoof = dispatch(
            &mut host,
            "mail:send",
            &json!({
                "accountId": acct_id,
                "fromAddress": "spoof@evil.test",
                "to": ["bob@example.test"],
                "subject": "Hi",
                "body": "<p>Hi</p>"
            }),
        )
        .unwrap();
        assert_eq!(spoof["value"]["success"], false);
        assert_eq!(spoof["value"]["error"]["code"], "invalid_from");

        // Confirmed send
        let sent = dispatch(
            &mut host,
            "mail:send",
            &json!({
                "accountId": acct_id,
                "to": ["bob@example.test"],
                "subject": "Hello",
                "body": "<p>Hello</p>",
                "requestId": "req-ok-1"
            }),
        )
        .unwrap();
        assert_eq!(sent["value"]["success"], true);
        assert_eq!(
            sent["value"]["data"]["receiptId"],
            "2.0.0 Ok: queued as Q-B42"
        );

        // Post-DATA disconnect -> Unknown + quarantine!
        let unk = dispatch(
            &mut host,
            "mail:send",
            &json!({
                "accountId": acct_id,
                "to": ["bob@example.test"],
                "subject": "DropTest",
                "body": "<p>Drop</p>",
                "requestId": "req-drop-1"
            }),
        )
        .unwrap();
        assert_eq!(unk["value"]["success"], false);
        assert_eq!(unk["value"]["error"]["delivery"], "unknown");

        // Reissuing same payload with a NEW requestId must be quarantined!
        let quarantined = dispatch(
            &mut host,
            "mail:send",
            &json!({
                "accountId": acct_id,
                "to": ["bob@example.test"],
                "subject": "DropTest",
                "body": "<p>Drop</p>",
                "requestId": "req-drop-reissue"
            }),
        )
        .unwrap();
        assert_eq!(quarantined["value"]["success"], false);
        assert_eq!(
            quarantined["value"]["error"]["code"],
            "unknown_mutation_quarantined"
        );

        let removed = dispatch(
            &mut host,
            "mail:removeAccount",
            &json!({ "accountId": acct_id }),
        )
        .unwrap();
        assert_eq!(removed["value"]["success"], true);
        assert!(host.read_secret(&acct_id).unwrap().is_none());

        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        imap_handle.join().unwrap();
        smtp_handle.join().unwrap();
    }

    #[test]
    fn oauth_google_migration_microsoft_isolation_and_grants() {
        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        let mut host = TestHost::new("oauth-flow");

        let cid = "oauth-test.apps.googleusercontent.com";
        let _ = dispatch(
            &mut host,
            "mail:importGoogleOauth",
            &json!({ "json": json!({ "installed": { "client_id": cid, "client_secret": "g-sec" } }).to_string() }),
        )
        .unwrap();

        let token_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let token_port = token_srv.local_addr().unwrap().port();
        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();

        let ms_outlook_jwt = format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"aud":"https://outlook.office.com"}"#)
        );
        let ms_graph_jwt = format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"aud":"https://graph.microsoft.com"}"#)
        );
        let ms_id_token = format!(
            "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.{}.sig",
            URL_SAFE_NO_PAD.encode(
                json!({
                    "aud": crate::oauth_google::MICROSOFT_CLIENT_ID,
                    "iss": "https://login.microsoftonline.com/9188040d-6c67-4c5b-b112-36a304b66dad/v2.0",
                    "exp": 4_102_444_800_i64,
                    "email": "bob@outlook.com",
                    "name": "Bob"
                })
                .to_string()
                .as_bytes()
            )
        );

        let t_handle = thread::spawn(move || {
            for idx in 0..4 {
                let (mut s, _) = token_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = rest.trim().parse().unwrap_or(0);
                    }
                }
                let mut buf = vec![0u8; len];
                if len > 0 {
                    reader.read_exact(&mut buf).unwrap();
                }
                let form = String::from_utf8_lossy(&buf);
                let body = if idx == 0 {
                    // Google initial addAccount (IMAP only -> triggers migration later, or Bundle)
                    assert!(form.contains("code=code-g-1"));
                    json!({
                        "access_token": "g-access-1",
                        "refresh_token": "g-rt-1",
                        "expires_in": 3600,
                        "scope": "openid email https://www.googleapis.com/auth/gmail.modify"
                    })
                } else if idx == 1 {
                    // Google grantOrganize / grantVacation / grantRules bundle
                    json!({
                        "access_token": "g-access-2",
                        "refresh_token": "g-rt-2",
                        "expires_in": 3600,
                        "scope": "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic"
                    })
                } else if idx == 2 {
                    // Microsoft Dialog 1: Outlook IMAP/SMTP
                    json!({
                        "access_token": ms_outlook_jwt,
                        "refresh_token": "ms-rt-imap",
                        "id_token": ms_id_token,
                        "expires_in": 3600,
                        "scope": "openid profile email offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send"
                    })
                } else {
                    // Microsoft Dialog 2: Graph Bundle
                    json!({
                        "access_token": ms_graph_jwt,
                        "refresh_token": "ms-rt-bundle",
                        "expires_in": 3600,
                        "scope": "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite MailboxSettings.ReadWrite Mail.Read"
                    })
                }
                .to_string();
                s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        let a_handle = thread::spawn(move || {
            for _ in 0..7 {
                let (mut s, _) = api_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut len = 0usize;
                let mut auth_header = String::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some((name, val)) = h.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            len = val.trim().parse().unwrap_or(0);
                        } else if name.eq_ignore_ascii_case("authorization") {
                            auth_header = val.trim().to_owned();
                        }
                    }
                }
                let mut buf = vec![0u8; len];
                if len > 0 {
                    reader.read_exact(&mut buf).unwrap();
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let method = req_line.split_whitespace().next().unwrap_or("");
                let bearer = auth_header
                    .split_once(' ')
                    .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                    .map(|(_, tok)| tok.trim())
                    .unwrap_or("");
                let (status_line, resp) = match (method, target) {
                    ("GET", "/v1/userinfo") => {
                        ("200 OK", r#"{"email":"ada@gmail.com","name":"Ada"}"#)
                    }
                    ("GET", "/v1.0/me?$select=mail,userPrincipalName") => {
                        if morrow_mail_client::oauth_flow::jwt_audience(bearer).as_deref()
                            == Some("https://graph.microsoft.com")
                        {
                            (
                                "200 OK",
                                r#"{"mail":"bob@outlook.com","displayName":"Bob"}"#,
                            )
                        } else {
                            (
                                "401 Unauthorized",
                                r#"{"error":{"code":"InvalidAuthenticationToken","message":"Access token validation failure. Invalid audience."}}"#,
                            )
                        }
                    }
                    ("POST", "/gmail/v1/users/me/messages/send") => {
                        ("200 OK", r#"{"id":"gmail-sent-1"}"#)
                    }
                    ("GET", "/gmail/v1/users/me/profile?fields=historyId") => {
                        ("200 OK", r#"{"emailAddress":"ada@gmail.com","historyId":"500"}"#)
                    }
                    ("GET", "/gmail/v1/users/me/messages?labelIds=INBOX&maxResults=25") => {
                        ("200 OK", r#"{"messages":[{"id":"gm-1"}]}"#)
                    }
                    ("GET", t)
                        if t.starts_with(
                            "/gmail/v1/users/me/messages/gm-1?format=full&fields=",
                        ) =>
                    {
                        ("200 OK", r#"{"id":"gm-1","threadId":"th-1","snippet":"Hello","internalDate":"1700000000000","labelIds":["INBOX","UNREAD"],"payload":{"headers":[{"name":"Subject","value":"Welcome"},{"name":"From","value":"friend@example.test"}]}}"#)
                    }
                    _ => ("200 OK", r#"{}"#),
                };
                s.write_all(
                    format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({
                "tokenPort": token_port,
                "apiPort": api_port,
                "authCode": "code-g-1",
                "secondAuthCode": "code-ms-bundle",
                "nowMs": 10_000
            })
            .to_string(),
        );

        let g_add = dispatch(
            &mut host,
            "mail:addAccount",
            &json!({ "provider": "google" }),
        )
        .unwrap();
        assert_eq!(g_add["value"]["success"], true);
        let g_id = g_add["value"]["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(g_add["value"]["data"]["mailTransport"], "gmail_api");

        // grantVacation + grantRules + grantOrganize
        let g_vac = dispatch(
            &mut host,
            "mail:grantVacation",
            &json!({ "accountId": g_id }),
        )
        .unwrap();
        assert_eq!(g_vac["value"]["success"], true);
        assert_eq!(g_vac["value"]["data"]["api"], true);

        let g_rules =
            dispatch(&mut host, "mail:grantRules", &json!({ "accountId": g_id })).unwrap();
        assert_eq!(g_rules["value"]["success"], true);
        assert_eq!(g_rules["value"]["data"]["api"], true);

        let g_org = dispatch(
            &mut host,
            "mail:grantOrganize",
            &json!({ "accountId": g_id }),
        )
        .unwrap();
        assert_eq!(g_org["value"]["success"], true);
        assert_eq!(g_org["value"]["data"]["api"], true);

        // Gmail API listFromNetwork + send
        let g_list = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": g_id, "folderId": "INBOX" }),
        )
        .unwrap();
        assert_eq!(g_list["value"]["success"], true);
        assert_eq!(g_list["value"]["data"]["total"], 1);

        let g_send = dispatch(
            &mut host,
            "mail:send",
            &json!({
                "accountId": g_id,
                "to": ["friend@example.test"],
                "subject": "Gmail API Send",
                "body": "<p>Hi</p>",
                "requestId": "req-gmail-1"
            }),
        )
        .unwrap();
        assert_eq!(g_send["value"]["success"], true);
        assert_eq!(g_send["value"]["data"]["receiptId"], "gmail-sent-1");

        // Microsoft two-dialog addAccount (IMAP + separate Graph Bundle)
        let ms_add = dispatch(
            &mut host,
            "mail:addAccount",
            &json!({ "provider": "microsoft" }),
        )
        .unwrap();
        assert_eq!(ms_add["value"]["success"], true);
        let ms_id = ms_add["value"]["data"]["id"].as_str().unwrap().to_owned();
        assert!(host.read_secret(&ms_id).unwrap().is_some());
        assert!(host
            .read_secret(&format!("{ms_id}:bundle"))
            .unwrap()
            .is_some());

        let oauth_st = dispatch(&mut host, "mail:oauthStatus", &json!({})).unwrap();
        assert_eq!(oauth_st["value"]["success"], true);
        assert_eq!(
            oauth_st["value"]["data"]["accounts"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Cancel OAuth marks missing secret on oauth2 account
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES ('missing-oauth', 'lost@gmail.com', 'lost@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'imap')",
            [],
        )
        .unwrap();
        drop(db);
        let cancel_res = dispatch(&mut host, "mail:cancelOAuth", &json!({})).unwrap();
        assert_eq!(cancel_res["value"]["data"]["canceled"], true);

        // migrateGmail confirmation gate + successful migration
        let mig_unconfirmed = dispatch(
            &mut host,
            "mail:migrateGmail",
            &json!({ "accountId": "missing-oauth", "confirmed": false }),
        )
        .unwrap();
        assert_eq!(
            mig_unconfirmed["value"]["error"]["code"],
            "confirmation_required"
        );

        // Re-seed an existing Gmail OAuth IMAP account and migrate it to gmail_api
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES ('mig-acct', 'ada@gmail.com', 'ada@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 50, 'oauth2', 'imap')",
            [],
        )
        .unwrap();
        // Remove the earlier g_id account so email lookup targets mig-acct uniquely
        db.execute("DELETE FROM accounts WHERE id = ?1", [&g_id])
            .unwrap();
        drop(db);
        host.write_secret("mig-acct", r#"{"provider":"google","purpose":"imap","refreshToken":"old-rt","accessToken":"old-at","expiresAtMs":9999999999999}"#).unwrap();

        let token_srv2 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let token_port2 = token_srv2.local_addr().unwrap().port();
        let api_srv2 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port2 = api_srv2.local_addr().unwrap().port();
        let t2 = thread::spawn(move || {
            let (mut s, _) = token_srv2.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let body = json!({
                "access_token": "g-mig-access",
                "refresh_token": "g-mig-rt",
                "expires_in": 3600,
                "scope": "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic"
            })
            .to_string();
            s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });
        let a2 = thread::spawn(move || {
            let (mut s, _) = api_srv2.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let body = r#"{"email":"ada@gmail.com","name":"Ada"}"#;
            s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({
                "tokenPort": token_port2,
                "apiPort": api_port2,
                "authCode": "code-mig",
                "nowMs": 20_000
            })
            .to_string(),
        );
        let mig_ok = dispatch(
            &mut host,
            "mail:migrateGmail",
            &json!({ "accountId": "mig-acct", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(mig_ok["value"]["success"], true);
        assert_eq!(mig_ok["value"]["data"]["mailTransport"], "gmail_api");
        t2.join().unwrap();
        a2.join().unwrap();

        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        t_handle.join().unwrap();
        a_handle.join().unwrap();
    }

    #[test]
    fn non_main_windows_reject_account_channels_and_reader_rejects_send() {
        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        const ACCOUNT_CHANNELS: [&str; 16] = [
            "mail:discoverMail",
            "mail:connectImapSmtp",
            "mail:addAccount",
            "mail:migrateGmail",
            "mail:cancelOAuth",
            "mail:oauthStatus",
            "mail:googleOauthStatus",
            "mail:importGoogleOauth",
            "mail:clearGoogleOauth",
            "mail:removeAccount",
            "mail:setAccountLabel",
            "mail:setOnline",
            "mail:listFromNetwork",
            "mail:grantOrganize",
            "mail:grantVacation",
            "mail:grantRules",
        ];

        let mut host = TestHost::new("window-guard");
        for blocked in [
            Window::Reader,
            Window::AiSetup,
            Window::Translate,
            Window::ReceiptPdf,
        ] {
            host.window = blocked;
            assert!(
                dispatch(&mut host, "mail:send", &json!({})).is_none(),
                "{blocked:?} must reject mail:send"
            );
            for ch in ACCOUNT_CHANNELS {
                assert!(
                    dispatch(&mut host, ch, &json!({})).is_none(),
                    "{blocked:?} must reject {ch}"
                );
            }
        }

        host.window = Window::Compose;
        for ch in ACCOUNT_CHANNELS {
            assert!(
                dispatch(&mut host, ch, &json!({})).is_none(),
                "Compose must reject {ch}"
            );
        }
        assert!(dispatch(&mut host, "mail:send", &json!({})).is_some());

        // Fail-closed behavior on Main with missing accountId or uncredentialed cached account
        host.window = Window::Main;
        for (ch, payload) in [
            ("mail:connectImapSmtp", json!({})),
            ("mail:addAccount", json!({})),
            ("mail:listFromNetwork", json!({})),
            ("mail:send", json!({})),
        ] {
            let reply = dispatch(&mut host, ch, &payload).unwrap();
            assert_eq!(reply["value"]["success"], false, "{ch} must fail closed");
        }
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
             VALUES ('syn-live', 'owner@example.invalid', 'owner@example.invalid', 'custom', '', 993, 1, '', 465, 1, 1)",
            [],
        ).unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts)
             VALUES ('m1', 'syn-live', 'INBOX', 1, 1, 't1', 'Cached', '2026-01-01T00:00:00Z', 100)",
            [],
        ).unwrap();
        drop(db);
        let uncred = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "syn-live", "folderId": "INBOX" }),
        )
        .unwrap();
        assert_eq!(uncred["value"]["success"], false);
    }

    #[test]
    fn non_simulated_oauth_calls_open_external_url_before_wait() {
        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        struct EnvGuard;
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _cleanup = EnvGuard;

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({
                "installed": {
                    "client_id": "open-url-cid.apps.googleusercontent.com",
                    "client_secret": "open-url-csec"
                }
            })
            .to_string(),
        );
        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");

        // 1. When host.open_external_url fails, fail-closed immediately without 120s wait.
        let mut host = TestHost::new("open-url");
        let unavailable = dispatch(
            &mut host,
            "mail:addAccount",
            &json!({ "provider": "google" }),
        )
        .unwrap();
        assert_eq!(unavailable["value"]["success"], false);
        assert_eq!(unavailable["value"]["error"]["code"], "oauth_unavailable");
        assert_eq!(host.opened_urls.len(), 1);
        assert!(host.opened_urls[0].starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
        assert!(
            !host
                .events
                .iter()
                .any(|(ch, _)| ch == "mail:oauthAuthorizeUrl"),
            "sensitive OAuth URL must not be emitted on event bus"
        );

        // 2. When host.open_external_url launches and redirects back, loopback completes.
        let token_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let token_port = token_srv.local_addr().unwrap().port();
        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();

        let t_handle = thread::spawn(move || {
            let (mut s, _) = token_srv.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h == "\r\n" || h.is_empty() {
                    break;
                }
                if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = rest.trim().parse().unwrap_or(0);
                }
            }
            let mut buf = vec![0u8; len];
            if len > 0 {
                reader.read_exact(&mut buf).unwrap();
            }
            assert!(String::from_utf8_lossy(&buf).contains("code=live-open-url"));
            let body = json!({
                "access_token": "g-open-access",
                "refresh_token": "g-open-rt",
                "expires_in": 3600,
                "scope": "openid email https://mail.google.com/"
            })
            .to_string();
            s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });
        let a_handle = thread::spawn(move || {
            let (mut s, _) = api_srv.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let body = r#"{"email":"browser@gmail.com","name":"Browser User"}"#;
            s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "tokenPort": token_port, "apiPort": api_port, "nowMs": 10_000 }).to_string(),
        );
        host.open_url_cb = Some(Box::new(|raw_url| {
            let parsed = url::Url::parse(raw_url).map_err(|e| e.to_string())?;
            let mut redirect_uri = None;
            let mut state = None;
            for (k, v) in parsed.query_pairs() {
                if k == "redirect_uri" {
                    redirect_uri = Some(v.into_owned());
                } else if k == "state" {
                    state = Some(v.into_owned());
                }
            }
            let redirect = url::Url::parse(&redirect_uri.ok_or("missing redirect_uri")?)
                .map_err(|e| e.to_string())?;
            let port = redirect.port().ok_or("missing loopback port")?;
            let path = redirect.path().to_owned();
            let state = state.ok_or("missing state")?;
            thread::spawn(move || {
                let _ = morrow_mail_client::oauth_flow::loopback_http_request(
                    port,
                    "GET",
                    &format!("{path}?code=live-open-url&state={state}"),
                    &[],
                    None,
                );
            });
            Ok(())
        }));

        let ok_res = dispatch(
            &mut host,
            "mail:addAccount",
            &json!({ "provider": "google" }),
        )
        .unwrap();
        assert_eq!(ok_res["value"]["success"], true);
        assert_eq!(ok_res["value"]["data"]["email"], "browser@gmail.com");
        assert_eq!(host.opened_urls.len(), 2);

        t_handle.join().unwrap();
        a_handle.join().unwrap();
    }

    #[test]
    fn gmail_batch_sync_25_messages_loopback_commits_all_rows() {
        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        struct EnvGuard;
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _cleanup = EnvGuard;

        let mut host = TestHost::new("gmail-batch-25");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES ('g25', 'batch@gmail.com', 'batch@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'gmail_api')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders (account_id, path, name, well_known, provider_id)
             VALUES ('g25', 'INBOX', 'Inbox', 'inbox', 'INBOX')",
            [],
        )
        .unwrap();
        drop(db);

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-25.apps.googleusercontent.com", "client_secret": "sec-25" } }).to_string(),
        );
        host.write_secret(
            "g25",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-25.apps.googleusercontent.com",
                "accessToken": "access-25",
                "refreshToken": "rt-25",
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();
        let server_handle = thread::spawn(move || {
            for _ in 0..27 {
                let (mut s, _) = api_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let resp = if target.starts_with("/gmail/v1/users/me/profile") {
                    json!({ "emailAddress": "batch@gmail.com", "historyId": "2500" }).to_string()
                } else if target.starts_with("/gmail/v1/users/me/messages?") {
                    let ids: Vec<Value> = (0..25)
                        .map(|i| json!({ "id": format!("gm-{i}") }))
                        .collect();
                    json!({ "messages": ids }).to_string()
                } else {
                    let gid = target
                        .strip_prefix("/gmail/v1/users/me/messages/")
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("gm-0");
                    let idx: i64 = gid
                        .strip_prefix("gm-")
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0);
                    json!({
                        "id": gid,
                        "threadId": format!("th-{idx}"),
                        "snippet": format!("Snippet {idx}"),
                        "internalDate": format!("{}", 1_700_000_000_000i64 + idx),
                        "labelIds": if idx % 2 == 0 { json!(["INBOX", "UNREAD"]) } else { json!(["INBOX"]) },
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": format!("Batch {idx}") },
                                { "name": "From", "value": format!("Sender {idx} <s{idx}@example.test>") }
                            ]
                        }
                    })
                    .to_string()
                };
                s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "apiPort": api_port, "nowMs": 50_000 }).to_string(),
        );
        let res = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "g25", "folderId": "INBOX", "limit": 50 }),
        )
        .unwrap();
        assert_eq!(res["value"]["success"], true, "unexpected reply: {res}");
        assert_eq!(res["value"]["data"]["total"], 25);
        assert_eq!(res["value"]["data"]["emails"].as_array().unwrap().len(), 25);
        server_handle.join().unwrap();
    }

    #[test]
    fn gmail_label_sync_isolates_labels_prevents_empty_label_leak_and_prunes_removed_labels() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        struct EnvGuard;
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _cleanup = EnvGuard;

        let mut host = TestHost::new("gmail-label-audit");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES ('g-lbl', 'lbl@gmail.com', 'lbl@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'gmail_api');
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
                ('g-lbl', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                ('g-lbl', 'Work', 'Work', NULL, ''),
                ('g-lbl', 'Work/2026', '2026', NULL, 'Label_Work_2026'),
                ('g-lbl', '[Gmail]/All Mail', 'All Mail', 'all', '__gmail_all__');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, gmail_id) VALUES
                ('legacy-stale-work', 'g-lbl', 'Work', 10, 1, 'th-stale', 'Stale Removed Email', '2026-01-01T00:00:00Z', 100, 'gm-stale');",
        )
        .unwrap();
        drop(db);

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-lbl.apps.googleusercontent.com", "client_secret": "sec-lbl" } }).to_string(),
        );
        host.write_secret(
            "g-lbl",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-lbl.apps.googleusercontent.com",
                "accessToken": "access-lbl",
                "refreshToken": "rt-lbl",
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let work_removed = Arc::new(AtomicBool::new(false));
        let work_removed_srv = Arc::clone(&work_removed);
        let saw_empty_label_query = Arc::new(AtomicBool::new(false));
        let saw_empty_srv = Arc::clone(&saw_empty_label_query);

        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_srv);
        api_srv.set_nonblocking(true).unwrap();

        let server_handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = api_srv.accept() else {
                    thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                if target.contains("labelIds=&") || target.ends_with("labelIds=") {
                    saw_empty_srv.store(true, Ordering::SeqCst);
                }
                let resp = if target == "/gmail/v1/users/me/labels" {
                    json!({
                        "labels": [
                            { "id": "INBOX", "name": "INBOX" },
                            { "id": "Label_Work", "name": "Work" },
                            { "id": "Label_Work_2026", "name": "Work/2026" }
                        ]
                    })
                    .to_string()
                } else if target.starts_with("/gmail/v1/users/me/messages?labelIds=INBOX") {
                    json!({ "messages": [{ "id": "gm-shared" }, { "id": "gm-inbox-only" }] })
                        .to_string()
                } else if target.starts_with("/gmail/v1/users/me/messages?labelIds=Label_Work&") {
                    if work_removed_srv.load(Ordering::SeqCst) {
                        json!({ "messages": [] }).to_string()
                    } else {
                        // Also inject an irrelevant message & a trashed message to ensure detail verification drops them.
                        json!({
                            "messages": [
                                { "id": "gm-shared" },
                                { "id": "gm-wrong-label" },
                                { "id": "gm-trashed" }
                            ]
                        })
                        .to_string()
                    }
                } else if target.starts_with("/gmail/v1/users/me/messages?labelIds=Label_Work_2026")
                {
                    json!({ "messages": [{ "id": "gm-nested" }] }).to_string()
                } else if target == "/gmail/v1/users/me/messages?maxResults=25" {
                    json!({ "messages": [{ "id": "gm-shared" }, { "id": "gm-trashed" }] })
                        .to_string()
                } else {
                    let gid = target
                        .strip_prefix("/gmail/v1/users/me/messages/")
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("");
                    let (subj, labels): (&str, Value) = match gid {
                        "gm-shared" => {
                            if work_removed_srv.load(Ordering::SeqCst) {
                                ("Shared Msg", json!(["INBOX"]))
                            } else {
                                ("Shared Msg", json!(["INBOX", "Label_Work"]))
                            }
                        }
                        "gm-inbox-only" => ("Inbox Only", json!(["INBOX"])),
                        "gm-wrong-label" => ("Wrong Label Msg", json!(["INBOX"])),
                        "gm-trashed" => ("Trashed Msg", json!(["Label_Work", "TRASH"])),
                        "gm-nested" => ("Nested 2026", json!(["Label_Work_2026"])),
                        _ => ("Other", json!([])),
                    };
                    json!({
                        "id": gid,
                        "threadId": "th-1",
                        "snippet": subj,
                        "internalDate": "1700000000100",
                        "labelIds": labels,
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": subj },
                                { "name": "From", "value": "Sender <s@example.test>" }
                            ]
                        }
                    })
                    .to_string()
                };
                s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "apiPort": api_port, "nowMs": 60_000 }).to_string(),
        );

        // 1. Sync INBOX (gm-shared + gm-inbox-only).
        let inbox = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "g-lbl", "folderId": "INBOX" }),
        )
        .unwrap();
        assert_eq!(inbox["value"]["success"], true, "{inbox}");
        assert_eq!(inbox["value"]["data"]["total"], 2);

        // 2. Sync Work (provider_id was ''): must resolve Label_Work, keep only gm-shared, drop legacy-stale-work, gm-wrong-label, gm-trashed, and NEVER overwrite INBOX's gm-shared.
        let work = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "g-lbl", "folderId": "Work" }),
        )
        .unwrap();
        assert_eq!(work["value"]["success"], true, "{work}");
        assert!(
            !saw_empty_label_query.load(Ordering::SeqCst),
            "empty labelIds= leaked"
        );
        assert_eq!(work["value"]["data"]["total"], 1);
        assert_eq!(work["value"]["data"]["emails"][0]["subject"], "Shared Msg");

        // 3. Sync nested Work/2026: must stay isolated from Work.
        let nested = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "g-lbl", "folderId": "Work/2026" }),
        )
        .unwrap();
        assert_eq!(nested["value"]["success"], true, "{nested}");
        assert_eq!(nested["value"]["data"]["total"], 1);
        assert_eq!(
            nested["value"]["data"]["emails"][0]["subject"],
            "Nested 2026"
        );

        // 4. Sync All Mail (__gmail_all__): must exclude TRASH.
        let all_mail = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "g-lbl", "folderId": "[Gmail]/All Mail" }),
        )
        .unwrap();
        assert_eq!(all_mail["value"]["success"], true, "{all_mail}");
        assert_eq!(all_mail["value"]["data"]["total"], 1);

        // 5. Remove Label_Work remotely & re-sync Work: gm-shared must disappear from Work, while INBOX still keeps both gm-shared and gm-inbox-only.
        work_removed.store(true, Ordering::SeqCst);
        let work_after = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "g-lbl", "folderId": "Work" }),
        )
        .unwrap();
        assert_eq!(work_after["value"]["success"], true, "{work_after}");
        assert_eq!(work_after["value"]["data"]["total"], 0);

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let inbox_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g-lbl' AND folder_path = 'INBOX'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            inbox_count, 2,
            "INBOX copy must not be overwritten or pruned"
        );

        stop_srv.store(true, Ordering::SeqCst);
        server_handle.join().unwrap();
    }

    #[test]
    fn imap_sync_fetches_messages_updates_unread_uidvalidity_and_shrinks_total() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _cleanup = EnvReset;

        let mut host = TestHost::new("imap-sync-shrink");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES
                ('imap-pw', 'pw@example.test', 'pw@example.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, 100, 'password', 'imap'),
                ('imap-xo', 'xo@example.test', 'xo@example.test', 'outlook', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, 101, 'oauth2', 'imap');
             INSERT INTO folders (account_id, path, name, well_known, total, unread, uid_validity)
             VALUES
                ('imap-pw', 'INBOX', 'Inbox', 'inbox', 0, 0, 0),
                ('imap-xo', 'INBOX', 'Inbox', 'inbox', 0, 0, 0);",
        )
        .unwrap();
        drop(db);
        host.write_secret("imap-pw", "pw-secret-99").unwrap();
        host.write_secret(
            "imap-xo",
            &json!({
                "provider": "microsoft",
                "purpose": "imap",
                "accessToken": "xo-access-1",
                "refreshToken": "xo-refresh-1",
                "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let deleted_one = Arc::new(AtomicBool::new(false));
        let deleted_srv = Arc::clone(&deleted_one);
        let saw_xoauth2 = Arc::new(AtomicBool::new(false));
        let xoauth2_srv = Arc::clone(&saw_xoauth2);
        let session_count = Arc::new(AtomicUsize::new(0));
        let sessions_srv = Arc::clone(&session_count);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = srv.local_addr().unwrap().port();
        srv.set_nonblocking(true).unwrap();

        let handle = thread::spawn(move || {
            let msg1_hdr = b"From: Alice <alice@example.test>\r\nTo: pw@example.test\r\nSubject: First Unread\r\nDate: Mon, 08 Dec 2026 10:00:00 +0000\r\nMessage-ID: <m1@example.test>\r\n\r\n";
            let msg1_body = b"Hello from IMAP body one";
            let msg2_hdr = b"From: Bob <bob@example.test>\r\nTo: pw@example.test\r\nSubject: Second Read\r\nDate: Mon, 08 Dec 2026 11:00:00 +0000\r\nMessage-ID: <m2@example.test>\r\n\r\n";
            let msg2_body = b"Second body already seen";

            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = srv.accept() else {
                    thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                sessions_srv.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(s.try_clone().unwrap());
                s.write_all(b"* OK mock IMAP ready\r\n").unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let tag = cmd.split_whitespace().next().unwrap_or("");
                    if cmd.starts_with("A001 LOGIN ") {
                        s.write_all(b"A001 OK LOGIN completed\r\n").unwrap();
                    } else if cmd.starts_with("A001 AUTHENTICATE XOAUTH2 ") {
                        xoauth2_srv.store(true, Ordering::SeqCst);
                        s.write_all(b"A001 OK AUTHENTICATE completed\r\n").unwrap();
                    } else if cmd.starts_with("A002 SELECT ") {
                        let exists = if deleted_srv.load(Ordering::SeqCst) {
                            1
                        } else {
                            2
                        };
                        s.write_all(
                            format!(
                                "* {exists} EXISTS\r\n* OK [UIDVALIDITY 777] ok\r\nA002 OK [READ-WRITE] SELECT completed\r\n"
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                    } else if cmd.contains("UID SEARCH ") {
                        let start_uid = cmd
                            .split("UID SEARCH UID ")
                            .nth(1)
                            .and_then(|r| r.split(':').next())
                            .and_then(|n| n.trim().parse::<i64>().ok())
                            .unwrap_or(1);
                        let mut uids = if deleted_srv.load(Ordering::SeqCst) {
                            vec![11]
                        } else {
                            vec![10, 11]
                        };
                        uids.retain(|&u| u >= start_uid);
                        let joined = uids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" ");
                        let search_line = if joined.is_empty() {
                            "* SEARCH\r\n".to_owned()
                        } else {
                            format!("* SEARCH {joined}\r\n")
                        };
                        s.write_all(
                            format!("{search_line}{tag} OK SEARCH completed\r\n").as_bytes(),
                        )
                        .unwrap();
                    } else if cmd.contains("UID FETCH ") {
                        let req_uids: Vec<i64> = cmd
                            .split("UID FETCH ")
                            .nth(1)
                            .and_then(|r| r.split_whitespace().next())
                            .unwrap_or("")
                            .split(',')
                            .filter_map(|u| u.parse::<i64>().ok())
                            .collect();
                        let mut out = Vec::new();
                        if !deleted_srv.load(Ordering::SeqCst)
                            && (req_uids.is_empty() || req_uids.contains(&10))
                        {
                            out.extend_from_slice(
                                format!(
                                    "* 1 FETCH (UID 10 FLAGS () INTERNALDATE \"08-Dec-2026 10:00:00 +0000\" BODY[HEADER] {{{}}}\r\n",
                                    msg1_hdr.len()
                                )
                                .as_bytes(),
                            );
                            out.extend_from_slice(msg1_hdr);
                            out.extend_from_slice(
                                format!(" BODY[TEXT]<0> {{{}}}\r\n", msg1_body.len()).as_bytes(),
                            );
                            out.extend_from_slice(msg1_body);
                            out.extend_from_slice(b")\r\n");
                        }
                        if req_uids.is_empty() || req_uids.contains(&11) {
                            out.extend_from_slice(
                                format!(
                                    "* 2 FETCH (UID 11 FLAGS (\\Seen) INTERNALDATE \"08-Dec-2026 11:00:00 +0000\" BODY[HEADER] {{{}}}\r\n",
                                    msg2_hdr.len()
                                )
                                .as_bytes(),
                            );
                            out.extend_from_slice(msg2_hdr);
                            out.extend_from_slice(
                                format!(" BODY[TEXT]<0> {{{}}}\r\n", msg2_body.len()).as_bytes(),
                            );
                            out.extend_from_slice(msg2_body);
                            out.extend_from_slice(b")\r\n");
                        }
                        out.extend_from_slice(
                            format!("{tag} OK UID FETCH completed\r\n").as_bytes(),
                        );
                        s.write_all(&out).unwrap();
                    } else if cmd.ends_with(" LOGOUT") {
                        s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                            .unwrap();
                        break;
                    }
                }
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": port, "nowMs": 90_000 }).to_string(),
        );

        // 1. Initial sync (2 messages: 1 unread, 1 seen)
        let first = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "imap-pw", "folderId": "INBOX", "limit": 50 }),
        )
        .unwrap();
        assert_eq!(first["value"]["success"], true, "{first}");
        assert_eq!(first["value"]["data"]["total"], 2);
        assert_eq!(
            first["value"]["data"]["emails"][0]["subject"],
            "Second Read"
        );
        assert_eq!(
            first["value"]["data"]["emails"][1]["subject"],
            "First Unread"
        );

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (tot1, unr1, uv1): (i64, i64, i64) = db
            .query_row(
                "SELECT total, unread, uid_validity FROM folders WHERE account_id = 'imap-pw' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((tot1, unr1, uv1), (2, 1, 777));
        let body1: String = db
            .query_row(
                "SELECT text_body FROM messages WHERE account_id = 'imap-pw' AND uid = 10",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body1, "Hello from IMAP body one");
        drop(db);

        // 2. Server deletes unread UID 10 -> folders.total MUST shrink 2 -> 1 and unread 1 -> 0
        deleted_one.store(true, Ordering::SeqCst);
        let second = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "imap-pw", "folderId": "INBOX", "limit": 50 }),
        )
        .unwrap();
        assert_eq!(second["value"]["success"], true, "{second}");
        assert_eq!(second["value"]["data"]["total"], 1);

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (tot2, unr2): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'imap-pw' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (tot2, unr2),
            (1, 0),
            "folders.total must shrink when server deletes messages"
        );
        drop(db);

        // 3. XOAUTH2 IMAP sync works too
        let xo_res = dispatch(
            &mut host,
            "mail:listFromNetwork",
            &json!({ "accountId": "imap-xo", "folderId": "INBOX", "limit": 50 }),
        )
        .unwrap();
        assert_eq!(xo_res["value"]["success"], true, "{xo_res}");
        assert_eq!(xo_res["value"]["data"]["total"], 1);
        assert!(saw_xoauth2.load(Ordering::SeqCst));
        assert!(session_count.load(Ordering::SeqCst) >= 3);

        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
    }

    #[test]
    fn imap_folder_management_create_and_move_folder_password_and_xoauth2() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex as StdMutex};

        let _env_guard = crate::test_support::GlobalTestGuard::acquire();
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _cleanup = EnvReset;

        let mut host = TestHost::new("imap-folder-ops");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, created_at, auth_kind, mail_transport, gmail_generation)
             VALUES
                ('imap-pw', 'pw@example.test', 'pw@example.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 100, 'password', 'imap', 2),
                ('imap-xo', 'xo@example.test', 'xo@example.test', 'outlook', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 101, 'oauth2', 'imap', 3);
             INSERT INTO folders (account_id, path, name, well_known)
             VALUES
                ('imap-pw', 'INBOX', 'Inbox', 'inbox'),
                ('imap-pw', 'Projects', 'Projects', NULL),
                ('imap-pw', 'Projects/Q4', 'Q4', NULL),
                ('imap-pw', 'Clients', 'Clients', NULL),
                ('imap-xo', 'INBOX', 'Inbox', 'inbox'),
                ('imap-xo', 'Work', 'Work', NULL);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts)
             VALUES
                ('m-proj', 'imap-pw', 'Projects', 1, 1, 't1', 'Proj', '2026-12-08T00:00:00Z', 100),
                ('m-q4', 'imap-pw', 'Projects/Q4', 2, 1, 't2', 'Q4', '2026-12-08T00:00:00Z', 101);",
        )
        .unwrap();
        drop(db);
        host.write_secret("imap-pw", "pw-secret-123").unwrap();
        host.write_secret(
            "imap-xo",
            &json!({
                "provider": "microsoft",
                "purpose": "imap",
                "accessToken": "xo-tok-2",
                "refreshToken": "xo-rt-2",
                "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let mailboxes = Arc::new(StdMutex::new(vec![
            "INBOX".to_owned(),
            "Projects".to_owned(),
            "Projects/Q4".to_owned(),
            "Clients".to_owned(),
            "Work".to_owned(),
        ]));
        let commands = Arc::new(StdMutex::new(Vec::<String>::new()));
        let mb_srv = Arc::clone(&mailboxes);
        let cmd_srv = Arc::clone(&commands);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = srv.local_addr().unwrap().port();
        srv.set_nonblocking(true).unwrap();

        let handle = thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = srv.accept() else {
                    thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                s.write_all(b"* OK mock IMAP folder server\r\n").unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']).to_owned();
                    cmd_srv.lock().unwrap().push(cmd.clone());
                    let tag = cmd.split_whitespace().next().unwrap_or("");
                    if cmd.starts_with("A001 LOGIN ")
                        || cmd.starts_with("A001 AUTHENTICATE XOAUTH2 ")
                    {
                        s.write_all(b"A001 OK auth ok\r\n").unwrap();
                    } else if let Some(rest) = cmd.strip_prefix(&format!("{tag} CREATE ")) {
                        let name = rest.trim().trim_matches('"').to_owned();
                        mb_srv.lock().unwrap().push(name);
                        s.write_all(format!("{tag} OK CREATE completed\r\n").as_bytes())
                            .unwrap();
                    } else if let Some(rest) = cmd.strip_prefix(&format!("{tag} RENAME ")) {
                        let args: Vec<&str> = rest.split('"').collect();
                        if args.len() >= 4 {
                            let from = args[1].to_owned();
                            let to = args[3].to_owned();
                            let prefix = format!("{from}/");
                            let mut guard = mb_srv.lock().unwrap();
                            for item in guard.iter_mut() {
                                if *item == from {
                                    *item = to.clone();
                                } else if item.starts_with(&prefix) {
                                    let suffix = item[from.len()..].to_owned();
                                    *item = format!("{to}{suffix}");
                                }
                            }
                        }
                        s.write_all(format!("{tag} OK RENAME completed\r\n").as_bytes())
                            .unwrap();
                    } else if let Some(rest) = cmd.strip_prefix(&format!("{tag} LIST \"\" ")) {
                        let pattern = rest.trim().trim_matches('"');
                        let guard = mb_srv.lock().unwrap();
                        for item in guard.iter() {
                            if pattern == "*" || item == pattern {
                                s.write_all(
                                    format!("* LIST (\\HasNoChildren) \"/\" \"{item}\"\r\n")
                                        .as_bytes(),
                                )
                                .unwrap();
                            }
                        }
                        s.write_all(format!("{tag} OK LIST completed\r\n").as_bytes())
                            .unwrap();
                    } else if cmd.ends_with(" LOGOUT") {
                        s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                            .unwrap();
                        break;
                    }
                }
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": port, "nowMs": 95_000 }).to_string(),
        );

        // 1. CRLF / NUL injection must be rejected before any TCP traffic
        let crlf_create = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "create", "accountId": "imap-pw", "name": "Bad\r\nCREATE Evil", "expectedEpoch": 2 }),
        )
        .unwrap();
        assert_eq!(crlf_create["value"]["success"], false);
        let nul_move = dispatch(
            &mut host,
            "mail:moveFolder",
            &json!({ "accountId": "imap-pw", "folderId": "Projects\0Evil", "destinationId": "Clients" }),
        )
        .unwrap();
        assert_eq!(nul_move["value"]["success"], false);
        assert!(commands.lock().unwrap().is_empty());

        // 2. Non-Main windows must reject mail:moveFolder and mail:folderManagement
        host.window = Window::Reader;
        assert!(dispatch(&mut host, "mail:moveFolder", &json!({})).is_none());
        assert!(dispatch(&mut host, "mail:folderManagement", &json!({})).is_none());
        host.window = Window::Main;

        // 3. Password IMAP review + CREATE (root) + LIST readback
        let rev = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "review", "intent": "create", "accountId": "imap-pw", "expectedEpoch": 2 }),
        )
        .unwrap();
        assert_eq!(rev["value"]["success"], true, "{rev}");
        let rev_id = rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_owned();
        let created = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "create", "accountId": "imap-pw", "reviewId": rev_id, "name": "Invoices", "expectedEpoch": 2 }),
        )
        .unwrap();
        assert_eq!(created["value"]["success"], true, "{created}");
        assert_eq!(created["value"]["data"]["path"], "Invoices");

        // 4. XOAUTH2 IMAP CREATE (subfolder under Work)
        let xo_created = dispatch(
            &mut host,
            "mail:folderManagement",
            &json!({ "action": "create", "accountId": "imap-xo", "parentId": "Work", "name": "2026", "expectedEpoch": 3 }),
        )
        .unwrap();
        assert_eq!(xo_created["value"]["success"], true, "{xo_created}");
        assert_eq!(xo_created["value"]["data"]["path"], "Work/2026");

        // 5. Password IMAP mail:moveFolder (RENAME Projects -> Clients/Projects + child Projects/Q4 -> Clients/Projects/Q4)
        let moved = dispatch(
            &mut host,
            "mail:moveFolder",
            &json!({ "accountId": "imap-pw", "folderId": "Projects", "destinationId": "Clients" }),
        )
        .unwrap();
        assert_eq!(moved["value"]["success"], true, "{moved}");
        assert_eq!(moved["value"]["data"]["id"], "Clients/Projects");

        // 6. XOAUTH2 IMAP mail:moveFolder (RENAME Work/2026 -> top-level 2026)
        let xo_moved = dispatch(
            &mut host,
            "mail:moveFolder",
            &json!({ "accountId": "imap-xo", "folderId": "Work/2026", "destinationId": "" }),
        )
        .unwrap();
        assert_eq!(xo_moved["value"]["success"], true, "{xo_moved}");
        assert_eq!(xo_moved["value"]["data"]["id"], "2026");

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let inv_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'imap-pw' AND path = 'Invoices'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inv_count, 1);
        let q4_msg_folder: String = db
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'm-q4'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(q4_msg_folder, "Clients/Projects/Q4");
        let xo_folder_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'imap-xo' AND path = '2026'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(xo_folder_count, 1);

        let recorded_cmds = commands.lock().unwrap();
        assert!(recorded_cmds
            .iter()
            .any(|c| c.contains("CREATE \"Invoices\"")));
        assert!(recorded_cmds
            .iter()
            .any(|c| c.contains("CREATE \"Work/2026\"")));
        assert!(recorded_cmds
            .iter()
            .any(|c| c.contains("RENAME \"Projects\" \"Clients/Projects\"")));
        assert!(recorded_cmds
            .iter()
            .any(|c| c.contains("RENAME \"Work/2026\" \"2026\"")));

        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
    }
}
