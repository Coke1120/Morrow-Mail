use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read as _, Write as _},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

fn shared_runtime_handle() -> Result<&'static tokio::runtime::Handle, ApiError> {
    static HANDLE: OnceLock<Result<tokio::runtime::Handle, ()>> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Result<tokio::runtime::Handle, ()>>(1);
            let spawn_res = std::thread::Builder::new()
                .name("morrow-calendar-http-reactor".to_owned())
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => {
                            let handle = rt.handle().clone();
                            let _ = tx.send(Ok(handle));
                            rt.block_on(std::future::pending::<()>());
                        }
                        Err(_) => {
                            let _ = tx.send(Err(()));
                        }
                    }
                });
            if spawn_res.is_err() {
                return Err(());
            }
            rx.recv().unwrap_or(Err(()))
        })
        .as_ref()
        .map_err(|_| ApiError::new("provider", "Could not initialize async HTTP runtime."))
}

pub fn block_on<F>(fut: F) -> Result<F::Output, ApiError>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handle = shared_runtime_handle()?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv()
        .map_err(|_| ApiError::new("provider", "Async HTTP task terminated unexpectedly."))
}

pub const MICROSOFT_CLIENT_ID: &str =
    include_str!("../../../shared/microsoft-client-id.txt").trim_ascii();

pub const GOOGLE_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";
pub const MICROSOFT_AUTHORIZE_URL: &str =
    "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
pub const MICROSOFT_TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
pub const MICROSOFT_PROFILE_URL: &str =
    "https://graph.microsoft.com/v1.0/me?$select=mail,userPrincipalName";

pub const SCOPES_GOOGLE: &str =
    "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic";
pub const SCOPES_MICROSOFT: &str =
    "openid profile email offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send";
pub const ORGANIZE_SCOPES_GOOGLE: &str =
    "openid email https://www.googleapis.com/auth/gmail.modify";
pub const ORGANIZE_SCOPES_MICROSOFT: &str = "offline_access User.Read Mail.ReadWrite Mail.Send";
pub const CALENDAR_SCOPES_GOOGLE: &str =
    "openid email https://www.googleapis.com/auth/calendar.calendarlist.readonly https://www.googleapis.com/auth/calendar.events";
pub const CALENDAR_SCOPES_MICROSOFT: &str = "offline_access User.Read Calendars.ReadWrite";
pub const RULES_SCOPES_GOOGLE: &str =
    "openid email https://www.googleapis.com/auth/gmail.settings.basic https://www.googleapis.com/auth/gmail.modify";
pub const RULES_SCOPES_MICROSOFT: &str =
    "offline_access User.Read MailboxSettings.ReadWrite Mail.Read";
pub const VACATION_SCOPES_GOOGLE: &str =
    "openid email https://www.googleapis.com/auth/gmail.settings.basic";
pub const VACATION_SCOPES_MICROSOFT: &str = "offline_access User.Read MailboxSettings.ReadWrite";
pub const BUNDLE_SCOPES_GOOGLE: &str =
    "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic";
pub const BUNDLE_SCOPES_MICROSOFT: &str =
    "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite MailboxSettings.ReadWrite Mail.Read";

const API_PURPOSES: [&str; 4] = ["organize", "calendar", "rules", "vacation"];
const EXPIRY_MARGIN_MS: i64 = 60_000;
const GOOGLE_OAUTH_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Google,
    Microsoft,
    Imap,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Microsoft => "microsoft",
            Self::Imap => "imap",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountRow {
    pub id: String,
    pub email: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default = "default_auth_kind")]
    pub auth_kind: String,
    #[serde(default = "default_mail_transport")]
    pub mail_transport: String,
    #[serde(default)]
    pub gmail_generation: Option<i64>,
    #[serde(default)]
    pub imap_host: String,
    #[serde(default)]
    pub smtp_host: String,
    #[serde(default)]
    pub created_at: i64,
}

fn default_auth_kind() -> String {
    "password".to_owned()
}

fn default_mail_transport() -> String {
    "imap".to_owned()
}

impl AccountRow {
    pub fn connection_key(&self) -> String {
        json!([
            self.id,
            self.created_at,
            self.email,
            self.username,
            self.profile,
            self.auth_kind,
            self.mail_transport,
            self.gmail_generation,
            self.imap_host,
            self.smtp_host,
        ])
        .to_string()
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub status: u16,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: redact_public_message(&message.into()),
            status: 0,
            retryable: false,
            retry_after_ms: None,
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

    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    pub fn to_envelope(&self) -> Value {
        let mut err = serde_json::Map::new();
        err.insert("code".to_owned(), json!(self.code));
        err.insert("message".to_owned(), json!(self.message));
        err.insert("status".to_owned(), json!(self.status));
        err.insert("retryable".to_owned(), json!(self.retryable));
        if let Some(ms) = self.retry_after_ms {
            err.insert("retryAfterMs".to_owned(), json!(ms));
        }
        json!({ "success": false, "error": Value::Object(err) })
    }
}

pub fn ok_envelope(data: Value) -> Value {
    json!({ "success": true, "data": data })
}

pub fn redact_public_message(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("client_secret")
        || lower.contains("refresh_token")
        || lower.contains("access_token")
        || lower.contains("ya29.")
        || lower.contains("bearer ")
    {
        return "The provider rejected the request.".to_owned();
    }
    raw.chars().take(300).collect()
}

#[derive(Debug, Clone)]
pub struct GoogleClientCredentials {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Debug, Clone)]
pub struct GoogleOauthStatus {
    pub ready: bool,
    pub source: &'static str,
    pub imported: bool,
}

#[derive(Debug, Clone)]
pub struct OAuthEndpoints {
    pub google_authorize: String,
    pub google_token: String,
    pub google_userinfo: String,
    pub microsoft_authorize: String,
    pub microsoft_token: String,
    pub microsoft_profile: String,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            google_authorize: GOOGLE_AUTHORIZE_URL.to_owned(),
            google_token: GOOGLE_TOKEN_URL.to_owned(),
            google_userinfo: GOOGLE_USERINFO_URL.to_owned(),
            microsoft_authorize: MICROSOFT_AUTHORIZE_URL.to_owned(),
            microsoft_token: MICROSOFT_TOKEN_URL.to_owned(),
            microsoft_profile: MICROSOFT_PROFILE_URL.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantRecord {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default)]
    pub granted_scopes: String,
    #[serde(default)]
    pub requested_scopes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_client_id: Option<String>,
}

#[derive(Debug, Clone)]
struct RatePause {
    account_id: String,
    secret_key: String,
    until_ms: u64,
}

fn rate_pauses() -> &'static Mutex<HashMap<String, RatePause>> {
    static PAUSES: OnceLock<Mutex<HashMap<String, RatePause>>> = OnceLock::new();
    PAUSES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn google_oauth_lock() -> &'static Mutex<bool> {
    static LOCK: OnceLock<Mutex<bool>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(false))
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub fn provider_key(raw: &str) -> Option<Provider> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "gmail" | "google" => Some(Provider::Google),
        "outlook" | "microsoft" | "office365" => Some(Provider::Microsoft),
        _ => None,
    }
}

pub fn provider_of(account: &AccountRow) -> Provider {
    provider_key(&account.profile).unwrap_or(Provider::Imap)
}

pub fn same_email(left: &str, right: &str) -> bool {
    left.trim().eq_ignore_ascii_case(right.trim())
}

pub fn parse_google_desktop_json(raw: &str) -> Result<GoogleClientCredentials, ApiError> {
    let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|_| {
        ApiError::new(
            "invalid_google_oauth",
            "Google Desktop OAuth JSON could not be read.",
        )
    })?;
    let Some(obj) = value.as_object() else {
        return Err(ApiError::new(
            "invalid_google_oauth",
            "That file is not a Google Desktop OAuth client JSON.",
        ));
    };
    if obj
        .get("web")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
    {
        return Err(ApiError::new(
            "invalid_google_oauth",
            "Use a Google Desktop OAuth client JSON (installed), not a web client.",
        ));
    }
    let installed = obj
        .get("installed")
        .and_then(Value::as_object)
        .unwrap_or(obj);
    let client_id = installed
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let client_secret = installed
        .get("client_secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !client_id.ends_with(".apps.googleusercontent.com") || client_secret.is_empty() {
        return Err(ApiError::new(
            "invalid_google_oauth",
            "Google Desktop OAuth JSON is missing client_id or client_secret.",
        ));
    }
    Ok(GoogleClientCredentials {
        client_id: client_id.to_owned(),
        client_secret: client_secret.to_owned(),
    })
}

const MAX_GOOGLE_OAUTH_FILE_BYTES: usize = 64 * 1024;
const MAX_OAUTH_HTTP_BODY_BYTES: usize = 1024 * 1024;
const MAX_CALLBACK_REQUEST_LINE_BYTES: usize = 8 * 1024;
const MAX_CALLBACK_HEADER_LINES: usize = 64;
const MAX_CALLBACK_HEADERS_BYTES: usize = 16 * 1024;
const MAX_CALLBACK_REJECTED_REQUESTS: usize = 64;
const CALLBACK_SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(1);
const CALLBACK_CONN_BUDGET: Duration = Duration::from_secs(2);

pub(crate) enum BoundedBodyError {
    TooLarge,
    Transport,
}

/// Streams a `reqwest::Response` in chunks while enforcing `max_bytes` before allocation.
pub(crate) async fn read_bounded_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedBodyError> {
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(BoundedBodyError::TooLarge);
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| BoundedBodyError::Transport)?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BoundedBodyError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn is_regular_non_link_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() > MAX_GOOGLE_OAUTH_FILE_BYTES as u64
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return false;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
    }
    true
}

/// Reads a small regular config file without following symlinks, junctions, or hardlinks (`nlink == 1`).
fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let lmeta = fs::symlink_metadata(path)?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() || lmeta.len() > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OAuth config must be a bounded regular file.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if lmeta.nlink() != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "OAuth config must not have multiple hardlinks.",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (lmeta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "OAuth config must not be a reparse point.",
            ));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(target_os = "macos")]
        opts.custom_flags(0x0100); // O_NOFOLLOW
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        opts.custom_flags(0o400000); // O_NOFOLLOW
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        opts.custom_flags(0o100000); // O_NOFOLLOW
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() || fmeta.len() > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OAuth config must be a bounded regular file.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() || fmeta.nlink() != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "OAuth config changed or has multiple hardlinks.",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (fmeta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "OAuth config must not be a reparse point.",
            ));
        }
    }

    let mut buf = Vec::with_capacity((fmeta.len() as usize).min(max_bytes));
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OAuth config exceeded size limit.",
        ));
    }
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BundledOauthCandidate {
    anchor: PathBuf,
    path: PathBuf,
}

fn is_real_non_symlink_dir(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if (meta.file_attributes() & 0x0400) != 0 {
            return false;
        }
    }
    meta.is_dir() && !meta.file_type().is_symlink()
}

fn is_safe_bundled_candidate(candidate: &BundledOauthCandidate) -> bool {
    let Some(parent_dir) = candidate.path.parent() else {
        return false;
    };
    let Ok(rel_parent) = parent_dir.strip_prefix(&candidate.anchor) else {
        return false;
    };
    if !is_real_non_symlink_dir(&candidate.anchor) {
        return false;
    }
    let mut cur = candidate.anchor.clone();
    for comp in rel_parent.components() {
        let std::path::Component::Normal(part) = comp else {
            return false;
        };
        cur.push(part);
        if !is_real_non_symlink_dir(&cur) {
            return false;
        }
    }
    true
}

fn bundled_google_oauth_candidates_from_exe(exe: &Path) -> Vec<BundledOauthCandidate> {
    let mut out = Vec::new();
    let Some(exe_dir) = exe.parent() else {
        return out;
    };
    if exe_dir.ends_with("Contents/MacOS") {
        if let Some(contents_dir) = exe_dir.parent() {
            let res_dir = contents_dir.join("Resources");
            out.push(BundledOauthCandidate {
                anchor: contents_dir.to_path_buf(),
                path: res_dir.join("resources").join("google-oauth.json"),
            });
            out.push(BundledOauthCandidate {
                anchor: contents_dir.to_path_buf(),
                path: res_dir.join("google-oauth.json"),
            });
        }
    }
    out.push(BundledOauthCandidate {
        anchor: exe_dir.to_path_buf(),
        path: exe_dir
            .join("app")
            .join("resources")
            .join("google-oauth.json"),
    });
    out.push(BundledOauthCandidate {
        anchor: exe_dir.to_path_buf(),
        path: exe_dir.join("resources").join("google-oauth.json"),
    });
    if exe_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| matches!(n, "debug" | "release"))
    {
        if let Some(repo_root) = exe_dir
            .parent()
            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("target"))
            .and_then(|p| p.parent())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| matches!(n, "desktop-macos" | "desktop-windows"))
            })
            .and_then(|p| p.parent())
            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("rust"))
            .and_then(|p| p.parent())
        {
            out.push(BundledOauthCandidate {
                anchor: repo_root.to_path_buf(),
                path: repo_root.join("resources").join("google-oauth.json"),
            });
        }
    }
    out
}

fn bundled_google_oauth_candidates() -> Vec<BundledOauthCandidate> {
    std::env::current_exe()
        .ok()
        .map(|exe| bundled_google_oauth_candidates_from_exe(&exe))
        .unwrap_or_default()
}

fn locate_google_client_from_sources(
    env_file: Option<&str>,
    env_json: Option<&str>,
    profile_dir: Option<&Path>,
    bundled_candidates: &[BundledOauthCandidate],
) -> Option<(&'static str, Result<GoogleClientCredentials, ()>)> {
    if let Some(trimmed) = env_file.map(str::trim).filter(|s| !s.is_empty()) {
        return Some((
            "env",
            read_bounded_regular_file(Path::new(trimmed), MAX_GOOGLE_OAUTH_FILE_BYTES)
                .map_err(|_| ())
                .and_then(|raw| parse_google_desktop_json(&raw).map_err(|_| ())),
        ));
    }
    if let Some(trimmed) = env_json.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(("env", parse_google_desktop_json(trimmed).map_err(|_| ())));
    }
    if let Some(dir) = profile_dir {
        let path = dir.join("google-oauth.json");
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Some(("imported", Err(()))),
            Ok(_) => {
                return Some((
                    "imported",
                    read_bounded_regular_file(&path, MAX_GOOGLE_OAUTH_FILE_BYTES)
                        .map_err(|_| ())
                        .and_then(|raw| parse_google_desktop_json(&raw).map_err(|_| ())),
                ));
            }
        }
    }
    for candidate in bundled_candidates {
        match fs::symlink_metadata(&candidate.path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Some(("bundled", Err(()))),
            Ok(_) => {
                if !is_safe_bundled_candidate(candidate) {
                    return Some(("bundled", Err(())));
                }
                return Some((
                    "bundled",
                    read_bounded_regular_file(&candidate.path, MAX_GOOGLE_OAUTH_FILE_BYTES)
                        .map_err(|_| ())
                        .and_then(|raw| parse_google_desktop_json(&raw).map_err(|_| ())),
                ));
            }
        }
    }
    None
}

fn locate_google_client_with_bundled(
    profile_dir: Option<&Path>,
    bundled_candidates: &[BundledOauthCandidate],
) -> Option<(&'static str, Result<GoogleClientCredentials, ()>)> {
    let env_file = std::env::var("MORROW_GOOGLE_OAUTH_FILE")
        .ok()
        .and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
    let env_json = ["MORROW_GOOGLE_OAUTH_JSON", "GOOGLE_DESKTOP_OAUTH_JSON"]
        .into_iter()
        .find_map(|var| {
            std::env::var(var).ok().and_then(|s| {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
        });
    locate_google_client_from_sources(
        env_file.as_deref(),
        env_json.as_deref(),
        profile_dir,
        bundled_candidates,
    )
}

fn load_google_client_with_bundled(
    profile_dir: Option<&Path>,
    bundled_candidates: &[BundledOauthCandidate],
) -> Option<GoogleClientCredentials> {
    locate_google_client_with_bundled(profile_dir, bundled_candidates).and_then(|(_, r)| r.ok())
}

pub fn load_google_client(profile_dir: Option<&Path>) -> Option<GoogleClientCredentials> {
    load_google_client_with_bundled(profile_dir, &bundled_google_oauth_candidates())
}

fn google_oauth_status_from_located(
    profile_dir: Option<&Path>,
    located: Option<(&'static str, Result<GoogleClientCredentials, ()>)>,
) -> GoogleOauthStatus {
    let imported = profile_dir
        .map(|dir| is_regular_non_link_file(&dir.join("google-oauth.json")))
        .unwrap_or(false);
    let (ready, source) = match located {
        None => (false, "none"),
        Some((src, Ok(_))) => (true, src),
        Some((_, Err(()))) => (false, "invalid"),
    };
    GoogleOauthStatus {
        ready,
        source,
        imported,
    }
}

fn google_oauth_status_with_bundled(
    profile_dir: Option<&Path>,
    bundled_candidates: &[BundledOauthCandidate],
) -> GoogleOauthStatus {
    google_oauth_status_from_located(
        profile_dir,
        locate_google_client_with_bundled(profile_dir, bundled_candidates),
    )
}

pub fn google_oauth_status(profile_dir: Option<&Path>) -> GoogleOauthStatus {
    google_oauth_status_with_bundled(profile_dir, &bundled_google_oauth_candidates())
}

pub fn google_grant_matches(grant: Option<&GrantRecord>, profile_dir: Option<&Path>) -> bool {
    let Some(grant) = grant else {
        return false;
    };
    let Some(grant_client_id) = grant.google_client_id.as_deref().filter(|s| !s.is_empty()) else {
        return false;
    };
    load_google_client(profile_dir).is_some_and(|client| client.client_id == grant_client_id)
}

pub fn require_google_grant_client(
    grant: Option<&GrantRecord>,
    profile_dir: Option<&Path>,
) -> Result<GoogleClientCredentials, ApiError> {
    let Some(client) = load_google_client(profile_dir) else {
        return Err(ApiError::new(
            "oauth_not_ready",
            "Google Desktop OAuth configuration is unavailable. Check the configured Desktop client and retry. Saved connections are retained.",
        )
        .retryable(true));
    };
    if grant
        .and_then(|g| g.google_client_id.as_deref())
        .is_some_and(|id| id == client.client_id)
    {
        return Ok(client);
    }
    Err(ApiError::new(
        "google_client_changed",
        "Google Desktop client changed or the saved grant has no client identity. Sign in again in Settings → Accounts; reauthorize Gmail and Google Calendar separately. Cached work is retained.",
    ))
}

pub fn decode_scope_text(value: &str) -> String {
    let mut text = value.trim().to_owned();
    for _ in 0..2 {
        if !text.contains(['%', '+']) {
            break;
        }
        let replaced = text.replace('+', "%20");
        match percent_decode_utf8(&replaced) {
            Some(next) if next != text => text = next.trim().to_owned(),
            _ => break,
        }
    }
    text
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn normalize_scope_token(scope: &str) -> String {
    let mut s = scope.trim().to_owned();
    let lower = s.to_ascii_lowercase();
    if lower == "imap.accessasuser.all" {
        s = "https://outlook.office.com/IMAP.AccessAsUser.All".to_owned();
    } else if lower == "smtp.send" {
        s = "https://outlook.office.com/SMTP.Send".to_owned();
    } else if let Some(rest) = strip_prefix_ci(&s, "https://graph.microsoft.com/") {
        s = rest.to_owned();
    } else if let Some(rest) = strip_prefix_ci(&s, "00000003-0000-0000-c000-000000000000/") {
        s = rest.to_owned();
    } else if s.eq_ignore_ascii_case("https://www.googleapis.com/auth/userinfo.email") {
        s = "email".to_owned();
    }
    s.trim_end_matches('/').to_ascii_lowercase()
}

fn strip_prefix_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        .then(|| value.get(prefix.len()..))
        .flatten()
}

fn scope_token_set(scopes: &str) -> HashSet<String> {
    decode_scope_text(scopes)
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(normalize_scope_token)
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn has_scopes(granted: &str, required: &str) -> bool {
    let tokens = scope_token_set(granted);
    decode_scope_text(required)
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .all(|scope| tokens.contains(&normalize_scope_token(scope)))
}

pub fn has_marker(granted: &str, provider: Provider, purpose: &str) -> bool {
    let marker = match (purpose, provider) {
        ("imap", Provider::Google) => "https://www.googleapis.com/auth/gmail.modify",
        ("imap", Provider::Microsoft) => "https://outlook.office.com/IMAP.AccessAsUser.All",
        ("organize", Provider::Google) => "https://www.googleapis.com/auth/gmail.modify",
        ("organize", Provider::Microsoft) => "Mail.ReadWrite",
        ("calendar", Provider::Google) => "https://www.googleapis.com/auth/calendar.events",
        ("calendar", Provider::Microsoft) => "Calendars.ReadWrite",
        ("rules", Provider::Google) => "https://www.googleapis.com/auth/gmail.settings.basic",
        ("rules", Provider::Microsoft) => "MailboxSettings.ReadWrite",
        ("vacation", Provider::Google) => "https://www.googleapis.com/auth/gmail.settings.basic",
        ("vacation", Provider::Microsoft) => "MailboxSettings.ReadWrite",
        _ => return false,
    };
    if provider == Provider::Google
        && matches!(purpose, "imap" | "organize")
        && has_scopes(granted, "https://mail.google.com/")
    {
        return true;
    }
    scope_token_set(granted).contains(&normalize_scope_token(marker))
}

pub fn scopes_for(provider: Provider, purpose: &str) -> &'static str {
    match (provider, purpose) {
        (Provider::Google, "bundle") => BUNDLE_SCOPES_GOOGLE,
        (Provider::Microsoft, "bundle") => BUNDLE_SCOPES_MICROSOFT,
        (Provider::Google, "calendar") => CALENDAR_SCOPES_GOOGLE,
        (Provider::Microsoft, "calendar") => CALENDAR_SCOPES_MICROSOFT,
        (Provider::Google, "rules") => RULES_SCOPES_GOOGLE,
        (Provider::Microsoft, "rules") => RULES_SCOPES_MICROSOFT,
        (Provider::Google, "vacation") => VACATION_SCOPES_GOOGLE,
        (Provider::Microsoft, "vacation") => VACATION_SCOPES_MICROSOFT,
        (Provider::Google, "organize") => ORGANIZE_SCOPES_GOOGLE,
        (Provider::Microsoft, "organize") => ORGANIZE_SCOPES_MICROSOFT,
        (Provider::Google, _) => SCOPES_GOOGLE,
        (Provider::Microsoft, _) => SCOPES_MICROSOFT,
        (Provider::Imap, _) => "",
    }
}

pub fn has_purpose_scopes(granted: &str, provider: Provider, purpose: &str) -> bool {
    match provider {
        Provider::Imap => false,
        Provider::Google => {
            if purpose == "bundle" {
                return ["organize", "rules", "vacation"]
                    .into_iter()
                    .all(|p| has_purpose_scopes(granted, provider, p));
            }
            if matches!(purpose, "imap" | "organize") {
                return has_marker(granted, provider, purpose);
            }
            if purpose == "rules" {
                return has_scopes(
                    granted,
                    "https://www.googleapis.com/auth/gmail.settings.basic",
                ) && (has_marker(granted, provider, "organize")
                    || has_scopes(granted, "https://www.googleapis.com/auth/gmail.labels"));
            }
            let required: Vec<&str> = scopes_for(provider, purpose)
                .split_whitespace()
                .filter(|s| !matches!(*s, "openid" | "email" | "offline_access" | "User.Read"))
                .collect();
            has_scopes(granted, &required.join(" "))
        }
        Provider::Microsoft => {
            if purpose == "bundle" {
                return API_PURPOSES
                    .into_iter()
                    .all(|p| has_purpose_scopes(granted, provider, p));
            }
            let mut required: Vec<&str> = scopes_for(provider, purpose)
                .split_whitespace()
                .filter(|s| !matches!(*s, "openid" | "email" | "offline_access" | "User.Read"))
                .collect();
            if purpose == "rules" && has_scopes(granted, "Mail.ReadWrite") {
                required.retain(|s| *s != "Mail.Read");
            }
            has_scopes(granted, &required.join(" "))
        }
    }
}

pub fn parse_grant(raw: Option<&str>) -> Option<GrantRecord> {
    let raw = raw?;
    if !raw.starts_with('{') {
        return None;
    }
    serde_json::from_str::<GrantRecord>(raw).ok()
}

pub fn secret_candidates(account: &AccountRow, purpose: &str) -> Vec<String> {
    if purpose == "imap" {
        return vec![account.id.clone()];
    }
    let provider = provider_of(account);
    if provider == Provider::Google && purpose == "calendar" {
        vec![
            format!("{}:calendar", account.id),
            format!("{}:bundle", account.id),
            account.id.clone(),
        ]
    } else if provider == Provider::Google && account.mail_transport == "gmail_api" {
        vec![
            account.id.clone(),
            format!("{}:bundle", account.id),
            format!("{}:{purpose}", account.id),
        ]
    } else {
        let mut out = vec![
            format!("{}:bundle", account.id),
            format!("{}:{purpose}", account.id),
        ];
        if provider == Provider::Google {
            out.push(account.id.clone());
        }
        out
    }
}

pub fn secret_key_for(
    account: &AccountRow,
    purpose: &str,
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<String, ApiError> {
    if purpose == "imap" {
        return Ok(account.id.clone());
    }
    let provider = provider_of(account);
    let candidates = secret_candidates(account, purpose);
    for key in &candidates {
        let raw = read_secret(key)
            .map_err(|_| ApiError::new("keychain", "Could not read saved permissions."))?;
        if let Some(grant) = parse_grant(raw.as_deref()) {
            if !grant.refresh_token.is_empty()
                && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
                && (provider != Provider::Google || google_grant_matches(Some(&grant), profile_dir))
            {
                return Ok(key.clone());
            }
        }
    }
    for key in &candidates {
        let raw = read_secret(key)
            .map_err(|_| ApiError::new("keychain", "Could not read saved permissions."))?;
        if let Some(grant) = parse_grant(raw.as_deref()) {
            if !grant.refresh_token.is_empty()
                && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
            {
                return Ok(key.clone());
            }
        }
    }
    Ok(format!("{}:{purpose}", account.id))
}

#[derive(Debug, Clone)]
pub struct GateVerdict {
    pub ok: bool,
    pub reason: String,
    pub provider: Provider,
    pub scopes: String,
    pub message: String,
}

fn gate_message(reason: &str, provider: Provider, purpose: &str, account: &AccountRow) -> String {
    match reason {
        "google_client_changed" => "This Google grant belongs to a different or unknown Desktop client. Reauthorize this feature in Settings → Accounts. Gmail and Calendar need separate consent; cached work is retained.".to_owned(),
        "oauth_not_ready" => "Google Desktop OAuth is not configured. Import a Desktop client JSON in Settings → Accounts.".to_owned(),
        "imap_only" => if purpose == "calendar" {
            "Calendar needs a Google or Microsoft account.".to_owned()
        } else {
            "Labels stay on IMAP for this account.".to_owned()
        },
        "needs_auth" => "Calendar needs a calendar grant.".to_owned(),
        _ => {
            if purpose == "organize" && account.auth_kind != "oauth2" {
                return "This mailbox uses a password. Grant the provider API to manage labels, or keep using IMAP folders.".to_owned();
            }
            match (purpose, provider) {
                ("rules", Provider::Microsoft) => "Outlook rules need the MailboxSettings.ReadWrite grant.".to_owned(),
                ("rules", _) => "Gmail filters need the gmail.settings.basic grant.".to_owned(),
                ("vacation", Provider::Microsoft) => "Automatic replies need the MailboxSettings.ReadWrite grant. The existing mailbox stays connected.".to_owned(),
                ("vacation", Provider::Google) => "Automatic replies need the gmail.settings.basic grant. The existing mailbox stays connected.".to_owned(),
                ("vacation", Provider::Imap) => "This mailbox uses a server vacation script when the IMAP server offers one. Morrow will not send local automatic replies.".to_owned(),
                ("calendar", _) => "Calendar needs a calendar grant.".to_owned(),
                (_, Provider::Microsoft) => "Outlook folders need the Mail.ReadWrite grant. This mailbox stays on IMAP until then.".to_owned(),
                _ => "Gmail labels need the gmail.modify grant. Existing mail and cached work stay available.".to_owned(),
            }
        }
    }
}

pub fn gate_account(
    account: &AccountRow,
    purpose: &str,
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<GateVerdict, ApiError> {
    let provider = provider_of(account);
    if !matches!(provider, Provider::Google | Provider::Microsoft) {
        return Ok(GateVerdict {
            ok: false,
            reason: "imap_only".to_owned(),
            provider,
            scopes: String::new(),
            message: gate_message("imap_only", provider, purpose, account),
        });
    }
    let key = secret_key_for(account, purpose, profile_dir, read_secret)?;
    let raw = read_secret(&key)
        .map_err(|_| ApiError::new("keychain", "Could not read saved permissions."))?;
    let grant = parse_grant(raw.as_deref());
    let scopes = grant
        .as_ref()
        .map(|g| g.granted_scopes.clone())
        .unwrap_or_default();

    if !has_purpose_scopes(&scopes, provider, purpose)
        || grant.as_ref().is_none_or(|g| g.refresh_token.is_empty())
    {
        let reason = if purpose == "calendar" {
            "needs_auth"
        } else {
            "scope_missing"
        };
        return Ok(GateVerdict {
            ok: false,
            reason: reason.to_owned(),
            provider,
            scopes,
            message: gate_message(reason, provider, purpose, account),
        });
    }
    if provider == Provider::Google && !google_oauth_status(profile_dir).ready {
        return Ok(GateVerdict {
            ok: false,
            reason: "oauth_not_ready".to_owned(),
            provider,
            scopes,
            message: gate_message("oauth_not_ready", provider, purpose, account),
        });
    }
    if provider == Provider::Google && !google_grant_matches(grant.as_ref(), profile_dir) {
        return Ok(GateVerdict {
            ok: false,
            reason: "google_client_changed".to_owned(),
            provider,
            scopes,
            message: gate_message("google_client_changed", provider, purpose, account),
        });
    }
    Ok(GateVerdict {
        ok: true,
        reason: String::new(),
        provider,
        scopes,
        message: String::new(),
    })
}

fn scope_text(
    account: &AccountRow,
    purpose: &str,
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> String {
    if purpose != "imap" && !matches!(provider_of(account), Provider::Google | Provider::Microsoft)
    {
        return String::new();
    }
    let Ok(key) = secret_key_for(account, purpose, profile_dir, read_secret) else {
        return String::new();
    };
    let Ok(raw) = read_secret(&key) else {
        return String::new();
    };
    parse_grant(raw.as_deref())
        .map(|g| g.granted_scopes)
        .unwrap_or_default()
}

pub fn account_grants(
    rows: &[AccountRow],
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<Vec<Value>, ApiError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let organize = gate_account(row, "organize", profile_dir, read_secret)?;
        let calendar = gate_account(row, "calendar", profile_dir, read_secret)?;
        let rules = gate_account(row, "rules", profile_dir, read_secret)?;
        let vacation = gate_account(row, "vacation", profile_dir, read_secret)?;
        let provider = provider_of(row);
        let mail_grant = read_secret(&row.id)
            .ok()
            .flatten()
            .and_then(|raw| parse_grant(Some(&raw)));
        let mail_client_matches = provider != Provider::Google
            || row.auth_kind != "oauth2"
            || google_grant_matches(mail_grant.as_ref(), profile_dir);

        let broad_google_grant = provider == Provider::Google
            && [
                row.id.clone(),
                format!("{}:bundle", row.id),
                format!("{}:calendar", row.id),
                format!("{}:organize", row.id),
                format!("{}:rules", row.id),
                format!("{}:vacation", row.id),
            ]
            .into_iter()
            .any(|k| {
                read_secret(&k)
                    .ok()
                    .flatten()
                    .and_then(|raw| parse_grant(Some(&raw)))
                    .is_some_and(|g| has_scopes(&g.granted_scopes, "https://mail.google.com/"))
            });

        let req_calendar = if matches!(provider, Provider::Google | Provider::Microsoft) {
            let key = secret_key_for(row, "calendar", profile_dir, read_secret)?;
            read_secret(&key)
                .ok()
                .flatten()
                .and_then(|raw| parse_grant(Some(&raw)))
                .map(|g| g.requested_scopes)
                .unwrap_or_default()
        } else {
            String::new()
        };

        out.push(json!({
            "id": row.id,
            "email": row.email,
            "provider": provider.as_str(),
            "authKind": if row.auth_kind.is_empty() { "password" } else { &row.auth_kind },
            "mailTransport": if row.mail_transport.is_empty() { "imap" } else { &row.mail_transport },
            "mailClientMatches": mail_client_matches,
            "gmailMigrationAvailable": provider == Provider::Google && row.auth_kind == "oauth2" && row.mail_transport != "gmail_api",
            "broadGoogleGrant": broad_google_grant,
            "requestedScopes": {
                "mail": mail_grant.map(|g| g.requested_scopes).unwrap_or_default(),
                "calendar": req_calendar,
            },
            "organize": organize.ok,
            "calendar": calendar.ok,
            "rules": rules.ok,
            "vacation": vacation.ok,
            "organizeReason": organize.reason,
            "calendarReason": calendar.reason,
            "rulesReason": rules.reason,
            "vacationReason": vacation.reason,
            "grantedScopes": {
                "imap": scope_text(row, "imap", profile_dir, read_secret),
                "organize": scope_text(row, "organize", profile_dir, read_secret),
                "calendar": scope_text(row, "calendar", profile_dir, read_secret),
                "rules": scope_text(row, "rules", profile_dir, read_secret),
                "vacation": scope_text(row, "vacation", profile_dir, read_secret),
            },
        }));
    }
    Ok(out)
}

pub fn calendar_status_data(
    rows: &[AccountRow],
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<Value, ApiError> {
    let google_ready = google_oauth_status(profile_dir).ready;
    let microsoft_ready = !MICROSOFT_CLIENT_ID.is_empty();
    let accounts = account_grants(rows, profile_dir, read_secret)?;
    Ok(json!({
        "google": google_ready,
        "microsoft": microsoft_ready,
        "accounts": accounts,
    }))
}

pub fn record_rate_limit(account_id: &str, secret_key: &str, retry_after_ms: u64) {
    let now = now_epoch_ms().max(0) as u64;
    if let Ok(mut map) = rate_pauses().lock() {
        map.retain(|_, v| v.until_ms > now);
        map.insert(
            secret_key.to_owned(),
            RatePause {
                account_id: account_id.to_owned(),
                secret_key: secret_key.to_owned(),
                until_ms: now.saturating_add(retry_after_ms),
            },
        );
    }
}

pub fn active_rate_limit(secret_key: &str, account_id: &str) -> Option<u64> {
    let now = now_epoch_ms().max(0) as u64;
    let mut map = rate_pauses().lock().ok()?;
    map.retain(|_, v| v.until_ms > now);
    let entry = map.get(secret_key)?;
    if entry.account_id == account_id && entry.secret_key == secret_key && entry.until_ms > now {
        Some(entry.until_ms - now)
    } else {
        None
    }
}

pub fn clear_rate_limits_for_tests() {
    if let Ok(mut map) = rate_pauses().lock() {
        map.clear();
    }
}

pub trait TokenSession {
    fn check_current(&self) -> Result<(), ApiError>;
    fn authorize(
        &mut self,
        method: &str,
        force_refresh: bool,
        rejected_token: Option<&str>,
    ) -> Result<String, ApiError>;
    fn granted_scopes(&self) -> &str;
    fn rate_limited(&self, delay_ms: u64);
}

pub struct StaticTokenSession {
    pub access_token: String,
    pub scopes: String,
}

impl TokenSession for StaticTokenSession {
    fn check_current(&self) -> Result<(), ApiError> {
        Ok(())
    }

    fn authorize(
        &mut self,
        _method: &str,
        _force_refresh: bool,
        _rejected_token: Option<&str>,
    ) -> Result<String, ApiError> {
        Ok(self.access_token.clone())
    }

    fn granted_scopes(&self) -> &str {
        &self.scopes
    }

    fn rate_limited(&self, _delay_ms: u64) {}
}

pub struct LiveTokenSession<'a> {
    pub account: AccountRow,
    pub provider: Provider,
    pub secret_key: String,
    pub profile_dir: Option<&'a Path>,
    pub endpoints: OAuthEndpoints,
    pub http: Client,
    pub current: GrantRecord,
    pub read_secret: &'a dyn Fn(&str) -> Result<Option<String>, String>,
    pub write_secret: &'a mut dyn FnMut(&str, &str) -> Result<(), String>,
    pub check_context: &'a dyn Fn(&AccountRow, &str) -> Result<(), ApiError>,
}

impl<'a> LiveTokenSession<'a> {
    fn refresh_now(&mut self, force_refresh: bool) -> Result<GrantRecord, ApiError> {
        (self.check_context)(&self.account, &self.secret_key)?;
        let raw = (self.read_secret)(&self.secret_key)
            .map_err(|_| ApiError::new("keychain", "Could not read saved permissions."))?;
        let parsed = parse_grant(raw.as_deref()).filter(|g| !g.refresh_token.is_empty());
        let Some(grant) = parsed else {
            return Err(ApiError::new(
                "needs_auth",
                "Calendar needs a calendar grant.",
            ));
        };
        if self.provider == Provider::Google {
            require_google_grant_client(Some(&grant), self.profile_dir)?;
        }
        let now = now_epoch_ms();
        if !force_refresh
            && !grant.access_token.is_empty()
            && grant.expires_at > now.saturating_add(EXPIRY_MARGIN_MS)
        {
            self.current = grant.clone();
            return Ok(grant);
        }

        let refreshed = exchange_refresh_token(
            &self.http,
            &self.endpoints,
            self.provider,
            &grant,
            self.profile_dir,
        )?;
        (self.check_context)(&self.account, &self.secret_key)?;
        if self.provider == Provider::Google {
            require_google_grant_client(Some(&refreshed), self.profile_dir)?;
        }
        if !has_purpose_scopes(&refreshed.granted_scopes, self.provider, "calendar") {
            return Err(ApiError::new(
                "scope_missing",
                "The refreshed token is missing permissions. Enable this feature again.",
            ));
        }
        let serialized = serde_json::to_string(&refreshed)
            .map_err(|_| ApiError::new("oauth", "Could not serialize OAuth access token."))?;
        (self.write_secret)(&self.secret_key, &serialized).map_err(|_| {
            ApiError::new(
                "secure_storage_write",
                "The renewed connection could not be saved. Check secure-storage access and retry.",
            )
            .retryable(true)
        })?;
        self.current = refreshed.clone();
        Ok(refreshed)
    }
}

impl TokenSession for LiveTokenSession<'_> {
    fn check_current(&self) -> Result<(), ApiError> {
        (self.check_context)(&self.account, &self.secret_key)
    }

    fn authorize(
        &mut self,
        method: &str,
        force_refresh: bool,
        rejected_token: Option<&str>,
    ) -> Result<String, ApiError> {
        self.check_current()?;
        if method == "GET" {
            if let Some(delay) = active_rate_limit(&self.secret_key, &self.account.id) {
                return Err(ApiError::new(
                    "rate_limit",
                    "The provider is rate limiting requests. Try again shortly.",
                )
                .with_status(429)
                .retryable(true)
                .with_retry_after_ms(delay));
            }
        }
        let mut refreshed = self.refresh_now(false)?;
        if force_refresh && Some(refreshed.access_token.as_str()) == rejected_token {
            refreshed = self.refresh_now(true)?;
        }
        self.check_current()?;
        if refreshed.access_token.is_empty() {
            return Err(ApiError::new(
                "oauth",
                "Provider authorization is unavailable.",
            ));
        }
        Ok(refreshed.access_token)
    }

    fn granted_scopes(&self) -> &str {
        &self.current.granted_scopes
    }

    fn rate_limited(&self, delay_ms: u64) {
        record_rate_limit(&self.account.id, &self.secret_key, delay_ms);
    }
}

const MAX_OAUTH_EXPIRES_IN_SECS: i64 = 365 * 24 * 60 * 60;

fn expires_at_from_seconds(now_ms: i64, raw_expires_in: Option<i64>) -> i64 {
    let expires_in = raw_expires_in
        .unwrap_or(3600)
        .clamp(60, MAX_OAUTH_EXPIRES_IN_SECS);
    now_ms.saturating_add(expires_in.saturating_mul(1000))
}

fn is_retryable_http_status(status: u16) -> bool {
    status >= 500 || status == 429 || status == 408
}

fn parse_2xx_oauth_json(
    status: u16,
    body_res: Result<Vec<u8>, BoundedBodyError>,
    transport_or_json_msg: &str,
    too_large_msg: &str,
) -> Result<Value, ApiError> {
    let bytes = body_res.map_err(|err| match err {
        BoundedBodyError::Transport => ApiError::new("provider", transport_or_json_msg)
            .with_status(status)
            .retryable(true),
        BoundedBodyError::TooLarge => ApiError::new("provider", too_large_msg)
            .with_status(status)
            .retryable(false),
    })?;
    serde_json::from_slice::<Value>(&bytes).map_err(|_| {
        ApiError::new("provider", transport_or_json_msg)
            .with_status(status)
            .retryable(true)
    })
}

fn parse_oauth_json_response(
    status: u16,
    body_res: Result<Vec<u8>, BoundedBodyError>,
    non_2xx_msg: &str,
    transport_or_json_msg: &str,
    too_large_msg: &str,
) -> Result<Value, ApiError> {
    if !(200..300).contains(&status) {
        if is_retryable_http_status(status) {
            return Err(ApiError::new("provider", non_2xx_msg)
                .with_status(status)
                .retryable(true));
        }
        return Err(ApiError::new("oauth", non_2xx_msg).with_status(status));
    }
    parse_2xx_oauth_json(status, body_res, transport_or_json_msg, too_large_msg)
}

pub fn exchange_refresh_token(
    http: &Client,
    endpoints: &OAuthEndpoints,
    provider: Provider,
    previous: &GrantRecord,
    profile_dir: Option<&Path>,
) -> Result<GrantRecord, ApiError> {
    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", previous.refresh_token.clone()),
    ];
    let token_url = match provider {
        Provider::Google => {
            let creds = require_google_grant_client(Some(previous), profile_dir)?;
            form.push(("client_id", creds.client_id));
            form.push(("client_secret", creds.client_secret));
            endpoints.google_token.as_str()
        }
        Provider::Microsoft => {
            form.push(("client_id", MICROSOFT_CLIENT_ID.to_owned()));
            let scope = if previous.requested_scopes.is_empty() {
                BUNDLE_SCOPES_MICROSOFT.to_owned()
            } else {
                previous.requested_scopes.clone()
            };
            form.push(("scope", scope));
            endpoints.microsoft_token.as_str()
        }
        Provider::Imap => {
            return Err(ApiError::new(
                "imap_only",
                "Calendar needs a Google or Microsoft account.",
            ));
        }
    };

    let req = http
        .post(token_url)
        .header("accept", "application/json")
        .form(&form);
    let (status, body_res) = block_on(async move {
        let resp = req.send().await.map_err(|_| {
            ApiError::new("provider", "Could not refresh OAuth access token.").retryable(true)
        })?;
        let status = resp.status().as_u16();
        let body_res = read_bounded_response(resp, MAX_OAUTH_HTTP_BODY_BYTES).await;
        Ok::<_, ApiError>((status, body_res))
    })??;
    if !(200..300).contains(&status) {
        let retryable = is_retryable_http_status(status);
        return match body_res {
            Ok(bytes) => {
                let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let err_code = json["error"].as_str().unwrap_or("");
                if matches!(
                    err_code,
                    "invalid_grant" | "interaction_required" | "consent_required"
                ) {
                    Err(ApiError::new(
                        "needs_auth",
                        "Authorization expired. Grant calendar access again.",
                    )
                    .with_status(status))
                } else {
                    Err(
                        ApiError::new("provider", "Could not refresh OAuth access token.")
                            .with_status(status)
                            .retryable(retryable),
                    )
                }
            }
            Err(BoundedBodyError::Transport) => Err(ApiError::new(
                "provider",
                "Could not refresh OAuth access token.",
            )
            .with_status(status)
            .retryable(true)),
            Err(BoundedBodyError::TooLarge) => Err(ApiError::new(
                "provider",
                "Could not refresh OAuth access token.",
            )
            .with_status(status)
            .retryable(retryable)),
        };
    }
    let json = parse_2xx_oauth_json(
        status,
        body_res,
        "Could not refresh OAuth access token.",
        "The provider returned an oversized OAuth token response.",
    )?;

    let access_token = json["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::new("provider", "Could not refresh OAuth access token."))?
        .to_owned();
    let refresh_token = json["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&previous.refresh_token)
        .to_owned();
    let expires_at = expires_at_from_seconds(now_epoch_ms(), json["expires_in"].as_i64());
    let granted_scopes = json["scope"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&previous.granted_scopes)
        .to_owned();

    Ok(GrantRecord {
        provider: provider.as_str().to_owned(),
        purpose: if previous.purpose.is_empty() {
            if provider == Provider::Google {
                "calendar".to_owned()
            } else {
                "bundle".to_owned()
            }
        } else {
            previous.purpose.clone()
        },
        refresh_token,
        access_token,
        expires_at,
        granted_scopes,
        requested_scopes: previous.requested_scopes.clone(),
        google_client_id: previous.google_client_id.clone(),
    })
}

pub fn random_token_hex(bytes: usize) -> Result<String, ApiError> {
    let mut buf = vec![0u8; bytes];
    fill_os_random(&mut buf)?;
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn fill_os_random(dst: &mut [u8]) -> Result<(), ApiError> {
    fill_os_random_with(dst, getrandom::getrandom)
}

fn fill_os_random_with(
    dst: &mut [u8],
    fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<(), ApiError> {
    fill(dst).map_err(|_| ApiError::new("oauth", "Could not read OAuth entropy."))
}

pub fn pkce_challenge(verifier: &str) -> String {
    base64url_encode(&sha256(verifier.as_bytes()))
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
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

pub fn base64url_encode(bytes: &[u8]) -> String {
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

pub fn grant_result(
    account: &AccountRow,
    purpose: &str,
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<Value, ApiError> {
    let provider = provider_of(account);
    let mut missing = Vec::new();
    for name in API_PURPOSES {
        if !gate_account(account, name, profile_dir, read_secret)?.ok {
            missing.push(name);
        }
    }
    let api = if purpose == "bundle" {
        missing
            .iter()
            .filter(|name| provider != Provider::Google || **name != "calendar")
            .count()
            == 0
    } else {
        gate_account(account, purpose, profile_dir, read_secret)?.ok
    };
    Ok(json!({
        "accountId": account.id,
        "email": account.email,
        "provider": provider.as_str(),
        "purpose": purpose,
        "api": api,
        "missing": missing,
        "reason": "",
        "grantedScopes": scope_text(account, purpose, profile_dir, read_secret),
    }))
}

pub fn missing_grant_message(provider: Provider, purpose: &str) -> &'static str {
    match (purpose, provider) {
        ("calendar", Provider::Microsoft) => {
            "Microsoft did not return the Calendars.ReadWrite grant."
        }
        ("calendar", _) => {
            "Google did not return both calendar.events and calendar.calendarlist.readonly permissions."
        }
        ("rules", Provider::Microsoft) => {
            "Microsoft did not return MailboxSettings.ReadWrite and folder read access (Mail.Read or Mail.ReadWrite)."
        }
        ("rules", _) => {
            "Google did not return Gmail settings and label access (gmail.settings.basic plus gmail.modify or a sufficient legacy grant)."
        }
        ("vacation", Provider::Microsoft) => {
            "Microsoft did not return the MailboxSettings.ReadWrite grant."
        }
        ("vacation", _) => "Google did not return the gmail.settings.basic grant.",
        (_, Provider::Microsoft) => {
            "Microsoft did not return the Mail.ReadWrite grant. This mailbox stays on IMAP until then."
        }
        _ => "Google did not return the gmail.modify grant. Existing mail and cached work were retained.",
    }
}

pub struct GoogleClientLease;

impl Drop for GoogleClientLease {
    fn drop(&mut self) {
        if let Ok(mut locked) = google_oauth_lock().lock() {
            *locked = false;
        }
    }
}

pub fn acquire_google_client() -> Result<GoogleClientLease, ApiError> {
    let mut locked = google_oauth_lock()
        .lock()
        .map_err(|_| ApiError::new("conflict", "Google OAuth lock unavailable."))?;
    if *locked {
        return Err(ApiError::new(
            "conflict",
            "Finish or cancel Google sign-in or the Desktop client picker before changing the Google OAuth client or starting another Google sign-in.",
        ));
    }
    *locked = true;
    Ok(GoogleClientLease)
}

#[allow(clippy::too_many_arguments)]
pub fn connect_calendar_pkce(
    account: &AccountRow,
    force_reauthorize: bool,
    profile_dir: Option<&Path>,
    endpoints: &OAuthEndpoints,
    http: &Client,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    write_secret: &mut dyn FnMut(&str, &str) -> Result<(), String>,
    delete_secret: &mut dyn FnMut(&str) -> Result<bool, String>,
    open_browser: &mut dyn FnMut(&str) -> Result<(), String>,
    refresh_account: &dyn Fn(&str) -> Option<AccountRow>,
) -> Result<Value, ApiError> {
    let provider = provider_of(account);
    if !matches!(provider, Provider::Google | Provider::Microsoft) {
        return Err(ApiError::new(
            "imap_only",
            "These permissions need a Google or Microsoft account.",
        ));
    }
    let _lease = if provider == Provider::Google {
        if !google_oauth_status(profile_dir).ready {
            return Err(ApiError::new(
                "oauth_not_ready",
                "Google Desktop OAuth is not configured. Import a Desktop client JSON in Settings → Accounts.",
            ));
        }
        Some(acquire_google_client()?)
    } else {
        None
    };

    let already = grant_result(account, "calendar", profile_dir, read_secret)?;
    if already["api"] == true && !force_reauthorize {
        return Ok(already);
    }

    let identity_before = read_secret(&account.id).ok().flatten();
    let bundle_before = read_secret(&format!("{}:bundle", account.id))
        .ok()
        .flatten();
    let feature_before = read_secret(&format!("{}:calendar", account.id))
        .ok()
        .flatten();

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|_| ApiError::new("oauth", "Could not open local OAuth callback listener."))?;
    let port = listener
        .local_addr()
        .map_err(|_| ApiError::new("oauth", "Could not read OAuth callback port."))?
        .port();
    let expected_path = match provider {
        Provider::Google => "/api/calendar-oauth/google/callback",
        Provider::Microsoft => "/api/calendar-oauth/microsoft/callback",
        Provider::Imap => unreachable!(),
    };
    let redirect_uri = format!("http://localhost:{port}{expected_path}");

    let mut verifier_bytes = [0u8; 32];
    fill_os_random(&mut verifier_bytes)?;
    let verifier = base64url_encode(&verifier_bytes);
    let challenge = pkce_challenge(&verifier);
    let state = random_token_hex(24)?;

    let scope = match provider {
        Provider::Google => CALENDAR_SCOPES_GOOGLE,
        Provider::Microsoft => BUNDLE_SCOPES_MICROSOFT,
        Provider::Imap => unreachable!(),
    };
    let (auth_base, client_id, client_secret) = match provider {
        Provider::Google => {
            let creds = load_google_client(profile_dir).ok_or_else(|| {
                ApiError::new(
                    "oauth_not_ready",
                    "Google Desktop OAuth is not configured. Import a Desktop client JSON in Settings → Accounts.",
                )
            })?;
            (
                endpoints.google_authorize.as_str(),
                creds.client_id,
                Some(creds.client_secret),
            )
        }
        Provider::Microsoft => (
            endpoints.microsoft_authorize.as_str(),
            MICROSOFT_CLIENT_ID.to_owned(),
            None,
        ),
        Provider::Imap => unreachable!(),
    };

    let mut auth_url = Url::parse(auth_base)
        .map_err(|_| ApiError::new("oauth", "OAuth authorize URL is incomplete."))?;
    {
        let mut q = auth_url.query_pairs_mut();
        q.append_pair("client_id", &client_id);
        q.append_pair("redirect_uri", &redirect_uri);
        q.append_pair("response_type", "code");
        q.append_pair("scope", scope);
        q.append_pair("state", &state);
        q.append_pair("code_challenge", &challenge);
        q.append_pair("code_challenge_method", "S256");
        if provider == Provider::Google {
            q.append_pair("access_type", "offline");
            q.append_pair("prompt", "consent");
            q.append_pair("include_granted_scopes", "false");
        } else {
            q.append_pair("login_hint", &account.email);
        }
    }

    open_browser(auth_url.as_str())
        .map_err(|_| ApiError::new("oauth", "Could not open the sign-in browser window."))?;

    let code = await_loopback_callback(listener, expected_path, &state)?;

    let token_url = match provider {
        Provider::Google => endpoints.google_token.as_str(),
        Provider::Microsoft => endpoints.microsoft_token.as_str(),
        Provider::Imap => unreachable!(),
    };
    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id.clone()),
        ("code_verifier", verifier),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret));
    } else {
        form.push(("scope", scope.to_owned()));
    }

    let req = http
        .post(token_url)
        .header("accept", "application/json")
        .form(&form);
    let (token_status, token_body_res) = block_on(async move {
        let resp = req
            .send()
            .await
            .map_err(|_| ApiError::new("oauth", "Could not exchange OAuth authorization code."))?;
        let status = resp.status().as_u16();
        let body_res = read_bounded_response(resp, MAX_OAUTH_HTTP_BODY_BYTES).await;
        Ok::<_, ApiError>((status, body_res))
    })??;
    let token_json = parse_oauth_json_response(
        token_status,
        token_body_res,
        "Provider rejected OAuth token exchange.",
        "Could not exchange OAuth authorization code.",
        "The provider returned an oversized OAuth token response.",
    )?;

    let access_token = token_json["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::new(
                "oauth",
                "Provider did not return offline access. Existing credentials are unchanged.",
            )
        })?
        .to_owned();
    let refresh_token = token_json["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::new(
                "oauth",
                "Provider did not return offline access. Existing credentials are unchanged.",
            )
        })?
        .to_owned();
    let expires_at = expires_at_from_seconds(now_epoch_ms(), token_json["expires_in"].as_i64());
    let granted_scopes = token_json["scope"]
        .as_str()
        .map(str::trim)
        .unwrap_or("")
        .to_owned();

    let profile_url = match provider {
        Provider::Google => endpoints.google_userinfo.as_str(),
        Provider::Microsoft => endpoints.microsoft_profile.as_str(),
        Provider::Imap => unreachable!(),
    };
    let req = http
        .get(profile_url)
        .header("accept", "application/json")
        .bearer_auth(&access_token);
    let (prof_status, prof_body_res) = block_on(async move {
        let resp = req
            .send()
            .await
            .map_err(|_| ApiError::new("oauth", "Could not verify the signed-in account email."))?;
        let status = resp.status().as_u16();
        let body_res = read_bounded_response(resp, MAX_OAUTH_HTTP_BODY_BYTES).await;
        Ok::<_, ApiError>((status, body_res))
    })??;
    let prof_json = parse_oauth_json_response(
        prof_status,
        prof_body_res,
        "Could not verify the signed-in account email.",
        "Could not verify the signed-in account email.",
        "The provider returned an oversized account profile response.",
    )?;
    let signed_email = prof_json["email"]
        .as_str()
        .or_else(|| prof_json["mail"].as_str())
        .or_else(|| prof_json["userPrincipalName"].as_str())
        .unwrap_or("");
    if signed_email.trim().is_empty() {
        return Err(
            ApiError::new("oauth", "Could not verify the signed-in account email.")
                .with_status(prof_status),
        );
    }
    if !same_email(signed_email, &account.email) {
        return Err(ApiError::new(
            "account_mismatch",
            "Sign in with the selected mailbox. Existing credentials are unchanged.",
        ));
    }

    // Re-check account & secret snapshots before writing.
    let current_acct = refresh_account(&account.id);
    if current_acct
        .as_ref()
        .is_none_or(|c| !same_email(&c.email, &account.email))
        || read_secret(&account.id).ok().flatten() != identity_before
        || read_secret(&format!("{}:bundle", account.id))
            .ok()
            .flatten()
            != bundle_before
        || read_secret(&format!("{}:calendar", account.id))
            .ok()
            .flatten()
            != feature_before
    {
        return Err(ApiError::new(
            "conflict",
            "This mailbox connection changed. Try again for the selected account.",
        ));
    }

    if !has_purpose_scopes(&granted_scopes, provider, "calendar") {
        return Err(ApiError::new(
            "scope_missing",
            missing_grant_message(provider, "calendar"),
        ));
    }

    let separate_calendar = provider == Provider::Google;

    let slot_purpose = if separate_calendar {
        "calendar"
    } else {
        "bundle"
    };
    let target_key = format!("{}:{slot_purpose}", account.id);
    let mut writes: Vec<(String, String)> = Vec::new();
    if !separate_calendar {
        if let Some(prev) = parse_grant(bundle_before.as_deref()) {
            for purpose in API_PURPOSES {
                if has_purpose_scopes(&prev.granted_scopes, provider, purpose)
                    && !has_purpose_scopes(&granted_scopes, provider, purpose)
                {
                    let key = secret_key_for(account, purpose, profile_dir, read_secret)?;
                    if let Ok(Some(preserved)) = read_secret(&key) {
                        let dest = format!("{}:{purpose}", account.id);
                        if read_secret(&dest).ok().flatten().as_deref() != Some(&preserved) {
                            writes.push((dest, preserved));
                        }
                    }
                }
            }
        }
    }

    let new_blob = GrantRecord {
        provider: provider.as_str().to_owned(),
        purpose: slot_purpose.to_owned(),
        refresh_token,
        access_token,
        expires_at,
        granted_scopes,
        requested_scopes: scope.to_owned(),
        google_client_id: (provider == Provider::Google).then_some(client_id),
    };
    let serialized = serde_json::to_string(&new_blob)
        .map_err(|_| ApiError::new("oauth", "Could not serialize calendar credentials."))?;
    writes.push((target_key, serialized));

    let mut before: Vec<(String, Option<String>)> = Vec::with_capacity(writes.len());
    for (k, _) in &writes {
        before.push((k.clone(), read_secret(k).ok().flatten()));
    }
    for (idx, (k, v)) in writes.iter().enumerate() {
        if write_secret(k, v).is_err() {
            rollback_secret_writes(&before[..=idx], write_secret, delete_secret);
            return Err(ApiError::new(
                "keychain",
                "Could not save permissions. Previous credentials were restored.",
            ));
        }
    }

    let verdict = match grant_result(account, "calendar", profile_dir, read_secret) {
        Ok(verdict) => verdict,
        Err(err) => {
            rollback_secret_writes(&before, write_secret, delete_secret);
            return Err(err);
        }
    };
    if verdict["api"] != true {
        rollback_secret_writes(&before, write_secret, delete_secret);
        return Err(ApiError::new(
            "scope_missing",
            missing_grant_message(provider, "calendar"),
        ));
    }
    Ok(verdict)
}

fn rollback_secret_writes(
    entries: &[(String, Option<String>)],
    write_secret: &mut dyn FnMut(&str, &str) -> Result<(), String>,
    delete_secret: &mut dyn FnMut(&str) -> Result<bool, String>,
) {
    for (prev_k, prev_v) in entries.iter().rev() {
        match prev_v {
            Some(val) => {
                let _ = write_secret(prev_k, val);
            }
            None => {
                let _ = delete_secret(prev_k);
            }
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn read_bounded_line(
    reader: &mut BufReader<&std::net::TcpStream>,
    max_bytes: usize,
    conn_deadline: std::time::Instant,
) -> Option<String> {
    let mut buf = Vec::new();
    loop {
        if std::time::Instant::now() >= conn_deadline {
            return None;
        }
        let available = reader.fill_buf().ok()?;
        if available.is_empty() {
            if buf.is_empty() {
                return None;
            }
            break;
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let take = newline_pos.map_or(available.len(), |pos| pos + 1);
        if buf.len().saturating_add(take) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline_pos.is_some() {
            break;
        }
    }
    String::from_utf8(buf).ok()
}

fn valid_loopback_host_header(host: &str, expected_port: u16) -> bool {
    let expected_localhost = format!("localhost:{expected_port}");
    let expected_ipv4 = format!("127.0.0.1:{expected_port}");
    host.eq_ignore_ascii_case(&expected_localhost) || host == expected_ipv4
}

fn await_loopback_callback(
    listener: TcpListener,
    expected_path: &str,
    expected_state: &str,
) -> Result<String, ApiError> {
    await_loopback_callback_with_limits(
        listener,
        expected_path,
        expected_state,
        Duration::from_secs(GOOGLE_OAUTH_TIMEOUT_SECS),
        MAX_CALLBACK_REJECTED_REQUESTS,
    )
}

fn await_loopback_callback_with_limits(
    listener: TcpListener,
    expected_path: &str,
    expected_state: &str,
    timeout: Duration,
    max_rejected: usize,
) -> Result<String, ApiError> {
    const BAD_REQUEST_RESP: &[u8] =
        b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\nBad request";
    const METHOD_NOT_ALLOWED_RESP: &[u8] =
        b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\nMethod not allowed";
    const INVALID_HOST_RESP: &[u8] =
        b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\nInvalid host";
    const INVALID_CALLBACK_RESP: &[u8] =
        b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\nInvalid callback";
    const NOT_FOUND_RESP: &[u8] =
        b"HTTP/1.1 404 Not Found\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<h1>Not found</h1>";
    const SIGN_IN_NOT_FINISHED_RESP: &[u8] =
        b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<h1>Sign-in not finished</h1><p>You can close this window.</p>";

    let expected_port = listener
        .local_addr()
        .map_err(|_| ApiError::new("oauth", "Could not read OAuth callback port."))?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|_| ApiError::new("oauth", "Could not configure OAuth callback listener."))?;
    let deadline = std::time::Instant::now() + timeout;
    let mut rejected: usize = 0;
    let mut record_rejected =
        |stream: &mut std::net::TcpStream, response: &[u8]| -> Result<(), ApiError> {
            let _ = stream.write_all(response);
            rejected = rejected.saturating_add(1);
            if rejected >= max_rejected {
                return Err(ApiError::new(
                    "oauth",
                    "Too many invalid OAuth callback requests. Try signing in again.",
                ));
            }
            Ok(())
        };

    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(ApiError::new(
                "oauth_timeout",
                "OAuth timed out. Keep the app open and try again.",
            ));
        }
        match listener.accept() {
            Ok((mut stream, peer)) => {
                if !peer.ip().is_loopback() {
                    continue;
                }
                let conn_started = std::time::Instant::now();
                let conn_deadline = deadline.min(conn_started + CALLBACK_CONN_BUDGET);
                let io_timeout = CALLBACK_SOCKET_IO_TIMEOUT.min(
                    deadline
                        .saturating_duration_since(conn_started)
                        .max(Duration::from_millis(1)),
                );
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(io_timeout));
                let _ = stream.set_write_timeout(Some(io_timeout));

                let mut reader = BufReader::new(&stream);
                let Some(request_line) =
                    read_bounded_line(&mut reader, MAX_CALLBACK_REQUEST_LINE_BYTES, conn_deadline)
                else {
                    drop(reader);
                    record_rejected(&mut stream, BAD_REQUEST_RESP)?;
                    continue;
                };
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let raw_target = parts.next().unwrap_or("");
                let version = parts.next().unwrap_or("");
                if parts.next().is_some()
                    || !version.starts_with("HTTP/1.")
                    || !raw_target.starts_with('/')
                {
                    drop(reader);
                    record_rejected(&mut stream, BAD_REQUEST_RESP)?;
                    continue;
                }
                if method != "GET" {
                    drop(reader);
                    record_rejected(&mut stream, METHOD_NOT_ALLOWED_RESP)?;
                    continue;
                }

                let mut host_header: Option<String> = None;
                let mut duplicate_host = false;
                let mut headers_bytes = 0usize;
                let mut headers_ok = true;
                let mut saw_header_end = false;
                for _ in 0..=MAX_CALLBACK_HEADER_LINES {
                    if conn_started.elapsed() > CALLBACK_CONN_BUDGET
                        || std::time::Instant::now() >= deadline
                    {
                        headers_ok = false;
                        break;
                    }
                    let Some(line) =
                        read_bounded_line(&mut reader, MAX_CALLBACK_HEADERS_BYTES, conn_deadline)
                    else {
                        headers_ok = false;
                        break;
                    };
                    headers_bytes = headers_bytes.saturating_add(line.len());
                    if headers_bytes > MAX_CALLBACK_HEADERS_BYTES {
                        headers_ok = false;
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        saw_header_end = true;
                        break;
                    }
                    if let Some((name, val)) = trimmed.split_once(':') {
                        if name.trim().eq_ignore_ascii_case("host") {
                            if host_header.is_some() {
                                duplicate_host = true;
                            } else {
                                host_header = Some(val.trim().to_owned());
                            }
                        }
                    }
                }
                drop(reader);
                if !saw_header_end {
                    headers_ok = false;
                }
                if !headers_ok
                    || duplicate_host
                    || !host_header
                        .as_deref()
                        .is_some_and(|h| valid_loopback_host_header(h, expected_port))
                {
                    record_rejected(&mut stream, INVALID_HOST_RESP)?;
                    continue;
                }

                let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{raw_target}")) else {
                    record_rejected(&mut stream, INVALID_CALLBACK_RESP)?;
                    continue;
                };
                if parsed.path() != expected_path {
                    record_rejected(&mut stream, NOT_FOUND_RESP)?;
                    continue;
                }
                let mut code = None;
                let mut state = None;
                let mut err = None;
                for (k, v) in parsed.query_pairs() {
                    match k.as_ref() {
                        "code" => code = Some(v.into_owned()),
                        "state" => state = Some(v.into_owned()),
                        "error" => err = Some(v.into_owned()),
                        _ => {}
                    }
                }
                let state_ok = state
                    .as_deref()
                    .is_some_and(|s| constant_time_eq(s.as_bytes(), expected_state.as_bytes()));
                if !state_ok {
                    record_rejected(&mut stream, SIGN_IN_NOT_FINISHED_RESP)?;
                    continue;
                }
                if err.is_some() {
                    let _ = stream.write_all(SIGN_IN_NOT_FINISHED_RESP);
                    return Err(ApiError::new("oauth", "Sign-in was canceled or rejected."));
                }
                if code.as_deref().is_none_or(str::is_empty) {
                    record_rejected(&mut stream, SIGN_IN_NOT_FINISHED_RESP)?;
                    continue;
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<h1>Connected</h1><p>Return to Morrow Mail. You can close this window.</p>",
                );
                return Ok(code.unwrap_or_default());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(ApiError::new(
                        "oauth_timeout",
                        "OAuth timed out. Keep the app open and try again.",
                    ));
                }
                std::thread::sleep(Duration::from_millis(20).min(remaining));
            }
            Err(_) => {
                return Err(ApiError::new("oauth", "OAuth callback failed."));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_csprng_produces_distinct_nonzero_slices_and_fails_closed() {
        let mut a = [0u8; 48];
        let mut b = [0u8; 48];
        fill_os_random(&mut a).unwrap();
        fill_os_random(&mut b).unwrap();
        assert!(a.iter().any(|&x| x != 0));
        assert!(b.iter().any(|&x| x != 0));
        assert_ne!(a, b);

        let state = random_token_hex(24).unwrap();
        assert_eq!(state.len(), 48);
        assert!(state.bytes().all(|c| c.is_ascii_hexdigit()));

        let mut fail_buf = [0u8; 16];
        let err = fill_os_random_with(&mut fail_buf, |_| Err(getrandom::Error::UNSUPPORTED))
            .unwrap_err();
        assert_eq!(err.code, "oauth");
    }

    #[test]
    fn google_oauth_json_rejects_symlinks_and_oversized_files() {
        let unique = format!(
            "morrow-oauth-sec-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();

        let valid = dir.join("valid.json");
        fs::write(
            &valid,
            "{\"installed\":{\"client_id\":\"cid\",\"client_secret\":\"sec\"}}",
        )
        .unwrap();
        assert!(read_bounded_regular_file(&valid, MAX_GOOGLE_OAUTH_FILE_BYTES).is_ok());

        let oversized = dir.join("big.json");
        fs::write(&oversized, vec![b'a'; MAX_GOOGLE_OAUTH_FILE_BYTES + 1]).unwrap();
        assert!(read_bounded_regular_file(&oversized, MAX_GOOGLE_OAUTH_FILE_BYTES).is_err());

        #[cfg(unix)]
        {
            let link = dir.join("google-oauth.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(read_bounded_regular_file(&link, MAX_GOOGLE_OAUTH_FILE_BYTES).is_err());
            let status = google_oauth_status(Some(&dir));
            assert!(!status.imported);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundled_google_oauth_fallback_supports_packaged_paths_and_rejects_symlinks() {
        let unique = format!(
            "morrow-cal-bundled-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let profile = root.join("profile");
        let win_exe = root.join("Morrow Mail").join("Morrow Mail.exe");
        let bundled_dir = root.join("Morrow Mail").join("app").join("resources");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&bundled_dir).unwrap();

        let candidates = bundled_google_oauth_candidates_from_exe(&win_exe);
        assert!(candidates
            .iter()
            .any(|c| c.path == bundled_dir.join("google-oauth.json")));
        // Out-of-bounds parent directory sibling must NOT be searched.
        assert!(!candidates.iter().any(|c| {
            c.path == root.join("google-oauth.json")
                || c.path == root.join("resources").join("google-oauth.json")
        }));
        fs::write(
            root.join("google-oauth.json"),
            r#"{"installed":{"client_id":"oob-parent.apps.googleusercontent.com","client_secret":"cal-oob"}}"#,
        )
        .unwrap();
        let oob_status = google_oauth_status_with_bundled(Some(&profile), &candidates);
        if oob_status.source != "env" {
            assert!(!oob_status.ready);
            assert_eq!(oob_status.source, "none");
        }

        let bundled_file = bundled_dir.join("google-oauth.json");
        fs::write(
            &bundled_file,
            r#"{"installed":{"client_id":"cal-bundled.apps.googleusercontent.com","client_secret":"cal-sec"}}"#,
        )
        .unwrap();

        let status = google_oauth_status_with_bundled(Some(&profile), &candidates);
        if status.source != "env" {
            assert!(status.ready);
            assert_eq!(status.source, "bundled");
            assert!(!status.imported);
            let loaded = load_google_client_with_bundled(Some(&profile), &candidates).unwrap();
            assert_eq!(loaded.client_id, "cal-bundled.apps.googleusercontent.com");
        }

        // Oversized (>64 KiB) bundled file must fail closed.
        fs::write(&bundled_file, vec![b' '; MAX_GOOGLE_OAUTH_FILE_BYTES + 1]).unwrap();
        let oversized = google_oauth_status_with_bundled(Some(&profile), &candidates);
        if oversized.source != "env" {
            assert!(!oversized.ready);
            assert_eq!(oversized.source, "invalid");
        }

        // Symlinked bundled file or intermediate directory must fail closed.
        #[cfg(unix)]
        {
            let target = root.join("outside.json");
            fs::write(
                &target,
                r#"{"installed":{"client_id":"outside.apps.googleusercontent.com","client_secret":"sec"}}"#,
            )
            .unwrap();
            fs::remove_file(&bundled_file).unwrap();
            std::os::unix::fs::symlink(&target, &bundled_file).unwrap();
            let linked = google_oauth_status_with_bundled(Some(&profile), &candidates);
            if linked.source != "env" {
                assert!(!linked.ready);
                assert_eq!(linked.source, "invalid");
            }

            // Symlinked intermediate directory (`app`) must fail closed.
            let outside_app = root.join("outside-app");
            fs::create_dir_all(outside_app.join("resources")).unwrap();
            fs::write(
                outside_app.join("resources").join("google-oauth.json"),
                r#"{"installed":{"client_id":"dir-link.apps.googleusercontent.com","client_secret":"sec"}}"#,
            )
            .unwrap();
            fs::remove_dir_all(root.join("Morrow Mail").join("app")).unwrap();
            std::os::unix::fs::symlink(&outside_app, root.join("Morrow Mail").join("app")).unwrap();
            let dir_linked = google_oauth_status_with_bundled(Some(&profile), &candidates);
            if dir_linked.source != "env" {
                assert!(!dir_linked.ready);
                assert_eq!(dir_linked.source, "invalid");
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn loopback_callback_requires_get_matching_host_and_constant_time_state() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            use std::net::TcpStream;
            let send = |req: &str| {
                let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                s.write_all(req.as_bytes()).unwrap();
                let mut resp = String::new();
                let _ = s.read_to_string(&mut resp);
                resp
            };
            let post_resp = send(&format!(
                "POST /api/calendar-oauth/google/callback?code=c1&state=expected-state HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
            ));
            assert!(post_resp.starts_with("HTTP/1.1 405"));

            let bad_host_resp = send(
                "GET /api/calendar-oauth/google/callback?code=c1&state=expected-state HTTP/1.1\r\nHost: evil.example:1234\r\nConnection: close\r\n\r\n",
            );
            assert!(bad_host_resp.starts_with("HTTP/1.1 400"));

            let ok_resp = send(&format!(
                "GET /api/calendar-oauth/google/callback?code=auth-code-ok&state=expected-state HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
            ));
            assert!(ok_resp.starts_with("HTTP/1.1 200"));
        });
        let code = await_loopback_callback(
            listener,
            "/api/calendar-oauth/google/callback",
            "expected-state",
        )
        .unwrap();
        assert_eq!(code, "auth-code-ok");
        handle.join().unwrap();
    }

    #[test]
    fn normalize_scope_token_handles_multibyte_utf8_without_panicking() {
        assert_eq!(
            strip_prefix_ci("a😀😀😀😀😀😀😀😀", "https://graph.microsoft.com/"),
            None
        );
        assert_eq!(
            normalize_scope_token("a😀😀😀😀😀😀😀😀"),
            "a😀😀😀😀😀😀😀😀"
        );
        assert_eq!(
            normalize_scope_token("😀https://graph.microsoft.com/Calendars.Read"),
            "😀https://graph.microsoft.com/calendars.read"
        );
        assert_eq!(
            normalize_scope_token("HTTPS://GRAPH.MICROSOFT.COM/Calendars.ReadWrite/"),
            "calendars.readwrite"
        );
        assert_eq!(
            normalize_scope_token("https://graph.microsoft.com/📅"),
            "📅"
        );
    }

    #[test]
    fn expires_in_i64_max_clamps_without_overflow_or_negative_wrap() {
        let now = 1_750_000_000_000i64;
        let max_exp = expires_at_from_seconds(now, Some(i64::MAX));
        assert_eq!(max_exp, now + MAX_OAUTH_EXPIRES_IN_SECS * 1000);
        assert!(max_exp > now);

        let sat_exp = expires_at_from_seconds(i64::MAX - 100, Some(i64::MAX));
        assert_eq!(sat_exp, i64::MAX);

        let min_exp = expires_at_from_seconds(now, Some(-999));
        assert_eq!(min_exp, now + 60_000);
    }

    #[test]
    fn imported_google_oauth_fail_closed_parity_between_status_and_loader() {
        let unique = format!(
            "morrow-oauth-parity-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let profile = root.join("profile");
        let bundled_dir = root.join("resources");
        let outside_dir = root.join("outside");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&bundled_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let bundled_path = bundled_dir.join("google-oauth.json");
        fs::write(
            &bundled_path,
            r#"{"installed":{"client_id":"bundled.apps.googleusercontent.com","client_secret":"bundled-sec"}}"#,
        )
        .unwrap();
        let outside_valid = outside_dir.join("valid-imported.json");
        fs::write(
            &outside_valid,
            r#"{"installed":{"client_id":"imported.apps.googleusercontent.com","client_secret":"imported-sec"}}"#,
        )
        .unwrap();

        let candidates = vec![BundledOauthCandidate {
            anchor: root.clone(),
            path: bundled_path,
        }];
        let check = || {
            let located =
                locate_google_client_from_sources(None, None, Some(&profile), &candidates);
            let status = google_oauth_status_from_located(Some(&profile), located.clone());
            let loaded = located.and_then(|(_, res)| res.ok());
            (status, loaded)
        };

        // 1. Missing profile/google-oauth.json falls back to bundled.
        let (status, loaded) = check();
        assert!(status.ready);
        assert_eq!(status.source, "bundled");
        assert!(!status.imported);
        assert_eq!(
            loaded.as_ref().map(|c| c.client_id.as_str()),
            Some("bundled.apps.googleusercontent.com")
        );

        let imported_path = profile.join("google-oauth.json");

        // 2a. Oversized imported file must fail closed without falling back to bundled.
        fs::write(&imported_path, vec![b'a'; MAX_GOOGLE_OAUTH_FILE_BYTES + 1]).unwrap();
        let (status, loaded) = check();
        assert!(!status.ready);
        assert_eq!(status.source, "invalid");
        assert!(!status.imported);
        assert!(loaded.is_none());

        // 2b. Directory at profile/google-oauth.json must fail closed without falling back.
        fs::remove_file(&imported_path).unwrap();
        fs::create_dir(&imported_path).unwrap();
        let (status, loaded) = check();
        assert!(!status.ready);
        assert_eq!(status.source, "invalid");
        assert!(!status.imported);
        assert!(loaded.is_none());
        fs::remove_dir(&imported_path).unwrap();

        // 3. Symlink and hardlink (nlink > 1) on Unix must fail closed without falling back.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_valid, &imported_path).unwrap();
            let (status, loaded) = check();
            assert!(!status.ready);
            assert_eq!(status.source, "invalid");
            assert!(!status.imported);
            assert!(loaded.is_none());
            fs::remove_file(&imported_path).unwrap();

            fs::hard_link(&outside_valid, &imported_path).unwrap();
            let (status, loaded) = check();
            assert!(!status.ready);
            assert_eq!(status.source, "invalid");
            assert!(!status.imported);
            assert!(loaded.is_none());
            fs::remove_file(&imported_path).unwrap();
        }

        // Valid regular imported file takes precedence cleanly.
        fs::copy(&outside_valid, &imported_path).unwrap();
        let (status, loaded) = check();
        assert!(status.ready);
        assert_eq!(status.source, "imported");
        assert!(status.imported);
        assert_eq!(
            loaded.as_ref().map(|c| c.client_id.as_str()),
            Some("imported.apps.googleusercontent.com")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn loopback_callback_ignores_invalid_state_and_enforces_cancel_and_dos_bounds() {
        use std::net::TcpStream;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let send_req = |port: u16, req: &str| -> String {
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            s.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            resp
        };

        // 1. Invalid state / forged error / missing or empty code return 400 and keep listening.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for target in [
                "/api/calendar-oauth/google/callback?code=c1&state=wrong-state",
                "/api/calendar-oauth/google/callback?error=access_denied&state=wrong-state",
                "/api/calendar-oauth/google/callback?state=expected-state",
                "/api/calendar-oauth/google/callback?code=&state=expected-state",
            ] {
                let resp = send_req(
                    port,
                    &format!("GET {target} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"),
                );
                assert!(
                    resp.starts_with("HTTP/1.1 400"),
                    "unexpected response for {target}: {resp}"
                );
            }
            let ok_resp = send_req(
                port,
                &format!(
                    "GET /api/calendar-oauth/google/callback?code=ok-code&state=expected-state HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
                ),
            );
            assert!(ok_resp.starts_with("HTTP/1.1 200"), "{ok_resp}");
        });
        let code = await_loopback_callback_with_limits(
            listener,
            "/api/calendar-oauth/google/callback",
            "expected-state",
            Duration::from_secs(5),
            MAX_CALLBACK_REJECTED_REQUESTS,
        )
        .unwrap();
        assert_eq!(code, "ok-code");
        handle.join().unwrap();

        // 2. Valid state + error cancels immediately without waiting for timeout.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let resp = send_req(
                port,
                &format!(
                    "GET /api/calendar-oauth/google/callback?error=access_denied&state=expected-state HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
                ),
            );
            assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
        });
        let started = std::time::Instant::now();
        let err = await_loopback_callback_with_limits(
            listener,
            "/api/calendar-oauth/google/callback",
            "expected-state",
            Duration::from_secs(30),
            MAX_CALLBACK_REJECTED_REQUESTS,
        )
        .unwrap_err();
        assert_eq!(err.code, "oauth");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "valid-state cancel should return immediately, took {:?}",
            started.elapsed()
        );
        handle.join().unwrap();

        // 3a. Reaching max_rejected fails closed immediately.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for i in 0..4 {
                let resp = send_req(
                    port,
                    &format!(
                        "GET /api/calendar-oauth/google/callback?code=c{i}&state=wrong HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
                    ),
                );
                assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
            }
        });
        let err = await_loopback_callback_with_limits(
            listener,
            "/api/calendar-oauth/google/callback",
            "expected-state",
            Duration::from_secs(5),
            4,
        )
        .unwrap_err();
        assert_eq!(err.code, "oauth");
        handle.join().unwrap();

        // 3b. Continuous invalid loopback flood still obeys loop-top deadline.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_client = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let req = format!(
                "GET /api/calendar-oauth/google/callback?code=bad&state=wrong HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
            );
            while !stop_client.load(Ordering::Relaxed) {
                let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else {
                    break;
                };
                let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = s.set_write_timeout(Some(Duration::from_millis(200)));
                if s.write_all(req.as_bytes()).is_err() {
                    break;
                }
                let mut sink = [0u8; 256];
                let _ = s.read(&mut sink);
            }
        });
        let started = std::time::Instant::now();
        let err = await_loopback_callback_with_limits(
            listener,
            "/api/calendar-oauth/google/callback",
            "expected-state",
            Duration::from_millis(200),
            10_000,
        )
        .unwrap_err();
        stop.store(true, Ordering::Relaxed);
        assert_eq!(err.code, "oauth_timeout");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "flood must still honor deadline, took {:?}",
            started.elapsed()
        );
        handle.join().unwrap();
    }

    #[test]
    fn connect_calendar_pkce_rejects_partial_microsoft_scopes_without_secret_mutation() {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let responses = Arc::new(Mutex::new(VecDeque::from(vec![
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                json!({
                    "access_token": "partial-at",
                    "refresh_token": "partial-rt",
                    "expires_in": 3600,
                    "scope": "offline_access User.Read Mail.ReadWrite Mail.Send",
                })
            ),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                json!({ "userPrincipalName": "bob@example.invalid" })
            ),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                json!({
                    "access_token": "partial-at-2",
                    "refresh_token": "partial-rt-2",
                    "expires_in": 3600,
                    "scope": "offline_access User.Read Mail.ReadWrite Mail.Send",
                })
            ),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                json!({ "userPrincipalName": "bob@example.invalid" })
            ),
        ])));
        let resp_srv = Arc::clone(&responses);
        let server_handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let raw = resp_srv.lock().unwrap().pop_front().unwrap();
                stream.write_all(raw.as_bytes()).unwrap();
            }
        });

        let endpoints = OAuthEndpoints {
            google_authorize: format!("{base}/oauth/auth"),
            google_token: format!("{base}/oauth/token"),
            google_userinfo: format!("{base}/oauth/userinfo"),
            microsoft_authorize: format!("{base}/oauth/auth"),
            microsoft_token: format!("{base}/oauth/token"),
            microsoft_profile: format!("{base}/oauth/userinfo"),
        };
        let http = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let account = AccountRow {
            id: "m1".to_owned(),
            email: "bob@example.invalid".to_owned(),
            username: "bob@example.invalid".to_owned(),
            profile: "outlook".to_owned(),
            auth_kind: "oauth2".to_owned(),
            mail_transport: "imap".to_owned(),
            gmail_generation: None,
            imap_host: String::new(),
            smtp_host: String::new(),
            created_at: 1,
        };

        // Case 1: existing m1:bundle has only organize+vacation scopes, force_reauthorize = false.
        let bundle_no_cal = json!({
            "provider": "microsoft",
            "purpose": "bundle",
            "refreshToken": "old-rt-1",
            "accessToken": "old-at-1",
            "expiresAt": 1,
            "grantedScopes": "offline_access User.Read Mail.ReadWrite Mail.Send MailboxSettings.ReadWrite",
            "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
        })
        .to_string();
        let initial_1 = HashMap::from([("m1:bundle".to_owned(), bundle_no_cal)]);
        let secrets_1 = std::cell::RefCell::new(initial_1.clone());
        let threads = Arc::new(Mutex::new(Vec::new()));
        let mut open_1 =
            |auth_url: &str| spawn_loopback_callback_browser(auth_url, "ms-partial", &threads);
        let err_1 = connect_calendar_pkce(
            &account,
            false,
            None,
            &endpoints,
            &http,
            &|k| Ok(secrets_1.borrow().get(k).cloned()),
            &mut |k, v| {
                secrets_1.borrow_mut().insert(k.to_owned(), v.to_owned());
                Ok(())
            },
            &mut |k| Ok(secrets_1.borrow_mut().remove(k).is_some()),
            &mut open_1,
            &|_| Some(account.clone()),
        )
        .unwrap_err();
        assert_eq!(err_1.code, "scope_missing");
        assert_eq!(*secrets_1.borrow(), initial_1);

        // Case 2: existing m1:bundle HAS Calendars.ReadWrite, force_reauthorize = true.
        let bundle_with_cal = json!({
            "provider": "microsoft",
            "purpose": "bundle",
            "refreshToken": "old-rt-2",
            "accessToken": "old-at-2",
            "expiresAt": 1,
            "grantedScopes": BUNDLE_SCOPES_MICROSOFT,
            "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
        })
        .to_string();
        let initial_2 = HashMap::from([("m1:bundle".to_owned(), bundle_with_cal)]);
        let secrets_2 = std::cell::RefCell::new(initial_2.clone());
        let mut open_2 =
            |auth_url: &str| spawn_loopback_callback_browser(auth_url, "ms-partial", &threads);
        let err_2 = connect_calendar_pkce(
            &account,
            true,
            None,
            &endpoints,
            &http,
            &|k| Ok(secrets_2.borrow().get(k).cloned()),
            &mut |k, v| {
                secrets_2.borrow_mut().insert(k.to_owned(), v.to_owned());
                Ok(())
            },
            &mut |k| Ok(secrets_2.borrow_mut().remove(k).is_some()),
            &mut open_2,
            &|_| Some(account.clone()),
        )
        .unwrap_err();
        assert_eq!(err_2.code, "scope_missing");
        assert_eq!(*secrets_2.borrow(), initial_2);
        assert!(!secrets_2.borrow().contains_key("m1:calendar"));

        for h in threads.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        server_handle.join().unwrap();
    }

    #[test]
    fn decode_scope_text_handles_plus_only_and_double_encoded_scopes() {
        let ms_plus = "offline_access+User.Read+Calendars.ReadWrite";
        let ms_decoded = decode_scope_text(ms_plus);
        assert_eq!(ms_decoded, "offline_access User.Read Calendars.ReadWrite");
        assert!(has_purpose_scopes(ms_plus, Provider::Microsoft, "calendar"));

        let google_plus = "openid+email+https://www.googleapis.com/auth/calendar.calendarlist.readonly+https://www.googleapis.com/auth/calendar.events";
        let google_decoded = decode_scope_text(google_plus);
        assert_eq!(
            google_decoded,
            "openid email https://www.googleapis.com/auth/calendar.calendarlist.readonly https://www.googleapis.com/auth/calendar.events"
        );
        assert!(has_purpose_scopes(
            google_plus,
            Provider::Google,
            "calendar"
        ));

        let ms_double = "offline_access%2520User.Read%2BCalendars.ReadWrite";
        assert_eq!(
            decode_scope_text(ms_double),
            "offline_access User.Read Calendars.ReadWrite"
        );
        assert!(has_purpose_scopes(
            ms_double,
            Provider::Microsoft,
            "calendar"
        ));

        let google_mixed = "openid%2Bemail%2Bhttps%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcalendar.calendarlist.readonly%2Bhttps%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcalendar.events";
        assert_eq!(
            decode_scope_text(google_mixed),
            "openid email https://www.googleapis.com/auth/calendar.calendarlist.readonly https://www.googleapis.com/auth/calendar.events"
        );
        assert!(has_purpose_scopes(
            google_mixed,
            Provider::Google,
            "calendar"
        ));
    }

    fn spawn_loopback_callback_browser(
        auth_url: &str,
        code: &str,
        threads: &std::sync::Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    ) -> Result<(), String> {
        let parsed = Url::parse(auth_url).map_err(|e| e.to_string())?;
        let mut redirect_uri = None;
        let mut state = None;
        for (k, v) in parsed.query_pairs() {
            if k == "redirect_uri" {
                redirect_uri = Some(v.into_owned());
            } else if k == "state" {
                state = Some(v.into_owned());
            }
        }
        let redirect = Url::parse(&redirect_uri.unwrap()).map_err(|e| e.to_string())?;
        let cb_port = redirect.port().unwrap();
        let cb_path = redirect.path().to_owned();
        let st = state.unwrap();
        let owned_code = code.to_owned();
        let h = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, cb_port)).unwrap();
            let req = format!(
                "GET {cb_path}?code={owned_code}&state={st} HTTP/1.1\r\nHost: localhost:{cb_port}\r\nConnection: close\r\n\r\n"
            );
            s.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
        });
        threads.lock().unwrap().push(h);
        Ok(())
    }

    #[test]
    fn oauth_http_truncated_and_oversized_bodies_preserve_retryable_semantics() {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let oversized_len = MAX_OAUTH_HTTP_BODY_BYTES + 1;
        let scripted: Vec<Vec<u8>> = vec![
            // 1. exchange_refresh_token: 200 truncated body (Transport)
            b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"access_token\":\"abc".to_vec(),
            // 2a. exchange_refresh_token: 200 TooLarge
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {oversized_len}\r\nConnection: close\r\n\r\n"
            )
            .into_bytes(),
            // 2b. exchange_refresh_token: 502 TooLarge (must remain retryable)
            format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: {oversized_len}\r\nConnection: close\r\n\r\n"
            )
            .into_bytes(),
            // 3a. connect_calendar_pkce /token: 200 truncated body (Transport)
            b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"access_token\":\"abc".to_vec(),
            // 3b-1. connect_calendar_pkce /token: valid 200
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                json!({
                    "access_token": "ok-at",
                    "refresh_token": "ok-rt",
                    "expires_in": 3600,
                    "scope": BUNDLE_SCOPES_MICROSOFT,
                })
            )
            .into_bytes(),
            // 3b-2. connect_calendar_pkce /userinfo: 200 truncated body (Transport)
            b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"userPrincipalName\":\"bob".to_vec(),
        ];
        let queue = Arc::new(Mutex::new(VecDeque::from(scripted)));
        let queue_srv = Arc::clone(&queue);
        let total = queue.lock().unwrap().len();
        let server_handle = std::thread::spawn(move || {
            for _ in 0..total {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let raw = queue_srv.lock().unwrap().pop_front().unwrap();
                let _ = stream.write_all(&raw);
                let _ = stream.flush();
            }
        });

        let endpoints = OAuthEndpoints {
            google_authorize: format!("{base}/oauth/auth"),
            google_token: format!("{base}/oauth/token"),
            google_userinfo: format!("{base}/oauth/userinfo"),
            microsoft_authorize: format!("{base}/oauth/auth"),
            microsoft_token: format!("{base}/oauth/token"),
            microsoft_profile: format!("{base}/oauth/userinfo"),
        };
        let http = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let prev = GrantRecord {
            provider: "microsoft".to_owned(),
            purpose: "bundle".to_owned(),
            refresh_token: "old-rt".to_owned(),
            access_token: "old-at".to_owned(),
            expires_at: 1,
            granted_scopes: BUNDLE_SCOPES_MICROSOFT.to_owned(),
            requested_scopes: BUNDLE_SCOPES_MICROSOFT.to_owned(),
            google_client_id: None,
        };

        // 1. 200 truncated -> provider, status 200, retryable true
        let err = exchange_refresh_token(&http, &endpoints, Provider::Microsoft, &prev, None)
            .unwrap_err();
        assert_eq!(err.code, "provider");
        assert_eq!(err.status, 200);
        assert!(err.retryable);

        // 2a. 200 TooLarge -> provider, status 200, retryable false
        let err = exchange_refresh_token(&http, &endpoints, Provider::Microsoft, &prev, None)
            .unwrap_err();
        assert_eq!(err.code, "provider");
        assert_eq!(err.status, 200);
        assert!(!err.retryable);

        // 2b. 502 TooLarge -> provider, status 502, retryable true
        let err = exchange_refresh_token(&http, &endpoints, Provider::Microsoft, &prev, None)
            .unwrap_err();
        assert_eq!(err.code, "provider");
        assert_eq!(err.status, 502);
        assert!(err.retryable);

        let account = AccountRow {
            id: "m1".to_owned(),
            email: "bob@example.invalid".to_owned(),
            username: "bob@example.invalid".to_owned(),
            profile: "outlook".to_owned(),
            auth_kind: "oauth2".to_owned(),
            mail_transport: "imap".to_owned(),
            gmail_generation: None,
            imap_host: String::new(),
            smtp_host: String::new(),
            created_at: 1,
        };
        let cb_threads = Arc::new(Mutex::new(Vec::new()));
        let mut open_cb =
            |auth_url: &str| spawn_loopback_callback_browser(auth_url, "ok", &cb_threads);
        let secrets = std::cell::RefCell::new(HashMap::<String, String>::new());

        // 3a. /token 200 truncated -> provider, status 200, retryable true
        let err = connect_calendar_pkce(
            &account,
            false,
            None,
            &endpoints,
            &http,
            &|k| Ok(secrets.borrow().get(k).cloned()),
            &mut |k, v| {
                secrets.borrow_mut().insert(k.to_owned(), v.to_owned());
                Ok(())
            },
            &mut |k| Ok(secrets.borrow_mut().remove(k).is_some()),
            &mut open_cb,
            &|_| Some(account.clone()),
        )
        .unwrap_err();
        assert_eq!(err.code, "provider");
        assert_eq!(err.status, 200);
        assert!(err.retryable);
        assert!(!err.message.contains("offline access"));

        // 3b. /userinfo 200 truncated -> provider, status 200, retryable true (not account_mismatch)
        let err = connect_calendar_pkce(
            &account,
            false,
            None,
            &endpoints,
            &http,
            &|k| Ok(secrets.borrow().get(k).cloned()),
            &mut |k, v| {
                secrets.borrow_mut().insert(k.to_owned(), v.to_owned());
                Ok(())
            },
            &mut |k| Ok(secrets.borrow_mut().remove(k).is_some()),
            &mut open_cb,
            &|_| Some(account.clone()),
        )
        .unwrap_err();
        assert_eq!(err.code, "provider");
        assert_eq!(err.status, 200);
        assert!(err.retryable);

        for h in cb_threads.lock().unwrap().drain(..) {
            h.join().unwrap();
        }
        server_handle.join().unwrap();
    }

    #[test]
    fn block_on_reuses_shared_tokio_runtime() {
        let id1 = block_on(async { tokio::runtime::Handle::current().id() }).unwrap();
        let id2 = block_on(async { tokio::runtime::Handle::current().id() }).unwrap();
        assert_eq!(id1, id2);
    }

    #[test]
    fn block_on_works_inside_outer_tokio_runtime_and_concurrently() {
        let outer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outer_id = outer.handle().id();
        let inner_id = outer.block_on(async {
            block_on(async { tokio::runtime::Handle::current().id() }).unwrap()
        });
        assert_ne!(outer_id, inner_id);

        // Concurrent caller threads must make progress simultaneously on the reactor
        // instead of deadlocking behind a single-thread runtime mutex.
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate_waiter = gate.clone();
        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let ready_waiter = ready.clone();

        let t1 = std::thread::spawn(move || {
            block_on(async move {
                let notified = gate_waiter.notified();
                ready_waiter.wait();
                tokio::time::timeout(Duration::from_secs(2), notified)
                    .await
                    .is_ok()
            })
            .unwrap()
        });
        ready.wait();
        block_on(async move {
            gate.notify_one();
        })
        .unwrap();
        assert!(
            t1.join().unwrap(),
            "concurrent block_on waiter must complete"
        );
    }
}
