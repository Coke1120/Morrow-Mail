//! The typed boundary rejects malformed IPC payloads the old host would coerce.
//! Absent/null optional fields and unused original-message metadata are allowed.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{js_index, js_space};

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Rewrite,
    Continue,
    Custom,
    Reply,
}

impl Mode {
    fn name(&self) -> &'static str {
        match self {
            Self::Rewrite => "rewrite",
            Self::Continue => "continue",
            Self::Custom => "custom",
            Self::Reply => "reply",
        }
    }
}

#[derive(Debug, Deserialize)]
struct Email<'a> {
    subject: Option<&'a str>,
    from: Option<&'a str>,
    snippet: Option<&'a str>,
    text_body: Option<&'a str>,
    #[serde(rename = "textBody")]
    camel_text_body: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body<'a> {
    mode: Option<Mode>,
    user_prompt: Option<&'a str>,
    user_selection_text: Option<&'a str>,
    existing_draft_content: Option<&'a str>,
    text_before_cursor: Option<&'a str>,
    text_after_cursor: Option<&'a str>,
    subject: Option<&'a str>,
    #[serde(rename = "chat_history")]
    _chat_history: Option<serde::de::IgnoredAny>,
    #[serde(borrow)]
    email: Option<Email<'a>>,
    #[serde(borrow, rename = "originalEmail")]
    camel_original_email: Option<Email<'a>>,
    #[serde(borrow)]
    original_email: Option<Email<'a>>,
}

impl<'a> Body<'a> {
    fn parse(value: &'a Value) -> Result<Self, &'static str> {
        if !value.is_object() {
            return Err("invalid-draft-body");
        }
        for (field, valid) in [
            ("chat_history", Value::is_array as fn(&Value) -> bool),
            ("email", Value::is_object),
            ("originalEmail", Value::is_object),
            ("original_email", Value::is_object),
        ] {
            if value
                .get(field)
                .is_some_and(|value| !value.is_null() && !valid(value))
            {
                return Err("invalid-draft-body");
            }
        }
        Self::deserialize(value).map_err(|_| "invalid-draft-body")
    }

    fn email(&self) -> Option<&Email<'a>> {
        self.email
            .as_ref()
            .or(self.camel_original_email.as_ref())
            .or(self.original_email.as_ref())
    }
}

/// Existing renderer gate. Kept separate from host prompt parity.
pub fn draft_block_reason(body: &Value) -> Result<Option<&'static str>, &'static str> {
    let body = Body::parse(body)?;
    let has_prompt = !body
        .user_prompt
        .unwrap_or_default()
        .trim_matches(js_space)
        .is_empty();
    let has_draft = !body
        .existing_draft_content
        .unwrap_or_default()
        .trim_matches(js_space)
        .is_empty();
    let has_email = body.email().is_some();
    Ok(match body.mode {
        Some(Mode::Reply) if !has_email => Some("Reply from thread needs the original message."),
        Some(Mode::Custom) if !has_prompt && !has_email => Some("Add a prompt."),
        Some(Mode::Reply | Mode::Custom) => None,
        _ if !has_draft && !has_prompt && !has_email => Some("Add some text, or a prompt."),
        _ => None,
    })
}

#[derive(Debug, Serialize)]
pub struct DraftRequest {
    pub system: String,
    /// The host's caps can split surrogate pairs.
    pub user: Vec<u16>,
}

fn append_sentence(lines: &mut Vec<u16>, label: &str, text: &str, limit: usize) {
    if text.is_empty() {
        return;
    }
    if !lines.is_empty() {
        lines.push(10);
    }
    lines.extend(label.encode_utf16());
    lines.extend(text.encode_utf16().take(limit));
}

fn first_text<'a>(fields: &[Option<&'a str>]) -> &'a str {
    fields
        .iter()
        .flatten()
        .copied()
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

// serde_json supplies shortest round-trip digits. JS uses different exponent
// thresholds and always includes a sign for a nonnegative exponent.
fn stringify_number(number: &serde_json::Number) -> String {
    let value = number.as_f64().expect("JSON number");
    if value == 0.0 {
        return "0".into();
    }
    let shortest = serde_json::to_string(&value).expect("JSON number");
    let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, ""));
    let mantissa = mantissa.strip_suffix(".0").unwrap_or(mantissa);
    if exponent.is_empty() {
        return mantissa.into();
    }
    let exponent: i32 = exponent.parse().expect("serde number exponent");
    if !(-6..21).contains(&exponent) {
        return format!("{mantissa}e{exponent:+}");
    }
    let (sign, unsigned) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |digits| ("-", digits));
    let digits = unsigned.replace('.', "");
    let point = exponent + 1;
    if point <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-point) as usize))
    } else if point as usize >= digits.len() {
        format!(
            "{sign}{digits}{}",
            "0".repeat(point as usize - digits.len())
        )
    } else {
        let (whole, fraction) = digits.split_at(point as usize);
        format!("{sign}{whole}.{fraction}")
    }
}

fn stringify(value: &Value, out: &mut String) {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<_> = object.keys().collect();
            keys.sort_by_key(|key| js_index(key).unwrap_or(u32::MAX));
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("JSON key"));
                out.push(':');
                stringify(&object[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                stringify(item, out);
            }
            out.push(']');
        }
        Value::Number(number) => out.push_str(&stringify_number(number)),
        _ => out.push_str(&value.to_string()),
    }
}

/// Prepare a request with rules already read by the host. No renderer review
/// or provider call runs here.
pub fn draft_request(
    req_id: &str,
    value: &Value,
    rules: &str,
) -> Result<DraftRequest, &'static str> {
    if req_id.is_empty() {
        return Err("Missing reqId");
    }
    let body = Body::parse(value)?;
    let reply = body.mode == Some(Mode::Reply);
    let mut user = Vec::new();
    for (label, text, limit) in [
        ("Mode: ", body.mode.as_ref().map(Mode::name), usize::MAX),
        ("Instruction: ", body.user_prompt, usize::MAX),
        ("Selected text: ", body.user_selection_text, usize::MAX),
        ("Current draft: ", body.existing_draft_content, 4000),
        ("Text before cursor: ", body.text_before_cursor, 2000),
        ("Text after cursor: ", body.text_after_cursor, 2000),
        ("Subject: ", body.subject, usize::MAX),
    ] {
        append_sentence(&mut user, label, text.unwrap_or_default(), limit);
    }
    if let Some(history) = value
        .get("chat_history")
        .filter(|history| history.as_array().is_some_and(|items| !items.is_empty()))
    {
        let mut json = String::new();
        stringify(history, &mut json);
        append_sentence(&mut user, "History: ", &json, 2000);
    }
    if let Some(email) = body.email() {
        let from = email.from.unwrap_or_default();
        let subject = email.subject.unwrap_or_default();
        if reply {
            let text = first_text(&[email.text_body, email.camel_text_body, email.snippet]);
            let text = format!("From: {from}\nSubject: {subject}\n{text}");
            append_sentence(
                &mut user,
                "Original email:\n",
                text.trim_matches(js_space),
                8000,
            );
        } else {
            #[derive(Serialize)]
            struct Excerpt<'a> {
                subject: &'a str,
                from: &'a str,
                snippet: &'a str,
            }
            let json = serde_json::to_string(&Excerpt {
                subject,
                from,
                snippet: first_text(&[email.snippet, email.text_body]),
            })
            .expect("email excerpt contains only strings");
            append_sentence(&mut user, "Email: ", &json, 2000);
        }
    }
    if user.is_empty() {
        let mut json = String::new();
        stringify(value, &mut json);
        user = json.encode_utf16().collect();
    }
    user.truncate(if reply { 14000 } else { 8000 });

    let mut system = "You draft email. Reply with the message body only, in plain sentences. No subject line, no markdown fences, no XML tags.".to_owned();
    if reply {
        system.push_str(" Write a comprehensive reply to the original email. Address the points it raises. Do not quote the original message. Follow the instruction for tone and what to cover.");
    }
    if !rules.is_empty() {
        system.push_str(" Follow these writing rules:\n");
        system.push_str(rules);
    }
    Ok(DraftRequest { system, user })
}

pub fn escape_html_chunk(text: &[u16]) -> Vec<u16> {
    let mut chunk = Vec::new();
    for &unit in text {
        let escaped = match unit {
            38 => "&amp;",
            60 => "&lt;",
            62 => "&gt;",
            10 => "<br>",
            _ => {
                chunk.push(unit);
                continue;
            }
        };
        chunk.extend(escaped.encode_utf16());
    }
    chunk
}
