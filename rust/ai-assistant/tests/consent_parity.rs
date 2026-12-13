#![forbid(unsafe_code)]

use morrow_agent_policy::ipc::dispatch;
use morrow_ai_assistant::{load_ai_config, verify_automatic_consent};
use morrow_ipc_dispatcher::{spoke::SpokeHost, Window};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tempfile::TempDir;

struct TestHost {
    profile: PathBuf,
    window: Window,
    secrets: HashMap<String, String>,
}

impl TestHost {
    fn new(profile: &Path, window: Window) -> Self {
        Self {
            profile: profile.to_path_buf(),
            window,
            secrets: HashMap::new(),
        }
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
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for &(k, v) in pairs {
            saved.push((k, std::env::var_os(k)));
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.drain(..).rev() {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn grant_via_agent_policy(host: &mut TestHost) {
    let prev_window = host.window;
    host.window = Window::AiSetup;
    let status = dispatch(host, "host:aiConsentStatus", &Value::Null)
        .expect("aiConsentStatus handled");
    let token = status["value"]["token"]
        .as_str()
        .expect("consent token present")
        .to_owned();
    let granted = dispatch(
        host,
        "host:aiConsentGrant",
        &json!({ "token": token, "background": true }),
    )
    .expect("aiConsentGrant handled");
    assert_eq!(
        granted["value"]["background"], true,
        "grantConsent failed: {granted}"
    );
    host.window = prev_window;
}

#[test]
fn agent_policy_grant_and_ai_assistant_config_precedence_match() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Saved Settings (ai.json + JSON ai:api_key) must win over MORROW_AI_* and XAI_API_KEY env vars.
    {
        let _env = EnvGuard::set(&[
            ("MORROW_AI_BASE_URL", Some("https://env-override.invalid/v1")),
            ("MORROW_AI_MODEL", Some("env-model")),
            ("MORROW_AI_API_KEY", Some("sk-env-override")),
            ("XAI_API_KEY", Some("sk-xai-override")),
        ]);
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "baseUrl": "https://saved.example.com/v1/",
                "model": "saved-model",
                "authMode": "api_key"
            })
            .to_string(),
        )
        .unwrap();
        let mut host = TestHost::new(dir.path(), Window::Main);
        host.write_secret("ai:api_key", &json!({ "apiKey": "sk-saved-secret" }).to_string())
            .unwrap();

        grant_via_agent_policy(&mut host);

        let get_cfg = {
            host.window = Window::AiSetup;
            dispatch(&mut host, "host:aiGetConfig", &Value::Null).unwrap()
        };
        assert_eq!(get_cfg["value"]["baseUrl"], "https://saved.example.com/v1/");
        assert_eq!(get_cfg["value"]["model"], "saved-model");

        host.window = Window::Main;
        let cfg = load_ai_config(&host, dir.path());
        assert_eq!(cfg.base_url, "https://saved.example.com/v1/");
        assert_eq!(cfg.model, "saved-model");
        assert_eq!(cfg.api_key, "sk-saved-secret");
        assert_eq!(cfg.auth_mode, "api_key");
        verify_automatic_consent(&host, dir.path(), &cfg).unwrap();
    }

    // 2. Plain-string ai:api_key secret must be read by both crates and beat XAI_API_KEY.
    {
        let _env = EnvGuard::set(&[
            ("MORROW_AI_BASE_URL", None),
            ("MORROW_AI_MODEL", None),
            ("MORROW_AI_API_KEY", None),
            ("XAI_API_KEY", Some("sk-xai-fallback")),
        ]);
        let dir = TempDir::new().unwrap();
        let mut host = TestHost::new(dir.path(), Window::Main);
        host.write_secret("ai:api_key", "sk-plain-keychain").unwrap();

        grant_via_agent_policy(&mut host);

        let cfg = load_ai_config(&host, dir.path());
        assert_eq!(cfg.api_key, "sk-plain-keychain");
        verify_automatic_consent(&host, dir.path(), &cfg).unwrap();
    }

    // 3. Env fallback (MORROW_AI_BASE_URL, MORROW_AI_MODEL, XAI_API_KEY) applies identically when absent.
    {
        let _env = EnvGuard::set(&[
            ("MORROW_AI_BASE_URL", Some("https://env.example.com/v1")),
            ("MORROW_AI_MODEL", Some("env-only-model")),
            ("MORROW_AI_API_KEY", None),
            ("XAI_API_KEY", Some("  sk-xai-only  ")),
        ]);
        let dir = TempDir::new().unwrap();
        let mut host = TestHost::new(dir.path(), Window::Main);

        grant_via_agent_policy(&mut host);

        let cfg = load_ai_config(&host, dir.path());
        assert_eq!(cfg.base_url, "https://env.example.com/v1");
        assert_eq!(cfg.model, "env-only-model");
        assert_eq!(cfg.api_key, "sk-xai-only");
        verify_automatic_consent(&host, dir.path(), &cfg).unwrap();
    }

    // 3b. MORROW_AI_API_KEY overrides XAI_API_KEY fallback and trims BOM/whitespace consistently.
    {
        let _env = EnvGuard::set(&[
            ("MORROW_AI_BASE_URL", None),
            ("MORROW_AI_MODEL", None),
            ("MORROW_AI_API_KEY", Some("\u{feff} sk-morrow-env \u{feff}")),
            ("XAI_API_KEY", Some("sk-xai-secondary")),
        ]);
        let dir = TempDir::new().unwrap();
        let mut host = TestHost::new(dir.path(), Window::Main);

        grant_via_agent_policy(&mut host);

        let cfg = load_ai_config(&host, dir.path());
        assert_eq!(cfg.api_key, "sk-morrow-env");
        verify_automatic_consent(&host, dir.path(), &cfg).unwrap();
    }

    // 4. Explicit file_cfg authMode ("api_key") must override legacy ai-config authMode ("chatgpt").
    {
        let _env = EnvGuard::set(&[
            ("MORROW_AI_BASE_URL", None),
            ("MORROW_AI_MODEL", None),
            ("MORROW_AI_API_KEY", None),
            ("XAI_API_KEY", None),
        ]);
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "baseUrl": "https://saved.example.com/v1",
                "model": "saved-model",
                "authMode": "api_key"
            })
            .to_string(),
        )
        .unwrap();
        let mut host = TestHost::new(dir.path(), Window::Main);
        host.write_secret(
            "ai-config",
            &json!({ "authMode": "chatgpt", "chatgptModel": "gpt-5" }).to_string(),
        )
        .unwrap();
        host.write_secret("ai:api_key", &json!({ "apiKey": "sk-api-mode" }).to_string())
            .unwrap();

        grant_via_agent_policy(&mut host);

        let cfg = load_ai_config(&host, dir.path());
        assert_eq!(cfg.auth_mode, "api_key");
        assert_eq!(cfg.model, "saved-model");
        assert_eq!(cfg.api_key, "sk-api-mode");
        verify_automatic_consent(&host, dir.path(), &cfg).unwrap();
    }

    // 5. ChatGPT OAuth mode ignores API env vars and consents/verifies consistently across both crates.
    {
        let _env = EnvGuard::set(&[
            ("MORROW_AI_BASE_URL", Some("https://env.invalid/v1")),
            ("MORROW_AI_MODEL", Some("env-model")),
            ("MORROW_AI_API_KEY", Some("sk-env-noise")),
            ("XAI_API_KEY", Some("sk-xai-noise")),
        ]);
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5"
            })
            .to_string(),
        )
        .unwrap();
        let mut host = TestHost::new(dir.path(), Window::Main);
        host.write_secret(
            "ai:chatgpt_credentials",
            &json!({
                "version": 1,
                "hostId": "urn:uuid:host-parity",
                "activeId": "reg-1",
                "registrations": [{
                    "id": "reg-1",
                    "connected": true,
                    "accessToken": "chatgpt-oauth-token",
                    "scopes": ["openid", "profile", "email", "offline_access", "resource.invoke", "chatgpt.tokens.use.direct"],
                    "expiresAt": 4102444800000_i64,
                    "planEnabled": true,
                    "backgroundConsent": true
                }]
            })
            .to_string(),
        )
        .unwrap();

        grant_via_agent_policy(&mut host);

        let cfg = load_ai_config(&host, dir.path());
        assert_eq!(cfg.auth_mode, "chatgpt");
        assert_eq!(cfg.chatgpt_model, "gpt-5");
        verify_automatic_consent(&host, dir.path(), &cfg).unwrap();
    }
}
