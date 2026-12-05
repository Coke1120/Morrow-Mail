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
