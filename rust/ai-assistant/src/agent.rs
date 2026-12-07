use serde_json::{json, Value};
use std::collections::BTreeMap;

fn clipped(value: &Value, limit: usize) -> &str {
    let text = value.as_str().unwrap_or_default().trim();
    let mut remaining = limit;
    for (index, character) in text.char_indices() {
        let Some(next) = remaining.checked_sub(character.len_utf16()) else {
            return &text[..index];
        };
        remaining = next;
    }
    text
}

fn fallback<'a>(value: &'a str, default: &'a str) -> &'a str {
    if value.is_empty() {
        default
    } else {
        value
    }
}

fn rows(value: &Value, limit: usize) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten().take(limit)
}

/// Model fields must be strings. Account IDs always come from trusted mail context.
pub fn normalize_skill_result(
    source: &Value,
    skill_name: &str,
    allows_moves: bool,
    accounts: &BTreeMap<String, String>,
) -> Value {
    let sections: Vec<_> = rows(&source["sections"], 6)
        .map(|section| {
            let items: Vec<_> = rows(&section["items"], 8)
                .map(|item| clipped(item, 400))
                .filter(|item| !item.is_empty())
                .collect();
            json!({ "title": fallback(clipped(&section["title"], 80), "Notes"), "items": items })
        })
        .collect();

    let drafts: Vec<_> = rows(&source["drafts"], 3)
        .filter_map(|draft| {
            let id = clipped(&draft["messageId"], 120);
            let account = if id.is_empty() {
                ""
            } else {
                accounts.get(id)?.as_str()
            };
            let body = clipped(&draft["body"], 2000);
            (!body.is_empty()).then(|| {
                json!({
                    "messageId": id, "accountId": account, "body": body,
                    "to": clipped(&draft["to"], 200), "subject": clipped(&draft["subject"], 200)
                })
            })
        })
        .collect();

    let follow_ups: Vec<_> = rows(&source["followUps"], 4)
        .filter_map(|item| {
            let id = clipped(&item["messageId"], 120);
            let kind = item["kind"].as_str()?;
            let label = match kind {
                "draft" => "Review reply",
                "open" => "Open",
                "flag-attachment" => "Attachment",
                _ => return None,
            };
            accounts.contains_key(id).then(|| json!({
            "messageId": id, "kind": kind, "label": fallback(clipped(&item["label"], 80), label),
            "body": clipped(&item["body"], 2000)
        }))
        })
        .collect();

    let moves: Vec<_> = rows(&source["moves"], if allows_moves { 20 } else { 0 })
        .filter_map(|item| {
            let id = clipped(&item["messageId"], 120);
            let label = clipped(&item["labelName"], 80);
            (!label.is_empty() && accounts.contains_key(id)).then(|| {
                json!({
                    "messageId": id, "labelName": label, "reason": clipped(&item["reason"], 240)
                })
            })
        })
        .collect();

    json!({
        "title": fallback(clipped(&source["title"], 120), fallback(skill_name, "Skill")),
        "summary": fallback(clipped(&source["summary"], 600), "The model returned no summary."),
        "sections": sections, "drafts": drafts, "followUps": follow_ups, "moves": moves
    })
}
