//! Reviewed provider payloads and caller-supplied vacation window state.

mod utc;

use crate::{js, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use utc::Utc;

const AUDIENCE: Error = Error::invalid("Choose a valid reply audience.");
const MODE: Error = Error::invalid("Choose Disabled, Always, or Scheduled.");
const EMPTY_REPLY: Error = Error::invalid("Enter a reply message for each enabled audience.");
pub const SIEVE_VACATION_DAYS: i64 = 1;
pub const VACATION_WINDOW_MS: i64 = SIEVE_VACATION_DAYS * 86_400_000;

fn action(body: &Value) -> Result<&str> {
    match (body["confirmed"].as_bool(), body["action"].as_str()) {
        (Some(true), Some(action @ ("save" | "disable"))) => Ok(action),
        _ => Err(Error::invalid(
            "Review and confirm Save or Disable before changing provider settings.",
        )),
    }
}

fn plain(value: &Value, limit: usize, error: &'static str) -> Result<String> {
    let raw = if js::truthy(value) {
        value.as_str().ok_or(Error::invalid(error))?
    } else {
        ""
    };
    if raw.chars().count() > limit
        || raw.chars().any(
            |c| matches!(c, '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}'),
        )
    {
        return Err(Error::invalid(error));
    }
    Ok(raw.replace("\r\n", "\n").replace('\r', "\n"))
}

fn subject(body: &Value) -> Result<String> {
    plain(
        &body["subject"],
        200,
        "Enter a plain-text subject of at most 200 characters.",
    )
}

fn message(body: &Value) -> Result<String> {
    plain(
        &body["message"],
        10_000,
        "Enter a plain-text reply of at most 10000 characters.",
    )
}

fn single_line(subject: &str) -> Result<()> {
    if subject.contains('\n') {
        return Err(Error::invalid("The subject must fit on one line."));
    }
    Ok(())
}

fn schedule(body: &Value, both: bool, now: i64) -> Result<(Option<Utc<'_>>, Option<Utc<'_>>)> {
    fn date(value: &Value) -> Result<Option<Utc<'_>>> {
        if !js::truthy(value) {
            return Ok(None);
        }
        let raw = value.as_str().ok_or(Error::invalid(
            "Use a valid date and time with a UTC timezone.",
        ))?;
        Utc::parse(raw).map(Some)
    }

    let start = date(&body["start"])?;
    let end = date(&body["end"])?;
    if (start.is_none() && end.is_none()) || (both && (start.is_none() || end.is_none())) {
        return Err(Error::invalid(if both {
            "Enter the automatic reply schedule. Outlook requires both start and end."
        } else {
            "Enter the automatic reply schedule."
        }));
    }
    if matches!((&start, &end), (Some(start), Some(end)) if start.millis >= end.millis) {
        return Err(Error::invalid("The end must be after the start."));
    }
    if end.as_ref().is_some_and(|end| end.millis <= now) {
        return Err(Error::invalid("Choose an end time in the future."));
    }
    Ok((start, end))
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('\n', "<br>")
}

pub fn build_payload(provider: &str, body: &Value, now: i64) -> Result<Value> {
    let google = match provider {
        "google" => true,
        "microsoft" => false,
        _ => {
            return Err(Error::invalid(
                "Choose a supported automatic reply provider.",
            ))
        }
    };
    if action(body)? == "disable" {
        return Ok(if google {
            json!({"enableAutoReply": false})
        } else {
            json!({"automaticRepliesSetting": {"status": "disabled"}})
        });
    }

    let mode = match body["mode"].as_str() {
        Some(mode @ ("disabled" | "always" | "scheduled")) => mode,
        _ => return Err(MODE),
    };
    let subject = subject(body)?;
    let message = message(body)?;
    let external = plain(
        &body["externalMessage"],
        10_000,
        "Enter a plain-text external reply of at most 10000 characters.",
    )?;
    single_line(&subject)?;
    let audience = match body["audience"].as_str() {
        Some("contacts") => "contactsOnly",
        Some("all") => "all",
        Some("none") if !google => "none",
        _ => return Err(AUDIENCE),
    };
    let restrict = body["restrictToDomain"].as_bool().ok_or(AUDIENCE)?;
    let (start, end) = if mode == "scheduled" {
        schedule(body, !google, now)?
    } else {
        (None, None)
    };
    if mode != "disabled"
        && (message.trim_matches(js::whitespace).is_empty()
            || (!google && audience != "none" && external.trim_matches(js::whitespace).is_empty()))
    {
        return Err(EMPTY_REPLY);
    }

    if google {
        let mut payload = json!({
            "enableAutoReply": mode != "disabled",
            "responseSubject": subject,
            "responseBodyPlainText": message,
            "restrictToContacts": audience == "contactsOnly",
            "restrictToDomain": restrict
        });
        for (key, date) in [("startTime", start), ("endTime", end)] {
            if let Some(date) = date {
                payload[key] = json!(date.millis.to_string());
            }
        }
        return Ok(payload);
    }

    let mut settings = json!({
        "status": if mode == "always" { "alwaysEnabled" } else { mode },
        "internalReplyMessage": html_escape(&message),
        "externalReplyMessage": html_escape(&external),
        "externalAudience": audience
    });
    for (key, date) in [
        ("scheduledStartDateTime", start),
        ("scheduledEndDateTime", end),
    ] {
        if let Some(date) = date {
            settings[key] = json!({"dateTime": date.seconds, "timeZone": "UTC"});
        }
    }
    Ok(json!({"automaticRepliesSetting": settings}))
}

#[derive(Debug, Serialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum SieveChange {
    Disable,
    Put { script: String },
}

fn quote_sieve(raw: &str) -> String {
    format!("\"{}\"", raw.replace('\\', "\\\\").replace('"', "\\\""))
}

fn can_quote(raw: &str) -> bool {
    raw.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~'))
}

pub fn build_sieve(body: &Value, extensions: &[String], now: i64) -> Result<SieveChange> {
    if action(body)? == "disable" || body["mode"] == "disabled" {
        return Ok(SieveChange::Disable);
    }
    let scheduled = match body["mode"].as_str() {
        Some("always") => false,
        Some("scheduled") => true,
        _ => return Err(MODE),
    };
    let subject = subject(body)?;
    let message = message(body)?;
    single_line(&subject)?;
    if body["audience"] != "all" || body["restrictToDomain"] != false {
        return Err(Error::invalid("IMAP vacation replies go to every sender. Contacts-only and domain limits are not available."));
    }
    let (start, end) = if scheduled {
        if !["date", "relational"]
            .iter()
            .all(|name| extensions.iter().any(|ext| ext == name))
        {
            return Err(Error::new("unsupported", "This IMAP server cannot schedule vacation replies. Choose Always, or use your provider’s webmail settings."));
        }
        schedule(body, false, now)?
    } else {
        (None, None)
    };
    if message.trim_matches(js::whitespace).is_empty() {
        return Err(EMPTY_REPLY);
    }
    if !can_quote(&subject) {
        return Err(Error::invalid(
            "Automatic reply text contains characters the IMAP vacation script cannot quote.",
        ));
    }

    let mut command = format!("vacation :days {SIEVE_VACATION_DAYS}");
    if !subject.is_empty() {
        command.push_str(" :subject ");
        command.push_str(&quote_sieve(&subject));
    }
    command.push(' ');
    if can_quote(&message) {
        command.push_str(&quote_sieve(&message));
    } else {
        command.push_str("text:\n");
        for line in message.split('\n') {
            if line.starts_with('.') {
                command.push('.');
            }
            command.push_str(line);
            command.push('\n');
        }
        command.push_str(".\n");
    }
    command.push(';');

    let script = if scheduled {
        let mut tests = Vec::new();
        if let Some(start) = start {
            tests.push(format!(
                "currentdate :value \"ge\" :zone \"+0000\" \"date\" \"{}\"",
                start.inclusive_day()
            ));
        }
        if let Some(end) = end {
            tests.push(format!(
                "currentdate :value \"lt\" :zone \"+0000\" \"date\" \"{}\"",
                end.exclusive_day()
            ));
        }
        let test = if tests.len() == 1 {
            tests.remove(0)
        } else {
            format!("allof (\n  {}\n)", tests.join(",\n  "))
        };
        format!(
            "require [\"vacation\", \"date\", \"relational\"];\nif {test} {{\n  {command}\n}}\n"
        )
    } else {
        format!("require [\"vacation\"];\n{command}\n")
    };
    Ok(SieveChange::Put { script })
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub account_id: String,
    pub setting_id: String,
    pub sender_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub scope: Scope,
    pub at: i64,
}

/// Propose the next observation after one day. Commit it only for a caller-observed event.
pub fn next_observation(
    scope: Scope,
    prior: Option<&Observation>,
    now: i64,
) -> Result<Option<Observation>> {
    if [&scope.account_id, &scope.setting_id, &scope.sender_id]
        .iter()
        .any(|id| id.is_empty())
    {
        return Err(Error::invalid(
            "Choose an account, vacation setting, and sender.",
        ));
    }
    if let Some(prior) = prior {
        if prior.scope != scope {
            return Err(Error::invalid(
                "The prior vacation observation belongs to a different scope.",
            ));
        }
        if now.saturating_sub(prior.at) < VACATION_WINDOW_MS {
            return Ok(None);
        }
    }
    Ok(Some(Observation { scope, at: now }))
}

pub fn revision_of(raw: &str) -> String {
    crate::confirmed_writes::payload_sha256_hex(raw.as_bytes())
}

pub fn revision_of_json(val: &Value) -> String {
    let serialized = serde_json::to_string(val).unwrap_or_default();
    revision_of(&serialized)
}

fn plain_from_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let lower = value.to_ascii_lowercase();
    let bytes = value.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if lower_bytes[i..].starts_with(b"<br") || lower_bytes[i..].starts_with(b"</p>") {
                out.push('\n');
            }
            if let Some(rel_end) = value[i..].find('>') {
                i += rel_end + 1;
                continue;
            }
        }
        let ch = value[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out.replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .trim()
        .to_owned()
}

pub fn millis_to_iso(ms: i64) -> String {
    if !(1..4_102_444_800_000).contains(&ms) {
        return String::new();
    }
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn google_date(val: &Value) -> String {
    let n = match val {
        Value::Number(num) => num.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    n.filter(|&v| v > 0 && v < 4_102_444_800_000)
        .map(millis_to_iso)
        .unwrap_or_default()
}

fn microsoft_date(val: &Value) -> String {
    let Some(obj) = val.as_object() else {
        return String::new();
    };
    let Some(dt) = obj.get("dateTime").and_then(Value::as_str) else {
        return String::new();
    };
    let tz = obj.get("timeZone").and_then(Value::as_str).unwrap_or("");
    if !matches!(tz, "UTC" | "Etc/UTC" | "Etc/GMT") {
        return String::new();
    }
    let trimmed = dt.trim_end_matches('Z');
    let truncated = if let Some((head, frac)) = trimmed.split_once('.') {
        if !frac.is_ascii() {
            return String::new();
        }
        if frac.len() > 3 {
            format!("{head}.{}Z", frac.get(..3).unwrap_or(frac))
        } else {
            format!("{trimmed}Z")
        }
    } else {
        format!("{trimmed}Z")
    };
    Utc::parse(&truncated)
        .map(|u| millis_to_iso(u.millis))
        .unwrap_or_default()
}

pub fn describe_provider_vacation(provider: &str, current: &Value) -> Result<Value> {
    let Some(obj) = current.as_object() else {
        return Err(Error::new(
            "provider",
            "The provider returned invalid or oversized automatic reply settings.",
        ));
    };
    let google = provider == "google";
    let strings: &[&str] = if google {
        &[
            "responseSubject",
            "responseBodyPlainText",
            "responseBodyHtml",
        ]
    } else {
        &[
            "status",
            "internalReplyMessage",
            "externalReplyMessage",
            "externalAudience",
        ]
    };
    for key in strings {
        if let Some(val) = obj.get(*key) {
            if !val.is_string() {
                return Err(Error::new(
                    "provider",
                    "The provider returned incomplete automatic reply settings.",
                ));
            }
        }
    }
    let mode = if google {
        let Some(enabled) = obj.get("enableAutoReply").and_then(Value::as_bool) else {
            return Err(Error::new(
                "provider",
                "The provider returned incomplete automatic reply settings.",
            ));
        };
        if enabled {
            let has_start = obj
                .get("startTime")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some("0") && v.as_str() != Some(""));
            let has_end = obj
                .get("endTime")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some("0") && v.as_str() != Some(""));
            if has_start || has_end {
                "scheduled"
            } else {
                "always"
            }
        } else {
            "disabled"
        }
    } else {
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        match status.as_str() {
            "disabled" => "disabled",
            "alwaysenabled" => "always",
            "scheduled" => "scheduled",
            _ => {
                return Err(Error::new(
                    "provider",
                    "The provider returned incomplete automatic reply settings.",
                ));
            }
        }
    };

    let start = if google {
        google_date(&current["startTime"])
    } else {
        microsoft_date(&current["scheduledStartDateTime"])
    };
    let end = if google {
        google_date(&current["endTime"])
    } else {
        microsoft_date(&current["scheduledEndDateTime"])
    };
    let schedule_warning = if mode == "scheduled"
        && ((google && start.is_empty() && end.is_empty())
            || (!google && (start.is_empty() || end.is_empty())))
    {
        "The provider has a schedule that cannot be edited safely here. Re-enter its dates before saving, or manage it in provider settings. Disable remains available."
    } else {
        ""
    };
    let msg = if google {
        if let Some(html) = obj
            .get("responseBodyHtml")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            plain_from_html(html)
        } else {
            obj.get("responseBodyPlainText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        }
    } else {
        plain_from_html(
            obj.get("internalReplyMessage")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
    };
    let external_msg = if google {
        String::new()
    } else {
        plain_from_html(
            obj.get("externalReplyMessage")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
    };
    let audience = if google {
        if obj
            .get("restrictToContacts")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            "contacts"
        } else {
            "all"
        }
    } else {
        match obj
            .get("externalAudience")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "contactsonly" => "contacts",
            "all" => "all",
            _ => "none",
        }
    };
    let restrict_to_domain = google
        && obj
            .get("restrictToDomain")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    Ok(json!({
        "revision": revision_of_json(current),
        "scheduleWarning": schedule_warning,
        "settings": {
            "mode": mode,
            "start": start,
            "end": end,
            "subject": if google { obj.get("responseSubject").and_then(Value::as_str).unwrap_or("") } else { "" },
            "message": msg,
            "externalMessage": external_msg,
            "audience": audience,
            "restrictToDomain": restrict_to_domain,
        }
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParsedSieveVacation {
    pub mode: &'static str,
    pub subject: String,
    pub message: String,
    pub start: String,
    pub end: String,
}

fn unquote_sieve(value: &str) -> Option<(String, &str)> {
    let rest = value.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            let (_, escaped) = chars.next()?;
            out.push(escaped);
        } else if ch == '"' {
            return Some((out, &rest[idx + 1..]));
        } else {
            out.push(ch);
        }
    }
    None
}

fn is_valid_iso_date(day: &str) -> bool {
    let b = day.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let parse_num = |slice: &[u8]| -> Option<i64> {
        slice.iter().try_fold(0i64, |acc, &c| {
            c.is_ascii_digit().then(|| acc * 10 + i64::from(c - b'0'))
        })
    };
    let (Some(year), Some(month), Some(day_num)) = (
        parse_num(&b[0..4]),
        parse_num(&b[5..7]),
        parse_num(&b[8..10]),
    ) else {
        return false;
    };
    if year < 1 || !(1..=12).contains(&month) {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=max_day).contains(&day_num)
}

fn parse_sieve_date_clause(clause: &str) -> Option<(&'static str, &str)> {
    let rest = clause.strip_prefix("currentdate :value \"")?;
    let (op, rest) = if let Some(after) = rest.strip_prefix("ge\" :zone \"+0000\" \"date\" \"") {
        ("ge", after)
    } else {
        let after = rest.strip_prefix("lt\" :zone \"+0000\" \"date\" \"")?;
        ("lt", after)
    };
    let day = rest.strip_suffix('"')?;
    if !is_valid_iso_date(day) {
        return None;
    }
    Some((op, day))
}

pub fn parse_sieve_script(script: &str) -> Option<ParsedSieveVacation> {
    if script.len() > 32_768 {
        return None;
    }
    let normalized = script.replace("\r\n", "\n");
    let plain_hdr = "require [\"vacation\"];\n";
    let dated_hdr = "require [\"vacation\", \"date\", \"relational\"];\n";
    let (dated, body) = if let Some(rest) = normalized.strip_prefix(dated_hdr) {
        (true, rest)
    } else {
        let rest = normalized.strip_prefix(plain_hdr)?;
        (false, rest)
    };

    let mut start = String::new();
    let mut end = String::new();
    let command = if dated {
        let mut tests_part = body;
        let open_brace = tests_part.find(" {\n")?;
        let cond_header = &tests_part[..open_brace];
        tests_part = &tests_part[open_brace + 3..];
        let inner = tests_part.strip_suffix("}\n")?;
        let cond = cond_header.strip_prefix("if ")?;
        let clauses: Vec<&str> = if let Some(after_allof) = cond.strip_prefix("allof (") {
            let inside = after_allof.strip_suffix(')')?;
            inside.split(',').map(str::trim).collect()
        } else {
            vec![cond]
        };
        if clauses.is_empty() || clauses.len() > 2 {
            return None;
        }
        for clause in clauses {
            let (op, day) = parse_sieve_date_clause(clause)?;
            if op == "ge" {
                if !start.is_empty() {
                    return None;
                }
                start = format!("{day}T00:00:00.000Z");
            } else {
                if !end.is_empty() {
                    return None;
                }
                end = format!("{day}T00:00:00.000Z");
            }
        }
        if start.is_empty() && end.is_empty() {
            return None;
        }
        inner.strip_prefix("  ")?
    } else {
        if body.contains("currentdate") {
            return None;
        }
        body
    };

    let mut rest = command.strip_prefix("vacation :days 1")?;
    let subject = if let Some(after_subj) = rest.strip_prefix(" :subject ") {
        let (subj, tail) = unquote_sieve(after_subj)?;
        rest = tail;
        subj
    } else {
        String::new()
    };
    rest = rest.strip_prefix(' ')?;
    let message = if let Some(after_text) = rest.strip_prefix("text:\n") {
        let end_idx = after_text.find("\n.\n;\n")?;
        if end_idx + "\n.\n;\n".len() != after_text.len() {
            return None;
        }
        after_text[..end_idx]
            .split('\n')
            .map(|line| {
                if line.starts_with("..") {
                    &line[1..]
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else if rest.starts_with('"') {
        let (msg, tail) = unquote_sieve(rest)?;
        if tail != ";\n" {
            return None;
        }
        msg
    } else {
        return None;
    };
    Some(ParsedSieveVacation {
        mode: if dated { "scheduled" } else { "always" },
        subject,
        message,
        start,
        end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn w1b_vacation_parsers_handle_non_ascii_without_panic() {
        let bad_sieve = "require [\"vacation\", \"date\", \"relational\"];\n\
            if allof (currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-12-1é\") {\n  \
            vacation :days 1 \"Out\";\n}\n";
        assert!(parse_sieve_script(bad_sieve).is_none());

        assert_eq!(
            microsoft_date(&json!({
                "dateTime": "2026-12-12T00:00:00.1é0Z",
                "timeZone": "UTC"
            })),
            ""
        );
        assert_eq!(
            microsoft_date(&json!({
                "dateTime": "2026-12-12T00:00:00.é€Z",
                "timeZone": "UTC"
            })),
            ""
        );
    }

    #[test]
    fn sieve_text_block_dot_unstuffing_roundtrips_leading_dots() {
        let msg = "日本語\n.注意\n...\n.";
        let built = build_sieve(
            &json!({
                "confirmed": true,
                "action": "save",
                "mode": "always",
                "subject": "Out of Office",
                "message": msg,
                "audience": "all",
                "restrictToDomain": false,
            }),
            &[],
            0,
        )
        .unwrap();
        let SieveChange::Put { script } = built else {
            panic!("expected Put");
        };
        let parsed = parse_sieve_script(&script).expect("roundtrip parse");
        assert_eq!(parsed.message, msg);
    }

    #[test]
    fn parse_sieve_script_validates_dates_allof_and_duplicate_ops() {
        let hdr = "require [\"vacation\", \"date\", \"relational\"];\n";
        let valid_pair = format!(
            "{hdr}if allof (\n  currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2024-02-29\",\n  currentdate :value \"lt\" :zone \"+0000\" \"date\" \"2024-03-05\"\n) {{\n  vacation :days 1 \"Out\";\n}}\n"
        );
        let parsed = parse_sieve_script(&valid_pair).expect("valid leap-day pair");
        assert_eq!(parsed.start, "2024-02-29T00:00:00.000Z");
        assert_eq!(parsed.end, "2024-03-05T00:00:00.000Z");

        for bad in [
            // Invalid calendar date (non-leap Feb 29, month 13, garbage suffix).
            format!("{hdr}if currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-02-29\" {{\n  vacation :days 1 \"Out\";\n}}\n"),
            format!("{hdr}if currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-13-01\" {{\n  vacation :days 1 \"Out\";\n}}\n"),
            format!("{hdr}if currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-01-01x\" {{\n  vacation :days 1 \"Out\";\n}}\n"),
            // Invalid condition wrapper.
            format!("{hdr}if anyof (currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-05-01\", currentdate :value \"lt\" :zone \"+0000\" \"date\" \"2026-05-02\") {{\n  vacation :days 1 \"Out\";\n}}\n"),
            format!("{hdr}if not currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-05-01\" {{\n  vacation :days 1 \"Out\";\n}}\n"),
            // Duplicate ge / lt.
            format!("{hdr}if allof (currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-05-01\", currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-05-02\") {{\n  vacation :days 1 \"Out\";\n}}\n"),
            format!("{hdr}if allof (currentdate :value \"lt\" :zone \"+0000\" \"date\" \"2026-05-01\", currentdate :value \"lt\" :zone \"+0000\" \"date\" \"2026-05-02\") {{\n  vacation :days 1 \"Out\";\n}}\n"),
        ] {
            assert!(parse_sieve_script(&bad).is_none(), "expected reject: {bad}");
        }
    }
}
