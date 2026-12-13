use crate::runtime;
use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use serde_json::{json, Value};
use std::path::PathBuf;

pub use crate::runtime::migrate_legacy_plaintext_api_key;

/// Handles IPC channels owned by this domain spoke.
/// Returns `None` when the channel belongs elsewhere or is not yet migrated.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    dispatch_inner(host, channel, payload, true)
}

/// Dispatches IPC channels without migrating legacy `ai.json` credentials (for read-only smoke mode).
pub fn dispatch_without_migration(
    host: &mut dyn SpokeHost,
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    dispatch_inner(host, channel, payload, false)
}

fn dispatch_inner(
    host: &mut dyn SpokeHost,
    channel: &str,
    payload: &Value,
    allow_migration: bool,
) -> Option<Value> {
    if channel == "aiDraftWrite:replySuggestions" {
        match host.window() {
            Window::Main | Window::Compose => {}
            Window::Reader => {
                let Some(seed) = host.reader_seed() else {
                    return Some(wrap_live_result(Err(error_envelope(
                        "invalid",
                        "Reader window is not bound.",
                    ))));
                };
                let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
                let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
                if seed_acc.is_empty() || seed_msg.is_empty() {
                    return Some(wrap_live_result(Err(error_envelope(
                        "invalid",
                        "Reader window is not bound.",
                    ))));
                }
                let req_acc = payload
                    .get("accountId")
                    .and_then(Value::as_str)
                    .or_else(|| payload["email"].get("accountId").and_then(Value::as_str));
                let req_msg = payload
                    .get("emailId")
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("sourceMessageId").and_then(Value::as_str))
                    .or_else(|| payload["email"].get("id").and_then(Value::as_str));
                if req_acc.is_some_and(|a| a != seed_acc) || req_msg.is_some_and(|m| m != seed_msg)
                {
                    return Some(wrap_live_result(Err(error_envelope(
                        "invalid",
                        "Action does not belong to this reader.",
                    ))));
                }
            }
            _ => return None,
        }
        return Some(handle_reply_suggestions(host, payload));
    }

    if !matches!(host.window(), Window::Main | Window::AiSetup) {
        return None;
    }

    let profile_dir = match require_profile_dir(host) {
        Ok(dir) => dir,
        Err(msg) => return is_ai_setup_channel(channel).then(|| json!({ "error": msg })),
    };

    if allow_migration && is_ai_setup_channel(channel) {
        let _ = runtime::migrate_legacy_plaintext_api_key(host, &profile_dir);
    }

    let result = match channel {
        "host:aiGetConfig" => runtime::load_config_record(host, &profile_dir)
            .map(|cfg| runtime::public_config_json(&cfg)),
        "host:aiSaveConfig" => runtime::save_config_record(host, &profile_dir, payload),
        "host:aiTest" => Ok(runtime::ai_test(host, &profile_dir, payload)),
        "host:aiListModels" => Ok(runtime::ai_list_models(host, &profile_dir, payload)),
        "host:aiConsentStatus" => runtime::consent_status(host, &profile_dir),
        "host:aiConsentGrant" => runtime::grant_consent(host, &profile_dir, payload),
        "host:aiConsentRevoke" => runtime::revoke_consent(host, &profile_dir),
        "host:chatgptStatus" => runtime::chatgpt_status(host, &profile_dir),
        "host:chatgptStart" => runtime::chatgpt_start(host, &profile_dir, payload),
        "host:chatgptCallback" => runtime::chatgpt_callback(host, &profile_dir, payload),
        "host:chatgptCancel" => runtime::chatgpt_cancel(host, &profile_dir),
        "host:chatgptSignOut" => runtime::chatgpt_sign_out(host, &profile_dir, payload),
        "host:chatgptSelect" => runtime::chatgpt_select(host, &profile_dir, payload),
        "host:chatgptPreferences" => runtime::chatgpt_preferences(host, &profile_dir, payload),
        "host:chatgptResumeUsage" => runtime::chatgpt_resume_usage(host, &profile_dir),
        _ => return None,
    };

    Some(match result {
        Ok(value) => json!({ "value": value }),
        Err(message) => json!({ "error": message }),
    })
}

fn is_ai_setup_channel(channel: &str) -> bool {
    matches!(
        channel,
        "host:aiGetConfig"
            | "host:aiSaveConfig"
            | "host:aiTest"
            | "host:aiListModels"
            | "host:aiConsentStatus"
            | "host:aiConsentGrant"
            | "host:aiConsentRevoke"
            | "host:chatgptStatus"
            | "host:chatgptStart"
            | "host:chatgptCallback"
            | "host:chatgptCancel"
            | "host:chatgptSignOut"
            | "host:chatgptSelect"
            | "host:chatgptPreferences"
            | "host:chatgptResumeUsage"
    )
}

fn require_profile_dir(host: &dyn SpokeHost) -> Result<PathBuf, String> {
    host.profile_dir()
        .map(PathBuf::from)
        .ok_or_else(|| "Profile directory is unavailable.".to_owned())
}

fn handle_reply_suggestions(host: &dyn SpokeHost, payload: &Value) -> Value {
    let profile_dir = match require_profile_dir(host) {
        Ok(dir) => dir,
        Err(msg) => return wrap_live_result(Err(error_envelope("ai-consent-required", &msg))),
    };
    match runtime::reply_suggestions(host, &profile_dir, payload) {
        Ok(data) => wrap_live_result(Ok(data)),
        Err(err) => {
            let code = err.code.unwrap_or("ai-reply-suggestions");
            wrap_live_result(Err(error_envelope(code, &err.message)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        collections::HashMap,
        fs,
        io::{Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        path::Path,
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc,
        },
        thread,
    };

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempProfile(PathBuf);

    impl TempProfile {
        fn new(label: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-agent-policy-ipc-{}-{}-{}",
                std::process::id(),
                n,
                label
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct TestHost {
        profile: PathBuf,
        window: Window,
        secrets: HashMap<String, String>,
        opened_urls: Vec<String>,
        fail_open_browser: bool,
    }

    impl TestHost {
        fn new(profile: &Path, window: Window) -> Self {
            Self {
                profile: profile.to_path_buf(),
                window,
                secrets: HashMap::new(),
                opened_urls: Vec::new(),
                fail_open_browser: false,
            }
        }

        fn call(&mut self, channel: &str, payload: Value) -> Value {
            dispatch(self, channel, &payload).expect("expected channel to be dispatched")
        }
    }

    impl SpokeHost for TestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
        }
        fn window(&self) -> Window {
            self.window
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, _channel: &str, _payload: Value) {}
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.remove(account).is_some())
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        fn open_external_url(&mut self, url: &str) -> Result<(), String> {
            if self.fail_open_browser {
                return Err("External browser unavailable".to_owned());
            }
            self.opened_urls.push(url.to_owned());
            Ok(())
        }
    }

    struct LoopbackServer {
        base_url: String,
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for LoopbackServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn spawn_loopback_ai_server() -> LoopbackServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let has_auth = req.lines().any(|l| {
                    l.to_ascii_lowercase()
                        .starts_with("authorization: bearer sk-loopback-test-9999")
                });
                let (status, body) = if !has_auth {
                    (
                        "401 Unauthorized",
                        json!({"error": {"message": "bad auth"}}).to_string(),
                    )
                } else if first_line.starts_with("GET /v1/models") {
                    (
                        "200 OK",
                        json!({"data": [{"id": "mock-gpt-mini"}, {"id": "mock-gpt-pro"}]})
                            .to_string(),
                    )
                } else if first_line.starts_with("POST /v1/chat/completions") {
                    let content = if req.contains("Suggest three short reply prompts") {
                        r#"{"suggestions":["Confirm schedule","Ask for details","Thanks, received"]}"#
                    } else {
                        "Hello from loopback AI endpoint."
                    };
                    (
                        "200 OK",
                        json!({
                            "choices": [{
                                "message": { "content": content },
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        LoopbackServer {
            base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
            addr,
            stop,
            handle: Some(handle),
        }
    }

    #[test]
    fn ai_config_secret_isolation_and_loopback_test_and_models() {
        let profile = TempProfile::new("config");
        let server = spawn_loopback_ai_server();
        let base_url = server.base_url.as_str();
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        let initial = host.call("host:aiGetConfig", Value::Null);
        assert_eq!(initial["value"]["hasKey"], false);
        assert!(initial["value"].get("apiKey").is_none());

        let saved = host.call(
            "host:aiSaveConfig",
            json!({
                "baseUrl": base_url,
                "model": "mock-gpt-mini",
                "apiKey": "sk-loopback-test-9999"
            }),
        );
        assert_eq!(saved["value"]["hasKey"], true);
        assert_eq!(saved["value"]["keyHint"], "••••9999");
        assert!(saved["value"].get("apiKey").is_none());

        // Plaintext API key must stay in SecretStore, never on disk in ai.json.
        let disk_ai_json = fs::read_to_string(profile.0.join("ai.json")).unwrap();
        assert!(!disk_ai_json.contains("sk-loopback-test-9999"));
        assert!(host.secrets[runtime::API_KEY_SECRET].contains("sk-loopback-test-9999"));

        let models = host.call("host:aiListModels", json!({}));
        assert_eq!(models["value"]["ok"], true);
        assert_eq!(
            models["value"]["models"],
            json!(["mock-gpt-mini", "mock-gpt-pro"])
        );

        let tested = host.call("host:aiTest", json!({}));
        assert_eq!(tested["value"]["ok"], true);
        assert_eq!(
            tested["value"]["preview"],
            "Hello from loopback AI endpoint."
        );

        // Testing an unsaved draft destination before saving must be rejected by target binding.
        let mismatched = host.call(
            "host:aiTest",
            json!({ "baseUrl": format!("{base_url}/other"), "model": "mock-gpt-mini" }),
        );
        assert_eq!(mismatched["value"]["ok"], false);

        // Listing models on a different unsaved endpoint without a draft key must never reuse the saved key.
        let rogue_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let rogue_addr = rogue_listener.local_addr().unwrap();
        let rogue_hit = Arc::new(AtomicBool::new(false));
        let rogue_hit_flag = Arc::clone(&rogue_hit);
        let rogue_handle = thread::spawn(move || {
            rogue_listener.set_nonblocking(true).unwrap();
            for _ in 0..20 {
                if let Ok((mut s, _)) = rogue_listener.accept() {
                    rogue_hit_flag.store(true, Ordering::SeqCst);
                    let _ =
                        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"data\":[]}");
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let leaked = host.call(
            "host:aiListModels",
            json!({ "baseUrl": format!("http://127.0.0.1:{}/v1", rogue_addr.port()) }),
        );
        assert_eq!(leaked["value"]["ok"], false);
        assert!(
            !rogue_hit.load(Ordering::SeqCst),
            "unsaved baseUrl without draft apiKey must not contact remote endpoint"
        );
        let _ = rogue_handle.join();

        // Trailing-slash normalization on the saved endpoint still works with the saved key.
        let normalized_same = host.call(
            "host:aiListModels",
            json!({ "baseUrl": format!("{base_url}/") }),
        );
        assert_eq!(normalized_same["value"]["ok"], true);
        assert_eq!(
            normalized_same["value"]["models"],
            json!(["mock-gpt-mini", "mock-gpt-pro"])
        );

        // Passing an explicit draft key for a new endpoint still works.
        let explicit_draft = host.call(
            "host:aiListModels",
            json!({ "baseUrl": base_url, "apiKey": "sk-loopback-test-9999" }),
        );
        assert_eq!(explicit_draft["value"]["ok"], true);
    }

    #[test]
    fn background_consent_required_before_automatic_reply_suggestions() {
        let profile = TempProfile::new("consent");
        let server = spawn_loopback_ai_server();
        let base_url = server.base_url.as_str();
        let mut setup_host = TestHost::new(&profile.0, Window::AiSetup);
        setup_host.call(
            "host:aiSaveConfig",
            json!({
                "baseUrl": base_url,
                "model": "mock-gpt-mini",
                "apiKey": "sk-loopback-test-9999"
            }),
        );

        let consent = setup_host.call("host:aiConsentStatus", Value::Null);
        assert_eq!(consent["value"]["ready"], true);
        assert_eq!(consent["value"]["local"], true);
        assert_eq!(consent["value"]["background"], false);
        let token = consent["value"]["token"].as_str().unwrap().to_owned();

        let mut main_host = TestHost::new(&profile.0, Window::Main);
        main_host.secrets = setup_host.secrets.clone();

        // Automatic background call before explicit opt-in is denied.
        let blocked = main_host.call(
            "aiDraftWrite:replySuggestions",
            json!({
                "source": "compose-open",
                "email": { "subject": "Meeting", "from": "a@example.invalid", "snippet": "Let's meet" }
            }),
        );
        assert_eq!(blocked["value"]["success"], false);
        assert_eq!(blocked["value"]["error"]["code"], "ai-consent-required");

        // Grant without background=true must fail.
        let bad_grant = setup_host.call(
            "host:aiConsentGrant",
            json!({ "token": token, "background": false }),
        );
        assert!(bad_grant["error"].is_string());

        let granted = setup_host.call(
            "host:aiConsentGrant",
            json!({ "token": consent["value"]["token"], "background": true }),
        );
        assert_eq!(granted["value"]["background"], true);

        let allowed = main_host.call(
            "aiDraftWrite:replySuggestions",
            json!({
                "source": "compose-open",
                "email": { "subject": "Meeting", "from": "a@example.invalid", "snippet": "Let's meet" }
            }),
        );
        assert_eq!(allowed["value"]["success"], true);
        assert_eq!(
            allowed["value"]["data"]["suggestions"],
            json!(["Confirm schedule", "Ask for details", "Thanks, received"])
        );

        // Revoking consent immediately blocks automatic calls again.
        let revoked = setup_host.call("host:aiConsentRevoke", Value::Null);
        assert_eq!(revoked["value"]["background"], false);

        let blocked_again = main_host.call(
            "aiDraftWrite:replySuggestions",
            json!({ "source": "compose-open", "email": { "subject": "Meeting" } }),
        );
        assert_eq!(
            blocked_again["value"]["error"]["code"],
            "ai-consent-required"
        );
    }

    #[test]
    fn chatgpt_secret_store_lifecycle_and_callback_validation() {
        let profile = TempProfile::new("chatgpt");
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        host.write_secret(
            runtime::CHATGPT_SECRET,
            &json!({
                "version": 1,
                "hostId": "urn:uuid:host-1",
                "activeId": "reg-1",
                "registrations": [
                    {
                        "id": "reg-1",
                        "clientId": "oaiapp_abc",
                        "subject": "sub-1",
                        "email": "one@example.invalid",
                        "accessToken": "tok-1",
                        "refreshToken": "ref-1",
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "expiresAt": 9_999_999_999_000i64,
                        "connected": true,
                        "backgroundConsent": false,
                        "welcomed": false
                    },
                    {
                        "id": "reg-2",
                        "clientId": "oaiapp_def",
                        "subject": "sub-2",
                        "email": "two@example.invalid",
                        "accessToken": "tok-2",
                        "refreshToken": "",
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "expiresAt": 9_999_999_999_000i64,
                        "connected": true,
                        "backgroundConsent": false,
                        "welcomed": false
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let status = host.call("host:chatgptStatus", Value::Null);
        assert_eq!(status["value"]["connected"], true);
        assert_eq!(status["value"]["activeId"], "reg-1");

        let selected = host.call("host:chatgptSelect", json!("reg-2"));
        assert_eq!(selected["value"]["activeId"], "reg-2");

        let prefs = host.call(
            "host:chatgptPreferences",
            json!({ "backgroundConsent": true, "welcomeSeen": true }),
        );
        assert_eq!(prefs["value"]["backgroundConsent"], true);
        assert_eq!(prefs["value"]["welcome"], false);

        let started = host.call("host:chatgptStart", json!({ "accountId": "reg-1" }));
        assert_eq!(started["value"]["pending"], true);
        assert_eq!(started["value"]["phase"], "waiting");
        assert_eq!(host.opened_urls.len(), 1);
        let auth_url = url::Url::parse(&host.opened_urls[0]).unwrap();
        assert_eq!(auth_url.scheme(), "https");
        assert_eq!(auth_url.host_str(), Some("auth.openai.com"));
        assert_eq!(auth_url.path(), "/api/accounts/authorize");
        let auth_params: HashMap<String, String> = auth_url.query_pairs().into_owned().collect();
        assert_eq!(
            auth_params.get("client_id").map(String::as_str),
            Some("oaiapp_abc")
        );
        assert_eq!(
            auth_params.get("ext_agent_host_id").map(String::as_str),
            Some("urn:uuid:host-1")
        );
        assert_eq!(
            auth_params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(!auth_params["code_challenge"].is_empty());
        assert!(!auth_params["state"].is_empty());
        assert!(!auth_params["nonce"].is_empty());
        let redirect_uri = url::Url::parse(&auth_params["redirect_uri"]).unwrap();
        assert_eq!(redirect_uri.host_str(), Some("127.0.0.1"));
        assert_eq!(redirect_uri.path(), "/auth/callback");
        // Never leak authorize URL, state, or PKCE challenge in status JSON.
        let started_json = started.to_string();
        assert!(!started_json.contains("auth.openai.com"));
        assert!(!started_json.contains(&auth_params["state"]));
        assert!(!started_json.contains(&auth_params["code_challenge"]));

        let bad_cb = host.call(
            "host:chatgptCallback",
            json!("http://evil.invalid/cb?code=1"),
        );
        assert!(bad_cb["error"].is_string());

        // Loopback callback listener answers HTTP requests directly until cancelled or consumed.
        let port = redirect_uri.port().unwrap();
        let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        conn.write_all(
            format!(
                "GET /auth/callback?error=access_denied&state={} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
                auth_params["state"]
            )
            .as_bytes(),
        )
        .unwrap();
        let mut http_resp = String::new();
        conn.read_to_string(&mut http_resp).unwrap();
        assert!(http_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(http_resp.contains("Content-Security-Policy: default-src 'none'"));
        assert!(http_resp.contains("Return to Morrow Mail to check ChatGPT sign-in status."));

        let after_loopback = host.call("host:chatgptStatus", Value::Null);
        assert_eq!(after_loopback["value"]["pending"], false);
        assert_eq!(after_loopback["value"]["phase"], "failed");

        // Failing to open the external browser must never leave a waiting pending login.
        host.fail_open_browser = true;
        let blocked_start = host.call("host:chatgptStart", json!({ "accountId": "reg-1" }));
        assert!(blocked_start["error"].is_string());
        let blocked_status = host.call("host:chatgptStatus", Value::Null);
        assert_eq!(blocked_status["value"]["pending"], false);
        assert_eq!(blocked_status["value"]["phase"], "failed");
        host.fail_open_browser = false;

        let started_again = host.call("host:chatgptStart", json!({ "accountId": "reg-1" }));
        assert_eq!(started_again["value"]["pending"], true);

        let cancelled = host.call("host:chatgptCancel", Value::Null);
        assert_eq!(cancelled["value"]["pending"], false);
        assert_eq!(cancelled["value"]["phase"], "cancelled");

        let resumed = host.call("host:chatgptResumeUsage", Value::Null);
        assert_eq!(resumed["value"]["usagePaused"], false);

        let signed_out = host.call("host:chatgptSignOut", json!("reg-2"));
        assert_eq!(signed_out["value"]["connected"], false);
        assert_eq!(signed_out["value"]["revocationConfirmed"], true);
    }

    #[test]
    fn ai_setup_rejects_unknown_channels_and_wrong_windows() {
        let profile = TempProfile::new("reject");
        let mut setup = TestHost::new(&profile.0, Window::AiSetup);
        assert!(dispatch(&mut setup, "host:unknown", &Value::Null).is_none());
        assert!(dispatch(&mut setup, "mail:openEmail", &Value::Null).is_none());
        assert!(dispatch(&mut setup, "aiDraftWrite:replySuggestions", &Value::Null).is_none());

        let mut reader = TestHost::new(&profile.0, Window::Reader);
        assert!(dispatch(&mut reader, "host:aiGetConfig", &Value::Null).is_none());
        // Reader replySuggestions fails closed without bound reader_seed or on cross-scope IDs, and executes when bound.
        let unbound_rs =
            dispatch(&mut reader, "aiDraftWrite:replySuggestions", &json!({})).unwrap();
        assert_eq!(unbound_rs["value"]["success"], false);
        assert_eq!(unbound_rs["value"]["error"]["code"], "invalid");

        struct ScopedPolicyReader<'a>(&'a Path, Value);
        impl SpokeHost for ScopedPolicyReader<'_> {
            fn profile_dir(&self) -> Option<&Path> {
                Some(self.0)
            }
            fn window(&self) -> Window {
                Window::Reader
            }
            fn reader_seed(&self) -> Option<&Value> {
                Some(&self.1)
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
        let mut scoped_reader = ScopedPolicyReader(
            &profile.0,
            json!({ "accountId": "acct-1", "messageId": "msg-1" }),
        );
        let cross_acc = dispatch(
            &mut scoped_reader,
            "aiDraftWrite:replySuggestions",
            &json!({ "accountId": "acct-other", "emailId": "msg-1" }),
        )
        .unwrap();
        assert_eq!(cross_acc["value"]["success"], false);
        assert_eq!(cross_acc["value"]["error"]["code"], "invalid");
        let cross_msg = dispatch(
            &mut scoped_reader,
            "aiDraftWrite:replySuggestions",
            &json!({ "accountId": "acct-1", "email": { "id": "msg-other" } }),
        )
        .unwrap();
        assert_eq!(cross_msg["value"]["success"], false);
        assert_eq!(cross_msg["value"]["error"]["code"], "invalid");
        let allowed_unconf = dispatch(
            &mut scoped_reader,
            "aiDraftWrite:replySuggestions",
            &json!({ "accountId": "acct-1", "emailId": "msg-1" }),
        )
        .unwrap();
        assert_eq!(allowed_unconf["value"]["success"], false);
        assert_eq!(allowed_unconf["value"]["error"]["code"], "ai-unconfigured");
    }

    #[test]
    fn corrupt_chatgpt_secret_fails_closed_preserving_record() {
        let profile = TempProfile::new("corrupt");
        let mut host = TestHost::new(&profile.0, Window::AiSetup);
        host.secrets
            .insert(runtime::CHATGPT_SECRET.to_owned(), "{corrupt".to_owned());

        let status = host.call("host:chatgptStatus", Value::Null);
        assert_eq!(status["value"]["available"], false);
        assert_eq!(status["value"]["phase"], "locked");
        assert_eq!(host.secrets[runtime::CHATGPT_SECRET], "{corrupt");
    }

    #[test]
    fn csprng_and_config_symlink_hardlink_guards_hold() {
        let u1 = runtime::new_uuid().unwrap();
        let u2 = runtime::new_uuid().unwrap();
        assert_ne!(u1, u2);
        assert_eq!(u1.len(), 36);
        assert_eq!(&u1[14..15], "4");

        let t1 = runtime::random_token().unwrap();
        let t2 = runtime::random_token().unwrap();
        assert_ne!(t1, t2);
        assert_eq!(t1.len(), 43);

        let profile = TempProfile::new("fs-guards");
        let real_json = profile.0.join("ai.json");
        runtime::write_json_atomic(&real_json, &json!({ "model": "ok" })).unwrap();
        assert_eq!(runtime::read_json_or_empty(&real_json)["model"], "ok");

        // Oversized config file fails closed to empty object.
        let oversized = profile.0.join("oversized.json");
        fs::write(&oversized, vec![b'a'; 1024 * 1024 + 16]).unwrap();
        assert_eq!(runtime::read_json_or_empty(&oversized), json!({}));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let mode = fs::metadata(&real_json).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let link_target = profile.0.join("secret-target.json");
            fs::write(&link_target, r#"{"model":"leaked"}"#).unwrap();
            let sym_path = profile.0.join("sym.json");
            symlink(&link_target, &sym_path).unwrap();
            assert_eq!(runtime::read_json_or_empty(&sym_path), json!({}));
            assert!(runtime::write_json_atomic(&sym_path, &json!({ "model": "x" })).is_err());

            let hard_path = profile.0.join("hard.json");
            fs::hard_link(&link_target, &hard_path).unwrap();
            assert_eq!(runtime::read_json_or_empty(&hard_path), json!({}));
            assert!(runtime::write_json_atomic(&hard_path, &json!({ "model": "x" })).is_err());

            let sym_dir = profile.0.join("sym-dir");
            let real_sub = profile.0.join("real-sub");
            fs::create_dir_all(&real_sub).unwrap();
            symlink(&real_sub, &sym_dir).unwrap();
            assert!(runtime::write_json_atomic(&sym_dir.join("ai.json"), &json!({})).is_err());
        }
    }

    #[test]
    fn env_api_key_fallback_only_applies_when_secret_store_and_legacy_file_lack_key() {
        let profile = TempProfile::new("env-fallback");
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        let fallback =
            runtime::load_config_record_with_env(&host, &profile.0, Some("  sk-env-1234  "))
                .unwrap();
        assert_eq!(fallback.host_record()["apiKey"], "sk-env-1234");
        assert!(fallback.public().has_key);

        host.write_secret(
            runtime::API_KEY_SECRET,
            &json!({ "apiKey": "sk-secret-9999" }).to_string(),
        )
        .unwrap();
        let with_secret =
            runtime::load_config_record_with_env(&host, &profile.0, Some("sk-env-1234")).unwrap();
        assert_eq!(with_secret.host_record()["apiKey"], "sk-secret-9999");

        host.delete_secret(runtime::API_KEY_SECRET).unwrap();
        runtime::write_json_atomic(
            &profile.0.join("ai.json"),
            &json!({ "apiKey": "sk-file-7777" }),
        )
        .unwrap();
        let with_legacy =
            runtime::load_config_record_with_env(&host, &profile.0, Some("sk-env-1234")).unwrap();
        assert_eq!(with_legacy.host_record()["apiKey"], "sk-file-7777");
    }

    #[test]
    fn legacy_plaintext_ai_json_migrates_to_secret_store_and_preserves_on_failure() {
        let profile = TempProfile::new("legacy-migrate");
        let ai_path = profile.0.join("ai.json");
        runtime::write_json_atomic(
            &ai_path,
            &json!({
                "baseUrl": "https://api.example.invalid/v1",
                "model": "legacy-model",
                "apiKey": "sk-legacy-plain-1234",
                "authMode": "api_key",
                "chatgptModel": "gpt-5"
            }),
        )
        .unwrap();

        // Failing SecretStore write or readback mismatch must preserve ai.json plaintext key untouched.
        struct BrokenSecretHost<'a> {
            profile: &'a Path,
            stored: Option<String>,
            fail_write: bool,
        }
        impl SpokeHost for BrokenSecretHost<'_> {
            fn profile_dir(&self) -> Option<&Path> {
                Some(self.profile)
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _channel: &str, _payload: Value) {}
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(self.stored.clone())
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                if self.fail_write {
                    return Err("Keychain locked".to_owned());
                }
                self.stored = Some(json!({ "apiKey": "sk-corrupted-readback" }).to_string());
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        }

        let mut fail_host = BrokenSecretHost {
            profile: &profile.0,
            stored: None,
            fail_write: true,
        };
        assert!(migrate_legacy_plaintext_api_key(&mut fail_host, &profile.0).is_err());
        assert_eq!(
            runtime::read_json_or_empty(&ai_path)["apiKey"],
            "sk-legacy-plain-1234"
        );

        let mut mismatch_host = BrokenSecretHost {
            profile: &profile.0,
            stored: None,
            fail_write: false,
        };
        assert!(migrate_legacy_plaintext_api_key(&mut mismatch_host, &profile.0).is_err());
        assert_eq!(
            runtime::read_json_or_empty(&ai_path)["apiKey"],
            "sk-legacy-plain-1234"
        );

        // Read-only smoke dispatch must leave legacy ai.json untouched on disk.
        let mut smoke_host = TestHost::new(&profile.0, Window::AiSetup);
        let smoke_cfg =
            dispatch_without_migration(&mut smoke_host, "host:aiGetConfig", &Value::Null).unwrap();
        assert_eq!(smoke_cfg["value"]["hasKey"], true);
        assert_eq!(
            runtime::read_json_or_empty(&ai_path)["apiKey"],
            "sk-legacy-plain-1234"
        );
        assert!(!smoke_host.secrets.contains_key(runtime::API_KEY_SECRET));

        // Live host:aiGetConfig migrates plaintext apiKey into SecretStore and strips ai.json atomically.
        let mut live_host = TestHost::new(&profile.0, Window::AiSetup);
        let live_cfg = live_host.call("host:aiGetConfig", Value::Null);
        assert_eq!(live_cfg["value"]["hasKey"], true);
        assert_eq!(live_cfg["value"]["keyHint"], "••••1234");
        assert!(live_host.secrets[runtime::API_KEY_SECRET].contains("sk-legacy-plain-1234"));

        let disk_raw = fs::read_to_string(&ai_path).unwrap();
        assert!(!disk_raw.contains("sk-legacy-plain-1234"));
        let disk_val: Value = serde_json::from_str(&disk_raw).unwrap();
        assert!(disk_val.get("apiKey").is_none());
        assert_eq!(disk_val["baseUrl"], "https://api.example.invalid/v1");
        assert_eq!(disk_val["model"], "legacy-model");
        assert_eq!(disk_val["authMode"], "api_key");
        assert_eq!(disk_val["chatgptModel"], "gpt-5");

        // Second migration call is a clean no-op.
        assert!(!migrate_legacy_plaintext_api_key(&mut live_host, &profile.0).unwrap());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let mode = fs::metadata(&ai_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let sym_dir = TempProfile::new("legacy-sym");
            let outside = sym_dir.0.join("outside.json");
            fs::write(&outside, r#"{"apiKey":"sk-outside-1234"}"#).unwrap();
            symlink(&outside, sym_dir.0.join("ai.json")).unwrap();
            let mut sym_host = TestHost::new(&sym_dir.0, Window::Main);
            assert!(migrate_legacy_plaintext_api_key(&mut sym_host, &sym_dir.0).is_err());
            assert!(!sym_host.secrets.contains_key(runtime::API_KEY_SECRET));
        }
    }
}
