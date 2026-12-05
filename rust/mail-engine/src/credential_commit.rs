use morrow_mail_client::oauth_flow::{
    assert_microsoft_token_usage, loopback_http_request, refresh_loopback,
    validate_google_client_id, LoopbackHttpResponse, Provider, ResourceTarget, StoredOAuthGrant,
};
use morrow_mail_client::redacted_diag::{RedactedError, SafeErrorCode, SafeOp};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginType {
    OAuthGoogle,
    OAuthMicrosoft,
    Password,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountIdentity {
    pub account_id: String,
    pub incarnation: u64,
    pub login_type: LoginType,
    pub credential_revision: u64,
    #[serde(default)]
    pub google_client_id: Option<String>,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InFlightKey {
    pub slot_id: String,
    pub incarnation: u64,
    pub credential_revision: u64,
}

/// Coalesces in-flight credential reads by `(slot_id, incarnation, credential_revision)`
/// without ever caching completed plaintext credentials.
#[derive(Debug, Default)]
pub struct InFlightCredentialReads {
    active: HashMap<InFlightKey, u64>,
    invalidated_slots: HashSet<String>,
    next_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadJoin {
    Leader(u64),
    Coalesced(u64),
}

impl InFlightCredentialReads {
    pub fn begin_or_join(&mut self, key: InFlightKey) -> ReadJoin {
        self.invalidated_slots.remove(&key.slot_id);
        if let Some(&epoch) = self.active.get(&key) {
            return ReadJoin::Coalesced(epoch);
        }
        self.next_epoch = self.next_epoch.saturating_add(1);
        let epoch = self.next_epoch;
        self.active.insert(key, epoch);
        ReadJoin::Leader(epoch)
    }

    /// Completes the read and drops any record immediately (zero completed plaintext cache).
    /// Removes the active entry only if the finishing epoch still matches the active epoch.
    pub fn finish(&mut self, key: &InFlightKey, epoch: u64) -> bool {
        let matches = self.active.get(key).is_some_and(|e| *e == epoch);
        if matches {
            self.active.remove(key);
        }
        matches && !self.invalidated_slots.contains(&key.slot_id)
    }

    pub fn invalidate_slot(&mut self, slot_id: &str) {
        self.invalidated_slots.insert(slot_id.to_owned());
        self.active.retain(|key, _| key.slot_id != slot_id);
    }

    pub fn cached_count(&self) -> usize {
        0
    }
}

pub fn revalidate_after_wait(
    pinned: &AccountIdentity,
    current: Option<&AccountIdentity>,
) -> Result<(), RedactedError> {
    let Some(current) = current else {
        return Err(RedactedError::new(
            SafeErrorCode::AccountRemoved,
            SafeOp::CredentialStore,
        ));
    };
    if current.account_id != pinned.account_id || current.incarnation != pinned.incarnation {
        return Err(RedactedError::new(
            SafeErrorCode::AccountRemoved,
            SafeOp::CredentialStore,
        ));
    }
    if current.login_type != pinned.login_type
        || current.credential_revision != pinned.credential_revision
        || current.google_client_id != pinned.google_client_id
    {
        return Err(
            RedactedError::new(SafeErrorCode::Conflict, SafeOp::CredentialStore).retryable(true),
        );
    }
    Ok(())
}

pub fn verify_profile_email(
    expected_email: &str,
    returned_email: &str,
) -> Result<(), RedactedError> {
    let expected = expected_email.trim().to_ascii_lowercase();
    let returned = returned_email.trim().to_ascii_lowercase();
    if expected.is_empty() || expected != returned {
        return Err(RedactedError::new(
            SafeErrorCode::Conflict,
            SafeOp::ProfileFetch,
        ));
    }
    Ok(())
}

pub trait SecretCommitStore {
    fn read_grant(&self, slot_id: &str) -> Result<Option<StoredOAuthGrant>, RedactedError>;
    fn write_grant(&mut self, slot_id: &str, grant: &StoredOAuthGrant)
        -> Result<(), RedactedError>;
    fn delete_grant(&mut self, slot_id: &str) -> Result<(), RedactedError>;
}

pub trait SqliteAccountStore {
    fn current_identity(&self, account_id: &str) -> Option<AccountIdentity>;
    fn commit_transition(
        &mut self,
        account_id: &str,
        expected_incarnation: u64,
        new_login_type: LoginType,
        new_google_client_id: Option<&str>,
    ) -> Result<AccountIdentity, RedactedError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CommitResult {
    Committed { identity: AccountIdentity },
    Compensated { error: RedactedError },
    UncertainReconnectRequired { error: RedactedError },
}

/// Saves the credential first, then commits SQLite synchronously with reverse compensation on failure.
pub fn commit_with_compensation(
    secrets: &mut dyn SecretCommitStore,
    sqlite: &mut dyn SqliteAccountStore,
    reads: &mut InFlightCredentialReads,
    pinned: &AccountIdentity,
    slot_id: &str,
    new_grant: &StoredOAuthGrant,
    new_login_type: LoginType,
) -> CommitResult {
    let current = sqlite.current_identity(&pinned.account_id);
    if let Err(err) = revalidate_after_wait(pinned, current.as_ref()) {
        return CommitResult::Compensated { error: err };
    }
    reads.invalidate_slot(slot_id);
    let previous = match secrets.read_grant(slot_id) {
        Ok(prev) => prev,
        Err(err) => return CommitResult::Compensated { error: err },
    };
    if let Err(err) = secrets.write_grant(slot_id, new_grant) {
        return CommitResult::Compensated { error: err };
    }
    match sqlite.commit_transition(
        &pinned.account_id,
        pinned.incarnation,
        new_login_type,
        new_grant.google_client_id.as_deref(),
    ) {
        Ok(identity) => CommitResult::Committed { identity },
        Err(sqlite_err) => {
            let compensated = match previous {
                Some(ref prev) => secrets.write_grant(slot_id, prev),
                None => secrets.delete_grant(slot_id),
            };
            match compensated {
                Ok(()) => CommitResult::Compensated { error: sqlite_err },
                Err(_) => CommitResult::UncertainReconnectRequired {
                    error: RedactedError::new(
                        SafeErrorCode::SecureStorageWrite,
                        SafeOp::CredentialStore,
                    ),
                },
            }
        }
    }
}

pub struct GuardedHttpContext<'a> {
    pub provider: Provider,
    pub target: ResourceTarget,
    pub slot_id: &'a str,
    pub pinned: &'a AccountIdentity,
    pub configured_google_client_id: Option<&'a str>,
    pub microsoft_client_id: &'a str,
    pub google_client_secret: Option<&'a str>,
    pub token_port: u16,
    pub api_port: u16,
    pub now_ms: i64,
}

/// Guarded supplier for loopback HTTP calls:
/// - Revalidates incarnation/revision/client binding before every call
/// - Refreshes 60s before expiry and persists to `SecretCommitStore` before using token
/// - Allows at most 1 durable refresh + replay for `GET` on HTTP `401`
/// - Never replays `POST`/`PUT`/`PATCH`/`DELETE`; disconnect/5xx/408 yields `UnknownMutation`
pub fn execute_http_with_guarded_token(
    secrets: &mut dyn SecretCommitStore,
    sqlite: &dyn SqliteAccountStore,
    ctx: &GuardedHttpContext<'_>,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<LoopbackHttpResponse, RedactedError> {
    let mut refreshed_401 = false;
    let is_get = method.eq_ignore_ascii_case("GET");
    loop {
        let current = sqlite.current_identity(&ctx.pinned.account_id);
        revalidate_after_wait(ctx.pinned, current.as_ref())?;
        let mut grant = secrets
            .read_grant(ctx.slot_id)?
            .ok_or_else(|| RedactedError::new(SafeErrorCode::NeedsAuth, SafeOp::CredentialStore))?;

        if ctx.provider == Provider::Google {
            validate_google_client_id(
                grant.google_client_id.as_deref(),
                ctx.configured_google_client_id,
            )?;
        }

        if grant.needs_refresh(ctx.now_ms) {
            grant = refresh_and_persist(secrets, sqlite, ctx, &grant)?;
        }

        if ctx.provider == Provider::Microsoft {
            assert_microsoft_token_usage(ctx.slot_id, ctx.target, &grant.access_token)?;
        }

        let auth_header = format!("Bearer {}", grant.access_token);
        let resp = match loopback_http_request(
            ctx.api_port,
            method,
            path,
            &[
                ("Authorization", &auth_header),
                ("Accept", "application/json"),
            ],
            body,
        ) {
            Ok(resp) => resp,
            Err(_) => {
                let code = if is_get {
                    SafeErrorCode::Provider
                } else {
                    SafeErrorCode::UnknownMutation
                };
                return Err(RedactedError::new(
                    code,
                    if is_get {
                        SafeOp::GmailRead
                    } else {
                        SafeOp::GmailWrite
                    },
                )
                .retryable(is_get));
            }
        };

        if resp.status == 401 && is_get && !refreshed_401 {
            refreshed_401 = true;
            let _ = refresh_and_persist(secrets, sqlite, ctx, &grant)?;
            continue;
        }
        if resp.status == 401 {
            return Err(RedactedError::new(
                SafeErrorCode::ScopeMissing,
                if is_get {
                    SafeOp::GmailRead
                } else {
                    SafeOp::GmailWrite
                },
            )
            .with_status(401));
        }
        if !is_get && (resp.status >= 500 || resp.status == 408) {
            return Err(
                RedactedError::new(SafeErrorCode::UnknownMutation, SafeOp::GmailWrite)
                    .with_status(resp.status),
            );
        }
        return Ok(resp);
    }
}

fn refresh_and_persist(
    secrets: &mut dyn SecretCommitStore,
    sqlite: &dyn SqliteAccountStore,
    ctx: &GuardedHttpContext<'_>,
    grant: &StoredOAuthGrant,
) -> Result<StoredOAuthGrant, RedactedError> {
    let (client_id, secret) = match ctx.provider {
        Provider::Google => (
            ctx.configured_google_client_id.ok_or_else(|| {
                RedactedError::new(SafeErrorCode::OauthNotReady, SafeOp::OAuthRefresh)
                    .retryable(true)
            })?,
            ctx.google_client_secret,
        ),
        Provider::Microsoft => (ctx.microsoft_client_id, None),
    };
    let renewed = refresh_loopback(
        ctx.token_port,
        ctx.provider,
        grant,
        client_id,
        secret,
        ctx.now_ms,
    )?;
    // Recheck incarnation/revision after network wait before persisting.
    let current = sqlite.current_identity(&ctx.pinned.account_id);
    revalidate_after_wait(ctx.pinned, current.as_ref())?;
    secrets.write_grant(ctx.slot_id, &renewed).map_err(|_| {
        RedactedError::new(SafeErrorCode::SecureStorageWrite, SafeOp::CredentialStore)
    })?;
    Ok(renewed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemStore {
        grants: HashMap<String, StoredOAuthGrant>,
        fail_write: bool,
    }

    impl SecretCommitStore for MemStore {
        fn read_grant(&self, slot_id: &str) -> Result<Option<StoredOAuthGrant>, RedactedError> {
            Ok(self.grants.get(slot_id).cloned())
        }
        fn write_grant(
            &mut self,
            slot_id: &str,
            grant: &StoredOAuthGrant,
        ) -> Result<(), RedactedError> {
            if self.fail_write {
                return Err(RedactedError::new(
                    SafeErrorCode::SecureStorageWrite,
                    SafeOp::CredentialStore,
                ));
            }
            self.grants.insert(slot_id.to_owned(), grant.clone());
            Ok(())
        }
        fn delete_grant(&mut self, slot_id: &str) -> Result<(), RedactedError> {
            if self.fail_write {
                return Err(RedactedError::new(
                    SafeErrorCode::SecureStorageWrite,
                    SafeOp::CredentialStore,
                ));
            }
            self.grants.remove(slot_id);
            Ok(())
        }
    }

    struct MemSqlite {
        identity: Option<AccountIdentity>,
        fail_commit: bool,
    }

    impl SqliteAccountStore for MemSqlite {
        fn current_identity(&self, account_id: &str) -> Option<AccountIdentity> {
            self.identity
                .as_ref()
                .filter(|id| id.account_id == account_id)
                .cloned()
        }
        fn commit_transition(
            &mut self,
            account_id: &str,
            expected_incarnation: u64,
            new_login_type: LoginType,
            new_google_client_id: Option<&str>,
        ) -> Result<AccountIdentity, RedactedError> {
            if self.fail_commit {
                return Err(RedactedError::new(
                    SafeErrorCode::Invalid,
                    SafeOp::CredentialStore,
                ));
            }
            let id = self.identity.as_mut().unwrap();
            assert_eq!(id.account_id, account_id);
            assert_eq!(id.incarnation, expected_incarnation);
            id.login_type = new_login_type;
            id.credential_revision += 1;
            id.google_client_id = new_google_client_id.map(str::to_owned);
            Ok(id.clone())
        }
    }

    #[test]
    fn revalidates_incarnation_and_compensates_dual_store_failures() {
        let pinned = AccountIdentity {
            account_id: "acct-1".into(),
            incarnation: 1,
            login_type: LoginType::OAuthGoogle,
            credential_revision: 1,
            google_client_id: Some("cid.apps.googleusercontent.com".into()),
            email: "test@example.invalid".into(),
        };
        let recreated = AccountIdentity {
            incarnation: 2,
            ..pinned.clone()
        };
        assert_eq!(
            revalidate_after_wait(&pinned, Some(&recreated))
                .unwrap_err()
                .code,
            SafeErrorCode::AccountRemoved
        );

        let old_grant = StoredOAuthGrant {
            access_token: "old".into(),
            refresh_token: "rt".into(),
            expires_at_ms: 100_000,
            granted_scopes: "scope".into(),
            google_client_id: Some("cid.apps.googleusercontent.com".into()),
        };
        let new_grant = StoredOAuthGrant {
            access_token: "new".into(),
            ..old_grant.clone()
        };
        let mut secrets = MemStore::default();
        secrets.grants.insert("acct-1".into(), old_grant.clone());
        let mut sqlite = MemSqlite {
            identity: Some(pinned.clone()),
            fail_commit: true,
        };
        let mut reads = InFlightCredentialReads::default();
        let outcome = commit_with_compensation(
            &mut secrets,
            &mut sqlite,
            &mut reads,
            &pinned,
            "acct-1",
            &new_grant,
            LoginType::OAuthGoogle,
        );
        assert!(matches!(outcome, CommitResult::Compensated { .. }));
        assert_eq!(secrets.grants["acct-1"].access_token, "old");

        // Old epoch finishing after slot invalidation + replacement must not evict the newer epoch.
        let key = InFlightKey {
            slot_id: "acct-1".into(),
            incarnation: 1,
            credential_revision: 1,
        };
        let ReadJoin::Leader(old_epoch) = reads.begin_or_join(key.clone()) else {
            panic!("expected old leader");
        };
        reads.invalidate_slot("acct-1");
        let ReadJoin::Leader(new_epoch) = reads.begin_or_join(key.clone()) else {
            panic!("expected new leader");
        };
        assert_ne!(old_epoch, new_epoch);
        assert!(!reads.finish(&key, old_epoch));
        assert_eq!(
            reads.begin_or_join(key.clone()),
            ReadJoin::Coalesced(new_epoch)
        );
        assert!(reads.finish(&key, new_epoch));
        assert_eq!(reads.cached_count(), 0);
    }
}
