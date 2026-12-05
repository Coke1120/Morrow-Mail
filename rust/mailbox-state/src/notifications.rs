use crate::js_space;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const RECENT_MS: f64 = 300_000.0;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Admission {
    pub enabled: bool,
    pub account_current: bool,
    pub started_at: f64,
    pub settings_boundary: f64,
    pub account_boundary: f64,
    pub history_before: f64,
    pub now: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Arrival {
    pub message_id: String,
    pub identity: String,
    pub received_at: Option<f64>,
    pub known: bool,
    pub same_account: bool,
    pub inbox: bool,
    pub draft: bool,
    pub draft_pending: bool,
    pub unread: bool,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.encode_utf16().count() <= 512
        && !id.bytes().any(|byte| byte < 32 || byte == 127)
}

/// The host persists identity reservations before passing them to native
/// delivery, including when the OS applies Do Not Disturb.
pub fn reserve(batch: &[Arrival], gate: &Admission) -> Vec<usize> {
    let mut reserved = HashSet::new();
    batch
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let time = row.received_at?;
            (gate.enabled
                && gate.account_current
                && time.is_finite()
                && time
                    >= gate
                        .started_at
                        .max(gate.settings_boundary)
                        .max(gate.account_boundary)
                        .max(gate.now - RECENT_MS)
                && time > gate.history_before
                && time <= gate.now + 60_000.0
                && valid_id(&row.message_id)
                && valid_id(&row.identity)
                && !row.known
                && row.same_account
                && row.inbox
                && !row.draft
                && !row.draft_pending
                && row.unread
                && reserved.insert(&row.identity))
            .then_some(index)
        })
        .collect()
}

#[derive(Deserialize)]
pub struct Entry {
    pub account_id: String,
    pub received_at: f64,
    /// The host re-resolved the same-account message to an unread inbox row.
    pub live: bool,
    pub sender: String,
    pub subject: String,
    pub snippet: String,
}

#[derive(Serialize)]
pub struct Notice {
    pub selected: usize,
    pub title: String,
    pub body: String,
    pub silent: bool,
    pub urgency: &'static str,
    #[serde(rename = "timeoutType")]
    pub timeout_type: &'static str,
}

fn bidi_control(ch: char) -> bool {
    matches!(ch, '\u{61c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn text(mut input: &str, bytes: usize) -> String {
    let mut plain = String::new();
    while let Some((prefix, rest)) = input.split_once('<') {
        let Some((_, tail)) = rest.split_once('>') else {
            break;
        };
        plain.push_str(prefix);
        input = tail;
    }
    plain.push_str(input);
    let cleaned: String = plain
        .chars()
        .map(|ch| {
            if ch.is_control() || bidi_control(ch) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let mut plain = cleaned
        .split(js_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if plain.len() > bytes {
        let mut end = bytes;
        while !plain.is_char_boundary(end) {
            end -= 1;
        }
        plain.truncate(end);
    }
    plain
}

pub fn summarize(
    batch: &[Entry],
    now: f64,
    enabled: bool,
    supported: bool,
    preview: &str,
) -> Option<Notice> {
    if !enabled || !supported {
        return None;
    }
    let live: Vec<_> = batch
        .iter()
        .enumerate()
        .filter(|(_, row)| row.live && row.received_at >= now - RECENT_MS)
        .collect();
    let (selected, row) = live
        .iter()
        .rev()
        .copied()
        .max_by(|(_, a), (_, b)| a.received_at.total_cmp(&b.received_at))?;
    let mut title = "Morrow Mail".into();
    let body = if live.len() == 1 {
        match preview {
            "sender" => {
                let sender = text(&row.sender, 150);
                let sender = if sender.is_empty() {
                    "a sender"
                } else {
                    &sender
                };
                format!("New email from {sender}.")
            }
            "message" => {
                let sender = text(&row.sender, 70);
                title = if sender.is_empty() {
                    "New email".into()
                } else {
                    sender
                };
                let subject = text(&row.subject, 90);
                let subject = if subject.is_empty() {
                    "(No subject)"
                } else {
                    &subject
                };
                let snippet = text(&row.snippet, 70);
                if snippet.is_empty() {
                    subject.into()
                } else {
                    format!("{subject} — {snippet}")
                }
            }
            _ => "You have a new email.".into(),
        }
    } else {
        let accounts: HashSet<_> = live.iter().map(|(_, entry)| &entry.account_id).collect();
        if accounts.len() > 1 {
            format!(
                "{} new emails across {} mailboxes.",
                live.len(),
                accounts.len()
            )
        } else {
            format!("{} new emails.", live.len())
        }
    };
    Some(Notice {
        selected,
        title,
        body,
        silent: false,
        urgency: "normal",
        timeout_type: "default",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_limit_counts_utf16_and_preview_truncates_at_utf8_boundaries() {
        assert!(valid_id(&"🙂".repeat(256)));
        assert!(!valid_id(&"🙂".repeat(257)));
        assert!(!valid_id("bad\u{7f}id"));
        assert_eq!(text(" <hidden>\u{2066}é🙂 ", 5), "é");
        assert_eq!(text(" <hidden>\u{2066}é🙂 ", 6), "é🙂");
    }
}
