use std::{borrow::Cow, collections::HashSet, sync::LazyLock};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::trim;

const COLUMNS: [&str; 6] = ["star", "date", "recipient", "sender", "subject", "location"];
const WIDTHS: [(f64, f64); 6] = [
    (32.0, 120.0),
    (80.0, 360.0),
    (100.0, 640.0),
    (100.0, 640.0),
    (140.0, 1200.0),
    (100.0, 640.0),
];
static CHANGELOG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$").unwrap());

pub fn defaults() -> Value {
    json!({
        "theme": "light",
        "accent": "#193C34",
        "timeFormat": "system",
        "dateFormat": "system",
        "translateTargetLanguage": "zh-Hant",
        "conversationView": true,
        "remoteImages": true,
        "undoSendDelaySeconds": 30,
        "snooze": false,
        "aiWriteAutoOpenOnReply": true,
        "markReadCompletesAgentTodos": false,
        "showFolderChips": true,
        "sidebarGmailFoldersExpanded": true,
        "sidebarOutlookFoldersExpanded": false,
        "sidebarCollapsedFolders": {},
        "sidebarAccountFoldersExpanded": {},
        "composeQuoteWidth": 420,
        "brainCompose": { "ccByDomain": {}, "bccByDomain": {}, "accounts": {} },
        "brainRefreshCadence": "daily",
        "syncHorizonDays": 0,
        "compactMessageList": true,
        "mailNotificationsEnabled": true,
        "mailNotificationPreview": "hidden",
        "defaultScheduleDelayMinutes": 0,
        "layoutPanes": { "folders": 260, "list": 360, "reading": 0 },
        "mailView": { "layout": "right", "listHeight": 320 },
        "changelogSeen": "",
        "onboarding": null,
        "mailColumnOrder": &COLUMNS[..5],
        "mailHiddenColumns": [],
        "mailColumnWidths": {}
    })
}

/// None represents a missing file. The caller propagates other I/O errors.
pub fn recover(contents: Option<&str>) -> Value {
    let mut settings = defaults();
    let Some(contents) = contents else {
        return settings;
    };
    let Ok(Value::Object(saved)) = serde_json::from_slice(&normalize_utf16(contents.as_bytes()))
    else {
        settings["brainRefreshCadence"] = json!("manual");
        return settings;
    };
    for (key, default) in settings.as_object_mut().unwrap() {
        if let Some(value) = saved.get(key) {
            if let Some(value) = normalize(key, value, default) {
                *default = value;
            }
        }
    }
    if settings["accent"] == "#7C3AED" {
        settings["accent"] = json!("#193C34");
    }
    settings
}

// Node's JSON.stringify can persist lone UTF-16 units that serde_json rejects.
fn normalize_utf16(json: &[u8]) -> Cow<'_, [u8]> {
    fn code_unit(at: &[u8]) -> Option<u16> {
        let hex = at.strip_prefix(br"\u")?.get(..4)?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    }

    let mut index = 0;
    let mut fixed: Option<Vec<u8>> = None;
    while let Some(slash) = json[index..].iter().position(|byte| *byte == b'\\') {
        index += slash;
        match code_unit(&json[index..]) {
            Some(0xd800..=0xdbff)
                if matches!(code_unit(&json[index + 6..]), Some(0xdc00..=0xdfff)) =>
            {
                index += 12;
            }
            Some(0xd800..=0xdfff) => {
                fixed.get_or_insert_with(|| json.to_vec())[index..index + 6]
                    .copy_from_slice(br"\ufffd");
                index += 6;
            }
            _ => index = (index + 2).min(json.len()),
        }
    }
    fixed.map_or(Cow::Borrowed(json), Cow::Owned)
}

fn integer(value: &Value, min: f64, max: f64) -> bool {
    value
        .as_f64()
        .is_some_and(|n| n.fract() == 0.0 && (min..=max).contains(&n))
}

fn allowed(value: &Value, options: &[&str]) -> bool {
    value.as_str().is_some_and(|text| options.contains(&text))
}

fn normalize(key: &str, value: &Value, default: &Value) -> Option<Value> {
    let text = value.as_str().map(trim).unwrap_or_default();
    let accepted = match key {
        "theme" => return match text.to_lowercase().as_str() {
            "light" => Some(json!("light")),
            "dark" => Some(json!("dark")),
            _ => None,
        },
        "accent" => return (text.len() == 7 && text.starts_with('#')
            && text.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit))
            .then(|| json!(text.to_ascii_uppercase())),
        "timeFormat" => return ["system", "12h", "24h"].contains(&text).then(|| json!(text)),
        "dateFormat" => return ["system", "dd/mm/yyyy", "dd/mmmm/yyyy", "mm/dd/yyyy", "yyyy-mm-dd", "d mmm yyyy"]
            .contains(&text).then(|| json!(text)),
        "translateTargetLanguage" => return morrow_compose_assist::translate::language(value.as_str(), true)
            .ok().map(|language| json!(language.code())),
        "brainCompose" => return morrow_compose_reply::identity::normalize_settings(value).ok(),
        "brainRefreshCadence" => return Some(if allowed(value, &["manual", "daily", "weekly"]) {
            value.clone()
        } else { json!("manual") }),
        "undoSendDelaySeconds" => integer(value, 0.0, 30.0),
        "composeQuoteWidth" => integer(value, 220.0, 720.0),
        "syncHorizonDays" => value.as_f64().is_some_and(|n| [0.0, 180.0, 365.0].contains(&n)),
        "defaultScheduleDelayMinutes" => integer(value, 0.0, 10080.0),
        "mailNotificationPreview" => allowed(value, &["hidden", "sender", "message"]),
        "changelogSeen" => return (text.len() <= 32 && CHANGELOG.is_match(text)).then(|| json!(text)),
        "layoutPanes" => return (integer(&value["folders"], 140.0, 1600.0)
            && integer(&value["list"], 200.0, 2000.0) && integer(&value["reading"], 0.0, 4000.0))
            .then(|| json!({ "folders": value["folders"], "list": value["list"], "reading": value["reading"] })),
        "mailView" => return (allowed(&value["layout"], &["right", "bottom", "window"])
            && integer(&value["listHeight"], 200.0, 1600.0))
            .then(|| json!({ "layout": value["layout"], "listHeight": value["listHeight"] })),
        "onboarding" => return (allowed(&value["status"], &["active", "later", "done", "existing"])
            && integer(&value["step"], 0.0, 5.0)).then(|| {
            let id = value["accountId"].as_str().unwrap_or_default();
            let units: Vec<_> = id.encode_utf16().take(256).collect();
            json!({ "status": value["status"], "step": value["step"], "accountId": String::from_utf16_lossy(&units) })
        }),
        "sidebarCollapsedFolders" => return Some(folders(value, false)),
        "sidebarAccountFoldersExpanded" => return Some(folders(value, true)),
        "mailColumnOrder" => {
            let mut seen = HashSet::new();
            let mut order: Vec<_> = value.as_array().into_iter().flatten()
                .filter_map(Value::as_str).filter(|key| COLUMNS.contains(key) && seen.insert(*key))
                .collect();
            if seen.insert("star") { order.insert(0, "star"); }
            order.extend(COLUMNS[..5].iter().copied().filter(|key| !seen.contains(key)));
            return Some(json!(order));
        }
        "mailHiddenColumns" => return Some(json!(COLUMNS.iter().copied().filter(|key| {
            *key != "subject" && value.as_array().is_some_and(|items| items.iter().any(|item| item == *key))
        }).collect::<Vec<_>>())),
        "mailColumnWidths" => return Some(Value::Object(COLUMNS.into_iter().zip(WIDTHS).filter_map(|(key, (min, max))| {
            let n = value[key].as_f64()?;
            Some((key.into(), json!(crate::round(n).clamp(min, max))))
        }).collect())),
        _ => default.is_boolean() && value.is_boolean(),
    };
    accepted.then(|| value.clone())
}

fn clean_id(id: &str, max: usize) -> Option<&str> {
    let id = trim(id);
    (!id.is_empty()
        && id.encode_utf16().count() <= max
        && !matches!(id, "__proto__" | "constructor" | "prototype"))
    .then_some(id)
}

fn folders(value: &Value, expansion: bool) -> Value {
    let mut output = Map::new();
    let Some(input) = value.as_object() else {
        return json!(output);
    };
    let mut keys: Vec<_> = input.keys().map(String::as_str).collect();
    // Object.keys visits array-index property names before the insertion-ordered keys.
    keys.sort_by_key(|key| {
        key.parse::<u32>()
            .ok()
            .filter(|n| n.to_string() == *key)
            .unwrap_or(u32::MAX)
    });
    if expansion {
        for key in &keys[keys.len().saturating_sub(80)..] {
            if let Some(id) = clean_id(key, 200).filter(|_| input[*key].is_boolean()) {
                output.insert(id.into(), input[*key].clone());
            }
        }
    } else {
        let mut seen = HashSet::new();
        keys.retain_mut(|key| {
            if let Some(id) = clean_id(key, 200).filter(|id| seen.insert(*id)) {
                *key = id;
                true
            } else {
                false
            }
        });
        for key in &keys[keys.len().saturating_sub(80)..] {
            let Some(items) = input.get(*key).and_then(Value::as_array) else {
                continue;
            };
            let mut seen = HashSet::new();
            let ids: Vec<_> = items
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|id| clean_id(id, 500))
                .filter(|id| seen.insert(*id))
                .collect();
            if !ids.is_empty() {
                output.insert((*key).into(), json!(ids[ids.len().saturating_sub(300)..]));
            }
        }
    }
    Value::Object(output)
}

#[cfg(test)]
mod tests {
    use super::recover;

    #[test]
    fn recovers_lone_surrogates_without_changing_pairs_or_literal_escapes() {
        let settings = recover(Some(
            r#"{"remoteImages":false,"onboarding":{"status":"active","step":4,"accountId":"\uD800\uD83D\uDE00\\uD800\uDC00"}}"#,
        ));
        assert_eq!(settings["remoteImages"], false);
        assert_eq!(settings["onboarding"]["accountId"], "�😀\\uD800�");
    }
}
