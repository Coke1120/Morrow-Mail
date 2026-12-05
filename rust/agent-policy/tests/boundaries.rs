#![forbid(unsafe_code)]

use morrow_agent_policy::{config, consent, provider};
use serde_json::{json, Value};

#[test]
fn cancelled_admission_never_reloads_saved_state() {
    let config = config::load(&json!({ "apiKey": "synthetic-key" }), &Value::Null);
    let resolve = || consent::target(config.host_record(), &Value::Null, None);
    let state = consent::Snapshot::capture(
        resolve().unwrap(),
        consent::SavedConsent {
            nonce: "synthetic",
            epoch: 0,
            record: &Value::Null,
            versions: consent::ScopeVersions::default(),
            blocked: false,
        },
        |_| panic!("no legacy record"),
    )
    .unwrap();
    let error = consent::acquire(
        &state,
        consent::Request {
            scope: Some("core"),
            stamp: Some(state.stamp()),
            automatic: false,
        },
        resolve,
        true,
        || panic!("aborted work cannot read the saved target"),
    )
    .err()
    .unwrap();
    assert_eq!(error.code, Some("ai-consent-required"));
    assert!(error.message.contains("cancelled"));
}

#[test]
fn provider_diagnostics_drop_untrusted_message_values() {
    let payload = json!({
        "code": "subscription_sharing_usage_limit_exceeded",
        "error": { "code": "unsafe code", "message": "private fixture text", "param": "model" }
    });
    let error = provider::provider_error(Some(&payload), Some(429), Some("unsafe request id"));
    assert!(!error.pause_usage());
    assert!(error.message.contains("rate limited"));
    assert!(!serde_json::to_string(&error)
        .unwrap()
        .contains("private fixture text"));
    assert_eq!(error.param, "model");
}

#[test]
fn equivalent_json_numbers_do_not_change_the_target_fingerprint() {
    let first = json!({ "baseUrl": "https://policy.example.invalid/v1", "model": 1 });
    let second =
        serde_json::from_str(r#"{"baseUrl":"https://policy.example.invalid/v1","model":1.0}"#)
            .unwrap();
    let first = consent::target(&first, &Value::Null, None).unwrap();
    let second = consent::target(&second, &Value::Null, None).unwrap();
    assert_eq!(first.fingerprint(), second.fingerprint());
}
