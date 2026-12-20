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

pub use forward_dsn_followups::{
    cache_followup_verdicts, collect_followup_semantic_threads, list_due_manual_followups,
    list_push_eligible_unowned_threads, list_push_eligible_unowned_threads_for_target,
    try_list_due_manual_followups, update_followup_ownership, DueManualFollowup,
    FollowupSemanticThread, PushEligibleUnownedThread,
};
pub use storage::{
    followup_settings_snapshot, load_followup_settings, save_followup_settings,
    with_current_followup_settings, FollowupSettings, ProactiveNotificationSettings,
};

use serde_json::Value;
use std::borrow::Cow;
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

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote = false;
    let mut comment_depth = 0usize;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if quote {
            out.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if ch == '"' {
                quote = false;
            }
            continue;
        }
        if comment_depth > 0 {
            if ch == '\\' {
                chars.next();
            } else if ch == '(' {
                comment_depth += 1;
            } else if ch == ')' {
                comment_depth -= 1;
                if comment_depth == 0 {
                    out.push(' ');
                }
            }
            continue;
        }
        match ch {
            '"' => {
                quote = true;
                out.push(ch);
            }
            '(' => comment_depth = 1,
            _ => out.push(ch),
        }
    }
    trim(&out).to_owned()
}

fn scan_address(text: &str) -> Option<Option<&str>> {
    let mut quote = false;
    let mut comment_depth = 0usize;
    let mut angle_start: Option<usize> = None;
    let mut last_angle: Option<&str> = None;
    let mut has_trailing_body = false;
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        if quote {
            if ch == '\\' {
                chars.next()?;
            } else if ch == '"' {
                quote = false;
            }
            continue;
        }
        if comment_depth > 0 {
            if ch == '\\' {
                chars.next()?;
            } else if ch == '(' {
                comment_depth += 1;
            } else if ch == ')' {
                comment_depth -= 1;
            }
            continue;
        }
        if let Some(start) = angle_start {
            if ch == '<' {
                return None;
            }
            if ch == '>' {
                last_angle = Some(&text[start..index]);
                angle_start = None;
                has_trailing_body = false;
            }
            continue;
        }
        match ch {
            '"' => {
                quote = true;
                if last_angle.is_some() {
                    has_trailing_body = true;
                }
            }
            '(' => comment_depth = 1,
            '<' => angle_start = Some(index + 1),
            ',' | ';' => return None,
            _ if last_angle.is_some() && !space(ch) => has_trailing_body = true,
            _ => {}
        }
    }
    if quote || comment_depth > 0 || angle_start.is_some() || has_trailing_body {
        return None;
    }
    Some(last_angle)
}

#[cfg_attr(not(test), allow(dead_code))]
fn angled(text: &str) -> Option<&str> {
    scan_address(text).flatten().filter(|s| !s.is_empty())
}

pub fn address(value: &str) -> String {
    let text = trim(value);
    if text.contains(['\r', '\n', '\0']) {
        return String::new();
    }
    let stripped;
    let bare = match scan_address(text) {
        Some(Some(inner)) => trim(inner),
        Some(None) => {
            stripped = strip_comments(text);
            trim(&stripped)
        }
        None => return String::new(),
    };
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
    let mut out = Vec::new();
    let mut start = 0;
    let mut quote = false;
    let mut comment_depth = 0usize;
    let mut angle = false;
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        if quote {
            if ch == '\\' {
                chars.next();
            } else if ch == '"' {
                quote = false;
            }
            continue;
        }
        if comment_depth > 0 {
            if ch == '\\' {
                chars.next();
            } else if ch == '(' {
                comment_depth += 1;
            } else if ch == ')' {
                comment_depth -= 1;
            }
            continue;
        }
        match ch {
            '"' => quote = true,
            '(' if !angle => comment_depth = 1,
            '<' => angle = true,
            '>' => angle = false,
            ',' | ';' if !angle => {
                let piece = trim(&text[start..index]);
                if !piece.is_empty() {
                    out.push(piece);
                }
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    let tail = trim(&text[start..]);
    if !tail.is_empty() {
        out.push(tail);
    }
    out.into_iter()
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

pub(crate) fn sanitize_inline_header(text: &str) -> Cow<'_, str> {
    if !text.contains(['\r', '\n', '\0']) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
            .collect(),
    )
}

pub fn sender_preview(email: &str, name: &str) -> String {
    let clean_email = sanitize_inline_header(email);
    let clean_name = sanitize_inline_header(name);
    if clean_name.is_empty() {
        clean_email.into_owned()
    } else {
        format!("{clean_name} <{clean_email}>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn r4_angled_and_compose_parts_track_quotes_escapes_and_last_outer_angle() {
        assert_eq!(
            angled("\"Bob <evil@attacker.test>\" <real@victim.test>"),
            Some("real@victim.test")
        );
        assert_eq!(
            address("\"Bob <evil@attacker.test>\" <real@victim.test>"),
            "real@victim.test"
        );
        assert_eq!(
            angled("\"Bob \\\"<evil@attacker.test>\\\"\" <real@victim.test>"),
            Some("real@victim.test")
        );
        assert_eq!(
            address("\"Bob \\\"<evil@attacker.test>\\\"\" <real@victim.test>"),
            "real@victim.test"
        );
        assert_eq!(
            angled("Alice <first@a.test> <second@b.test>"),
            Some("second@b.test")
        );
        assert_eq!(
            address("Alice <first@a.test> <second@b.test>"),
            "second@b.test"
        );
        assert_eq!(
            addresses(&json!(
                "\"Alice, \\\"Jr.\" <alice@a.test>, \"Bob; <x@y.test>\" <bob@b.test>"
            )),
            vec!["alice@a.test".to_string(), "bob@b.test".to_string()]
        );
        assert_eq!(address("\"Alice\" <a@b.test> trailing"), "");
        assert_eq!(address("a@b.test, c@d.test"), "");
        assert_eq!(address("\"<only-quoted@a.test>\""), "");
    }
}
