#![forbid(unsafe_code)]

use crate::confirmed_writes;
use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const EXPIRY_MARGIN_MS: i64 = 60_000;
const MICROSOFT_CLIENT_ID: &str = "2ca9ca19-add5-4807-bfa1-c2a7ac3cc6bf";
const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_OAUTH_JSON_BYTES: usize = 65_536;

fn shared_tls_config() -> Result<Arc<rustls::ClientConfig>, ApiError> {
    static TLS_CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    TLS_CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .as_ref()
        .map(Arc::clone)
        .map_err(|_| ApiError::new("provider", "TLS configuration failed."))
}

fn shared_http_reactor() -> Result<&'static tokio::runtime::Handle, ApiError> {
    static HTTP_REACTOR: OnceLock<Result<tokio::runtime::Handle, String>> = OnceLock::new();
    HTTP_REACTOR
        .get_or_init(|| {
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("morrow-rules-http-reactor".to_owned())
                .spawn(move || {
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    let handle = rt.handle().clone();
                    if ready_tx.send(Ok(handle)).is_err() {
                        return;
                    }
                    rt.block_on(std::future::pending::<()>());
                })
                .map_err(|e| e.to_string())?;
            ready_rx
                .recv()
                .map_err(|_| "HTTP reactor thread exited before ready.".to_owned())?
        })
        .as_ref()
        .map_err(|_| ApiError::new("provider", "Async runtime error."))
}

fn resolve_http_runtime_handle(
    host: Option<&dyn SpokeHost>,
) -> Result<tokio::runtime::Handle, ApiError> {
    if let Some(shared) = host
        .and_then(SpokeHost::runtime_handle)
        .and_then(|rh| rh.downcast_ref::<tokio::runtime::Handle>().cloned())
    {
        return Ok(shared);
    }
    shared_http_reactor().cloned()
}

fn run_http_future_on_host<T, F>(host: Option<&dyn SpokeHost>, fut: F) -> Result<T, ApiError>
where
    F: std::future::Future<Output = Result<T, ApiError>> + Send + 'static,
    T: Send + 'static,
{
    let handle = resolve_http_runtime_handle(host)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle.spawn(async move {
        let out = fut.await;
        let _ = tx.send(out);
    });
    rx.recv()
        .map_err(|_| ApiError::new("provider", "Async runtime error.").retryable(true))?
}

#[cfg(test)]
fn run_http_future<T, F>(fut: F) -> Result<T, ApiError>
where
    F: std::future::Future<Output = Result<T, ApiError>> + Send + 'static,
    T: Send + 'static,
{
    run_http_future_on_host(None, fut)
}

async fn resolve_host_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<Vec<SocketAddr>, ApiError> {
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| {
                ApiError::new("provider", "Provider DNS lookup timed out.").retryable(true)
            })?
            .map_err(|_| {
                ApiError::new("provider", "Could not resolve provider host.").retryable(true)
            })?
            .collect();
    if addrs.is_empty() {
        return Err(
            ApiError::new("provider", "Could not resolve provider host.").retryable(true),
        );
    }
    Ok(addrs)
}

async fn connect_any_with_timeout(
    addrs: &[SocketAddr],
    total_timeout: Duration,
) -> Result<tokio::net::TcpStream, ApiError> {
    let deadline = tokio::time::Instant::now() + total_timeout;
    let mut saw_timeout = false;
    for (idx, &addr) in addrs.iter().enumerate() {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            saw_timeout = true;
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        let remaining_addrs = (addrs.len() - idx) as u32;
        let per_addr = remaining
            .checked_div(remaining_addrs)
            .unwrap_or(remaining)
            .max(Duration::from_millis(1).min(remaining));
        match tokio::time::timeout(per_addr, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(_)) => continue,
            Err(_) => {
                saw_timeout = true;
                continue;
            }
        }
    }
    if saw_timeout {
        Err(ApiError::new("provider", "Provider connection timed out.").retryable(true))
    } else {
        Err(ApiError::new("provider", "Could not connect to provider.").retryable(true))
    }
}

fn validate_oauth_profile_dir(dir: &Path) -> Result<bool, ApiError> {
    let dir_meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration is unavailable.",
            ))
        }
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration directory is unsafe.",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (dir_meta.file_attributes() & 0x0400) != 0 {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration directory is unsafe.",
            ));
        }
    }
    Ok(true)
}

fn read_bounded_oauth_file(path: &Path) -> Result<String, ApiError> {
    let lmeta = std::fs::symlink_metadata(path).map_err(|_| {
        ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration is unavailable.",
        )
        .retryable(true)
    })?;
    if lmeta.file_type().is_symlink()
        || !lmeta.is_file()
        || lmeta.len() > MAX_OAUTH_JSON_BYTES as u64
    {
        return Err(ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration path is unsafe.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lmeta.nlink() != 1 {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration path has extra links.",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (lmeta.file_attributes() & 0x0400) != 0 {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration path is unsafe.",
            ));
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "macos")]
        opts.custom_flags(0x0100 | 0x0004);
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        opts.custom_flags(0o400000 | 0o4000);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        opts.custom_flags(0o100000 | 0o4000);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000);
    }
    let file = opts.open(path).map_err(|_| {
        ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration is unavailable.",
        )
        .retryable(true)
    })?;
    let fmeta = file.metadata().map_err(|_| {
        ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration is unavailable.",
        )
    })?;
    if !fmeta.is_file() {
        return Err(ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration path is unsafe.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.nlink() != 1 || fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration changed during open.",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (fmeta.file_attributes() & 0x0400) != 0
            || fmeta.creation_time() != lmeta.creation_time()
            || fmeta.file_size() != lmeta.file_size()
        {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration changed during open.",
            ));
        }
    }
    let mut buf = Vec::new();
    file.take((MAX_OAUTH_JSON_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| {
            ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration could not be read.",
            )
        })?;
    if buf.len() > MAX_OAUTH_JSON_BYTES {
        return Err(ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration exceeded size limit.",
        ));
    }
    String::from_utf8(buf).map_err(|_| {
        ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration is not valid UTF-8.",
        )
    })
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestLoopbackEndpoints {
    pub token_port: Option<u16>,
    pub gmail_port: Option<u16>,
    pub graph_port: Option<u16>,
    pub sieve_port: Option<u16>,
    pub now_ms: Option<i64>,
}

impl TestLoopbackEndpoints {
    #[cfg(any(test, debug_assertions))]
    pub fn from_env() -> Self {
        let raw = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON").ok();
        Self::parse_raw(raw.as_deref())
    }

    #[cfg(not(any(test, debug_assertions)))]
    pub fn from_env() -> Self {
        Self::default()
    }

    #[cfg(any(test, debug_assertions))]
    fn parse_raw(raw: Option<&str>) -> Self {
        raw.and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }
}

pub fn now_ms(overrides: &TestLoopbackEndpoints) -> i64 {
    overrides.now_ms.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    })
}

#[derive(Debug, Clone)]
pub struct ApiResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub status: u16,
    pub retryable: bool,
}

impl ApiError {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            status: 0,
            retryable: false,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredGrant {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default)]
    pub expires_at_ms: i64,
    #[serde(default)]
    pub granted_scopes: String,
    #[serde(default)]
    pub requested_scopes: String,
    #[serde(default)]
    pub google_client_id: Option<String>,
}

impl StoredGrant {
    pub fn effective_expiry_ms(&self) -> i64 {
        if self.expires_at_ms > 0 {
            self.expires_at_ms
        } else {
            self.expires_at
        }
    }

    pub fn needs_refresh(&self, now: i64) -> bool {
        self.access_token.is_empty()
            || now.saturating_add(EXPIRY_MARGIN_MS) >= self.effective_expiry_ms()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    pub id: String,
    pub email: String,
    pub username: String,
    pub profile: String,
    pub auth_kind: String,
    pub mail_transport: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub created_at: i64,
    pub gmail_generation: Option<i64>,
}

impl AccountRow {
    pub fn provider(&self) -> &'static str {
        let p = self.profile.to_ascii_lowercase();
        if p == "gmail" || p == "google" {
            "google"
        } else if p == "outlook" || p == "microsoft" || p == "office365" {
            "microsoft"
        } else {
            ""
        }
    }
}

pub fn load_google_client(
    profile_dir: Option<&Path>,
) -> Result<Option<(String, String)>, ApiError> {
    let raw = if let Ok(path) = std::env::var("MORROW_GOOGLE_OAUTH_FILE") {
        let p = path.trim();
        if !p.is_empty() {
            read_bounded_oauth_file(Path::new(p))?
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let raw = if !raw.is_empty() {
        raw
    } else if let Ok(json_str) = std::env::var("MORROW_GOOGLE_OAUTH_JSON")
        .or_else(|_| std::env::var("GOOGLE_DESKTOP_OAUTH_JSON"))
    {
        json_str
    } else if let Some(dir) = profile_dir {
        if !validate_oauth_profile_dir(dir)? {
            String::new()
        } else {
            let imported = dir.join("google-oauth.json");
            match std::fs::symlink_metadata(&imported) {
                Ok(_) => read_bounded_oauth_file(&imported)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(_) => {
                    return Err(ApiError::new(
                        "oauth_not_ready",
                        "Google Desktop OAuth configuration is unavailable.",
                    ))
                }
            }
        }
    } else {
        String::new()
    };

    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: Value = serde_json::from_str(trimmed).map_err(|_| {
        ApiError::new(
            "invalid_google_oauth",
            "Google Desktop OAuth JSON could not be read.",
        )
    })?;
    if parsed.get("web").is_some() {
        return Err(ApiError::new(
            "invalid_google_oauth",
            "Use a Google Desktop OAuth client JSON (installed), not a web client.",
        ));
    }
    let installed = parsed.get("installed").unwrap_or(&parsed);
    let client_id = installed["client_id"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    let client_secret = installed["client_secret"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    if !client_id.ends_with(".apps.googleusercontent.com") || client_secret.is_empty() {
        return Err(ApiError::new(
            "invalid_google_oauth",
            "Google Desktop OAuth JSON is missing client_id or client_secret.",
        ));
    }
    Ok(Some((client_id, client_secret)))
}

fn normalize_scope_token(scope: &str) -> String {
    let s = scope.trim();
    let lower = s.to_ascii_lowercase();
    let s = if lower == "imap.accessasuser.all" {
        "https://outlook.office.com/imap.accessasuser.all"
    } else if lower == "smtp.send" {
        "https://outlook.office.com/smtp.send"
    } else if let Some(rest) = lower.strip_prefix("https://graph.microsoft.com/") {
        rest
    } else if let Some(rest) = lower.strip_prefix("00000003-0000-0000-c000-000000000000/") {
        rest
    } else if lower == "https://www.googleapis.com/auth/userinfo.email" {
        "email"
    } else {
        &lower
    };
    s.trim_end_matches('/').to_owned()
}

pub fn has_purpose_scopes(granted: &str, provider: &str, purpose: &str) -> bool {
    let tokens: std::collections::HashSet<String> = granted
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(normalize_scope_token)
        .collect();
    if provider == "google" {
        let has_gmail_modify = tokens.contains("https://www.googleapis.com/auth/gmail.modify")
            || tokens.contains("https://mail.google.com");
        let has_settings = tokens.contains("https://www.googleapis.com/auth/gmail.settings.basic");
        let has_labels = tokens.contains("https://www.googleapis.com/auth/gmail.labels");
        match purpose {
            "vacation" => has_settings,
            "rules" => has_settings && (has_gmail_modify || has_labels),
            "organize" | "imap" => has_gmail_modify,
            _ => false,
        }
    } else if provider == "microsoft" {
        let has_mailbox_settings = tokens.contains("mailboxsettings.readwrite");
        let has_mail_read = tokens.contains("mail.read") || tokens.contains("mail.readwrite");
        match purpose {
            "vacation" => has_mailbox_settings,
            "rules" => has_mailbox_settings && has_mail_read,
            "organize" => tokens.contains("mail.readwrite") && tokens.contains("mail.send"),
            _ => false,
        }
    } else {
        false
    }
}

pub fn secret_candidates(account: &AccountRow, purpose: &str) -> Vec<String> {
    if purpose == "imap" {
        return vec![account.id.clone()];
    }
    let provider = account.provider();
    if provider == "google" && purpose == "calendar" {
        vec![
            format!("{}:calendar", account.id),
            format!("{}:bundle", account.id),
            account.id.clone(),
        ]
    } else if provider == "google" && account.mail_transport == "gmail_api" {
        vec![
            account.id.clone(),
            format!("{}:bundle", account.id),
            format!("{}:{purpose}", account.id),
        ]
    } else if provider == "google" {
        vec![
            format!("{}:bundle", account.id),
            format!("{}:{purpose}", account.id),
            account.id.clone(),
        ]
    } else {
        vec![
            format!("{}:bundle", account.id),
            format!("{}:{purpose}", account.id),
        ]
    }
}

pub fn select_secret_key(
    host: &dyn SpokeHost,
    account: &AccountRow,
    purpose: &str,
    google_client_id: Option<&str>,
) -> (String, Option<StoredGrant>) {
    let provider = account.provider();
    let candidates = secret_candidates(account, purpose);
    for key in &candidates {
        if let Ok(Some(raw)) = host.read_secret(key) {
            if let Ok(grant) = serde_json::from_str::<StoredGrant>(&raw) {
                if !grant.refresh_token.is_empty()
                    && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
                    && (provider != "google"
                        || google_client_id
                            .is_some_and(|cid| grant.google_client_id.as_deref() == Some(cid)))
                {
                    return (key.clone(), Some(grant));
                }
            }
        }
    }
    for key in &candidates {
        if let Ok(Some(raw)) = host.read_secret(key) {
            if let Ok(grant) = serde_json::from_str::<StoredGrant>(&raw) {
                if !grant.refresh_token.is_empty()
                    && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
                {
                    return (key.clone(), Some(grant));
                }
            }
        }
    }
    (format!("{}:{purpose}", account.id), None)
}

pub fn gate_account(
    host: &dyn SpokeHost,
    account: &AccountRow,
    purpose: &str,
) -> (bool, &'static str, &'static str, String, String) {
    let provider = account.provider();
    if provider != "google" && provider != "microsoft" {
        let msg = if purpose == "vacation" {
            "This mailbox uses a server vacation script when the IMAP server offers one. Morrow will not send local automatic replies."
        } else {
            "Labels stay on IMAP for this account."
        };
        return (false, "imap_only", "", String::new(), msg.to_owned());
    }
    let google_client = if provider == "google" {
        load_google_client(host.profile_dir()).ok().flatten()
    } else {
        None
    };
    let google_cid = google_client.as_ref().map(|(id, _)| id.as_str());
    let (_key, grant) = select_secret_key(host, account, purpose, google_cid);
    let Some(grant) = grant else {
        let msg = match (provider, purpose) {
            ("microsoft", "rules") => "Outlook rules need the MailboxSettings.ReadWrite grant.",
            ("google", "rules") => "Gmail filters need the gmail.settings.basic grant.",
            ("microsoft", "vacation") => "Automatic replies need the MailboxSettings.ReadWrite grant. The existing mailbox stays connected.",
            ("google", "vacation") => "Automatic replies need the gmail.settings.basic grant. The existing mailbox stays connected.",
            _ => "That mail API grant is not saved.",
        };
        return (
            false,
            "scope_missing",
            provider,
            String::new(),
            msg.to_owned(),
        );
    };
    if provider == "google" {
        if google_cid.is_none() {
            return (
                false,
                "oauth_not_ready",
                provider,
                grant.granted_scopes,
                "Google Desktop OAuth is not configured. Import a Desktop client JSON in Settings → Accounts.".to_owned(),
            );
        }
        if grant.google_client_id.as_deref() != google_cid {
            return (
                false,
                "google_client_changed",
                provider,
                grant.granted_scopes,
                "This Google grant belongs to a different or unknown Desktop client. Reauthorize this feature in Settings → Accounts. Gmail and Calendar need separate consent; cached work is retained.".to_owned(),
            );
        }
    }
    (true, "", provider, grant.granted_scopes, String::new())
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
        out
    }
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn build_http1_request(
    method: &str,
    host_header: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    accept_identity: bool,
) -> Result<String, ApiError> {
    if !is_http_token(method) {
        return Err(ApiError::new("invalid", "Invalid HTTP method."));
    }
    if host_header.is_empty()
        || host_header
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '?' | '#'))
    {
        return Err(ApiError::new("invalid", "Invalid provider host."));
    }
    if !path.starts_with('/')
        || path
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '#')
    {
        return Err(ApiError::new("invalid", "Invalid provider URL path."));
    }
    let payload = body.unwrap_or("");
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n");
    if accept_identity {
        req.push_str("Accept-Encoding: identity\r\n");
    }
    for (k, v) in headers {
        if !is_http_token(k) || v.chars().any(char::is_control) {
            return Err(ApiError::new("invalid", "Invalid HTTP header."));
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !payload.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    Ok(req)
}

fn parse_https_authority(host_port: &str) -> Result<(String, u16, String), ApiError> {
    if host_port.is_empty() {
        return Err(ApiError::new("invalid", "Invalid provider host."));
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6_raw, suffix)) = after_open.split_once(']') else {
            return Err(ApiError::new("invalid", "Invalid provider host."));
        };
        if ipv6_raw.contains('%') || ipv6_raw.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(ApiError::new("invalid", "Invalid provider host."));
        }
        let port = if suffix.is_empty() {
            443u16
        } else if let Some(port_str) = suffix.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .ok()
                .filter(|&n| n != 0)
                .ok_or_else(|| ApiError::new("invalid", "Invalid provider port."))?
        } else {
            return Err(ApiError::new("invalid", "Invalid provider host."));
        };
        let authority = format!("[{ipv6_raw}]");
        let host_header = if port == 443 {
            authority
        } else {
            format!("{authority}:{port}")
        };
        return Ok((ipv6_raw.to_owned(), port, host_header));
    }
    if host_port.contains('[') || host_port.contains(']') {
        return Err(ApiError::new("invalid", "Invalid provider host."));
    }
    let (host, port) = match host_port.split_once(':') {
        Some((h, p)) => {
            if h.is_empty() {
                return Err(ApiError::new("invalid", "Invalid provider host."));
            }
            let parsed = p
                .parse::<u16>()
                .ok()
                .filter(|&n| n != 0)
                .ok_or_else(|| ApiError::new("invalid", "Invalid provider port."))?;
            (h, parsed)
        }
        None => (host_port, 443u16),
    };
    let host_header = if port == 443 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
    Ok((host.to_owned(), port, host_header))
}

pub fn http_request(
    url: &str,
    method: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<ApiResponse, ApiError> {
    http_request_with_host(None, url, method, headers, body)
}

pub fn http_request_with_host(
    spoke_host: Option<&dyn SpokeHost>,
    url: &str,
    method: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<ApiResponse, ApiError> {
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '#')
    {
        return Err(ApiError::new("invalid", "Invalid provider URL."));
    }
    if let Some(rest) = url.strip_prefix("http://127.0.0.1:") {
        let (port_str, raw_path) = rest.split_once('/').unwrap_or((rest, ""));
        let port: u16 = port_str
            .parse()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| ApiError::new("invalid", "Invalid loopback port"))?;
        let path = format!("/{raw_path}");
        let host_header = format!("127.0.0.1:{port}");
        let req = build_http1_request(method, &host_header, &path, headers, body, false)?;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let mut stream = TcpStream::connect_timeout(&addr, HTTP_TIMEOUT).map_err(|_| {
            ApiError::new("provider", "Could not connect to provider endpoint.").retryable(true)
        })?;
        let _ = stream.set_read_timeout(Some(HTTP_TIMEOUT));
        let _ = stream.set_write_timeout(Some(HTTP_TIMEOUT));
        stream
            .write_all(req.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|_| {
                ApiError::new("provider", "Failed writing provider request.").retryable(true)
            })?;
        let mut raw = Vec::new();
        (&mut stream)
            .take((MAX_HTTP_RESPONSE_BYTES as u64).saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|_| {
                ApiError::new("provider", "Failed reading provider response.").retryable(true)
            })?;
        if raw.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(ApiError::new(
                "provider",
                "Provider HTTP response exceeded size limit.",
            ));
        }
        return parse_http_bytes(&raw);
    }

    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| ApiError::new("invalid", "Provider URLs must use HTTPS."))?;
    let (host_port, raw_path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port, host_header) = parse_https_authority(host_port)?;
    let path = format!("/{raw_path}");
    let req = build_http1_request(method, &host_header, &path, headers, body, true)?;

    let tls_config = shared_tls_config()?;
    run_http_future_on_host(spoke_host, async move {
        let connector = tokio_rustls::TlsConnector::from(tls_config);
        let server_name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| ApiError::new("invalid", "Invalid provider host."))?;
        let addrs = resolve_host_with_timeout(&host, port, HTTP_TIMEOUT).await?;
        let tcp = connect_any_with_timeout(&addrs, HTTP_TIMEOUT).await?;
        let mut tls = tokio::time::timeout(HTTP_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| ApiError::new("provider", "TLS handshake timed out.").retryable(true))?
            .map_err(|_| ApiError::new("provider", "TLS handshake failed."))?;

        tokio::time::timeout(HTTP_TIMEOUT, async {
            tls.write_all(req.as_bytes()).await?;
            tls.flush().await?;
            let mut raw = Vec::new();
            AsyncReadExt::take(&mut tls, (MAX_HTTP_RESPONSE_BYTES as u64).saturating_add(1))
                .read_to_end(&mut raw)
                .await?;
            Ok::<Vec<u8>, std::io::Error>(raw)
        })
        .await
        .map_err(|_| ApiError::new("provider", "Provider request timed out.").retryable(true))?
        .map_err(|_| {
            ApiError::new("provider", "Provider connection closed unexpectedly.").retryable(true)
        })
        .and_then(|raw| {
            if raw.len() > MAX_HTTP_RESPONSE_BYTES {
                return Err(ApiError::new(
                    "provider",
                    "Provider HTTP response exceeded size limit.",
                ));
            }
            parse_http_bytes(&raw)
        })
    })
}

fn parse_http_bytes(raw: &[u8]) -> Result<ApiResponse, ApiError> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| {
            ApiError::new("provider", "Malformed HTTP response from provider.").retryable(true)
        })?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let body_raw = &raw[sep + 4..];
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    if status == 0 {
        return Err(
            ApiError::new("provider", "Malformed HTTP status from provider.").retryable(true),
        );
    }
    let is_chunked = head.lines().skip(1).any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
    });
    let body_bytes = if is_chunked {
        decode_chunked_bytes(body_raw)?
    } else {
        let mut expected_len: Option<usize> = None;
        for line in head.lines().skip(1) {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if !name.trim().eq_ignore_ascii_case("content-length") {
                continue;
            }
            for part in value.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ApiError::new(
                        "provider",
                        "Malformed HTTP Content-Length header from provider.",
                    ));
                }
                let parsed = trimmed.parse::<usize>().map_err(|_| {
                    ApiError::new(
                        "provider",
                        "Malformed HTTP Content-Length header from provider.",
                    )
                })?;
                if let Some(prev) = expected_len {
                    if prev != parsed {
                        return Err(ApiError::new(
                            "provider",
                            "Conflicting HTTP Content-Length headers from provider.",
                        ));
                    }
                } else {
                    expected_len = Some(parsed);
                }
            }
        }
        if let Some(expected) = expected_len {
            if body_raw.len() < expected {
                return Err(
                    ApiError::new("provider", "Truncated HTTP response body.").retryable(true),
                );
            }
            body_raw[..expected].to_vec()
        } else {
            body_raw.to_vec()
        }
    };
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    Ok(ApiResponse { status, body })
}

fn decode_chunked_bytes(input: &[u8]) -> Result<Vec<u8>, ApiError> {
    let mut out = Vec::new();
    let mut rest = input;
    let mut saw_terminator = false;
    while let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") {
        let len_line = &rest[..pos];
        let hex_bytes = len_line.split(|&b| b == b';').next().unwrap_or(&[]);
        let hex = std::str::from_utf8(hex_bytes)
            .map_err(|_| ApiError::new("provider", "Malformed HTTP chunk header."))?
            .trim();
        let len = usize::from_str_radix(hex, 16)
            .map_err(|_| ApiError::new("provider", "Malformed HTTP chunk size."))?;
        let after = &rest[pos + 2..];
        if len == 0 {
            saw_terminator = true;
            break;
        }
        if after.len() < len {
            return Err(ApiError::new("provider", "Truncated HTTP chunked body.").retryable(true));
        }
        out.extend_from_slice(&after[..len]);
        if out.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(ApiError::new(
                "provider",
                "Provider HTTP response exceeded size limit.",
            ));
        }
        let next = &after[len..];
        let Some(rem) = next.strip_prefix(b"\r\n") else {
            return if next.len() < 2 && b"\r\n".starts_with(next) {
                Err(ApiError::new("provider", "Truncated HTTP chunked body.").retryable(true))
            } else {
                Err(ApiError::new("provider", "Malformed HTTP chunk framing."))
            };
        };
        rest = rem;
    }
    if !saw_terminator {
        return Err(ApiError::new("provider", "Truncated HTTP chunked body.").retryable(true));
    }
    Ok(out)
}

pub fn api_json(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    purpose: &str,
    url: &str,
    method: &str,
    body: Option<&Value>,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError>,
) -> Result<Value, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    api_json_with_overrides(
        host,
        account,
        purpose,
        url,
        method,
        body,
        &overrides,
        check_current,
    )
}

#[allow(clippy::too_many_arguments)]
fn api_json_with_overrides(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    purpose: &str,
    url: &str,
    method: &str,
    body: Option<&Value>,
    overrides: &TestLoopbackEndpoints,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError>,
) -> Result<Value, ApiError> {
    let provider = account.provider();
    let google_client = if provider == "google" {
        load_google_client(host.profile_dir())?
    } else {
        None
    };
    let google_cid = google_client.as_ref().map(|(id, _)| id.as_str());
    let (key, grant_opt) = select_secret_key(host, account, purpose, google_cid);
    let mut grant = grant_opt.ok_or_else(|| {
        ApiError::new(
            "needs_auth",
            if purpose == "rules" {
                "Inbox rules need a provider grant."
            } else {
                "That mail API grant is not saved."
            },
        )
    })?;
    if provider == "google" {
        if google_cid.is_none() {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth configuration is unavailable.",
            )
            .retryable(true));
        }
        if grant.google_client_id.as_deref() != google_cid {
            return Err(ApiError::new(
                "google_client_changed",
                "Google Desktop client changed or the saved grant has no client identity.",
            ));
        }
    }

    let is_get = method.eq_ignore_ascii_case("GET");
    let mut refreshed_401 = false;
    loop {
        check_current(host)?;
        let now = now_ms(overrides);
        if grant.needs_refresh(now) {
            grant = refresh_and_save(
                host,
                account,
                purpose,
                &key,
                &grant,
                None,
                google_client.as_ref(),
                overrides,
                &check_current,
            )?;
        }
        let body_str = body.map(|v| serde_json::to_string(v).unwrap_or_default());
        let auth = format!("Bearer {}", grant.access_token);
        let mut hdrs = vec![
            ("Authorization", auth.as_str()),
            ("Accept", "application/json"),
        ];
        if body_str.is_some() {
            hdrs.push(("Content-Type", "application/json"));
        }
        let resp = http_request_with_host(Some(host), url, method, &hdrs, body_str.as_deref())?;
        if resp.status == 401 && is_get && !refreshed_401 {
            refreshed_401 = true;
            grant = refresh_and_save(
                host,
                account,
                purpose,
                &key,
                &grant,
                Some(&grant.access_token),
                google_client.as_ref(),
                overrides,
                &check_current,
            )?;
            continue;
        }
        if resp.status == 401 {
            return Err(
                ApiError::new("needs_auth", "Sign in again to reconnect this feature.")
                    .with_status(401),
            );
        }
        if resp.status == 403 {
            return Err(ApiError::new(
                "scope_missing",
                "This feature does not have the required provider permissions.",
            )
            .with_status(403));
        }
        if resp.status == 404 {
            return Err(ApiError::new("not-found", "Provider resource not found.").with_status(404));
        }
        if resp.status == 429 {
            return Err(ApiError::new(
                "rate_limit",
                "The provider is rate limiting requests. Try again shortly.",
            )
            .with_status(429)
            .retryable(true));
        }
        if !(200..300).contains(&resp.status) {
            return Err(ApiError::new(
                "provider",
                &format!("Provider returned HTTP {}", resp.status),
            )
            .with_status(resp.status)
            .retryable(resp.status >= 500 || resp.status == 408));
        }
        if resp.body.trim().is_empty() {
            return Ok(Value::Null);
        }
        return serde_json::from_str(&resp.body).map_err(|_| {
            ApiError::new("provider", "Provider returned invalid JSON.").with_status(resp.status)
        });
    }
}

type OAuthRefreshLockMap = Mutex<HashMap<(String, String), Arc<Mutex<()>>>>;

static OAUTH_REFRESH_LOCKS: LazyLock<OAuthRefreshLockMap> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn acquire_oauth_refresh_lock(account_id: &str, secret_key: &str) -> Arc<Mutex<()>> {
    let mut map = OAUTH_REFRESH_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        map.entry((account_id.to_owned(), secret_key.to_owned()))
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

#[allow(clippy::too_many_arguments)]
fn refresh_and_save(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    purpose: &str,
    key: &str,
    grant: &StoredGrant,
    failed_access_token: Option<&str>,
    google_client: Option<&(String, String)>,
    overrides: &TestLoopbackEndpoints,
    check_current: &impl Fn(&dyn SpokeHost) -> Result<(), ApiError>,
) -> Result<StoredGrant, ApiError> {
    let lock = acquire_oauth_refresh_lock(&account.id, key);
    let _refresh_guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = now_ms(overrides);
    let active_grant = match host.read_secret(key) {
        Ok(Some(raw)) => match serde_json::from_str::<StoredGrant>(&raw) {
            Ok(latest) => {
                let already_fresh = match failed_access_token {
                    Some(stale) => latest.access_token != stale && !latest.access_token.is_empty(),
                    None => !latest.needs_refresh(now) && !latest.access_token.is_empty(),
                };
                if already_fresh {
                    return Ok(latest);
                }
                latest
            }
            Err(_) => grant.clone(),
        },
        _ => grant.clone(),
    };
    if active_grant.refresh_token.is_empty() {
        return Err(ApiError::new(
            "needs_auth",
            "Sign in again to reconnect this feature.",
        ));
    }

    let provider = account.provider();
    let token_url = if let Some(port) = overrides.token_port {
        format!("http://127.0.0.1:{port}/token")
    } else if provider == "google" {
        "https://oauth2.googleapis.com/token".to_owned()
    } else {
        "https://login.microsoftonline.com/common/oauth2/v2.0/token".to_owned()
    };

    let mut form_pairs: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", &active_grant.refresh_token),
    ];
    if let Some((cid, csec)) = google_client {
        form_pairs.push(("client_id", cid));
        if !csec.is_empty() {
            form_pairs.push(("client_secret", csec));
        }
    } else if provider == "microsoft" {
        form_pairs.push(("client_id", MICROSOFT_CLIENT_ID));
        if !active_grant.granted_scopes.is_empty() {
            form_pairs.push(("scope", &active_grant.granted_scopes));
        }
    }
    let body = form_encode(&form_pairs);
    let resp = http_request_with_host(
        Some(host),
        &token_url,
        "POST",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&body),
    )?;
    check_current(host)?;
    let parsed: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    if !(200..300).contains(&resp.status) {
        let code = parsed["error"].as_str().unwrap_or("");
        if matches!(
            code,
            "invalid_grant" | "interaction_required" | "login_required" | "consent_required"
        ) {
            return Err(
                ApiError::new("needs_auth", "Sign in again to reconnect this feature.")
                    .with_status(resp.status),
            );
        }
        return Err(
            ApiError::new("oauth", "Could not refresh OAuth access token.")
                .with_status(resp.status)
                .retryable(resp.status >= 500 || resp.status == 429 || resp.status == 408),
        );
    }
    let new_access = parsed["access_token"].as_str().unwrap_or("").to_owned();
    if new_access.is_empty() {
        return Err(ApiError::new(
            "oauth",
            "Could not refresh OAuth access token.",
        ));
    }
    let new_refresh = parsed["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or_else(|| active_grant.refresh_token.clone(), ToOwned::to_owned);
    let expires_in = parsed["expires_in"].as_i64().unwrap_or(3600).max(1);
    let granted_scopes = parsed["scope"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or_else(|| active_grant.granted_scopes.clone(), ToOwned::to_owned);
    if !has_purpose_scopes(&granted_scopes, provider, purpose) {
        return Err(ApiError::new(
            "scope_missing",
            "The refreshed token is missing permissions. Enable this feature again.",
        ));
    }
    let updated = StoredGrant {
        provider: provider.to_owned(),
        purpose: active_grant.purpose.clone(),
        access_token: new_access,
        refresh_token: new_refresh,
        expires_at: now.saturating_add(expires_in.saturating_mul(1000)),
        expires_at_ms: now.saturating_add(expires_in.saturating_mul(1000)),
        granted_scopes,
        requested_scopes: active_grant.requested_scopes.clone(),
        google_client_id: active_grant.google_client_id.clone(),
    };
    let serialized = serde_json::to_string(&updated)
        .map_err(|_| ApiError::new("keychain", "Could not serialize refreshed OAuth grant."))?;
    host.write_secret(key, &serialized)
        .map_err(|_| ApiError::new("keychain", "Could not save refreshed OAuth grant."))?;
    Ok(updated)
}

pub fn run_managesieve(
    account: &AccountRow,
    password: &str,
    op: confirmed_writes::ManageSieveOp<'_>,
) -> Result<confirmed_writes::ManageSieveSnapshot, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let login = if account.username.is_empty() {
        &account.email
    } else {
        &account.username
    };
    if login.len() > 254 || password.len() > 4096 || password.is_empty() {
        return Err(ApiError::new(
            "invalid",
            "This mailbox has no password Morrow can use for a vacation script. Morrow will not send local automatic replies.",
        ));
    }
    let auth_plain = encode_base64(format!("\0{login}\0{password}").as_bytes());
    let (host, port, allow_loopback) = if let Some(sieve_port) = overrides.sieve_port {
        ("127.0.0.1", sieve_port, true)
    } else {
        (
            account.imap_host.as_str(),
            confirmed_writes::DEFAULT_MANAGESIEVE_PORT,
            false,
        )
    };
    let result = if allow_loopback {
        confirmed_writes::execute_managesieve_snapshot(host, port, true, &auth_plain, op, Ok)
    } else {
        confirmed_writes::execute_managesieve_snapshot(
            host,
            port,
            false,
            &auth_plain,
            op,
            |stream| confirmed_writes::upgrade_starttls_tls(stream, host),
        )
    };
    result.map_err(|e| {
        let code = match e.code {
            "sieve_active_conflict" => "conflict",
            "managesieve_auth_failed" => "scope_missing",
            _ if e.status == 409 => "conflict",
            _ if e.status == 403 => "scope_missing",
            _ => "provider",
        };
        ApiError::new(code, e.message).with_status(e.status)
    })
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    pub(crate) static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct LocalRulesHost {
        dir: std::path::PathBuf,
        secrets: Arc<Mutex<HashMap<String, String>>>,
    }

    impl morrow_ipc_dispatcher::spoke::SpokeHost for LocalRulesHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn window(&self) -> morrow_ipc_dispatcher::Window {
            morrow_ipc_dispatcher::Window::Main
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
        fn list_accounts(&self) -> Result<Value, String> {
            Ok(Value::Array(Vec::new()))
        }
        fn open_external_url(&mut self, _url: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn chunked_utf8_split_and_nofollow_oauth_file_guards() {
        // Multi-byte UTF-8 ("世" = E4 B8 96) split across chunk boundaries must decode without panic.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n\xe4\xb8\r\n2\r\n\x96!\r\n0\r\n\r\n";
        let resp = parse_http_bytes(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, "世!");

        // Truncated chunk fails closed.
        let bad = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\nabc\r\n";
        assert!(parse_http_bytes(bad).is_err());

        // Missing terminating 0\r\n chunk or missing \r\n after chunk data must fail closed (retryable).
        for truncated in [
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0".as_slice(),
        ] {
            let err = parse_http_bytes(truncated).unwrap_err();
            assert_eq!(err.code, "provider");
            assert!(err.retryable, "truncated chunked response must be retryable");
        }
        let bad_framing =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}XX0\r\n\r\n";
        assert!(parse_http_bytes(bad_framing).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("morrow-b42-net-{nanos}"));
            std::fs::create_dir_all(&dir).unwrap();
            let real = dir.join("real.json");
            std::fs::write(&real, br#"{"installed":{"client_id":"a.apps.googleusercontent.com","client_secret":"s"}}"#).unwrap();
            symlink(&real, dir.join("google-oauth.json")).unwrap();
            assert!(load_google_client(Some(&dir)).is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn api_json_distinguishes_401_needs_auth_from_403_scope_missing_and_single_flights_refresh() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2s1-rules-net-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let api_mode = Arc::new(AtomicUsize::new(0)); // 0 => 401 always, 1 => 403, 2 => 200
        let token_hits = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let api_mode_srv = Arc::clone(&api_mode);
        let hits_srv = Arc::clone(&token_hits);
        let stop_srv = Arc::clone(&stop);

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 2048];
                let mut hdr_end = 0usize;
                while let Ok(n) = tcp.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        hdr_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw[..hdr_end]);
                let clen = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < hdr_end + clen {
                    let Ok(n) = tcp.read(&mut tmp) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                }
                let req = String::from_utf8_lossy(&raw);
                if req.starts_with("POST /token") {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    let body = r#"{"access_token":"ms-at-refreshed","refresh_token":"ms-rt-rotated","expires_in":3600,"scope":"MailboxSettings.ReadWrite Mail.Read offline_access"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tcp.write_all(resp.as_bytes());
                } else {
                    let (status, reason, body) = match api_mode_srv.load(Ordering::SeqCst) {
                        0 => (401, "Unauthorized", r#"{"error":"unauthorized"}"#),
                        1 => (403, "Forbidden", r#"{"error":"insufficientPermissions"}"#),
                        _ => (200, "OK", r#"{"ok":true}"#),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tcp.write_all(resp.as_bytes());
                }
                let _ = tcp.flush();
                let _ = tcp.shutdown(std::net::Shutdown::Write);
            }
        });

        let account = AccountRow {
            id: "acct-rules-net".to_owned(),
            email: "u@contoso.test".to_owned(),
            username: "u@contoso.test".to_owned(),
            profile: "outlook".to_owned(),
            auth_kind: "oauth2".to_owned(),
            mail_transport: "imap".to_owned(),
            imap_host: "127.0.0.1".to_owned(),
            imap_port: 993,
            imap_tls: true,
            created_at: 1000,
            gmail_generation: None,
        };
        let secrets = Arc::new(Mutex::new(HashMap::new()));
        let key = "acct-rules-net:rules".to_owned();
        let grant = StoredGrant {
            provider: "microsoft".to_owned(),
            purpose: "rules".to_owned(),
            access_token: "ms-at-init".to_owned(),
            refresh_token: "ms-rt-init".to_owned(),
            expires_at: 9_999_999_999_999,
            expires_at_ms: 9_999_999_999_999,
            granted_scopes: "MailboxSettings.ReadWrite Mail.Read offline_access".to_owned(),
            requested_scopes: "MailboxSettings.ReadWrite Mail.Read offline_access".to_owned(),
            google_client_id: None,
        };
        secrets
            .lock()
            .unwrap()
            .insert(key.clone(), serde_json::to_string(&grant).unwrap());
        let mut host = LocalRulesHost {
            dir: dir.clone(),
            secrets: Arc::clone(&secrets),
        };
        let url = format!("http://127.0.0.1:{port}/v1.0/me/mailFolders");

        let overrides = TestLoopbackEndpoints {
            token_port: Some(port),
            now_ms: Some(1_000_000),
            ..Default::default()
        };

        // 1. 401 -> needs_auth (both POST and GET after 1x refresh retry)
        api_mode.store(0, Ordering::SeqCst);
        let err_post_401 = api_json_with_overrides(
            &mut host,
            &account,
            "rules",
            &url,
            "POST",
            Some(&Value::Null),
            &overrides,
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err_post_401.code, "needs_auth");
        assert_eq!(err_post_401.status, 401);

        let err_get_401 = api_json_with_overrides(
            &mut host,
            &account,
            "rules",
            &url,
            "GET",
            None,
            &overrides,
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err_get_401.code, "needs_auth");
        assert_eq!(err_get_401.status, 401);

        // 2. 403 -> scope_missing
        api_mode.store(1, Ordering::SeqCst);
        let err_403 = api_json_with_overrides(
            &mut host,
            &account,
            "rules",
            &url,
            "GET",
            None,
            &overrides,
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err_403.code, "scope_missing");
        assert_eq!(err_403.status, 403);

        // 3. 4 concurrent refresh_and_save calls single-flight through /token once
        token_hits.store(0, Ordering::SeqCst);
        let stale = StoredGrant {
            access_token: "stale".to_owned(),
            refresh_token: "ms-rt-init".to_owned(),
            expires_at: 1,
            expires_at_ms: 1,
            ..grant.clone()
        };
        secrets
            .lock()
            .unwrap()
            .insert(key.clone(), serde_json::to_string(&stale).unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let d = dir.clone();
            let s = Arc::clone(&secrets);
            let k = key.clone();
            let a = account.clone();
            let g = stale.clone();
            let ov = overrides.clone();
            let br = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let mut h = LocalRulesHost { dir: d, secrets: s };
                br.wait();
                refresh_and_save(&mut h, &a, "rules", &k, &g, None, None, &ov, &|_| Ok(()))
                    .unwrap()
                    .access_token
            }));
        }
        for t in threads {
            assert_eq!(t.join().unwrap(), "ms-at-refreshed");
        }
        assert_eq!(token_hits.load(Ordering::SeqCst), 1);

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_request_rejects_request_splitting_in_url_method_and_headers() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });

        let split_url =
            format!("http://127.0.0.1:{port}/v1.0/me/rules HTTP/1.1\r\nX-Injected: 1\r\n\r\n");
        let err_url = http_request(&split_url, "DELETE", &[], None).unwrap_err();
        assert_eq!(err_url.code, "invalid");

        let ok_url = format!("http://127.0.0.1:{port}/v1.0/me/rules");
        let err_method = http_request(&ok_url, "DELETE /evil HTTP/1.1\r\n", &[], None).unwrap_err();
        assert_eq!(err_method.code, "invalid");

        let err_hdr =
            http_request(&ok_url, "GET", &[("X-Test", "ok\r\nEvil: 1")], None).unwrap_err();
        assert_eq!(err_hdr.code, "invalid");

        let err_https = http_request(
            "https://graph.microsoft.com/v1.0/me/rules HTTP/1.1\r\nX-Evil: 1",
            "GET",
            &[],
            None,
        )
        .unwrap_err();
        assert_eq!(err_https.code, "invalid");

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn test_loopback_endpoints_parse_raw_handles_valid_and_invalid_json() {
        let parsed = TestLoopbackEndpoints::parse_raw(Some(r#"{"gmailPort":8080,"sievePort":4190}"#));
        assert_eq!(parsed.gmail_port, Some(8080));
        assert_eq!(parsed.sieve_port, Some(4190));
        assert_eq!(parsed.graph_port, None);
        assert_eq!(TestLoopbackEndpoints::parse_raw(Some("{bad")).gmail_port, None);
        assert_eq!(TestLoopbackEndpoints::parse_raw(None).sieve_port, None);
    }

    #[test]
    fn w7_net_caches_tls_config_and_runtime_and_bounds_dns_lookup() {
        let cfg1 = shared_tls_config().expect("tls config should initialize");
        let cfg2 = shared_tls_config().expect("tls config should be cached");
        assert!(Arc::ptr_eq(&cfg1, &cfg2));

        let h1 = shared_http_reactor().expect("http reactor should initialize");
        let h2 = shared_http_reactor().expect("http reactor should be cached");
        assert!(std::ptr::eq(h1, h2));

        let resolved = run_http_future(resolve_host_with_timeout("127.0.0.1", 443, HTTP_TIMEOUT))
            .expect("numeric loopback host should resolve");
        assert_eq!(resolved, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 443))]);

        let err = run_http_future(resolve_host_with_timeout(
            "nonexistent.invalid",
            443,
            Duration::from_nanos(1),
        ))
        .expect_err("zero/tiny timeout or invalid host must fail closed");
        assert_eq!(err.code, "provider");
        assert!(err.retryable);
    }

    #[test]
    fn w18_repro_nested_tokio_content_length_ipv6_and_profile_dir_symlink() {
        // 1. Nested Tokio runtime must not panic when calling https http_request or run_http_future.
        let outer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let nested_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            outer.block_on(async {
                let addrs = run_http_future(resolve_host_with_timeout(
                    "127.0.0.1",
                    443,
                    HTTP_TIMEOUT,
                ))
                .expect("run_http_future inside outer Tokio runtime must succeed");
                assert_eq!(addrs, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 443))]);
                http_request("https://127.0.0.1:1/test", "GET", &[], None)
            })
        }));
        assert!(
            nested_res.is_ok(),
            "http_request inside outer Tokio runtime must not panic"
        );

        // 2. Multi-IP failover: closed port first, live loopback listener second.
        let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let live = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let live_addr = live.local_addr().unwrap();
        let stream = run_http_future(async move {
            connect_any_with_timeout(&[closed_addr, live_addr], Duration::from_secs(5)).await
        })
        .expect("connect_any_with_timeout must fail over to second reachable address");
        assert_eq!(stream.peer_addr().unwrap(), live_addr);

        // 3. Authority parsing: bracketed IPv6, zone ID rejection, and non-443 Host: host:port.
        assert_eq!(
            parse_https_authority("graph.microsoft.com").unwrap(),
            (
                "graph.microsoft.com".to_owned(),
                443,
                "graph.microsoft.com".to_owned()
            )
        );
        assert_eq!(
            parse_https_authority("example.test:8443").unwrap(),
            (
                "example.test".to_owned(),
                8443,
                "example.test:8443".to_owned()
            )
        );
        assert_eq!(
            parse_https_authority("[::1]").unwrap(),
            ("::1".to_owned(), 443, "[::1]".to_owned())
        );
        assert_eq!(
            parse_https_authority("[::1]:8443").unwrap(),
            ("::1".to_owned(), 8443, "[::1]:8443".to_owned())
        );
        assert!(parse_https_authority("[fe80::1%eth0]:443").is_err());
        assert!(parse_https_authority("[::1]:0").is_err());

        let ipv6_err = http_request("https://[::1]:1/v1", "GET", &[], None).unwrap_err();
        assert_ne!(
            ipv6_err.message, "Invalid provider port.",
            "bracketed IPv6 authority should parse cleanly"
        );

        // 4. Content-Length truncation, conflict, invalid value, exact slicing & TE token parsing.
        let trunc = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"partial";
        let err = parse_http_bytes(trunc).expect_err("truncated body must error");
        assert_eq!(err.code, "provider");
        assert_eq!(err.message, "Truncated HTTP response body.");
        assert!(err.retryable);

        let conflict =
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{}";
        let err_conflict = parse_http_bytes(conflict).expect_err("conflicting CL must error");
        assert!(!err_conflict.retryable);

        let invalid_cl = b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n{}";
        assert!(!parse_http_bytes(invalid_cl).unwrap_err().retryable);

        let exact_slice = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}TRAILING";
        let sliced = parse_http_bytes(exact_slice).expect("matching duplicate CL should slice");
        assert_eq!(sliced.body, "{}");

        let not_chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: notchunked\r\nContent-Length: 2\r\n\r\n{}";
        let ok = parse_http_bytes(not_chunked).expect("notchunked should not invoke chunk decoder");
        assert_eq!(ok.body, "{}");

        let multi_te =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        let te_ok = parse_http_bytes(multi_te).expect("comma-separated chunked token must decode");
        assert_eq!(te_ok.body, "{}");

        // 5. Symlinked profile_dir must be rejected by load_google_client.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir().join(format!("morrow-w18-prof-{nanos}"));
            let real_dir = base.join("real");
            let link_dir = base.join("link");
            std::fs::create_dir_all(&real_dir).unwrap();
            std::fs::write(
                real_dir.join("google-oauth.json"),
                br#"{"installed":{"client_id":"a.apps.googleusercontent.com","client_secret":"s"}}"#,
            )
            .unwrap();
            symlink(&real_dir, &link_dir).unwrap();
            assert!(
                load_google_client(Some(&link_dir)).is_err(),
                "symlinked profile_dir must be rejected"
            );
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}
