use crate::{
    consent_client::{resolve_ai_http_client, run_ai_future_on_host},
    store::{clean_collapsed, clip_str, iso_from_ms, now_ms, read_regular_text_bounded},
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const DAY_MS: u64 = 86_400_000;
const LOOKBACK_MS: u64 = DAY_MS;
const LOOKAHEAD_MS: u64 = 14 * DAY_MS;
const MAX_CALENDAR_EVENTS: usize = 40;
const MAX_CALENDAR_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_GOOGLE_OAUTH_FILE_BYTES: u64 = 64 * 1024;
const MAX_OAUTH_EXPIRES_IN_SECS: i64 = 365 * 24 * 60 * 60;
const CALENDAR_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_REFRESH_SKEW_MS: i64 = 60_000;

const GOOGLE_CALENDAR_EVENTS_URL: &str =
    "https://www.googleapis.com/calendar/v3/calendars/primary/events";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const MICROSOFT_CALENDAR_VIEW_URL: &str =
    "https://graph.microsoft.com/v1.0/me/calendar/calendarView";
const MICROSOFT_TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const MICROSOFT_CLIENT_ID: &str =
    include_str!("../../../shared/microsoft-client-id.txt").trim_ascii();
const BUNDLE_SCOPES_MICROSOFT: &str =
    "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite MailboxSettings.ReadWrite Mail.Read";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CalendarProvider {
    Google,
    Microsoft,
}

impl CalendarProvider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Microsoft => "microsoft",
        }
    }
}

#[derive(Clone, Debug)]
struct CalendarEndpoints {
    google_events: String,
    google_token: String,
    microsoft_view: String,
    microsoft_token: String,
}

impl Default for CalendarEndpoints {
    fn default() -> Self {
        Self {
            google_events: GOOGLE_CALENDAR_EVENTS_URL.to_owned(),
            google_token: GOOGLE_TOKEN_URL.to_owned(),
            microsoft_view: MICROSOFT_CALENDAR_VIEW_URL.to_owned(),
            microsoft_token: MICROSOFT_TOKEN_URL.to_owned(),
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_ENDPOINTS: std::cell::RefCell<Option<CalendarEndpoints>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_calendar_endpoints<F, R>(
    google_events: &str,
    google_token: &str,
    microsoft_view: &str,
    microsoft_token: &str,
    f: F,
) -> R
where
    F: FnOnce() -> R,
{
    let prev = TEST_ENDPOINTS.with(|cell| {
        cell.replace(Some(CalendarEndpoints {
            google_events: google_events.to_owned(),
            google_token: google_token.to_owned(),
            microsoft_view: microsoft_view.to_owned(),
            microsoft_token: microsoft_token.to_owned(),
        }))
    });
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    TEST_ENDPOINTS.with(|cell| {
        cell.replace(prev);
    });
    match res {
        Ok(val) => val,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn active_endpoints() -> CalendarEndpoints {
    #[cfg(test)]
    if let Some(ep) = TEST_ENDPOINTS.with(|cell| cell.borrow().clone()) {
        return ep;
    }
    CalendarEndpoints::default()
}

#[derive(Clone, Debug)]
struct ParsedGrant {
    raw_obj: Map<String, Value>,
    access_token: String,
    refresh_token: String,
    expires_at: i64,
    granted_scopes: String,
    requested_scopes: String,
    google_client_id: Option<String>,
}

fn parse_grant(raw: Option<&str>) -> Option<ParsedGrant> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let access_token = obj
        .get("accessToken")
        .or_else(|| obj.get("access_token"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let refresh_token = obj
        .get("refreshToken")
        .or_else(|| obj.get("refresh_token"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let expires_at = obj
        .get("expiresAt")
        .or_else(|| obj.get("expires_at"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let granted_scopes = obj
        .get("grantedScopes")
        .or_else(|| obj.get("granted_scopes"))
        .or_else(|| obj.get("scope"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let requested_scopes = obj
        .get("requestedScopes")
        .or_else(|| obj.get("requested_scopes"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let google_client_id = obj
        .get("googleClientId")
        .or_else(|| obj.get("google_client_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if access_token.is_empty() && refresh_token.is_empty() {
        return None;
    }
    Some(ParsedGrant {
        raw_obj: obj.clone(),
        access_token,
        refresh_token,
        expires_at,
        granted_scopes,
        requested_scopes,
        google_client_id,
    })
}

fn account_connection_fingerprint(acc: &Value) -> String {
    let str_field = |snake: &str, camel: &str| -> &str {
        acc.get(snake)
            .or_else(|| acc.get(camel))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let created_at = acc
        .get("created_at")
        .or_else(|| acc.get("createdAt"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let gmail_generation = acc
        .get("gmail_generation")
        .or_else(|| acc.get("gmailGeneration"))
        .and_then(Value::as_i64);
    json!([
        str_field("id", "id"),
        created_at,
        str_field("email", "email"),
        str_field("username", "username"),
        str_field("profile", "profile"),
        str_field("auth_kind", "authKind"),
        str_field("mail_transport", "mailTransport"),
        gmail_generation,
        str_field("imap_host", "imapHost"),
        str_field("smtp_host", "smtpHost"),
    ])
    .to_string()
}

fn provider_of_account(acc: &Value) -> Option<CalendarProvider> {
    let profile = acc
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let auth_kind = acc
        .get("auth_kind")
        .or_else(|| acc.get("authKind"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let imap_host = acc
        .get("imap_host")
        .or_else(|| acc.get("imapHost"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let email = acc
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    if profile == "gmail"
        || profile == "google"
        || imap_host.contains("gmail.com")
        || imap_host.contains("googlemail.com")
        || (auth_kind == "oauth2"
            && (email.ends_with("@gmail.com") || email.ends_with("@googlemail.com")))
    {
        return Some(CalendarProvider::Google);
    }
    if profile == "outlook"
        || profile == "microsoft"
        || profile == "office365"
        || imap_host.contains("outlook.office365.com")
        || imap_host.contains("office365.com")
    {
        return Some(CalendarProvider::Microsoft);
    }
    None
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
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

fn decode_scope_text(value: &str) -> String {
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

fn strip_prefix_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        .then(|| value.get(prefix.len()..))
        .flatten()
}

fn normalize_scope_token(scope: &str) -> String {
    let mut s = scope.trim().to_owned();
    if let Some(rest) = strip_prefix_ci(&s, "https://graph.microsoft.com/") {
        s = rest.to_owned();
    } else if let Some(rest) = strip_prefix_ci(&s, "00000003-0000-0000-c000-000000000000/") {
        s = rest.to_owned();
    }
    s.trim_end_matches('/').to_ascii_lowercase()
}

fn has_calendar_scope(provider: CalendarProvider, scopes: &str) -> bool {
    decode_scope_text(scopes)
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|tok| !tok.is_empty())
        .any(|tok| {
            let low = normalize_scope_token(tok);
            match provider {
                CalendarProvider::Google => {
                    low == "https://www.googleapis.com/auth/calendar.events"
                        || low == "https://www.googleapis.com/auth/calendar.events.readonly"
                        || low == "https://www.googleapis.com/auth/calendar.readonly"
                        || low == "https://www.googleapis.com/auth/calendar"
                }
                CalendarProvider::Microsoft => {
                    low == "calendars.readwrite" || low == "calendars.read"
                }
            }
        })
}

fn find_calendar_grant(
    host: &dyn SpokeHost,
    account_id: &str,
    provider: CalendarProvider,
    google_client_id: Option<&str>,
) -> Option<(String, ParsedGrant)> {
    let candidates: &[&str] = match provider {
        CalendarProvider::Google => &["calendar", "bundle", ""],
        CalendarProvider::Microsoft => &["bundle", "calendar"],
    };
    for &suffix in candidates {
        let key = if suffix.is_empty() {
            account_id.to_owned()
        } else {
            format!("{account_id}:{suffix}")
        };
        let Ok(raw) = host.read_secret(&key) else {
            continue;
        };
        if let Some(grant) = parse_grant(raw.as_deref()) {
            if !has_calendar_scope(provider, &grant.granted_scopes) {
                continue;
            }
            if provider == CalendarProvider::Google
                && !google_client_id
                    .is_some_and(|cid| grant.google_client_id.as_deref() == Some(cid))
            {
                continue;
            }
            return Some((key, grant));
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BundledOauthCandidate {
    anchor: PathBuf,
    path: PathBuf,
}

fn is_real_non_symlink_dir(path: &Path) -> bool {
    morrow_fs_guard::ensure_clean_dir_chain(path).is_ok()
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

fn parse_google_desktop_json(raw: &str) -> Option<(String, String)> {
    let parsed: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let obj = parsed.as_object()?;
    if obj
        .get("web")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
    {
        return None;
    }
    let node = obj
        .get("installed")
        .and_then(Value::as_object)
        .unwrap_or(obj);
    let client_id = node
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let client_secret = node
        .get("client_secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !client_id.ends_with(".apps.googleusercontent.com") || client_secret.is_empty() {
        return None;
    }
    Some((client_id.to_owned(), client_secret.to_owned()))
}

fn load_google_oauth_client_from_sources(
    env_file: Option<&str>,
    env_json: Option<&str>,
    profile_dir: Option<&Path>,
    bundled_candidates: &[BundledOauthCandidate],
) -> Option<(String, String)> {
    if let Some(trimmed) = env_file.map(str::trim).filter(|s| !s.is_empty()) {
        let raw = read_regular_text_bounded(Path::new(trimmed), MAX_GOOGLE_OAUTH_FILE_BYTES)
            .ok()
            .flatten()?;
        return parse_google_desktop_json(&raw);
    }
    if let Some(trimmed) = env_json.map(str::trim).filter(|s| !s.is_empty()) {
        return parse_google_desktop_json(trimmed);
    }
    if let Some(dir) = profile_dir {
        let path = dir.join("google-oauth.json");
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok(_) => {
                let raw = read_regular_text_bounded(&path, MAX_GOOGLE_OAUTH_FILE_BYTES)
                    .ok()
                    .flatten()?;
                return parse_google_desktop_json(&raw);
            }
        }
    }
    for candidate in bundled_candidates {
        match fs::symlink_metadata(&candidate.path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
            Ok(_) => {
                if !is_safe_bundled_candidate(candidate) {
                    return None;
                }
                let raw = read_regular_text_bounded(&candidate.path, MAX_GOOGLE_OAUTH_FILE_BYTES)
                    .ok()
                    .flatten()?;
                return parse_google_desktop_json(&raw);
            }
        }
    }
    None
}

fn load_google_oauth_client(profile_dir: &Path) -> Option<(String, String)> {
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
    load_google_oauth_client_from_sources(
        env_file.as_deref(),
        env_json.as_deref(),
        Some(profile_dir),
        &bundled_google_oauth_candidates(),
    )
}

struct CalendarGrantSnapshot {
    account_id: String,
    connection_fingerprint: String,
    google_client_id: Option<String>,
    secrets: HashMap<String, Option<String>>,
}

impl CalendarGrantSnapshot {
    fn capture(
        host: &dyn SpokeHost,
        acc: &Value,
        account_id: &str,
        google_client_id: Option<String>,
    ) -> Result<Self, ()> {
        let mut secrets = HashMap::new();
        let mut keys = vec![account_id.to_owned()];
        for purpose in ["bundle", "calendar", "organize", "rules", "vacation"] {
            keys.push(format!("{account_id}:{purpose}"));
        }
        for key in keys {
            let val = host.read_secret(&key).map_err(|_| ())?;
            secrets.insert(key, val);
        }
        Ok(Self {
            account_id: account_id.to_owned(),
            connection_fingerprint: account_connection_fingerprint(acc),
            google_client_id,
            secrets,
        })
    }

    fn verify_current(&self, host: &dyn SpokeHost, profile_dir: &Path) -> bool {
        let current_client = load_google_oauth_client(profile_dir).map(|(id, _)| id);
        if current_client != self.google_client_id {
            return false;
        }
        let Ok(Value::Array(accounts)) = host.list_accounts() else {
            return false;
        };
        let current_acct = accounts
            .iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(self.account_id.as_str()));
        if current_acct
            .is_none_or(|a| account_connection_fingerprint(a) != self.connection_fingerprint)
        {
            return false;
        }
        !self
            .secrets
            .iter()
            .any(|(k, v)| host.read_secret(k).map(|cur| &cur != v).unwrap_or(true))
    }
}

fn expires_at_from_seconds(now_epoch_ms: i64, raw_expires_in: Option<i64>) -> i64 {
    let expires_in = raw_expires_in
        .unwrap_or(3600)
        .clamp(60, MAX_OAUTH_EXPIRES_IN_SECS);
    now_epoch_ms.saturating_add(expires_in.saturating_mul(1000))
}

#[derive(Clone, Debug)]
struct RefreshedToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: i64,
    granted_scopes: Option<String>,
}

fn apply_refreshed_token(
    grant: &ParsedGrant,
    provider: CalendarProvider,
    refreshed: &RefreshedToken,
) -> String {
    let mut obj = grant.raw_obj.clone();
    obj.remove("access_token");
    obj.remove("refresh_token");
    obj.remove("expires_at");
    obj.remove("granted_scopes");
    obj.insert("accessToken".to_owned(), json!(refreshed.access_token));
    let next_refresh = refreshed
        .refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&grant.refresh_token);
    obj.insert("refreshToken".to_owned(), json!(next_refresh));
    obj.insert("expiresAt".to_owned(), json!(refreshed.expires_at));
    let next_scopes = refreshed
        .granted_scopes
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&grant.granted_scopes);
    obj.insert("grantedScopes".to_owned(), json!(next_scopes));
    if !obj.contains_key("provider") {
        obj.insert("provider".to_owned(), json!(provider.as_str()));
    }
    Value::Object(obj).to_string()
}

async fn read_bounded_response(mut resp: reqwest::Response) -> Result<Vec<u8>, ()> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_CALENDAR_RESPONSE_BYTES as u64)
    {
        return Err(());
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| ())? {
        if out.len().saturating_add(chunk.len()) > MAX_CALENDAR_RESPONSE_BYTES {
            return Err(());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn refresh_access_token(
    client: &reqwest::Client,
    endpoints: &CalendarEndpoints,
    provider: CalendarProvider,
    grant: &ParsedGrant,
    google_client: Option<&(String, String)>,
    now_epoch_ms: i64,
) -> Option<RefreshedToken> {
    if grant.refresh_token.is_empty() {
        return None;
    }
    let (url, form): (&str, Vec<(&str, String)>) = match provider {
        CalendarProvider::Google => {
            let (cid, csecret) = google_client?;
            if grant.google_client_id.as_deref() != Some(cid.as_str()) {
                return None;
            }
            let mut params = vec![
                ("grant_type", "refresh_token".to_owned()),
                ("refresh_token", grant.refresh_token.clone()),
                ("client_id", cid.clone()),
            ];
            if !csecret.is_empty() {
                params.push(("client_secret", csecret.clone()));
            }
            (&endpoints.google_token, params)
        }
        CalendarProvider::Microsoft => {
            if MICROSOFT_CLIENT_ID.is_empty() {
                return None;
            }
            let scope = if grant.requested_scopes.is_empty() {
                BUNDLE_SCOPES_MICROSOFT.to_owned()
            } else {
                grant.requested_scopes.clone()
            };
            (
                &endpoints.microsoft_token,
                vec![
                    ("grant_type", "refresh_token".to_owned()),
                    ("refresh_token", grant.refresh_token.clone()),
                    ("client_id", MICROSOFT_CLIENT_ID.to_owned()),
                    ("scope", scope),
                ],
            )
        }
    };
    let resp = client
        .post(url)
        .timeout(CALENDAR_REQUEST_TIMEOUT)
        .header("accept", "application/json")
        .form(&form)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = read_bounded_response(resp).await.ok()?;
    let json: Value = serde_json::from_slice(&bytes).ok()?;
    let access_token = json
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)?;
    let refresh_token = json
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let expires_at = expires_at_from_seconds(now_epoch_ms, json["expires_in"].as_i64());
    let granted_scopes = json
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Some(RefreshedToken {
        access_token,
        refresh_token,
        expires_at,
        granted_scopes,
    })
}

fn clean_calendar_text(raw: &str, max: usize) -> String {
    let spaced = raw.replace(['\r', '\n', '\t'], " ");
    clean_collapsed(&spaced, max)
}

fn normalize_google_event(item: &Value, account_id: &str) -> Option<Value> {
    if item.get("status").and_then(Value::as_str) == Some("cancelled") {
        return None;
    }
    let start_obj = item.get("start")?;
    let (start, all_day) = if let Some(dt) = start_obj.get("dateTime").and_then(Value::as_str) {
        (dt, false)
    } else if let Some(d) = start_obj.get("date").and_then(Value::as_str) {
        (d, true)
    } else {
        return None;
    };
    let start = clip_str(start, 40);
    if start.is_empty() {
        return None;
    }
    let end = item
        .get("end")
        .and_then(|e| {
            e.get("dateTime")
                .or_else(|| e.get("date"))
                .and_then(Value::as_str)
        })
        .map(|s| clip_str(s, 40))
        .unwrap_or_default();
    let title = clean_calendar_text(
        item.get("summary")
            .and_then(Value::as_str)
            .unwrap_or("(No title)"),
        160,
    );
    let location = clean_calendar_text(
        item.get("location").and_then(Value::as_str).unwrap_or(""),
        120,
    );
    let id = clip_str(item.get("id").and_then(Value::as_str).unwrap_or(""), 120);
    Some(json!({
        "id": id,
        "title": if title.is_empty() { "(No title)".to_owned() } else { title },
        "start": start,
        "end": end,
        "allDay": all_day,
        "location": location,
        "accountId": clip_str(account_id, 120),
        "provider": CalendarProvider::Google.as_str(),
    }))
}

fn normalize_microsoft_event(item: &Value, account_id: &str) -> Option<Value> {
    if item.get("isCancelled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let start = item
        .get("start")
        .and_then(|s| s.get("dateTime"))
        .and_then(Value::as_str)
        .map(|s| clip_str(s, 40))
        .unwrap_or_default();
    if start.is_empty() {
        return None;
    }
    let end = item
        .get("end")
        .and_then(|e| e.get("dateTime"))
        .and_then(Value::as_str)
        .map(|s| clip_str(s, 40))
        .unwrap_or_default();
    let all_day = item.get("isAllDay").and_then(Value::as_bool) == Some(true);
    let title = clean_calendar_text(
        item.get("subject")
            .and_then(Value::as_str)
            .unwrap_or("(No title)"),
        160,
    );
    let location = clean_calendar_text(
        item.get("location")
            .and_then(|l| l.get("displayName"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        120,
    );
    let id = clip_str(item.get("id").and_then(Value::as_str).unwrap_or(""), 120);
    Some(json!({
        "id": id,
        "title": if title.is_empty() { "(No title)".to_owned() } else { title },
        "start": start,
        "end": end,
        "allDay": all_day,
        "location": location,
        "accountId": clip_str(account_id, 120),
        "provider": CalendarProvider::Microsoft.as_str(),
    }))
}

struct FetchAccountOutcome {
    events: Result<Vec<Value>, ()>,
    refreshed_secret_json: Option<String>,
}

fn build_calendar_request(
    client: &reqwest::Client,
    endpoints: &CalendarEndpoints,
    provider: CalendarProvider,
    token: &str,
    time_min: &str,
    time_max: &str,
) -> reqwest::RequestBuilder {
    match provider {
        CalendarProvider::Google => client
            .get(&endpoints.google_events)
            .timeout(CALENDAR_REQUEST_TIMEOUT)
            .bearer_auth(token)
            .query(&[
                ("timeMin", time_min),
                ("timeMax", time_max),
                ("singleEvents", "true"),
                ("orderBy", "startTime"),
                ("maxResults", "40"),
            ]),
        CalendarProvider::Microsoft => client
            .get(&endpoints.microsoft_view)
            .timeout(CALENDAR_REQUEST_TIMEOUT)
            .bearer_auth(token)
            .header("Prefer", "outlook.timezone=\"UTC\"")
            .query(&[
                ("startDateTime", time_min),
                ("endDateTime", time_max),
                ("$top", "40"),
                (
                    "$select",
                    "id,subject,start,end,isAllDay,location,showAs,isCancelled",
                ),
            ]),
    }
}

async fn fetch_account_events(
    client: reqwest::Client,
    endpoints: CalendarEndpoints,
    account_id: String,
    provider: CalendarProvider,
    grant: ParsedGrant,
    google_client: Option<(String, String)>,
    time_min: String,
    time_max: String,
    now_epoch_ms: i64,
) -> FetchAccountOutcome {
    if provider == CalendarProvider::Google
        && !google_client
            .as_ref()
            .is_some_and(|(cid, _)| grant.google_client_id.as_deref() == Some(cid.as_str()))
    {
        return FetchAccountOutcome {
            events: Err(()),
            refreshed_secret_json: None,
        };
    }

    let mut refreshed_secret_json: Option<String> = None;
    let mut did_refresh = false;
    let mut token = if !grant.access_token.is_empty()
        && grant.expires_at > now_epoch_ms.saturating_add(TOKEN_REFRESH_SKEW_MS)
    {
        grant.access_token.clone()
    } else {
        let Some(refreshed) = refresh_access_token(
            &client,
            &endpoints,
            provider,
            &grant,
            google_client.as_ref(),
            now_epoch_ms,
        )
        .await
        else {
            return FetchAccountOutcome {
                events: Err(()),
                refreshed_secret_json: None,
            };
        };
        refreshed_secret_json = Some(apply_refreshed_token(&grant, provider, &refreshed));
        did_refresh = true;
        refreshed.access_token
    };

    let mut resp = match build_calendar_request(
        &client, &endpoints, provider, &token, &time_min, &time_max,
    )
    .send()
    .await
    {
        Ok(r) => r,
        Err(_) => {
            return FetchAccountOutcome {
                events: Err(()),
                refreshed_secret_json,
            };
        }
    };

    if resp.status() == reqwest::StatusCode::UNAUTHORIZED
        && !did_refresh
        && !grant.refresh_token.is_empty()
    {
        let Some(refreshed) = refresh_access_token(
            &client,
            &endpoints,
            provider,
            &grant,
            google_client.as_ref(),
            now_epoch_ms,
        )
        .await
        else {
            return FetchAccountOutcome {
                events: Err(()),
                refreshed_secret_json,
            };
        };
        refreshed_secret_json = Some(apply_refreshed_token(&grant, provider, &refreshed));
        token = refreshed.access_token;
        resp = match build_calendar_request(
            &client, &endpoints, provider, &token, &time_min, &time_max,
        )
        .send()
        .await
        {
            Ok(r) => r,
            Err(_) => {
                return FetchAccountOutcome {
                    events: Err(()),
                    refreshed_secret_json,
                };
            }
        };
    }

    if !resp.status().is_success() {
        return FetchAccountOutcome {
            events: Err(()),
            refreshed_secret_json,
        };
    }
    let Ok(bytes) = read_bounded_response(resp).await else {
        return FetchAccountOutcome {
            events: Err(()),
            refreshed_secret_json,
        };
    };
    let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
        return FetchAccountOutcome {
            events: Err(()),
            refreshed_secret_json,
        };
    };

    let Some(items) = (match provider {
        CalendarProvider::Google => parsed.get("items").and_then(Value::as_array),
        CalendarProvider::Microsoft => parsed.get("value").and_then(Value::as_array),
    }) else {
        return FetchAccountOutcome {
            events: Err(()),
            refreshed_secret_json,
        };
    };

    let mut events = Vec::new();
    for item in items {
        let normalized = match provider {
            CalendarProvider::Google => normalize_google_event(item, &account_id),
            CalendarProvider::Microsoft => normalize_microsoft_event(item, &account_id),
        };
        if let Some(ev) = normalized {
            events.push(ev);
            if events.len() >= MAX_CALENDAR_EVENTS {
                break;
            }
        }
    }
    FetchAccountOutcome {
        events: Ok(events),
        refreshed_secret_json,
    }
}

/// Fetch bounded upcoming calendar events for calendar-enabled skills.
/// Returns `(calendar_note, events)` and fails closed (never leaking tokens or raw HTTP errors).
pub fn fetch_skill_calendar_context(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
) -> (String, Vec<Value>) {
    let accounts = match host.list_accounts() {
        Ok(Value::Array(rows)) => rows,
        _ => {
            return (
                "No calendar grant. This plan uses mail only.".to_owned(),
                Vec::new(),
            );
        }
    };

    let google_client = load_google_oauth_client(profile_dir);
    let google_client_id = google_client.as_ref().map(|(id, _)| id.clone());

    let mut targets: Vec<(Value, String, CalendarProvider, String, ParsedGrant)> = Vec::new();
    for acc in &accounts {
        let Some(id) = acc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(provider) = provider_of_account(acc) else {
            continue;
        };
        if let Some((secret_key, grant)) =
            find_calendar_grant(host, id, provider, google_client_id.as_deref())
        {
            targets.push((acc.clone(), id.to_owned(), provider, secret_key, grant));
        }
    }

    if targets.is_empty() {
        return (
            "No calendar grant. This plan uses mail only.".to_owned(),
            Vec::new(),
        );
    }

    let now = now_ms();
    let time_min = iso_from_ms(now.saturating_sub(LOOKBACK_MS));
    let time_max = iso_from_ms(now.saturating_add(LOOKAHEAD_MS));
    let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);
    let endpoints = active_endpoints();

    let mut all_events = Vec::new();
    let mut succeeded = 0usize;

    for (acc, account_id, provider, secret_key, grant) in targets {
        let Ok(snapshot) =
            CalendarGrantSnapshot::capture(host, &acc, &account_id, google_client_id.clone())
        else {
            continue;
        };
        if !snapshot.verify_current(host, profile_dir) {
            continue;
        }
        let url_for_client = match provider {
            CalendarProvider::Google => &endpoints.google_events,
            CalendarProvider::Microsoft => &endpoints.microsoft_view,
        };
        let Ok(client) = resolve_ai_http_client(Some(host), url_for_client) else {
            continue;
        };
        let fut = fetch_account_events(
            client,
            endpoints.clone(),
            account_id,
            provider,
            grant,
            google_client.clone(),
            time_min.clone(),
            time_max.clone(),
            now_i64,
        );
        if let Ok(outcome) = run_ai_future_on_host(Some(host), fut) {
            let snapshot_ok = snapshot.verify_current(host, profile_dir);
            if let Some(updated_json) = outcome.refreshed_secret_json {
                if snapshot_ok {
                    let _ = host.write_secret(&secret_key, &updated_json);
                }
            }
            if snapshot_ok {
                if let Ok(mut evs) = outcome.events {
                    succeeded += 1;
                    all_events.append(&mut evs);
                }
            }
        }
    }

    if succeeded == 0 {
        return (
            "Calendar unavailable right now. This plan uses mail only.".to_owned(),
            Vec::new(),
        );
    }

    all_events.sort_by(|a, b| {
        a["start"]
            .as_str()
            .unwrap_or("")
            .cmp(b["start"].as_str().unwrap_or(""))
    });
    all_events.truncate(MAX_CALENDAR_EVENTS);

    if all_events.is_empty() {
        (
            "Calendar connected. No upcoming events in the next 14 days.".to_owned(),
            Vec::new(),
        )
    } else {
        (String::new(), all_events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::Window;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    struct MockCalendarHost {
        profile_dir: PathBuf,
        accounts: Arc<Mutex<Value>>,
        secrets: Arc<Mutex<HashMap<String, String>>>,
        writes: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl MockCalendarHost {
        fn new(profile_dir: PathBuf, accounts: Value, secrets: HashMap<String, String>) -> Self {
            Self {
                profile_dir,
                accounts: Arc::new(Mutex::new(accounts)),
                secrets: Arc::new(Mutex::new(secrets)),
                writes: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl SpokeHost for MockCalendarHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile_dir)
        }
        fn window(&self) -> Window {
            Window::Main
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
            self.writes
                .lock()
                .unwrap()
                .push((account.to_owned(), secret_json.to_owned()));
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.lock().unwrap().remove(account).is_some())
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        fn list_accounts(&self) -> Result<Value, String> {
            Ok(self.accounts.lock().unwrap().clone())
        }
    }

    fn spawn_http_script<F>(max_requests: usize, handler: F) -> (u16, std::thread::JoinHandle<()>)
    where
        F: Fn(String, String) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let n = match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_length = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_length {
                            break;
                        }
                    }
                }
                let raw = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = raw
                    .split_once("\r\n\r\n")
                    .map(|(h, b)| (h.to_owned(), b.to_owned()))
                    .unwrap_or((raw, String::new()));
                let (status, resp_body) = handler(head, body);
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    #[test]
    fn microsoft_default_url_and_cancelled_events_are_filtered() {
        assert_eq!(
            CalendarEndpoints::default().microsoft_view,
            "https://graph.microsoft.com/v1.0/me/calendar/calendarView"
        );
        let cancelled = json!({
            "id": "ms-cancelled",
            "subject": "Cancelled sync",
            "isCancelled": true,
            "start": { "dateTime": "2026-12-26T10:00:00Z" },
            "end": { "dateTime": "2026-12-26T11:00:00Z" }
        });
        assert!(normalize_microsoft_event(&cancelled, "acc-ms").is_none());

        let active = json!({
            "id": "ms-active",
            "subject": "Active sync",
            "isCancelled": false,
            "start": { "dateTime": "2026-12-26T12:00:00Z" },
            "end": { "dateTime": "2026-12-26T13:00:00Z" }
        });
        let normalized = normalize_microsoft_event(&active, "acc-ms").expect("active event");
        assert_eq!(normalized["id"], json!("ms-active"));
        assert_eq!(normalized["provider"], json!("microsoft"));
    }

    #[test]
    fn google_oauth_loader_supports_env_file_bundled_and_rejects_web_client() {
        let dir = tempfile::tempdir().unwrap();
        let valid_json = r#"{"installed":{"client_id":"abc-123.apps.googleusercontent.com","client_secret":"sec-1"}}"#;
        let web_json = r#"{"web":{"client_id":"abc-123.apps.googleusercontent.com","client_secret":"sec-1"}}"#;

        // Rejects web client JSON.
        assert!(parse_google_desktop_json(web_json).is_none());

        // Loads from MORROW_GOOGLE_OAUTH_FILE.
        let env_file = dir.path().join("env-oauth.json");
        fs::write(&env_file, valid_json).unwrap();
        let from_file = load_google_oauth_client_from_sources(
            Some(env_file.to_str().unwrap()),
            None,
            None,
            &[],
        )
        .expect("load from MORROW_GOOGLE_OAUTH_FILE");
        assert_eq!(from_file.0, "abc-123.apps.googleusercontent.com");
        assert_eq!(from_file.1, "sec-1");

        // Loads from bundled resources/google-oauth.json.
        let bundle_anchor = dir.path().join("bundle");
        let bundled_path = bundle_anchor.join("resources").join("google-oauth.json");
        fs::create_dir_all(bundled_path.parent().unwrap()).unwrap();
        fs::write(&bundled_path, valid_json).unwrap();
        let bundled = vec![BundledOauthCandidate {
            anchor: bundle_anchor,
            path: bundled_path,
        }];
        let from_bundled =
            load_google_oauth_client_from_sources(None, None, Some(dir.path()), &bundled)
                .expect("load from bundled resources/google-oauth.json");
        assert_eq!(from_bundled.0, "abc-123.apps.googleusercontent.com");

        // Rejects web client in profile_dir/google-oauth.json without falling back to bundled.
        fs::write(dir.path().join("google-oauth.json"), web_json).unwrap();
        assert!(
            load_google_oauth_client_from_sources(None, None, Some(dir.path()), &bundled).is_none()
        );
    }

    #[test]
    fn google_client_id_mismatch_blocks_use_and_refresh() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("google-oauth.json"),
            r#"{"installed":{"client_id":"expected.apps.googleusercontent.com","client_secret":"sec-1"}}"#,
        )
        .unwrap();

        let mut secrets = HashMap::new();
        secrets.insert(
            "acc-g:calendar".to_owned(),
            json!({
                "accessToken": "ya29.valid",
                "refreshToken": "1//refresh",
                "expiresAt": i64::MAX / 2,
                "grantedScopes": "https://www.googleapis.com/auth/calendar.events",
                "googleClientId": "other.apps.googleusercontent.com"
            })
            .to_string(),
        );
        let mut host = MockCalendarHost::new(
            dir.path().to_path_buf(),
            json!([{ "id": "acc-g", "email": "a@gmail.com", "profile": "gmail", "auth_kind": "oauth2" }]),
            secrets,
        );
        let (note, events) = fetch_skill_calendar_context(&mut host, dir.path());
        assert_eq!(note, "No calendar grant. This plan uses mail only.");
        assert!(events.is_empty());
    }

    #[test]
    fn microsoft_grant_lookup_ignores_bare_account_key_and_decodes_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let mut secrets = HashMap::new();
        // Bare account_id key must be ignored for Microsoft.
        secrets.insert(
            "acc-ms".to_owned(),
            json!({
                "accessToken": "tok-bare",
                "refreshToken": "ref-bare",
                "expiresAt": i64::MAX / 2,
                "grantedScopes": "Calendars.ReadWrite"
            })
            .to_string(),
        );
        let host = MockCalendarHost::new(dir.path().to_path_buf(), json!([]), secrets.clone());
        assert!(find_calendar_grant(&host, "acc-ms", CalendarProvider::Microsoft, None).is_none());

        // Percent-encoded and comma-separated scopes on :bundle must match.
        secrets.insert(
            "acc-ms:bundle".to_owned(),
            json!({
                "accessToken": "tok-bundle",
                "refreshToken": "ref-bundle",
                "expiresAt": i64::MAX / 2,
                "grantedScopes": "User.Read%2Chttps%3A%2F%2Fgraph.microsoft.com%2FCalendars.ReadWrite"
            })
            .to_string(),
        );
        let host2 = MockCalendarHost::new(dir.path().to_path_buf(), json!([]), secrets);
        let (key, _) = find_calendar_grant(&host2, "acc-ms", CalendarProvider::Microsoft, None)
            .expect("bundle grant should match percent/comma scopes");
        assert_eq!(key, "acc-ms:bundle");
    }

    #[test]
    fn microsoft_zero_expiry_refreshes_with_scope_persists_rotated_tokens_and_filters_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let seen_requests = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_clone = Arc::clone(&seen_requests);
        let (port, server) = spawn_http_script(2, move |head, body| {
            seen_clone.lock().unwrap().push((head.clone(), body.clone()));
            let first_line = head.lines().next().unwrap_or("");
            if first_line.starts_with("POST /ms/token") {
                (
                    200,
                    json!({
                        "access_token": "ms-access-new",
                        "refresh_token": "ms-refresh-rotated",
                        "expires_in": 3600,
                        "scope": "offline_access User.Read Calendars.ReadWrite"
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    json!({
                        "value": [
                            {
                                "id": "ms-1",
                                "subject": "Kept event",
                                "isCancelled": false,
                                "start": { "dateTime": "2026-12-26T09:00:00Z" },
                                "end": { "dateTime": "2026-12-26T10:00:00Z" }
                            },
                            {
                                "id": "ms-2",
                                "subject": "Dropped event",
                                "isCancelled": true,
                                "start": { "dateTime": "2026-12-26T11:00:00Z" },
                                "end": { "dateTime": "2026-12-26T12:00:00Z" }
                            }
                        ]
                    })
                    .to_string(),
                )
            }
        });

        let mut secrets = HashMap::new();
        secrets.insert(
            "acc-ms:bundle".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "ms-access-stale",
                "refreshToken": "ms-refresh-old",
                "expiresAt": 0,
                "grantedScopes": "offline_access User.Read Calendars.ReadWrite"
            })
            .to_string(),
        );
        let mut host = MockCalendarHost::new(
            dir.path().to_path_buf(),
            json!([{ "id": "acc-ms", "email": "u@outlook.com", "profile": "outlook", "auth_kind": "oauth2" }]),
            secrets,
        );

        let ms_view = format!("http://127.0.0.1:{port}/ms/view");
        let ms_tok = format!("http://127.0.0.1:{port}/ms/token");
        let (note, events) = with_test_calendar_endpoints(&ms_view, &ms_tok, &ms_view, &ms_tok, || {
            fetch_skill_calendar_context(&mut host, dir.path())
        });
        let _ = server.join();

        assert_eq!(note, "");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["id"], json!("ms-1"));

        let reqs = seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 2, "expiresAt==0 must refresh before calendar GET");
        assert!(
            reqs[0].1.contains("scope=") && reqs[0].1.contains("Calendars.ReadWrite"),
            "Microsoft refresh must include fallback BUNDLE_SCOPES_MICROSOFT: {}",
            reqs[0].1
        );
        assert!(
            reqs[1].0.contains("isCancelled"),
            "Microsoft calendarView $select must include isCancelled: {}",
            reqs[1].0
        );
        assert!(
            reqs[1].0.to_ascii_lowercase().contains("authorization: bearer ms-access-new"),
            "calendar GET must use refreshed access token"
        );

        let writes = host.writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "rotated token must be persisted via write_secret");
        assert_eq!(writes[0].0, "acc-ms:bundle");
        let saved: Value = serde_json::from_str(&writes[0].1).unwrap();
        assert_eq!(saved["accessToken"], json!("ms-access-new"));
        assert_eq!(saved["refreshToken"], json!("ms-refresh-rotated"));
        assert!(saved["expiresAt"].as_i64().unwrap_or(0) > 0);
    }

    #[test]
    fn http_401_triggers_single_forced_refresh_retry_and_persists_token() {
        let dir = tempfile::tempdir().unwrap();
        let req_count = Arc::new(Mutex::new(0usize));
        let count_clone = Arc::clone(&req_count);
        let (port, server) = spawn_http_script(3, move |head, _body| {
            let mut c = count_clone.lock().unwrap();
            *c += 1;
            let n = *c;
            drop(c);
            let first_line = head.lines().next().unwrap_or("");
            if first_line.starts_with("POST /ms/token") {
                (
                    200,
                    json!({
                        "access_token": "ms-access-after-401",
                        "refresh_token": "ms-refresh-after-401",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else if n == 1 {
                (401, r#"{"error":"invalid_token"}"#.to_owned())
            } else {
                (
                    200,
                    json!({
                        "value": [{
                            "id": "ms-retried",
                            "subject": "After 401 retry",
                            "isCancelled": false,
                            "start": { "dateTime": "2026-12-26T14:00:00Z" },
                            "end": { "dateTime": "2026-12-26T15:00:00Z" }
                        }]
                    })
                    .to_string(),
                )
            }
        });

        let mut secrets = HashMap::new();
        secrets.insert(
            "acc-ms:bundle".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "ms-access-revoked",
                "refreshToken": "ms-refresh-1",
                "expiresAt": i64::MAX / 2,
                "grantedScopes": "offline_access User.Read Calendars.ReadWrite",
                "requestedScopes": "offline_access User.Read Calendars.ReadWrite"
            })
            .to_string(),
        );
        let mut host = MockCalendarHost::new(
            dir.path().to_path_buf(),
            json!([{ "id": "acc-ms", "email": "u@outlook.com", "profile": "outlook", "auth_kind": "oauth2" }]),
            secrets,
        );

        let ms_view = format!("http://127.0.0.1:{port}/ms/view");
        let ms_tok = format!("http://127.0.0.1:{port}/ms/token");
        let (note, events) = with_test_calendar_endpoints(&ms_view, &ms_tok, &ms_view, &ms_tok, || {
            fetch_skill_calendar_context(&mut host, dir.path())
        });
        let _ = server.join();

        assert_eq!(note, "");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["id"], json!("ms-retried"));
        assert_eq!(*req_count.lock().unwrap(), 3);
        let writes = host.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        let saved: Value = serde_json::from_str(&writes[0].1).unwrap();
        assert_eq!(saved["refreshToken"], json!("ms-refresh-after-401"));
    }

    #[test]
    fn concurrent_secret_change_blocks_stale_refresh_writeback() {
        let dir = tempfile::tempdir().unwrap();
        let mut secrets_map = HashMap::new();
        secrets_map.insert(
            "acc-ms:bundle".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "ms-old",
                "refreshToken": "ms-ref-old",
                "expiresAt": 0,
                "grantedScopes": "offline_access User.Read Calendars.ReadWrite"
            })
            .to_string(),
        );
        let mut host = MockCalendarHost::new(
            dir.path().to_path_buf(),
            json!([{ "id": "acc-ms", "email": "u@outlook.com", "profile": "outlook", "auth_kind": "oauth2" }]),
            secrets_map,
        );
        let secrets_handle = Arc::clone(&host.secrets);
        let (port, server) = spawn_http_script(2, move |head, _body| {
            let first_line = head.lines().next().unwrap_or("");
            if first_line.starts_with("POST /ms/token") {
                // Simulate concurrent reauth updating Keychain while refresh is in flight.
                secrets_handle.lock().unwrap().insert(
                    "acc-ms:bundle".to_owned(),
                    json!({
                        "provider": "microsoft",
                        "purpose": "bundle",
                        "accessToken": "ms-concurrent-reauth",
                        "refreshToken": "ms-ref-reauth",
                        "expiresAt": i64::MAX / 2,
                        "grantedScopes": "offline_access User.Read Calendars.ReadWrite"
                    })
                    .to_string(),
                );
                (
                    200,
                    json!({
                        "access_token": "ms-stale-refresh",
                        "refresh_token": "ms-ref-stale",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else {
                (200, json!({ "value": [] }).to_string())
            }
        });

        let ms_view = format!("http://127.0.0.1:{port}/ms/view");
        let ms_tok = format!("http://127.0.0.1:{port}/ms/token");
        let (_note, events) = with_test_calendar_endpoints(&ms_view, &ms_tok, &ms_view, &ms_tok, || {
            fetch_skill_calendar_context(&mut host, dir.path())
        });
        let _ = server.join();

        assert!(events.is_empty());
        assert!(
            host.writes.lock().unwrap().is_empty(),
            "concurrent secret change must prevent overwriting rotated Keychain grant"
        );
        let current: Value =
            serde_json::from_str(&host.secrets.lock().unwrap()["acc-ms:bundle"]).unwrap();
        assert_eq!(current["refreshToken"], json!("ms-ref-reauth"));
    }
}
