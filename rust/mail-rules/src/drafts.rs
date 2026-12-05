//! Bot draft submission normalization and content identity.

use crate::{js, Error, Result};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write;

const MAX_RECIPIENTS: usize = 50;
const INVALID: Error = Error::new("INVALID_REQUEST", "That draft submission is not valid.");

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Submission {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub idempotency_key: String,
    pub in_reply_to_message_id: String,
}

fn address_list(value: &Value, allow_empty: bool) -> Result<Vec<String>> {
    if allow_empty && !js::truthy(value) {
        return Ok(vec![]);
    }
    let list = value.as_array().ok_or(INVALID)?;
    if (!allow_empty && list.is_empty()) || list.len() > MAX_RECIPIENTS {
        return Err(INVALID);
    }
    list.iter()
        .map(|item| {
            let text = item.as_str().ok_or(INVALID)?.trim_matches(js::whitespace);
            if text.len() > 320
                || !text.contains('@')
                || text.chars().any(|c| c == '\0' || js::whitespace(c))
            {
                return Err(INVALID);
            }
            Ok(text.to_owned())
        })
        .collect()
}

fn token(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-'))
}

pub(crate) fn valid_idempotency_key(value: &str) -> bool {
    token(value, 8, 80)
}

pub fn normalize_submission(input: &Value) -> Result<Submission> {
    let to = address_list(&input["to"], false)?;
    let cc = address_list(&input["cc"], true)?;
    let bcc = address_list(&input["bcc"], true)?;
    if to.len() + cc.len() + bcc.len() > MAX_RECIPIENTS {
        return Err(INVALID);
    }
    let subject = input["subject"]
        .as_str()
        .filter(|s| s.len() <= 512)
        .ok_or(INVALID)?;
    let body_text = input["bodyText"]
        .as_str()
        .filter(|s| s.len() <= 32 * 1024)
        .ok_or(INVALID)?;
    let idempotency_key = input["idempotencyKey"]
        .as_str()
        .filter(|s| valid_idempotency_key(s))
        .ok_or(INVALID)?;
    let in_reply_to_message_id = match &input["inReplyToMessageId"] {
        Value::Null => "",
        Value::String(s) if s.is_empty() || token(s, 1, 120) => s,
        _ => return Err(INVALID),
    };
    Ok(Submission {
        to,
        cc,
        bcc,
        subject: subject.to_owned(),
        body_text: body_text.to_owned(),
        idempotency_key: idempotency_key.to_owned(),
        in_reply_to_message_id: in_reply_to_message_id.to_owned(),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Content<'a> {
    account_id: &'a str,
    to: &'a [String],
    cc: &'a [String],
    bcc: &'a [String],
    subject: &'a str,
    body_text: &'a str,
    in_reply_to_message_id: &'a str,
}

impl Submission {
    pub(crate) fn content<'a>(&'a self, account_id: &'a str) -> Content<'a> {
        Content {
            account_id,
            to: &self.to,
            cc: &self.cc,
            bcc: &self.bcc,
            subject: &self.subject,
            body_text: &self.body_text,
            in_reply_to_message_id: &self.in_reply_to_message_id,
        }
    }

    pub fn content_hash(&self, account_id: &str) -> String {
        let mut hex = String::with_capacity(64);
        for byte in Sha256::digest(self.content_json(account_id)) {
            write!(hex, "{byte:02x}").expect("formatting into a String cannot fail");
        }
        hex
    }

    pub(crate) fn content_json(&self, account_id: &str) -> String {
        // Struct field order is the input order of the production JSON.stringify hash.
        serde_json::to_string(&self.content(account_id))
            .expect("draft content contains only strings")
    }
}
