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

struct Message<'a> {
    row: &'a Value,
    fields: [std::cell::OnceCell<String>; 4],
    attachment: bool,
}

impl<'a> Message<'a> {
    fn new(row: &'a Value) -> Self {
        Self {
            row,
            fields: Default::default(),
            attachment: row["hasAttachments"].as_bool() == Some(true)
                || is_one(&row["hasAttachments"])
                || is_one(&row["has_attachments"]),
        }
    }

    fn field(&self, index: usize) -> &str {
        let row = self.row;
        self.fields[index].get_or_init(|| {
            let value = match index {
                0 => text_of(if js::truthy(&row["from"]) {
                    &row["from"]
                } else {
                    &row["from_addr"]
                }),
                1 => {
                    let to = row
                        .get("to")
                        .filter(|v| !v.is_null())
                        .unwrap_or(&row["to_json"]);
                    let cc = row
                        .get("cc")
                        .filter(|v| !v.is_null())
                        .unwrap_or(&row["cc_json"]);
                    text_of(&Value::String(format!("{} {}", text_of(to), text_of(cc))))
                }
                2 => text_of(&row["subject"]),
                _ => {
                    let body = if js::truthy(&row["textBody"]) {
                        &row["textBody"]
                    } else {
                        &row["text_body"]
                    };
                    text_of(&Value::String(format!(
                        "{} {} {}",
                        js::string_or_empty(&row["subject"]),
                        js::string_or_empty(&row["snippet"]),
                        js::string_or_empty(body),
                    )))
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
    attachment: Option<bool>,
}

impl Conditions {
    fn new(rule: &Value) -> Self {
        let criteria = &rule["match"];
        Self {
            needles: ["from", "to", "subject", "text"]
                .map(|key| js::string_or_empty(&criteria[key]).to_lowercase()),
            attachment: criteria["hasAttachment"].as_bool(),
        }
    }

    fn matches(&self, message: &Message<'_>) -> bool {
        self.attachment
            .is_none_or(|expected| expected == message.attachment)
            && self
                .needles
                .iter()
                .enumerate()
                .all(|(index, needle)| needle.is_empty() || message.field(index).contains(needle))
    }
}

pub fn matches(rule: &Value, message: &Value) -> bool {
    Conditions::new(rule).matches(&Message::new(message))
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
    ordered.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .expect("numeric positions never contain NaN")
    });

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
            steps.push(Step {
                uid,
                rule_id: rule.get("id"),
                mark_read: actions["markRead"] == true,
                star: actions["star"] == true,
                archive,
                trash,
                move_to_id,
            });
            if actions["stopProcessing"] != false {
                break;
            }
        }
    }
    steps
}
