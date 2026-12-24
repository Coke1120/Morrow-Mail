#![forbid(unsafe_code)]

use crate::storage::{
    check_regular_file_metadata, fail, read_bounded_regular_file, try_random_hex,
    AccountRecord,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_client::oauth_flow::{self, GoogleClientLease, Provider, Purpose};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const MICROSOFT_CLIENT_ID: &str = "2ca9ca19-add5-4807-bfa1-c2a7ac3cc6bf";

pub static GOOGLE_CLIENT_LEASE: LazyLock<GoogleClientLease> =
    LazyLock::new(GoogleClientLease::default);

pub const GOOGLE_BUNDLE_SCOPES: &str = "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic";
pub const MICROSOFT_BUNDLE_SCOPES: &str =
    "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite MailboxSettings.ReadWrite Mail.Read";
pub const GOOGLE_ORGANIZE_SCOPES: &str =
    "openid email https://www.googleapis.com/auth/gmail.modify";
pub const MICROSOFT_ORGANIZE_SCOPES: &str = "offline_access User.Read Mail.ReadWrite Mail.Send";
pub const GOOGLE_CALENDAR_SCOPES: &str =
    "openid email https://www.googleapis.com/auth/calendar.calendarlist.readonly https://www.googleapis.com/auth/calendar.events";
pub const MICROSOFT_CALENDAR_SCOPES: &str = "offline_access User.Read Calendars.ReadWrite";
pub const GOOGLE_RULES_SCOPES: &str =
    "openid email https://www.googleapis.com/auth/gmail.settings.basic https://www.googleapis.com/auth/gmail.modify";
pub const MICROSOFT_RULES_SCOPES: &str =
    "offline_access User.Read MailboxSettings.ReadWrite Mail.Read";
pub const GOOGLE_VACATION_SCOPES: &str =
    "openid email https://www.googleapis.com/auth/gmail.settings.basic";
pub const MICROSOFT_VACATION_SCOPES: &str = "offline_access User.Read MailboxSettings.ReadWrite";

#[derive(Debug, Clone)]
pub struct GoogleClientConfig {
    pub client_id: String,
    pub client_secret: String,
    pub source: &'static str,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredGrantBlob {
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
    pub expires_at_ms: i64,
    #[serde(default)]
    pub granted_scopes: String,
    #[serde(default)]
    pub requested_scopes: String,
    #[serde(default)]
    pub google_client_id: Option<String>,
}

impl StoredGrantBlob {
    pub fn effective_expiry_ms(&self) -> i64 {
        if self.expires_at_ms > 0 {
            self.expires_at_ms
        } else {
            self.expires_at
        }
    }

    pub fn to_oauth_grant(&self) -> oauth_flow::StoredOAuthGrant {
        oauth_flow::StoredOAuthGrant {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            expires_at_ms: self.effective_expiry_ms(),
            granted_scopes: self.granted_scopes.clone(),
            google_client_id: self.google_client_id.clone(),
        }
    }

    pub fn from_oauth_grant(
        provider: &str,
        purpose: &str,
        requested_scopes: &str,
        grant: &oauth_flow::StoredOAuthGrant,
    ) -> Self {
        Self {
            provider: provider.to_owned(),
            purpose: purpose.to_owned(),
            refresh_token: grant.refresh_token.clone(),
            access_token: grant.access_token.clone(),
            expires_at: grant.expires_at_ms,
            expires_at_ms: grant.expires_at_ms,
            granted_scopes: grant.granted_scopes.clone(),
            requested_scopes: requested_scopes.to_owned(),
            google_client_id: grant.google_client_id.clone(),
        }
    }
}

pub fn imported_google_oauth_path(profile_dir: Option<&Path>) -> Option<PathBuf> {
    profile_dir.map(|d| d.join("google-oauth.json"))
}

pub fn parse_google_desktop_json(raw: &str) -> Result<(String, String), String> {
    if raw.len() > 65_536 {
        return Err("That file is too large to be a Google Desktop OAuth client JSON.".to_owned());
    }
    let normalized = raw.trim_start_matches('\u{feff}').trim();
    let val: Value =
        serde_json::from_str(normalized).map_err(|_| "That file is not valid JSON.".to_owned())?;
    let Some(obj) = val.as_object() else {
        return Err("That file is not a Google Desktop OAuth client JSON.".to_owned());
    };
    if obj.contains_key("web") {
        return Err(
            "Use a Google Desktop OAuth client JSON (installed), not a web client.".to_owned(),
        );
    }
    let installed = obj
        .get("installed")
        .and_then(Value::as_object)
        .or(Some(obj))
        .ok_or_else(|| {
            "Use a Google Desktop OAuth client JSON (installed), not a web client.".to_owned()
        })?;
    let client_id = installed
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let client_secret = installed
        .get("client_secret")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if !client_id.ends_with(".apps.googleusercontent.com") || client_secret.is_empty() {
        return Err("Google Desktop OAuth JSON is missing client_id or client_secret.".to_owned());
    }
    Ok((client_id, client_secret))
}

const MAX_OAUTH_CLIENT_JSON_BYTES: usize = 65_536;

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

fn read_located_google_client_with_bundled(
    profile_dir: Option<&Path>,
    bundled_candidates: &[BundledOauthCandidate],
) -> Option<(&'static str, Result<String, ()>)> {
    if let Ok(path) = std::env::var("MORROW_GOOGLE_OAUTH_FILE") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            let res = read_bounded_regular_file(Path::new(trimmed), MAX_OAUTH_CLIENT_JSON_BYTES)
                .map_err(|_| ())
                .and_then(|bytes| String::from_utf8(bytes).map_err(|_| ()));
            return Some(("env", res));
        }
    }
    if let Ok(raw) = std::env::var("MORROW_GOOGLE_OAUTH_JSON")
        .or_else(|_| std::env::var("GOOGLE_DESKTOP_OAUTH_JSON"))
    {
        if !raw.trim().is_empty() {
            return Some(("env", Ok(raw)));
        }
    }
    if let Some(imported) = imported_google_oauth_path(profile_dir) {
        if check_regular_file_metadata(&imported, false, Some(MAX_OAUTH_CLIENT_JSON_BYTES as u64))
            .is_ok()
        {
            let res = read_bounded_regular_file(&imported, MAX_OAUTH_CLIENT_JSON_BYTES)
                .map_err(|_| ())
                .and_then(|bytes| String::from_utf8(bytes).map_err(|_| ()));
            return Some(("imported", res));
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
                let res = read_bounded_regular_file(&candidate.path, MAX_OAUTH_CLIENT_JSON_BYTES)
                    .map_err(|_| ())
                    .and_then(|bytes| String::from_utf8(bytes).map_err(|_| ()));
                return Some(("bundled", res));
            }
        }
    }
    None
}

fn read_located_google_client(
    profile_dir: Option<&Path>,
) -> Option<(&'static str, Result<String, ()>)> {
    read_located_google_client_with_bundled(profile_dir, &bundled_google_oauth_candidates())
}

pub fn load_google_client(profile_dir: Option<&Path>) -> Option<GoogleClientConfig> {
    let (source, raw_res) = read_located_google_client(profile_dir)?;
    let raw = raw_res.ok()?;
    let (client_id, client_secret) = parse_google_desktop_json(&raw).ok()?;
    Some(GoogleClientConfig {
        client_id,
        client_secret,
        source,
    })
}

fn google_oauth_status_with_bundled(
    profile_dir: Option<&Path>,
    bundled_candidates: &[BundledOauthCandidate],
) -> Value {
    let imported = imported_google_oauth_path(profile_dir).is_some_and(|p| {
        check_regular_file_metadata(&p, false, Some(MAX_OAUTH_CLIENT_JSON_BYTES as u64)).is_ok()
    });
    match read_located_google_client_with_bundled(profile_dir, bundled_candidates) {
        None => json!({ "ready": false, "source": "none", "imported": imported }),
        Some((source, Ok(raw))) if parse_google_desktop_json(&raw).is_ok() => {
            json!({ "ready": true, "source": source, "imported": imported })
        }
        Some((source, _)) => json!({
            "ready": false,
            "source": "invalid",
            "invalidSource": source,
            "imported": imported,
        }),
    }
}

pub fn google_oauth_status(profile_dir: Option<&Path>) -> Value {
    google_oauth_status_with_bundled(profile_dir, &bundled_google_oauth_candidates())
}

pub fn import_google_desktop_json(profile_dir: Option<&Path>, raw: &str) -> Result<Value, Value> {
    let Some(dest) = imported_google_oauth_path(profile_dir) else {
        return Err(fail(
            "invalid_google_oauth",
            "Profile storage is unavailable.",
        ));
    };
    let normalized = raw.trim_start_matches('\u{feff}').trim();
    if let Err(msg) = parse_google_desktop_json(normalized) {
        return Err(fail("invalid_google_oauth", &msg));
    }
    let Some(parent) = dest.parent() else {
        return Err(fail(
            "invalid_google_oauth",
            "Profile storage is unavailable.",
        ));
    };
    let Some(filename) = dest.file_name().and_then(|n| n.to_str()) else {
        return Err(fail(
            "invalid_google_oauth",
            "Profile storage is unavailable.",
        ));
    };
    let _ = fs::create_dir_all(parent);
    let content = format!("{normalized}\n");
    if morrow_fs_guard::write_file_atomic_nofollow(parent, filename, content.as_bytes()).is_err() {
        return Err(fail(
            "invalid_google_oauth",
            "Could not save the imported Google OAuth client.",
        ));
    }
    Ok(google_oauth_status(profile_dir))
}

pub fn clear_imported_google_desktop_json(profile_dir: Option<&Path>) -> Result<Value, Value> {
    if let Some(dest) = imported_google_oauth_path(profile_dir) {
        match fs::symlink_metadata(&dest) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                let ident = morrow_fs_guard::stat_regular_nofollow(&dest).map_err(|_| {
                    fail(
                        "invalid_google_oauth",
                        "Could not remove the imported Google OAuth client.",
                    )
                })?;
                if morrow_fs_guard::remove_matching_regular_file(&dest, &ident).is_err() {
                    return Err(fail(
                        "invalid_google_oauth",
                        "Could not remove the imported Google OAuth client.",
                    ));
                }
            }
            Err(_) => {
                return Err(fail(
                    "invalid_google_oauth",
                    "Could not remove the imported Google OAuth client.",
                ));
            }
        }
    }
    Ok(google_oauth_status(profile_dir))
}

fn normalize_scope_token(scope: &str) -> String {
    let lower = scope.trim().to_ascii_lowercase();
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

pub fn scope_set(scopes: &str) -> HashSet<String> {
    scopes
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(normalize_scope_token)
        .collect()
}

pub fn has_purpose_scopes(granted: &str, provider: &str, purpose: &str) -> bool {
    let tokens = scope_set(granted);
    if provider == "google" {
        let has_modify = tokens.contains("https://www.googleapis.com/auth/gmail.modify")
            || tokens.contains("https://mail.google.com");
        let has_settings = tokens.contains("https://www.googleapis.com/auth/gmail.settings.basic");
        let has_labels = tokens.contains("https://www.googleapis.com/auth/gmail.labels");
        let has_cal = tokens.contains("https://www.googleapis.com/auth/calendar.events")
            && tokens.contains("https://www.googleapis.com/auth/calendar.calendarlist.readonly");
        match purpose {
            "imap" | "organize" => has_modify,
            "vacation" => has_settings,
            "rules" => has_settings && (has_modify || has_labels),
            "calendar" => has_cal,
            "bundle" => has_modify && has_settings,
            _ => false,
        }
    } else if provider == "microsoft" {
        let has_imap = tokens.contains("https://outlook.office.com/imap.accessasuser.all")
            && tokens.contains("https://outlook.office.com/smtp.send");
        let has_organize = tokens.contains("mail.readwrite") && tokens.contains("mail.send");
        let has_cal = tokens.contains("calendars.readwrite");
        let has_vac = tokens.contains("mailboxsettings.readwrite");
        let has_rules =
            has_vac && (tokens.contains("mail.read") || tokens.contains("mail.readwrite"));
        match purpose {
            "imap" => has_imap,
            "organize" => has_organize,
            "calendar" => has_cal,
            "vacation" => has_vac,
            "rules" => has_rules,
            "bundle" => has_organize && has_cal && has_vac && has_rules,
            _ => false,
        }
    } else {
        false
    }
}

pub fn scopes_for(provider: Provider, purpose: Purpose) -> &'static str {
    match (provider, purpose) {
        (Provider::Google, Purpose::Bundle) => GOOGLE_BUNDLE_SCOPES,
        (Provider::Google, Purpose::Imap) => {
            oauth_flow::default_scopes(Provider::Google, Purpose::Imap)
        }
        (Provider::Google, Purpose::Organize) => GOOGLE_ORGANIZE_SCOPES,
        (Provider::Google, Purpose::Calendar) => GOOGLE_CALENDAR_SCOPES,
        (Provider::Google, Purpose::Rules) => GOOGLE_RULES_SCOPES,
        (Provider::Google, Purpose::Vacation) => GOOGLE_VACATION_SCOPES,
        (Provider::Microsoft, Purpose::Bundle) => MICROSOFT_BUNDLE_SCOPES,
        (Provider::Microsoft, Purpose::Imap) => {
            oauth_flow::default_scopes(Provider::Microsoft, Purpose::Imap)
        }
        (Provider::Microsoft, Purpose::Organize) => MICROSOFT_ORGANIZE_SCOPES,
        (Provider::Microsoft, Purpose::Calendar) => MICROSOFT_CALENDAR_SCOPES,
        (Provider::Microsoft, Purpose::Rules) => MICROSOFT_RULES_SCOPES,
        (Provider::Microsoft, Purpose::Vacation) => MICROSOFT_VACATION_SCOPES,
    }
}

pub fn read_grant_blob(host: &dyn SpokeHost, key: &str) -> Option<StoredGrantBlob> {
    let raw = host.read_secret(key).ok()??;
    serde_json::from_str::<StoredGrantBlob>(&raw).ok()
}

pub fn secret_candidates(account: &AccountRecord, purpose: &str) -> Vec<String> {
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
    account: &AccountRecord,
    purpose: &str,
    configured_google_cid: Option<&str>,
) -> (String, Option<StoredGrantBlob>) {
    let provider = account.provider();
    let candidates = secret_candidates(account, purpose);
    for key in &candidates {
        if let Some(grant) = read_grant_blob(host, key) {
            if !grant.refresh_token.is_empty()
                && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
                && (provider != "google"
                    || configured_google_cid
                        .is_some_and(|cid| grant.google_client_id.as_deref() == Some(cid)))
            {
                return (key.clone(), Some(grant));
            }
        }
    }
    for key in &candidates {
        if let Some(grant) = read_grant_blob(host, key) {
            if !grant.refresh_token.is_empty()
                && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
            {
                return (key.clone(), Some(grant));
            }
        }
    }
    (format!("{}:{purpose}", account.id), None)
}

pub fn grant_for_preservation(
    host: &dyn SpokeHost,
    account: &AccountRecord,
    purpose: &str,
) -> Option<String> {
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (key, grant) = select_secret_key(host, account, purpose, cid);
    let g = grant?;
    if g.refresh_token.is_empty()
        || !has_purpose_scopes(&g.granted_scopes, account.provider(), purpose)
    {
        return None;
    }
    host.read_secret(&key).ok().flatten()
}

pub struct GateOutcome {
    pub ok: bool,
    pub reason: &'static str,
    pub provider: &'static str,
    pub scopes: String,
    pub message: String,
}

#[derive(Clone)]
struct GrantMeta {
    has_refresh_token: bool,
    granted_scopes: String,
    requested_scopes: String,
    google_client_id: Option<String>,
    has_broad_google_scope: bool,
}

impl GrantMeta {
    fn from_blob(blob: &StoredGrantBlob) -> Self {
        Self {
            has_refresh_token: !blob.refresh_token.is_empty(),
            granted_scopes: blob.granted_scopes.clone(),
            requested_scopes: blob.requested_scopes.clone(),
            google_client_id: blob.google_client_id.clone(),
            has_broad_google_scope: scope_set(&blob.granted_scopes)
                .contains("https://mail.google.com"),
        }
    }
}

fn read_grant_meta_cached<'a>(
    host: &dyn SpokeHost,
    cache: &'a mut HashMap<String, Option<GrantMeta>>,
    key: &str,
) -> Option<&'a GrantMeta> {
    if !cache.contains_key(key) {
        let loaded = read_grant_blob(host, key).map(|b| GrantMeta::from_blob(&b));
        cache.insert(key.to_owned(), loaded);
    }
    cache.get(key).and_then(Option::as_ref)
}

fn select_secret_key_meta(
    lookup: &mut dyn FnMut(&str) -> Option<GrantMeta>,
    account: &AccountRecord,
    purpose: &str,
    configured_google_cid: Option<&str>,
) -> (String, Option<GrantMeta>) {
    let provider = account.provider();
    let candidates = secret_candidates(account, purpose);
    let mut loaded: Vec<(&str, Option<GrantMeta>)> = Vec::with_capacity(candidates.len());
    for key in &candidates {
        let meta = lookup(key);
        if let Some(ref grant) = meta {
            if grant.has_refresh_token
                && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
                && (provider != "google"
                    || configured_google_cid
                        .is_some_and(|cid| grant.google_client_id.as_deref() == Some(cid)))
            {
                return (key.clone(), meta);
            }
        }
        loaded.push((key.as_str(), meta));
    }
    for (key, meta) in loaded {
        if let Some(ref grant) = meta {
            if grant.has_refresh_token
                && has_purpose_scopes(&grant.granted_scopes, provider, purpose)
            {
                return (key.to_owned(), meta);
            }
        }
    }
    (format!("{}:{purpose}", account.id), None)
}

fn gate_account_with_lookup(
    lookup: &mut dyn FnMut(&str) -> Option<GrantMeta>,
    account: &AccountRecord,
    purpose: &str,
    google_cid: Option<&str>,
) -> GateOutcome {
    let provider = account.provider();
    if provider != "google" && provider != "microsoft" {
        return GateOutcome {
            ok: false,
            reason: "imap_only",
            provider,
            scopes: String::new(),
            message: if purpose == "calendar" {
                "Calendar needs a Google or Microsoft account.".to_owned()
            } else {
                "Labels stay on IMAP for this account.".to_owned()
            },
        };
    }
    let (_key, grant_opt) = select_secret_key_meta(lookup, account, purpose, google_cid);
    let Some(grant) = grant_opt else {
        let reason = if purpose == "calendar" {
            "needs_auth"
        } else {
            "scope_missing"
        };
        let message = match (provider, purpose) {
            (_, "calendar") => "Calendar needs a calendar grant.",
            ("microsoft", "rules") => "Outlook rules need the MailboxSettings.ReadWrite grant.",
            ("google", "rules") => "Gmail filters need the gmail.settings.basic grant.",
            ("microsoft", "vacation") => "Automatic replies need the MailboxSettings.ReadWrite grant. The existing mailbox stays connected.",
            ("google", "vacation") => "Automatic replies need the gmail.settings.basic grant. The existing mailbox stays connected.",
            ("microsoft", "organize") => "Outlook folders need the Mail.ReadWrite grant. This mailbox stays on IMAP until then.",
            _ => if purpose == "organize" && account.auth_kind != "oauth2" {
                "This mailbox uses a password. Grant the provider API to manage labels, or keep using IMAP folders."
            } else {
                "Gmail labels need the gmail.modify grant. Existing mail and cached work stay available."
            },
        };
        return GateOutcome {
            ok: false,
            reason,
            provider,
            scopes: String::new(),
            message: message.to_owned(),
        };
    };
    if provider == "google" {
        if google_cid.is_none() {
            return GateOutcome {
                ok: false,
                reason: "oauth_not_ready",
                provider,
                scopes: grant.granted_scopes,
                message: "Google Desktop OAuth is not configured. Import a Desktop client JSON in Settings → Accounts.".to_owned(),
            };
        }
        if grant.google_client_id.as_deref() != google_cid {
            return GateOutcome {
                ok: false,
                reason: "google_client_changed",
                provider,
                scopes: grant.granted_scopes,
                message: "This Google grant belongs to a different or unknown Desktop client. Reauthorize this feature in Settings → Accounts. Gmail and Calendar need separate consent; cached work is retained.".to_owned(),
            };
        }
    }
    GateOutcome {
        ok: true,
        reason: "",
        provider,
        scopes: grant.granted_scopes,
        message: String::new(),
    }
}

pub fn gate_account(host: &dyn SpokeHost, account: &AccountRecord, purpose: &str) -> GateOutcome {
    let google_cfg = if account.provider() == "google" {
        load_google_client(host.profile_dir())
    } else {
        None
    };
    let google_cid = google_cfg.as_ref().map(|c| c.client_id.as_str());
    let mut cache: HashMap<String, Option<GrantMeta>> = HashMap::new();
    let mut lookup = |key: &str| read_grant_meta_cached(host, &mut cache, key).cloned();
    gate_account_with_lookup(&mut lookup, account, purpose, google_cid)
}

pub fn account_grants(host: &dyn SpokeHost, accounts: &[AccountRecord]) -> Vec<Value> {
    let google_cfg = load_google_client(host.profile_dir());
    let google_cid = google_cfg.as_ref().map(|c| c.client_id.as_str());
    let mut cache: HashMap<String, Option<GrantMeta>> = HashMap::new();
    accounts
        .iter()
        .map(|row| {
            let mut lookup = |key: &str| read_grant_meta_cached(host, &mut cache, key).cloned();
            let organize = gate_account_with_lookup(&mut lookup, row, "organize", google_cid);
            let calendar = gate_account_with_lookup(&mut lookup, row, "calendar", google_cid);
            let rules = gate_account_with_lookup(&mut lookup, row, "rules", google_cid);
            let vacation = gate_account_with_lookup(&mut lookup, row, "vacation", google_cid);
            let provider = row.provider();
            let (mail_client_matches, broad_google_grant, imap_scope, req_mail, req_cal) =
                if provider == "google" || provider == "microsoft" {
                    let mail_meta = lookup(&row.id);
                    let mail_client_matches = provider != "google"
                        || row.auth_kind != "oauth2"
                        || mail_meta.as_ref().is_some_and(|b| {
                            google_cid.is_some_and(|cid| b.google_client_id.as_deref() == Some(cid))
                        });
                    let broad_google_grant = provider == "google"
                        && [
                            row.id.clone(),
                            format!("{}:bundle", row.id),
                            format!("{}:calendar", row.id),
                            format!("{}:organize", row.id),
                            format!("{}:rules", row.id),
                            format!("{}:vacation", row.id),
                        ]
                        .iter()
                        .any(|key| {
                            lookup(key).is_some_and(|b| b.has_broad_google_scope)
                        });
                    let imap_scope = mail_meta
                        .as_ref()
                        .map(|b| b.granted_scopes.clone())
                        .unwrap_or_default();
                    let req_mail = mail_meta
                        .as_ref()
                        .map(|b| b.requested_scopes.clone())
                        .unwrap_or_default();
                    let cal_key = select_secret_key_meta(&mut lookup, row, "calendar", google_cid).0;
                    let req_cal = lookup(&cal_key)
                        .map(|b| b.requested_scopes)
                        .unwrap_or_default();
                    (
                        mail_client_matches,
                        broad_google_grant,
                        imap_scope,
                        req_mail,
                        req_cal,
                    )
                } else {
                    (
                        true,
                        false,
                        String::new(),
                        String::new(),
                        String::new(),
                    )
                };

            json!({
                "id": row.id,
                "email": row.email,
                "provider": provider,
                "authKind": row.auth_kind,
                "mailTransport": row.mail_transport,
                "mailClientMatches": mail_client_matches,
                "gmailMigrationAvailable": provider == "google" && row.auth_kind == "oauth2" && row.mail_transport != "gmail_api",
                "broadGoogleGrant": broad_google_grant,
                "requestedScopes": { "mail": req_mail, "calendar": req_cal },
                "organize": organize.ok,
                "calendar": calendar.ok,
                "rules": rules.ok,
                "vacation": vacation.ok,
                "organizeReason": organize.reason,
                "calendarReason": calendar.reason,
                "rulesReason": rules.reason,
                "vacationReason": vacation.reason,
                "grantedScopes": {
                    "imap": imap_scope,
                    "organize": organize.scopes,
                    "calendar": calendar.scopes,
                    "rules": rules.scopes,
                    "vacation": vacation.scopes,
                }
            })
        })
        .collect()
}

pub fn oauth_status_value(host: &dyn SpokeHost, accounts: &[AccountRecord]) -> Value {
    let google_client = google_oauth_status(host.profile_dir());
    let google_ready = google_client["ready"].as_bool() == Some(true);
    json!({
        "google": google_ready,
        "microsoft": !MICROSOFT_CLIENT_ID.is_empty(),
        "googleClient": google_client,
        "purposes": {
            "bundle": { "google": GOOGLE_BUNDLE_SCOPES, "microsoft": MICROSOFT_BUNDLE_SCOPES },
            "imap": {
                "google": oauth_flow::default_scopes(Provider::Google, Purpose::Imap),
                "microsoft": oauth_flow::default_scopes(Provider::Microsoft, Purpose::Imap),
            },
            "organize": { "google": GOOGLE_ORGANIZE_SCOPES, "microsoft": MICROSOFT_ORGANIZE_SCOPES },
            "calendar": { "google": GOOGLE_CALENDAR_SCOPES, "microsoft": MICROSOFT_CALENDAR_SCOPES },
            "rules": { "google": GOOGLE_RULES_SCOPES, "microsoft": MICROSOFT_RULES_SCOPES },
            "vacation": { "google": GOOGLE_VACATION_SCOPES, "microsoft": MICROSOFT_VACATION_SCOPES },
        },
        "redirects": {
            "imap": {
                "google": oauth_flow::redirect_path(Provider::Google, Purpose::Imap),
                "microsoft": oauth_flow::redirect_path(Provider::Microsoft, Purpose::Imap),
            },
            "calendar": {
                "google": oauth_flow::redirect_path(Provider::Google, Purpose::Calendar),
                "microsoft": oauth_flow::redirect_path(Provider::Microsoft, Purpose::Calendar),
            },
        },
        "accounts": account_grants(host, accounts),
    })
}

pub fn missing_grant_message(provider: &str, purpose: &str) -> &'static str {
    match (provider, purpose) {
        ("microsoft", "calendar") => "Microsoft did not return the Calendars.ReadWrite grant.",
        ("google", "calendar") => "Google did not return both calendar.events and calendar.calendarlist.readonly permissions.",
        ("microsoft", "rules") => "Microsoft did not return MailboxSettings.ReadWrite and folder read access (Mail.Read or Mail.ReadWrite).",
        ("google", "rules") => "Google did not return Gmail settings and label access (gmail.settings.basic plus gmail.modify or a sufficient legacy grant).",
        ("microsoft", "vacation") => "Microsoft did not return the MailboxSettings.ReadWrite grant.",
        ("google", "vacation") => "Google did not return the gmail.settings.basic grant.",
        ("microsoft", _) => "Microsoft did not return the Mail.ReadWrite grant. This mailbox stays on IMAP until then.",
        _ => "Google did not return the gmail.modify grant. Existing mail and cached work were retained.",
    }
}

pub fn generate_pkce_state_and_verifier() -> Result<(String, String), Value> {
    let state = try_random_hex(16)?; // 32 chars >= MIN_STATE_LEN (22)
    let verifier = try_random_hex(32)?; // 64 chars in 43..=128
    Ok((state, verifier))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn bundled_google_oauth_fallback_validates_bounds_and_symlinks() {
        let _global_guard = crate::test_support::GlobalTestGuard::acquire();
        let unique = format!(
            "morrow-mail-engine-bundled-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let profile = root.join("profile");
        let mac_exe = root
            .join("Morrow Mail.app")
            .join("Contents")
            .join("MacOS")
            .join("morrow-desktop-macos");
        let bundled_dir = root
            .join("Morrow Mail.app")
            .join("Contents")
            .join("Resources")
            .join("resources");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&bundled_dir).unwrap();

        let candidates = bundled_google_oauth_candidates_from_exe(&mac_exe);
        assert!(candidates
            .iter()
            .any(|c| c.path == bundled_dir.join("google-oauth.json")));
        // Out-of-bounds parent directory sibling must NOT be searched.
        assert!(!candidates.iter().any(|c| {
            c.path
                == mac_exe
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("google-oauth.json")
                || c.path
                    == mac_exe
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .join("resources")
                        .join("google-oauth.json")
        }));
        fs::write(
            mac_exe.parent().unwrap().parent().unwrap().join("google-oauth.json"),
            r#"{"installed":{"client_id":"oob-parent.apps.googleusercontent.com","client_secret":"sec-oob"}}"#,
        )
        .unwrap();
        let oob_status = google_oauth_status_with_bundled(Some(&profile), &candidates);
        if oob_status["source"] != "env" {
            assert_eq!(oob_status["ready"], false);
            assert_eq!(oob_status["source"], "none");
        }

        let bundled_file = bundled_dir.join("google-oauth.json");
        fs::write(
            &bundled_file,
            r#"{"installed":{"client_id":"bundled-123.apps.googleusercontent.com","client_secret":"sec-bundled"}}"#,
        )
        .unwrap();

        let status = google_oauth_status_with_bundled(Some(&profile), &candidates);
        assert_eq!(status["ready"], true);
        assert_eq!(status["source"], "bundled");
        assert_eq!(status["imported"], false);

        // Imported profile google-oauth.json overrides bundled when env is unset.
        fs::write(
            profile.join("google-oauth.json"),
            r#"{"installed":{"client_id":"imported-456.apps.googleusercontent.com","client_secret":"sec-imported"}}"#,
        )
        .unwrap();
        let imported_status = google_oauth_status_with_bundled(Some(&profile), &candidates);
        if imported_status["source"] != "env" {
            assert_eq!(imported_status["source"], "imported");
            assert_eq!(imported_status["imported"], true);
        }
        fs::remove_file(profile.join("google-oauth.json")).unwrap();

        // Oversized (>64 KiB) bundled file must fail closed.
        fs::write(&bundled_file, vec![b' '; MAX_OAUTH_CLIENT_JSON_BYTES + 1]).unwrap();
        let oversized = google_oauth_status_with_bundled(Some(&profile), &candidates);
        if oversized["source"] != "env" {
            assert_eq!(oversized["ready"], false);
            assert_eq!(oversized["source"], "invalid");
            assert_eq!(oversized["invalidSource"], "bundled");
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
            if linked["source"] != "env" {
                assert_eq!(linked["ready"], false);
                assert_eq!(linked["source"], "invalid");
                assert_eq!(linked["invalidSource"], "bundled");
            }

            // Symlinked intermediate directory (`Contents/Resources`) must fail closed.
            let outside_res = root.join("outside-res");
            fs::create_dir_all(outside_res.join("resources")).unwrap();
            fs::write(
                outside_res.join("resources").join("google-oauth.json"),
                r#"{"installed":{"client_id":"dir-link.apps.googleusercontent.com","client_secret":"sec"}}"#,
            )
            .unwrap();
            let contents_dir = root.join("Morrow Mail.app").join("Contents");
            fs::remove_dir_all(contents_dir.join("Resources")).unwrap();
            std::os::unix::fs::symlink(&outside_res, contents_dir.join("Resources")).unwrap();
            let dir_linked = google_oauth_status_with_bundled(Some(&profile), &candidates);
            if dir_linked["source"] != "env" {
                assert_eq!(dir_linked["ready"], false);
                assert_eq!(dir_linked["source"], "invalid");
                assert_eq!(dir_linked["invalidSource"], "bundled");
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn account_grants_memoizes_in_call_and_skips_imap_password_secrets() {
        use morrow_ipc_dispatcher::Window;
        use std::collections::HashMap;
        use std::sync::Mutex;

        struct CountingHost {
            secrets: HashMap<String, String>,
            reads: Mutex<HashMap<String, usize>>,
        }

        impl SpokeHost for CountingHost {
            fn profile_dir(&self) -> Option<&Path> {
                None
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _channel: &str, _payload: Value) {}
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                let mut counts = self.reads.lock().unwrap();
                *counts.entry(account.to_owned()).or_insert(0) += 1;
                Ok(self.secrets.get(account).cloned())
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        }

        let mut secrets = HashMap::new();
        secrets.insert(
            "g-oauth".to_owned(),
            json!({
                "refreshToken": "rt-google",
                "grantedScopes": GOOGLE_BUNDLE_SCOPES,
                "requestedScopes": GOOGLE_BUNDLE_SCOPES,
                "googleClientId": "cid-1",
            })
            .to_string(),
        );
        secrets.insert(
            "g-oauth:calendar".to_owned(),
            json!({
                "refreshToken": "rt-cal",
                "grantedScopes": GOOGLE_CALENDAR_SCOPES,
                "requestedScopes": GOOGLE_CALENDAR_SCOPES,
                "googleClientId": "cid-1",
            })
            .to_string(),
        );
        secrets.insert("imap-pw".to_owned(), r#"{"password":"secret"}"#.to_owned());

        let host = CountingHost {
            secrets,
            reads: Mutex::new(HashMap::new()),
        };
        let mk_account = |id: &str, profile: &str, auth_kind: &str, mail_transport: &str| AccountRecord {
            id: id.to_owned(),
            email: format!("{id}@example.invalid"),
            username: format!("{id}@example.invalid"),
            profile: profile.to_owned(),
            imap_host: "imap.example.invalid".to_owned(),
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.example.invalid".to_owned(),
            smtp_port: 465,
            smtp_tls: true,
            delimiter: "/".to_owned(),
            auth_error: None,
            created_at: 0,
            display_name: None,
            label: None,
            auth_kind: auth_kind.to_owned(),
            mail_transport: mail_transport.to_owned(),
            gmail_generation: None,
            send_as_json: None,
        };
        let accounts = vec![
            mk_account("g-oauth", "gmail", "oauth2", "gmail_api"),
            mk_account("imap-pw", "custom", "password", "imap"),
        ];

        let grants = account_grants(&host, &accounts);
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0]["id"], "g-oauth");
        assert_eq!(grants[0]["broadGoogleGrant"], false);
        assert_eq!(grants[1]["id"], "imap-pw");
        assert_eq!(grants[1]["organize"], false);

        let reads = host.reads.lock().unwrap();
        assert_eq!(
            reads.get("imap-pw").copied().unwrap_or(0),
            0,
            "non-OAuth IMAP password secret must not be read during oauthStatus"
        );
        for (key, count) in reads.iter() {
            assert!(
                *count <= 1,
                "keychain key {key} was read {count} times instead of at most once"
            );
        }
    }
}
