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
        return Some(handle_reply_suggestions(host, payload, allow_migration));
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
        if !matches!(
            channel,
            "host:chatgptStart" | "host:chatgptCancel" | "host:chatgptCallback"
        ) {
            runtime::flush_staged_login_best_effort(host, &profile_dir);
        }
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

fn handle_reply_suggestions(
    host: &mut dyn SpokeHost,
    payload: &Value,
    allow_migration: bool,
) -> Value {
    let profile_dir = match require_profile_dir(host) {
        Ok(dir) => dir,
        Err(msg) => return wrap_live_result(Err(error_envelope("ai-consent-required", &msg))),
    };
    if allow_migration {
        runtime::flush_staged_login_best_effort(host, &profile_dir);
    }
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
    use url::Url;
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
        fail_write_secret: bool,
        fail_delete_secret: bool,
    }

    impl TestHost {
        fn new(profile: &Path, window: Window) -> Self {
            Self {
                profile: profile.to_path_buf(),
                window,
                secrets: HashMap::new(),
                opened_urls: Vec::new(),
                fail_open_browser: false,
                fail_write_secret: false,
                fail_delete_secret: false,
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
            if self.fail_write_secret {
                return Err("Keychain write failed".to_owned());
            }
            self.secrets
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            if self.fail_delete_secret {
                return Err("Keychain delete failed".to_owned());
            }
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

    // Synthetic unit-test-only RSA-2048 PKCS#8 DER key #1 (never used outside #[cfg(test)]).
    const TEST_RSA_DER_1: &[u8] = &[
        0x30, 0x82, 0x04, 0xbf, 0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86,
        0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00, 0x04, 0x82, 0x04, 0xa9, 0x30, 0x82, 0x04, 0xa5,
        0x02, 0x01, 0x00, 0x02, 0x82, 0x01, 0x01, 0x00, 0xad, 0x17, 0x22, 0x0a, 0x64, 0x83, 0x82,
        0x75, 0x94, 0x3c, 0x24, 0x55, 0x2f, 0x9c, 0x8a, 0xf1, 0x1b, 0x16, 0x60, 0x5f, 0x5d, 0x6f,
        0x4d, 0xd9, 0x98, 0x46, 0x63, 0x6f, 0xbc, 0x64, 0x5b, 0x8c, 0x88, 0x01, 0xe9, 0x0f, 0x55,
        0x69, 0xac, 0xf2, 0xdd, 0x92, 0xae, 0x20, 0x73, 0x8f, 0x88, 0xf9, 0x52, 0x10, 0xb1, 0x6f,
        0xe3, 0x21, 0xf9, 0x4b, 0x02, 0x78, 0x49, 0xfd, 0xb8, 0x73, 0xc7, 0x40, 0xe5, 0xdb, 0x29,
        0x8b, 0x7e, 0x58, 0xde, 0x31, 0x3a, 0x18, 0x35, 0xdd, 0x6a, 0x12, 0x2c, 0xa9, 0xbb, 0x8f,
        0x81, 0xe6, 0x0b, 0x54, 0xcb, 0x4d, 0x2e, 0x25, 0x99, 0x1d, 0x7f, 0x6e, 0x26, 0x0e, 0x52,
        0x92, 0x55, 0x57, 0xf2, 0x73, 0x62, 0xd6, 0x89, 0x17, 0x36, 0xd5, 0xef, 0xf6, 0x24, 0x1c,
        0x20, 0xbd, 0xb2, 0x9e, 0x8b, 0x69, 0x9b, 0x2b, 0x4f, 0x35, 0x94, 0x46, 0x72, 0x17, 0xa5,
        0x3c, 0x21, 0x30, 0xd2, 0xe7, 0x6b, 0x5c, 0xa2, 0xc2, 0x38, 0x04, 0x62, 0x00, 0x54, 0x48,
        0x05, 0xfb, 0xa2, 0x88, 0x07, 0xf7, 0xfd, 0xa7, 0x24, 0x94, 0x87, 0xa2, 0x8e, 0x52, 0x17,
        0x12, 0x0c, 0x02, 0xbd, 0x70, 0x16, 0x09, 0xb8, 0x4b, 0xfa, 0xb1, 0x71, 0x45, 0x65, 0x77,
        0x1f, 0xda, 0xf2, 0x3f, 0x38, 0x38, 0xc9, 0x18, 0x35, 0x8c, 0xcb, 0x9e, 0xe6, 0x3b, 0x2f,
        0xb0, 0x92, 0x68, 0x4c, 0x2c, 0xb0, 0xf3, 0xc0, 0x1c, 0xee, 0xd7, 0x10, 0x9e, 0x50, 0xed,
        0x40, 0x5c, 0xce, 0xbf, 0xa2, 0x9e, 0x32, 0x8c, 0x15, 0x6b, 0x42, 0x92, 0xa8, 0xf3, 0xa9,
        0x69, 0x86, 0x1f, 0xdf, 0xa2, 0x6e, 0x92, 0x7c, 0x59, 0xff, 0x5d, 0x9f, 0x11, 0x44, 0xe0,
        0x5b, 0xa8, 0xd8, 0x0d, 0xe1, 0x94, 0xd7, 0xc2, 0x94, 0xa1, 0xbc, 0xe5, 0x03, 0xcd, 0xad,
        0x5d, 0x38, 0x04, 0xe8, 0xec, 0xc0, 0xce, 0xcf, 0xfd, 0x02, 0x03, 0x01, 0x00, 0x01, 0x02,
        0x82, 0x01, 0x00, 0x0e, 0x22, 0x80, 0xa3, 0xf8, 0x4a, 0x54, 0x54, 0x80, 0x10, 0x45, 0xe7,
        0xf3, 0x9f, 0xe5, 0x29, 0x6e, 0xf7, 0x58, 0x53, 0xb6, 0xab, 0x18, 0xb5, 0xe7, 0x67, 0xfe,
        0xc5, 0xc8, 0xa2, 0x2a, 0x11, 0xb8, 0xa7, 0x98, 0x9d, 0xd3, 0xc6, 0x9c, 0x9a, 0x26, 0xa5,
        0xa1, 0x9f, 0x97, 0xca, 0xf0, 0x64, 0xbf, 0xcd, 0x5f, 0x82, 0xb8, 0xb9, 0xca, 0x59, 0xa9,
        0x9a, 0xce, 0x1c, 0x05, 0xe7, 0x3a, 0x83, 0x1e, 0x62, 0x29, 0x2b, 0x31, 0x87, 0x00, 0xa4,
        0xba, 0x24, 0x46, 0x53, 0x22, 0xf9, 0x81, 0xf9, 0x33, 0x0e, 0x5d, 0xe2, 0xbd, 0xd3, 0xcf,
        0xad, 0xa9, 0x52, 0x3b, 0xb0, 0x90, 0xcf, 0xf0, 0xbe, 0xa4, 0x57, 0xe6, 0x82, 0x97, 0x3e,
        0x27, 0x4e, 0x48, 0x05, 0x59, 0x1e, 0x86, 0x5e, 0x83, 0x86, 0x0d, 0x2c, 0x6b, 0x3c, 0xe4,
        0x3b, 0x47, 0x07, 0x20, 0x8c, 0x4a, 0x63, 0xfd, 0xa6, 0xd8, 0x56, 0x2f, 0xf5, 0xeb, 0x67,
        0x1f, 0xf3, 0x92, 0x30, 0xae, 0x72, 0x4b, 0xba, 0xea, 0x6e, 0xdd, 0x0a, 0x37, 0x63, 0x77,
        0xc2, 0x09, 0xa0, 0xcc, 0x85, 0xc0, 0x5d, 0xdf, 0xc2, 0xb9, 0xe4, 0x11, 0x4d, 0xbf, 0xb7,
        0xb5, 0xa1, 0xdb, 0x7d, 0x4a, 0x3b, 0x84, 0xcf, 0x24, 0xfb, 0x48, 0x24, 0x8a, 0x72, 0x3a,
        0xed, 0xa4, 0x83, 0x19, 0x98, 0xb7, 0x8c, 0x56, 0x3b, 0x9f, 0x1f, 0xad, 0x1d, 0x3f, 0x5f,
        0x4b, 0x97, 0x7b, 0xc3, 0x76, 0xe2, 0xb8, 0xf0, 0x3b, 0xbf, 0x6e, 0x68, 0x5b, 0xb4, 0x6d,
        0x8e, 0x17, 0xb8, 0xb1, 0x1c, 0x52, 0xb2, 0xb2, 0x13, 0x75, 0x34, 0x51, 0x26, 0xea, 0x60,
        0x21, 0xb8, 0x69, 0x24, 0x2b, 0x01, 0x0c, 0xd7, 0xe4, 0xe2, 0xa6, 0x80, 0xd4, 0xa4, 0xc6,
        0x74, 0x59, 0xc2, 0xf3, 0x5b, 0xc9, 0xf7, 0x8c, 0x97, 0x0b, 0xcd, 0xe3, 0x3d, 0x78, 0x6b,
        0xe8, 0x2a, 0x38, 0x87, 0x02, 0x81, 0x81, 0x00, 0xea, 0x99, 0xf1, 0xec, 0x27, 0x26, 0x47,
        0x9b, 0x85, 0x71, 0x86, 0xb9, 0x45, 0x1b, 0xcd, 0x90, 0x28, 0xc7, 0x50, 0x7b, 0xec, 0x0e,
        0x67, 0xa5, 0x58, 0xd1, 0x11, 0x8f, 0x7c, 0xad, 0xda, 0x38, 0x63, 0xff, 0x72, 0x85, 0xeb,
        0x5d, 0xd5, 0xc0, 0x50, 0x21, 0x41, 0x66, 0xb7, 0x17, 0x6e, 0x54, 0x45, 0xc0, 0xe8, 0xa2,
        0x39, 0x1e, 0x56, 0xef, 0x39, 0xf6, 0x4c, 0x95, 0xff, 0xb2, 0x8e, 0xfe, 0xa5, 0xa0, 0x00,
        0xdf, 0x15, 0x02, 0x7a, 0x94, 0x09, 0x17, 0x2d, 0xe1, 0x0b, 0xb8, 0x8b, 0xee, 0x10, 0xc8,
        0xf0, 0x8b, 0x62, 0xdb, 0xcc, 0x4e, 0x1f, 0x16, 0xeb, 0x7c, 0x2c, 0xb4, 0x67, 0x35, 0x3c,
        0x24, 0xfb, 0xe9, 0x4a, 0x21, 0xd2, 0xd3, 0xef, 0x8e, 0x47, 0xa0, 0x11, 0xfb, 0xb8, 0x6d,
        0x73, 0xd2, 0xe3, 0xff, 0xfa, 0xb7, 0xc3, 0x3d, 0xa1, 0x1d, 0x1c, 0xc2, 0x97, 0xc2, 0x41,
        0xdb, 0x02, 0x81, 0x81, 0x00, 0xbc, 0xe0, 0xe0, 0x6f, 0xf0, 0xd4, 0x02, 0xa9, 0x78, 0x29,
        0x4f, 0x68, 0x99, 0x5e, 0x33, 0x48, 0x25, 0x44, 0xde, 0x07, 0xda, 0x73, 0xa6, 0xc4, 0xce,
        0xa4, 0x53, 0x6d, 0x3e, 0x70, 0xb3, 0xa7, 0x1c, 0x4f, 0x5e, 0x8d, 0x04, 0xc9, 0x11, 0xfc,
        0x1f, 0x0f, 0x80, 0xa4, 0x7b, 0x4c, 0xc9, 0x70, 0x89, 0xab, 0x7e, 0x1c, 0x42, 0x94, 0xb7,
        0x55, 0x1c, 0x0d, 0x24, 0xb3, 0xb3, 0xd6, 0xb2, 0x82, 0xc4, 0xa1, 0x88, 0x3c, 0x23, 0x3f,
        0x2d, 0x43, 0x00, 0xbf, 0x35, 0x42, 0xcb, 0x45, 0xfa, 0x5e, 0x87, 0x98, 0x6b, 0x98, 0xb2,
        0xad, 0x79, 0x2b, 0x18, 0x78, 0xef, 0x1a, 0x72, 0x1a, 0xb9, 0xa1, 0xc1, 0x7d, 0xa8, 0x95,
        0x49, 0xed, 0x9d, 0xeb, 0x10, 0x37, 0x25, 0x5f, 0x08, 0x92, 0x0a, 0x64, 0x05, 0xd1, 0x70,
        0x4a, 0x0e, 0xee, 0xc8, 0x8a, 0x00, 0x91, 0xdb, 0x1a, 0x4e, 0xa3, 0xf9, 0x07, 0x02, 0x81,
        0x81, 0x00, 0x9a, 0x70, 0x23, 0x81, 0x69, 0xb8, 0x5a, 0x75, 0x78, 0x20, 0x67, 0x27, 0x39,
        0xe6, 0x76, 0xa9, 0x8b, 0x1e, 0xc2, 0xce, 0x01, 0x74, 0xee, 0x28, 0x3c, 0x52, 0xcd, 0x73,
        0x9f, 0x09, 0x37, 0xd9, 0xdd, 0x82, 0x81, 0x5a, 0xc5, 0xb9, 0xed, 0x07, 0xff, 0xf8, 0x14,
        0x7c, 0xd0, 0xd5, 0x1c, 0xed, 0x5f, 0x4a, 0x02, 0x1b, 0x20, 0xec, 0xe7, 0x1f, 0xef, 0x11,
        0x44, 0x13, 0x8e, 0xd3, 0x76, 0x2d, 0x0e, 0xcd, 0x49, 0x25, 0x92, 0x48, 0x22, 0x77, 0xa7,
        0x90, 0x59, 0xc4, 0x87, 0x99, 0xc2, 0x8c, 0x43, 0x02, 0x74, 0xcf, 0xdd, 0x91, 0x82, 0x6a,
        0x7f, 0x2e, 0xf0, 0x70, 0xbb, 0x61, 0x3b, 0x7c, 0x21, 0x0e, 0xdb, 0xc3, 0x14, 0xe9, 0x35,
        0x48, 0x0d, 0xb0, 0xa5, 0x58, 0x2b, 0xde, 0x80, 0xe7, 0x94, 0xd2, 0xe5, 0x03, 0x53, 0x82,
        0x7b, 0x85, 0xeb, 0xb5, 0x25, 0x84, 0xb8, 0xb0, 0xc9, 0xf7, 0x02, 0x81, 0x81, 0x00, 0xbc,
        0xbb, 0xfc, 0xa8, 0xfe, 0xbd, 0xeb, 0x57, 0x0a, 0x62, 0x45, 0x1e, 0x21, 0x3a, 0xb7, 0x05,
        0x9d, 0x70, 0x1e, 0x69, 0x3c, 0x89, 0x9a, 0x18, 0x48, 0xe0, 0x7d, 0x18, 0xc9, 0x6e, 0xf6,
        0xa5, 0xc2, 0xad, 0x30, 0xae, 0xbb, 0x1c, 0x6c, 0x63, 0x41, 0x6a, 0x4d, 0x42, 0x8e, 0x8e,
        0xa1, 0x2f, 0x59, 0xf1, 0xca, 0x57, 0x54, 0xd4, 0xa4, 0x09, 0x60, 0xb9, 0x65, 0x76, 0x47,
        0xfa, 0xfe, 0x6f, 0x9b, 0x2a, 0x4a, 0x26, 0xc5, 0x95, 0xa8, 0x95, 0xae, 0x56, 0x62, 0x53,
        0x37, 0x29, 0xda, 0xcf, 0xc0, 0xb0, 0xb6, 0xbb, 0x63, 0xb7, 0xe2, 0x3f, 0x04, 0xfa, 0x3a,
        0xfa, 0x73, 0x10, 0x6f, 0x73, 0xca, 0x13, 0xd5, 0x74, 0x2f, 0xe6, 0x47, 0x89, 0x8e, 0xaf,
        0x7c, 0x21, 0x65, 0x40, 0x01, 0x30, 0x07, 0x7c, 0x4b, 0xb7, 0x45, 0x0a, 0xa7, 0xca, 0xf6,
        0x5c, 0xc8, 0xd2, 0x95, 0xc8, 0x55, 0xdb, 0x02, 0x81, 0x81, 0x00, 0x9b, 0xc7, 0x82, 0x75,
        0xef, 0xe7, 0x0b, 0x94, 0x00, 0xb3, 0x29, 0xd3, 0x04, 0x00, 0x59, 0x3d, 0xa9, 0xa4, 0x6f,
        0xe3, 0x48, 0x2f, 0xe9, 0xe9, 0x47, 0x47, 0xb9, 0xd4, 0x79, 0x27, 0x66, 0xbe, 0xc4, 0xf1,
        0x41, 0x52, 0x07, 0x22, 0x5f, 0x24, 0xa5, 0xa1, 0x79, 0x12, 0xce, 0x7c, 0x33, 0xd8, 0x2a,
        0x4b, 0x75, 0xec, 0x97, 0x05, 0xab, 0x4e, 0x28, 0x52, 0x91, 0x17, 0x9d, 0xbe, 0x0a, 0x4f,
        0x2f, 0xe9, 0x79, 0xec, 0x66, 0x04, 0x7b, 0x42, 0xc8, 0x35, 0xad, 0x64, 0x8a, 0x2b, 0x7f,
        0x8c, 0x76, 0xd3, 0xdb, 0x81, 0xdc, 0x93, 0xe5, 0x46, 0x04, 0x04, 0xfb, 0x7e, 0x48, 0x82,
        0x14, 0xaf, 0xee, 0x2a, 0x8a, 0x2c, 0x02, 0x0d, 0x69, 0x72, 0x89, 0x44, 0x11, 0x9d, 0xfa,
        0xb9, 0xfa, 0xf2, 0x03, 0x1d, 0xf9, 0x28, 0x34, 0xd2, 0x06, 0x76, 0x4a, 0xd8, 0x9c, 0x9a,
        0xbd, 0xcd, 0x18, 0x03,
    ];

    // Synthetic unit-test-only RSA-2048 PKCS#8 DER key #2 (for JWKS kid rotation).
    const TEST_RSA_DER_2: &[u8] = &[
        0x30, 0x82, 0x04, 0xbf, 0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86,
        0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00, 0x04, 0x82, 0x04, 0xa9, 0x30, 0x82, 0x04, 0xa5,
        0x02, 0x01, 0x00, 0x02, 0x82, 0x01, 0x01, 0x00, 0x96, 0x26, 0x8a, 0x16, 0xe9, 0x43, 0xb8,
        0x16, 0xb6, 0x72, 0xa3, 0x72, 0x66, 0x8b, 0xfd, 0x98, 0xde, 0xb1, 0x95, 0x40, 0x1c, 0x4e,
        0x54, 0x62, 0x32, 0x62, 0xef, 0x81, 0x74, 0xca, 0x14, 0xd2, 0xa8, 0xa2, 0xac, 0x2b, 0x57,
        0x01, 0x39, 0x2b, 0x7a, 0x9e, 0xde, 0x3f, 0xa6, 0x8e, 0x14, 0xb9, 0x3a, 0x28, 0x09, 0xfb,
        0x36, 0x9e, 0x63, 0x9c, 0x71, 0x21, 0xec, 0x9c, 0xe8, 0x98, 0xb4, 0xc1, 0x78, 0xf8, 0xe8,
        0x1f, 0x26, 0xec, 0xd9, 0x00, 0xe8, 0x67, 0x8f, 0x0d, 0xbd, 0xa8, 0xdc, 0x0b, 0x47, 0xa6,
        0xc9, 0x0a, 0xd1, 0x44, 0x68, 0x1c, 0x2b, 0xf2, 0x4f, 0x69, 0xd1, 0xd2, 0x36, 0xe9, 0xe3,
        0xa9, 0x1f, 0xf6, 0xd6, 0x47, 0x11, 0xfe, 0x11, 0xce, 0xbd, 0xe1, 0x34, 0x26, 0xa8, 0xaa,
        0xf4, 0xdd, 0xc0, 0xaf, 0x7e, 0x52, 0xeb, 0x9e, 0x09, 0x1f, 0xe6, 0x47, 0xae, 0xd3, 0x3e,
        0xc3, 0x42, 0x42, 0x42, 0x0b, 0x87, 0xfd, 0x91, 0x54, 0x3f, 0xfa, 0xf9, 0x8c, 0x91, 0xf9,
        0xcb, 0xd1, 0x32, 0xe3, 0x52, 0x42, 0x97, 0x9c, 0x60, 0x7b, 0xcd, 0x61, 0x66, 0xde, 0x72,
        0x3d, 0x77, 0xb9, 0xdb, 0x17, 0x7a, 0x4a, 0x5c, 0x70, 0x76, 0x1b, 0x30, 0xd2, 0xe4, 0x43,
        0xa9, 0x28, 0x45, 0x3a, 0xb6, 0x11, 0x2c, 0x39, 0x4d, 0xa9, 0x49, 0xc9, 0x09, 0x2c, 0x2a,
        0x74, 0x5a, 0xc9, 0xe2, 0xe9, 0xad, 0xa8, 0xb7, 0x5d, 0x9e, 0x09, 0x66, 0xcb, 0x8e, 0xa8,
        0x08, 0x5b, 0x08, 0x6b, 0xeb, 0x8d, 0x46, 0x90, 0xdf, 0xf4, 0x8f, 0xe6, 0xd9, 0xe0, 0xd6,
        0x59, 0x1d, 0x83, 0x3d, 0x93, 0x4c, 0xc9, 0x09, 0x50, 0xd8, 0x56, 0x6a, 0x08, 0xbe, 0xa2,
        0x0b, 0xdd, 0xd2, 0x6a, 0x8e, 0x20, 0x08, 0x64, 0xec, 0xeb, 0xc5, 0xdb, 0x33, 0xaf, 0x83,
        0xa7, 0x0e, 0x66, 0x4f, 0x3d, 0xee, 0x58, 0xd1, 0x7b, 0x02, 0x03, 0x01, 0x00, 0x01, 0x02,
        0x82, 0x01, 0x00, 0x02, 0x22, 0x1c, 0xb5, 0x07, 0x83, 0x63, 0xae, 0x2b, 0x5f, 0xa4, 0xb1,
        0xf2, 0xf3, 0xeb, 0x1a, 0x74, 0x04, 0xd9, 0xe0, 0xa9, 0x86, 0x4a, 0x7b, 0xbc, 0x73, 0x86,
        0xf2, 0xb3, 0xe7, 0x69, 0x51, 0xa8, 0x6f, 0x40, 0x1e, 0x82, 0xd9, 0x0c, 0xb6, 0x70, 0xfb,
        0x8c, 0x66, 0x94, 0xe2, 0x50, 0xc6, 0x64, 0x7a, 0xe8, 0xb4, 0x0f, 0xaa, 0x26, 0xa4, 0x98,
        0x23, 0x54, 0x95, 0x44, 0x56, 0xf1, 0xbe, 0x0c, 0x2b, 0x47, 0xcf, 0x34, 0x29, 0x7b, 0xf4,
        0xae, 0x03, 0x47, 0x17, 0x40, 0xaa, 0x1f, 0xb9, 0xc3, 0xf7, 0xbb, 0x19, 0xb6, 0x77, 0x6c,
        0x8f, 0xaf, 0x3c, 0x99, 0xa3, 0x59, 0x77, 0x5b, 0x8f, 0x7b, 0x93, 0x38, 0x72, 0x5f, 0x1d,
        0x6e, 0xef, 0x1e, 0x7d, 0x34, 0x92, 0xbf, 0xdc, 0x43, 0xdb, 0xdf, 0x44, 0xf7, 0x47, 0x6a,
        0x92, 0xb5, 0xb0, 0x0b, 0x55, 0x96, 0x77, 0x88, 0x08, 0x55, 0xa1, 0xb2, 0xf8, 0xf6, 0x8d,
        0x8d, 0xe9, 0xc1, 0x46, 0x5d, 0x0e, 0x67, 0x2e, 0xa2, 0x4d, 0x84, 0x63, 0xb7, 0x4c, 0xff,
        0xe5, 0x46, 0x12, 0xf1, 0xff, 0x63, 0xee, 0x9f, 0xdd, 0x8b, 0x62, 0xdd, 0x2a, 0x60, 0x28,
        0x87, 0xb2, 0x6f, 0x52, 0x6f, 0xac, 0x62, 0xbf, 0x35, 0x0e, 0x55, 0x5f, 0xa6, 0x52, 0x35,
        0x7e, 0x91, 0xfa, 0xca, 0x9f, 0xe8, 0x78, 0xb5, 0xc8, 0x0d, 0xe1, 0x13, 0x19, 0xc2, 0xe7,
        0x05, 0xb3, 0x57, 0x43, 0x03, 0x5b, 0x82, 0x4c, 0x37, 0xc8, 0xb8, 0x65, 0x17, 0xb2, 0x2b,
        0x97, 0x35, 0x95, 0x7e, 0x5b, 0xe9, 0xde, 0x87, 0x86, 0x67, 0x20, 0x22, 0x11, 0x21, 0x50,
        0xbd, 0xb7, 0x93, 0x70, 0xc6, 0x8e, 0x73, 0x50, 0xa3, 0xf0, 0x8d, 0x2a, 0x2d, 0x26, 0xfa,
        0xd6, 0x97, 0x34, 0xd8, 0xf5, 0x1b, 0x50, 0xc5, 0x39, 0x31, 0x7f, 0xd9, 0xe4, 0x4f, 0x3a,
        0xb6, 0x12, 0xc6, 0x01, 0x02, 0x81, 0x81, 0x00, 0xd0, 0xc5, 0x4f, 0x26, 0x34, 0xd6, 0x34,
        0x6b, 0x06, 0xd3, 0x48, 0x8a, 0xd9, 0x90, 0xc3, 0x81, 0xf0, 0x0a, 0x1f, 0xe3, 0xa0, 0x3c,
        0x56, 0x14, 0x3e, 0xea, 0x61, 0xbe, 0x20, 0x4d, 0x50, 0xd7, 0x2c, 0xee, 0xc5, 0xf7, 0xf7,
        0x69, 0x99, 0x58, 0x34, 0x65, 0x97, 0xdf, 0xb9, 0xb8, 0x85, 0xed, 0x27, 0x07, 0x06, 0x62,
        0xf6, 0xa0, 0x8e, 0x4c, 0xa0, 0xd6, 0xe4, 0x12, 0x23, 0x3b, 0x97, 0xbd, 0xa4, 0x28, 0xd4,
        0xb5, 0x3f, 0x69, 0x84, 0x57, 0x97, 0x94, 0xfc, 0x40, 0x12, 0xe0, 0xeb, 0xe3, 0x73, 0x23,
        0x4e, 0x12, 0x5f, 0xa4, 0x2a, 0x10, 0xdc, 0x29, 0xea, 0x7c, 0xec, 0x28, 0x3f, 0xb3, 0xa5,
        0x6f, 0x59, 0xf6, 0x9f, 0x3f, 0xb6, 0x25, 0x1f, 0x27, 0xdf, 0xbf, 0x87, 0x8c, 0x95, 0x20,
        0xd8, 0xcf, 0xe1, 0x44, 0x18, 0xc0, 0x9e, 0x09, 0x2b, 0x39, 0xd4, 0x71, 0x6f, 0x3b, 0xf8,
        0xbb, 0x02, 0x81, 0x81, 0x00, 0xb8, 0x1e, 0x51, 0x07, 0x0b, 0x7e, 0x19, 0xcb, 0x02, 0xcf,
        0xc4, 0x65, 0x25, 0x5e, 0x07, 0x1d, 0x7d, 0x8c, 0xcd, 0x0e, 0x82, 0x40, 0x5f, 0x4c, 0xa1,
        0xb4, 0xe8, 0x1e, 0x92, 0x19, 0xca, 0x88, 0x03, 0x82, 0x11, 0xb8, 0x35, 0x7f, 0x61, 0x0e,
        0x92, 0x1b, 0x3c, 0xb1, 0x3a, 0x68, 0x7f, 0xdc, 0x74, 0xcc, 0x37, 0x8c, 0x3e, 0xd4, 0x8f,
        0x14, 0xc6, 0xf2, 0x63, 0xc4, 0x50, 0xae, 0x7d, 0xca, 0x3c, 0xa9, 0x2a, 0xd6, 0xd1, 0x29,
        0x63, 0x71, 0xcd, 0xe1, 0x82, 0x42, 0x47, 0xfb, 0xbc, 0xaf, 0xfa, 0xb4, 0x36, 0xf3, 0x1c,
        0x67, 0x73, 0x6f, 0x91, 0xbe, 0x34, 0xff, 0xc4, 0x60, 0xee, 0x33, 0xfc, 0xc5, 0xf0, 0x79,
        0x2e, 0xde, 0x80, 0x08, 0xc7, 0x8b, 0xe2, 0xf4, 0x19, 0xf0, 0x9c, 0xb8, 0xf9, 0x8b, 0x42,
        0xa7, 0x54, 0xcd, 0x85, 0xa6, 0x7c, 0x7c, 0x35, 0xa9, 0x30, 0xbe, 0x5e, 0x41, 0x02, 0x81,
        0x81, 0x00, 0xc2, 0x83, 0x23, 0x94, 0x80, 0x64, 0x17, 0xa0, 0xa4, 0x52, 0x54, 0xe3, 0x71,
        0x84, 0x2c, 0x74, 0x33, 0x36, 0xeb, 0xb1, 0x44, 0x89, 0x12, 0xd6, 0x78, 0x2c, 0x1e, 0x77,
        0x6b, 0x57, 0x3d, 0xfb, 0xcd, 0x94, 0x86, 0x84, 0xdb, 0x52, 0xdb, 0x19, 0xd0, 0x6f, 0xdb,
        0x8a, 0x0a, 0x5a, 0xff, 0x05, 0x0f, 0x78, 0xbf, 0x1d, 0x93, 0x95, 0xd2, 0x1f, 0x59, 0x37,
        0xfe, 0x75, 0x5b, 0xb8, 0x59, 0x4f, 0xca, 0xd4, 0x74, 0x22, 0x8e, 0xfb, 0x7b, 0xdf, 0xb4,
        0x8e, 0x8e, 0x5c, 0x10, 0x7a, 0xd9, 0xad, 0x28, 0x88, 0x7b, 0x64, 0x29, 0x12, 0x26, 0x53,
        0x61, 0x1d, 0xf8, 0xa8, 0xfd, 0xcb, 0x1e, 0x56, 0xfd, 0xcb, 0x7a, 0xb1, 0x8a, 0x7c, 0x6c,
        0xf3, 0xb7, 0x4c, 0x8a, 0x6e, 0xc4, 0x17, 0x5a, 0x96, 0xa9, 0x0b, 0x3e, 0x62, 0x19, 0x01,
        0xd5, 0xfc, 0xca, 0xf6, 0x6d, 0x96, 0x66, 0xc2, 0x24, 0xa3, 0x02, 0x81, 0x81, 0x00, 0x90,
        0x97, 0xde, 0x72, 0x75, 0xe8, 0x16, 0x41, 0x84, 0x77, 0xbe, 0x78, 0xe0, 0x9b, 0xb3, 0x62,
        0xc9, 0x92, 0xa6, 0x07, 0x5a, 0xeb, 0x4a, 0xec, 0x57, 0xa2, 0x47, 0x18, 0x9b, 0x0c, 0x7e,
        0x2d, 0xca, 0xf3, 0x7f, 0x0e, 0xf7, 0x94, 0x8d, 0x98, 0x6f, 0xcd, 0xcc, 0x20, 0x33, 0x0a,
        0x96, 0x3f, 0x7f, 0xca, 0x51, 0x65, 0x66, 0x82, 0x6f, 0xcb, 0x95, 0x62, 0x0e, 0x4f, 0xc2,
        0x3d, 0x06, 0xb4, 0xa8, 0x67, 0x02, 0x29, 0xaa, 0x21, 0xa2, 0xe3, 0x61, 0x18, 0x54, 0xbf,
        0xd0, 0xe0, 0x36, 0x12, 0xce, 0x04, 0x71, 0x93, 0x03, 0x1f, 0x8b, 0x5c, 0x77, 0x4c, 0xb5,
        0x3a, 0x97, 0xf2, 0xb7, 0x9f, 0x44, 0x47, 0xfe, 0xce, 0x6c, 0xac, 0x78, 0x48, 0x6c, 0xcd,
        0xc2, 0xf2, 0x88, 0xdc, 0x99, 0x77, 0xfb, 0x22, 0x0e, 0xba, 0x72, 0xb2, 0xe4, 0xdf, 0x16,
        0xac, 0x45, 0x48, 0x15, 0xeb, 0xab, 0x01, 0x02, 0x81, 0x81, 0x00, 0xc7, 0xdf, 0xc2, 0xa8,
        0x3b, 0x7d, 0x7f, 0x57, 0x6d, 0xc3, 0x74, 0xf9, 0x9d, 0x11, 0xea, 0x34, 0x17, 0x37, 0x7b,
        0x64, 0x05, 0x77, 0x32, 0x55, 0x55, 0x04, 0x2e, 0x06, 0x31, 0xd4, 0x47, 0x82, 0xe6, 0xdb,
        0x42, 0xfa, 0x11, 0x00, 0x2c, 0xbb, 0x9b, 0x85, 0x05, 0xba, 0xb3, 0xbd, 0xc1, 0xc4, 0x18,
        0x2a, 0x62, 0xc6, 0xe4, 0x3f, 0x52, 0x93, 0x57, 0xf0, 0xb5, 0x49, 0xbc, 0x34, 0xa3, 0x06,
        0x6b, 0x81, 0x63, 0x71, 0xf4, 0x06, 0x8f, 0xe3, 0xf2, 0x9a, 0x23, 0x16, 0x10, 0x95, 0xc4,
        0xca, 0xdd, 0xc0, 0x7c, 0xe9, 0x77, 0x37, 0x0d, 0xdb, 0xd7, 0x9b, 0x53, 0xfd, 0x3a, 0x8b,
        0x00, 0x9d, 0x6e, 0x66, 0xba, 0x8e, 0x16, 0x65, 0xf4, 0xd4, 0xa7, 0x0f, 0x03, 0xf7, 0xd7,
        0x5a, 0x1e, 0x92, 0x73, 0x2c, 0xb2, 0x90, 0x51, 0x40, 0xb9, 0x80, 0x6a, 0xe0, 0xda, 0x7b,
        0x3b, 0xa1, 0xe9, 0xf3,
    ];

    fn read_der_tlv(bytes: &[u8]) -> (u8, &[u8], &[u8]) {
        let tag = bytes[0];
        let (len, hdr) = if bytes[1] & 0x80 == 0 {
            (bytes[1] as usize, 2usize)
        } else {
            let cnt = (bytes[1] & 0x7f) as usize;
            let mut l = 0usize;
            for &b in &bytes[2..2 + cnt] {
                l = (l << 8) | (b as usize);
            }
            (l, 2 + cnt)
        };
        (tag, &bytes[hdr..hdr + len], &bytes[hdr + len..])
    }

    fn rsa_n_e_b64(kp: &ring::signature::RsaKeyPair) -> (String, String) {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let (tag, body, _) = read_der_tlv(kp.public().as_ref());
        assert_eq!(tag, 0x30);
        let (tag_n, n_raw, rest) = read_der_tlv(body);
        assert_eq!(tag_n, 0x02);
        let (tag_e, e_raw, _) = read_der_tlv(rest);
        assert_eq!(tag_e, 0x02);
        let n = n_raw.strip_prefix(&[0]).unwrap_or(n_raw);
        let e = e_raw.strip_prefix(&[0]).unwrap_or(e_raw);
        (URL_SAFE_NO_PAD.encode(n), URL_SAFE_NO_PAD.encode(e))
    }

    struct MockOAuthSigner {
        rng: ring::rand::SystemRandom,
        rsa1: ring::signature::RsaKeyPair,
        rsa2: ring::signature::RsaKeyPair,
        ec_kp: ring::signature::EcdsaKeyPair,
        ec_x_b64: String,
        ec_y_b64: String,
    }

    impl MockOAuthSigner {
        fn new() -> Self {
            use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
            use ring::signature::{
                EcdsaKeyPair, RsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING,
            };
            let rng = ring::rand::SystemRandom::new();
            let rsa1 = RsaKeyPair::from_pkcs8(TEST_RSA_DER_1).unwrap();
            let rsa2 = RsaKeyPair::from_pkcs8(TEST_RSA_DER_2).unwrap();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                .unwrap();
            let ec_kp = EcdsaKeyPair::from_pkcs8(
                &ECDSA_P256_SHA256_FIXED_SIGNING,
                pkcs8.as_ref(),
                &rng,
            )
            .unwrap();
            let (ec_x_b64, ec_y_b64) = {
                use ring::signature::KeyPair;
                let ec_pub = ec_kp.public_key().as_ref();
                (
                    URL_SAFE_NO_PAD.encode(&ec_pub[1..33]),
                    URL_SAFE_NO_PAD.encode(&ec_pub[33..65]),
                )
            };
            Self {
                rng,
                rsa1,
                rsa2,
                ec_kp,
                ec_x_b64,
                ec_y_b64,
            }
        }

        fn jwks_json(&self, include_rsa2: bool) -> Value {
            let (n1, e1) = rsa_n_e_b64(&self.rsa1);
            let mut keys = vec![
                json!({ "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "rsa-1", "n": n1, "e": e1 }),
                json!({ "kty": "RSA", "use": "sig", "alg": "PS256", "kid": "rsa-pss-1", "n": n1, "e": e1 }),
                json!({ "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256", "kid": "ec-1", "x": self.ec_x_b64, "y": self.ec_y_b64 }),
            ];
            if include_rsa2 {
                let (n2, e2) = rsa_n_e_b64(&self.rsa2);
                keys.push(json!({ "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "rsa-2", "n": n2, "e": e2 }));
            }
            json!({ "keys": keys })
        }

        fn sign_jwt(&self, alg: &str, kid: &str, claims: &Value) -> String {
            use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
            let hdr = json!({ "typ": "JWT", "alg": alg, "kid": kid });
            let hdr_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&hdr).unwrap());
            let pay_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
            let signing_input = format!("{hdr_b64}.{pay_b64}");
            let sig_bytes = match (alg, kid) {
                ("RS256", "rsa-1") => {
                    let mut sig = vec![0u8; self.rsa1.public().modulus_len()];
                    self.rsa1
                        .sign(
                            &ring::signature::RSA_PKCS1_SHA256,
                            &self.rng,
                            signing_input.as_bytes(),
                            &mut sig,
                        )
                        .unwrap();
                    sig
                }
                ("RS256", "rsa-2") => {
                    let mut sig = vec![0u8; self.rsa2.public().modulus_len()];
                    self.rsa2
                        .sign(
                            &ring::signature::RSA_PKCS1_SHA256,
                            &self.rng,
                            signing_input.as_bytes(),
                            &mut sig,
                        )
                        .unwrap();
                    sig
                }
                ("PS256", _) => {
                    let mut sig = vec![0u8; self.rsa1.public().modulus_len()];
                    self.rsa1
                        .sign(
                            &ring::signature::RSA_PSS_SHA256,
                            &self.rng,
                            signing_input.as_bytes(),
                            &mut sig,
                        )
                        .unwrap();
                    sig
                }
                ("ES256", _) => self
                    .ec_kp
                    .sign(&self.rng, signing_input.as_bytes())
                    .unwrap()
                    .as_ref()
                    .to_vec(),
                other => panic!("unsupported test alg/kid: {other:?}"),
            };
            let sig_b64 = URL_SAFE_NO_PAD.encode(&sig_bytes);
            format!("{signing_input}.{sig_b64}")
        }
    }

    type TokenGate = Arc<(std::sync::Mutex<(bool, bool)>, std::sync::Condvar)>;

    #[derive(Clone)]
    struct MockControl {
        base_url: String,
        discovery_jwks_override: Option<String>,
        include_rsa2: bool,
        id_alg: String,
        id_kid: String,
        access_alg: String,
        access_kid: String,
        subject: String,
        scope: String,
        expected_code_challenge: String,
        expected_nonce: String,
        id_overrides: serde_json::Map<String, Value>,
        access_overrides: serde_json::Map<String, Value>,
        omit_id_token: bool,
        tamper_id_sig: bool,
        token_error: Option<(u16, String)>,
        token_transport_drop: bool,
        jwks_hits: usize,
        code_count: usize,
        refresh_count: usize,
        revoked_tokens: Vec<String>,
        revoke_status: u16,
        clock_offset_ms: i64,
        models_payload: Value,
        responses_bodies: Vec<Value>,
        responses_http_error: Option<(u16, Value)>,
        sse_frames: Vec<Value>,
        sse_omit_done_complete: bool,
        sse_split_chunks: bool,
        token_gate: Option<TokenGate>,
    }

    impl MockControl {
        fn new(base_url: String) -> Self {
            Self {
                base_url,
                discovery_jwks_override: None,
                include_rsa2: false,
                id_alg: "RS256".to_owned(),
                id_kid: "rsa-1".to_owned(),
                access_alg: "ES256".to_owned(),
                access_kid: "ec-1".to_owned(),
                subject: "sub-syn-1".to_owned(),
                scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct".to_owned(),
                expected_code_challenge: String::new(),
                expected_nonce: String::new(),
                id_overrides: serde_json::Map::new(),
                access_overrides: serde_json::Map::new(),
                omit_id_token: false,
                tamper_id_sig: false,
                token_error: None,
                token_transport_drop: false,
                jwks_hits: 0,
                code_count: 0,
                refresh_count: 0,
                revoked_tokens: Vec::new(),
                revoke_status: 200,
                clock_offset_ms: 0,
                models_payload: json!({
                    "models": [
                        { "slug": "gpt-5.4", "display_name": "GPT-5.4", "visibility": "list" },
                        { "slug": "hidden-model", "display_name": "Hidden", "visibility": "hide" },
                        { "slug": "gpt-5.4", "display_name": "Duplicate", "visibility": "list" },
                        { "slug": "gpt-5-mini", "display_name": "GPT-5 Mini", "visibility": "list" }
                    ]
                }),
                responses_bodies: Vec::new(),
                responses_http_error: None,
                sse_frames: vec![
                    json!({ "type": "response.output_text.delta", "delta": "Hello 你好 " }),
                    json!({ "type": "response.output_text.delta", "delta": "from ChatGPT!" }),
                    json!({ "type": "response.completed", "response": { "status": "completed" } }),
                ],
                sse_omit_done_complete: false,
                sse_split_chunks: false,
                token_gate: None,
            }
        }
    }

    struct MockChatGptServer {
        base_url: String,
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        control: Arc<std::sync::Mutex<MockControl>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockChatGptServer {
        fn endpoints(&self) -> crate::chatgpt::TestEndpoints {
            crate::chatgpt::TestEndpoints {
                issuer: self.base_url.clone(),
                authorize_url: format!("{}/api/accounts/authorize", self.base_url),
                token_url: format!("{}/api/accounts/oauth/token", self.base_url),
                resource: "https://api.openai.com/v1".to_owned(),
                api_base: format!("{}/v1", self.base_url),
            }
        }

        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let base_url = format!("http://127.0.0.1:{}", addr.port());
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            let control = Arc::new(std::sync::Mutex::new(MockControl::new(base_url.clone())));
            let ctrl_ref = Arc::clone(&control);
            let signer = Arc::new(MockOAuthSigner::new());

            let handle = thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else {
                        break;
                    };
                    let c = Arc::clone(&ctrl_ref);
                    let s = Arc::clone(&signer);
                    thread::spawn(move || handle_mock_conn(stream, c, s));
                }
            });

            Self {
                base_url,
                addr,
                stop,
                control,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockChatGptServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn read_http_request(stream: &mut TcpStream) -> Option<(String, HashMap<String, String>, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        while header_end.is_none() {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
        }
        let h_end = header_end?;
        let head_str = std::str::from_utf8(&buf[..h_end]).ok()?.to_owned();
        let mut lines = head_str.split("\r\n");
        let req_line = lines.next()?.to_owned();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = buf[h_end + 4..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);
        Some((req_line, headers, body))
    }

    fn write_json_resp(stream: &mut TcpStream, status: &str, value: &Value) {
        let body = value.to_string();
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-Request-Id: syn-req-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    fn handle_mock_conn(
        mut stream: TcpStream,
        control: Arc<std::sync::Mutex<MockControl>>,
        signer: Arc<MockOAuthSigner>,
    ) {
        let Some((req_line, headers, body)) = read_http_request(&mut stream) else {
            return;
        };
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");

        if method == "GET" && target == "/.well-known/openid-configuration" {
            let c = control.lock().unwrap();
            let jwks_uri = c
                .discovery_jwks_override
                .clone()
                .unwrap_or_else(|| format!("{}/.well-known/jwks.json", c.base_url));
            let val = json!({
                "issuer": c.base_url,
                "authorization_endpoint": format!("{}/api/accounts/authorize", c.base_url),
                "token_endpoint": format!("{}/api/accounts/oauth/token", c.base_url),
                "jwks_uri": jwks_uri,
                "revocation_endpoint": format!("{}/oauth/revoke", c.base_url),
            });
            drop(c);
            write_json_resp(&mut stream, "200 OK", &val);
            return;
        }

        if method == "GET" && target == "/.well-known/jwks.json" {
            let include_rsa2 = {
                let mut c = control.lock().unwrap();
                c.jwks_hits += 1;
                c.include_rsa2
            };
            write_json_resp(&mut stream, "200 OK", &signer.jwks_json(include_rsa2));
            return;
        }

        if method == "POST" && target == "/oauth/revoke" {
            let params: HashMap<String, String> = url::form_urlencoded::parse(&body)
                .into_owned()
                .collect();
            let status = {
                let mut c = control.lock().unwrap();
                if let Some(tok) = params.get("token") {
                    c.revoked_tokens.push(tok.clone());
                }
                c.revoke_status
            };
            let status_line = match status {
                200 => "200 OK",
                500 => "500 Internal Server Error",
                _ => "400 Bad Request",
            };
            let resp = format!("HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            return;
        }

        if method == "POST" && target == "/api/accounts/oauth/token" {
            let params: HashMap<String, String> = url::form_urlencoded::parse(&body)
                .into_owned()
                .collect();
            assert!(!params.contains_key("client_secret"));
            assert_eq!(
                params.get("resource").map(String::as_str),
                Some("https://api.openai.com/v1")
            );
            let is_refresh = params.get("grant_type").map(String::as_str) == Some("refresh_token");
            let gate = {
                let mut c = control.lock().unwrap();
                if is_refresh {
                    assert!(!params.contains_key("scope"), "refresh must omit scope");
                    c.refresh_count += 1;
                } else {
                    c.code_count += 1;
                    if !c.expected_code_challenge.is_empty() {
                        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
                        use sha2::{Digest, Sha256};
                        let verifier = params.get("code_verifier").map(String::as_str).unwrap_or("");
                        let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                        assert_eq!(computed, c.expected_code_challenge);
                    }
                }
                c.token_gate.clone()
            };
            if let Some(gate) = gate {
                let (lock, cv) = &*gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
            }
            let c = control.lock().unwrap().clone();
            if c.token_transport_drop {
                drop(stream);
                return;
            }
            if let Some((status, code)) = c.token_error {
                let status_line = if status == 503 {
                    "503 Service Unavailable"
                } else {
                    "400 Bad Request"
                };
                write_json_resp(&mut stream, status_line, &json!({ "error": code }));
                return;
            }
            let client_id = params.get("client_id").cloned().unwrap_or_default();
            let now_s = (runtime::now_ms() + c.clock_offset_ms) / 1000;
            let mut id_claims = json!({
                "iss": c.base_url,
                "aud": client_id,
                "sub": c.subject,
                "email": "syn@example.invalid",
                "nonce": c.expected_nonce,
                "iat": now_s,
                "exp": now_s + 3600,
            });
            if let Some(obj) = id_claims.as_object_mut() {
                for (k, v) in c.id_overrides {
                    obj.insert(k, v);
                }
            }
            let mut id_jwt = signer.sign_jwt(&c.id_alg, &c.id_kid, &id_claims);
            if c.tamper_id_sig {
                id_jwt.truncate(id_jwt.len().saturating_sub(6));
                id_jwt.push_str("AAAAAA");
            }
            let mut access_claims = json!({
                "iss": c.base_url,
                "aud": "https://api.openai.com/v1",
                "sub": c.subject,
                "client_id": client_id,
                "scope": c.scope,
                "iat": now_s,
                "exp": now_s + 3600,
            });
            if let Some(obj) = access_claims.as_object_mut() {
                for (k, v) in c.access_overrides {
                    obj.insert(k, v);
                }
            }
            let access_jwt = signer.sign_jwt(&c.access_alg, &c.access_kid, &access_claims);
            let refresh_tok = if is_refresh {
                format!("rotated-{}", c.refresh_count)
            } else {
                "syn-refresh-1".to_owned()
            };
            let mut payload = json!({
                "token_type": "Bearer",
                "access_token": access_jwt,
                "refresh_token": refresh_tok,
                "scope": c.scope,
                "expires_in": 3600,
            });
            if !c.omit_id_token {
                payload["id_token"] = Value::String(id_jwt);
            }
            write_json_resp(&mut stream, "200 OK", &payload);
            return;
        }

        if method == "GET" && target == "/v1/models" {
            let auth = headers.get("authorization").cloned().unwrap_or_default();
            if !auth.starts_with("Bearer ") {
                write_json_resp(&mut stream, "401 Unauthorized", &json!({ "error": { "code": "invalid_token" } }));
                return;
            }
            let payload = control.lock().unwrap().models_payload.clone();
            write_json_resp(&mut stream, "200 OK", &payload);
            return;
        }

        if method == "POST" && target == "/v1/responses" {
            let parsed_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let c = {
                let mut guard = control.lock().unwrap();
                guard.responses_bodies.push(parsed_body);
                guard.clone()
            };
            if let Some((status, err_val)) = c.responses_http_error {
                let status_line = match status {
                    429 => "429 Too Many Requests",
                    503 => "503 Service Unavailable",
                    _ => "403 Forbidden",
                };
                write_json_resp(&mut stream, status_line, &err_val);
                return;
            }
            let mut sse = String::new();
            for frame in &c.sse_frames {
                sse.push_str(&format!("data: {frame}\r\n\r\n"));
            }
            if c.sse_omit_done_complete {
                sse.push_str("data: [DONE]\n\n");
            }
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Request-Id: syn-stream-1\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.flush();
            if c.sse_split_chunks {
                for chunk in sse.as_bytes().chunks(7) {
                    let _ = stream.write_all(chunk);
                    let _ = stream.flush();
                }
            } else {
                let _ = stream.write_all(sse.as_bytes());
                let _ = stream.flush();
            }
            return;
        }

        write_json_resp(&mut stream, "404 Not Found", &json!({}));
    }

    struct SharedSecretHost {
        profile: PathBuf,
        window: Window,
        secrets: Arc<std::sync::Mutex<HashMap<String, String>>>,
        opened_urls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl SharedSecretHost {
        fn new(
            profile: &Path,
            window: Window,
            secrets: Arc<std::sync::Mutex<HashMap<String, String>>>,
        ) -> Self {
            Self {
                profile: profile.to_path_buf(),
                window,
                secrets,
                opened_urls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn call(&mut self, channel: &str, payload: Value) -> Value {
            dispatch(self, channel, &payload).expect("expected channel to be dispatched")
        }
    }

    impl SpokeHost for SharedSecretHost {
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
            self.opened_urls.lock().unwrap().push(url.to_owned());
            Ok(())
        }
    }

    fn complete_loopback_login(host: &mut TestHost, server: &MockChatGptServer, client_id: &str) -> Value {
        let started = host.call("host:chatgptStart", Value::Null);
        assert_eq!(started["value"]["pending"], true);
        let auth_url = Url::parse(host.opened_urls.last().unwrap()).unwrap();
        let params: HashMap<String, String> = auth_url.query_pairs().into_owned().collect();
        {
            let mut c = server.control.lock().unwrap();
            c.expected_code_challenge = params["code_challenge"].clone();
            c.expected_nonce = params["nonce"].clone();
        }
        let redirect_uri = Url::parse(&params["redirect_uri"]).unwrap();
        let port = redirect_uri.port().unwrap();
        let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        conn.write_all(
            format!(
                "GET /auth/callback?code=syn-code-1&state={}&client_id={client_id} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
                params["state"]
            )
            .as_bytes(),
        )
        .unwrap();
        let mut http_resp = String::new();
        conn.read_to_string(&mut http_resp).unwrap();
        assert!(http_resp.starts_with("HTTP/1.1 200 OK"));

        let mut latest = Value::Null;
        for _ in 0..80 {
            latest = host.call("host:chatgptStatus", Value::Null);
            if latest["value"]["pending"] == false && latest["value"]["connected"] == true {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(latest["value"]["connected"], true, "status={latest}");
        latest
    }

    #[test]
    fn chatgpt_oauth_loopback_pkce_jwks_rs256_es256_rotation_and_persistence() {
        let profile = TempProfile::new("cg-oauth-loopback");
        let server = MockChatGptServer::start();
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        let status = complete_loopback_login(&mut host, &server, "oaiapp_syn1");
        assert_eq!(status["value"]["phase"], "connected");
        assert_eq!(status["value"]["planEnabled"], true);
        assert_eq!(status["value"]["backgroundConsent"], false);
        assert_eq!(status["value"]["welcome"], true);

        // SecretStore v1 JSON contract matches sibling Rust crates; public status never leaks tokens.
        let stored: Value = serde_json::from_str(&host.secrets[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(stored["version"], 1);
        assert!(stored["hostId"].as_str().unwrap().starts_with("urn:uuid:"));
        let reg = &stored["registrations"][0];
        assert_eq!(reg["clientId"], "oaiapp_syn1");
        assert_eq!(reg["subject"], "sub-syn-1");
        assert_eq!(reg["issuer"], server.base_url);
        assert_eq!(reg["refreshToken"], "syn-refresh-1");
        assert!(!reg["accessToken"].as_str().unwrap().is_empty());
        assert!(!reg["idToken"].as_str().unwrap().is_empty());
        let status_raw = status.to_string();
        assert!(!status_raw.contains("syn-refresh-1"));
        assert!(!status_raw.contains(reg["accessToken"].as_str().unwrap()));

        // Re-login with PS256 + JWKS unknown kid rotation to rsa-2 via paste-back callback.
        let account_id = status["value"]["activeId"].as_str().unwrap().to_owned();
        {
            let mut c = server.control.lock().unwrap();
            c.include_rsa2 = true;
            c.id_alg = "RS256".to_owned();
            c.id_kid = "rsa-2".to_owned();
            c.access_alg = "PS256".to_owned();
            c.access_kid = "rsa-pss-1".to_owned();
        }
        let reauth = host.call(
            "host:chatgptStart",
            json!({ "accountId": account_id, "enablePlan": true }),
        );
        assert_eq!(reauth["value"]["pending"], true);
        let reauth_url = Url::parse(host.opened_urls.last().unwrap()).unwrap();
        let rp: HashMap<String, String> = reauth_url.query_pairs().into_owned().collect();
        assert_eq!(rp.get("prompt").map(String::as_str), Some("consent"));
        assert_eq!(rp.get("client_id").map(String::as_str), Some("oaiapp_syn1"));
        {
            let mut c = server.control.lock().unwrap();
            c.expected_code_challenge = rp["code_challenge"].clone();
            c.expected_nonce = rp["nonce"].clone();
        }
        let paste_cb = host.call(
            "host:chatgptCallback",
            json!(format!("{}?code=syn-code-2&state={}", rp["redirect_uri"], rp["state"])),
        );
        assert_eq!(paste_cb["value"]["connected"], true);
        assert!(server.control.lock().unwrap().jwks_hits >= 2, "unknown kid rsa-2 must refresh JWKS");

        let signed_out = host.call("host:chatgptSignOut", Value::Null);
        assert_eq!(signed_out["value"]["connected"], false);
        assert_eq!(signed_out["value"]["revocationConfirmed"], true);
        assert_eq!(server.control.lock().unwrap().revoked_tokens, vec!["syn-refresh-1"]);
    }

    #[test]
    fn chatgpt_oauth_rejects_tampered_discovery_tokens_and_cross_account_callbacks() {
        let profile = TempProfile::new("cg-oauth-reject");
        let server = MockChatGptServer::start();
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        // 1. Discovery with untrusted jwks_uri origin fails closed before opening browser.
        server.control.lock().unwrap().discovery_jwks_override =
            Some("https://evil.invalid/jwks.json".to_owned());
        let bad_disc = host.call("host:chatgptStart", Value::Null);
        assert!(bad_disc["error"].is_string());
        assert!(host.opened_urls.is_empty());
        server.control.lock().unwrap().discovery_jwks_override = None;
        runtime::clear_discovery_cache(&profile.0);

        // 2. Establish a valid baseline connection.
        let baseline = complete_loopback_login(&mut host, &server, "oaiapp_base");
        let acct_id = baseline["value"]["activeId"].as_str().unwrap().to_owned();
        let before_secret = host.secrets[runtime::CHATGPT_SECRET].clone();

        // 3. Tampered signature, nonce mismatch, wrong aud, wrong access scope, expired exp, missing id_token all fail closed.
        for mutate in [
            Box::new(|c: &mut MockControl| c.tamper_id_sig = true) as Box<dyn FnOnce(&mut MockControl)>,
            Box::new(|c: &mut MockControl| { c.id_overrides.insert("nonce".into(), json!("wrong-nonce")); }),
            Box::new(|c: &mut MockControl| { c.id_overrides.insert("aud".into(), json!("oaiapp_other")); }),
            Box::new(|c: &mut MockControl| { c.id_overrides.insert("aud".into(), json!(["oaiapp_base", "oaiapp_extra"])); }),
            Box::new(|c: &mut MockControl| { c.id_overrides.insert("exp".into(), json!(1)); }),
            Box::new(|c: &mut MockControl| { c.access_overrides.insert("scope".into(), json!("openid")); }),
            Box::new(|c: &mut MockControl| { c.access_overrides.insert("client_id".into(), json!("oaiapp_other")); }),
            Box::new(|c: &mut MockControl| c.omit_id_token = true),
            Box::new(|c: &mut MockControl| c.subject = "sub-different-account".to_owned()),
        ] {
            let started = host.call("host:chatgptStart", json!({ "accountId": acct_id }));
            assert_eq!(started["value"]["pending"], true);
            let auth_url = Url::parse(host.opened_urls.last().unwrap()).unwrap();
            let params: HashMap<String, String> = auth_url.query_pairs().into_owned().collect();
            {
                let mut c = server.control.lock().unwrap();
                c.tamper_id_sig = false;
                c.omit_id_token = false;
                c.subject = "sub-syn-1".to_owned();
                c.id_overrides.clear();
                c.access_overrides.clear();
                c.expected_code_challenge = params["code_challenge"].clone();
                c.expected_nonce = params["nonce"].clone();
                mutate(&mut c);
            }
            let cb_url = format!("{}?code=c1&state={}", params["redirect_uri"], params["state"]);
            let bad = host.call("host:chatgptCallback", json!(cb_url));
            assert!(bad["error"].is_string(), "expected error for invalid token case");
            // Replay of consumed callback fails closed.
            let replay = host.call("host:chatgptCallback", json!(cb_url));
            assert!(replay["error"].is_string());
            assert_eq!(host.secrets[runtime::CHATGPT_SECRET], before_secret);
        }

        // 4. Initial invalid_grant keeps issued client_id in memory for retry without saving registration.
        {
            let mut c = server.control.lock().unwrap();
            c.tamper_id_sig = false;
            c.omit_id_token = false;
            c.subject = "sub-syn-1".to_owned();
            c.id_overrides.clear();
            c.access_overrides.clear();
            c.token_error = Some((400, "invalid_grant".to_owned()));
        }
        let s_retry = host.call("host:chatgptStart", Value::Null);
        assert_eq!(s_retry["value"]["pending"], true);
        let retry_url = Url::parse(host.opened_urls.last().unwrap()).unwrap();
        let rp: HashMap<String, String> = retry_url.query_pairs().into_owned().collect();
        server.control.lock().unwrap().expected_code_challenge = rp["code_challenge"].clone();
        let err_grant = host.call(
            "host:chatgptCallback",
            json!(format!("{}?code=c2&state={}&client_id=oaiapp_issued_retry", rp["redirect_uri"], rp["state"])),
        );
        assert!(err_grant["error"].as_str().unwrap().contains("invalid_grant"));
        server.control.lock().unwrap().token_error = None;
        let next_start = host.call("host:chatgptStart", Value::Null);
        assert_eq!(next_start["value"]["pending"], true);
        let next_url = Url::parse(host.opened_urls.last().unwrap()).unwrap();
        let np: HashMap<String, String> = next_url.query_pairs().into_owned().collect();
        assert_eq!(np.get("client_id").map(String::as_str), Some("oaiapp_issued_retry"));
        let _ = host.call("host:chatgptCancel", Value::Null);
    }

    #[test]
    fn chatgpt_models_test_and_reply_suggestions_responses_sse() {
        let profile = TempProfile::new("cg-responses");
        let server = MockChatGptServer::start();
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        let status = complete_loopback_login(&mut host, &server, "oaiapp_resp");
        let acct_id = status["value"]["activeId"].as_str().unwrap().to_owned();

        // 1. aiListModels filters visibility=="list", deduplicates, and returns choices for renderer.
        let models = host.call("host:aiListModels", json!({ "authMode": "chatgpt" }));
        assert_eq!(models["value"]["ok"], true);
        assert_eq!(models["value"]["models"], json!(["gpt-5.4", "gpt-5-mini"]));
        assert_eq!(
            models["value"]["choices"],
            json!([
                { "id": "gpt-5.4", "name": "GPT-5.4" },
                { "id": "gpt-5-mini", "name": "GPT-5 Mini" }
            ])
        );

        // 2. Save authMode=chatgpt + chatgptModel, then run host:aiTest over chunked SSE.
        host.call(
            "host:aiSaveConfig",
            json!({ "authMode": "chatgpt", "chatgptModel": "gpt-5.4" }),
        );
        server.control.lock().unwrap().sse_split_chunks = true;
        let tested = host.call(
            "host:aiTest",
            json!({ "authMode": "chatgpt", "chatgptModel": "gpt-5.4", "accountId": acct_id }),
        );
        assert_eq!(tested["value"]["ok"], true);
        assert_eq!(tested["value"]["preview"], "Hello 你好 from ChatGPT!");
        {
            let req = server.control.lock().unwrap().responses_bodies.last().unwrap().clone();
            assert_eq!(req["model"], "gpt-5.4");
            assert_eq!(req["store"], false);
            assert_eq!(req["stream"], true);
            assert!(req.get("temperature").is_none(), "temperature must be omitted for ChatGPT Responses API");
            assert_eq!(req["input"][0]["role"], "developer");
        }

        // 3. Automatic replySuggestions enforces consent + per-registration backgroundConsent, then succeeds.
        let mut main_host = TestHost::new(&profile.0, Window::Main);
        main_host.secrets = host.secrets.clone();
        let blocked = main_host.call(
            "aiDraftWrite:replySuggestions",
            json!({
                "source": "compose-open",
                "email": { "subject": "Plan", "from": "a@example.invalid", "snippet": "Confirm?" }
            }),
        );
        assert_eq!(blocked["value"]["success"], false);
        assert_eq!(blocked["value"]["error"]["code"], "ai-consent-required");

        let consent = host.call("host:aiConsentStatus", Value::Null);
        host.call(
            "host:aiConsentGrant",
            json!({ "token": consent["value"]["token"], "background": true }),
        );
        main_host.secrets = host.secrets.clone();
        server.control.lock().unwrap().sse_frames = vec![
            json!({ "type": "response.output_text.delta", "delta": r#"{"suggestions":["Yes, confirmed","Need more details","Thanks"]}"# }),
            json!({ "type": "response.completed", "response": { "status": "completed" } }),
        ];
        let allowed = main_host.call(
            "aiDraftWrite:replySuggestions",
            json!({
                "source": "compose-open",
                "email": { "subject": "Plan", "from": "a@example.invalid", "snippet": "Confirm?" }
            }),
        );
        assert_eq!(allowed["value"]["success"], true);
        assert_eq!(
            allowed["value"]["data"]["suggestions"],
            json!(["Yes, confirmed", "Need more details", "Thanks"])
        );

        // 4. Truncated SSE fails without completed event.
        {
            let mut c = server.control.lock().unwrap();
            c.sse_frames = vec![json!({ "type": "response.output_text.delta", "delta": "partial" })];
            c.sse_omit_done_complete = true;
        }
        let trunc = host.call(
            "host:aiTest",
            json!({ "authMode": "chatgpt", "chatgptModel": "gpt-5.4", "accountId": acct_id }),
        );
        assert_eq!(trunc["value"]["ok"], false);
        assert!(trunc["value"]["message"].as_str().unwrap().contains("completed response"));

        // 5. subscription_sharing_usage_limit_exceeded drops secret text and pauses usage until explicit resume.
        {
            let mut c = server.control.lock().unwrap();
            c.sse_omit_done_complete = false;
            c.sse_frames = vec![json!({
                "type": "response.failed",
                "response": {
                    "error": {
                        "code": "subscription_sharing_usage_limit_exceeded",
                        "message": "SECRET-UPSTREAM-MAIL-ECHO"
                    }
                }
            })];
        }
        let limit = host.call(
            "host:aiTest",
            json!({ "authMode": "chatgpt", "chatgptModel": "gpt-5.4", "accountId": acct_id }),
        );
        assert_eq!(limit["value"]["ok"], false);
        assert!(!limit["value"]["message"].as_str().unwrap().contains("SECRET-UPSTREAM-MAIL-ECHO"));
        let paused_status = host.call("host:chatgptStatus", Value::Null);
        assert_eq!(paused_status["value"]["usagePaused"], true);

        let paused_models = host.call("host:aiListModels", json!({ "authMode": "chatgpt" }));
        assert_eq!(paused_models["value"]["ok"], false);
        assert!(paused_models["value"]["message"].as_str().unwrap().contains("paused"));

        let resumed = host.call("host:chatgptResumeUsage", Value::Null);
        assert_eq!(resumed["value"]["usagePaused"], false);
    }

    #[test]
    fn chatgpt_single_flight_refresh_rotation_and_terminal_cleanup() {
        let profile = TempProfile::new("cg-refresh");
        let server = MockChatGptServer::start();
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let mut setup_host = TestHost::new(&profile.0, Window::AiSetup);

        let status = complete_loopback_login(&mut setup_host, &server, "oaiapp_ref");
        let shared_secrets = Arc::new(std::sync::Mutex::new(setup_host.secrets.clone()));

        // Advance past 30s expiry window so concurrent callers trigger single-flight refresh.
        runtime::advance_test_clock(&profile.0, 3_575_000);
        let gate = Arc::new((std::sync::Mutex::new((false, false)), std::sync::Condvar::new()));
        {
            let mut c = server.control.lock().unwrap();
            c.clock_offset_ms = 3_575_000;
            c.token_gate = Some(Arc::clone(&gate));
        }

        let p1 = profile.0.clone();
        let s1 = Arc::clone(&shared_secrets);
        let t1 = thread::spawn(move || {
            let mut h = SharedSecretHost::new(&p1, Window::AiSetup, s1);
            h.call("host:aiListModels", json!({ "authMode": "chatgpt" }))
        });
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }
        let p2 = profile.0.clone();
        let s2 = Arc::clone(&shared_secrets);
        let t2 = thread::spawn(move || {
            let mut h = SharedSecretHost::new(&p2, Window::AiSetup, s2);
            h.call("host:aiListModels", json!({ "authMode": "chatgpt" }))
        });
        thread::sleep(std::time::Duration::from_millis(30));
        {
            let (lock, cv) = &*gate;
            lock.lock().unwrap().1 = true;
            cv.notify_all();
        }

        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert_eq!(r1["value"]["ok"], true, "r1={r1}");
        assert_eq!(r2["value"]["ok"], true, "r2={r2}");
        assert_eq!(server.control.lock().unwrap().refresh_count, 1, "concurrent refresh must be single-flight");
        let after_rot: Value = serde_json::from_str(&shared_secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(after_rot["registrations"][0]["refreshToken"], "rotated-1");

        // Sign-out racing with an in-flight refresh waits for rotated-2 and revokes rotated-2.
        runtime::advance_test_clock(&profile.0, 3_575_000);
        let race_gate = Arc::new((std::sync::Mutex::new((false, false)), std::sync::Condvar::new()));
        {
            let mut c = server.control.lock().unwrap();
            c.clock_offset_ms += 3_575_000;
            c.token_gate = Some(Arc::clone(&race_gate));
        }
        let p_race = profile.0.clone();
        let s_race = Arc::clone(&shared_secrets);
        let t_race = thread::spawn(move || {
            let mut h = SharedSecretHost::new(&p_race, Window::AiSetup, s_race);
            h.call("host:aiListModels", json!({ "authMode": "chatgpt" }))
        });
        {
            let (lock, cv) = &*race_gate;
            let mut g = lock.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }
        let p_out = profile.0.clone();
        let s_out = Arc::clone(&shared_secrets);
        let t_out = thread::spawn(move || {
            let mut h = SharedSecretHost::new(&p_out, Window::AiSetup, s_out);
            h.call("host:chatgptSignOut", Value::Null)
        });
        thread::sleep(std::time::Duration::from_millis(30));
        {
            let (lock, cv) = &*race_gate;
            lock.lock().unwrap().1 = true;
            cv.notify_all();
        }
        let r_race = t_race.join().unwrap();
        let r_out = t_out.join().unwrap();
        assert_eq!(r_race["value"]["ok"], false);
        assert_eq!(r_out["value"]["connected"], false);
        assert_eq!(r_out["value"]["revocationConfirmed"], true);
        assert_eq!(server.control.lock().unwrap().revoked_tokens, vec!["rotated-2"]);

        // Reconnect and test temporary vs terminal refresh failures.
        let mut h = SharedSecretHost::new(&profile.0, Window::AiSetup, Arc::clone(&shared_secrets));
        server.control.lock().unwrap().token_gate = None;
        let acct_id = status["value"]["activeId"].as_str().unwrap().to_owned();
        let started = h.call("host:chatgptStart", json!({ "accountId": acct_id }));
        assert_eq!(started["value"]["pending"], true);
        let auth_url = Url::parse(h.opened_urls.lock().unwrap().last().unwrap()).unwrap();
        let params: HashMap<String, String> = auth_url.query_pairs().into_owned().collect();
        {
            let mut c = server.control.lock().unwrap();
            c.expected_code_challenge = params["code_challenge"].clone();
            c.expected_nonce = params["nonce"].clone();
        }
        let reconn = h.call(
            "host:chatgptCallback",
            json!(format!("{}?code=syn-reconn&state={}", params["redirect_uri"], params["state"])),
        );
        assert_eq!(reconn["value"]["connected"], true);

        // Temporary refresh failure preserves stored tokens and connected state.
        runtime::advance_test_clock(&profile.0, 3_575_000);
        {
            let mut c = server.control.lock().unwrap();
            c.clock_offset_ms += 3_575_000;
            c.token_error = Some((503, "temporarily_unavailable".to_owned()));
        }
        let temp_fail = h.call("host:aiListModels", json!({ "authMode": "chatgpt" }));
        assert_eq!(temp_fail["value"]["ok"], false);
        let after_temp: Value = serde_json::from_str(&shared_secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(after_temp["registrations"][0]["refreshToken"], "syn-refresh-1");
        assert_eq!(after_temp["registrations"][0]["connected"], true);

        // Terminal refresh failure wipes tokens while preserving registration mapping.
        server.control.lock().unwrap().token_error = Some((400, "refresh_token_reused".to_owned()));
        let term_fail = h.call("host:aiListModels", json!({ "authMode": "chatgpt" }));
        assert_eq!(term_fail["value"]["ok"], false);
        let after_term: Value = serde_json::from_str(&shared_secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(after_term["registrations"][0]["id"], status["value"]["activeId"]);
        assert_eq!(after_term["registrations"][0]["clientId"], "oaiapp_ref");
        assert_eq!(after_term["registrations"][0]["connected"], false);
        assert!(after_term["registrations"][0].get("accessToken").is_none());
        assert!(after_term["registrations"][0].get("refreshToken").is_none());
    }

    #[test]
    fn save_config_secret_write_failure_preserves_previous_ai_json_and_consent() {
        let profile = TempProfile::new("save-order-keychain-fail");
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        let initial_url = "https://old.example.invalid/v1";
        let initial_saved = host.call(
            "host:aiSaveConfig",
            json!({
                "baseUrl": initial_url,
                "model": "old-model",
                "apiKey": "sk-old-secret-1111"
            }),
        );
        assert_eq!(initial_saved["value"]["baseUrl"], initial_url);
        assert_eq!(initial_saved["value"]["keyHint"], "••••1111");

        // Grant background consent on the initial configuration.
        let consent_before = host.call("host:aiConsentStatus", Value::Null);
        let token = consent_before["value"]["token"].as_str().unwrap().to_owned();
        let granted = host.call(
            "host:aiConsentGrant",
            json!({ "token": token, "background": true }),
        );
        assert_eq!(granted["value"]["background"], true);

        // Simulate OS keychain failure on the second write_secret while changing baseUrl + apiKey.
        host.fail_write_secret = true;
        let failed = host.call(
            "host:aiSaveConfig",
            json!({
                "baseUrl": "https://new.example.invalid/v1",
                "model": "new-model",
                "apiKey": "sk-new-secret-2222"
            }),
        );
        assert!(
            failed["error"].is_string(),
            "expected keychain error, got {failed}"
        );

        // ai.json must still point to the previous baseUrl/model so the old API key is never paired with the new endpoint.
        let disk_ai: Value =
            serde_json::from_str(&fs::read_to_string(profile.0.join("ai.json")).unwrap()).unwrap();
        assert_eq!(disk_ai["baseUrl"], initial_url);
        assert_eq!(disk_ai["model"], "old-model");
        assert!(host.secrets[runtime::API_KEY_SECRET].contains("sk-old-secret-1111"));

        let reloaded = host.call("host:aiGetConfig", Value::Null);
        assert_eq!(reloaded["value"]["baseUrl"], initial_url);
        assert_eq!(reloaded["value"]["model"], "old-model");
        assert_eq!(reloaded["value"]["keyHint"], "••••1111");

        // Once keychain recovers, saving the new endpoint updates ai.json, updates keychain, and revokes prior consent.
        host.fail_write_secret = false;
        let recovered = host.call(
            "host:aiSaveConfig",
            json!({
                "baseUrl": "https://new.example.invalid/v1",
                "model": "new-model",
                "apiKey": "sk-new-secret-2222"
            }),
        );
        assert_eq!(recovered["value"]["baseUrl"], "https://new.example.invalid/v1");
        assert_eq!(recovered["value"]["keyHint"], "••••2222");
        assert!(host.secrets[runtime::API_KEY_SECRET].contains("sk-new-secret-2222"));

        let consent_after = host.call("host:aiConsentStatus", Value::Null);
        assert_eq!(consent_after["value"]["background"], false);
    }

    #[cfg(unix)]
    #[test]
    fn save_config_disk_write_failure_rolls_back_keychain_secret() {
        use std::os::unix::fs::symlink;

        let profile = TempProfile::new("save-order-disk-fail");
        let mut host = TestHost::new(&profile.0, Window::AiSetup);

        let initial_url = "https://old.example.invalid/v1";
        let initial_saved = host.call(
            "host:aiSaveConfig",
            json!({
                "baseUrl": initial_url,
                "model": "old-model",
                "apiKey": "sk-old-secret-1111"
            }),
        );
        assert_eq!(initial_saved["value"]["baseUrl"], initial_url);

        // Replace ai.json with a symlink so write_json_atomic rejects the disk write.
        let ai_path = profile.0.join("ai.json");
        let target_path = profile.0.join("ai-target.json");
        fs::rename(&ai_path, &target_path).unwrap();
        symlink(&target_path, &ai_path).unwrap();

        let failed = host.call(
            "host:aiSaveConfig",
            json!({
                "baseUrl": "https://new.example.invalid/v1",
                "model": "new-model",
                "apiKey": "sk-new-secret-2222"
            }),
        );
        assert!(
            failed["error"].is_string(),
            "expected disk write failure, got {failed}"
        );
        assert!(
            host.secrets[runtime::API_KEY_SECRET].contains("sk-old-secret-1111"),
            "keychain secret must roll back when ai.json write fails"
        );
    }

    #[test]
    fn legacy_migration_cache_skips_reread_per_profile_and_preserves_first_write() {
        // 1. Fresh profile without ai.json must not cache NotFound before first write.
        let fresh = TempProfile::new("legacy-cache-fresh");
        let mut fresh_host = TestHost::new(&fresh.0, Window::AiSetup);
        let status = fresh_host.call("host:chatgptStatus", Value::Null);
        assert_eq!(status["value"]["connected"], false);

        let fresh_ai_path = fresh.0.join("ai.json");
        runtime::write_json_atomic(
            &fresh_ai_path,
            &json!({
                "baseUrl": "https://api.example.invalid/v1",
                "model": "legacy-model",
                "apiKey": "sk-late-legacy-9999",
                "authMode": "api_key"
            }),
        )
        .unwrap();
        assert!(
            migrate_legacy_plaintext_api_key(&mut fresh_host, &fresh.0).unwrap(),
            "first legacy ai.json written after empty-profile calls must still migrate"
        );
        assert!(fresh_host.secrets[runtime::API_KEY_SECRET].contains("sk-late-legacy-9999"));

        // Overwrite ai.json with malformed JSON to prove cached per-profile calls skip disk parse.
        fs::write(&fresh_ai_path, "{not-valid-json").unwrap();
        assert!(
            !migrate_legacy_plaintext_api_key(&mut fresh_host, &fresh.0).unwrap(),
            "post-migration calls must hit per-profile cache without re-reading ai.json"
        );

        // 2. Clean ai.json (no apiKey) also populates the per-profile cache after first inspection.
        let clean = TempProfile::new("legacy-cache-clean");
        let clean_ai_path = clean.0.join("ai.json");
        runtime::write_json_atomic(
            &clean_ai_path,
            &json!({
                "baseUrl": "https://api.example.invalid/v1",
                "model": "clean-model",
                "authMode": "api_key"
            }),
        )
        .unwrap();
        let mut clean_host = TestHost::new(&clean.0, Window::AiSetup);
        assert!(!migrate_legacy_plaintext_api_key(&mut clean_host, &clean.0).unwrap());

        fs::write(&clean_ai_path, "{not-valid-json").unwrap();
        assert!(
            !migrate_legacy_plaintext_api_key(&mut clean_host, &clean.0).unwrap(),
            "clean ai.json must be cached per canonical profile dir after first check"
        );

        // 3. A distinct profile dir is unaffected by cached profiles.
        let other = TempProfile::new("legacy-cache-other");
        let other_ai_path = other.0.join("ai.json");
        runtime::write_json_atomic(
            &other_ai_path,
            &json!({
                "baseUrl": "https://api.example.invalid/v1",
                "model": "other-model",
                "apiKey": "sk-other-profile-4321"
            }),
        )
        .unwrap();
        let mut other_host = TestHost::new(&other.0, Window::AiSetup);
        assert!(migrate_legacy_plaintext_api_key(&mut other_host, &other.0).unwrap());
        assert!(other_host.secrets[runtime::API_KEY_SECRET].contains("sk-other-profile-4321"));
    }
}
