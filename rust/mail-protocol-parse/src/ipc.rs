use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use serde_json::{json, Value};

use crate::unsubscribe::{execute_unsubscribe_with_live, SourceRecord, UnsubscribeError};

/// Handles IPC channels owned by `morrow-mail-protocol-parse`.
/// Returns `None` when the channel belongs elsewhere or comes from a non-mail window.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    dispatch_with_live(
        host,
        channel,
        payload,
        false,
        &mut |_, _| {
            Err(UnsubscribeError::Unavailable(
                "This message has no supported unsubscribe option.",
            ))
        },
        &mut |_| None,
    )
}

pub fn dispatch_with_live(
    host: &mut dyn SpokeHost,
    channel: &str,
    payload: &Value,
    allow_loopback_url: bool,
    load_fallback: &mut dyn FnMut(&str, &str) -> Result<SourceRecord, UnsubscribeError>,
    fetch_raw_fallback: &mut dyn FnMut(&SourceRecord) -> Option<Vec<u8>>,
) -> Option<Value> {
    if channel != "mail:unsubscribe" {
        return None;
    }
    if !matches!(host.window(), Window::Main | Window::Reader) {
        return None;
    }
    if host.window() == Window::Reader {
        let Some(seed) = host.reader_seed() else {
            return Some(wrap_live_result(Err(error_envelope(
                "invalid",
                "Reader window is not bound.",
            ))));
        };
        let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
        let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
        let req_acc = payload
            .get("accountId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let req_msg = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
        if seed_acc.is_empty() || seed_msg.is_empty() || req_acc != seed_acc || req_msg != seed_msg
        {
            return Some(wrap_live_result(Err(error_envelope(
                "invalid",
                "Action does not belong to this reader.",
            ))));
        }
    }
    Some(handle_unsubscribe_with_live(
        host,
        payload,
        allow_loopback_url,
        load_fallback,
        fetch_raw_fallback,
    ))
}

#[allow(dead_code)]
pub(crate) fn handle_unsubscribe(
    host: &mut dyn SpokeHost,
    payload: &Value,
    allow_loopback_url: bool,
) -> Value {
    handle_unsubscribe_with_live(
        host,
        payload,
        allow_loopback_url,
        &mut |_, _| {
            Err(UnsubscribeError::Unavailable(
                "This message has no supported unsubscribe option.",
            ))
        },
        &mut |_| None,
    )
}

fn handle_unsubscribe_with_live(
    host: &mut dyn SpokeHost,
    payload: &Value,
    allow_loopback_url: bool,
    load_fallback: &mut dyn FnMut(&str, &str) -> Result<SourceRecord, UnsubscribeError>,
    fetch_raw_fallback: &mut dyn FnMut(&SourceRecord) -> Option<Vec<u8>>,
) -> Value {
    let Some(map) = payload.as_object() else {
        return wrap_live_result(Ok(json!({
            "status": "unavailable",
            "message": "Select a message in its owning mailbox."
        })));
    };
    // Never accept URL, metadata, sender, or authentication assertions from IPC.
    if map
        .keys()
        .any(|k| !matches!(k.as_str(), "accountId" | "emailId" | "confirmed"))
    {
        return wrap_live_result(Ok(json!({
            "status": "unavailable",
            "message": "Select a message in its owning mailbox."
        })));
    }
    let Some(account_id) = map.get("accountId").and_then(Value::as_str) else {
        return wrap_live_result(Ok(json!({
            "status": "unavailable",
            "message": "Select a message in its owning mailbox."
        })));
    };
    let Some(email_id) = map.get("emailId").and_then(Value::as_str) else {
        return wrap_live_result(Ok(json!({
            "status": "unavailable",
            "message": "Select a message in its owning mailbox."
        })));
    };
    let confirmed = map
        .get("confirmed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(profile_dir) = host.profile_dir().map(|p| p.to_path_buf()) else {
        return wrap_live_result(Err(error_envelope(
            "unsubscribe",
            "The unsubscribe action could not be prepared. No automatic retry was made.",
        )));
    };
    let host_runtime = host
        .runtime_handle()
        .and_then(|handle| handle.downcast_ref::<tokio::runtime::Handle>().cloned());
    match crate::unsubscribe::with_runtime_handle(host_runtime, || {
        execute_unsubscribe_with_live(
            &profile_dir,
            account_id,
            email_id,
            confirmed,
            allow_loopback_url,
            load_fallback,
            fetch_raw_fallback,
            &mut |url| host.open_external_url(url),
        )
    }) {
        Ok(outcome) => wrap_live_result(Ok(outcome)),
        Err(UnsubscribeError::Unavailable(msg)) => wrap_live_result(Ok(json!({
            "status": "unavailable",
            "message": msg,
        }))),
        Err(UnsubscribeError::Invalid(msg)) => {
            wrap_live_result(Err(error_envelope("unsubscribe", msg)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unsubscribe::sha256_digest;
    use morrow_ipc_dispatcher::Window;
    use std::{
        collections::HashMap,
        fs,
        io::{Read, Write},
        net::TcpListener,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TestHost {
        dir: PathBuf,
        events: Vec<(String, Value)>,
        opened_urls: Vec<String>,
        open_external_result: Result<(), String>,
    }

    impl TestHost {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("morrow-unsub-test-{name}-{unique}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("unsubscribe-sources")).unwrap();
            Self {
                dir,
                events: Vec::new(),
                opened_urls: Vec::new(),
                open_external_result: Ok(()),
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
        fn open_external_url(&mut self, url: &str) -> Result<(), String> {
            self.opened_urls.push(url.to_string());
            self.open_external_result.clone()
        }
    }

    fn base64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    type RecordedPost = (String, HashMap<String, String>);

    #[derive(Clone, Default)]
    struct RecordedRequests {
        posts: Arc<Mutex<Vec<RecordedPost>>>,
        post_count: Arc<AtomicUsize>,
    }

    fn spawn_loopback_server(redirect_location: Option<&'static str>) -> (u16, RecordedRequests) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded = RecordedRequests::default();
        let rec_clone = recorded.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut lines = req.split("\r\n");
                let req_line = lines.next().unwrap_or("");
                let mut headers = HashMap::new();
                for line in lines.by_ref() {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                if req_line.starts_with("POST /verify-dkim ") {
                    let resp = "{\"valid\":true}";
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    );
                    let _ = stream.write_all(reply.as_bytes());
                } else if req_line.starts_with("POST /unsub ") {
                    rec_clone.post_count.fetch_add(1, Ordering::SeqCst);
                    rec_clone.posts.lock().unwrap().push((body, headers));
                    let reply = if let Some(loc) = redirect_location {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                            .to_string()
                    };
                    let _ = stream.write_all(reply.as_bytes());
                }
            }
        });
        (port, recorded)
    }

    #[test]
    fn rfc8058_one_click_requires_fresh_dkim_and_sends_single_redirect_free_post() {
        let (port, recorded) = spawn_loopback_server(None);
        let mut host = TestHost::new("oneclick");
        let body = "Hello subscriber\r\n";
        let bh = base64_encode(&sha256_digest(body.as_bytes()));
        let raw_mail = format!(
            "From: list@example.com\r\n\
             List-Unsubscribe: <http://127.0.0.1:{port}/unsub>, <mailto:leave@example.com>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             DKIM-Signature: v=1; a=rsa-sha256; d=example.com; s=sel1; c=simple/simple; h=from:list-unsubscribe:list-unsubscribe-post; bh={bh}; b=c2lnbmF0dXJl\r\n\
             \r\n\
             {body}"
        );
        fs::write(
            host.dir.join("unsubscribe-sources/msg-1.json"),
            serde_json::to_vec(&json!({
                "accountId": "acc-1",
                "emailId": "msg-1",
                "accountEmail": "me@example.com",
                "sender": "list@example.com",
                "identity": "id-1",
                "rawMessage": raw_mail,
                "dkimVerifyEndpoint": format!("http://127.0.0.1:{port}/verify-dkim"),
                "nowEpochSecs": 1700000000u64,
            }))
            .unwrap(),
        )
        .unwrap();

        let reply = handle_unsubscribe(
            &mut host,
            &json!({ "accountId": "acc-1", "emailId": "msg-1", "confirmed": true }),
            true,
        );
        assert_eq!(reply["value"]["success"], true);
        assert_eq!(reply["value"]["data"]["status"], "requested");
        assert_eq!(recorded.post_count.load(Ordering::SeqCst), 1);
        let posts = recorded.posts.lock().unwrap();
        assert_eq!(posts[0].0, "List-Unsubscribe=One-Click");
        assert_eq!(
            posts[0].1.get("content-type").map(String::as_str),
            Some("application/x-www-form-urlencoded")
        );
        assert!(!posts[0].1.contains_key("cookie"));
        assert!(!posts[0].1.contains_key("authorization"));
    }

    #[test]
    fn auth_results_never_authorizes_post_and_redirects_are_refused_without_retry() {
        let (port, recorded) = spawn_loopback_server(Some("https://evil.example/bounce"));
        let mut host = TestHost::new("dkim-gate");

        // Case A: Only Authentication-Results, no valid DKIM -> falls back to mailto draft, zero POST.
        let forged_mail = format!(
            "From: list@example.com\r\n\
             Authentication-Results: mx.example.com; dkim=pass\r\n\
             List-Unsubscribe: <http://127.0.0.1:{port}/unsub>, <mailto:leave@example.com>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             \r\n\
             Tampered body\r\n"
        );
        fs::write(
            host.dir.join("unsubscribe-sources/msg-forged.json"),
            serde_json::to_vec(&json!({
                "accountId": "acc-1",
                "emailId": "msg-forged",
                "accountEmail": "me@example.com",
                "sender": "list@example.com",
                "identity": "id-forged",
                "rawMessage": forged_mail,
                "dkimVerifyEndpoint": format!("http://127.0.0.1:{port}/verify-dkim"),
            }))
            .unwrap(),
        )
        .unwrap();

        let forged_reply = handle_unsubscribe(
            &mut host,
            &json!({ "accountId": "acc-1", "emailId": "msg-forged", "confirmed": true }),
            true,
        );
        assert_eq!(forged_reply["value"]["data"]["status"], "draft");
        assert_eq!(recorded.post_count.load(Ordering::SeqCst), 0);

        // Case B: Valid DKIM -> endpoint responds 302 redirect -> rejected once, zero redirect/retry.
        let body = "Real body\r\n";
        let bh = base64_encode(&sha256_digest(body.as_bytes()));
        let redirect_mail = format!(
            "From: list@example.com\r\n\
             List-Unsubscribe: <http://127.0.0.1:{port}/unsub>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             DKIM-Signature: v=1; a=ed25519-sha256; d=example.com; s=sel1; c=simple/simple; h=from:list-unsubscribe:list-unsubscribe-post; bh={bh}; b=c2ln\r\n\
             \r\n\
             {body}"
        );
        fs::write(
            host.dir.join("unsubscribe-sources/msg-302.json"),
            serde_json::to_vec(&json!({
                "accountId": "acc-1",
                "emailId": "msg-302",
                "accountEmail": "me@example.com",
                "sender": "list@example.com",
                "identity": "id-302",
                "rawMessage": redirect_mail,
                "dkimVerifyEndpoint": format!("http://127.0.0.1:{port}/verify-dkim"),
            }))
            .unwrap(),
        )
        .unwrap();

        let redir_reply = handle_unsubscribe(
            &mut host,
            &json!({ "accountId": "acc-1", "emailId": "msg-302", "confirmed": true }),
            true,
        );
        assert_eq!(redir_reply["value"]["data"]["status"], "rejected");
        assert_eq!(redir_reply["value"]["data"]["reason"], "redirect-refused");
        assert_eq!(recorded.post_count.load(Ordering::SeqCst), 1);

        // Case C: Untrusted IPC URL injection is rejected.
        let spoofed = dispatch(
            &mut host,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-1", "emailId": "msg-302", "url": "https://attacker.example/hook" }),
        )
        .unwrap();
        assert_eq!(spoofed["value"]["data"]["status"], "unavailable");

        // Window isolation: non-Main/Reader windows return None
        struct NonMailHost(PathBuf);
        impl SpokeHost for NonMailHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.0)
            }
            fn window(&self) -> Window {
                Window::AiSetup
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
        let mut nm = NonMailHost(host.dir.clone());
        assert!(dispatch(
            &mut nm,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-1", "emailId": "msg-302" })
        )
        .is_none());
    }

    #[test]
    fn web_fallback_calls_open_external_url_and_maps_error_to_uncertain() {
        let mut host = TestHost::new("web-fallback");
        let web_url = "https://8.8.8.8/exit?token=abc";
        let raw_mail = format!(
            "From: list@example.com\r\nList-Unsubscribe: <{web_url}>\r\n\r\nUnsubscribe body\r\n"
        );
        fs::write(
            host.dir.join("unsubscribe-sources/msg-web.json"),
            serde_json::to_vec(&json!({
                "accountId": "acc-1",
                "emailId": "msg-web",
                "accountEmail": "me@example.com",
                "sender": "list@example.com",
                "identity": "id-web",
                "rawMessage": raw_mail,
            }))
            .unwrap(),
        )
        .unwrap();

        let opened = dispatch(
            &mut host,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-1", "emailId": "msg-web", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(opened["value"]["success"], true);
        assert_eq!(opened["value"]["data"]["status"], "opened");
        assert!(opened["value"]["data"].get("url").is_none());
        assert_eq!(host.opened_urls, vec![web_url.to_string()]);

        host.open_external_result = Err("browser open failed".to_string());
        let uncertain = dispatch(
            &mut host,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-1", "emailId": "msg-web", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(uncertain["value"]["success"], true);
        assert_eq!(uncertain["value"]["data"]["status"], "uncertain");
        assert!(uncertain["value"]["data"].get("url").is_none());
        assert_eq!(
            host.opened_urls,
            vec![web_url.to_string(), web_url.to_string()]
        );
    }

    #[test]
    fn web_fallback_rejects_http_and_private_dns_and_symlinks() {
        let mut host = TestHost::new("ssrf-and-symlink");

        // Plain http:// web fallback must be rejected (unavailable, never opened).
        let http_raw =
            "From: list@example.com\r\nList-Unsubscribe: <http://8.8.8.8/unsub>\r\n\r\nBody\r\n";
        fs::write(
            host.dir.join("unsubscribe-sources/msg-http.json"),
            serde_json::to_vec(&json!({
                "accountId": "acc-1",
                "emailId": "msg-http",
                "accountEmail": "me@example.com",
                "sender": "list@example.com",
                "identity": "id-http",
                "rawMessage": http_raw,
            }))
            .unwrap(),
        )
        .unwrap();
        let http_reply = dispatch(
            &mut host,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-1", "emailId": "msg-http", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(http_reply["value"]["data"]["status"], "unavailable");
        assert!(host.opened_urls.is_empty());

        // Loopback/private IP in cached metadata must not open external URL.
        fs::write(
            host.dir.join("unsubscribe-sources/msg-priv.json"),
            serde_json::to_vec(&json!({
                "accountId": "acc-1",
                "emailId": "msg-priv",
                "accountEmail": "me@example.com",
                "sender": "list@example.com",
                "identity": "id-priv",
                "metadata": {
                    "version": 1,
                    "urls": ["https://127.0.0.1/unsub", "https://169.254.169.254/latest"],
                    "oneClick": false,
                },
            }))
            .unwrap(),
        )
        .unwrap();
        let priv_reply = dispatch(
            &mut host,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-1", "emailId": "msg-priv", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(priv_reply["value"]["data"]["status"], "error");
        assert!(host.opened_urls.is_empty());

        // post_one_click rejects private IP and non-https destination without sending.
        let priv_post =
            crate::unsubscribe::post_one_click("https://127.0.0.1/unsub", false, || true);
        assert_eq!(priv_post["status"], "error");
        assert_eq!(priv_post["issued"], false);

        // Symlinked source JSON and symlinked rawPath must be rejected by no-follow reader.
        #[cfg(unix)]
        {
            let target = host.dir.join("outside-raw.eml");
            fs::write(&target, http_raw).unwrap();
            std::os::unix::fs::symlink(&target, host.dir.join("unsubscribe-sources/msg-sym.json"))
                .unwrap();
            assert!(crate::unsubscribe::load_source(&host.dir, "acc-1", "msg-sym").is_err());

            std::os::unix::fs::symlink(&target, host.dir.join("raw-link.eml")).unwrap();
            fs::write(
                host.dir.join("unsubscribe-sources/msg-raw-link.json"),
                serde_json::to_vec(&json!({
                    "accountId": "acc-1",
                    "emailId": "msg-raw-link",
                    "accountEmail": "me@example.com",
                    "sender": "list@example.com",
                    "identity": "id-raw-link",
                    "rawPath": "raw-link.eml",
                }))
                .unwrap(),
            )
            .unwrap();
            let sym_reply = dispatch(
                &mut host,
                "mail:unsubscribe",
                &json!({ "accountId": "acc-1", "emailId": "msg-raw-link", "confirmed": true }),
            )
            .unwrap();
            assert_eq!(sym_reply["value"]["data"]["status"], "unavailable");
        }
    }

    #[test]
    fn live_fallback_supports_confirmed_false_mailto_and_oneclick_and_projects_host_only() {
        let mut host = TestHost::new("live-fallback");
        let meta = crate::list::parse_headers_with_loopback(
            b"From: News <news@example.com>\r\nList-Unsubscribe: <https://unsubscribe.example.com/tok?id=secret>, <mailto:leave@example.com?subject=Bye>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n",
            false,
        );
        let projected = crate::list::project_action(&meta.urls, meta.one_click, false).unwrap();
        assert_eq!(projected.0, "oneclick");
        assert_eq!(projected.1, "unsubscribe.example.com");

        let mut fetched = false;
        let cancelled = dispatch_with_live(
            &mut host,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-live", "emailId": "m-live", "confirmed": false }),
            false,
            &mut |acc, id| {
                Ok(SourceRecord {
                    account_id: acc.to_owned(),
                    email_id: id.to_owned(),
                    account_email: "me@example.com".to_owned(),
                    sender: "news@example.com".to_owned(),
                    identity: "INBOX:10:1:".to_owned(),
                    raw_message: None,
                    raw_path: None,
                    dkim_verify_endpoint: None,
                    now_epoch_secs: None,
                    metadata: Some(crate::unsubscribe::StoredMetadata {
                        version: meta.version,
                        urls: meta.urls.clone(),
                        one_click: meta.one_click,
                    }),
                })
            },
            &mut |_| {
                fetched = true;
                None
            },
        )
        .unwrap();
        assert_eq!(cancelled["value"]["data"]["status"], "cancelled");
        assert!(!fetched, "confirmed=false must not fetch raw MIME");

        // Confirmed with no DKIM proof -> fail-closed falls back to mailto draft without POST.
        let draft = dispatch_with_live(
            &mut host,
            "mail:unsubscribe",
            &json!({ "accountId": "acc-live", "emailId": "m-live", "confirmed": true }),
            false,
            &mut |acc, id| {
                Ok(SourceRecord {
                    account_id: acc.to_owned(),
                    email_id: id.to_owned(),
                    account_email: "me@example.com".to_owned(),
                    sender: "news@example.com".to_owned(),
                    identity: "INBOX:10:1:".to_owned(),
                    raw_message: None,
                    raw_path: None,
                    dkim_verify_endpoint: None,
                    now_epoch_secs: None,
                    metadata: Some(crate::unsubscribe::StoredMetadata {
                        version: meta.version,
                        urls: meta.urls.clone(),
                        one_click: meta.one_click,
                    }),
                })
            },
            &mut |_| None,
        )
        .unwrap();
        assert_eq!(draft["value"]["data"]["status"], "draft");
        assert_eq!(draft["value"]["data"]["draft"]["to"], "leave@example.com");
    }

    #[test]
    fn missing_or_non_boolean_confirmed_fails_closed_as_cancelled() {
        let mut host = TestHost::new("fail-closed-confirmed");
        let meta = crate::list::parse_headers_with_loopback(
            b"From: News <news@example.com>\r\nList-Unsubscribe: <https://8.8.8.8/exit>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n",
            false,
        );
        for bad_payload in [
            json!({ "accountId": "acc-live", "emailId": "m-live" }),
            json!({ "accountId": "acc-live", "emailId": "m-live", "confirmed": "true" }),
            json!({ "accountId": "acc-live", "emailId": "m-live", "confirmed": 1 }),
            json!({ "accountId": "acc-live", "emailId": "m-live", "confirmed": null }),
        ] {
            let mut fetched = false;
            let reply = dispatch_with_live(
                &mut host,
                "mail:unsubscribe",
                &bad_payload,
                false,
                &mut |acc, id| {
                    Ok(SourceRecord {
                        account_id: acc.to_owned(),
                        email_id: id.to_owned(),
                        account_email: "me@example.com".to_owned(),
                        sender: "news@example.com".to_owned(),
                        identity: "INBOX:10:1:".to_owned(),
                        raw_message: None,
                        raw_path: None,
                        dkim_verify_endpoint: None,
                        now_epoch_secs: None,
                        metadata: Some(crate::unsubscribe::StoredMetadata {
                            version: meta.version,
                            urls: meta.urls.clone(),
                            one_click: meta.one_click,
                        }),
                    })
                },
                &mut |_| {
                    fetched = true;
                    None
                },
            )
            .unwrap();
            assert_eq!(
                reply["value"]["data"]["status"], "cancelled",
                "{bad_payload}"
            );
            assert!(
                !fetched,
                "fail-closed must not fetch raw MIME: {bad_payload}"
            );
            assert!(host.opened_urls.is_empty());
        }
    }
}
