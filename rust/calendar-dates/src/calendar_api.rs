use std::{collections::HashSet, sync::OnceLock, time::Duration};

use chrono::NaiveDate;
use jiff::tz::TimeZone;
use reqwest::Client;
use serde_json::{json, Map, Value};
use url::Url;

use crate::{
    dates::{format_iso_ms, parse_ecmascript_date, parse_ecmascript_date_in_tz},
    oauth::{block_on, read_bounded_response, ApiError, BoundedBodyError, Provider, TokenSession},
};

pub const GOOGLE_CALENDAR_ROOT: &str = "https://www.googleapis.com/calendar/v3";
pub const GRAPH_CALENDAR_ROOT: &str = "https://graph.microsoft.com/v1.0/me";
const GRAPH_UTC_TIMEZONE_HEADER: (&str, &str) = ("Prefer", "outlook.timezone=\"UTC\"");
pub const MAX_PAGES: usize = 5;
pub const MAX_EVENTS: usize = 500;
pub const MAX_AVAILABILITY_CALENDARS: usize = 500;
pub const RATE_LIMIT_PAUSE_MS: u64 = 30_000;
pub const RATE_LIMIT_CAP_MS: u64 = 15 * 60 * 1000;
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct CalendarEndpoints {
    pub google_root: String,
    pub graph_root: String,
    pub graph_next_origin: Option<String>,
}

impl Default for CalendarEndpoints {
    fn default() -> Self {
        Self {
            google_root: GOOGLE_CALENDAR_ROOT.to_owned(),
            graph_root: GRAPH_CALENDAR_ROOT.to_owned(),
            graph_next_origin: None,
        }
    }
}

pub fn build_http_client() -> Result<Client, ApiError> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| ApiError::new("provider", "Could not initialize HTTP client."))
}

pub fn shared_http_client() -> Result<&'static Client, ApiError> {
    static CLIENT: OnceLock<Result<Client, ()>> = OnceLock::new();
    CLIENT
        .get_or_init(|| build_http_client().map_err(|_| ()))
        .as_ref()
        .map_err(|_| ApiError::new("provider", "Could not initialize HTTP client."))
}

pub fn safe_id(value: Option<&Value>) -> String {
    let raw = match value {
        Some(Value::String(s)) => s.trim(),
        Some(Value::Number(n)) => {
            let s = n.to_string();
            return if s.len() <= 512 { s } else { String::new() };
        }
        _ => return String::new(),
    };
    if raw.is_empty() || raw.chars().count() > 512 || raw.chars().any(is_disallowed_ctrl) {
        return String::new();
    }
    raw.to_owned()
}

pub fn clean_name(value: Option<&Value>) -> String {
    let raw = match value {
        Some(Value::String(s)) => s.trim(),
        _ => return String::new(),
    };
    if raw.is_empty() || raw.chars().count() > 200 || raw.chars().any(is_disallowed_ctrl) {
        return String::new();
    }
    raw.to_owned()
}

fn is_disallowed_ctrl(c: char) -> bool {
    let code = c as u32;
    code <= 0x1f || code == 0x7f
}

fn strip_description_ctrl(s: &str) -> String {
    s.replace("\r\n", "\n")
        .chars()
        .filter(|&c| {
            let u = c as u32;
            !((u <= 0x08) || u == 0x0b || u == 0x0c || (0x0e..=0x1f).contains(&u) || u == 0x7f)
        })
        .collect()
}

pub fn page_token(value: Option<&Value>) -> String {
    let Some(token) = value.and_then(Value::as_str) else {
        return String::new();
    };
    if token.is_empty()
        || token.len() > 512
        || !token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=' | b'+' | b'/' | b'.' | b'~')
        })
    {
        return String::new();
    }
    token.to_owned()
}

pub fn safe_next(link: Option<&str>, allowed_origin: Option<&str>) -> String {
    let Some(link) = link.filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let Ok(url) = Url::parse(link) else {
        return String::new();
    };
    if !url.username().is_empty() || url.password().is_some() {
        return String::new();
    }
    if let Some(origin) = allowed_origin {
        if url.origin().ascii_serialization() == origin {
            return url.to_string();
        }
        return String::new();
    }
    if url.scheme() == "https" && url.host_str() == Some("graph.microsoft.com") {
        return url.to_string();
    }
    String::new()
}

pub fn valid_availability_request(params: &Value) -> bool {
    let exact_id = |val: Option<&Value>| {
        val.and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && safe_id(val) == s)
    };
    if !exact_id(params.get("accountId")) {
        return false;
    }
    let Some(ids) = params.get("calendarIds").and_then(Value::as_array) else {
        return false;
    };
    if ids.is_empty() || ids.len() > MAX_AVAILABILITY_CALENDARS {
        return false;
    }
    let mut seen = HashSet::with_capacity(ids.len());
    for item in ids {
        if !exact_id(Some(item)) {
            return false;
        }
        let s = item.as_str().unwrap_or_default();
        if !seen.insert(s) {
            return false;
        }
    }
    true
}

pub fn calendar_path(
    endpoints: &CalendarEndpoints,
    provider: Provider,
    calendar_id: &str,
    suffix: &str,
) -> String {
    let id = safe_id(Some(&Value::String(calendar_id.to_owned())));
    if id.is_empty() {
        return String::new();
    }
    let encoded: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
    match provider {
        Provider::Google => format!("{}/calendars/{encoded}{suffix}", endpoints.google_root),
        Provider::Microsoft => format!("{}/calendars/{encoded}{suffix}", endpoints.graph_root),
        Provider::Imap => String::new(),
    }
}

pub fn plain_description(raw: &str, limit: usize) -> String {
    let with_links = replace_anchor_tags(raw);
    let with_breaks = replace_break_and_p_tags(&with_links);
    let without_tags = strip_html_tags(&with_breaks);
    let decoded = without_tags
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    let cleaned = strip_description_ctrl(&decoded);
    let collapsed_ws = collapse_horizontal_spaces(&cleaned);
    let collapsed_nl = collapse_blank_lines(&collapsed_ws);
    let trimmed = collapsed_nl.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if limit > 0 && trimmed.chars().count() > limit {
        trimmed.chars().take(limit).collect()
    } else {
        trimmed.to_owned()
    }
}

fn replace_anchor_tags(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while let Some(rel_start) = lower[pos..].find("<a") {
        let start = pos + rel_start;
        let after_a = start + 2;
        let next_char = input.as_bytes().get(after_a).copied();
        if !matches!(next_char, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>')) {
            out.push_str(&input[pos..after_a]);
            pos = after_a;
            continue;
        }
        let Some(rel_tag_end) = input[after_a..].find('>') else {
            break;
        };
        let tag_end = after_a + rel_tag_end;
        let attrs = &input[after_a..tag_end];
        let Some(rel_close) = lower[tag_end + 1..].find("</a>") else {
            break;
        };
        let close_start = tag_end + 1 + rel_close;
        let label = &input[tag_end + 1..close_start];
        out.push_str(&input[pos..start]);
        let href = extract_href_attr(attrs);
        let href_lower = href.to_ascii_lowercase();
        if href_lower.starts_with("http://")
            || href_lower.starts_with("https://")
            || href_lower.starts_with("mailto:")
        {
            out.push_str(label);
            out.push_str(" (");
            out.push_str(&href);
            out.push(')');
        } else {
            out.push_str(label);
        }
        pos = close_start + 4;
    }
    out.push_str(&input[pos..]);
    out
}

fn extract_href_attr(attrs: &str) -> String {
    let lower = attrs.to_ascii_lowercase();
    let mut i = 0;
    while let Some(rel) = lower[i..].find("href") {
        let idx = i + rel;
        let prev_ok = idx == 0 || attrs.as_bytes()[idx - 1].is_ascii_whitespace();
        let after = idx + 4;
        if !prev_ok {
            i = after;
            continue;
        }
        let rest = attrs[after..].trim_start();
        let Some(val_part) = rest.strip_prefix('=') else {
            i = after;
            continue;
        };
        let val_trimmed = val_part.trim_start();
        if let Some(after_q) = val_trimmed.strip_prefix('"') {
            if let Some(end_q) = after_q.find('"') {
                return after_q[..end_q].to_owned();
            }
        } else if let Some(after_q) = val_trimmed.strip_prefix('\'') {
            if let Some(end_q) = after_q.find('\'') {
                return after_q[..end_q].to_owned();
            }
        } else {
            let end = val_trimmed
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .unwrap_or(val_trimmed.len());
            return val_trimmed[..end].to_owned();
        }
        break;
    }
    String::new()
}

fn replace_break_and_p_tags(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find('<') {
        let start = pos + rel;
        out.push_str(&input[pos..start]);
        let Some(rel_end) = input[start..].find('>') else {
            out.push_str(&input[start..]);
            return out;
        };
        let tag_end = start + rel_end;
        let tag = lower[start..=tag_end].trim();
        let is_br = tag == "<br>"
            || tag == "<br/>"
            || (tag.starts_with("<br")
                && tag
                    .as_bytes()
                    .get(3)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/'));
        let is_close_p = tag == "</p>";
        if is_br || is_close_p {
            out.push('\n');
        } else {
            out.push_str(&input[start..=tag_end]);
        }
        pos = tag_end + 1;
    }
    out.push_str(&input[pos..]);
    out
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while let Some(rel) = input[pos..].find('<') {
        let start = pos + rel;
        out.push_str(&input[pos..start]);
        if let Some(rel_end) = input[start..].find('>') {
            out.push(' ');
            pos = start + rel_end + 1;
        } else {
            out.push_str(&input[start..]);
            return out;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn collapse_horizontal_spaces(input: &str) -> String {
    let lines: Vec<String> = input
        .split('\n')
        .map(|line| {
            let trimmed_end = line.trim_end_matches([' ', '\t']);
            let mut out = String::with_capacity(trimmed_end.len());
            let mut in_space = false;
            for ch in trimmed_end.chars() {
                if ch == ' ' || ch == '\t' {
                    if !in_space {
                        out.push(' ');
                        in_space = true;
                    }
                } else {
                    in_space = false;
                    out.push(ch);
                }
            }
            out
        })
        .collect();
    lines.join("\n")
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut nl_run = 0usize;
    for ch in input.chars() {
        if ch == '\n' {
            nl_run += 1;
            if nl_run <= 2 {
                out.push('\n');
            }
        } else {
            nl_run = 0;
            out.push(ch);
        }
    }
    out
}

fn is_utc_time_zone(time_zone: &str) -> bool {
    let tz = time_zone.trim();
    tz.eq_ignore_ascii_case("UTC") || tz.eq_ignore_ascii_case("Etc/UTC")
}

fn zoned_date_time(value: &str, time_zone: &str, all_day: bool) -> Option<String> {
    let raw = value.trim();
    if raw.is_empty() {
        return None;
    }
    if all_day {
        return parse_all_day_ymd(raw);
    }
    if raw.ends_with(['z', 'Z']) || has_numeric_offset(raw) {
        return parse_ecmascript_date_in_tz(raw, &TimeZone::UTC).map(|_| raw.to_owned());
    }
    if is_utc_time_zone(time_zone) {
        let stem = raw.trim_end_matches('0');
        let trimmed = if stem.len() < raw.len() {
            stem.strip_suffix('.').unwrap_or(raw)
        } else {
            raw
        };
        let utc_iso = format!("{trimmed}Z");
        return parse_ecmascript_date_in_tz(&utc_iso, &TimeZone::UTC).map(|_| utc_iso);
    }
    None
}

fn has_numeric_offset(value: &str) -> bool {
    match value.as_bytes() {
        [.., b'+' | b'-', a, b, c, d] | [.., b'+' | b'-', a, b, b':', c, d] => {
            [a, b, c, d].into_iter().all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

fn normalize_event_title(value: Option<&Value>, out: &mut Map<String, Value>) {
    let title = value.and_then(Value::as_str).unwrap_or("");
    let char_count = title.chars().count();
    let preview: String = title.chars().take(200).collect();
    out.insert("title".to_owned(), json!(preview));
    if char_count > 200 {
        out.insert("titleTruncated".to_owned(), json!(true));
    }
}

pub fn normalize_google_calendar(item: &Value) -> Option<Value> {
    let id = safe_id(item.get("id"));
    if id.is_empty() {
        return None;
    }
    let summary = clean_name(item.get("summary"));
    let name = if summary.is_empty() {
        id.clone()
    } else {
        summary
    };
    Some(json!({
        "id": id,
        "name": name,
        "primary": item["primary"] == true,
    }))
}

pub fn normalize_graph_calendar(item: &Value) -> Option<Value> {
    let id = safe_id(item.get("id"));
    if id.is_empty() {
        return None;
    }
    let name = clean_name(item.get("name"));
    Some(json!({
        "id": id,
        "name": if name.is_empty() { id.clone() } else { name },
        "primary": item["isDefaultCalendar"] == true,
    }))
}

pub fn normalize_google_event(item: &Value, calendar_id: &str) -> Option<Value> {
    let id = safe_id(item.get("id"));
    if id.is_empty() || item["status"] == "cancelled" {
        return None;
    }
    let start_obj = item.get("start")?;
    let raw_start = start_obj
        .get("dateTime")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            start_obj
                .get("date")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let raw_end = item
        .get("end")
        .and_then(|e| {
            e.get("dateTime")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    e.get("date")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
        })
        .unwrap_or("");
    let all_day = start_obj
        .get("date")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && start_obj
            .get("dateTime")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
    let start_zone = start_obj
        .get("timeZone")
        .and_then(Value::as_str)
        .unwrap_or("");
    let end_zone = item
        .get("end")
        .and_then(|e| e.get("timeZone").and_then(Value::as_str))
        .unwrap_or("");
    let start = zoned_date_time(raw_start, start_zone, all_day)?;
    let end = if raw_end.trim().is_empty() {
        String::new()
    } else {
        zoned_date_time(raw_end, end_zone, all_day)?
    };

    let full_desc = plain_description(
        item.get("description")
            .and_then(Value::as_str)
            .unwrap_or(""),
        0,
    );
    let desc_chars = full_desc.chars().count();
    let desc_preview: String = full_desc.chars().take(8000).collect();

    let mut map = Map::new();
    map.insert("id".to_owned(), json!(id));
    map.insert(
        "calendarId".to_owned(),
        json!(safe_id(Some(&Value::String(calendar_id.to_owned())))),
    );
    normalize_event_title(item.get("summary"), &mut map);
    map.insert("start".to_owned(), json!(start));
    map.insert("end".to_owned(), json!(end));
    map.insert("allDay".to_owned(), json!(all_day));
    if item["transparency"] == "transparent" {
        map.insert("blocksAvailability".to_owned(), json!(false));
    }
    map.insert(
        "location".to_owned(),
        json!(clean_name(item.get("location"))),
    );
    map.insert("description".to_owned(), json!(desc_preview));
    if desc_chars > 8000 {
        map.insert("descriptionTruncated".to_owned(), json!(true));
    }
    Some(Value::Object(map))
}

pub fn normalize_graph_event(item: &Value, calendar_id: &str) -> Option<Value> {
    let id = safe_id(item.get("id"));
    if id.is_empty() {
        return None;
    }
    let start_obj = item.get("start")?;
    let raw_start = start_obj
        .get("dateTime")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let raw_end = item
        .get("end")
        .and_then(|e| e.get("dateTime").and_then(Value::as_str))
        .unwrap_or("");
    let all_day = item["isAllDay"] == true;
    let start_zone = start_obj
        .get("timeZone")
        .and_then(Value::as_str)
        .unwrap_or("");
    let end_zone = item
        .get("end")
        .and_then(|e| e.get("timeZone").and_then(Value::as_str))
        .unwrap_or("");

    let body_obj = item.get("body");
    let body_is_text = body_obj
        .and_then(|b| b.get("contentType").and_then(Value::as_str))
        .is_some_and(|ct| ct.eq_ignore_ascii_case("text"));
    let full_desc = if body_is_text {
        body_obj
            .and_then(|b| b.get("content").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned()
    } else {
        let html = body_obj
            .and_then(|b| b.get("content").and_then(Value::as_str))
            .or_else(|| item.get("bodyPreview").and_then(Value::as_str))
            .unwrap_or("");
        plain_description(html, 0)
    };
    let desc_chars = full_desc.chars().count();
    let desc_preview: String = full_desc.chars().take(8000).collect();

    let start = zoned_date_time(raw_start, start_zone, all_day)?;
    let end = if raw_end.trim().is_empty() {
        String::new()
    } else {
        zoned_date_time(raw_end, end_zone, all_day)?
    };

    let mut map = Map::new();
    map.insert("id".to_owned(), json!(id));
    map.insert(
        "calendarId".to_owned(),
        json!(safe_id(Some(&Value::String(calendar_id.to_owned())))),
    );
    normalize_event_title(item.get("subject"), &mut map);
    map.insert("start".to_owned(), json!(start));
    map.insert("end".to_owned(), json!(end));
    map.insert("allDay".to_owned(), json!(all_day));
    if item["showAs"] == "free" {
        map.insert("blocksAvailability".to_owned(), json!(false));
    }
    let loc = item
        .get("location")
        .and_then(|l| l.get("displayName"))
        .map(|v| clean_name(Some(v)))
        .unwrap_or_default();
    map.insert("location".to_owned(), json!(loc));
    map.insert("description".to_owned(), json!(desc_preview));
    if desc_chars > 8000 {
        map.insert("descriptionTruncated".to_owned(), json!(true));
    }
    Some(Value::Object(map))
}

fn google_event_body(draft: &Map<String, Value>, is_patch: bool) -> Value {
    let all_day = draft
        .get("allDay")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut body = Map::new();
    if let Some(title) = draft.get("title") {
        body.insert("summary".to_owned(), title.clone());
    }
    if let Some(start) = draft.get("start") {
        let end = draft.get("end").and_then(Value::as_str).unwrap_or("");
        let start_s = start.as_str().unwrap_or("");
        if all_day {
            let start_date: String = start_s.chars().take(10).collect();
            let end_date: String = end.chars().take(10).collect();
            if is_patch {
                body.insert(
                    "start".to_owned(),
                    json!({ "date": start_date, "dateTime": Value::Null, "timeZone": Value::Null }),
                );
                body.insert(
                    "end".to_owned(),
                    json!({ "date": end_date, "dateTime": Value::Null, "timeZone": Value::Null }),
                );
            } else {
                body.insert("start".to_owned(), json!({ "date": start_date }));
                body.insert("end".to_owned(), json!({ "date": end_date }));
            }
        } else if is_patch {
            body.insert(
                "start".to_owned(),
                json!({ "date": Value::Null, "dateTime": start_s, "timeZone": "UTC" }),
            );
            body.insert(
                "end".to_owned(),
                json!({ "date": Value::Null, "dateTime": end, "timeZone": "UTC" }),
            );
        } else {
            body.insert(
                "start".to_owned(),
                json!({ "dateTime": start_s, "timeZone": "UTC" }),
            );
            body.insert(
                "end".to_owned(),
                json!({ "dateTime": end, "timeZone": "UTC" }),
            );
        }
    }
    if let Some(loc) = draft.get("location") {
        body.insert("location".to_owned(), json!(clean_name(Some(loc))));
    }
    if let Some(desc) = draft.get("description") {
        let escaped = desc
            .as_str()
            .unwrap_or("")
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        body.insert("description".to_owned(), json!(escaped));
    }
    Value::Object(body)
}

fn graph_event_body(draft: &Map<String, Value>) -> Value {
    let all_day = draft
        .get("allDay")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut body = Map::new();
    if draft.contains_key("allDay") {
        body.insert("isAllDay".to_owned(), json!(all_day));
    }
    if let Some(title) = draft.get("title") {
        body.insert("subject".to_owned(), title.clone());
    }
    if let Some(start) = draft.get("start") {
        let start_s = start.as_str().unwrap_or("");
        let end_s = draft.get("end").and_then(Value::as_str).unwrap_or("");
        if all_day {
            body.insert(
                "start".to_owned(),
                json!({
                    "dateTime": format!("{}T00:00:00", start_s.chars().take(10).collect::<String>()),
                    "timeZone": "UTC",
                }),
            );
            body.insert(
                "end".to_owned(),
                json!({
                    "dateTime": format!("{}T00:00:00", end_s.chars().take(10).collect::<String>()),
                    "timeZone": "UTC",
                }),
            );
        } else {
            body.insert(
                "start".to_owned(),
                json!({ "dateTime": start_s, "timeZone": "UTC" }),
            );
            body.insert(
                "end".to_owned(),
                json!({ "dateTime": end_s, "timeZone": "UTC" }),
            );
        }
    }
    if let Some(loc) = draft.get("location") {
        body.insert(
            "location".to_owned(),
            json!({ "displayName": clean_name(Some(loc)) }),
        );
    }
    if let Some(desc) = draft.get("description") {
        body.insert(
            "body".to_owned(),
            json!({
                "contentType": "Text",
                "content": desc.as_str().unwrap_or(""),
            }),
        );
    }
    Value::Object(body)
}

fn provider_failure(status: u16) -> &'static str {
    match status {
        400 => "The provider rejected the request format (HTTP 400). Check for an app update.",
        401 => "Authorization expired. Grant access again.",
        403 => "The provider refused this request. Review provider access or organization policy.",
        429 => "The provider is rate limiting requests. Try again shortly.",
        _ => "The provider rejected the request.",
    }
}

fn parse_retry_after_ms(raw: Option<&str>) -> Option<u64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(secs) = text.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            let ms = (secs * 1000.0) as u64;
            return Some(ms.min(RATE_LIMIT_CAP_MS));
        }
    }
    None
}

pub fn api_json(
    http: &Client,
    url: &str,
    method: &str,
    token: &mut dyn TokenSession,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Result<Value, ApiError> {
    if url.is_empty() {
        return Err(ApiError::new(
            "invalid",
            "The provider request was refused.",
        ));
    }
    let mut credential = token.authorize(method, false, None)?;
    for attempt in 0..=1 {
        token.check_current()?;
        let req_method = match method {
            "GET" => reqwest::Method::GET,
            "POST" => reqwest::Method::POST,
            "PATCH" => reqwest::Method::PATCH,
            "DELETE" => reqwest::Method::DELETE,
            _ => {
                return Err(ApiError::new(
                    "invalid",
                    "The provider request was refused.",
                ))
            }
        };
        let encoded_body = body
            .map(|payload| {
                serde_json::to_string(payload)
                    .map_err(|_| ApiError::new("invalid", "Invalid calendar payload."))
            })
            .transpose()?;
        let mut req = http
            .request(req_method, url)
            .header("accept", "application/json")
            .bearer_auth(&credential);
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(encoded) = encoded_body {
            req = req.header("content-type", "application/json").body(encoded);
        }
        let (status, retry_hdr, ok_text, err_bytes) = block_on(async move {
            let resp = req.send().await.map_err(|_| {
                ApiError::new(
                    "provider",
                    "The provider request could not be confirmed. Check your connection.",
                )
            })?;
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                let bytes = read_bounded_response(resp, MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|err| match err {
                        BoundedBodyError::TooLarge => ApiError::new(
                            "provider",
                            "The provider returned an oversized response.",
                        ),
                        BoundedBodyError::Transport => ApiError::new(
                            "provider",
                            "The provider response could not be confirmed. Check your connection.",
                        ),
                    })?;
                let text = String::from_utf8(bytes)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                Ok::<_, ApiError>((status, None, Some(text), Vec::new()))
            } else {
                let retry_hdr = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let err_bytes = read_bounded_response(resp, MAX_ERROR_BODY_BYTES)
                    .await
                    .unwrap_or_default();
                Ok((status, retry_hdr, None, err_bytes))
            }
        })??;
        token.check_current()?;
        if let Some(text) = ok_text {
            if text.len() > MAX_RESPONSE_BYTES {
                return Err(ApiError::new(
                    "provider",
                    "The provider returned an oversized response.",
                ));
            }
            if text.is_empty() {
                return Ok(json!({}));
            }
            return Ok(serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({})));
        }

        let err_json: Value = if err_bytes.len() <= MAX_ERROR_BODY_BYTES {
            serde_json::from_slice(&err_bytes).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        token.check_current()?;

        if method == "GET" && status == 401 && attempt == 0 {
            credential = token.authorize(method, true, Some(&credential))?;
            continue;
        }

        let is_google_cal = url.contains("/calendar/v3/");
        let reasons: Vec<&str> = if is_google_cal {
            err_json["error"]["errors"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.get("reason").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let quota = status == 429
            || (status == 403
                && is_google_cal
                && !reasons.is_empty()
                && reasons.iter().all(|r| {
                    matches!(
                        *r,
                        "rateLimitExceeded"
                            | "userRateLimitExceeded"
                            | "quotaExceeded"
                            | "dailyLimitExceeded"
                    )
                }));
        let permission = status == 403
            && reasons.len() == 1
            && reasons.first().copied() == Some("insufficientPermissions");

        let code = if quota {
            "rate_limit"
        } else if status == 401 || permission {
            "scope_missing"
        } else {
            "provider"
        };
        let message = if quota {
            provider_failure(429)
        } else if permission {
            "Calendar permission is missing. Review Calendar access."
        } else {
            provider_failure(status)
        };
        let mut err = ApiError::new(code, message)
            .with_status(status)
            .retryable(quota);
        if quota {
            let delay = parse_retry_after_ms(retry_hdr.as_deref()).unwrap_or(RATE_LIMIT_PAUSE_MS);
            err = err.with_retry_after_ms(delay);
            if method == "GET" {
                token.rate_limited(delay);
            }
        }
        return Err(err);
    }
    unreachable!()
}

fn incomplete_calendar_list(source: &str) -> ApiError {
    ApiError::new(
        "provider",
        format!(
            "{source} returned an incomplete calendar list. Saved calendar selections have not been changed; try again or use the provider."
        ),
    )
}

pub fn list_calendars(
    http: &Client,
    endpoints: &CalendarEndpoints,
    provider: Provider,
    token: &mut dyn TokenSession,
) -> Result<Vec<Value>, ApiError> {
    match provider {
        Provider::Google => list_google_calendars(http, endpoints, token),
        Provider::Microsoft => list_graph_calendars(http, endpoints, token),
        Provider::Imap => Ok(Vec::new()),
    }
}

fn list_google_calendars(
    http: &Client,
    endpoints: &CalendarEndpoints,
    token: &mut dyn TokenSession,
) -> Result<Vec<Value>, ApiError> {
    let mut url = Url::parse(&format!("{}/users/me/calendarList", endpoints.google_root))
        .map_err(|_| ApiError::new("provider", "Invalid Google Calendar URL."))?;
    url.query_pairs_mut().append_pair("maxResults", "100");
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for _ in 0..MAX_PAGES {
        let json = api_json(http, url.as_str(), "GET", token, &[], None)?;
        let Some(items) = json.get("items").and_then(Value::as_array) else {
            return Err(ApiError::new(
                "provider",
                "Google Calendar did not return a calendar list.",
            ));
        };
        for item in items {
            if let Some(cal) = normalize_google_calendar(item) {
                rows.push(cal);
            }
        }
        let raw_next = json.get("nextPageToken");
        if raw_next.is_none() || raw_next == Some(&Value::Null) || raw_next == Some(&json!("")) {
            return Ok(rows);
        }
        let next_tok = page_token(raw_next);
        if next_tok.is_empty() || !seen.insert(next_tok.clone()) {
            break;
        }
        url = Url::parse(&format!("{}/users/me/calendarList", endpoints.google_root))
            .map_err(|_| ApiError::new("provider", "Invalid Google Calendar URL."))?;
        url.query_pairs_mut()
            .append_pair("maxResults", "100")
            .append_pair("pageToken", &next_tok);
    }
    Err(incomplete_calendar_list("Google Calendar"))
}

fn list_graph_calendars(
    http: &Client,
    endpoints: &CalendarEndpoints,
    token: &mut dyn TokenSession,
) -> Result<Vec<Value>, ApiError> {
    let mut url = Url::parse(&format!("{}/calendars", endpoints.graph_root))
        .map_err(|_| ApiError::new("provider", "Invalid Outlook URL."))?;
    url.query_pairs_mut()
        .append_pair("$top", "100")
        .append_pair("$select", "id,name,isDefaultCalendar");
    let mut next = url.to_string();
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut pages = 0usize;
    while !next.is_empty() {
        pages += 1;
        if pages > MAX_PAGES || !seen.insert(next.clone()) {
            return Err(incomplete_calendar_list("Outlook"));
        }
        let json = api_json(http, &next, "GET", token, &[], None)?;
        let Some(items) = json.get("value").and_then(Value::as_array) else {
            return Err(ApiError::new(
                "provider",
                "Outlook did not return a calendar list.",
            ));
        };
        for item in items {
            if let Some(cal) = normalize_graph_calendar(item) {
                rows.push(cal);
            }
        }
        match json.get("@odata.nextLink") {
            None | Some(Value::Null) => return Ok(rows),
            Some(Value::String(s)) if s.is_empty() => return Ok(rows),
            Some(Value::String(s)) => {
                next = safe_next(Some(s), endpoints.graph_next_origin.as_deref());
                if next.is_empty() {
                    return Err(incomplete_calendar_list("Outlook"));
                }
            }
            Some(_) => return Err(incomplete_calendar_list("Outlook")),
        }
    }
    Ok(rows)
}

#[derive(Debug)]
struct CalendarEventPage {
    events: Vec<Value>,
    truncated: bool,
    availability_incomplete: bool,
}

fn list_google_events(
    http: &Client,
    endpoints: &CalendarEndpoints,
    token: &mut dyn TokenSession,
    calendar_id: &str,
    time_min: &str,
    time_max: &str,
) -> Result<CalendarEventPage, ApiError> {
    let base = calendar_path(endpoints, Provider::Google, calendar_id, "/events");
    let mut events = Vec::new();
    let mut availability_incomplete = false;
    let mut page_tok = String::new();
    let mut seen = HashSet::new();
    for _ in 0..MAX_PAGES {
        let mut url =
            Url::parse(&base).map_err(|_| ApiError::new("provider", "Invalid calendar URL."))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("timeMin", time_min)
                .append_pair("timeMax", time_max)
                .append_pair("singleEvents", "true")
                .append_pair("orderBy", "startTime")
                .append_pair("maxResults", "100");
            if !page_tok.is_empty() {
                q.append_pair("pageToken", &page_tok);
            }
        }
        let key = url.to_string();
        if !seen.insert(key.clone()) {
            break;
        }
        let json = api_json(http, &key, "GET", token, &[], None)?;
        let Some(items) = json.get("items").and_then(Value::as_array) else {
            return Err(ApiError::new(
                "provider",
                "Google Calendar did not return events.",
            ));
        };
        for item in items {
            if let Some(ev) = normalize_google_event(item, calendar_id) {
                events.push(ev);
            } else if !safe_id(item.get("id")).is_empty() && item["status"] != "cancelled" {
                availability_incomplete = true;
            }
            if events.len() >= MAX_EVENTS {
                return Ok(CalendarEventPage {
                    events,
                    truncated: true,
                    availability_incomplete,
                });
            }
        }
        match json.get("nextPageToken") {
            None | Some(Value::Null) => {
                return Ok(CalendarEventPage {
                    events,
                    truncated: false,
                    availability_incomplete,
                });
            }
            Some(Value::String(s)) if s.is_empty() => {
                return Ok(CalendarEventPage {
                    events,
                    truncated: false,
                    availability_incomplete,
                });
            }
            Some(raw) => {
                page_tok = page_token(Some(raw));
                if page_tok.is_empty() {
                    break;
                }
            }
        }
    }
    Ok(CalendarEventPage {
        events,
        truncated: true,
        availability_incomplete,
    })
}

fn list_graph_events(
    http: &Client,
    endpoints: &CalendarEndpoints,
    token: &mut dyn TokenSession,
    calendar_id: &str,
    time_min: &str,
    time_max: &str,
) -> Result<CalendarEventPage, ApiError> {
    let base = calendar_path(endpoints, Provider::Microsoft, calendar_id, "/calendarView");
    let mut url =
        Url::parse(&base).map_err(|_| ApiError::new("provider", "Invalid calendar URL."))?;
    url.query_pairs_mut()
        .append_pair("startDateTime", time_min)
        .append_pair("endDateTime", time_max)
        .append_pair("$top", "100")
        .append_pair(
            "$select",
            "id,subject,start,end,isAllDay,location,body,bodyPreview,showAs",
        );
    let mut next = url.to_string();
    let mut events = Vec::new();
    let mut availability_incomplete = false;
    let mut seen = HashSet::new();
    let mut pages = 0usize;
    while !next.is_empty() {
        pages += 1;
        if pages > MAX_PAGES || !seen.insert(next.clone()) {
            break;
        }
        let json = api_json(
            http,
            &next,
            "GET",
            token,
            &[GRAPH_UTC_TIMEZONE_HEADER],
            None,
        )?;
        let Some(items) = json.get("value").and_then(Value::as_array) else {
            return Err(ApiError::new("provider", "Outlook did not return events."));
        };
        for item in items {
            if let Some(ev) = normalize_graph_event(item, calendar_id) {
                events.push(ev);
            } else if !safe_id(item.get("id")).is_empty() {
                availability_incomplete = true;
            }
            if events.len() >= MAX_EVENTS {
                return Ok(CalendarEventPage {
                    events,
                    truncated: true,
                    availability_incomplete,
                });
            }
        }
        match json.get("@odata.nextLink") {
            None | Some(Value::Null) => {
                return Ok(CalendarEventPage {
                    events,
                    truncated: false,
                    availability_incomplete,
                });
            }
            Some(Value::String(s)) if s.is_empty() => {
                return Ok(CalendarEventPage {
                    events,
                    truncated: false,
                    availability_incomplete,
                });
            }
            Some(Value::String(s)) => {
                next = safe_next(Some(s), endpoints.graph_next_origin.as_deref());
                if next.is_empty() {
                    break;
                }
            }
            Some(_) => break,
        }
    }
    Ok(CalendarEventPage {
        events,
        truncated: true,
        availability_incomplete,
    })
}

pub fn selected_calendar_ids(calendars: &[Value], params: &Value) -> Vec<String> {
    let mut known = HashSet::new();
    for cal in calendars {
        if let Some(id) = cal
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            known.insert(id.to_owned());
        }
    }
    let mut picked = Vec::new();
    if let Some(arr) = params.get("calendarIds").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.as_str() {
                if known.contains(id) && !picked.iter().any(|p| p == id) {
                    picked.push(id.to_owned());
                }
            }
        }
    }
    if !picked.is_empty() {
        return picked;
    }
    if let Some(single) = params.get("calendarId").and_then(Value::as_str) {
        if known.contains(single) {
            return vec![single.to_owned()];
        }
    }
    if let Some(primary) = calendars
        .iter()
        .find(|c| c["primary"] == true && c["id"].as_str().is_some_and(|s| !s.is_empty()))
        .and_then(|c| c["id"].as_str())
    {
        return vec![primary.to_owned()];
    }
    if let Some(first) = calendars
        .iter()
        .find_map(|c| c["id"].as_str().filter(|s| !s.is_empty()))
    {
        return vec![first.to_owned()];
    }
    Vec::new()
}

pub struct ListedEvents {
    pub events: Vec<Value>,
    pub truncated: bool,
    pub calendar_ids: Vec<String>,
    pub incomplete_calendar_ids: Vec<String>,
}

pub fn list_events_for_ids(
    http: &Client,
    endpoints: &CalendarEndpoints,
    provider: Provider,
    token: &mut dyn TokenSession,
    calendar_ids: &[String],
    time_min: &str,
    time_max: &str,
) -> Result<ListedEvents, ApiError> {
    let mut events = Vec::new();
    let mut fetched = Vec::with_capacity(calendar_ids.len());
    let mut incomplete_calendar_ids = Vec::new();
    let mut truncated = false;

    for cal_id in calendar_ids {
        if calendar_path(endpoints, provider, cal_id, "").is_empty() {
            return Err(ApiError::new("invalid", "Choose a calendar."));
        }
        let page = match provider {
            Provider::Google => {
                list_google_events(http, endpoints, token, cal_id, time_min, time_max)?
            }
            Provider::Microsoft => {
                list_graph_events(http, endpoints, token, cal_id, time_min, time_max)?
            }
            Provider::Imap => CalendarEventPage {
                events: Vec::new(),
                truncated: false,
                availability_incomplete: false,
            },
        };
        fetched.push(cal_id.clone());
        events.extend(page.events);
        if page.truncated {
            truncated = true;
        }
        if page.truncated || page.availability_incomplete {
            incomplete_calendar_ids.push(cal_id.clone());
        }
    }

    Ok(ListedEvents {
        events,
        truncated,
        calendar_ids: fetched,
        incomplete_calendar_ids,
    })
}

fn parse_all_day_ymd(value: &str) -> Option<String> {
    let raw = value.trim();
    if raw.len() < 10 {
        return None;
    }
    let valid_prefix =
        raw.len() == 10 || matches!(raw.as_bytes().get(10), Some(b'T' | b't' | b' '));
    let ymd: String = raw.chars().take(10).collect();
    (valid_prefix && is_valid_ymd(&ymd)).then_some(ymd)
}

fn is_valid_ymd(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (
        s[..4].parse::<i32>(),
        s[5..7].parse::<u32>(),
        s[8..10].parse::<u32>(),
    ) else {
        return false;
    };
    NaiveDate::from_ymd_opt(year, month, day).is_some()
}

pub fn write_event_body(draft: &Value, updating: bool) -> Result<Map<String, Value>, ApiError> {
    let obj = draft.as_object();
    let has_title = obj.is_some_and(|m| m.contains_key("title"));
    let title = clean_name(obj.and_then(|m| m.get("title")));
    if (!updating || has_title) && title.is_empty() {
        return Err(ApiError::new(
            "invalid",
            "Add a title of at most 200 characters.",
        ));
    }
    let mut optional = Map::new();
    if has_title {
        optional.insert("title".to_owned(), json!(title));
    }
    if let Some(desc_val) = obj.and_then(|m| m.get("description")) {
        let cleaned = strip_description_ctrl(desc_val.as_str().unwrap_or(""))
            .trim()
            .to_owned();
        if cleaned.chars().count() > 8000 {
            return Err(ApiError::new(
                "invalid",
                "This description is too long for this editor. Leave it unchanged or edit it with the calendar provider.",
            ));
        }
        optional.insert("description".to_owned(), json!(cleaned));
    }
    if let Some(loc_val) = obj.and_then(|m| m.get("location")) {
        optional.insert("location".to_owned(), json!(clean_name(Some(loc_val))));
    }
    let has_time_fields = obj.is_some_and(|m| {
        m.contains_key("start") || m.contains_key("end") || m.contains_key("allDay")
    });
    if updating && !has_time_fields {
        return Ok(optional);
    }

    let all_day = obj.and_then(|m| m.get("allDay")) == Some(&Value::Bool(true));
    if all_day {
        let Some(start) = obj
            .and_then(|m| m.get("start"))
            .and_then(Value::as_str)
            .and_then(parse_all_day_ymd)
        else {
            return Err(ApiError::new(
                "invalid",
                "Pick a start date and a later end date.",
            ));
        };
        let Some(end) = obj
            .and_then(|m| m.get("end"))
            .and_then(Value::as_str)
            .and_then(parse_all_day_ymd)
        else {
            return Err(ApiError::new(
                "invalid",
                "Pick a start date and a later end date.",
            ));
        };
        if end <= start {
            return Err(ApiError::new(
                "invalid",
                "Pick a start date and a later end date.",
            ));
        }
        optional.insert("start".to_owned(), json!(start));
        optional.insert("end".to_owned(), json!(end));
        optional.insert("allDay".to_owned(), json!(true));
        return Ok(optional);
    }

    let start_str = obj
        .and_then(|m| m.get("start"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let end_str = obj
        .and_then(|m| m.get("end"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(start_ms) = parse_ecmascript_date(start_str) else {
        return Err(ApiError::new("invalid", "Pick a start and a later end."));
    };
    let Some(end_ms) = parse_ecmascript_date(end_str) else {
        return Err(ApiError::new("invalid", "Pick a start and a later end."));
    };
    if end_ms <= start_ms {
        return Err(ApiError::new("invalid", "Pick a start and a later end."));
    }
    let Some(start_iso) = format_iso_ms(start_ms) else {
        return Err(ApiError::new("invalid", "Pick a start and a later end."));
    };
    let Some(end_iso) = format_iso_ms(end_ms) else {
        return Err(ApiError::new("invalid", "Pick a start and a later end."));
    };
    optional.insert("start".to_owned(), json!(start_iso));
    optional.insert("end".to_owned(), json!(end_iso));
    optional.insert("allDay".to_owned(), json!(false));
    Ok(optional)
}

#[allow(clippy::too_many_arguments)]
fn send_event(
    http: &Client,
    provider: Provider,
    token: &mut dyn TokenSession,
    calendar_id: &str,
    url: &str,
    body: &Map<String, Value>,
    method: &str,
    headers: &[(&str, &str)],
) -> Result<Value, ApiError> {
    if url.is_empty() {
        return Err(ApiError::new("invalid", "Choose a calendar."));
    }
    match provider {
        Provider::Google => {
            let mut payload = google_event_body(body, method == "PATCH");
            if let Some(op_id) = body.get("operationId") {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("id".to_owned(), op_id.clone());
                }
            }
            let json = api_json(http, url, method, token, headers, Some(&payload))?;
            normalize_google_event(&json, calendar_id).ok_or_else(|| {
                ApiError::new(
                    "provider",
                    if method == "POST" {
                        "Google Calendar did not return the new event."
                    } else {
                        "Google Calendar did not return the event."
                    },
                )
            })
        }
        Provider::Microsoft => {
            let mut payload = graph_event_body(body);
            if let Some(op_id) = body.get("operationId") {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("transactionId".to_owned(), op_id.clone());
                }
            }
            let mut req_headers = headers.to_vec();
            if !req_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("prefer"))
            {
                req_headers.push(GRAPH_UTC_TIMEZONE_HEADER);
            }
            let json = api_json(http, url, method, token, &req_headers, Some(&payload))?;
            normalize_graph_event(&json, calendar_id).ok_or_else(|| {
                ApiError::new(
                    "provider",
                    if method == "POST" {
                        "Outlook did not return the new event."
                    } else {
                        "Outlook did not return the event."
                    },
                )
            })
        }
        Provider::Imap => Err(ApiError::new(
            "imap_only",
            "Calendar needs a Google or Microsoft account.",
        )),
    }
}

pub fn create_event(
    http: &Client,
    endpoints: &CalendarEndpoints,
    provider: Provider,
    token: &mut dyn TokenSession,
    calendar_id: &str,
    draft: &Value,
) -> Result<Value, ApiError> {
    let mut body = write_event_body(draft, false)?;
    if let Some(op_val) = draft.get("operationId") {
        let valid = op_val.as_str().is_some_and(|s| {
            s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if !valid {
            return Err(ApiError::new(
                "invalid",
                "Use a valid calendar creation operation id.",
            ));
        }
        body.insert("operationId".to_owned(), op_val.clone());
    }
    let url = if matches!(provider, Provider::Google | Provider::Microsoft) {
        calendar_path(endpoints, provider, calendar_id, "/events")
    } else {
        String::new()
    };
    match send_event(http, provider, token, calendar_id, &url, &body, "POST", &[]) {
        Ok(event) => Ok(event),
        Err(err) => {
            let op_id = body.get("operationId").and_then(Value::as_str);
            if provider != Provider::Google || err.status != 409 || op_id.is_none() {
                return Err(err);
            }
            let op_id = op_id.unwrap_or_default();
            let encoded: String = url::form_urlencoded::byte_serialize(op_id.as_bytes()).collect();
            let existing = api_json(http, &format!("{url}/{encoded}"), "GET", token, &[], None)?;
            let event = normalize_google_event(&existing, calendar_id);
            let mut expected_raw = google_event_body(&body, false);
            if let Some(obj) = expected_raw.as_object_mut() {
                obj.insert("id".to_owned(), json!(op_id));
            }
            let expected = normalize_google_event(&expected_raw, calendar_id);
            if let (Some(ev), Some(exp)) = (event, expected) {
                let fields_match = ev["id"] == op_id
                    && ["title", "allDay", "location", "description"]
                        .into_iter()
                        .all(|f| ev[f] == exp[f]);
                let times_match = ["start", "end"].into_iter().all(|f| {
                    if ev["allDay"] == true {
                        ev[f] == exp[f]
                    } else {
                        match (ev[f].as_str(), exp[f].as_str()) {
                            (Some(a), Some(b)) => {
                                parse_ecmascript_date(a).is_some()
                                    && parse_ecmascript_date(a) == parse_ecmascript_date(b)
                            }
                            _ => false,
                        }
                    }
                });
                if fields_match && times_match {
                    return Ok(ev);
                }
            }
            Err(ApiError::new(
                "conflict",
                "An event already exists for this creation attempt with different content. Check the provider before creating another event.",
            ))
        }
    }
}

pub fn update_event(
    http: &Client,
    endpoints: &CalendarEndpoints,
    provider: Provider,
    token: &mut dyn TokenSession,
    calendar_id: &str,
    event_id: &str,
    draft: &Value,
) -> Result<Value, ApiError> {
    let id = safe_id(Some(&Value::String(event_id.to_owned())));
    if id.is_empty() {
        return Err(ApiError::new("invalid", "Choose an event."));
    }
    let body = write_event_body(draft, true)?;
    let encoded_id: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
    let suffix = format!("/events/{encoded_id}");
    let url = if matches!(provider, Provider::Google | Provider::Microsoft) {
        calendar_path(endpoints, provider, calendar_id, &suffix)
    } else {
        String::new()
    };
    let provider_name = if provider == Provider::Google {
        "Google Calendar"
    } else {
        "Outlook"
    };

    let mut revision_etag: Option<String> = None;
    if matches!(provider, Provider::Google | Provider::Microsoft)
        && body.contains_key("description")
    {
        let current = api_json(http, &url, "GET", token, &[], None)?;
        let full: Option<String> = match provider {
            Provider::Google => match current.get("description") {
                None | Some(Value::Null) => Some(String::new()),
                Some(Value::String(s)) => Some(plain_description(s, 0)),
                Some(_) => None,
            },
            Provider::Microsoft => {
                let body_obj = current.get("body");
                match body_obj
                    .and_then(|b| b.get("content"))
                    .and_then(Value::as_str)
                {
                    Some(content) => {
                        let is_text = body_obj
                            .and_then(|b| b.get("contentType").and_then(Value::as_str))
                            .is_some_and(|ct| ct.eq_ignore_ascii_case("text"));
                        Some(if is_text {
                            content.to_owned()
                        } else {
                            plain_description(content, 0)
                        })
                    }
                    None => None,
                }
            }
            Provider::Imap => None,
        };
        let base_str = draft.get("descriptionBase").and_then(Value::as_str);
        let baseline_ok = safe_id(current.get("id")) == id
            && full.as_deref().is_some_and(|f| f.chars().count() <= 8000)
            && !(provider == Provider::Microsoft && current["isOnlineMeeting"] == true)
            && matches!((full.as_deref(), base_str), (Some(f), Some(b)) if f.trim() == b.trim());
        if !baseline_ok {
            return Err(ApiError::new(
                "conflict",
                format!(
                    "The full {provider_name} description cannot be safely replaced from this preview. Edit it with the calendar provider, or leave it unchanged to save other fields."
                ),
            ));
        }

        let revision = if provider == Provider::Google {
            current.get("etag").and_then(Value::as_str)
        } else {
            current.get("@odata.etag").and_then(Value::as_str)
        };
        let Some(rev) =
            revision.filter(|r| !r.is_empty() && r.len() <= 1024 && !r.contains(['\r', '\n']))
        else {
            return Err(ApiError::new(
                "conflict",
                format!(
                    "{provider_name} did not confirm the event revision. Refresh the calendar before changing its description."
                ),
            ));
        };
        revision_etag = Some(rev.to_owned());
    }

    let headers: Vec<(&str, &str)> = match revision_etag.as_deref() {
        Some(rev) => vec![("if-match", rev)],
        None => Vec::new(),
    };
    send_event(
        http,
        provider,
        token,
        calendar_id,
        &url,
        &body,
        "PATCH",
        &headers,
    )
    .map_err(|mut err| {
        if err.status == 412 {
            err.code = "conflict".to_owned();
            err.message = format!(
                "This event changed in {provider_name}. Refresh the calendar and review the description before saving again."
            );
        }
        err
    })
}

pub fn delete_event(
    http: &Client,
    endpoints: &CalendarEndpoints,
    provider: Provider,
    token: &mut dyn TokenSession,
    calendar_id: &str,
    event_id: &str,
) -> Result<Value, ApiError> {
    let id = safe_id(Some(&Value::String(event_id.to_owned())));
    if id.is_empty() {
        return Err(ApiError::new("invalid", "Choose an event."));
    }
    if !matches!(provider, Provider::Google | Provider::Microsoft) {
        return Err(ApiError::new(
            "imap_only",
            "Calendar needs a Google or Microsoft account.",
        ));
    }
    let encoded_id: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
    let url = calendar_path(
        endpoints,
        provider,
        calendar_id,
        &format!("/events/{encoded_id}"),
    );
    if url.is_empty() {
        return Err(ApiError::new("invalid", "Choose a calendar."));
    }
    api_json(http, &url, "DELETE", token, &[], None)?;
    Ok(json!({
        "id": id,
        "calendarId": safe_id(Some(&Value::String(calendar_id.to_owned()))),
        "deleted": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read as _, Write as _},
        net::{Ipv4Addr, TcpListener},
    };

    struct StaticToken;
    impl TokenSession for StaticToken {
        fn authorize(
            &mut self,
            _method: &str,
            _force_refresh: bool,
            _failed_token: Option<&str>,
        ) -> Result<String, ApiError> {
            Ok("tok".to_owned())
        }
        fn check_current(&self) -> Result<(), ApiError> {
            Ok(())
        }
        fn granted_scopes(&self) -> &str {
            ""
        }
        fn rate_limited(&self, _delay_ms: u64) {}
    }

    #[test]
    fn api_json_streams_and_rejects_oversized_2xx_response() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let oversz = MAX_RESPONSE_BYTES + 1024;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {oversz}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes());
            }
        });
        let http = build_http_client().unwrap();
        let mut tok = StaticToken;
        let err = api_json(
            &http,
            &format!("http://127.0.0.1:{port}/events"),
            "GET",
            &mut tok,
            &[],
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "provider");
        assert!(err.message.contains("oversized"));
        handle.join().unwrap();
    }

    #[derive(Debug, Clone)]
    struct RecordedHttpRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    fn spawn_test_http<F>(
        expected_requests: usize,
        handler: F,
    ) -> (String, std::thread::JoinHandle<Vec<RecordedHttpRequest>>)
    where
        F: Fn(&str, &str, &str, &str) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let base_for_thread = base.clone();
        let handle = std::thread::spawn(move || {
            let mut recorded = Vec::with_capacity(expected_requests);
            for _ in 0..expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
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
                let method = parts.next().unwrap_or("GET").to_owned();
                let path = parts.next().unwrap_or("/").to_owned();
                let mut headers = Vec::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                    }
                }
                recorded.push(RecordedHttpRequest {
                    method: method.clone(),
                    path: path.clone(),
                    headers,
                    body: body.clone(),
                });
                let (status, resp_body) = handler(&base_for_thread, &method, &path, &body);
                let reason = if status == 200 { "OK" } else { "Error" };
                let raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(raw.as_bytes());
            }
            recorded
        });
        (base, handle)
    }

    fn header_value<'a>(req: &'a RecordedHttpRequest, name: &str) -> Option<&'a str> {
        req.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn zoned_date_time_and_normalize_graph_event_require_utc_or_explicit_offset() {
        // Positive: Graph UTC responses normalize trailing fractional zeros and append Z.
        assert_eq!(
            zoned_date_time("2026-05-01T10:00:00.0000000", "UTC", false),
            Some("2026-05-01T10:00:00Z".to_owned())
        );
        assert_eq!(
            zoned_date_time("2026-05-01T10:00:00.2500000", "Etc/UTC", false),
            Some("2026-05-01T10:00:00.2500000Z".to_owned())
        );
        // Positive: Explicit Z or numeric offset stays intact and is unambiguous across timezones.
        assert_eq!(
            zoned_date_time("2026-05-01T10:00:00-07:00", "Pacific Standard Time", false),
            Some("2026-05-01T10:00:00-07:00".to_owned())
        );
        assert_eq!(
            zoned_date_time("2026-05-01T10:00:00Z", "Pacific Standard Time", false),
            Some("2026-05-01T10:00:00Z".to_owned())
        );

        let utc_event = normalize_graph_event(
            &json!({
                "id": "ev-utc",
                "subject": "UTC Sync",
                "isAllDay": false,
                "start": { "dateTime": "2026-05-01T17:00:00.0000000", "timeZone": "UTC" },
                "end": { "dateTime": "2026-05-01T18:00:00.0000000", "timeZone": "UTC" },
            }),
            "cal-1",
        )
        .expect("UTC Graph event must normalize");
        assert_eq!(utc_event["start"], "2026-05-01T17:00:00Z");
        assert_eq!(utc_event["end"], "2026-05-01T18:00:00Z");
        let ny = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let hkt = TimeZone::posix("HKT-8").unwrap();
        assert_eq!(
            parse_ecmascript_date_in_tz(utc_event["start"].as_str().unwrap(), &ny),
            parse_ecmascript_date_in_tz(utc_event["start"].as_str().unwrap(), &hkt)
        );

        // Positive: All-day Graph event preserves civil dates even with non-UTC display timezone.
        let all_day = normalize_graph_event(
            &json!({
                "id": "ev-allday",
                "subject": "Holiday",
                "isAllDay": true,
                "start": { "dateTime": "2026-05-01T00:00:00.0000000", "timeZone": "Pacific Standard Time" },
                "end": { "dateTime": "2026-05-02T00:00:00.0000000", "timeZone": "Pacific Standard Time" },
            }),
            "cal-1",
        )
        .expect("all-day Graph event must preserve civil dates");
        assert_eq!(all_day["start"], "2026-05-01");
        assert_eq!(all_day["end"], "2026-05-02");

        // Negative: Non-UTC or empty timeZone without an offset must be rejected rather than leaking naive local times.
        assert_eq!(
            zoned_date_time(
                "2026-05-01T10:00:00.0000000",
                "Pacific Standard Time",
                false
            ),
            None
        );
        assert_eq!(zoned_date_time("2026-05-01T10:00:00", "", false), None);
        assert_eq!(
            zoned_date_time("2026-05-01T10:00:00+99:99", "UTC", false),
            None
        );
        assert!(normalize_graph_event(
            &json!({
                "id": "ev-pst-naive",
                "subject": "PST",
                "isAllDay": false,
                "start": { "dateTime": "2026-05-01T10:00:00.0000000", "timeZone": "Pacific Standard Time" },
                "end": { "dateTime": "2026-05-01T11:00:00.0000000", "timeZone": "Pacific Standard Time" },
            }),
            "cal-1",
        )
        .is_none());
        assert!(normalize_graph_event(
            &json!({
                "id": "ev-end-naive",
                "subject": "Mixed",
                "isAllDay": false,
                "start": { "dateTime": "2026-05-01T10:00:00.0000000", "timeZone": "UTC" },
                "end": { "dateTime": "2026-05-01T11:00:00.0000000", "timeZone": "Pacific Standard Time" },
            }),
            "cal-1",
        )
        .is_none());
        assert!(normalize_graph_event(
            &json!({
                "id": "ev-bad-allday",
                "subject": "Bad date",
                "isAllDay": true,
                "start": { "dateTime": "2026-02-30T00:00:00.0000000", "timeZone": "UTC" },
                "end": { "dateTime": "2026-03-01T00:00:00.0000000", "timeZone": "UTC" },
            }),
            "cal-1",
        )
        .is_none());

        // Regression check: Google Calendar normalization remains unchanged.
        let google_ev = normalize_google_event(
            &json!({
                "id": "g-1",
                "summary": "Google Meet",
                "start": { "dateTime": "2026-05-01T10:00:00-07:00" },
                "end": { "dateTime": "2026-05-01T11:00:00-07:00" },
            }),
            "primary",
        )
        .expect("Google event must still normalize");
        assert_eq!(google_ev["start"], "2026-05-01T10:00:00-07:00");
        assert_eq!(google_ev["end"], "2026-05-01T11:00:00-07:00");
    }

    #[test]
    fn graph_list_and_write_requests_send_prefer_utc_and_flag_naive_non_utc_responses() {
        let (base, handle) = spawn_test_http(8, |base_url, method, path, body| {
            if method == "GET" && path.starts_with("/graph/calendars/primary/calendarView?") {
                return (
                    200,
                    json!({
                        "value": [{
                            "id": "ms-1",
                            "subject": "Page 1",
                            "isAllDay": false,
                            "start": { "dateTime": "2026-05-01T10:00:00.0000000", "timeZone": "UTC" },
                            "end": { "dateTime": "2026-05-01T11:00:00.0000000", "timeZone": "UTC" },
                        }],
                        "@odata.nextLink": format!("{base_url}/graph/page2"),
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/graph/page2" {
                return (
                    200,
                    json!({
                        "value": [
                            {
                                "id": "ms-2-valid",
                                "subject": "Page 2 OK",
                                "isAllDay": false,
                                "start": { "dateTime": "2026-05-02T10:00:00.0000000", "timeZone": "UTC" },
                                "end": { "dateTime": "2026-05-02T11:00:00.0000000", "timeZone": "UTC" },
                            },
                            {
                                "id": "ms-3-bad-tz",
                                "subject": "Page 2 Naive PST",
                                "isAllDay": false,
                                "start": { "dateTime": "2026-05-02T12:00:00.0000000", "timeZone": "Pacific Standard Time" },
                                "end": { "dateTime": "2026-05-02T13:00:00.0000000", "timeZone": "Pacific Standard Time" },
                            }
                        ]
                    })
                    .to_string(),
                );
            }
            if method == "POST" && path == "/graph/calendars/primary/events" {
                return (
                    200,
                    json!({
                        "id": "ms-created",
                        "subject": "Created",
                        "isAllDay": false,
                        "start": { "dateTime": "2026-05-03T10:00:00.0000000", "timeZone": "UTC" },
                        "end": { "dateTime": "2026-05-03T11:00:00.0000000", "timeZone": "UTC" },
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/graph/calendars/primary/events/ms-created" {
                return (
                    200,
                    json!({
                        "id": "ms-created",
                        "@odata.etag": "W/\"etag-ms-1\"",
                        "isOnlineMeeting": false,
                        "body": { "contentType": "Text", "content": "Old" },
                    })
                    .to_string(),
                );
            }
            if method == "PATCH" && path == "/graph/calendars/primary/events/ms-created" {
                return (
                    200,
                    json!({
                        "id": "ms-created",
                        "subject": "Updated",
                        "isAllDay": false,
                        "start": { "dateTime": "2026-05-03T12:00:00.0000000", "timeZone": "UTC" },
                        "end": { "dateTime": "2026-05-03T13:00:00.0000000", "timeZone": "UTC" },
                    })
                    .to_string(),
                );
            }
            if method == "POST" && path == "/graph/calendars/bad-tz/events" {
                return (
                    200,
                    json!({
                        "id": "ms-bad-created",
                        "subject": "Bad TZ",
                        "isAllDay": false,
                        "start": { "dateTime": "2026-05-03T12:00:00.0000000", "timeZone": "Pacific Standard Time" },
                        "end": { "dateTime": "2026-05-03T13:00:00.0000000", "timeZone": "Pacific Standard Time" },
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path.starts_with("/google/calendars/primary/events?") {
                return (
                    200,
                    json!({
                        "items": [{
                            "id": "g-ok",
                            "summary": "Google OK",
                            "start": { "dateTime": "2026-05-01T10:00:00Z" },
                            "end": { "dateTime": "2026-05-01T11:00:00Z" },
                        }]
                    })
                    .to_string(),
                );
            }
            if method == "POST" && path == "/google/calendars/primary/events" {
                let parsed: Value = serde_json::from_str(body).unwrap();
                return (
                    200,
                    json!({
                        "id": "g-created",
                        "summary": parsed["summary"],
                        "start": parsed["start"],
                        "end": parsed["end"],
                    })
                    .to_string(),
                );
            }
            (404, "{}".to_owned())
        });

        let http = build_http_client().unwrap();
        let endpoints = CalendarEndpoints {
            google_root: format!("{base}/google"),
            graph_root: format!("{base}/graph"),
            graph_next_origin: Some(base),
        };
        let mut tok = StaticToken;
        let cal_ids = vec!["primary".to_owned()];

        let listed = list_events_for_ids(
            &http,
            &endpoints,
            Provider::Microsoft,
            &mut tok,
            &cal_ids,
            "2026-05-01T00:00:00Z",
            "2026-05-31T23:59:59Z",
        )
        .unwrap();
        assert_eq!(listed.events.len(), 2);
        assert_eq!(listed.events[0]["start"], "2026-05-01T10:00:00Z");
        assert_eq!(listed.events[1]["start"], "2026-05-02T10:00:00Z");
        assert_eq!(listed.incomplete_calendar_ids, vec!["primary".to_owned()]);

        let created = create_event(
            &http,
            &endpoints,
            Provider::Microsoft,
            &mut tok,
            "primary",
            &json!({
                "title": "Created",
                "start": "2026-05-03T10:00:00Z",
                "end": "2026-05-03T11:00:00Z",
                "allDay": false,
            }),
        )
        .unwrap();
        assert_eq!(created["start"], "2026-05-03T10:00:00Z");

        let updated = update_event(
            &http,
            &endpoints,
            Provider::Microsoft,
            &mut tok,
            "primary",
            "ms-created",
            &json!({
                "title": "Updated",
                "description": "New",
                "descriptionBase": "Old",
                "start": "2026-05-03T12:00:00Z",
                "end": "2026-05-03T13:00:00Z",
                "allDay": false,
            }),
        )
        .unwrap();
        assert_eq!(updated["start"], "2026-05-03T12:00:00Z");

        let bad_create = create_event(
            &http,
            &endpoints,
            Provider::Microsoft,
            &mut tok,
            "bad-tz",
            &json!({
                "title": "Bad TZ",
                "start": "2026-05-03T12:00:00Z",
                "end": "2026-05-03T13:00:00Z",
                "allDay": false,
            }),
        )
        .unwrap_err();
        assert_eq!(bad_create.code, "provider");

        let google_listed = list_events_for_ids(
            &http,
            &endpoints,
            Provider::Google,
            &mut tok,
            &cal_ids,
            "2026-05-01T00:00:00Z",
            "2026-05-31T23:59:59Z",
        )
        .unwrap();
        assert_eq!(google_listed.events.len(), 1);
        assert!(google_listed.incomplete_calendar_ids.is_empty());

        let google_created = create_event(
            &http,
            &endpoints,
            Provider::Google,
            &mut tok,
            "primary",
            &json!({
                "title": "Google Created",
                "start": "2026-05-04T10:00:00Z",
                "end": "2026-05-04T11:00:00Z",
                "allDay": false,
            }),
        )
        .unwrap();
        assert_eq!(google_created["start"], "2026-05-04T10:00:00.000Z");

        let requests = handle.join().unwrap();
        assert_eq!(requests.len(), 8);
        for idx in [0usize, 1, 2, 4, 5] {
            let graph_req = &requests[idx];
            assert_eq!(
                header_value(graph_req, "prefer"),
                Some("outlook.timezone=\"UTC\""),
                "Graph request {} {} must send Prefer: outlook.timezone=\"UTC\"",
                graph_req.method,
                graph_req.path
            );
        }
        assert_eq!(
            header_value(&requests[4], "if-match"),
            Some("W/\"etag-ms-1\""),
            "PATCH update must preserve If-Match alongside Prefer"
        );
        for google_req in &requests[6..8] {
            assert_eq!(
                header_value(google_req, "prefer"),
                None,
                "Google Calendar request {} {} must not send Outlook Prefer header",
                google_req.method,
                google_req.path
            );
        }
    }

    #[test]
    fn write_event_body_validates_real_all_day_calendar_dates() {
        // Positive: leap-year Feb 29 (4-year and 400-year rules) and month-end dates pass.
        for (start, end) in [
            ("2024-02-29", "2024-03-01"),
            ("2000-02-29", "2000-03-01"),
            ("2026-04-30", "2026-05-01"),
            ("2026-03-31", "2026-04-01"),
        ] {
            let body = write_event_body(
                &json!({
                    "title": "All-day",
                    "allDay": true,
                    "start": start,
                    "end": end,
                }),
                false,
            )
            .unwrap_or_else(|e| panic!("expected {start}..{end} to succeed: {e:?}"));
            assert_eq!(body["start"], start);
            assert_eq!(body["end"], end);
            assert_eq!(body["allDay"], true);
        }

        // Negative: impossible calendar dates and non-leap Feb 29 fail for both start and end.
        for (start, end) in [
            ("2026-02-30", "2026-03-02"),
            ("2026-02-31", "2026-03-02"),
            ("2025-02-29", "2025-03-01"),
            ("1900-02-29", "1900-03-01"),
            ("2100-02-29", "2100-03-01"),
            ("2026-04-31", "2026-05-02"),
            ("2026-02-28", "2026-02-30"),
            ("2025-02-28", "2025-02-29"),
            ("2026-04-30", "2026-04-31"),
            ("2026-00-10", "2026-01-02"),
            ("2026-13-01", "2026-13-02"),
            ("2026-01-00", "2026-01-02"),
            ("2026-01-32", "2026-02-01"),
            ("2026-05-02", "2026-05-02"),
        ] {
            for updating in [false, true] {
                let err = write_event_body(
                    &json!({
                        "title": "Invalid all-day",
                        "allDay": true,
                        "start": start,
                        "end": end,
                    }),
                    updating,
                )
                .unwrap_err();
                assert_eq!(
                    err.code, "invalid",
                    "expected invalid error for {start}..{end} (updating={updating})"
                );
            }
        }
    }

    #[test]
    fn google_patch_clears_mutually_exclusive_date_fields_while_create_stays_clean() {
        let (base, handle) = spawn_test_http(5, |_base, method, path, body| {
            let parsed: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            match (method, path) {
                ("POST", "/gcal/calendars/primary/events") => {
                    if parsed["start"]
                        .get("date")
                        .and_then(Value::as_str)
                        .is_some()
                    {
                        (
                            200,
                            json!({
                                "id": "ev-create-allday",
                                "summary": "Created All Day",
                                "start": { "date": "2026-05-05" },
                                "end": { "date": "2026-05-06" },
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            200,
                            json!({
                                "id": "ev-create-timed",
                                "summary": "Created Timed",
                                "start": { "dateTime": "2026-05-05T10:00:00.000Z" },
                                "end": { "dateTime": "2026-05-05T11:00:00.000Z" },
                            })
                            .to_string(),
                        )
                    }
                }
                ("PATCH", "/gcal/calendars/primary/events/ev-to-allday") => (
                    200,
                    json!({
                        "id": "ev-to-allday",
                        "summary": "Now All Day",
                        "start": { "date": "2026-05-07" },
                        "end": { "date": "2026-05-08" },
                    })
                    .to_string(),
                ),
                ("PATCH", "/gcal/calendars/primary/events/ev-to-timed") => (
                    200,
                    json!({
                        "id": "ev-to-timed",
                        "summary": "Now Timed",
                        "start": { "dateTime": "2026-05-07T09:00:00.000Z" },
                        "end": { "dateTime": "2026-05-07T10:00:00.000Z" },
                    })
                    .to_string(),
                ),
                ("PATCH", "/gcal/calendars/primary/events/ev-title-only") => (
                    200,
                    json!({
                        "id": "ev-title-only",
                        "summary": "Renamed Only",
                        "start": { "date": "2026-05-07" },
                        "end": { "date": "2026-05-08" },
                    })
                    .to_string(),
                ),
                _ => (500, format!("unexpected {method} {path}")),
            }
        });

        let endpoints = CalendarEndpoints {
            google_root: format!("{base}/gcal"),
            graph_root: format!("{base}/graph"),
            graph_next_origin: Some(base.clone()),
        };
        let http = build_http_client().unwrap();
        let mut tok = StaticToken;

        // 1. POST create all-day: clean, no null fields.
        create_event(
            &http,
            &endpoints,
            Provider::Google,
            &mut tok,
            "primary",
            &json!({
                "title": "Created All Day",
                "allDay": true,
                "start": "2026-05-05",
                "end": "2026-05-06",
            }),
        )
        .unwrap();

        // 2. POST create timed: clean, no null fields.
        create_event(
            &http,
            &endpoints,
            Provider::Google,
            &mut tok,
            "primary",
            &json!({
                "title": "Created Timed",
                "allDay": false,
                "start": "2026-05-05T10:00:00Z",
                "end": "2026-05-05T11:00:00Z",
            }),
        )
        .unwrap();

        // 3. PATCH timed -> all-day: must explicitly null out dateTime and timeZone.
        update_event(
            &http,
            &endpoints,
            Provider::Google,
            &mut tok,
            "primary",
            "ev-to-allday",
            &json!({
                "title": "Now All Day",
                "allDay": true,
                "start": "2026-05-07",
                "end": "2026-05-08",
            }),
        )
        .unwrap();

        // 4. PATCH all-day -> timed: must explicitly null out date.
        update_event(
            &http,
            &endpoints,
            Provider::Google,
            &mut tok,
            "primary",
            "ev-to-timed",
            &json!({
                "title": "Now Timed",
                "allDay": false,
                "start": "2026-05-07T09:00:00Z",
                "end": "2026-05-07T10:00:00Z",
            }),
        )
        .unwrap();

        // 5. PATCH title-only: must not send start/end at all.
        update_event(
            &http,
            &endpoints,
            Provider::Google,
            &mut tok,
            "primary",
            "ev-title-only",
            &json!({
                "title": "Renamed Only",
            }),
        )
        .unwrap();

        let requests = handle.join().unwrap();
        assert_eq!(requests.len(), 5);

        let create_allday: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(create_allday["start"], json!({ "date": "2026-05-05" }));
        assert_eq!(create_allday["end"], json!({ "date": "2026-05-06" }));

        let create_timed: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(
            create_timed["start"],
            json!({ "dateTime": "2026-05-05T10:00:00.000Z", "timeZone": "UTC" })
        );
        assert_eq!(
            create_timed["end"],
            json!({ "dateTime": "2026-05-05T11:00:00.000Z", "timeZone": "UTC" })
        );

        let patch_to_allday: Value = serde_json::from_str(&requests[2].body).unwrap();
        assert_eq!(
            patch_to_allday["start"],
            json!({ "date": "2026-05-07", "dateTime": null, "timeZone": null })
        );
        assert_eq!(
            patch_to_allday["end"],
            json!({ "date": "2026-05-08", "dateTime": null, "timeZone": null })
        );

        let patch_to_timed: Value = serde_json::from_str(&requests[3].body).unwrap();
        assert_eq!(
            patch_to_timed["start"],
            json!({ "date": null, "dateTime": "2026-05-07T09:00:00.000Z", "timeZone": "UTC" })
        );
        assert_eq!(
            patch_to_timed["end"],
            json!({ "date": null, "dateTime": "2026-05-07T10:00:00.000Z", "timeZone": "UTC" })
        );

        let patch_title_only: Value = serde_json::from_str(&requests[4].body).unwrap();
        assert!(patch_title_only.get("start").is_none());
        assert!(patch_title_only.get("end").is_none());
    }

    #[test]
    fn page_token_accepts_google_opaque_base64_and_rejects_unsafe_chars() {
        let tok = "CiAKGjBpNDd2Nmp2Zml2cXRwYjBpOXA+abc/def.ghi~jkl==";
        assert_eq!(page_token(Some(&json!(tok))), tok);
        assert_eq!(
            page_token(Some(&json!("a_b-c=d+e/f.g~h"))),
            "a_b-c=d+e/f.g~h"
        );
        assert_eq!(page_token(Some(&json!(""))), "");
        assert_eq!(page_token(Some(&json!("bad token"))), "");
        assert_eq!(page_token(Some(&json!("bad&param=1"))), "");
        assert_eq!(page_token(Some(&json!("bad?query"))), "");
        assert_eq!(page_token(Some(&json!("a".repeat(512)))).len(), 512);
        assert_eq!(page_token(Some(&json!("a".repeat(513)))), "");
    }

    #[test]
    fn build_http_client_does_not_follow_redirects() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(false).unwrap();
            if let Ok((mut stream, _)) = listener.accept() {
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
            }
            // If client wrongly follows the redirect, accept the second request so it doesn't hang.
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_millis(200);
            while std::time::Instant::now() < deadline {
                if let Ok((mut stream, _)) = listener.accept() {
                    hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut buf = [0u8; 1024];
                    let _ = std::io::Read::read(&mut stream, &mut buf);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let client = shared_http_client().unwrap().clone();
        assert!(std::ptr::eq(
            shared_http_client().unwrap(),
            shared_http_client().unwrap()
        ));
        let url = format!("http://{addr}/start");
        let status =
            block_on(async move { client.get(url).send().await.unwrap().status().as_u16() })
                .unwrap();
        server.join().unwrap();
        assert_eq!(status, 302, "HTTP client must not follow 3xx redirects");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "redirect target must not be fetched"
        );
    }

    #[test]
    fn normalize_google_event_validates_zoned_date_time_and_flags_incomplete_availability() {
        // Invalid all-day date and floating non-UTC dateTime must be rejected.
        assert!(normalize_google_event(
            &json!({
                "id": "g-bad-allday",
                "summary": "Impossible Date",
                "start": { "date": "2026-02-30" },
                "end": { "date": "2026-03-01" },
            }),
            "primary",
        )
        .is_none());
        assert!(normalize_google_event(
            &json!({
                "id": "g-floating",
                "summary": "Floating Local",
                "start": { "dateTime": "2026-05-01T10:00:00", "timeZone": "America/Los_Angeles" },
                "end": { "dateTime": "2026-05-01T11:00:00", "timeZone": "America/Los_Angeles" },
            }),
            "primary",
        )
        .is_none());
        assert!(normalize_google_event(
            &json!({
                "id": "g-bad-end",
                "summary": "Bad End",
                "start": { "dateTime": "2026-05-01T10:00:00Z" },
                "end": { "dateTime": "2026-05-01T11:00:00" },
            }),
            "primary",
        )
        .is_none());

        // Valid UTC timeZone without suffix normalizes to Z.
        let utc_ev = normalize_google_event(
            &json!({
                "id": "g-utc-tz",
                "summary": "UTC Event",
                "start": { "dateTime": "2026-05-01T10:00:00", "timeZone": "UTC" },
                "end": { "dateTime": "2026-05-01T11:00:00", "timeZone": "Etc/UTC" },
            }),
            "primary",
        )
        .expect("UTC timeZone event must normalize");
        assert_eq!(utc_ev["start"], "2026-05-01T10:00:00Z");
        assert_eq!(utc_ev["end"], "2026-05-01T11:00:00Z");

        // End-to-end list_google_events must mark availability_incomplete when a floating event is skipped.
        let (base, handle) = spawn_test_http(1, |_base_url, _method, _path, _body| {
            (
                200,
                json!({
                    "items": [
                        {
                            "id": "g-ok",
                            "summary": "Valid",
                            "start": { "dateTime": "2026-05-01T10:00:00Z" },
                            "end": { "dateTime": "2026-05-01T11:00:00Z" },
                        },
                        {
                            "id": "g-floating-2",
                            "summary": "Floating",
                            "start": { "dateTime": "2026-05-01T12:00:00", "timeZone": "America/New_York" },
                            "end": { "dateTime": "2026-05-01T13:00:00", "timeZone": "America/New_York" },
                        }
                    ]
                })
                .to_string(),
            )
        });
        let http = build_http_client().unwrap();
        let endpoints = CalendarEndpoints {
            google_root: format!("{base}/google"),
            graph_root: format!("{base}/graph"),
            graph_next_origin: None,
        };
        let mut token = StaticToken;
        let page = list_google_events(
            &http,
            &endpoints,
            &mut token,
            "primary",
            "2026-05-01T00:00:00Z",
            "2026-05-02T00:00:00Z",
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0]["id"], "g-ok");
        assert!(
            page.availability_incomplete,
            "list_google_events must flag availability_incomplete when malformed/floating event is dropped"
        );
    }

    #[test]
    fn graph_list_selects_full_body_and_allows_long_description_update_without_conflict() {
        let long_desc = "Detailed Outlook agenda item. ".repeat(15); // 450 chars (> 255 bodyPreview limit)
        assert!(long_desc.len() > 255);
        let preview_255: String = long_desc.chars().take(255).collect();
        let long_desc_for_srv = long_desc.clone();
        let preview_for_srv = preview_255.clone();

        let (base, handle) = spawn_test_http(3, move |_base_url, method, path, body| {
            if method == "GET" && path.starts_with("/graph/calendars/primary/calendarView?") {
                assert!(
                    path.contains("body%2CbodyPreview") || path.contains("body,bodyPreview"),
                    "calendarView $select must request full body alongside bodyPreview, got: {path}"
                );
                return (
                    200,
                    json!({
                        "value": [{
                            "id": "ms-long-1",
                            "subject": "Quarterly Planning",
                            "isAllDay": false,
                            "start": { "dateTime": "2026-05-01T10:00:00.0000000", "timeZone": "UTC" },
                            "end": { "dateTime": "2026-05-01T11:00:00.0000000", "timeZone": "UTC" },
                            "body": { "contentType": "text", "content": long_desc_for_srv },
                            "bodyPreview": preview_for_srv,
                            "showAs": "busy"
                        }]
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/graph/calendars/primary/events/ms-long-1" {
                return (
                    200,
                    json!({
                        "id": "ms-long-1",
                        "@odata.etag": "W/\"etag-v1\"",
                        "isOnlineMeeting": false,
                        "body": { "contentType": "text", "content": long_desc_for_srv },
                        "bodyPreview": preview_for_srv
                    })
                    .to_string(),
                );
            }
            if method == "PATCH" && path == "/graph/calendars/primary/events/ms-long-1" {
                let parsed: Value = serde_json::from_str(body).unwrap();
                assert_eq!(parsed["body"]["content"], "Updated full agenda.");
                return (
                    200,
                    json!({
                        "id": "ms-long-1",
                        "subject": "Quarterly Planning",
                        "isAllDay": false,
                        "start": { "dateTime": "2026-05-01T10:00:00.0000000", "timeZone": "UTC" },
                        "end": { "dateTime": "2026-05-01T11:00:00.0000000", "timeZone": "UTC" },
                        "body": { "contentType": "text", "content": "Updated full agenda." }
                    })
                    .to_string(),
                );
            }
            (404, "{}".to_owned())
        });

        let http = build_http_client().unwrap();
        let endpoints = CalendarEndpoints {
            google_root: format!("{base}/google"),
            graph_root: format!("{base}/graph"),
            graph_next_origin: None,
        };
        let mut token = StaticToken;

        let page = list_graph_events(
            &http,
            &endpoints,
            &mut token,
            "primary",
            "2026-05-01T00:00:00Z",
            "2026-05-02T00:00:00Z",
        )
        .expect("list_graph_events must succeed");
        assert_eq!(page.events.len(), 1);
        let listed_desc = page.events[0]["description"].as_str().unwrap();
        assert_eq!(
            listed_desc, long_desc,
            "listed description must preserve full >255 char body, not 255-char bodyPreview"
        );

        let updated = update_event(
            &http,
            &endpoints,
            Provider::Microsoft,
            &mut token,
            "primary",
            "ms-long-1",
            &json!({
                "description": "Updated full agenda.",
                "descriptionBase": listed_desc,
            }),
        )
        .expect("update_event with full listed descriptionBase must not trigger conflict");
        assert_eq!(updated["description"], "Updated full agenda.");
        handle.join().unwrap();
    }
}
