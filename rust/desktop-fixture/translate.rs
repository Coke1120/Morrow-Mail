use crate::templates::Desktop;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const OPEN_FAILED: &str = "That translation could not be opened.";

#[derive(Clone, Copy)]
pub enum TranslateOrigin {
    Producer,
    Translate(u64),
    Other,
}

#[derive(Default)]
pub struct TranslateWindows {
    next_id: u64,
    records: HashMap<u64, Record>,
    requests: HashMap<String, u64>,
}

struct Record {
    snapshot: Value,
    nodes: Vec<String>,
    texts: HashMap<String, String>,
    seed_order: bool,
}

pub fn reply_translate_boot(desktop: &mut Desktop, request: &Value) -> Value {
    match request["channel"].as_str() {
        Some("config:getTheme" | "morrow:configGetAccent") => desktop.reply(&request.to_string()),
        _ => json!({ "error": "Unsupported channel" }),
    }
}

impl TranslateWindows {
    pub fn reply(&mut self, origin: TranslateOrigin, request: &Value) -> Option<Value> {
        let payload = &request["payload"];
        Some(match request["channel"].as_str()? {
            "translate:open" if matches!(origin, TranslateOrigin::Producer) => self.open(payload),
            "translate:report" if matches!(origin, TranslateOrigin::Producer) => {
                self.report(payload)
            }
            "translate:open" | "translate:report" => json!({ "error": "Unsupported channel" }),
            "translate:pullSeed" => {
                let record = match origin {
                    TranslateOrigin::Translate(id) => self.records.get(&id),
                    _ => None,
                };
                json!({ "value": record.map(|record| &record.snapshot) })
            }
            _ => return None,
        })
    }

    fn open(&mut self, seed: &Value) -> Value {
        let req_id = token(&seed["reqId"]);
        let original = limit(
            seed["original"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .filter(|&ch| !ascii_control(ch) || matches!(ch, '\t' | '\n' | '\r')),
            2_000_000,
        );
        if req_id.is_none() || original.trim_matches(js_space).is_empty() {
            return json!({ "error": OPEN_FAILED });
        }
        let req_id = req_id.expect("validated request id");
        let mut seen = HashSet::new();
        let nodes: Vec<_> = seed["nodeIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(token)
            .filter(|id| seen.insert(*id))
            .take(5000)
            .map(str::to_owned)
            .collect();
        let subject = line(&seed["subject"], 180);
        let language = line(&seed["language"], 80);
        let heading = match (subject.is_empty(), language.is_empty()) {
            (true, true) => "Translation".to_owned(),
            (true, false) => format!("Translation — {language}"),
            (false, true) => subject.clone(),
            (false, false) => format!("{subject} — {language}"),
        };
        let title = format!("{} — Morrow Mail", limit(heading.chars(), 180));

        self.next_id += 1;
        let id = self.next_id;
        let previous = self.requests.insert(req_id.to_owned(), id);
        if let Some(previous) = previous {
            self.records.remove(&previous);
        }
        let snapshot = json!({
            "seq": 1, "reqId": req_id, "subject": subject, "language": language,
            "original": original, "translated": "", "error": "", "pending": true,
            "current": 0, "total": nodes.len(),
        });
        let seed_order = !nodes.is_empty();
        self.records.insert(
            id,
            Record {
                snapshot,
                nodes,
                texts: HashMap::new(),
                seed_order,
            },
        );
        json!({ "value": { "ok": true, "id": id }, "openTranslate": { "id": id, "title": title, "previous": previous } })
    }

    fn report(&mut self, event: &Value) -> Value {
        let mut reply = json!({ "value": { "success": true, "data": true } });
        let Some(id) = event["reqId"]
            .as_str()
            .and_then(|req_id| self.requests.get(req_id))
        else {
            return reply;
        };
        let record = self.records.get_mut(id).expect("live request");
        let snap = &mut record.snapshot;
        snap["seq"] = json!(snap["seq"].as_u64().expect("snapshot sequence") + 1);
        match event["type"].as_str() {
            Some("progress") => {
                for key in ["current", "total"] {
                    if event[key].is_number() {
                        snap[key] = event[key].clone();
                    }
                }
            }
            Some("node") => {
                let node = event["nodeId"].as_str().unwrap_or_default();
                let text = if event["status"] == "success" {
                    event["translatedText"].as_str().unwrap_or_default()
                } else {
                    ""
                };
                if !record.seed_order
                    && !record.texts.contains_key(node)
                    && record.nodes.len() < 5000
                {
                    record.nodes.push(node.to_owned());
                }
                if record.nodes.iter().any(|id| id == node) {
                    let used: usize = record
                        .texts
                        .iter()
                        .filter(|(id, _)| id.as_str() != node)
                        .map(|(_, value)| value.len())
                        .sum();
                    let mut end = text.len().min(8_000_000 - used);
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    record.texts.insert(node.to_owned(), text[..end].to_owned());
                    let ordered: Vec<_> = record
                        .nodes
                        .iter()
                        .filter_map(|id| record.texts.get(id))
                        .filter(|text| !text.is_empty())
                        .map(String::as_str)
                        .collect();
                    snap["translated"] = json!(limit(ordered.join("\n\n").chars(), 2_000_000));
                }
                if let Some(error) = event["error"]
                    .as_str()
                    .filter(|error| text.is_empty() && !error.is_empty())
                {
                    snap["error"] = json!(error);
                }
            }
            Some("error") => {
                snap["error"] = json!(event["message"]
                    .as_str()
                    .filter(|message| !message.is_empty())
                    .unwrap_or("Translation failed."));
                snap["pending"] = json!(false);
            }
            Some("done") => snap["pending"] = json!(false),
            _ => {}
        }
        reply["translateUpdate"] = json!({ "id": id, "snapshot": snap });
        reply
    }

    pub fn remove(&mut self, id: u64) {
        if let Some(record) = self.records.remove(&id) {
            self.requests
                .remove(record.snapshot["reqId"].as_str().expect("request id"));
        }
    }
}

fn js_space(ch: char) -> bool {
    matches!(ch, '\u{0009}'..='\u{000D}' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
        | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}')
}

fn ascii_control(ch: char) -> bool {
    ch <= '\u{001F}' || ch == '\u{007F}'
}

fn limit(chars: impl Iterator<Item = char>, max: usize) -> String {
    let mut count = 0;
    chars
        .take_while(|ch| {
            count += ch.len_utf16();
            count <= max
        })
        .collect()
}

fn line(value: &Value, max: usize) -> String {
    let text: String = value
        .as_str()
        .unwrap_or_default()
        .chars()
        .map(|ch| if ascii_control(ch) { ' ' } else { ch })
        .collect();
    limit(
        text.split(js_space)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .chars(),
        max,
    )
}

fn token(value: &Value) -> Option<&str> {
    let text = value.as_str()?.trim_matches(js_space);
    (!text.is_empty() && text.encode_utf16().count() <= 80 && !text.chars().any(ascii_control))
        .then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_and_closing_requests_discards_their_snapshots() {
        let mut windows = TranslateWindows::default();
        let seed = json!({
            "channel": "translate:open",
            "payload": { "reqId": "id", "original": "first" }
        });
        let pull = json!({ "channel": "translate:pullSeed" });
        let report = json!({
            "channel": "translate:report",
            "payload": { "reqId": "id", "type": "done" }
        });
        let first = windows.reply(TranslateOrigin::Producer, &seed).unwrap()["value"]["id"]
            .as_u64()
            .unwrap();
        let second = windows.reply(TranslateOrigin::Producer, &seed).unwrap()["value"]["id"]
            .as_u64()
            .unwrap();

        windows.remove(first);
        assert_eq!(
            windows.reply(TranslateOrigin::Translate(first), &pull),
            Some(json!({ "value": null }))
        );
        let update = windows.reply(TranslateOrigin::Producer, &report).unwrap();
        assert_eq!(update["translateUpdate"]["id"], second);
        assert_eq!(update["translateUpdate"]["snapshot"]["pending"], false);
        windows.remove(second);
        assert_eq!(
            windows.reply(TranslateOrigin::Producer, &report),
            Some(json!({ "value": { "success": true, "data": true } }))
        );
    }
}
