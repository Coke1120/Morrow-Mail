// This example is a fixture for the Node parity check. It accepts no input.
use morrow_secrets_store::{
    access_decision, classify_read, refresh_failure, AccessDecision, Backend, MemoryStore,
    ReadOutcome, SecretKey, VaultRecord, MEMORY_SERVICE, SERVICE,
};
use serde_json::json;

fn main() {
    let key = || SecretKey::new("fixture:calendar".into()).unwrap();
    let blob = r#"{"refreshToken":"synthetic-vault-value","futureField":[null]}"#;
    let mut memory = MemoryStore::default();
    let missing = memory.get(&key()).is_none();
    memory.set(key(), VaultRecord::from_storage(String::new()));
    let empty = memory
        .get(&key())
        .is_some_and(|record| record.as_storage().is_empty());
    memory.set(key(), VaultRecord::from_storage(blob.into()));
    let record = memory.get(&key()).unwrap();
    let round_trip = record.as_storage() == blob;
    let redacted = format!("{record:?}") == "VaultRecord([redacted])";
    memory.delete(&key());

    let reads = [Backend::Keychain, Backend::Dpapi].map(|backend| {
        [
            ReadOutcome::Exit(Some(0)),
            ReadOutcome::Exit(Some(44)),
            ReadOutcome::Exit(Some(2)),
            ReadOutcome::Exit(None),
            ReadOutcome::Unavailable,
            ReadOutcome::Timeout,
            ReadOutcome::OutputLimit,
            ReadOutcome::Cancelled,
        ]
        .map(|outcome| match classify_read(backend, outcome) {
            Ok(true) => "present",
            Ok(false) => "missing",
            Err(code) => code,
        })
    });

    let access = [
        (Some(160_001), true, true, false, false),
        (Some(160_000), true, true, false, false),
        (Some(99_999), true, true, false, false),
        (None, true, true, false, false),
        (Some(160_001), false, true, false, false),
        (Some(160_001), true, true, true, false),
        (Some(160_001), true, true, false, true),
        (Some(160_001), true, false, false, false),
    ]
    .map(|(expiry, has_access, has_refresh, force, repair)| {
        match access_decision(100_000, expiry, has_access, has_refresh, force, repair) {
            AccessDecision::Cached => "cached",
            AccessDecision::Refresh => "refresh",
            AccessDecision::MissingRefreshToken => "missing-refresh-token",
        }
    });

    let failures = [
        (None, None),
        (Some(429), Some("invalid_grant")),
        (Some(502), Some("invalid_grant")),
        (Some(400), Some("invalid_grant")),
        (Some(401), Some("invalid_client")),
        (Some(200), Some("invalid_grant")),
        (Some(400), Some("synthetic-vault-value")),
    ]
    .map(|(status, provider_error)| refresh_failure(status, provider_error));

    let filenames = ["", "fixture:calendar", "a/b'", "a/b'😀", "İ"]
        .map(|id| SecretKey::new(id.into()).unwrap().legacy_dpapi_filename());
    let dpapi_filenames = [
        "",
        "id:calendar",
        "id_calendar",
        "a/b'",
        "a_b__",
        "a/b'😀",
        "İ",
    ]
    .map(|id| SecretKey::new(id.into()).unwrap().dpapi_filename());
    println!(
        "{}",
        json!({
            "services": [SERVICE, MEMORY_SERVICE],
            "filenames": filenames,
            "dpapiFilenames": dpapi_filenames,
            "invalidKey": SecretKey::new("bad\0key".into()).is_err(),
            "memory": [missing, empty, round_trip, redacted, memory.get(&key()).is_none()],
            "reads": reads,
            "access": access,
            "failures": failures,
        })
    );
}
