use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::Path,
};

use morrow_ipc_dispatcher::{
    runtime_seam::HttpProfile,
    spoke::{validate_external_url, SpokeHost},
    Window,
};
use serde_json::{json, Value};

use crate::{
    calendar_api::{
        create_event, delete_event, list_calendars, list_events_for_ids, selected_calendar_ids,
        shared_http_client, update_event, valid_availability_request, CalendarEndpoints,
    },
    dates::month_window,
    oauth::{
        calendar_status_data, connect_calendar_pkce, gate_account, load_google_client, ok_envelope,
        parse_grant, provider_of, secret_key_for, AccountRow, ApiError, LiveTokenSession,
        OAuthEndpoints, Provider, TokenSession,
    },
};

pub trait CalendarHost {
    fn profile_dir(&self) -> Option<&Path>;
    fn list_accounts(&self) -> Result<Vec<AccountRow>, String>;
    fn read_secret(&self, account: &str) -> Result<Option<String>, String>;
    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String>;
    fn delete_secret(&mut self, account: &str) -> Result<bool, String>;
    fn open_external_url(&mut self, url: &str) -> Result<(), String>;
    fn calendar_endpoints(&self) -> CalendarEndpoints {
        CalendarEndpoints::default()
    }
    fn oauth_endpoints(&self) -> OAuthEndpoints {
        OAuthEndpoints::default()
    }
    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        None
    }
    fn http_client(&self) -> Option<reqwest::Client> {
        None
    }
}

struct SpokeCalendarAdapter<'a>(&'a mut dyn SpokeHost);

impl CalendarHost for SpokeCalendarAdapter<'_> {
    fn profile_dir(&self) -> Option<&Path> {
        self.0.profile_dir()
    }

    fn list_accounts(&self) -> Result<Vec<AccountRow>, String> {
        let raw = self.0.list_accounts()?;
        let arr = raw
            .as_array()
            .ok_or_else(|| "Account list must be an array".to_owned())?;
        arr.iter().map(parse_spoke_account).collect()
    }

    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        self.0.read_secret(account)
    }

    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        self.0.write_secret(account, secret_json)
    }

    fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
        self.0.delete_secret(account)
    }

    fn open_external_url(&mut self, url: &str) -> Result<(), String> {
        let validated = validate_external_url(url)?;
        self.0.open_external_url(validated)
    }

    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.0
            .runtime_handle()
            .and_then(|handle| handle.downcast_ref::<tokio::runtime::Handle>().cloned())
    }

    fn http_client(&self) -> Option<reqwest::Client> {
        self.0
            .http_client_handle(HttpProfile::StandardNoRedirect)
            .and_then(|handle| {
                handle
                    .downcast_ref::<reqwest::Client>(HttpProfile::StandardNoRedirect)
                    .cloned()
            })
    }
}

fn parse_spoke_account(value: &Value) -> Result<AccountRow, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "Account row must be an object".to_owned())?;
    let str_field = |snake: &str, camel: &str| -> String {
        obj.get(snake)
            .or_else(|| obj.get(camel))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let id = str_field("id", "id");
    if id.is_empty() {
        return Err("Account row missing id".to_owned());
    }
    let auth_kind = {
        let v = str_field("auth_kind", "authKind");
        if v.is_empty() {
            "password".to_owned()
        } else {
            v
        }
    };
    let mail_transport = {
        let v = str_field("mail_transport", "mailTransport");
        if v.is_empty() {
            "imap".to_owned()
        } else {
            v
        }
    };
    let gmail_generation = obj
        .get("gmail_generation")
        .or_else(|| obj.get("gmailGeneration"))
        .and_then(Value::as_i64);
    let created_at = obj
        .get("created_at")
        .or_else(|| obj.get("createdAt"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(AccountRow {
        id,
        email: str_field("email", "email"),
        username: str_field("username", "username"),
        profile: str_field("profile", "profile"),
        auth_kind,
        mail_transport,
        gmail_generation,
        imap_host: str_field("imap_host", "imapHost"),
        smtp_host: str_field("smtp_host", "smtpHost"),
        created_at,
    })
}

fn is_calendar_channel(channel: &str) -> bool {
    matches!(
        channel,
        "calendar:status"
            | "calendar:connect"
            | "calendar:list"
            | "calendar:createEvent"
            | "calendar:updateEvent"
            | "calendar:deleteEvent"
    )
}

fn window_admits_calendar_channel(window: Window, channel: &str) -> bool {
    match window {
        Window::Main => is_calendar_channel(channel),
        // Compose uses `calendar:list` for the reply slot picker (`host/main.js` preload parity).
        Window::Compose => channel == "calendar:list",
        Window::Reader | Window::Translate | Window::AiSetup | Window::ReceiptPdf => false,
    }
}

/// Handles IPC channels owned by this domain spoke (`calendar:*`) via `SpokeHost`.
/// Enforces `host.window()` isolation: `Window::Main` for all 6 channels, `Window::Compose`
/// for `calendar:list` only, and fails closed with `Unsupported channel` for other windows.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if !is_calendar_channel(channel) {
        return None;
    }
    if !window_admits_calendar_channel(host.window(), channel) {
        return Some(json!({ "error": "Unsupported channel" }));
    }
    let mut adapter = SpokeCalendarAdapter(host);
    dispatch_with_host(&mut adapter, channel, payload)
}

pub fn dispatch_with_host(
    host: &mut dyn CalendarHost,
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    let runtime = host.runtime_handle();
    crate::oauth::with_runtime_handle(runtime, || {
        let result = match channel {
            "calendar:status" => handle_status(host),
            "calendar:connect" => handle_connect(host, payload),
            "calendar:list" => handle_list(host, payload),
            "calendar:createEvent" => handle_create_event(host, payload),
            "calendar:updateEvent" => handle_update_event(host, payload),
            "calendar:deleteEvent" => handle_delete_event(host, payload),
            _ => return None,
        };
        let envelope = match result {
            Ok(val) => val,
            Err(err) => err.to_envelope(),
        };
        Some(json!({ "value": envelope }))
    })
}

struct GrantSnapshot {
    account: AccountRow,
    connection_key: String,
    google_client_id: Option<String>,
    secrets: HashMap<String, Option<String>>,
}

impl GrantSnapshot {
    fn capture(host: &dyn CalendarHost, account: AccountRow) -> Result<Self, ApiError> {
        let profile_dir = host.profile_dir();
        let google_client_id = load_google_client(profile_dir).map(|c| c.client_id);
        let connection_key = account.connection_key();
        let mut secrets = HashMap::new();
        let mut keys = vec![account.id.clone()];
        if matches!(
            provider_of(&account),
            Provider::Google | Provider::Microsoft
        ) {
            for purpose in ["bundle", "calendar", "organize", "rules", "vacation"] {
                keys.push(format!("{}:{purpose}", account.id));
            }
        }
        for key in keys {
            let val = host
                .read_secret(&key)
                .map_err(|_| ApiError::new("keychain", "Could not read saved permissions."))?;
            secrets.insert(key, val);
        }
        Ok(Self {
            account,
            connection_key,
            google_client_id,
            secrets,
        })
    }

    fn verify_current(&self, host: &dyn CalendarHost) -> Result<(), ApiError> {
        let profile_dir = host.profile_dir();
        let current_client = load_google_client(profile_dir).map(|c| c.client_id);
        let accounts = host
            .list_accounts()
            .map_err(|_| ApiError::new("mail_db", "Mailbox unavailable."))?;
        let current_acct = accounts.into_iter().find(|a| a.id == self.account.id);
        let acct_changed = current_acct
            .as_ref()
            .is_none_or(|a| a.connection_key() != self.connection_key);
        let secret_changed = self
            .secrets
            .iter()
            .any(|(k, v)| host.read_secret(k).map(|cur| &cur != v).unwrap_or(true));
        if current_client != self.google_client_id || acct_changed || secret_changed {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh the feature and try again.",
            ));
        }
        Ok(())
    }
}

fn find_account(host: &dyn CalendarHost, params: &Value) -> Result<Option<AccountRow>, ApiError> {
    let id = params
        .get("accountId")
        .or_else(|| params.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let Some(id) = id else {
        return Ok(None);
    };
    let rows = host
        .list_accounts()
        .map_err(|_| ApiError::new("mail_db", "Mailbox unavailable."))?;
    Ok(rows.into_iter().find(|r| r.id == id))
}

fn handle_status(host: &dyn CalendarHost) -> Result<Value, ApiError> {
    let rows = host
        .list_accounts()
        .map_err(|_| ApiError::new("mail_db", "Mailbox unavailable."))?;
    let profile_dir = host.profile_dir();
    let read_fn = |k: &str| host.read_secret(k);
    let data = calendar_status_data(&rows, profile_dir, &read_fn)?;
    Ok(ok_envelope(data))
}

fn handle_connect(host: &mut dyn CalendarHost, params: &Value) -> Result<Value, ApiError> {
    let Some(account) = find_account(host, params)? else {
        return Err(ApiError::new("no_account", "Connect the mailbox first."));
    };
    let force = params.get("forceReauthorize") == Some(&Value::Bool(true));
    let profile_dir = host.profile_dir().map(Path::to_path_buf);
    let endpoints = host.oauth_endpoints();
    let http = match host.http_client() {
        Some(client) => client,
        None => shared_http_client()?.clone(),
    };

    // Capture a live GrantSnapshot before opening the browser so concurrent account or secret
    // changes during PKCE are detected before any credentials are persisted.
    let snapshot = GrantSnapshot::capture(host, account.clone())?;
    snapshot.verify_current(host)?;

    // Use RefCell-backed working state so read/write/delete closures stay clean while host opens the browser.
    let state = RefCell::new((
        snapshot.secrets.clone(),
        Vec::<(String, Option<String>)>::new(),
    ));
    let result = {
        let read_secret = |k: &str| -> Result<Option<String>, String> {
            Ok(state.borrow().0.get(k).cloned().flatten())
        };
        let mut write_secret = |k: &str, v: &str| -> Result<(), String> {
            let mut guard = state.borrow_mut();
            guard.0.insert(k.to_owned(), Some(v.to_owned()));
            guard.1.push((k.to_owned(), Some(v.to_owned())));
            Ok(())
        };
        let mut delete_secret = |k: &str| -> Result<bool, String> {
            let mut guard = state.borrow_mut();
            let existed = guard.0.insert(k.to_owned(), None).flatten().is_some();
            guard.1.push((k.to_owned(), None));
            Ok(existed)
        };
        let mut open_browser = |url: &str| -> Result<(), String> { host.open_external_url(url) };
        let refresh_account = |id: &str| -> Option<AccountRow> {
            (id == snapshot.account.id).then(|| snapshot.account.clone())
        };

        connect_calendar_pkce(
            &account,
            force,
            profile_dir.as_deref(),
            &endpoints,
            &http,
            &read_secret,
            &mut write_secret,
            &mut delete_secret,
            &mut open_browser,
            &refresh_account,
        )
    }?;
    // Re-verify live host state after PKCE callback/exchange before persisting any credentials.
    snapshot.verify_current(host)?;
    let pending_writes = state.into_inner().1;
    let mut previous_by_key: HashMap<String, Option<String>> = HashMap::new();
    for (k, _) in &pending_writes {
        if !previous_by_key.contains_key(k) {
            let prev = host
                .read_secret(k)
                .map_err(|_| ApiError::new("keychain", "Could not read saved permissions."))?;
            previous_by_key.insert(k.clone(), prev);
        }
    }

    let mut applied_keys: Vec<String> = Vec::with_capacity(pending_writes.len());
    for (k, v_opt) in pending_writes {
        applied_keys.push(k.clone());
        let step_res = match v_opt {
            Some(v) => host.write_secret(&k, &v),
            None => host.delete_secret(&k).map(|_| ()),
        };
        if step_res.is_err() {
            let mut restored = HashSet::new();
            for prev_key in applied_keys.iter().rev() {
                if !restored.insert(prev_key.as_str()) {
                    continue;
                }
                match previous_by_key.get(prev_key).and_then(|v| v.as_deref()) {
                    Some(prev_val) => {
                        let _ = host.write_secret(prev_key, prev_val);
                    }
                    None => {
                        let _ = host.delete_secret(prev_key);
                    }
                }
            }
            return Err(ApiError::new(
                "keychain",
                "Could not save permissions. Previous credentials were restored.",
            ));
        }
    }
    Ok(ok_envelope(result))
}

fn handle_list(host: &mut dyn CalendarHost, params: &Value) -> Result<Value, ApiError> {
    let availability_only = params.get("availabilityOnly") == Some(&Value::Bool(true));
    if availability_only && !valid_availability_request(params) {
        return Err(ApiError::new(
            "invalid",
            "Choose a mailbox and a non-empty set of checked calendars.",
        ));
    }
    let Some(account) = find_account(host, params)? else {
        return Ok(ok_envelope(json!({
            "api": false,
            "reason": "needs_auth",
            "calendars": [],
            "events": [],
            "accountId": Value::Null,
            "provider": "",
            "truncated": false,
        })));
    };
    let profile_dir = host.profile_dir().map(Path::to_path_buf);
    let read_fn = |k: &str| host.read_secret(k);
    let gate = gate_account(&account, "calendar", profile_dir.as_deref(), &read_fn)?;
    if !gate.ok {
        return Ok(ok_envelope(json!({
            "api": false,
            "reason": gate.reason,
            "message": gate.message,
            "calendars": [],
            "events": [],
            "accountId": account.id,
            "provider": gate.provider.as_str(),
            "grantedScopes": gate.scopes,
            "truncated": false,
        })));
    }
    let time_min = params.get("timeMin").and_then(Value::as_str).unwrap_or("");
    let time_max = params.get("timeMax").and_then(Value::as_str).unwrap_or("");
    let Some((norm_min, norm_max)) = month_window(time_min, time_max) else {
        return Err(ApiError::new("invalid", "Choose a month range."));
    };

    let (calendars, listed, granted_scopes) = with_calendar_session(
        host,
        &account,
        gate.provider,
        profile_dir.as_deref(),
        |http, endpoints, session| {
            let calendars = list_calendars(http, endpoints, gate.provider, session)?;
            let requested: Option<Vec<String>> = if availability_only {
                params
                    .get("calendarIds")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
            } else {
                None
            };
            let calendar_ids = requested
                .clone()
                .unwrap_or_else(|| selected_calendar_ids(&calendars, params));
            let mut missing = Vec::new();
            if let Some(req) = &requested {
                let known: std::collections::HashSet<&str> = calendars
                    .iter()
                    .filter_map(|c| c.get("id").and_then(Value::as_str))
                    .collect();
                for id in req {
                    if !known.contains(id.as_str()) {
                        missing.push(id.clone());
                    }
                }
            }
            let listed = if !calendar_ids.is_empty() && missing.is_empty() {
                list_events_for_ids(
                    http,
                    endpoints,
                    gate.provider,
                    session,
                    &calendar_ids,
                    &norm_min,
                    &norm_max,
                )?
            } else {
                crate::calendar_api::ListedEvents {
                    events: Vec::new(),
                    truncated: false,
                    calendar_ids: calendar_ids.clone(),
                    incomplete_calendar_ids: missing,
                }
            };
            let scopes = if session.granted_scopes().is_empty() {
                gate.scopes.clone()
            } else {
                session.granted_scopes().to_owned()
            };
            Ok((calendars, listed, scopes))
        },
    )?;

    let include_coverage =
        availability_only || params.get("includeCoverage") == Some(&Value::Bool(true));
    let mut out = serde_json::Map::new();
    out.insert("api".to_owned(), json!(true));
    out.insert("reason".to_owned(), json!(""));
    out.insert("calendars".to_owned(), json!(calendars));
    out.insert("events".to_owned(), json!(listed.events));
    out.insert("truncated".to_owned(), json!(listed.truncated));
    out.insert(
        "calendarId".to_owned(),
        json!(listed.calendar_ids.first().cloned().unwrap_or_default()),
    );
    out.insert("calendarIds".to_owned(), json!(listed.calendar_ids));
    if include_coverage && !listed.incomplete_calendar_ids.is_empty() {
        out.insert(
            "incompleteCalendarIds".to_owned(),
            json!(listed.incomplete_calendar_ids),
        );
    }
    out.insert("accountId".to_owned(), json!(account.id));
    out.insert("provider".to_owned(), json!(gate.provider.as_str()));
    out.insert("timeMin".to_owned(), json!(norm_min));
    out.insert("timeMax".to_owned(), json!(norm_max));
    out.insert("grantedScopes".to_owned(), json!(granted_scopes));
    Ok(ok_envelope(Value::Object(out)))
}

fn handle_create_event(host: &mut dyn CalendarHost, params: &Value) -> Result<Value, ApiError> {
    let Some(account) = find_account(host, params)? else {
        return Err(ApiError::new("no_account", "Connect the mailbox first."));
    };
    let profile_dir = host.profile_dir().map(Path::to_path_buf);
    let read_fn = |k: &str| host.read_secret(k);
    let gate = gate_account(&account, "calendar", profile_dir.as_deref(), &read_fn)?;
    if !gate.ok {
        return Err(ApiError::new(gate.reason, gate.message));
    }
    let calendar_id = params
        .get("calendarId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let event = with_calendar_session(
        host,
        &account,
        gate.provider,
        profile_dir.as_deref(),
        |http, endpoints, session| {
            create_event(http, endpoints, gate.provider, session, calendar_id, params)
        },
    )?;
    Ok(ok_envelope(event))
}

fn handle_update_event(host: &mut dyn CalendarHost, params: &Value) -> Result<Value, ApiError> {
    let Some(account) = find_account(host, params)? else {
        return Err(ApiError::new("no_account", "Connect the mailbox first."));
    };
    let profile_dir = host.profile_dir().map(Path::to_path_buf);
    let read_fn = |k: &str| host.read_secret(k);
    let gate = gate_account(&account, "calendar", profile_dir.as_deref(), &read_fn)?;
    if !gate.ok {
        return Err(ApiError::new(gate.reason, gate.message));
    }
    let calendar_id = params
        .get("calendarId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let event_id = params.get("eventId").and_then(Value::as_str).unwrap_or("");
    let event = with_calendar_session(
        host,
        &account,
        gate.provider,
        profile_dir.as_deref(),
        |http, endpoints, session| {
            update_event(
                http,
                endpoints,
                gate.provider,
                session,
                calendar_id,
                event_id,
                params,
            )
        },
    )?;
    Ok(ok_envelope(event))
}

fn handle_delete_event(host: &mut dyn CalendarHost, params: &Value) -> Result<Value, ApiError> {
    let Some(account) = find_account(host, params)? else {
        return Err(ApiError::new("no_account", "Connect the mailbox first."));
    };
    let profile_dir = host.profile_dir().map(Path::to_path_buf);
    let read_fn = |k: &str| host.read_secret(k);
    let gate = gate_account(&account, "calendar", profile_dir.as_deref(), &read_fn)?;
    if !gate.ok {
        return Err(ApiError::new(gate.reason, gate.message));
    }
    let calendar_id = params
        .get("calendarId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let event_id = params.get("eventId").and_then(Value::as_str).unwrap_or("");
    let deleted = with_calendar_session(
        host,
        &account,
        gate.provider,
        profile_dir.as_deref(),
        |http, endpoints, session| {
            delete_event(
                http,
                endpoints,
                gate.provider,
                session,
                calendar_id,
                event_id,
            )
        },
    )?;
    Ok(ok_envelope(deleted))
}

fn with_calendar_session<T, F>(
    host: &mut dyn CalendarHost,
    account: &AccountRow,
    provider: Provider,
    profile_dir: Option<&Path>,
    work: F,
) -> Result<T, ApiError>
where
    F: FnOnce(
        &reqwest::Client,
        &CalendarEndpoints,
        &mut LiveTokenSession<'_>,
    ) -> Result<T, ApiError>,
{
    let snapshot = GrantSnapshot::capture(host, account.clone())?;
    snapshot.verify_current(host)?;

    let read_snap = |k: &str| -> Result<Option<String>, String> {
        Ok(snapshot.secrets.get(k).cloned().flatten())
    };
    let key = secret_key_for(account, "calendar", profile_dir, &read_snap)?;
    let raw = snapshot
        .secrets
        .get(&key)
        .and_then(|v| v.as_deref())
        .ok_or_else(|| ApiError::new("needs_auth", "Calendar needs a calendar grant."))?;
    let grant = parse_grant(Some(raw))
        .filter(|g| !g.refresh_token.is_empty())
        .ok_or_else(|| ApiError::new("needs_auth", "Calendar needs a calendar grant."))?;

    let http = match host.http_client() {
        Some(client) => client,
        None => shared_http_client()?.clone(),
    };
    let cal_endpoints = host.calendar_endpoints();
    let oauth_endpoints = host.oauth_endpoints();

    let secret_state = RefCell::new((snapshot.secrets.clone(), Vec::<(String, String)>::new()));
    let result = {
        let read_secret = |k: &str| -> Result<Option<String>, String> {
            Ok(secret_state.borrow().0.get(k).cloned().flatten())
        };
        let mut write_secret = |k: &str, v: &str| -> Result<(), String> {
            let mut guard = secret_state.borrow_mut();
            guard.0.insert(k.to_owned(), Some(v.to_owned()));
            if let Some(existing) = guard.1.iter_mut().find(|(ek, _)| ek == k) {
                existing.1 = v.to_owned();
            } else {
                guard.1.push((k.to_owned(), v.to_owned()));
            }
            Ok(())
        };
        let check_context = |_acct: &AccountRow, _key: &str| -> Result<(), ApiError> {
            // Context consistency checked before and after HTTP via GrantSnapshot.
            Ok(())
        };
        let mut session = LiveTokenSession {
            account: account.clone(),
            provider,
            secret_key: key,
            profile_dir,
            endpoints: oauth_endpoints,
            http: http.clone(),
            current: grant,
            read_secret: &read_secret,
            write_secret: &mut write_secret,
            check_context: &check_context,
        };
        work(&http, &cal_endpoints, &mut session)
    };
    let refreshed_writes = secret_state.into_inner().1;

    if !refreshed_writes.is_empty() {
        // Re-verify the pre-HTTP snapshot before persisting rotated/refreshed secrets
        // so an account switch, reauth, or client change is never overwritten, while still
        // saving rotated tokens even if a subsequent calendar API call fails.
        snapshot.verify_current(host)?;
        for (k, v) in refreshed_writes {
            host.write_secret(&k, &v).map_err(|_| {
                ApiError::new(
                    "secure_storage_write",
                    "The renewed connection could not be saved. Check secure-storage access and retry.",
                )
                .retryable(true)
            })?;
        }
    } else if result.is_ok() {
        snapshot.verify_current(host)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::{
        block_on, clear_rate_limits_for_tests, BUNDLE_SCOPES_MICROSOFT, CALENDAR_SCOPES_GOOGLE,
    };
    use std::{
        io::{Read as _, Write as _},
        net::{Ipv4Addr, TcpListener},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        thread,
    };
    use url::Url;

    struct FakeCalendarHost {
        dir: tempfile_dir::TempDir,
        accounts: Vec<AccountRow>,
        secrets: HashMap<String, String>,
        cal_endpoints: CalendarEndpoints,
        oauth_endpoints: OAuthEndpoints,
        opened_urls: Vec<String>,
        auto_callback_code: Option<String>,
    }

    mod tempfile_dir {
        use std::{fs, path::PathBuf};
        pub struct TempDir(pub PathBuf);
        impl TempDir {
            pub fn new(tag: &str) -> Self {
                let unique = format!(
                    "morrow-cal-test-{}-{}",
                    tag,
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                );
                let p = std::env::temp_dir().join(unique);
                fs::create_dir_all(&p).unwrap();
                Self(p)
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    impl CalendarHost for FakeCalendarHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir.0)
        }
        fn list_accounts(&self) -> Result<Vec<AccountRow>, String> {
            Ok(self.accounts.clone())
        }
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.remove(account).is_some())
        }
        fn open_external_url(&mut self, url: &str) -> Result<(), String> {
            self.opened_urls.push(url.to_owned());
            if let Some(code) = self.auto_callback_code.clone() {
                let parsed = Url::parse(url).map_err(|e| e.to_string())?;
                let redirect = parsed
                    .query_pairs()
                    .find(|(k, _)| k == "redirect_uri")
                    .map(|(_, v)| v.into_owned())
                    .unwrap();
                let state = parsed
                    .query_pairs()
                    .find(|(k, _)| k == "state")
                    .map(|(_, v)| v.into_owned())
                    .unwrap();
                thread::spawn(move || {
                    let mut cb = Url::parse(&redirect).unwrap();
                    cb.query_pairs_mut()
                        .append_pair("code", &code)
                        .append_pair("state", &state);
                    let _ = block_on(reqwest::get(cb));
                });
            }
            Ok(())
        }
        fn calendar_endpoints(&self) -> CalendarEndpoints {
            self.cal_endpoints.clone()
        }
        fn oauth_endpoints(&self) -> OAuthEndpoints {
            self.oauth_endpoints.clone()
        }
    }

    fn spawn_mock_http<F>(handler: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(&str, &str, &str, &str) -> (u16, Vec<(String, String)>, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdrs = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdrs.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let end = header_end.unwrap_or(buf.len());
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let body = String::from_utf8_lossy(&buf[end..]).into_owned();
                let mut lines = head.lines();
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let (status, hdrs, resp_body) = handler(method, path, &head, &body);
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    409 => "Conflict",
                    412 => "Precondition Failed",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let mut raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in hdrs {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&resp_body);
                let _ = stream.write_all(raw.as_bytes());
            }
        });
        (base, hits)
    }

    fn google_account(id: &str, email: &str) -> AccountRow {
        AccountRow {
            id: id.to_owned(),
            email: email.to_owned(),
            username: email.to_owned(),
            profile: "gmail".to_owned(),
            auth_kind: "oauth2".to_owned(),
            mail_transport: "gmail_api".to_owned(),
            gmail_generation: Some(1),
            imap_host: "imap.gmail.com".to_owned(),
            smtp_host: "smtp.gmail.com".to_owned(),
            created_at: 1000,
        }
    }

    fn outlook_account(id: &str, email: &str) -> AccountRow {
        AccountRow {
            id: id.to_owned(),
            email: email.to_owned(),
            username: email.to_owned(),
            profile: "outlook".to_owned(),
            auth_kind: "oauth2".to_owned(),
            mail_transport: "imap".to_owned(),
            gmail_generation: None,
            imap_host: "outlook.office365.com".to_owned(),
            smtp_host: "smtp.office365.com".to_owned(),
            created_at: 2000,
        }
    }

    #[test]
    fn loopback_google_and_outlook_calendar_ipc_full_surface() {
        clear_rate_limits_for_tests();
        let captured_if_match: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let if_match_clone = Arc::clone(&captured_if_match);
        let conflict_once = Arc::new(AtomicUsize::new(0));
        let conflict_clone = Arc::clone(&conflict_once);

        let (base, _hits) = spawn_mock_http(move |method, path, head, body| {
            if method == "POST" && path == "/oauth/token" {
                return (
                    200,
                    vec![],
                    json!({
                        "access_token": "fresh-token",
                        "refresh_token": "fresh-refresh",
                        "expires_in": 3600,
                        "scope": CALENDAR_SCOPES_GOOGLE,
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/oauth/userinfo" {
                return (
                    200,
                    vec![],
                    json!({ "email": "alice@example.invalid" }).to_string(),
                );
            }
            if method == "GET" && path.starts_with("/google/users/me/calendarList") {
                return (
                    200,
                    vec![],
                    json!({ "items": [{ "id": "primary", "summary": "Work", "primary": true }] })
                        .to_string(),
                );
            }
            if method == "GET" && path.starts_with("/google/calendars/primary/events?") {
                return (
                    200,
                    vec![],
                    json!({
                        "items": [
                            { "id": "ev1", "summary": "Year 9999", "start": { "dateTime": "9999-12-31T02:00:00Z" }, "end": { "dateTime": "9999-12-31T03:00:00Z" } },
                            { "id": "bad-no-start", "summary": "Broken" }
                        ],
                        "nextPageToken": "page2token"
                    })
                    .to_string(),
                );
            }
            if method == "POST" && path == "/google/calendars/primary/events" {
                let parsed: Value = serde_json::from_str(body).unwrap();
                let op_id = parsed["id"].as_str().unwrap_or("");
                if conflict_clone.fetch_add(1, Ordering::SeqCst) == 0
                    && op_id == "0123456789abcdef0123456789abcdef"
                {
                    return (409, vec![], json!({ "error": { "code": 409 } }).to_string());
                }
                return (
                    200,
                    vec![],
                    json!({
                        "id": op_id,
                        "summary": parsed["summary"],
                        "start": parsed["start"],
                        "end": parsed["end"],
                        "location": parsed["location"],
                        "description": parsed["description"],
                    })
                    .to_string(),
                );
            }
            if method == "GET"
                && path == "/google/calendars/primary/events/0123456789abcdef0123456789abcdef"
            {
                return (
                    200,
                    vec![],
                    json!({
                        "id": "0123456789abcdef0123456789abcdef",
                        "summary": "Standup",
                        "start": { "dateTime": "2026-05-01T10:00:00.000Z" },
                        "end": { "dateTime": "2026-05-01T10:30:00.000Z" },
                        "location": "Room 1",
                        "description": "Notes",
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/graph/calendars/primary/events/ev-ms" {
                return (
                    200,
                    vec![],
                    json!({
                        "id": "ev-ms",
                        "@odata.etag": "W/\"etag-1\"",
                        "isOnlineMeeting": false,
                        "body": { "contentType": "Text", "content": "Old description" },
                    })
                    .to_string(),
                );
            }
            if method == "PATCH" && path == "/graph/calendars/primary/events/ev-ms" {
                for line in head.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("if-match") {
                            if_match_clone.lock().unwrap().push(v.trim().to_owned());
                        }
                    }
                }
                return (
                    412,
                    vec![],
                    json!({ "error": { "code": "ErrorIrresolvableConflict" } }).to_string(),
                );
            }
            if method == "DELETE" && path == "/graph/calendars/primary/events/ev-ms" {
                return (200, vec![], String::new());
            }
            (
                404,
                vec![],
                json!({ "error": "unhandled", "path": path }).to_string(),
            )
        });

        let mut host = FakeCalendarHost {
            dir: tempfile_dir::TempDir::new("ipc"),
            accounts: vec![
                google_account("g1", "alice@example.invalid"),
                outlook_account("m1", "bob@example.invalid"),
            ],
            secrets: HashMap::new(),
            cal_endpoints: CalendarEndpoints {
                google_root: format!("{base}/google"),
                graph_root: format!("{base}/graph"),
                graph_next_origin: Some(base.clone()),
            },
            oauth_endpoints: OAuthEndpoints {
                google_authorize: format!("{base}/oauth/auth"),
                google_token: format!("{base}/oauth/token"),
                google_userinfo: format!("{base}/oauth/userinfo"),
                microsoft_authorize: format!("{base}/oauth/auth"),
                microsoft_token: format!("{base}/oauth/token"),
                microsoft_profile: format!("{base}/oauth/userinfo"),
            },
            opened_urls: Vec::new(),
            auto_callback_code: Some("auth-code-1".to_owned()),
        };

        // Write imported Google Desktop OAuth JSON inside isolated profile dir.
        let client_id = "12345.apps.googleusercontent.com";
        std::fs::write(
            host.dir.0.join("google-oauth.json"),
            json!({ "installed": { "client_id": client_id, "client_secret": "test-only" } })
                .to_string(),
        )
        .unwrap();

        // 1. calendar:status before grant
        let status_res = dispatch_with_host(&mut host, "calendar:status", &json!({})).unwrap();
        assert_eq!(status_res["value"]["success"], true);
        assert_eq!(
            status_res["value"]["data"]["accounts"][0]["calendar"],
            false
        );
        assert_eq!(
            status_res["value"]["data"]["accounts"][0]["calendarReason"],
            "needs_auth"
        );

        // 2. calendar:connect (Google separate :calendar slot PKCE flow)
        let conn_res =
            dispatch_with_host(&mut host, "calendar:connect", &json!({ "accountId": "g1" }))
                .unwrap();
        assert_eq!(conn_res["value"]["success"], true, "{conn_res}");
        assert_eq!(conn_res["value"]["data"]["api"], true);
        assert!(host.secrets.contains_key("g1:calendar"));
        assert!(!host.secrets.contains_key("g1:bundle"));

        // 3. calendar:list availabilityOnly validation & incompleteCalendarIds
        let bad_avail = dispatch_with_host(
            &mut host,
            "calendar:list",
            &json!({ "accountId": "g1", "availabilityOnly": true, "calendarIds": [] }),
        )
        .unwrap();
        assert_eq!(bad_avail["value"]["error"]["code"], "invalid");

        let listed = dispatch_with_host(
            &mut host,
            "calendar:list",
            &json!({
                "accountId": "g1",
                "timeMin": "9999-12-01T00:00:00Z",
                "timeMax": "9999-12-31T23:59:59Z",
                "includeCoverage": true,
            }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true, "{listed}");
        assert_eq!(listed["value"]["data"]["truncated"], true);
        assert_eq!(
            listed["value"]["data"]["incompleteCalendarIds"],
            json!(["primary"])
        );

        // 4. calendar:createEvent with 32-hex operationId + 409 idempotent recovery
        let created = dispatch_with_host(
            &mut host,
            "calendar:createEvent",
            &json!({
                "accountId": "g1",
                "calendarId": "primary",
                "operationId": "0123456789abcdef0123456789abcdef",
                "title": "Standup",
                "start": "2026-05-01T10:00:00Z",
                "end": "2026-05-01T10:30:00Z",
                "location": "Room 1",
                "description": "Notes",
            }),
        )
        .unwrap();
        assert_eq!(created["value"]["success"], true, "{created}");
        assert_eq!(
            created["value"]["data"]["id"],
            "0123456789abcdef0123456789abcdef"
        );

        // 5. calendar:updateEvent If-Match etag & 412 -> conflict on Outlook :bundle
        host.secrets.insert(
            "m1:bundle".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "refreshToken": "ms-refresh",
                "accessToken": "ms-access",
                "expiresAt": i64::MAX / 2,
                "grantedScopes": BUNDLE_SCOPES_MICROSOFT,
                "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
            })
            .to_string(),
        );
        let updated = dispatch_with_host(
            &mut host,
            "calendar:updateEvent",
            &json!({
                "accountId": "m1",
                "calendarId": "primary",
                "eventId": "ev-ms",
                "description": "New description",
                "descriptionBase": "Old description",
            }),
        )
        .unwrap();
        assert_eq!(updated["value"]["error"]["code"], "conflict", "{updated}");
        assert_eq!(
            captured_if_match.lock().unwrap().as_slice(),
            &["W/\"etag-1\""]
        );

        // 6. calendar:deleteEvent
        let deleted = dispatch_with_host(
            &mut host,
            "calendar:deleteEvent",
            &json!({
                "accountId": "m1",
                "calendarId": "primary",
                "eventId": "ev-ms",
            }),
        )
        .unwrap();
        assert_eq!(deleted["value"]["success"], true);
        assert_eq!(deleted["value"]["data"]["deleted"], true);
    }

    struct FakeSpokeHost {
        dir: tempfile_dir::TempDir,
        window: Window,
        accounts: Value,
        secrets: HashMap<String, String>,
        opened_urls: Vec<String>,
    }

    impl SpokeHost for FakeSpokeHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir.0)
        }
        fn window(&self) -> Window {
            self.window
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, _channel: &str, _payload: Value) {}
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.remove(account).is_some())
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        fn list_accounts(&self) -> Result<Value, String> {
            Ok(self.accounts.clone())
        }
        fn open_external_url(&mut self, url: &str) -> Result<(), String> {
            self.opened_urls.push(url.to_owned());
            Ok(())
        }
    }

    #[test]
    fn spoke_host_dispatch_enforces_window_isolation_and_bridges_accounts() {
        let mut host = FakeSpokeHost {
            dir: tempfile_dir::TempDir::new("spoke"),
            window: Window::Main,
            accounts: json!([{
                "id": "g1",
                "email": "alice@example.invalid",
                "username": "alice@example.invalid",
                "profile": "gmail",
                "auth_kind": "oauth2",
                "mail_transport": "gmail_api",
                "gmail_generation": 1,
                "imap_host": "imap.gmail.com",
                "smtp_host": "smtp.gmail.com",
                "created_at": 1000,
            }]),
            secrets: HashMap::new(),
            opened_urls: Vec::new(),
        };

        // Non-calendar channel returns None so other spokes can handle it.
        assert!(dispatch(&mut host, "mail:listInboxRules", &json!({})).is_none());

        // Main window admits calendar:status and parses snake_case CoreSpokeHost rows.
        let status = dispatch(&mut host, "calendar:status", &json!({})).unwrap();
        assert_eq!(status["value"]["success"], true);
        assert_eq!(status["value"]["data"]["accounts"][0]["provider"], "google");
        assert_eq!(
            status["value"]["data"]["accounts"][0]["mailTransport"],
            "gmail_api"
        );

        // SpokeCalendarAdapter validates external URLs and bridges open_external_url.
        {
            let mut adapter = SpokeCalendarAdapter(&mut host);
            assert!(adapter
                .open_external_url("https://accounts.google.com/o/oauth2/v2/auth")
                .is_ok());
            assert!(adapter.open_external_url("javascript:alert(1)").is_err());
        }
        assert_eq!(
            host.opened_urls,
            vec!["https://accounts.google.com/o/oauth2/v2/auth".to_owned()]
        );

        // Compose window admits calendar:list (needs_auth when ungranted) and rejects other 5 channels.
        host.window = Window::Compose;
        let compose_list = dispatch(&mut host, "calendar:list", &json!({})).unwrap();
        assert_eq!(compose_list["value"]["success"], true);
        assert_eq!(compose_list["value"]["data"]["reason"], "needs_auth");
        for blocked in [
            "calendar:status",
            "calendar:connect",
            "calendar:createEvent",
            "calendar:updateEvent",
            "calendar:deleteEvent",
        ] {
            assert_eq!(
                dispatch(&mut host, blocked, &json!({})),
                Some(json!({ "error": "Unsupported channel" }))
            );
        }

        // Reader, Translate, AiSetup, ReceiptPdf reject all 6 calendar:* channels.
        for disallowed in [
            Window::Reader,
            Window::Translate,
            Window::AiSetup,
            Window::ReceiptPdf,
        ] {
            host.window = disallowed;
            for ch in [
                "calendar:status",
                "calendar:connect",
                "calendar:list",
                "calendar:createEvent",
                "calendar:updateEvent",
                "calendar:deleteEvent",
            ] {
                assert_eq!(
                    dispatch(&mut host, ch, &json!({})),
                    Some(json!({ "error": "Unsupported channel" }))
                );
            }
        }
    }

    #[test]
    fn rotated_refresh_token_persists_when_downstream_api_fails_and_rejects_when_snapshot_changes()
    {
        clear_rate_limits_for_tests();
        let shared_secrets: Arc<Mutex<HashMap<String, String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mutate_on_calendars = Arc::new(AtomicUsize::new(0));
        let mutate_clone = Arc::clone(&mutate_on_calendars);
        let secrets_srv = Arc::clone(&shared_secrets);

        let (base, _hits) = spawn_mock_http(move |method, path, _head, body| {
            if method == "POST" && path == "/oauth/token" {
                let scope = if body.contains("g-sec") {
                    CALENDAR_SCOPES_GOOGLE
                } else {
                    BUNDLE_SCOPES_MICROSOFT
                };
                return (
                    200,
                    vec![],
                    json!({
                        "access_token": "rotated-at-2",
                        "refresh_token": "rotated-rt-2",
                        "expires_in": 3600,
                        "scope": scope,
                    })
                    .to_string(),
                );
            }
            if method == "GET"
                && (path.starts_with("/graph/calendars")
                    || path.starts_with("/google/users/me/calendarList"))
            {
                if mutate_clone.load(Ordering::SeqCst) == 1 {
                    secrets_srv.lock().unwrap().insert(
                        "m1:bundle".to_owned(),
                        json!({
                            "provider": "microsoft",
                            "purpose": "bundle",
                            "refreshToken": "concurrent-reauth-rt",
                            "accessToken": "concurrent-reauth-at",
                            "expiresAt": i64::MAX / 2,
                            "grantedScopes": BUNDLE_SCOPES_MICROSOFT,
                            "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
                        })
                        .to_string(),
                    );
                }
                return (
                    500,
                    vec![],
                    json!({ "error": { "code": "InternalServerError" } }).to_string(),
                );
            }
            (404, vec![], "{}".to_owned())
        });

        struct SharedSecretCalendarHost {
            dir: tempfile_dir::TempDir,
            accounts: Vec<AccountRow>,
            secrets: Arc<Mutex<HashMap<String, String>>>,
            cal_endpoints: CalendarEndpoints,
            oauth_endpoints: OAuthEndpoints,
        }

        impl CalendarHost for SharedSecretCalendarHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir.0)
            }
            fn list_accounts(&self) -> Result<Vec<AccountRow>, String> {
                Ok(self.accounts.clone())
            }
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
            fn open_external_url(&mut self, _url: &str) -> Result<(), String> {
                Ok(())
            }
            fn calendar_endpoints(&self) -> CalendarEndpoints {
                self.cal_endpoints.clone()
            }
            fn oauth_endpoints(&self) -> OAuthEndpoints {
                self.oauth_endpoints.clone()
            }
        }

        let mut host = SharedSecretCalendarHost {
            dir: tempfile_dir::TempDir::new("cal-rotate"),
            accounts: vec![outlook_account("m1", "bob@example.invalid")],
            secrets: Arc::clone(&shared_secrets),
            cal_endpoints: CalendarEndpoints {
                google_root: format!("{base}/google"),
                graph_root: format!("{base}/graph"),
                graph_next_origin: Some(base.clone()),
            },
            oauth_endpoints: OAuthEndpoints {
                google_authorize: format!("{base}/oauth/auth"),
                google_token: format!("{base}/oauth/token"),
                google_userinfo: format!("{base}/oauth/userinfo"),
                microsoft_authorize: format!("{base}/oauth/auth"),
                microsoft_token: format!("{base}/oauth/token"),
                microsoft_profile: format!("{base}/oauth/userinfo"),
            },
        };

        // Case 1: Refresh succeeds with rotated refresh_token, then /calendars returns 500.
        // Rotated refresh_token MUST still be persisted so account is not locked out.
        host.secrets.lock().unwrap().insert(
            "m1:bundle".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "refreshToken": "initial-rt-1",
                "accessToken": "expired-at-1",
                "expiresAt": 1,
                "grantedScopes": BUNDLE_SCOPES_MICROSOFT,
                "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
            })
            .to_string(),
        );
        let res_500 = dispatch_with_host(
            &mut host,
            "calendar:list",
            &json!({
                "accountId": "m1",
                "timeMin": "2026-05-01T00:00:00Z",
                "timeMax": "2026-05-31T23:59:59Z"
            }),
        )
        .unwrap();
        assert_eq!(res_500["value"]["success"], false, "{res_500}");
        assert_eq!(res_500["value"]["error"]["status"], 500, "{res_500}");
        let saved_after_500 = host.read_secret("m1:bundle").unwrap().unwrap();
        let saved_grant: Value = serde_json::from_str(&saved_after_500).unwrap();
        assert_eq!(
            saved_grant["refreshToken"], "rotated-rt-2",
            "rotated refresh_token must be persisted even when downstream /calendars fails: {saved_after_500}"
        );
        assert_eq!(saved_grant["accessToken"], "rotated-at-2");

        // Case 2: GrantSnapshot changes concurrently mid-flight -> refuse stale write & return conflict.
        host.secrets.lock().unwrap().insert(
            "m1:bundle".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "refreshToken": "initial-rt-2",
                "accessToken": "expired-at-2",
                "expiresAt": 1,
                "grantedScopes": BUNDLE_SCOPES_MICROSOFT,
                "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
            })
            .to_string(),
        );
        mutate_on_calendars.store(1, Ordering::SeqCst);
        let res_conflict = dispatch_with_host(
            &mut host,
            "calendar:list",
            &json!({
                "accountId": "m1",
                "timeMin": "2026-05-01T00:00:00Z",
                "timeMax": "2026-05-31T23:59:59Z"
            }),
        )
        .unwrap();
        assert_eq!(res_conflict["value"]["success"], false);
        assert_eq!(
            res_conflict["value"]["error"]["code"], "conflict",
            "changed GrantSnapshot must abort persistence with conflict: {res_conflict}"
        );
        let after_conflict = host.read_secret("m1:bundle").unwrap().unwrap();
        let after_grant: Value = serde_json::from_str(&after_conflict).unwrap();
        assert_eq!(
            after_grant["refreshToken"], "concurrent-reauth-rt",
            "stale refreshed token must not overwrite concurrent reauth secret: {after_conflict}"
        );

        // Case 3: Google Calendar refresh + /calendarList 500 still persists rotated token
        // (exercising &refreshed client validation in oauth::LiveTokenSession::refresh_now).
        mutate_on_calendars.store(0, Ordering::SeqCst);
        let g_cid = "cal-rotate.apps.googleusercontent.com";
        std::fs::write(
            host.dir.0.join("google-oauth.json"),
            json!({ "installed": { "client_id": g_cid, "client_secret": "g-sec" } }).to_string(),
        )
        .unwrap();
        host.accounts
            .push(google_account("g1", "alice@example.invalid"));
        host.secrets.lock().unwrap().insert(
            "g1:calendar".to_owned(),
            json!({
                "provider": "google",
                "purpose": "calendar",
                "refreshToken": "g-rt-1",
                "accessToken": "g-at-1",
                "expiresAt": 1,
                "grantedScopes": CALENDAR_SCOPES_GOOGLE,
                "requestedScopes": CALENDAR_SCOPES_GOOGLE,
                "googleClientId": g_cid,
            })
            .to_string(),
        );
        let g_res_500 = dispatch_with_host(
            &mut host,
            "calendar:list",
            &json!({
                "accountId": "g1",
                "timeMin": "2026-05-01T00:00:00Z",
                "timeMax": "2026-05-31T23:59:59Z"
            }),
        )
        .unwrap();
        assert_eq!(g_res_500["value"]["success"], false, "{g_res_500}");
        let g_saved = host.read_secret("g1:calendar").unwrap().unwrap();
        let g_saved_val: Value = serde_json::from_str(&g_saved).unwrap();
        assert_eq!(g_saved_val["refreshToken"], "rotated-rt-2");
        assert_eq!(g_saved_val["accessToken"], "rotated-at-2");
        assert_eq!(g_saved_val["googleClientId"], g_cid);
    }

    #[test]
    fn handle_connect_rolls_back_partial_writes_when_keychain_write_fails() {
        clear_rate_limits_for_tests();
        let (base, _hits) = spawn_mock_http(move |method, path, _head, _body| {
            if method == "POST" && path == "/oauth/token" {
                return (
                    200,
                    vec![],
                    json!({
                        "access_token": "new-ms-at",
                        "refresh_token": "new-ms-rt",
                        "expires_in": 3600,
                        "scope": "offline_access Calendars.ReadWrite",
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/oauth/userinfo" {
                return (
                    200,
                    vec![],
                    json!({ "userPrincipalName": "bob@example.invalid" }).to_string(),
                );
            }
            (404, vec![], "{}".to_owned())
        });

        struct FailSecondWriteHost {
            inner: FakeCalendarHost,
            fail_target_key: String,
            write_ops: Vec<(String, String)>,
        }

        impl CalendarHost for FailSecondWriteHost {
            fn profile_dir(&self) -> Option<&Path> {
                self.inner.profile_dir()
            }
            fn list_accounts(&self) -> Result<Vec<AccountRow>, String> {
                self.inner.list_accounts()
            }
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                self.inner.read_secret(account)
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.write_ops
                    .push(("write".to_owned(), account.to_owned()));
                if account == self.fail_target_key {
                    return Err("simulated keychain failure".to_owned());
                }
                self.inner.write_secret(account, secret_json)
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                self.write_ops
                    .push(("delete".to_owned(), account.to_owned()));
                self.inner.delete_secret(account)
            }
            fn open_external_url(&mut self, url: &str) -> Result<(), String> {
                self.inner.open_external_url(url)
            }
            fn calendar_endpoints(&self) -> CalendarEndpoints {
                self.inner.calendar_endpoints()
            }
            fn oauth_endpoints(&self) -> OAuthEndpoints {
                self.inner.oauth_endpoints()
            }
        }

        // Old m1:bundle had organize+vacation+calendar scopes; new OAuth returns only User.Read + Calendars.ReadWrite.
        // connect_calendar_pkce emits: (1) preserve m1:organize (previously None), (2) preserve m1:vacation
        // (previously Some(old_vac)), (3) overwrite m1:bundle (fails).
        // Rollback must restore m1:vacation to old_vac, delete m1:organize, and leave m1:bundle untouched.
        let prev_bundle = json!({
            "provider": "microsoft",
            "purpose": "bundle",
            "refreshToken": "old-bundle-rt",
            "accessToken": "old-bundle-at",
            "expiresAt": 1,
            "grantedScopes": "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite MailboxSettings.ReadWrite",
            "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
        })
        .to_string();
        let prev_vacation = json!({
            "provider": "microsoft",
            "purpose": "vacation",
            "refreshToken": "old-vac-rt",
            "accessToken": "old-vac-at",
            "expiresAt": 1,
            "grantedScopes": "offline_access User.Read MailboxSettings.ReadWrite",
            "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
        })
        .to_string();

        let mut secrets = HashMap::new();
        secrets.insert("m1:bundle".to_owned(), prev_bundle.clone());
        secrets.insert("m1:vacation".to_owned(), prev_vacation.clone());

        let mut host = FailSecondWriteHost {
            inner: FakeCalendarHost {
                dir: tempfile_dir::TempDir::new("cal-connect-rollback"),
                accounts: vec![outlook_account("m1", "bob@example.invalid")],
                secrets,
                opened_urls: Vec::new(),
                auto_callback_code: Some("auth-code-ms".to_owned()),
                cal_endpoints: CalendarEndpoints {
                    google_root: format!("{base}/google"),
                    graph_root: format!("{base}/graph"),
                    graph_next_origin: Some(base.clone()),
                },
                oauth_endpoints: OAuthEndpoints {
                    google_authorize: format!("{base}/oauth/auth"),
                    google_token: format!("{base}/oauth/token"),
                    google_userinfo: format!("{base}/oauth/userinfo"),
                    microsoft_authorize: format!("{base}/oauth/auth"),
                    microsoft_token: format!("{base}/oauth/token"),
                    microsoft_profile: format!("{base}/oauth/userinfo"),
                },
            },
            fail_target_key: "m1:bundle".to_owned(),
            write_ops: Vec::new(),
        };

        let res = dispatch_with_host(
            &mut host,
            "calendar:connect",
            &json!({ "accountId": "m1", "forceReauthorize": true }),
        )
        .unwrap();
        assert_eq!(res["value"]["success"], false, "{res}");
        assert_eq!(res["value"]["error"]["code"], "keychain", "{res}");
        assert_eq!(
            host.inner.secrets.get("m1:bundle").map(String::as_str),
            Some(prev_bundle.as_str())
        );
        assert_eq!(
            host.inner.secrets.get("m1:vacation").map(String::as_str),
            Some(prev_vacation.as_str())
        );
        assert_eq!(
            host.inner.secrets.get("m1:organize"),
            None,
            "newly written key whose prior value was None must be deleted on rollback"
        );
        let org_write_idx = host
            .write_ops
            .iter()
            .position(|op| op == &("write".to_owned(), "m1:organize".to_owned()))
            .expect("m1:organize should be written before failing on m1:bundle");
        let vac_write_idx = host
            .write_ops
            .iter()
            .position(|op| op == &("write".to_owned(), "m1:vacation".to_owned()))
            .expect("m1:vacation should be written before failing on m1:bundle");
        let bundle_write_idx = host
            .write_ops
            .iter()
            .position(|op| op == &("write".to_owned(), "m1:bundle".to_owned()))
            .expect("m1:bundle write should be attempted");
        let vac_restore_idx = host
            .write_ops
            .iter()
            .rposition(|op| op == &("write".to_owned(), "m1:vacation".to_owned()))
            .expect("m1:vacation should be restored during reverse rollback");
        let org_delete_idx = host
            .write_ops
            .iter()
            .rposition(|op| op == &("delete".to_owned(), "m1:organize".to_owned()))
            .expect("m1:organize should be deleted during reverse rollback");
        assert!(org_write_idx < vac_write_idx && vac_write_idx < bundle_write_idx);
        assert!(bundle_write_idx < vac_restore_idx && vac_restore_idx < org_delete_idx);
    }

    #[test]
    fn oauth_token_refresh_handles_i64_max_expires_in_without_overflow() {
        let (base, _hits) = spawn_mock_http(move |method, path, _head, _body| {
            if method == "POST" && path == "/oauth/token" {
                return (
                    200,
                    vec![],
                    json!({
                        "access_token": "tok-max-exp",
                        "refresh_token": "rt-max-exp",
                        "expires_in": i64::MAX,
                        "scope": BUNDLE_SCOPES_MICROSOFT,
                    })
                    .to_string(),
                );
            }
            (404, vec![], "{}".to_owned())
        });
        let http = shared_http_client().unwrap().clone();
        let endpoints = OAuthEndpoints {
            google_authorize: format!("{base}/oauth/auth"),
            google_token: format!("{base}/oauth/token"),
            google_userinfo: format!("{base}/oauth/userinfo"),
            microsoft_authorize: format!("{base}/oauth/auth"),
            microsoft_token: format!("{base}/oauth/token"),
            microsoft_profile: format!("{base}/oauth/userinfo"),
        };
        let prev = crate::oauth::GrantRecord {
            provider: "microsoft".to_owned(),
            purpose: "bundle".to_owned(),
            refresh_token: "old-rt".to_owned(),
            access_token: "old-at".to_owned(),
            expires_at: 1,
            granted_scopes: BUNDLE_SCOPES_MICROSOFT.to_owned(),
            requested_scopes: BUNDLE_SCOPES_MICROSOFT.to_owned(),
            google_client_id: None,
        };
        let refreshed = crate::oauth::exchange_refresh_token(
            &http,
            &endpoints,
            Provider::Microsoft,
            &prev,
            None,
        )
        .unwrap();
        assert_eq!(refreshed.access_token, "tok-max-exp");
        assert!(refreshed.expires_at > 1_700_000_000_000);
    }

    #[test]
    fn handle_connect_aborts_with_conflict_when_account_or_secret_changes_during_pkce() {
        clear_rate_limits_for_tests();
        let (base, _hits) = spawn_mock_http(move |method, path, _head, _body| {
            if method == "POST" && path == "/oauth/token" {
                return (
                    200,
                    vec![],
                    json!({
                        "access_token": "new-ms-at",
                        "refresh_token": "new-ms-rt",
                        "expires_in": 3600,
                        "scope": BUNDLE_SCOPES_MICROSOFT,
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/oauth/userinfo" {
                return (
                    200,
                    vec![],
                    json!({ "userPrincipalName": "bob@example.invalid" }).to_string(),
                );
            }
            (404, vec![], "{}".to_owned())
        });

        enum MidPkceMutation {
            DeleteAccount,
            ChangeAccountEmail,
            ReauthSecret(String),
        }

        struct MutatingOnOpenHost {
            inner: FakeCalendarHost,
            mutation: Option<MidPkceMutation>,
        }

        impl CalendarHost for MutatingOnOpenHost {
            fn profile_dir(&self) -> Option<&Path> {
                self.inner.profile_dir()
            }
            fn list_accounts(&self) -> Result<Vec<AccountRow>, String> {
                self.inner.list_accounts()
            }
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                self.inner.read_secret(account)
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.inner.write_secret(account, secret_json)
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                self.inner.delete_secret(account)
            }
            fn open_external_url(&mut self, url: &str) -> Result<(), String> {
                if let Some(mutation) = self.mutation.take() {
                    match mutation {
                        MidPkceMutation::DeleteAccount => {
                            self.inner.accounts.clear();
                        }
                        MidPkceMutation::ChangeAccountEmail => {
                            self.inner.accounts[0].email = "switched@example.invalid".to_owned();
                        }
                        MidPkceMutation::ReauthSecret(concurrent_secret) => {
                            self.inner
                                .secrets
                                .insert("m1:bundle".to_owned(), concurrent_secret);
                        }
                    }
                }
                self.inner.open_external_url(url)
            }
            fn calendar_endpoints(&self) -> CalendarEndpoints {
                self.inner.calendar_endpoints()
            }
            fn oauth_endpoints(&self) -> OAuthEndpoints {
                self.inner.oauth_endpoints()
            }
        }

        let make_host = |tag: &str, mutation: MidPkceMutation| MutatingOnOpenHost {
            inner: FakeCalendarHost {
                dir: tempfile_dir::TempDir::new(tag),
                accounts: vec![outlook_account("m1", "bob@example.invalid")],
                secrets: HashMap::new(),
                opened_urls: Vec::new(),
                auto_callback_code: Some("auth-code-ms".to_owned()),
                cal_endpoints: CalendarEndpoints {
                    google_root: format!("{base}/google"),
                    graph_root: format!("{base}/graph"),
                    graph_next_origin: Some(base.clone()),
                },
                oauth_endpoints: OAuthEndpoints {
                    google_authorize: format!("{base}/oauth/auth"),
                    google_token: format!("{base}/oauth/token"),
                    google_userinfo: format!("{base}/oauth/userinfo"),
                    microsoft_authorize: format!("{base}/oauth/auth"),
                    microsoft_token: format!("{base}/oauth/token"),
                    microsoft_profile: format!("{base}/oauth/userinfo"),
                },
            },
            mutation: Some(mutation),
        };

        // Case 1: Account deleted while PKCE is waiting -> conflict and zero orphan writes.
        let mut deleted_host = make_host("cal-pkce-del", MidPkceMutation::DeleteAccount);
        let res_del = dispatch_with_host(
            &mut deleted_host,
            "calendar:connect",
            &json!({ "accountId": "m1" }),
        )
        .unwrap();
        assert_eq!(res_del["value"]["success"], false, "{res_del}");
        assert_eq!(res_del["value"]["error"]["code"], "conflict", "{res_del}");
        assert!(
            deleted_host.inner.secrets.is_empty(),
            "deleted account must not receive orphan credentials: {:?}",
            deleted_host.inner.secrets
        );

        // Case 2: Account switched/edited while PKCE is waiting -> conflict and zero writes.
        clear_rate_limits_for_tests();
        let mut switched_host = make_host("cal-pkce-switch", MidPkceMutation::ChangeAccountEmail);
        let res_switch = dispatch_with_host(
            &mut switched_host,
            "calendar:connect",
            &json!({ "accountId": "m1" }),
        )
        .unwrap();
        assert_eq!(res_switch["value"]["success"], false, "{res_switch}");
        assert_eq!(
            res_switch["value"]["error"]["code"], "conflict",
            "{res_switch}"
        );
        assert!(
            switched_host.inner.secrets.is_empty(),
            "switched account must not receive stale PKCE credentials: {:?}",
            switched_host.inner.secrets
        );

        // Case 3: Concurrent re-authorization updates secret mid-PKCE -> conflict and preserve newer secret.
        clear_rate_limits_for_tests();
        let concurrent_grant = json!({
            "provider": "microsoft",
            "purpose": "bundle",
            "refreshToken": "concurrent-fresh-rt",
            "accessToken": "concurrent-fresh-at",
            "expiresAt": 9999999999999_i64,
            "grantedScopes": BUNDLE_SCOPES_MICROSOFT,
            "requestedScopes": BUNDLE_SCOPES_MICROSOFT,
        })
        .to_string();
        let mut reauth_host = make_host(
            "cal-pkce-reauth",
            MidPkceMutation::ReauthSecret(concurrent_grant.clone()),
        );
        let res_reauth = dispatch_with_host(
            &mut reauth_host,
            "calendar:connect",
            &json!({ "accountId": "m1" }),
        )
        .unwrap();
        assert_eq!(res_reauth["value"]["success"], false, "{res_reauth}");
        assert_eq!(
            res_reauth["value"]["error"]["code"], "conflict",
            "{res_reauth}"
        );
        assert_eq!(
            reauth_host
                .inner
                .secrets
                .get("m1:bundle")
                .map(String::as_str),
            Some(concurrent_grant.as_str()),
            "concurrently saved secret must not be overwritten by stale PKCE completion"
        );
    }

    #[test]
    fn p1_w3_b_spoke_adapter_uses_shared_runtime_and_enforces_http_profile_isolation() {
        use morrow_ipc_dispatcher::runtime_seam::{HttpClientHandle, HttpProfile, RuntimeHandle};
        use std::sync::Arc;

        struct RuntimeSpokeHost {
            runtime: RuntimeHandle,
            http_profile: HttpProfile,
            http_client: Arc<reqwest::Client>,
        }

        impl SpokeHost for RuntimeSpokeHost {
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
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
            fn runtime_handle(&self) -> Option<RuntimeHandle> {
                Some(self.runtime.clone())
            }
            fn http_client_handle(&self, _profile: HttpProfile) -> Option<HttpClientHandle> {
                Some(HttpClientHandle::new(
                    self.http_profile,
                    Arc::clone(&self.http_client),
                ))
            }
        }

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let rt_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let handle = rt.handle().clone();
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
            tx.send((handle, stop_tx)).unwrap();
            let _ = rt.block_on(stop_rx);
        });
        let (handle, stop_tx) = rx.recv().unwrap();
        let expected_id = handle.id();
        let client = Arc::new(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        );

        let mut std_host = RuntimeSpokeHost {
            runtime: RuntimeHandle::new(Arc::new(handle.clone())),
            http_profile: HttpProfile::StandardNoRedirect,
            http_client: Arc::clone(&client),
        };
        let adapter = SpokeCalendarAdapter(&mut std_host);
        let injected_rt = adapter.runtime_handle().expect("runtime handle");
        assert_eq!(injected_rt.id(), expected_id);
        assert!(adapter.http_client().is_some());

        let observed_id = crate::oauth::with_runtime_handle(Some(injected_rt), || {
            crate::oauth::block_on(async { tokio::runtime::Handle::current().id() }).unwrap()
        });
        assert_eq!(observed_id, expected_id);

        // UpdaterBoundedRedirect must never be accepted by calendar-dates.
        let mut updater_host = RuntimeSpokeHost {
            runtime: RuntimeHandle::new(Arc::new(handle)),
            http_profile: HttpProfile::UpdaterBoundedRedirect,
            http_client: client,
        };
        let bad_adapter = SpokeCalendarAdapter(&mut updater_host);
        assert!(bad_adapter.http_client().is_none());

        let _ = stop_tx.send(());
        let _ = rt_thread.join();
    }
}
