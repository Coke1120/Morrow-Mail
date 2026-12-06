use std::{collections::HashSet, time::Duration};

use reqwest::Client;
use serde_json::{json, Map, Value};
use url::Url;

use crate::{
    dates::{format_iso_ms, parse_ecmascript_date},
    oauth::{block_on, read_bounded_response, ApiError, BoundedBodyError, Provider, TokenSession},
};

pub const GOOGLE_CALENDAR_ROOT: &str = "https://www.googleapis.com/calendar/v3";
pub const GRAPH_CALENDAR_ROOT: &str = "https://graph.microsoft.com/v1.0/me";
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
        .timeout(Duration::from_secs(30))
        .build()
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
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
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

fn zoned_date_time(value: &str, time_zone: &str, all_day: bool) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return String::new();
    }
    if all_day {
        return raw.chars().take(10).collect();
    }
    if raw.ends_with(['z', 'Z']) || has_numeric_offset(raw) {
        return raw.to_owned();
    }
    if time_zone.eq_ignore_ascii_case("UTC") {
        let stem = raw.trim_end_matches('0');
        let trimmed = if stem.len() < raw.len() {
            stem.strip_suffix('.').unwrap_or(raw)
        } else {
            raw
        };
        return format!("{trimmed}Z");
    }
    raw.to_owned()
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
    let start = start_obj
        .get("dateTime")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            start_obj
                .get("date")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let end = item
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
    map.insert(
        "start".to_owned(),
        json!(if all_day {
            start.chars().take(10).collect::<String>()
        } else {
            start.to_owned()
        }),
    );
    map.insert(
        "end".to_owned(),
        json!(if end.is_empty() {
            String::new()
        } else if all_day {
            end.chars().take(10).collect::<String>()
        } else {
            end.to_owned()
        }),
    );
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

    let mut map = Map::new();
    map.insert("id".to_owned(), json!(id));
    map.insert(
        "calendarId".to_owned(),
        json!(safe_id(Some(&Value::String(calendar_id.to_owned())))),
    );
    normalize_event_title(item.get("subject"), &mut map);
    map.insert(
        "start".to_owned(),
        json!(zoned_date_time(raw_start, start_zone, all_day)),
    );
    map.insert(
        "end".to_owned(),
        json!(if raw_end.is_empty() {
            String::new()
        } else {
            zoned_date_time(raw_end, end_zone, all_day)
        }),
    );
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

fn google_event_body(draft: &Map<String, Value>) -> Value {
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
            body.insert(
                "start".to_owned(),
                json!({ "date": start_s.chars().take(10).collect::<String>() }),
            );
            body.insert(
                "end".to_owned(),
                json!({ "date": end.chars().take(10).collect::<String>() }),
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
        let (status, retry_hdr, ok_text, err_bytes) = block_on(async {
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
            "id,subject,start,end,isAllDay,location,bodyPreview,showAs",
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
        let json = api_json(http, &next, "GET", token, &[], None)?;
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

fn is_valid_ymd(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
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
        let start: String = obj
            .and_then(|m| m.get("start"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(10)
            .collect();
        let end: String = obj
            .and_then(|m| m.get("end"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(10)
            .collect();
        if !is_valid_ymd(&start) || !is_valid_ymd(&end) || end <= start {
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
            let mut payload = google_event_body(body);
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
            let json = api_json(http, url, method, token, headers, Some(&payload))?;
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
            let mut expected_raw = google_event_body(&body);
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
}
