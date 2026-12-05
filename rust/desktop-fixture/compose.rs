use serde_json::{json, Value};
use std::collections::HashMap;

// An 8M UTF-16 JSON seed fits in 32 MB even inside the native IPC envelope.
pub const MAX_COMPOSE_BYTES: usize = 32_000_000;
const MAX_SEED_CHARS: usize = 8_000_000;

#[derive(Clone, Copy)]
pub enum Origin {
    Main,
    Reader,
    Compose(u64),
}

#[derive(Default)]
pub struct ComposeWindows {
    next_id: u64,
    seeds: HashMap<u64, Value>,
}

impl ComposeWindows {
    pub fn reply(&mut self, from: Origin, request: &Value) -> Option<Value> {
        let payload = &request["payload"];
        let id = match from {
            Origin::Compose(id) if self.seeds.contains_key(&id) => Some(id),
            _ => None,
        };
        Some(match request["channel"].as_str()? {
            "compose:open" if matches!(from, Origin::Main | Origin::Reader) || id.is_some() => {
                self.open(payload)
            }
            "compose:open" => json!({ "error": "Unsupported channel" }),
            "compose:pullSeed" => json!({ "value": id.and_then(|id| self.seeds.get(&id)) }),
            "compose:setTitle" => match id {
                Some(_) => json!({ "value": true, "composeTitle": title(payload) }),
                None => json!({ "value": false }),
            },
            "compose:allowClose" => json!({ "value": null, "closeCompose": id }),
            _ => return None,
        })
    }

    fn open(&mut self, payload: &Value) -> Value {
        let mut seed = match payload {
            Value::Null => json!({}),
            Value::Object(_) => payload.clone(),
            _ => return json!({ "error": "Compose could not be opened." }),
        };
        if seed.to_string().encode_utf16().count() > MAX_SEED_CHARS {
            return json!({ "error": "That message is too large to open in a compose window." });
        }
        // The fixture has no authority to resume a saved draft.
        seed.as_object_mut()
            .expect("object seed")
            .remove("draftBodyEpoch");
        self.next_id += 1;
        let id = self.next_id;
        let open = json!({ "id": id, "title": title(&seed["title"]) });
        self.seeds.insert(id, seed);
        json!({ "value": { "ok": true, "id": id }, "openCompose": open })
    }

    pub fn remove(&mut self, id: u64) {
        self.seeds.remove(&id);
    }
}

fn title(value: &Value) -> String {
    let raw = value
        .as_str()
        .unwrap_or_default()
        .trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    let raw = if raw.is_empty() { "New message" } else { raw };
    let units: Vec<_> = raw.encode_utf16().take(180).collect();
    format!("{} — Morrow Mail", String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_and_close_acknowledgements_belong_to_each_window() {
        let mut windows = ComposeWindows::default();
        let mut open = json!({ "channel": "compose:open", "payload": {
            "title": "  Reply 🌱  ", "body": "original", "draftBodyEpoch": 5
        }});
        let first = windows.reply(Origin::Main, &open).unwrap();
        open["payload"]["body"] = json!("second");
        let second = windows.reply(Origin::Reader, &open).unwrap();
        let first_id = first["value"]["id"].as_u64().unwrap();
        let second_id = second["value"]["id"].as_u64().unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(first["openCompose"]["title"], "Reply 🌱 — Morrow Mail");

        let pull = json!({"channel": "compose:pullSeed"});
        assert!(windows.reply(Origin::Main, &pull).unwrap()["value"].is_null());
        assert!(windows.reply(Origin::Reader, &pull).unwrap()["value"].is_null());
        let mut first_seed = windows.reply(Origin::Compose(first_id), &pull).unwrap();
        assert_eq!(first_seed["value"]["body"], "original");
        assert!(first_seed["value"].get("draftBodyEpoch").is_none());
        first_seed["value"]["body"] = json!("changed");
        assert_eq!(
            windows.reply(Origin::Compose(first_id), &pull).unwrap()["value"]["body"],
            "original"
        );
        assert_eq!(
            windows.reply(Origin::Compose(second_id), &pull).unwrap()["value"]["body"],
            "second"
        );

        let allow = json!({"channel": "compose:allowClose"});
        assert!(windows.reply(Origin::Main, &allow).unwrap()["closeCompose"].is_null());
        assert_eq!(
            windows.reply(Origin::Compose(first_id), &allow).unwrap()["closeCompose"],
            first_id
        );
        windows.remove(first_id);
        assert!(windows.reply(Origin::Compose(first_id), &pull).unwrap()["value"].is_null());
        assert_eq!(
            windows.reply(Origin::Compose(second_id), &allow).unwrap()["closeCompose"],
            second_id
        );
    }

    #[test]
    fn invalid_seeds_and_non_string_titles_match_the_compose_contract() {
        let mut windows = ComposeWindows::default();
        let invalid = json!({"channel": "compose:open", "payload": []});
        assert_eq!(
            windows.reply(Origin::Main, &invalid).unwrap()["error"],
            "Compose could not be opened."
        );
        let huge = json!({"channel": "compose:open", "payload": {"body": "🌱".repeat(4_000_000)}});
        assert_eq!(
            windows.reply(Origin::Main, &huge).unwrap()["error"],
            "That message is too large to open in a compose window."
        );
        let ready = windows
            .reply(Origin::Main, &json!({"channel": "compose:open"}))
            .unwrap();
        let id = ready["value"]["id"].as_u64().unwrap();
        let request = json!({"channel": "compose:setTitle", "payload": {"title": "ignored"}});
        assert_eq!(
            windows.reply(Origin::Main, &request).unwrap()["value"],
            false
        );
        assert_eq!(
            windows.reply(Origin::Compose(id), &request).unwrap()["composeTitle"],
            "New message — Morrow Mail"
        );
        assert_eq!(
            title(&json!("🌱".repeat(91))),
            format!("{} — Morrow Mail", "🌱".repeat(90))
        );
    }
}
