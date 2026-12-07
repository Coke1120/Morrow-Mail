use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CHANNEL: &str = "reader:privateChecklist";
pub const MAX_ITEMS: usize = 32;
pub const MAX_TEXT_CHARS: usize = 512;
pub const UNAVAILABLE: &str = "This message is no longer available for a private checklist.";

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub id: String,
    pub text: String,
    pub done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecklistAction {
    List,
    Add { text: String },
    Set { id: String, done: bool },
    Remove { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistSource<'a> {
    pub account_id: &'a str,
    pub message_id: &'a str,
    pub body_epoch: Option<i64>,
    pub current_epoch: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistTarget<'a> {
    pub row_account_id: Option<&'a str>,
    pub account_exists: bool,
    pub is_draft: bool,
    pub draft_pending: bool,
    pub body_complete: bool,
}

pub fn source_eligible(source: &ChecklistSource<'_>, target: &ChecklistTarget<'_>) -> bool {
    !source.account_id.is_empty()
        && !source.message_id.is_empty()
        && source.body_epoch == Some(source.current_epoch)
        && target.row_account_id == Some(source.account_id)
        && target.account_exists
        && !target.is_draft
        && !target.draft_pending
        && target.body_complete
}

pub fn parse_action(params: &Value) -> Result<ChecklistAction, &'static str> {
    let Some(action) = params.get("action").and_then(Value::as_str) else {
        return Err("Unsupported private checklist action.");
    };
    match action {
        "list" => Ok(ChecklistAction::List),
        "add" => {
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .map(crate::trim)
                .unwrap_or_default();
            if text.is_empty()
                || text.encode_utf16().count() > MAX_TEXT_CHARS
                || text.chars().any(|ch| {
                    matches!(
                        ch,
                        '\u{0000}'..='\u{0008}'
                            | '\u{000b}'
                            | '\u{000c}'
                            | '\u{000e}'..='\u{001f}'
                            | '\u{007f}'
                    )
                })
            {
                return Err("Select visible message text of 1–512 characters.");
            }
            Ok(ChecklistAction::Add {
                text: text.to_owned(),
            })
        }
        "set" => {
            let Some(done) = params.get("done").and_then(Value::as_bool) else {
                return Err("Unsupported private checklist action.");
            };
            let Some(id) = params
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| UUID_RE.is_match(id))
            else {
                return Err("Unsupported private checklist action.");
            };
            Ok(ChecklistAction::Set {
                id: id.to_owned(),
                done,
            })
        }
        "remove" => {
            let Some(id) = params
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| UUID_RE.is_match(id))
            else {
                return Err("Unsupported private checklist action.");
            };
            Ok(ChecklistAction::Remove { id: id.to_owned() })
        }
        _ => Err("Unsupported private checklist action."),
    }
}

pub fn apply_action<F>(
    mut items: Vec<ChecklistItem>,
    action: ChecklistAction,
    new_id: F,
) -> Result<Vec<ChecklistItem>, &'static str>
where
    F: FnOnce() -> String,
{
    match action {
        ChecklistAction::List => Ok(items),
        ChecklistAction::Add { text } => {
            if items.iter().any(|item| item.text == text) {
                return Ok(items);
            }
            if items.len() >= MAX_ITEMS {
                return Err("This checklist has 32 items. Remove an item before adding another.");
            }
            items.push(ChecklistItem {
                id: new_id(),
                text,
                done: false,
            });
            Ok(items)
        }
        ChecklistAction::Set { id, done } => {
            for item in &mut items {
                if item.id == id {
                    item.done = done;
                }
            }
            Ok(items)
        }
        ChecklistAction::Remove { id } => {
            items.retain(|item| item.id != id);
            Ok(items)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn enforces_limit_dedup_and_validates_uuids() {
        let items: Vec<_> = (0..MAX_ITEMS)
            .map(|i| ChecklistItem {
                id: format!("00000000-0000-0000-0000-{i:012}"),
                text: format!("item {i}"),
                done: false,
            })
            .collect();
        let dup = apply_action(
            items.clone(),
            parse_action(&json!({ "action": "add", "text": "item 0" })).unwrap(),
            || "ignored".into(),
        )
        .unwrap();
        assert_eq!(dup.len(), MAX_ITEMS);
        let full = apply_action(
            items,
            parse_action(&json!({ "action": "add", "text": "extra" })).unwrap(),
            || "ignored".into(),
        );
        assert_eq!(
            full,
            Err("This checklist has 32 items. Remove an item before adding another.")
        );
        assert_eq!(
            parse_action(&json!({ "action": "set", "id": "not-uuid", "done": true })),
            Err("Unsupported private checklist action.")
        );
    }
}
