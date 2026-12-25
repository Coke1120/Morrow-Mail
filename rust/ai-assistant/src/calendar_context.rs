use crate::{
    consent_client::{resolve_ai_http_client, run_ai_future_on_host},
    store::{clean_collapsed, clip_str, iso_from_ms, now_ms, read_regular_text_bounded},
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

const DAY_MS: u64 = 86_400_000;
const LOOKBACK_MS: u64 = DAY_MS;
const LOOKAHEAD_MS: u64 = 14 * DAY_MS;
const MAX_CALENDAR_EVENTS: usize = 40;
const MAX_CALENDAR_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_GOOGLE_OAUTH_FILE_BYTES: u64 = 64 * 1024;
const CALENDAR_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_REFRESH_SKEW_MS: i64 = 60_000;

const GOOGLE_CALENDAR_EVENTS_URL: &str =
    "https://www.googleapis.com/calendar/v3/calendars/primary/events";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const MICROSOFT_CALENDAR_VIEW_URL: &str =
    "https://graph.microsoft.com/v1.0/me/calendars/primary/calendarView";
const MICROSOFT_TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const MICROSOFT_CLIENT_ID: &str =
    include_str!("../../../shared/microsoft-client-id.txt").trim_ascii();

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
    access_token: String,
    refresh_token: String,
    expires_at: i64,
    granted_scopes: String,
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
    if access_token.is_empty() && refresh_token.is_empty() {
        return None;
    }
    Some(ParsedGrant {
        access_token,
        refresh_token,
        expires_at,
        granted_scopes,
    })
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
        || (auth_kind == "oauth2" && (email.ends_with("@gmail.com") || email.ends_with("@googlemail.com")))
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

fn has_calendar_scope(provider: CalendarProvider, scopes: &str) -> bool {
    scopes.split_whitespace().any(|tok| {
        let low = tok.trim().to_ascii_lowercase();
        match provider {
            CalendarProvider::Google => {
                low == "https://www.googleapis.com/auth/calendar.events"
                    || low == "https://www.googleapis.com/auth/calendar.events.readonly"
                    || low == "https://www.googleapis.com/auth/calendar.readonly"
                    || low == "https://www.googleapis.com/auth/calendar"
            }
            CalendarProvider::Microsoft => {
                low == "calendars.readwrite"
                    || low == "calendars.read"
                    || low.ends_with("/calendars.readwrite")
                    || low.ends_with("/calendars.read")
            }
        }
    })
}

fn find_calendar_grant(
    host: &dyn SpokeHost,
    account_id: &str,
    provider: CalendarProvider,
) -> Option<ParsedGrant> {
    let candidates: [&str; 3] = match provider {
        CalendarProvider::Google => ["calendar", "bundle", ""],
        CalendarProvider::Microsoft => ["bundle", "calendar", ""],
    };
    for suffix in candidates {
        let key = if suffix.is_empty() {
            account_id.to_owned()
        } else {
            format!("{account_id}:{suffix}")
        };
        let Ok(raw) = host.read_secret(&key) else {
            continue;
        };
        if let Some(grant) = parse_grant(raw.as_deref()) {
            if has_calendar_scope(provider, &grant.granted_scopes) {
                return Some(grant);
            }
        }
    }
    None
}

fn load_google_oauth_client(profile_dir: &Path) -> Option<(String, String)> {
    let raw = std::env::var("MORROW_GOOGLE_OAUTH_JSON")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("GOOGLE_DESKTOP_OAUTH_JSON")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            read_regular_text_bounded(&profile_dir.join("google-oauth.json"), MAX_GOOGLE_OAUTH_FILE_BYTES)
                .ok()
                .flatten()
        })?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let node = parsed
        .get("installed")
        .or_else(|| parsed.get("web"))
        .unwrap_or(&parsed);
    let client_id = node.get("client_id").and_then(Value::as_str)?.trim();
    let client_secret = node
        .get("client_secret")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if client_id.is_empty() {
        return None;
    }
    Some((client_id.to_owned(), client_secret.to_owned()))
}

async fn read_bounded_response(mut resp: reqwest::Response) -> Result<Vec<u8>, ()> {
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
    refresh_token: &str,
    google_client: Option<&(String, String)>,
) -> Option<String> {
    if refresh_token.is_empty() {
        return None;
    }
    let (url, form): (&str, Vec<(&str, String)>) = match provider {
        CalendarProvider::Google => {
            let (cid, csecret) = google_client?;
            let mut params = vec![
                ("grant_type", "refresh_token".to_owned()),
                ("refresh_token", refresh_token.to_owned()),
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
            (
                &endpoints.microsoft_token,
                vec![
                    ("grant_type", "refresh_token".to_owned()),
                    ("refresh_token", refresh_token.to_owned()),
                    ("client_id", MICROSOFT_CLIENT_ID.to_owned()),
                ],
            )
        }
    };
    let resp = client
        .post(url)
        .timeout(CALENDAR_REQUEST_TIMEOUT)
        .form(&form)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = read_bounded_response(resp).await.ok()?;
    let json: Value = serde_json::from_slice(&bytes).ok()?;
    json.get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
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
) -> Result<Vec<Value>, ()> {
    let token = if !grant.access_token.is_empty()
        && (grant.expires_at == 0 || grant.expires_at > now_epoch_ms + TOKEN_REFRESH_SKEW_MS)
    {
        grant.access_token
    } else {
        refresh_access_token(
            &client,
            &endpoints,
            provider,
            &grant.refresh_token,
            google_client.as_ref(),
        )
        .await
        .ok_or(())?
    };

    let req = match provider {
        CalendarProvider::Google => client
            .get(&endpoints.google_events)
            .timeout(CALENDAR_REQUEST_TIMEOUT)
            .bearer_auth(&token)
            .query(&[
                ("timeMin", time_min.as_str()),
                ("timeMax", time_max.as_str()),
                ("singleEvents", "true"),
                ("orderBy", "startTime"),
                ("maxResults", "40"),
            ]),
        CalendarProvider::Microsoft => client
            .get(&endpoints.microsoft_view)
            .timeout(CALENDAR_REQUEST_TIMEOUT)
            .bearer_auth(&token)
            .header("Prefer", "outlook.timezone=\"UTC\"")
            .query(&[
                ("startDateTime", time_min.as_str()),
                ("endDateTime", time_max.as_str()),
                ("$top", "40"),
                ("$select", "id,subject,start,end,isAllDay,location,showAs"),
            ]),
    };

    let resp = req.send().await.map_err(|_| ())?;
    if !resp.status().is_success() {
        return Err(());
    }
    let bytes = read_bounded_response(resp).await?;
    let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| ())?;

    let items = match provider {
        CalendarProvider::Google => parsed.get("items").and_then(Value::as_array),
        CalendarProvider::Microsoft => parsed.get("value").and_then(Value::as_array),
    }
    .ok_or(())?;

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
    Ok(events)
}

/// Fetch bounded upcoming calendar events for calendar-enabled skills.
/// Returns `(calendar_note, events)` and fails closed (never leaking tokens or raw HTTP errors).
pub fn fetch_skill_calendar_context(
    host: &dyn SpokeHost,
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

    let mut targets: Vec<(String, CalendarProvider, ParsedGrant)> = Vec::new();
    for acc in &accounts {
        let Some(id) = acc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(provider) = provider_of_account(acc) else {
            continue;
        };
        if let Some(grant) = find_calendar_grant(host, id, provider) {
            targets.push((id.to_owned(), provider, grant));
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
    let google_client = load_google_oauth_client(profile_dir);

    let mut all_events = Vec::new();
    let mut succeeded = 0usize;

    for (account_id, provider, grant) in targets {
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
        if let Ok(Ok(mut evs)) = run_ai_future_on_host(Some(host), fut) {
            succeeded += 1;
            all_events.append(&mut evs);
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
