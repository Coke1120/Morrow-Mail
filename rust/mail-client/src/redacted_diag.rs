use serde::Serialize;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SafeOp {
    OAuthAuthorize,
    OAuthCallback,
    OAuthExchange,
    OAuthRefresh,
    ProfileFetch,
    GmailRead,
    GmailWrite,
    GraphRead,
    GraphWrite,
    ImapConnect,
    ImapWrite,
    SmtpSend,
    ManageSieve,
    CredentialStore,
    IntentJournal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SafeErrorCode {
    OauthNotReady,
    OauthCancelled,
    OauthTimeout,
    OauthProvider,
    OauthConfiguration,
    OauthRefreshUnavailable,
    OauthRefreshResponse,
    NeedsAuth,
    InvalidGoogleOauth,
    GoogleClientChanged,
    MixedMicrosoftResource,
    ResourceIsolationViolation,
    AudienceMismatch,
    Conflict,
    AccountRemoved,
    SecureStorageWrite,
    RateLimit,
    ScopeMissing,
    UnknownMutation,
    SieveActiveScriptConflict,
    SieveRejected,
    Invalid,
    Provider,
}

impl SafeErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OauthNotReady => "oauth_not_ready",
            Self::OauthCancelled => "oauth_cancelled",
            Self::OauthTimeout => "oauth_timeout",
            Self::OauthProvider => "oauth_provider",
            Self::OauthConfiguration => "oauth_configuration",
            Self::OauthRefreshUnavailable => "oauth_refresh_unavailable",
            Self::OauthRefreshResponse => "oauth_refresh_response",
            Self::NeedsAuth => "needs_auth",
            Self::InvalidGoogleOauth => "invalid_google_oauth",
            Self::GoogleClientChanged => "google_client_changed",
            Self::MixedMicrosoftResource => "mixed_microsoft_resource",
            Self::ResourceIsolationViolation => "resource_isolation_violation",
            Self::AudienceMismatch => "audience_mismatch",
            Self::Conflict => "conflict",
            Self::AccountRemoved => "account_removed",
            Self::SecureStorageWrite => "secure_storage_write",
            Self::RateLimit => "rate_limit",
            Self::ScopeMissing => "scope_missing",
            Self::UnknownMutation => "unknown_mutation",
            Self::SieveActiveScriptConflict => "sieve_active_script_conflict",
            Self::SieveRejected => "sieve_rejected",
            Self::Invalid => "invalid",
            Self::Provider => "provider",
        }
    }
}

const ALLOWED_PROVIDER_CODES: &[&str] = &[
    "rateLimitExceeded",
    "userRateLimitExceeded",
    "quotaExceeded",
    "dailyLimitExceeded",
    "insufficientPermissions",
    "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
    "accessNotConfigured",
    "SERVICE_DISABLED",
    "domainPolicy",
    "invalid_grant",
    "interaction_required",
    "login_required",
    "consent_required",
    "invalid_client",
    "unauthorized_client",
    "invalid_scope",
    "server_error",
    "temporarily_unavailable",
    "Request_UnsupportedQuery",
    "oauth_not_ready",
    "secure_storage_write",
];

pub fn allowlisted_provider_code(raw: &str) -> Option<&'static str> {
    ALLOWED_PROVIDER_CODES
        .iter()
        .copied()
        .find(|allowed| *allowed == raw)
}

/// Redacted Layer-4 error carrying only numeric status, static op, and allowlisted code.
/// Never stores Authorization headers, tokens, client secrets, URL queries, raw bodies, or emails.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedactedError {
    pub code: SafeErrorCode,
    pub op: SafeOp,
    pub status: u16,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl RedactedError {
    pub const fn new(code: SafeErrorCode, op: SafeOp) -> Self {
        Self {
            code,
            op,
            status: 0,
            retryable: false,
            provider_code: None,
            retry_after_ms: None,
        }
    }

    pub const fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub const fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_provider_code(mut self, raw: &str) -> Self {
        self.provider_code = allowlisted_provider_code(raw);
        self
    }

    pub const fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }
}

impl fmt::Debug for RedactedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactedError")
            .field("code", &self.code.as_str())
            .field("op", &self.op)
            .field("status", &self.status)
            .field("retryable", &self.retryable)
            .field("provider_code", &self.provider_code)
            .field("retry_after_ms", &self.retry_after_ms)
            .finish()
    }
}

impl fmt::Display for RedactedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.provider_code {
            Some(pcode) => write!(
                f,
                "{} ({:?}, status={}, provider_code={})",
                self.code.as_str(),
                self.op,
                self.status,
                pcode
            ),
            None => write!(
                f,
                "{} ({:?}, status={})",
                self.code.as_str(),
                self.op,
                self.status
            ),
        }
    }
}

impl std::error::Error for RedactedError {}

pub fn contains_secret_material(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "authorization:",
        "bearer ",
        "access_token",
        "refresh_token",
        "client_secret",
        "code_verifier",
        "id_token",
        "?code=",
        "&code=",
        "xoauth2",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_error_strips_unlisted_codes_and_never_retains_secrets() {
        let err = RedactedError::new(SafeErrorCode::RateLimit, SafeOp::OAuthRefresh)
            .with_status(429)
            .retryable(true)
            .with_provider_code("rateLimitExceeded")
            .with_retry_after_ms(30_000);
        let unknown_code = RedactedError::new(SafeErrorCode::Provider, SafeOp::GmailWrite)
            .with_status(400)
            .with_provider_code("secret_bearer_token_leak");
        assert_eq!(err.provider_code, Some("rateLimitExceeded"));
        assert_eq!(unknown_code.provider_code, None);
        let serialized = serde_json::to_string(&unknown_code).unwrap();
        assert!(!serialized.contains("secret_bearer_token_leak"));
        assert!(contains_secret_material("Authorization: Bearer abc.def"));
    }
}
