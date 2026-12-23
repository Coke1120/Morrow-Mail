use crate::redacted_diag::{RedactedError, SafeErrorCode, SafeOp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

pub const EXPIRY_MARGIN_MS: i64 = 60_000;
pub const MIN_PKCE_VERIFIER_LEN: usize = 43;
pub const MAX_PKCE_VERIFIER_LEN: usize = 128;
pub const MIN_STATE_LEN: usize = 22;
pub const MAX_LOOPBACK_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Google,
    Microsoft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Purpose {
    Imap,
    Organize,
    Calendar,
    Rules,
    Vacation,
    Bundle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceTarget {
    GoogleMail,
    GoogleCalendar,
    MicrosoftOutlook,
    MicrosoftGraph,
}

pub fn redirect_path(provider: Provider, purpose: Purpose) -> &'static str {
    match (provider, purpose) {
        (Provider::Google, Purpose::Calendar) => "/api/calendar-oauth/google/callback",
        (Provider::Google, _) => "/api/oauth/google/callback",
        (Provider::Microsoft, Purpose::Calendar) => "/api/calendar-oauth/microsoft/callback",
        (Provider::Microsoft, _) => "/api/oauth/microsoft/callback",
    }
}

pub fn all_redirect_paths() -> [&'static str; 4] {
    [
        "/api/oauth/google/callback",
        "/api/oauth/microsoft/callback",
        "/api/calendar-oauth/google/callback",
        "/api/calendar-oauth/microsoft/callback",
    ]
}

pub fn is_valid_redirect_path(path: &str) -> bool {
    matches!(
        path,
        "/api/oauth/google/callback"
            | "/api/oauth/microsoft/callback"
            | "/api/calendar-oauth/google/callback"
            | "/api/calendar-oauth/microsoft/callback"
    )
}

pub fn redirect_uri(port: u16, provider: Provider, purpose: Purpose) -> Option<String> {
    if port == 0 {
        return None;
    }
    Some(format!(
        "http://localhost:{port}{}",
        redirect_path(provider, purpose)
    ))
}

pub fn secret_slot_id(account_id: &str, provider: Provider, purpose: Purpose) -> String {
    match (provider, purpose) {
        (Provider::Google, Purpose::Calendar) => format!("{account_id}:calendar"),
        (Provider::Google, _) => account_id.to_owned(),
        (Provider::Microsoft, Purpose::Imap) => account_id.to_owned(),
        (Provider::Microsoft, _) => format!("{account_id}:bundle"),
    }
}

pub fn target_for_slot(slot_id: &str, provider: Provider) -> ResourceTarget {
    match provider {
        Provider::Google => {
            if slot_id.ends_with(":calendar") {
                ResourceTarget::GoogleCalendar
            } else {
                ResourceTarget::GoogleMail
            }
        }
        Provider::Microsoft => {
            if slot_id.ends_with(":bundle") {
                ResourceTarget::MicrosoftGraph
            } else {
                ResourceTarget::MicrosoftOutlook
            }
        }
    }
}

pub fn validate_pkce_verifier(verifier: &str) -> Result<(), RedactedError> {
    let valid_len = (MIN_PKCE_VERIFIER_LEN..=MAX_PKCE_VERIFIER_LEN).contains(&verifier.len());
    let valid_chars = verifier
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if !valid_len || !valid_chars {
        return Err(RedactedError::new(
            SafeErrorCode::Invalid,
            SafeOp::OAuthAuthorize,
        ));
    }
    Ok(())
}

pub fn validate_state(state: &str) -> Result<(), RedactedError> {
    let valid_chars = state
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if state.len() < MIN_STATE_LEN || !valid_chars {
        return Err(RedactedError::new(
            SafeErrorCode::Invalid,
            SafeOp::OAuthAuthorize,
        ));
    }
    Ok(())
}

pub fn pkce_challenge(verifier: &str) -> Result<String, RedactedError> {
    validate_pkce_verifier(verifier)?;
    Ok(base64url_encode(&sha256(verifier.as_bytes())))
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn default_scopes(provider: Provider, purpose: Purpose) -> &'static str {
    match (provider, purpose) {
        (Provider::Google, Purpose::Calendar) => {
            "openid email https://www.googleapis.com/auth/calendar.calendarlist.readonly https://www.googleapis.com/auth/calendar.events"
        }
        (Provider::Google, _) => {
            "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic"
        }
        (Provider::Microsoft, Purpose::Imap) => {
            "openid profile email offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send"
        }
        (Provider::Microsoft, _) => {
            "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite MailboxSettings.ReadWrite Mail.Read"
        }
    }
}

fn is_outlook_scope(scope: &str) -> bool {
    let lower = scope.to_ascii_lowercase();
    lower.starts_with("https://outlook.office.com/")
        || lower.starts_with("https://outlook.office365.com/")
        || matches!(lower.as_str(), "imap.accessasuser.all" | "smtp.send")
}

pub fn assert_microsoft_resource_scopes(scopes: &str) -> Result<(), RedactedError> {
    let tokens: Vec<&str> = scopes
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .collect();
    let has_outlook = tokens.iter().any(|s| is_outlook_scope(s));
    let has_graph = tokens.iter().any(|s| {
        !is_outlook_scope(s)
            && !matches!(
                s.to_ascii_lowercase().as_str(),
                "offline_access" | "openid" | "profile" | "email"
            )
    });
    if has_outlook && has_graph {
        return Err(RedactedError::new(
            SafeErrorCode::MixedMicrosoftResource,
            SafeOp::OAuthExchange,
        ));
    }
    Ok(())
}

/// Inspects an unverified JWT `aud` claim without failing on opaque tokens.
pub fn jwt_audience(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = base64url_decode(payload_b64)?;
    let payload: Value = serde_json::from_slice(&decoded).ok()?;
    payload
        .get("aud")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub fn assert_microsoft_token_usage(
    slot_id: &str,
    requested_target: ResourceTarget,
    access_token: &str,
) -> Result<(), RedactedError> {
    let slot_target = target_for_slot(slot_id, Provider::Microsoft);
    if slot_target != requested_target {
        return Err(RedactedError::new(
            SafeErrorCode::ResourceIsolationViolation,
            SafeOp::OAuthExchange,
        ));
    }
    if let Some(aud) = jwt_audience(access_token) {
        let lower = aud.to_ascii_lowercase();
        let is_outlook_aud = lower.starts_with("https://outlook.office.com")
            || lower.starts_with("https://outlook.office365.com");
        let is_graph_aud = lower.starts_with("https://graph.microsoft.com")
            || lower == "00000003-0000-0000-c000-000000000000";
        match requested_target {
            ResourceTarget::MicrosoftOutlook if is_graph_aud => {
                return Err(RedactedError::new(
                    SafeErrorCode::AudienceMismatch,
                    SafeOp::OAuthExchange,
                ));
            }
            ResourceTarget::MicrosoftGraph if is_outlook_aud => {
                return Err(RedactedError::new(
                    SafeErrorCode::AudienceMismatch,
                    SafeOp::OAuthExchange,
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn validate_google_client_id(
    grant_client_id: Option<&str>,
    configured_client_id: Option<&str>,
) -> Result<(), RedactedError> {
    let Some(configured) = configured_client_id.filter(|id| !id.is_empty()) else {
        return Err(
            RedactedError::new(SafeErrorCode::OauthNotReady, SafeOp::OAuthRefresh).retryable(true),
        );
    };
    let Some(grant) = grant_client_id.filter(|id| !id.is_empty()) else {
        return Err(RedactedError::new(
            SafeErrorCode::GoogleClientChanged,
            SafeOp::OAuthRefresh,
        ));
    };
    if grant != configured {
        return Err(RedactedError::new(
            SafeErrorCode::GoogleClientChanged,
            SafeOp::OAuthRefresh,
        ));
    }
    Ok(())
}

/// Main-process single lease protecting Google client import/clear and OAuth authorization.
#[derive(Debug, Default, Clone)]
pub struct GoogleClientLease {
    state: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

#[derive(Debug)]
pub struct GoogleClientLeaseGuard {
    state: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl Drop for GoogleClientLeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.0.lock() {
            *guard = false;
            self.state.1.notify_all();
        }
    }
}

impl GoogleClientLease {
    pub fn acquire(&self) -> Result<GoogleClientLeaseGuard, RedactedError> {
        let mut guard = self
            .state
            .0
            .lock()
            .map_err(|_| RedactedError::new(SafeErrorCode::Conflict, SafeOp::OAuthAuthorize))?;
        if *guard {
            return Err(RedactedError::new(
                SafeErrorCode::Conflict,
                SafeOp::OAuthAuthorize,
            ));
        }
        *guard = true;
        Ok(GoogleClientLeaseGuard {
            state: Arc::clone(&self.state),
        })
    }

    /// Waits up to `timeout` for any active lease guard to drop.
    /// Returns `true` if no lease is held when returning.
    pub fn wait_until_released(&self, timeout: Duration) -> bool {
        let Ok(guard) = self.state.0.lock() else {
            return false;
        };
        if !*guard {
            return true;
        }
        match self
            .state
            .1
            .wait_timeout_while(guard, timeout, |active| *active)
        {
            Ok((guard, _)) => !*guard,
            Err(_) => false,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredOAuthGrant {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_ms: i64,
    pub granted_scopes: String,
    #[serde(default)]
    pub google_client_id: Option<String>,
}

impl std::fmt::Debug for StoredOAuthGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredOAuthGrant")
            .field("has_access_token", &(!self.access_token.is_empty()))
            .field("has_refresh_token", &(!self.refresh_token.is_empty()))
            .field("expires_at_ms", &self.expires_at_ms)
            .field("granted_scopes", &self.granted_scopes)
            .field("google_client_id", &self.google_client_id)
            .finish()
    }
}

impl StoredOAuthGrant {
    pub fn needs_refresh(&self, now_ms: i64) -> bool {
        now_ms.saturating_add(EXPIRY_MARGIN_MS) >= self.expires_at_ms
    }

    pub fn apply_refresh(
        &self,
        new_access_token: String,
        new_refresh_token: Option<String>,
        expires_in_secs: i64,
        granted_scopes: Option<String>,
        now_ms: i64,
    ) -> Result<Self, RedactedError> {
        if new_access_token.is_empty() {
            return Err(RedactedError::new(
                SafeErrorCode::OauthRefreshResponse,
                SafeOp::OAuthRefresh,
            )
            .retryable(true));
        }
        let refresh_token = new_refresh_token
            .filter(|rt| !rt.is_empty())
            .unwrap_or_else(|| self.refresh_token.clone());
        let scopes = granted_scopes
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.granted_scopes.clone());
        Ok(Self {
            access_token: new_access_token,
            refresh_token,
            expires_at_ms: now_ms.saturating_add(expires_in_secs.max(1).saturating_mul(1000)),
            granted_scopes: scopes,
            google_client_id: self.google_client_id.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AuthorizeUrlRequest<'a> {
    pub base_authorize_url: &'a str,
    pub provider: Provider,
    pub purpose: Purpose,
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub state: &'a str,
    pub verifier: &'a str,
    pub login_hint: Option<&'a str>,
}

pub fn build_authorize_url(req: &AuthorizeUrlRequest<'_>) -> Result<String, RedactedError> {
    validate_state(req.state)?;
    let challenge = pkce_challenge(req.verifier)?;
    let scopes = default_scopes(req.provider, req.purpose);
    assert_microsoft_resource_scopes(scopes)?;
    if req.client_id.is_empty() || req.redirect_uri.is_empty() {
        return Err(RedactedError::new(
            SafeErrorCode::Invalid,
            SafeOp::OAuthAuthorize,
        ));
    }
    let mut params = vec![
        ("client_id", req.client_id.to_owned()),
        ("redirect_uri", req.redirect_uri.to_owned()),
        ("response_type", "code".to_owned()),
        ("scope", scopes.to_owned()),
        ("state", req.state.to_owned()),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256".to_owned()),
    ];
    match req.provider {
        Provider::Google => {
            params.push(("access_type", "offline".to_owned()));
            params.push(("prompt", "consent".to_owned()));
            params.push(("include_granted_scopes", "false".to_owned()));
        }
        Provider::Microsoft => {
            if let Some(hint) = req.login_hint.filter(|h| !h.is_empty()) {
                params.push(("login_hint", hint.to_owned()));
            } else if req.purpose == Purpose::Imap {
                params.push(("prompt", "select_account".to_owned()));
            }
        }
    }
    let sep = if req.base_authorize_url.contains('?') {
        '&'
    } else {
        '?'
    };
    let query = form_urlencoded(&params);
    Ok(format!("{}{sep}{query}", req.base_authorize_url))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallbackResult {
    pub code: String,
    pub ignored_noise_count: usize,
}

/// Binds exclusively to `127.0.0.1:0` and ignores mismatched-`state` noise requests.
pub struct LoopbackCallbackServer {
    listener: TcpListener,
    pub port: u16,
    expected_path: &'static str,
    expected_state: String,
}

impl LoopbackCallbackServer {
    pub fn bind(
        provider: Provider,
        purpose: Purpose,
        expected_state: String,
    ) -> Result<Self, RedactedError> {
        validate_state(&expected_state)?;
        let expected_path = redirect_path(provider, purpose);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|_| RedactedError::new(SafeErrorCode::OauthProvider, SafeOp::OAuthCallback))?;
        let port = listener
            .local_addr()
            .map_err(|_| RedactedError::new(SafeErrorCode::OauthProvider, SafeOp::OAuthCallback))?
            .port();
        Ok(Self {
            listener,
            port,
            expected_path,
            expected_state,
        })
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}{}", self.port, self.expected_path)
    }

    /// Waits for a callback matching both `expected_path` and `expected_state`.
    /// Mismatched `state` noise requests receive HTTP 400 and never abort the wait.
    pub fn wait_for_code(&self, timeout: Duration) -> Result<CallbackResult, RedactedError> {
        self.wait_for_code_with_cancel(timeout, || false)
    }

    /// Waits for a callback matching both `expected_path` and `expected_state`,
    /// aborting promptly with `SafeErrorCode::OauthCancelled` when `is_cancelled()` returns `true`.
    pub fn wait_for_code_with_cancel<F>(
        &self,
        timeout: Duration,
        mut is_cancelled: F,
    ) -> Result<CallbackResult, RedactedError>
    where
        F: FnMut() -> bool,
    {
        self.listener
            .set_nonblocking(true)
            .map_err(|_| RedactedError::new(SafeErrorCode::OauthTimeout, SafeOp::OAuthCallback))?;
        let deadline = std::time::Instant::now() + timeout;
        let mut ignored_noise_count = 0usize;
        loop {
            if is_cancelled() {
                return Err(RedactedError::new(
                    SafeErrorCode::OauthCancelled,
                    SafeOp::OAuthCallback,
                ));
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(RedactedError::new(
                    SafeErrorCode::OauthTimeout,
                    SafeOp::OAuthCallback,
                ));
            }
            match self.listener.accept() {
                Ok((mut stream, _addr)) => {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(RedactedError::new(
                            SafeErrorCode::OauthTimeout,
                            SafeOp::OAuthCallback,
                        ));
                    }
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_secs(2))));
                    let mut req_line = String::new();
                    let mut reader = BufReader::new(&stream);
                    let _ = reader.by_ref().take(8192).read_line(&mut req_line);
                    let target = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    if path != self.expected_path {
                        let _ = write_html(&mut stream, 404, "Not found", "Not found");
                        continue;
                    }
                    let params = parse_query(query);
                    let state = params.get("state").map(String::as_str).unwrap_or("");
                    if !constant_time_eq(state.as_bytes(), self.expected_state.as_bytes()) {
                        ignored_noise_count += 1;
                        let _ = write_html(
                            &mut stream,
                            400,
                            "Sign-in not finished",
                            "Invalid OAuth callback.",
                        );
                        continue;
                    }
                    if params.contains_key("error") {
                        let _ = write_html(
                            &mut stream,
                            400,
                            "Sign-in not finished",
                            "Morrow Mail did not save this account.",
                        );
                        return Err(RedactedError::new(
                            SafeErrorCode::OauthProvider,
                            SafeOp::OAuthCallback,
                        ));
                    }
                    let Some(code) = params.get("code").filter(|c| !c.is_empty()) else {
                        let _ = write_html(
                            &mut stream,
                            400,
                            "Sign-in not finished",
                            "Invalid OAuth callback.",
                        );
                        continue;
                    };
                    let _ = write_html(&mut stream, 200, "Connected", "Return to Morrow Mail.");
                    return Ok(CallbackResult {
                        code: code.clone(),
                        ignored_noise_count,
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if is_cancelled() {
                        return Err(RedactedError::new(
                            SafeErrorCode::OauthCancelled,
                            SafeOp::OAuthCallback,
                        ));
                    }
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return Err(RedactedError::new(
                            SafeErrorCode::OauthTimeout,
                            SafeOp::OAuthCallback,
                        ));
                    }
                    std::thread::sleep(
                        deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(10)),
                    );
                }
                Err(_) => {
                    return Err(RedactedError::new(
                        SafeErrorCode::OauthProvider,
                        SafeOp::OAuthCallback,
                    ));
                }
            }
        }
    }
}

pub fn classify_token_error(status: u16, json: &Value) -> RedactedError {
    let err_code = json.get("error").and_then(Value::as_str).unwrap_or("");
    if status == 429 {
        return RedactedError::new(SafeErrorCode::RateLimit, SafeOp::OAuthRefresh)
            .with_status(429)
            .retryable(true)
            .with_provider_code("rateLimitExceeded");
    }
    if status == 408
        || status >= 500
        || matches!(err_code, "server_error" | "temporarily_unavailable")
    {
        return RedactedError::new(SafeErrorCode::OauthRefreshUnavailable, SafeOp::OAuthRefresh)
            .with_status(status)
            .retryable(true)
            .with_provider_code(err_code);
    }
    if matches!(
        err_code,
        "invalid_grant" | "interaction_required" | "login_required" | "consent_required"
    ) {
        return RedactedError::new(SafeErrorCode::NeedsAuth, SafeOp::OAuthRefresh)
            .with_status(status)
            .retryable(false)
            .with_provider_code(err_code);
    }
    if matches!(
        err_code,
        "invalid_client" | "unauthorized_client" | "invalid_scope"
    ) {
        return RedactedError::new(SafeErrorCode::OauthConfiguration, SafeOp::OAuthRefresh)
            .with_status(status)
            .retryable(false)
            .with_provider_code(err_code);
    }
    RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::OAuthRefresh)
        .with_status(status)
        .retryable(true)
}

#[derive(Debug, Default)]
pub struct ImapLoginRetry {
    retried: bool,
}

type OAuthRefreshLockMap = Mutex<HashMap<(String, String), Arc<Mutex<()>>>>;

static OAUTH_REFRESH_LOCKS: LazyLock<OAuthRefreshLockMap> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Returns a process-wide single-flight mutex for refreshing `(account_id, secret_key)`.
/// Callers must re-read the Keychain grant after locking to avoid rotating a refresh token twice.
pub fn acquire_oauth_refresh_lock(account_id: &str, secret_key: &str) -> Arc<Mutex<()>> {
    let mut map = OAUTH_REFRESH_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        map.entry((account_id.to_owned(), secret_key.to_owned()))
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

impl ImapLoginRetry {
    /// Allows at most 1 silent mail-token renewal + reconnect on explicit IMAP OAuth login rejection.
    pub fn on_login_rejected(&mut self, can_renew: bool) -> bool {
        if can_renew && !self.retried {
            self.retried = true;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackHttpResponse {
    pub status: u16,
    pub body: String,
}

/// Executes a single HTTP/1.1 request strictly against `127.0.0.1:<port>`.
pub fn loopback_http_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<LoopbackHttpResponse, RedactedError> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).map_err(|_| {
        RedactedError::new(SafeErrorCode::OauthRefreshUnavailable, SafeOp::OAuthRefresh)
            .retryable(true)
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let payload = body.unwrap_or("");
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !payload.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|_| {
            RedactedError::new(SafeErrorCode::OauthRefreshUnavailable, SafeOp::OAuthRefresh)
                .retryable(true)
        })?;
    let mut raw_bytes = Vec::new();
    stream
        .take((MAX_LOOPBACK_HTTP_RESPONSE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut raw_bytes)
        .map_err(|_| {
            RedactedError::new(SafeErrorCode::OauthRefreshUnavailable, SafeOp::OAuthRefresh)
                .retryable(true)
        })?;
    if raw_bytes.len() > MAX_LOOPBACK_HTTP_RESPONSE_BYTES {
        return Err(
            RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::OAuthRefresh)
                .retryable(true),
        );
    }
    let raw = String::from_utf8(raw_bytes).map_err(|_| {
        RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::OAuthRefresh)
            .retryable(true)
    })?;
    let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status == 0 {
        return Err(
            RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::OAuthRefresh)
                .retryable(true),
        );
    }
    Ok(LoopbackHttpResponse {
        status,
        body: resp_body.to_owned(),
    })
}

#[derive(Debug, Clone, Copy)]
pub struct TokenExchangeRequest<'a> {
    pub port: u16,
    pub provider: Provider,
    pub purpose: Purpose,
    pub client_id: &'a str,
    pub client_secret: Option<&'a str>,
    pub code: &'a str,
    pub redirect_uri: &'a str,
    pub verifier: &'a str,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedIdTokenProfile {
    pub primary_email: String,
    pub candidate_emails: Vec<String>,
    pub display_name: Option<String>,
}

fn is_valid_microsoft_issuer(iss: &str) -> bool {
    let trimmed = iss.trim();
    if let Some(tenant) = trimmed
        .strip_prefix("https://login.microsoftonline.com/")
        .and_then(|s| s.strip_suffix("/v2.0"))
    {
        return !tenant.is_empty()
            && !tenant.contains('/')
            && !tenant.chars().any(char::is_whitespace);
    }
    if let Some(rest) = trimmed.strip_prefix("https://sts.windows.net/") {
        let tenant = rest.strip_suffix('/').unwrap_or(rest);
        return !tenant.is_empty()
            && !tenant.contains('/')
            && !tenant.chars().any(char::is_whitespace);
    }
    false
}

fn is_valid_id_token_email(candidate: &str) -> bool {
    if candidate.is_empty()
        || candidate.len() > 320
        || candidate
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_control())
    {
        return false;
    }
    let Some((local, domain)) = candidate.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@') && domain.contains('.')
}

/// Validates a transient Microsoft OIDC `id_token` received over direct TLS
/// from `/oauth2/v2.0/token` and extracts identity claims without storing it.
pub fn extract_microsoft_id_token_profile(
    id_token: &str,
    expected_client_id: &str,
    now_ms: i64,
    require_live_iss_and_exp: bool,
) -> Result<VerifiedIdTokenProfile, RedactedError> {
    let expected_aud = expected_client_id.trim();
    if expected_aud.is_empty() {
        return Err(RedactedError::new(
            SafeErrorCode::AudienceMismatch,
            SafeOp::ProfileFetch,
        ));
    }

    let mut parts = id_token.split('.');
    let Some(header_b64) = parts.next().filter(|s| !s.is_empty()) else {
        return Err(RedactedError::new(
            SafeErrorCode::OauthRefreshResponse,
            SafeOp::ProfileFetch,
        ));
    };
    let Some(payload_b64) = parts.next().filter(|s| !s.is_empty()) else {
        return Err(RedactedError::new(
            SafeErrorCode::OauthRefreshResponse,
            SafeOp::ProfileFetch,
        ));
    };
    let Some(_sig_b64) = parts.next().filter(|s| !s.is_empty()) else {
        return Err(RedactedError::new(
            SafeErrorCode::OauthRefreshResponse,
            SafeOp::ProfileFetch,
        ));
    };
    if parts.next().is_some() {
        return Err(RedactedError::new(
            SafeErrorCode::OauthRefreshResponse,
            SafeOp::ProfileFetch,
        ));
    }

    let header_bytes = base64url_decode(header_b64).ok_or_else(|| {
        RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::ProfileFetch)
    })?;
    let header: Value = serde_json::from_slice(&header_bytes).map_err(|_| {
        RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::ProfileFetch)
    })?;
    let alg = header
        .get("alg")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if alg.is_empty() || alg.eq_ignore_ascii_case("none") {
        return Err(RedactedError::new(
            SafeErrorCode::OauthRefreshResponse,
            SafeOp::ProfileFetch,
        ));
    }

    let payload_bytes = base64url_decode(payload_b64).ok_or_else(|| {
        RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::ProfileFetch)
    })?;
    let payload: Value = serde_json::from_slice(&payload_bytes).map_err(|_| {
        RedactedError::new(SafeErrorCode::OauthRefreshResponse, SafeOp::ProfileFetch)
    })?;

    let aud_ok = match payload.get("aud") {
        Some(Value::String(s)) => s.trim().eq_ignore_ascii_case(expected_aud),
        Some(Value::Array(arr)) => {
            let contains_expected = arr
                .iter()
                .filter_map(Value::as_str)
                .any(|s| s.trim().eq_ignore_ascii_case(expected_aud));
            let azp_ok = if arr.len() > 1 {
                payload
                    .get("azp")
                    .and_then(Value::as_str)
                    .is_none_or(|azp| azp.trim().eq_ignore_ascii_case(expected_aud))
            } else {
                true
            };
            contains_expected && azp_ok
        }
        _ => false,
    };
    if !aud_ok {
        return Err(RedactedError::new(
            SafeErrorCode::AudienceMismatch,
            SafeOp::ProfileFetch,
        ));
    }

    if require_live_iss_and_exp || payload.get("iss").is_some() {
        let iss_ok = payload
            .get("iss")
            .and_then(Value::as_str)
            .is_some_and(is_valid_microsoft_issuer);
        if !iss_ok {
            return Err(RedactedError::new(
                SafeErrorCode::OauthRefreshResponse,
                SafeOp::ProfileFetch,
            ));
        }
    }

    if require_live_iss_and_exp || payload.get("exp").is_some() {
        let Some(exp_secs) = payload.get("exp").and_then(Value::as_i64).filter(|&v| v > 0) else {
            return Err(RedactedError::new(
                SafeErrorCode::OauthRefreshResponse,
                SafeOp::ProfileFetch,
            ));
        };
        const CLOCK_SKEW_MS: i64 = 300_000;
        if exp_secs.saturating_mul(1000).saturating_add(CLOCK_SKEW_MS) <= now_ms {
            return Err(RedactedError::new(
                SafeErrorCode::OauthRefreshResponse,
                SafeOp::ProfileFetch,
            ));
        }
    }

    let mut candidate_emails = Vec::new();
    for field in ["email", "preferred_username", "upn"] {
        let Some(raw) = payload.get(field).and_then(Value::as_str) else {
            continue;
        };
        let trimmed = raw.trim();
        if !is_valid_id_token_email(trimmed) {
            continue;
        }
        if !candidate_emails
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            candidate_emails.push(trimmed.to_owned());
        }
    }
    let Some(primary_email) = candidate_emails.first().cloned() else {
        return Err(RedactedError::new(
            SafeErrorCode::OauthRefreshResponse,
            SafeOp::ProfileFetch,
        ));
    };

    let display_name = payload.get("name").and_then(Value::as_str).and_then(|raw| {
        let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() || trimmed.contains('@') || trimmed.chars().count() > 200 {
            None
        } else {
            Some(trimmed.to_owned())
        }
    });

    Ok(VerifiedIdTokenProfile {
        primary_email,
        candidate_emails,
        display_name,
    })
}

pub fn exchange_loopback(
    req: &TokenExchangeRequest<'_>,
) -> Result<StoredOAuthGrant, RedactedError> {
    exchange_loopback_with_id_token(req).map(|(grant, _)| grant)
}

pub fn exchange_loopback_with_id_token(
    req: &TokenExchangeRequest<'_>,
) -> Result<(StoredOAuthGrant, Option<String>), RedactedError> {
    let scopes = default_scopes(req.provider, req.purpose);
    assert_microsoft_resource_scopes(scopes)?;
    let mut params = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", req.code.to_owned()),
        ("redirect_uri", req.redirect_uri.to_owned()),
        ("client_id", req.client_id.to_owned()),
        ("code_verifier", req.verifier.to_owned()),
    ];
    if let Some(secret) = req.client_secret.filter(|s| !s.is_empty()) {
        params.push(("client_secret", secret.to_owned()));
    }
    if req.provider == Provider::Microsoft {
        params.push(("scope", scopes.to_owned()));
    }
    let body = form_urlencoded(&params);
    let resp = loopback_http_request(
        req.port,
        "POST",
        "/token",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&body),
    )?;
    let parsed: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    if !(200..300).contains(&resp.status) {
        return Err(classify_token_error(resp.status, &parsed));
    }
    let Some(access) = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err(RedactedError::new(
            SafeErrorCode::OauthRefreshResponse,
            SafeOp::OAuthExchange,
        ));
    };
    let refresh = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let expires_in = parsed
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let granted_scopes = parsed
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(scopes)
        .to_owned();
    let id_token = parsed
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok((
        StoredOAuthGrant {
            access_token: access.to_owned(),
            refresh_token: refresh,
            expires_at_ms: req
                .now_ms
                .saturating_add(expires_in.max(1).saturating_mul(1000)),
            granted_scopes,
            google_client_id: (req.provider == Provider::Google).then(|| req.client_id.to_owned()),
        },
        id_token,
    ))
}

pub fn refresh_loopback(
    port: u16,
    provider: Provider,
    grant: &StoredOAuthGrant,
    client_id: &str,
    client_secret: Option<&str>,
    now_ms: i64,
) -> Result<StoredOAuthGrant, RedactedError> {
    if provider == Provider::Google {
        validate_google_client_id(grant.google_client_id.as_deref(), Some(client_id))?;
    } else {
        assert_microsoft_resource_scopes(&grant.granted_scopes)?;
    }
    let mut params = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", grant.refresh_token.clone()),
        ("client_id", client_id.to_owned()),
    ];
    if let Some(secret) = client_secret.filter(|s| !s.is_empty()) {
        params.push(("client_secret", secret.to_owned()));
    }
    if provider == Provider::Microsoft && !grant.granted_scopes.is_empty() {
        params.push(("scope", grant.granted_scopes.clone()));
    }
    let body = form_urlencoded(&params);
    let resp = loopback_http_request(
        port,
        "POST",
        "/token",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&body),
    )?;
    let parsed: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    if !(200..300).contains(&resp.status) {
        return Err(classify_token_error(resp.status, &parsed));
    }
    let access = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let new_refresh = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let expires_in = parsed
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let granted_scopes = parsed
        .get("scope")
        .and_then(Value::as_str)
        .map(str::to_owned);
    grant.apply_refresh(access, new_refresh, expires_in, granted_scopes, now_ms)
}

fn write_html(stream: &mut TcpStream, status: u16, title: &str, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let html = format!(
        "<!doctype html><html><body><h1>{title}</h1><p>{body}</p><p>You can close this window.</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn form_urlencoded(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn scope_tokens(scopes: &str) -> HashSet<String> {
    scopes
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut padded = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let mut buf = 0u32;
    let mut bits = 0u8;
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    for byte in trimmed.bytes() {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_and_resource_isolation_enforce_sec07_layer1_contracts() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").unwrap(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert!(assert_microsoft_resource_scopes(
            "https://outlook.office.com/IMAP.AccessAsUser.All Mail.ReadWrite"
        )
        .is_err());
        assert_eq!(
            secret_slot_id("acct-1", Provider::Microsoft, Purpose::Imap),
            "acct-1"
        );
        assert_eq!(
            secret_slot_id("acct-1", Provider::Microsoft, Purpose::Bundle),
            "acct-1:bundle"
        );
        assert_eq!(
            secret_slot_id("acct-1", Provider::Google, Purpose::Calendar),
            "acct-1:calendar"
        );
        let graph_jwt = format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            base64url_encode(br#"{"aud":"https://graph.microsoft.com"}"#)
        );
        assert_eq!(
            assert_microsoft_token_usage("acct-1", ResourceTarget::MicrosoftOutlook, &graph_jwt)
                .unwrap_err()
                .code,
            SafeErrorCode::AudienceMismatch
        );
        assert_eq!(
            assert_microsoft_token_usage("acct-1", ResourceTarget::MicrosoftGraph, "opaque")
                .unwrap_err()
                .code,
            SafeErrorCode::ResourceIsolationViolation
        );
        assert_eq!(
            validate_google_client_id(
                Some("old.apps.googleusercontent.com"),
                Some("new.apps.googleusercontent.com")
            )
            .unwrap_err()
            .code,
            SafeErrorCode::GoogleClientChanged
        );
    }

    #[test]
    fn microsoft_scope_guard_handles_outlook_office365_symmetrically() {
        let mixed = assert_microsoft_resource_scopes(
            "https://outlook.office365.com/IMAP.AccessAsUser.All Mail.Read",
        );
        assert_eq!(
            mixed.unwrap_err().code,
            SafeErrorCode::MixedMicrosoftResource
        );

        let mixed_upper = assert_microsoft_resource_scopes(
            "HTTPS://OUTLOOK.OFFICE365.COM/IMAP.AccessAsUser.All https://graph.microsoft.com/Mail.Read",
        );
        assert_eq!(
            mixed_upper.unwrap_err().code,
            SafeErrorCode::MixedMicrosoftResource
        );

        assert!(assert_microsoft_resource_scopes(
            "https://outlook.office365.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
        )
        .is_ok());

        let lookalike_mixed = assert_microsoft_resource_scopes(
            "https://outlook.office365.com.attacker.test/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send",
        );
        assert_eq!(
            lookalike_mixed.unwrap_err().code,
            SafeErrorCode::MixedMicrosoftResource
        );
    }

    #[test]
    fn microsoft_id_token_profile_covers_msa_m365_and_rejects_bad_claims() {
        let client_id = "2ca9ca19-add5-4807-bfa1-c2a7ac3cc6bf";
        let now_ms = 1_700_000_000_000_i64;
        let future_exp = 1_800_000_000_i64;
        let make_jwt = |header: &str, payload: &str| {
            format!(
                "{}.{}.sig",
                base64url_encode(header.as_bytes()),
                base64url_encode(payload.as_bytes())
            )
        };
        let rs256 = r#"{"alg":"RS256","typ":"JWT"}"#;

        // 1. Personal MSA: no email claim, only preferred_username + name
        let msa_jwt = make_jwt(
            rs256,
            &serde_json::json!({
                "aud": client_id,
                "iss": "https://login.microsoftonline.com/9188040d-6c67-4c5b-b112-36a304b66dad/v2.0",
                "exp": future_exp,
                "preferred_username": "user@hotmail.com",
                "name": "MSA User\n"
            })
            .to_string(),
        );
        let msa = extract_microsoft_id_token_profile(&msa_jwt, client_id, now_ms, true).unwrap();
        assert_eq!(msa.primary_email, "user@hotmail.com");
        assert_eq!(msa.candidate_emails, vec!["user@hotmail.com"]);
        assert_eq!(msa.display_name.as_deref(), Some("MSA User"));

        // 2. M365 dual-field: email + preferred_username preserved in order
        let m365_jwt = make_jwt(
            rs256,
            &serde_json::json!({
                "aud": [client_id, "other-aud"],
                "azp": client_id,
                "iss": "https://sts.windows.net/11111111-2222-3333-4444-555555555555/",
                "exp": future_exp,
                "email": "alias@contoso.com",
                "preferred_username": "upn@contoso.onmicrosoft.com",
                "upn": "ALIAS@contoso.com",
                "name": "not-an-email@contoso.com"
            })
            .to_string(),
        );
        let m365 = extract_microsoft_id_token_profile(&m365_jwt, client_id, now_ms, true).unwrap();
        assert_eq!(m365.primary_email, "alias@contoso.com");
        assert_eq!(
            m365.candidate_emails,
            vec!["alias@contoso.com", "upn@contoso.onmicrosoft.com"]
        );
        assert_eq!(m365.display_name, None);

        // 3. Rejections: alg=none, wrong aud, evil iss, expired exp, malformed/5-part, non-email
        let alg_none = make_jwt(
            r#"{"alg":"none"}"#,
            &serde_json::json!({
                "aud": client_id,
                "iss": "https://login.microsoftonline.com/common/v2.0",
                "exp": future_exp,
                "email": "a@b.com"
            })
            .to_string(),
        );
        assert!(extract_microsoft_id_token_profile(&alg_none, client_id, now_ms, true).is_err());

        for bad_aud in ["wrong-client-id", "https://outlook.office.com"] {
            let jwt = make_jwt(
                rs256,
                &serde_json::json!({
                    "aud": bad_aud,
                    "iss": "https://login.microsoftonline.com/common/v2.0",
                    "exp": future_exp,
                    "email": "a@b.com"
                })
                .to_string(),
            );
            assert_eq!(
                extract_microsoft_id_token_profile(&jwt, client_id, now_ms, true)
                    .unwrap_err()
                    .code,
                SafeErrorCode::AudienceMismatch
            );
        }

        let bad_iss = make_jwt(
            rs256,
            &serde_json::json!({
                "aud": client_id,
                "iss": "https://evil.example/v2.0",
                "exp": future_exp,
                "email": "a@b.com"
            })
            .to_string(),
        );
        assert!(extract_microsoft_id_token_profile(&bad_iss, client_id, now_ms, true).is_err());

        let expired = make_jwt(
            rs256,
            &serde_json::json!({
                "aud": client_id,
                "iss": "https://login.microsoftonline.com/common/v2.0",
                "exp": (now_ms / 1000) - 301,
                "email": "a@b.com"
            })
            .to_string(),
        );
        assert!(extract_microsoft_id_token_profile(&expired, client_id, now_ms, true).is_err());

        assert!(extract_microsoft_id_token_profile("a.b.c.d.e", client_id, now_ms, true).is_err());
        assert!(extract_microsoft_id_token_profile("a.b.", client_id, now_ms, true).is_err());

        let no_at = make_jwt(
            rs256,
            &serde_json::json!({
                "aud": client_id,
                "iss": "https://login.microsoftonline.com/common/v2.0",
                "exp": future_exp,
                "email": "not-an-email"
            })
            .to_string(),
        );
        assert!(extract_microsoft_id_token_profile(&no_at, client_id, now_ms, true).is_err());

        // default_scopes must include openid profile email for Microsoft Imap
        let ms_imap_scopes = default_scopes(Provider::Microsoft, Purpose::Imap);
        assert!(assert_microsoft_resource_scopes(ms_imap_scopes).is_ok());
        for s in ["openid", "profile", "email", "offline_access"] {
            assert!(scope_tokens(ms_imap_scopes).contains(s));
        }
    }

    #[test]
    fn wait_for_code_with_cancel_aborts_promptly_without_waiting_for_timeout() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let server = LoopbackCallbackServer::bind(
            Provider::Google,
            Purpose::Bundle,
            "state-cancel-test-1234567890".to_owned(),
        )
        .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancelled);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            trigger.store(true, Ordering::SeqCst);
        });

        let started = std::time::Instant::now();
        let err = server
            .wait_for_code_with_cancel(Duration::from_secs(10), || {
                cancelled.load(Ordering::SeqCst)
            })
            .unwrap_err();
        handle.join().unwrap();

        assert_eq!(err.code, SafeErrorCode::OauthCancelled);
        assert_eq!(err.op, SafeOp::OAuthCallback);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "expected prompt cancel abort, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn google_client_lease_wait_until_released_wakes_on_drop() {
        let lease = GoogleClientLease::default();
        assert!(lease.wait_until_released(Duration::from_millis(10)));

        let guard = lease.acquire().unwrap();
        assert!(lease.acquire().is_err());

        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            drop(guard);
        });

        let started = std::time::Instant::now();
        assert!(lease.wait_until_released(Duration::from_secs(1)));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(lease.acquire().is_ok());
        releaser.join().unwrap();
    }

    #[test]
    fn wait_for_code_with_cancel_enforces_deadline_under_slow_peer_and_noise() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. Slow peer that connects and sends nothing must not stretch timeout to 2s.
        let server = LoopbackCallbackServer::bind(
            Provider::Google,
            Purpose::Bundle,
            "state-slow-peer-test-1234567890".to_owned(),
        )
        .unwrap();
        let port = server.port;
        let hold = Arc::new(AtomicBool::new(true));
        let hold_clone = Arc::clone(&hold);
        let slow_peer = std::thread::spawn(move || {
            let _stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok();
            while hold_clone.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let started = std::time::Instant::now();
        let err = server
            .wait_for_code_with_cancel(Duration::from_millis(120), || false)
            .unwrap_err();
        hold.store(false, Ordering::SeqCst);
        slow_peer.join().unwrap();

        assert_eq!(err.code, SafeErrorCode::OauthTimeout);
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "slow peer bypassed deadline, took {:?}",
            started.elapsed()
        );

        // 2. Continuous noise connections must still respect the overall deadline.
        let server2 = LoopbackCallbackServer::bind(
            Provider::Google,
            Purpose::Bundle,
            "state-noise-flood-test-12345678".to_owned(),
        )
        .unwrap();
        let port2 = server2.port;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let noise_flood = std::thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                if let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, port2)) {
                    let _ = s.write_all(b"GET /noise HTTP/1.1\r\nHost: localhost\r\n\r\n");
                    let _ = s.flush();
                }
            }
        });

        let started2 = std::time::Instant::now();
        let err2 = server2
            .wait_for_code_with_cancel(Duration::from_millis(120), || false)
            .unwrap_err();
        stop.store(true, Ordering::SeqCst);
        noise_flood.join().unwrap();

        assert_eq!(err2.code, SafeErrorCode::OauthTimeout);
        assert!(
            started2.elapsed() < Duration::from_millis(800),
            "noise flood bypassed deadline, took {:?}",
            started2.elapsed()
        );
    }

    #[test]
    fn loopback_http_request_rejects_oversized_response() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n");
                let chunk = vec![b'a'; 64 * 1024];
                for _ in 0..20 {
                    if stream.write_all(&chunk).is_err() {
                        break;
                    }
                }
            }
        });

        let err = loopback_http_request(port, "GET", "/oversized", &[], None).unwrap_err();
        server.join().unwrap();
        assert_eq!(err.code, SafeErrorCode::OauthRefreshResponse);
    }
}
