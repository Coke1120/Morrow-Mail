use std::sync::LazyLock;

use jiff::{civil::Date, tz::TimeZone, Timestamp};
use regex::Regex;
use serde_json::{json, Value};

pub const COPY_CHANNEL: &str = "mail-list:copyAsTable";
pub const MAX_ROWS: usize = 500;
pub const MAX_FIELD: usize = 16_384;
pub const HEADERS: &str = "From\tSubject\tReceived\tMorrow link";
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

static CTRL_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{0000}-\u{001f}\u{007f}-\u{009f}\u{2028}\u{2029}]+").unwrap());
static FORMULA_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\s\p{Cf}]*[=+\-@＝＋－＠]").unwrap());

pub fn spreadsheet_cell(value: &str) -> String {
    let mut text = CTRL_RUN.replace_all(value, " ").into_owned();
    if FORMULA_HEAD.is_match(&text) {
        text.insert(0, '\'');
    }
    if text.contains('"') {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

pub fn receipt_time(value: &Value) -> String {
    let timestamp = match value {
        Value::String(text) => parse_js_date_string(text),
        Value::Number(num) => num
            .as_i64()
            .filter(|ms| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(ms))
            .and_then(|ms| Timestamp::from_millisecond(ms).ok()),
        _ => None,
    };
    let Some(ts) = timestamp else {
        return String::new();
    };
    let dt = ts.to_zoned(TimeZone::UTC).datetime();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.subsec_nanosecond() / 1_000_000
    )
}

fn parse_js_date_string(text: &str) -> Option<Timestamp> {
    let trimmed = crate::trim(text);
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ts) = trimmed.parse::<Timestamp>() {
        return Some(ts);
    }
    if let Ok(date) = trimmed.parse::<Date>() {
        return date
            .at(0, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .ok()
            .map(|z| z.timestamp());
    }
    None
}

pub fn copy_mail_list_table<F>(rows: &Value, mut mint_link: F) -> (Value, Option<String>)
where
    F: FnMut(&Value) -> String,
{
    let Some(items) = rows.as_array() else {
        return (
            json!({ "ok": false, "message": "Select up to 500 visible messages with supported headers and try again." }),
            None,
        );
    };
    if items.is_empty() || items.len() > MAX_ROWS {
        return (
            json!({ "ok": false, "message": "Select up to 500 visible messages with supported headers and try again." }),
            None,
        );
    }
    for row in items {
        let Some(from) = row.get("from").and_then(Value::as_str) else {
            return (
                json!({ "ok": false, "message": "Select up to 500 visible messages with supported headers and try again." }),
                None,
            );
        };
        let Some(subject) = row.get("subject").and_then(Value::as_str) else {
            return (
                json!({ "ok": false, "message": "Select up to 500 visible messages with supported headers and try again." }),
                None,
            );
        };
        if from.encode_utf16().count() > MAX_FIELD || subject.encode_utf16().count() > MAX_FIELD {
            return (
                json!({ "ok": false, "message": "Select up to 500 visible messages with supported headers and try again." }),
                None,
            );
        }
    }
    let cells: Vec<String> = items
        .iter()
        .map(|row| {
            let from = spreadsheet_cell(row["from"].as_str().unwrap_or_default());
            let subject = spreadsheet_cell(row["subject"].as_str().unwrap_or_default());
            let received = receipt_time(row.get("received").unwrap_or(&Value::Null));
            let link = match row.get("link") {
                Some(target) if crate::truthy(target) => mint_link(target),
                _ => String::new(),
            };
            format!("{from}\t{subject}\t{received}\t{link}")
        })
        .collect();
    let mut lines = Vec::with_capacity(cells.len() + 1);
    lines.push(HEADERS.to_owned());
    lines.extend(cells);
    let count = items.len();
    (
        json!({ "ok": true, "count": count }),
        Some(lines.join("\r\n")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_formula_prefixes_with_format_marks_and_quotes() {
        assert_eq!(
            spreadsheet_cell("\u{200b}=SUM(A1:A2)"),
            "'\u{200b}=SUM(A1:A2)"
        );
        assert_eq!(spreadsheet_cell("＋1+2"), "'＋1+2");
        assert_eq!(spreadsheet_cell("a\r\nb\t\"c\""), "\"a b \"\"c\"\"\"");
    }
}
