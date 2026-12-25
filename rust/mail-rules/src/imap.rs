//! Ordered action planning for IMAP inbox messages.

use crate::js;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step<'a> {
    pub uid: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<&'a Value>,
    pub mark_read: bool,
    pub star: bool,
    pub archive: bool,
    pub trash: bool,
    pub move_to_id: Value,
}

fn text_of(value: &Value) -> String {
    fn joined(items: &[Value]) -> String {
        items
            .iter()
            .map(js::string_or_empty)
            .collect::<Vec<_>>()
            .join(" ")
    }
    if let Value::Array(items) = value {
        return joined(items);
    }
    let raw = js::string_or_empty(value);
    if raw.starts_with('[') {
        if let Ok(Value::Array(items)) = serde_json::from_str(&raw) {
            return joined(&items);
        }
    }
    raw
}

fn first_non_empty(values: &[&Value]) -> String {
    for val in values {
        let s = text_of(val);
        if !s.trim().is_empty() {
            return s;
        }
    }
    String::new()
}

pub(crate) fn extract_bare_email(raw: &str) -> Option<String> {
    crate::rules_store::normalize_block_sender_email(raw).ok()
}

struct Message<'a> {
    row: &'a Value,
    fields: [std::cell::OnceCell<String>; 4],
    bare_from: std::cell::OnceCell<Option<String>>,
    attachment: bool,
}

impl<'a> Message<'a> {
    fn new(row: &'a Value) -> Self {
        Self {
            row,
            fields: Default::default(),
            bare_from: std::cell::OnceCell::new(),
            attachment: row["hasAttachments"].as_bool() == Some(true)
                || is_one(&row["hasAttachments"])
                || is_one(&row["has_attachments"]),
        }
    }

    fn bare_from(&self) -> Option<&str> {
        self.bare_from
            .get_or_init(|| {
                [
                    &self.row["fromAddress"],
                    &self.row["from_address"],
                    &self.row["from"],
                    &self.row["from_addr"],
                ]
                .into_iter()
                .find_map(|v| extract_bare_email(&text_of(v)))
            })
            .as_deref()
    }

    fn field(&self, index: usize) -> &str {
        let row = self.row;
        self.fields[index].get_or_init(|| {
            let value = match index {
                0 => {
                    let from_part = first_non_empty(&[&row["from"], &row["from_addr"]]);
                    let addr_part = first_non_empty(&[&row["fromAddress"], &row["from_address"]]);
                    if from_part.is_empty() {
                        addr_part
                    } else if addr_part.is_empty() || from_part == addr_part {
                        from_part
                    } else {
                        format!("{from_part} {addr_part}")
                    }
                }
                1 => {
                    let to = row
                        .get("to")
                        .filter(|v| !v.is_null())
                        .unwrap_or(&row["to_json"]);
                    let cc = row
                        .get("cc")
                        .filter(|v| !v.is_null())
                        .unwrap_or(&row["cc_json"]);
                    format!("{} {}", text_of(to), text_of(cc))
                }
                2 => text_of(&row["subject"]),
                _ => {
                    let body = if js::truthy(&row["textBody"]) {
                        &row["textBody"]
                    } else {
                        &row["text_body"]
                    };
                    format!(
                        "{} {} {}",
                        text_of(&row["subject"]),
                        js::string_or_empty(&row["snippet"]),
                        text_of(body),
                    )
                }
            };
            value.to_lowercase()
        })
    }
}

fn is_one(value: &Value) -> bool {
    value.as_f64() == Some(1.0)
}

struct Conditions {
    needles: [String; 4],
    block_sender_addr: Option<String>,
    attachment: Option<bool>,
}

impl Conditions {
    fn new(rule: &Value) -> Self {
        let criteria = &rule["match"];
        let block_sender_addr = if rule["kind"].as_str() == Some("block_sender") {
            Some(extract_bare_email(&js::string_or_empty(&criteria["from"])).unwrap_or_default())
        } else {
            None
        };
        Self {
            needles: ["from", "to", "subject", "text"]
                .map(|key| js::string_or_empty(&criteria[key]).to_lowercase()),
            block_sender_addr,
            attachment: criteria["hasAttachment"].as_bool(),
        }
    }

    fn matches(&self, message: &Message<'_>) -> bool {
        if !self
            .attachment
            .is_none_or(|expected| expected == message.attachment)
        {
            return false;
        }
        if let Some(ref target) = self.block_sender_addr {
            if target.is_empty() {
                return false;
            }
            let Some(msg_addr) = message.bare_from() else {
                return false;
            };
            if !msg_addr.eq_ignore_ascii_case(target) {
                return false;
            }
            return self.needles[1..]
                .iter()
                .enumerate()
                .all(|(offset, needle)| {
                    needle.is_empty() || message.field(offset + 1).contains(needle)
                });
        }
        self.needles
            .iter()
            .enumerate()
            .all(|(index, needle)| needle.is_empty() || message.field(index).contains(needle))
    }
}

pub struct CompiledRule(Conditions);

impl CompiledRule {
    pub fn compile(rule: &Value) -> Self {
        Self(Conditions::new(rule))
    }

    pub fn matches_message(&self, message: &Value) -> bool {
        self.0.matches(&Message::new(message))
    }
}

pub fn matches(rule: &Value, message: &Value) -> bool {
    CompiledRule::compile(rule).matches_message(message)
}

pub fn plan_imap<'a>(rules: &'a Value, messages: &Value) -> Vec<Step<'a>> {
    let mut ordered: Vec<_> = rules
        .as_array()
        .into_iter()
        .flatten()
        .filter(|rule| rule["enabled"] == true || is_one(&rule["enabled"]))
        .map(|rule| {
            (
                js::number_or_zero(&rule["position"]),
                js::number_or_zero(&rule["sinceUid"]),
                rule,
                Conditions::new(rule),
            )
        })
        .collect();
    ordered.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut steps = Vec::new();
    for row in messages.as_array().into_iter().flatten() {
        let uid = js::number_or_zero(&row["uid"]);
        if uid <= 0.0 {
            continue;
        }
        let message = Message::new(row);
        for (_, since, rule, conditions) in &ordered {
            if uid <= *since || !conditions.matches(&message) {
                continue;
            }
            let actions = &rule["actions"];
            let trash = actions["trash"] == true;
            let archive = actions["archive"] == true && !trash;
            let move_to_id = if js::truthy(&actions["trash"])
                || js::truthy(&actions["archive"])
                || !js::truthy(&actions["moveToId"])
            {
                Value::String(String::new())
            } else {
                actions["moveToId"].clone()
            };
            let leaves_inbox = trash || archive || js::truthy(&move_to_id);
            steps.push(Step {
                uid,
                rule_id: rule.get("id"),
                mark_read: actions["markRead"] == true,
                star: actions["star"] == true,
                archive,
                trash,
                move_to_id,
            });
            if leaves_inbox || actions["stopProcessing"] != false {
                break;
            }
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn block_sender_matches_exact_bare_email_and_ignores_substring_collisions() {
        let rules = json!([
            {
                "id": "blk-hr",
                "kind": "block_sender",
                "enabled": true,
                "position": 1,
                "sinceUid": 10,
                "match": { "from": "hr@example.com" },
                "actions": { "markRead": true, "moveToId": "Junk", "stopProcessing": true }
            },
            {
                "id": "gen-hr",
                "kind": "general",
                "enabled": true,
                "position": 2,
                "sinceUid": 10,
                "match": { "from": "hr@example.com" },
                "actions": { "markRead": false, "moveToId": "Review", "stopProcessing": true }
            }
        ]);
        let messages = json!([
            { "uid": 11, "from": "HR Dept <HR@example.com>" },
            { "uid": 12, "from": "Recruiting <no-hr@example.com>" },
            { "uid": 13, "from": "HR <hr@example.com.evil.test>" },
            { "uid": 14, "from": "Display Only", "fromAddress": "HR@Example.COM" }
        ]);

        let steps = plan_imap(&rules, &messages);
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0].uid, 11.0);
        assert_eq!(steps[0].rule_id.and_then(Value::as_str), Some("blk-hr"));
        assert_eq!(steps[0].move_to_id, json!("Junk"));
        assert_eq!(steps[1].uid, 12.0);
        assert_eq!(steps[1].rule_id.and_then(Value::as_str), Some("gen-hr"));
        assert_eq!(steps[1].move_to_id, json!("Review"));
        assert_eq!(steps[2].uid, 13.0);
        assert_eq!(steps[2].rule_id.and_then(Value::as_str), Some("gen-hr"));
        assert_eq!(steps[2].move_to_id, json!("Review"));
        assert_eq!(steps[3].uid, 14.0);
        assert_eq!(steps[3].rule_id.and_then(Value::as_str), Some("blk-hr"));
        assert_eq!(steps[3].move_to_id, json!("Junk"));
    }

    #[test]
    fn malformed_block_sender_rule_never_matches_all_messages() {
        let rules = json!([
            {
                "id": "blk-empty",
                "kind": "block_sender",
                "enabled": true,
                "position": 1,
                "sinceUid": 0,
                "match": { "from": "" },
                "actions": { "trash": true }
            },
            {
                "id": "blk-bad",
                "kind": "block_sender",
                "enabled": true,
                "position": 2,
                "sinceUid": 0,
                "match": { "from": "not-an-email" },
                "actions": { "trash": true }
            }
        ]);
        let messages = json!([
            { "uid": 1, "from": "anyone@example.com" }
        ]);
        assert!(plan_imap(&rules, &messages).is_empty());
    }

    #[test]
    fn general_rule_field_zero_reads_from_address_variants() {
        let rules = json!([
            {
                "id": "gen-addr",
                "kind": "general",
                "enabled": true,
                "position": 1,
                "sinceUid": 0,
                "match": { "from": "billing@example.com" },
                "actions": { "moveToId": "Invoices", "stopProcessing": true }
            }
        ]);
        let messages = json!([
            { "uid": 1, "fromAddress": "Billing@Example.com" },
            { "uid": 2, "from_address": "billing@example.com" },
            { "uid": 3, "from": "Display Only", "fromAddress": "billing@example.com" },
            { "uid": 4, "from": "Display Only", "fromAddress": "other@example.com" }
        ]);
        let steps = plan_imap(&rules, &messages);
        let matched_uids: Vec<f64> = steps.iter().map(|s| s.uid).collect();
        assert_eq!(matched_uids, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn move_archive_or_trash_stops_further_rules_even_when_stop_processing_false() {
        let rules = json!([
            {
                "id": "r-mark-only",
                "enabled": true,
                "position": 1,
                "sinceUid": 0,
                "match": { "from": "news@example.com" },
                "actions": { "markRead": true, "stopProcessing": false }
            },
            {
                "id": "r-archive",
                "enabled": true,
                "position": 2,
                "sinceUid": 0,
                "match": { "subject": "Digest" },
                "actions": { "archive": true, "stopProcessing": false }
            },
            {
                "id": "r-after-archive",
                "enabled": true,
                "position": 3,
                "sinceUid": 0,
                "match": { "to": "team@example.com" },
                "actions": { "star": true, "moveToId": "Reading", "stopProcessing": false }
            },
            {
                "id": "r-move",
                "enabled": true,
                "position": 4,
                "sinceUid": 0,
                "match": { "from": "alerts@example.com" },
                "actions": { "moveToId": "Alerts", "stopProcessing": false }
            },
            {
                "id": "r-trash",
                "enabled": true,
                "position": 5,
                "sinceUid": 0,
                "match": { "from": "spam@example.com" },
                "actions": { "trash": true, "stopProcessing": false }
            },
            {
                "id": "r-catchall",
                "enabled": true,
                "position": 6,
                "sinceUid": 0,
                "match": { "subject": "Item" },
                "actions": { "star": true, "stopProcessing": false }
            }
        ]);
        let messages = json!([
            {
                "uid": 10,
                "from": "news@example.com",
                "subject": "Weekly Digest Item",
                "to_json": "[]",
                "cc_json": "[\"team@example.com\"]"
            },
            {
                "uid": 11,
                "from": "alerts@example.com",
                "subject": "Alert Item"
            },
            {
                "uid": 12,
                "from": "spam@example.com",
                "subject": "Spam Item"
            }
        ]);

        let steps = plan_imap(&rules, &messages);
        // UID 10 runs non-moving r-mark-only then r-archive and stops before r-after-archive/r-catchall.
        // UID 11 stops after r-move; UID 12 stops after r-trash.
        let pairs: Vec<(f64, Option<&str>)> = steps
            .iter()
            .map(|s| (s.uid, s.rule_id.and_then(Value::as_str)))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (10.0, Some("r-mark-only")),
                (10.0, Some("r-archive")),
                (11.0, Some("r-move")),
                (12.0, Some("r-trash")),
            ]
        );
    }

    #[test]
    fn w14_block_sender_rejects_spoofed_and_multi_author_and_falls_back_with_comments() {
        let rules = json!([
            {
                "id": "blk-scammer",
                "kind": "block_sender",
                "enabled": true,
                "position": 1,
                "sinceUid": 0,
                "match": { "from": "scammer@evil.example" },
                "actions": { "trash": true, "stopProcessing": true }
            }
        ]);
        let messages = json!([
            { "uid": 1, "from": "<ceo@example.com>, <scammer@evil.example>" },
            { "uid": 2, "from": "ceo@example.com <scammer@evil.example>" },
            { "uid": 3, "from": "\"unterminated <scammer@evil.example>" },
            { "uid": 4, "from": "scammer@evil.example (unbalanced" },
            { "uid": 10, "fromAddress": "undisclosed", "from": "Scammer <scammer@evil.example>" },
            { "uid": 11, "from": "scammer@evil.example (Promo)" },
            { "uid": 12, "from": "\"Promo\" <scammer@evil.example> (Mailer)" },
            { "uid": 13, "from": "\"ceo@example.com\" <scammer@evil.example> (Nested (Comment) \\) ok)" }
        ]);

        let steps = plan_imap(&rules, &messages);
        let matched_uids: Vec<f64> = steps.iter().map(|s| s.uid).collect();
        assert_eq!(matched_uids, vec![10.0, 11.0, 12.0, 13.0]);
    }

    #[test]
    fn w14_field_concatenation_does_not_reparse_json_arrays() {
        let msg_row = json!({
            "uid": 1,
            "to": "[\"alpha\",",
            "cc": "\"beta\"]",
            "subject": "[\"part1\",",
            "snippet": "",
            "textBody": "\"part2\"]"
        });
        let msg = Message::new(&msg_row);
        assert!(msg.field(1).contains("[\"alpha\","), "field(1)={}", msg.field(1));
        assert!(msg.field(3).contains("[\"part1\","), "field(3)={}", msg.field(3));
    }
}
