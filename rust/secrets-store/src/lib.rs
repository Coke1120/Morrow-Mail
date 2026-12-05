#![forbid(unsafe_code)]

//! Pure credential storage contracts. The host owns native I/O, grant and
//! provider validation, account revisions, and persistence of renewed tokens.

use std::{collections::HashMap, fmt};
use zeroize::Zeroizing;

pub const SERVICE: &str = "morrow-mail";
pub const MEMORY_SERVICE: &str = "memory";

#[derive(Debug, Eq, Hash, PartialEq)]
pub struct SecretKey(String);

#[derive(Debug, Eq, PartialEq)]
pub struct InvalidKey;

impl SecretKey {
    /// Accepts legacy IDs verbatim, including an empty ID. NUL cannot be passed
    /// in a native command argument.
    pub fn new(account: String) -> Result<Self, InvalidKey> {
        if account.contains('\0') {
            return Err(InvalidKey);
        }
        Ok(Self(account))
    }

    pub fn account(&self) -> &str {
        &self.0
    }

    /// Compatibility lookup only. Historical filenames can collide and cannot
    /// serve as a unique identity or as a naming scheme for a new store.
    /// Delegate non-ASCII IDs to the Windows host: PowerShell's regex uses
    /// culture-sensitive case folding.
    pub fn legacy_dpapi_filename(&self) -> Option<String> {
        if !self.0.is_ascii() {
            return None;
        }
        // PowerShell receives two apostrophes for each apostrophe in the ID.
        Some(
            format!("{SERVICE}:{}", self.0.replace('\'', "''"))
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
                        ch
                    } else {
                        '_'
                    }
                })
                .collect(),
        )
    }
}

/// Owns the existing serialized record (password text or OAuth JSON) verbatim.
/// Debugging never includes the value. Zeroization applies to this owned buffer.
pub struct VaultRecord(Zeroizing<String>);

impl VaultRecord {
    pub fn from_storage(serialized: String) -> Self {
        Self(Zeroizing::new(serialized))
    }

    /// Use only at the credential boundary. This does not copy the record.
    pub fn as_storage(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for VaultRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultRecord([redacted])")
    }
}

#[derive(Default)]
pub struct MemoryStore(HashMap<SecretKey, VaultRecord>);

impl MemoryStore {
    pub fn set(&mut self, key: SecretKey, record: VaultRecord) {
        self.0.insert(key, record);
    }

    pub fn get(&self, key: &SecretKey) -> Option<&VaultRecord> {
        self.0.get(key)
    }

    pub fn delete(&mut self, key: &SecretKey) {
        self.0.remove(key);
    }
}

#[derive(Clone, Copy)]
pub enum Backend {
    Keychain,
    Dpapi,
}

pub enum ReadOutcome {
    Exit(Option<i32>),
    Unavailable,
    Timeout,
    OutputLimit,
    Cancelled,
    Conflict,
}

/// Redacted read result. A present result can contain an empty secret.
pub fn classify_read(backend: Backend, outcome: ReadOutcome) -> Result<bool, &'static str> {
    match (backend, outcome) {
        (_, ReadOutcome::Exit(Some(0))) => Ok(true),
        (Backend::Keychain, ReadOutcome::Exit(Some(44)))
        | (Backend::Dpapi, ReadOutcome::Exit(Some(2))) => Ok(false),
        (_, ReadOutcome::Timeout) => Err("secure_storage_timeout"),
        (_, ReadOutcome::OutputLimit) => Err("secure_storage_output"),
        (_, ReadOutcome::Cancelled) => Err("ABORT_ERR"),
        (_, ReadOutcome::Conflict) => Err("conflict"),
        _ => Err("secure_storage_unavailable"),
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum AccessDecision {
    MissingRefreshToken,
    Cached,
    Refresh,
}

/// Apply after the host checks the provider, purpose, resource, and client binding.
/// Presence means a non-empty token. Times are epoch milliseconds.
pub fn access_decision(
    now_ms: i64,
    expires_at_ms: Option<i64>,
    has_access_token: bool,
    has_refresh_token: bool,
    force_refresh: bool,
    repair_required: bool,
) -> AccessDecision {
    if !has_refresh_token {
        return AccessDecision::MissingRefreshToken;
    }
    if !force_refresh
        && !repair_required
        && has_access_token
        && expires_at_ms.is_some_and(|expiry| expiry != 0 && now_ms < expiry.saturating_sub(60_000))
    {
        return AccessDecision::Cached;
    }
    AccessDecision::Refresh
}

/// Classify an unsuccessful refresh with the same precedence as the host.
/// Provider-supplied messages and unexpected codes never appear in the result.
pub fn refresh_failure(status: Option<u16>, provider_error: Option<&str>) -> (&'static str, bool) {
    match (status, provider_error) {
        (Some(429), _) => ("rate_limit", true),
        (None | Some(408 | 500..), _) | (_, Some("server_error" | "temporarily_unavailable")) => {
            ("oauth_refresh_unavailable", true)
        }
        (
            Some(0..=199 | 300..),
            Some("invalid_grant" | "interaction_required" | "login_required" | "consent_required"),
        ) => ("needs_auth", false),
        (
            Some(0..=199 | 300..),
            Some("invalid_client" | "unauthorized_client" | "invalid_scope"),
        ) => ("oauth_configuration", false),
        _ => ("oauth_refresh_response", true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_collision_does_not_alias_memory_records() {
        let mut store = MemoryStore::default();
        let key = || SecretKey::new("id:calendar".into()).unwrap();
        let other = || SecretKey::new("id_calendar".into()).unwrap();
        assert_eq!(
            key().legacy_dpapi_filename(),
            other().legacy_dpapi_filename()
        );
        store.set(key(), VaultRecord::from_storage(String::new()));
        store.set(other(), VaultRecord::from_storage("fixture".into()));
        assert!(store.get(&key()).unwrap().as_storage().is_empty());
        store.delete(&key());
        assert!(store.get(&key()).is_none());
        assert!(store.get(&other()).is_some());
    }

    #[test]
    fn extreme_expiry_does_not_overflow() {
        assert_eq!(
            access_decision(i64::MIN, Some(i64::MIN), true, true, false, false),
            AccessDecision::Refresh
        );
    }
}
