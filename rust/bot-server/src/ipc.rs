use crate::manage;
use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    spoke::SpokeHost,
    Window,
};
use serde_json::Value;
use std::path::PathBuf;

/// Handles IPC channels owned by this domain spoke.
/// Returns `None` when the channel belongs elsewhere or is not yet migrated.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if host.window() != Window::Main {
        return None;
    }

    let profile_dir = match require_profile_dir(host) {
        Ok(dir) => dir,
        Err(msg) => {
            return is_bot_channel(channel)
                .then(|| wrap_live_result(Err(error_envelope("bot", &msg))));
        }
    };

    let result = match channel {
        "bot:setupText" => manage::setup_text(&profile_dir, payload),
        "bot:setEnabled" => manage::set_enabled(&profile_dir, payload),
        "bot:setServeHost" => manage::set_serve_host(&profile_dir, payload),
        "bot:mintGrant" => manage::mint_grant(&profile_dir, payload),
        "bot:configureProactive" => manage::configure_proactive(host, &profile_dir, payload),
        "bot:rotateGrant" => manage::rotate_grant(&profile_dir, payload),
        "bot:revokeGrant" => manage::revoke_or_delete_grant(host, &profile_dir, payload, false),
        "bot:deleteGrant" => manage::revoke_or_delete_grant(host, &profile_dir, payload, true),
        "bot:probeServe" => Ok(manage::probe_serve(&profile_dir)),
        "bot:draftComposeSeed" => manage::draft_compose_seed(&profile_dir, payload),
        "bot:dismissDraftProposal" => manage::dismiss_draft_proposal(&profile_dir, payload),
        _ => return None,
    };

    Some(match result {
        Ok(data) => wrap_live_result(Ok(data)),
        Err(message) => wrap_live_result(Err(error_envelope("bot", &message))),
    })
}

fn is_bot_channel(channel: &str) -> bool {
    matches!(
        channel,
        "bot:setupText"
            | "bot:setEnabled"
            | "bot:setServeHost"
            | "bot:mintGrant"
            | "bot:configureProactive"
            | "bot:rotateGrant"
            | "bot:revokeGrant"
            | "bot:deleteGrant"
            | "bot:probeServe"
            | "bot:draftComposeSeed"
            | "bot:dismissDraftProposal"
    )
}

fn require_profile_dir(host: &dyn SpokeHost) -> Result<PathBuf, String> {
    host.profile_dir()
        .map(PathBuf::from)
        .ok_or_else(|| "Profile directory is unavailable.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;
    use std::{
        collections::HashMap,
        fs,
        path::Path,
        sync::atomic::{AtomicU64, Ordering},
    };

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempProfile(PathBuf);

    impl TempProfile {
        fn new(label: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-bot-ipc-test-{}-{}-{}",
                std::process::id(),
                n,
                label
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let mail_db = Connection::open(dir.join("mail.sqlite")).unwrap();
            mail_db
                .execute_batch(
                    "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT);
                     INSERT INTO accounts VALUES ('acct-1', 'user@example.invalid', 'Primary');",
                )
                .unwrap();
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
    }

    impl TestHost {
        fn new(profile: &Path, window: Window) -> Self {
            Self {
                profile: profile.to_path_buf(),
                window,
                secrets: HashMap::new(),
            }
        }

        fn call(&mut self, channel: &str, payload: Value) -> Value {
            dispatch(self, channel, &payload).expect("bot channel should dispatch")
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

    #[test]
    fn grant_mint_enable_rotate_revoke_and_delete_lifecycle() {
        let profile = TempProfile::new("grants");
        let mut host = TestHost::new(&profile.0, Window::Main);

        // Enabling bridge before any live grant fails cleanly.
        let early_enable = host.call("bot:setEnabled", json!({ "enabled": true }));
        assert_eq!(early_enable["value"]["success"], false);

        let minted = host.call(
            "bot:mintGrant",
            json!({
                "label": "Test Bot",
                "platform": "grok_bot",
                "accountIds": ["acct-1"],
            }),
        );
        assert_eq!(minted["value"]["success"], true);
        let secret1 = minted["value"]["data"]["secret"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(secret1.starts_with("mmb_v1_"));
        let client_id = minted["value"]["data"]["grant"]["clientId"]
            .as_str()
            .unwrap()
            .to_owned();

        // Raw secret must never be persisted on disk in bot-access.json.
        let disk = fs::read_to_string(profile.0.join("bot-access.json")).unwrap();
        assert!(!disk.contains(&secret1));

        let enabled = host.call("bot:setEnabled", json!({ "enabled": true }));
        assert_eq!(enabled["value"]["success"], true);
        assert_eq!(enabled["value"]["data"]["enabled"], true);

        let rotated = host.call("bot:rotateGrant", json!({ "clientId": client_id }));
        assert_eq!(rotated["value"]["success"], true);
        let secret2 = rotated["value"]["data"]["secret"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(secret1, secret2);
        assert_eq!(rotated["value"]["data"]["grant"]["revision"], 2);

        let revoked = host.call("bot:revokeGrant", json!({ "clientId": client_id }));
        assert_eq!(revoked["value"]["success"], true);
        assert_eq!(revoked["value"]["data"]["grants"][0]["live"], false);

        let rotate_revoked = host.call("bot:rotateGrant", json!({ "clientId": client_id }));
        assert_eq!(rotate_revoked["value"]["success"], false);

        let deleted = host.call("bot:deleteGrant", json!({ "clientId": client_id }));
        assert_eq!(deleted["value"]["success"], true);
        assert!(deleted["value"]["data"]["grants"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn set_serve_host_rejects_non_loopback_ip_and_probes_cleanly() {
        let profile = TempProfile::new("serve");
        let mut host = TestHost::new(&profile.0, Window::Main);

        for bad in [
            "0.0.0.0:8443",
            "192.168.1.10",
            "*.tailnet.ts.net",
            "bad..host",
        ] {
            let res = host.call("bot:setServeHost", json!({ "serveHost": bad }));
            assert_eq!(res["value"]["success"], false, "expected reject for {bad}");
        }

        let no_host = host.call("bot:probeServe", Value::Null);
        assert_eq!(no_host["value"]["data"]["reason"], "no_host");

        let saved = host.call(
            "bot:setServeHost",
            json!({ "serveHost": "MBA.Tailnet.ts.net:8443" }),
        );
        assert_eq!(saved["value"]["success"], true);
        assert_eq!(
            saved["value"]["data"]["serveHost"],
            "mba.tailnet.ts.net:8443"
        );

        let probed = host.call("bot:probeServe", Value::Null);
        assert_eq!(probed["value"]["success"], true);
        assert_eq!(
            probed["value"]["data"]["endpoint"],
            "https://mba.tailnet.ts.net:8443/api/bot/v1/call"
        );
    }

    #[test]
    fn configure_proactive_and_setup_text_isolate_secrets() {
        let profile = TempProfile::new("proactive");
        let mut host = TestHost::new(&profile.0, Window::Main);

        let minted = host.call(
            "bot:mintGrant",
            json!({
                "label": "Hermes",
                "platform": "hermes_agent",
                "accountIds": ["acct-1"],
            }),
        );
        let client_id = minted["value"]["data"]["grant"]["clientId"]
            .as_str()
            .unwrap()
            .to_owned();

        // Blocking INSECURE_NO_AUTH and missing confirmation.
        let unconfirmed = host.call(
            "bot:configureProactive",
            json!({
                "clientId": client_id,
                "platform": "hermes_agent",
                "enabled": true,
                "backgroundConfirmed": false,
                "accountIds": ["acct-1"],
                "folder": "inbox",
                "schedule": { "kind": "interval", "everyMinutes": 15 },
                "webhookUrl": "https://bot.tail123.ts.net/hook",
                "webhookMode": "hermes_hmac_v2",
                "secret": "signing-secret-xyz"
            }),
        );
        assert_eq!(unconfirmed["value"]["success"], false);

        let configured = host.call(
            "bot:configureProactive",
            json!({
                "clientId": client_id,
                "platform": "hermes_agent",
                "enabled": true,
                "backgroundConfirmed": true,
                "accountIds": ["acct-1"],
                "folder": "inbox",
                "schedule": { "kind": "cron", "cron": "*/15 * * * *" },
                "webhookUrl": "https://bot.tail123.ts.net/hook",
                "webhookMode": "hermes_hmac_v2",
                "secret": "signing-secret-xyz"
            }),
        );
        assert_eq!(configured["value"]["success"], true);
        assert_eq!(
            configured["value"]["data"]["grants"][0]["proactive"]["hasSecret"],
            true
        );
        assert_eq!(host.secrets.len(), 1);
        assert!(!fs::read_to_string(profile.0.join("bot-access.json"))
            .unwrap()
            .contains("signing-secret-xyz"));

        let setup = host.call(
            "bot:setupText",
            json!({ "clientId": client_id, "target": "local" }),
        );
        assert_eq!(setup["value"]["success"], true);
        assert!(setup["value"]["data"]["prompt"]
            .as_str()
            .unwrap()
            .contains("Hermes Agent"));

        // Deleting grant also purges the proactive secret from SecretStore.
        host.call("bot:deleteGrant", json!({ "clientId": client_id }));
        assert!(host.secrets.is_empty());
    }

    #[test]
    fn draft_compose_seed_and_dismiss_proposal() {
        let profile = TempProfile::new("drafts");
        let mut host = TestHost::new(&profile.0, Window::Main);

        let proposals = json!({
            "version": 1,
            "proposals": [{
                "id": "dprop-1234567890abcdef",
                "accountId": "acct-1",
                "clientId": "c1",
                "status": "pending",
                "subject": "Draft Subject",
                "to": ["alice@example.invalid"],
                "cc": [],
                "bcc": [],
                "bodyText": "Proposed body text",
                "createdAt": "2026-12-06T00:00:00Z",
                "expiresAt": "2099-01-01T00:00:00Z",
                "revision": 1,
                "contentHash": "abc123"
            }]
        });
        fs::write(
            profile.0.join("bot-draft-proposals.json"),
            proposals.to_string(),
        )
        .unwrap();

        let seeded = host.call(
            "bot:draftComposeSeed",
            json!({ "proposalId": "dprop-1234567890abcdef" }),
        );
        assert_eq!(seeded["value"]["success"], true);
        assert_eq!(seeded["value"]["data"]["sends"], false);
        assert_eq!(seeded["value"]["data"]["subject"], "Draft Subject");

        let dismissed = host.call(
            "bot:dismissDraftProposal",
            json!({ "proposalId": "dprop-1234567890abcdef" }),
        );
        assert_eq!(dismissed["value"]["success"], true);
        assert_eq!(
            dismissed["value"]["data"]["drafts"][0]["status"],
            "dismissed"
        );

        let reopened = host.call(
            "bot:draftComposeSeed",
            json!({ "proposalId": "dprop-1234567890abcdef" }),
        );
        assert_eq!(reopened["value"]["success"], false);
    }

    #[test]
    fn audit_filters_tokens_and_rejects_wrong_window_or_unknown_channel() {
        let profile = TempProfile::new("audit");
        fs::write(
            profile.0.join("bot-audit.log"),
            concat!(
                "{\"at\":\"2099-01-01T00:00:00Z\",\"operation\":\"mail.send\",\"code\":\"OK\",\"auditId\":\"a1\"}\n",
                "{\"at\":\"2099-01-01T00:00:01Z\",\"operation\":\"bad mmb_v1_leak\",\"auditId\":\"a2\"}\n",
                "{corrupt json\n"
            ),
        )
        .unwrap();

        let snap = manage::snapshot(&profile.0);
        let audit = snap["audit"].as_array().unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0]["auditId"], "a1");

        let mut reader = TestHost::new(&profile.0, Window::Reader);
        assert!(dispatch(&mut reader, "bot:setEnabled", &json!({ "enabled": false })).is_none());

        let mut main_host = TestHost::new(&profile.0, Window::Main);
        assert!(dispatch(&mut main_host, "bot:unknownChannel", &Value::Null).is_none());
    }
}
