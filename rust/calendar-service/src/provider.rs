use crate::{dates, js, Error};
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Map, Value};
use std::{borrow::Cow, sync::LazyLock};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Provider {
    Google,
    Graph,
    CalDav,
}

pub(crate) fn clean(value: &Value, max: usize) -> String {
    let text = js::string_or_empty(value);
    let text = js::trim(&text);
    if text.encode_utf16().count() > max
        || text.chars().any(|c| matches!(c, '\0'..='\x1f' | '\x7f'))
    {
        return String::new();
    }
    text.to_owned()
}

pub fn normalize_calendar(provider: Provider, item: &Value) -> Option<Value> {
    let (name, primary) = match provider {
        Provider::Google => ("summary", "primary"),
        Provider::Graph => ("name", "isDefaultCalendar"),
        Provider::CalDav => return None,
    };
    let id = clean(&item["id"], 512);
    if id.is_empty() {
        return None;
    }
    let name = clean(&item[name], 200);
    let name = if name.is_empty() { &id } else { &name };
    Some(json!({"id": id, "name": name, "primary": item[primary] == true}))
}

fn replace<'a>(
    text: &'a str,
    pattern: &LazyLock<Regex>,
    replacement: &'static str,
) -> Cow<'a, str> {
    pattern.replace_all(text, replacement)
}

macro_rules! pattern {
    ($name:ident, $pattern:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
    };
}
pattern!(
    LINK,
    r#"(?i-u:<a\b)[^>]*(?-u:\b)(?i:href)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))[^>]*>([\s\S]*?)(?i:</a>)"#
);
pattern!(BREAK, r"(?i)<br\s*/?>|</p>");
pattern!(TAG, r"<[^>]*>");
pattern!(NBSP, r"(?i)&nbsp;");
pattern!(AMP, r"(?i)&amp;");
pattern!(LT, r"(?i)&lt;");
pattern!(GT, r"(?i)&gt;");
pattern!(TRAIL, r"[ \t]+\n");
pattern!(SPACES, r"[ \t]{2,}");
pattern!(LINES, r"\n{3,}");
pattern!(OFFSET, r"[zZ]$|[+-][0-9]{2}:?[0-9]{2}$");
pattern!(ZERO_FRACTION, r"\.0+$");

fn description_controls(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .chars()
        .filter(|c| !matches!(c, '\0'..='\x08' | '\x0b'..='\x0c' | '\x0e'..='\x1f' | '\x7f'))
        .collect()
}

fn plain_description(value: &Value) -> String {
    let text = js::string_or_empty(value);
    let links = LINK.replace_all(&text, |cap: &Captures<'_>| {
        let target = (1..=3).find_map(|i| cap.get(i)).map_or("", |v| v.as_str());
        let lower = target.to_ascii_lowercase();
        if ["https://", "http://", "mailto:"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        {
            format!("{} ({target})", &cap[4])
        } else {
            cap[4].to_owned()
        }
    });
    let breaks = replace(&links, &BREAK, "\n");
    let tags = replace(&breaks, &TAG, " ");
    let nbsp = replace(&tags, &NBSP, " ");
    let amp = replace(&nbsp, &AMP, "&");
    let lt = replace(&amp, &LT, "<");
    let gt = replace(&lt, &GT, ">");
    let text = description_controls(&gt);
    let trailing = replace(&text, &TRAIL, "\n");
    let spaces = replace(&trailing, &SPACES, " ");
    let lines = replace(&spaces, &LINES, "\n\n");
    js::trim(&lines).to_owned()
}

fn json_prefix(value: &str, limit: usize) -> Box<RawValue> {
    let prefix = dates::prefix(value, limit);
    let mut encoded = serde_json::to_string(prefix).expect("string encodes as JSON");
    // JS slice can retain exactly the first half of an astral character.
    if prefix.encode_utf16().count() < limit {
        if let Some(next) = value[prefix.len()..].chars().next() {
            let mut units = [0; 2];
            encoded.pop();
            encoded.push_str(&format!("\\u{:04x}\"", next.encode_utf16(&mut units)[0]));
        }
    }
    RawValue::from_string(encoded).expect("valid JSON string token")
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedEvent {
    pub id: String,
    pub calendar_id: String,
    pub title: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_truncated: Option<bool>,
    pub start: Box<RawValue>,
    pub end: Box<RawValue>,
    pub all_day: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocks_availability: Option<bool>,
    pub location: String,
    pub description: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_truncated: Option<bool>,
}

fn raw(value: &Value) -> Box<RawValue> {
    serde_json::value::to_raw_value(value).expect("Value encodes as JSON")
}

fn truthy_or<'a>(value: &'a Value, fallback: &'a Value) -> &'a Value {
    if js::truthy(value) {
        value
    } else {
        fallback
    }
}

fn google_date(value: &Value, all_day: bool) -> Box<RawValue> {
    if !js::truthy(value) {
        json_prefix("", 10)
    } else if all_day {
        json_prefix(&js::string(value), 10)
    } else {
        raw(value)
    }
}

fn zoned_date(value: &Value, zone: &Value, all_day: bool) -> Box<RawValue> {
    let raw = js::string_or_empty(value);
    let date = js::trim(&raw);
    if all_day {
        return json_prefix(date, 10);
    }
    if !date.is_empty()
        && !OFFSET.is_match(date)
        && js::string_or_empty(zone).eq_ignore_ascii_case("UTC")
    {
        let projected = format!("{}Z", ZERO_FRACTION.replace(date, ""));
        return json_prefix(&projected, usize::MAX);
    }
    json_prefix(date, usize::MAX)
}

pub fn normalize_google_event(item: &Value, calendar_id: &Value) -> Option<NormalizedEvent> {
    let id = clean(&item["id"], 512);
    let start = truthy_or(&item["start"]["dateTime"], &item["start"]["date"]);
    if id.is_empty() || !js::truthy(start) || item["status"] == "cancelled" {
        return None;
    }
    let end = truthy_or(&item["end"]["dateTime"], &item["end"]["date"]);
    let all_day = js::truthy(&item["start"]["date"]) && !js::truthy(&item["start"]["dateTime"]);
    let title = js::string_or_empty(&item["summary"]);
    let description = plain_description(&item["description"]);
    Some(NormalizedEvent {
        id,
        calendar_id: clean(calendar_id, 512),
        title: json_prefix(&title, 200),
        title_truncated: (title.encode_utf16().count() > 200).then_some(true),
        start: google_date(start, all_day),
        end: google_date(end, all_day),
        all_day,
        blocks_availability: (item["transparency"] == "transparent").then_some(false),
        location: clean(&item["location"], 200),
        description: json_prefix(&description, 8000),
        description_truncated: (description.encode_utf16().count() > 8000).then_some(true),
    })
}

pub fn normalize_graph_event(
    item: &Value,
    calendar_id: &Value,
    dates: &Value,
) -> Option<NormalizedEvent> {
    let id = clean(&item["id"], 512);
    let start = &item["start"]["dateTime"];
    if id.is_empty() || !js::truthy(start) {
        return None;
    }
    let all_day = item["isAllDay"] == true;
    let date = |index, value, zone| {
        let projected = &dates[index];
        if projected.is_null() {
            zoned_date(value, zone, all_day)
        } else {
            raw(projected)
        }
    };
    let title = js::string_or_empty(&item["subject"]);
    let body = &item["body"];
    let description = if js::string(&body["contentType"]).eq_ignore_ascii_case("text") {
        js::string_or_empty(&body["content"])
    } else {
        plain_description(truthy_or(&body["content"], &item["bodyPreview"]))
    };
    Some(NormalizedEvent {
        id,
        calendar_id: clean(calendar_id, 512),
        title: json_prefix(&title, 200),
        title_truncated: (title.encode_utf16().count() > 200).then_some(true),
        start: date(0_usize, start, &item["start"]["timeZone"]),
        end: date(1_usize, &item["end"]["dateTime"], &item["end"]["timeZone"]),
        all_day,
        blocks_availability: (item["showAs"] == "free").then_some(false),
        location: clean(&item["location"]["displayName"], 200),
        description: json_prefix(&description, 8000),
        description_truncated: (description.encode_utf16().count() > 8000).then_some(true),
    })
}

pub fn write_event(draft: &Value, updating: bool) -> Result<Value, Error> {
    let title = clean(&draft["title"], 200);
    let has_title = draft.get("title").is_some();
    if (!updating || has_title) && title.is_empty() {
        return Err(Error::invalid("Add a title of at most 200 characters."));
    }
    let mut out = Map::new();
    if has_title {
        out.insert("title".into(), json!(title));
    }
    if let Some(description) = draft.get("description") {
        let description = description_controls(&js::string_or_empty(description));
        let description = js::trim(&description);
        if description.encode_utf16().count() > 8000 {
            return Err(Error::invalid("This description is too long for this editor. Leave it unchanged or edit it with the calendar provider."));
        }
        out.insert("description".into(), json!(description));
    }
    if let Some(location) = draft.get("location") {
        out.insert("location".into(), json!(clean(location, 200)));
    }
    if updating
        && ["start", "end", "allDay"]
            .iter()
            .all(|field| draft.get(*field).is_none())
    {
        return Ok(Value::Object(out));
    }
    let all_day = draft["allDay"] == true;
    let start = js::string_or_empty(&draft["start"]);
    let end = js::string_or_empty(&draft["end"]);
    let (start, end) = if all_day {
        let start = dates::prefix(&start, 10);
        let end = dates::prefix(&end, 10);
        if !dates::DAY.is_match(start) || !dates::DAY.is_match(end) || end <= start {
            return Err(Error::invalid("Pick a start date and a later end date."));
        }
        (start.to_owned(), end.to_owned())
    } else {
        dates::bounds(&start, &end, i64::MAX)
            .ok_or_else(|| Error::invalid("Pick a start and a later end."))?
    };
    out.insert("start".into(), json!(start));
    out.insert("end".into(), json!(end));
    out.insert("allDay".into(), json!(all_day));
    Ok(Value::Object(out))
}

pub fn google_event_body(draft: &Value) -> Value {
    let mut out = Map::new();
    if let Some(title) = draft.get("title") {
        out.insert("summary".into(), title.clone());
    }
    if draft.get("start").is_some() {
        for field in ["start", "end"] {
            if js::truthy(&draft["allDay"]) {
                let value = draft
                    .get(field)
                    .map_or_else(|| "undefined".to_owned(), js::string);
                out.insert(field.into(), json!({"date": dates::prefix(&value, 10)}));
            } else {
                let mut date = json!({"timeZone": "UTC"});
                if let Some(value) = draft.get(field) {
                    date["dateTime"] = value.clone();
                }
                out.insert(field.into(), date);
            }
        }
    }
    if let Some(location) = draft.get("location") {
        out.insert("location".into(), json!(clean(location, 200)));
    }
    if let Some(description) = draft.get("description") {
        out.insert(
            "description".into(),
            json!(js::string_or_empty(description)
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")),
        );
    }
    Value::Object(out)
}

pub fn graph_event_body(draft: &Value) -> Value {
    let mut out = Map::new();
    let all_day = js::truthy(&draft["allDay"]);
    if draft.get("allDay").is_some() {
        out.insert("isAllDay".into(), json!(all_day));
    }
    if let Some(title) = draft.get("title") {
        out.insert("subject".into(), title.clone());
    }
    if draft.get("start").is_some() {
        for field in ["start", "end"] {
            let mut date = json!({"timeZone": "UTC"});
            if all_day {
                let value = draft
                    .get(field)
                    .map_or_else(|| "undefined".to_owned(), js::string);
                date["dateTime"] = json!(format!("{}T00:00:00", dates::prefix(&value, 10)));
            } else if let Some(value) = draft.get(field) {
                date["dateTime"] = value.clone();
            }
            out.insert(field.into(), date);
        }
    }
    if let Some(location) = draft.get("location") {
        out.insert(
            "location".into(),
            json!({"displayName": clean(location, 200)}),
        );
    }
    if let Some(description) = draft.get("description") {
        out.insert(
            "body".into(),
            json!({"contentType": "Text", "content": js::string_or_empty(description)}),
        );
    }
    Value::Object(out)
}

/// Validate a creation draft and attach the provider's idempotency identifier.
pub fn create_event_body(provider: Provider, draft: &Value) -> Result<Value, Error> {
    let validated = write_event(draft, false)?;
    let operation_id = draft
        .get("operationId")
        .map(|value| {
            value
                .as_str()
                .filter(|id| {
                    id.len() == 32
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
                })
                .ok_or_else(|| Error::invalid("Use a valid calendar creation operation id."))
        })
        .transpose()?;
    let (mut body, field) = match provider {
        Provider::Google => (google_event_body(&validated), "id"),
        Provider::Graph => (graph_event_body(&validated), "transactionId"),
        Provider::CalDav => return Err(Error::invalid("Choose a calendar.")),
    };
    if let Some(id) = operation_id {
        body[field] = json!(id);
    }
    Ok(body)
}
