#![forbid(unsafe_code)]

//! Standalone compose policy over captured mail data. The host owns decoding,
//! MIME composition, provider authorization, storage, and file I/O.
//! The input shapes follow the host's captured account/message data, decoded
//! MIME and parsed address rows. Reply seeds cover recipients, subject and
//! linkage; the renderer still owns editor state and quote rendering.

mod drafts_scheduled;
pub mod forward;
mod forward_dsn_followups;
pub mod headers;
pub mod identity;
pub mod ipc;
pub mod list;
pub mod reply;
pub mod storage;
pub mod templates_signatures;

use serde_json::Value;
use std::collections::HashSet;

const SPACE: &str =
    r"[\x09-\x0d \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";

fn space(ch: char) -> bool {
    matches!(ch, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn trim(text: &str) -> &str {
    text.trim_matches(space)
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        _ => true,
    }
}

fn or<'a>(first: &'a Value, second: &'a Value) -> &'a Value {
    if truthy(first) {
        first
    } else {
        second
    }
}

fn rows(value: &Value) -> &[Value] {
    value
        .as_array()
        .map_or_else(|| std::slice::from_ref(value), Vec::as_slice)
}

fn paired_angles(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut angle_start: Option<usize> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' && angle_start.is_none() {
            let mut j = i + 1;
            let mut closed = false;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(bytes.len());
                    continue;
                }
                if bytes[j] == b'"' {
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                i = j + 1;
                continue;
            }
        }
        match b {
            b'<' => angle_start = Some(i + 1),
            b'>' => {
                if let Some(start) = angle_start.take().filter(|&start| start < i) {
                    out.push(&text[start..i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

fn angled(text: &str) -> Option<&str> {
    paired_angles(text)
        .into_iter()
        .find(|part| part.contains('@'))
}

pub fn last_angled(text: &str) -> Option<&str> {
    paired_angles(text).into_iter().next_back()
}

pub fn address(value: &str) -> String {
    let text = trim(value);
    if text.contains(['\r', '\n', '\0']) {
        return String::new();
    }
    let bare = trim(angled(text).unwrap_or(text));
    if let Some((local, domain)) = bare.split_once('@') {
        if !local.is_empty()
            && domain
                .char_indices()
                .any(|(index, ch)| ch == '.' && index > 0 && index + 1 < domain.len())
            && !local
                .chars()
                .chain(domain.chars())
                .any(|ch| space(ch) || matches!(ch, '<' | '>' | '@' | ',' | ';' | ':' | '"' | '\\'))
        {
            return bare.to_lowercase();
        }
    }
    String::new()
}

fn compose_parts(text: &str) -> impl Iterator<Item = &str> {
    // The shared compose splitter tests quotes and angle markers in the suffix.
    let mut parts = Vec::new();
    let mut quoted = false;
    let mut close_angle = false;
    let mut end = text.len();
    for (index, ch) in text.char_indices().rev() {
        match ch {
            '"' => quoted = !quoted,
            '<' => close_angle = false,
            '>' => close_angle = true,
            ',' | ';' if !quoted && !close_angle => {
                parts.push(&text[index + 1..end]);
                end = index;
            }
            _ => {}
        }
    }
    parts.push(&text[..end]);
    parts.into_iter().rev()
}

pub fn addresses(input: &Value) -> Vec<String> {
    fn collect(input: &Value, ordered: &mut Vec<String>, seen: &mut HashSet<String>) {
        match input {
            Value::Array(rows) => rows.iter().for_each(|row| collect(row, ordered, seen)),
            Value::Object(_) => collect(
                or(&input["address"], or(&input["email"], &input["value"])),
                ordered,
                seen,
            ),
            Value::String(text) => {
                for email in compose_parts(text)
                    .map(address)
                    .filter(|email| !email.is_empty())
                {
                    if seen.insert(email.clone()) {
                        ordered.push(email);
                    }
                }
            }
            _ => {}
        }
    }
    let mut ordered = Vec::new();
    collect(input, &mut ordered, &mut HashSet::new());
    ordered
}

pub fn sender_preview(email: &str, name: &str) -> String {
    if name.is_empty() {
        email.to_owned()
    } else {
        format!("{name} <{email}>")
    }
}
