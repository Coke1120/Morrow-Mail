use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use serde_json::{json, Value};

use crate::{slice_utf16, trim, windows::number};

pub const CHANNELS: [&str; 3] = ["translate:open", "translate:pullSeed", "translate:report"];
pub const OPEN_FAILED: &str = "That translation could not be opened.";
pub const BODY_CAP: usize = 2_000_000;
pub const MAX_NODES: usize = 5_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslateSeed {
    pub req_id: String,
    pub subject: String,
    pub language: String,
    pub original: String,
    pub node_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslateBounds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
    pub min_width: f64,
    pub min_height: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateRecord {
    pub web_contents_id: u64,
    pub req_id: String,
    pub subject: String,
    pub language: String,
    pub original: String,
    pub node_ids: Vec<String>,
    pub texts: BTreeMap<String, String>,
    pub translated: String,
    pub error: String,
    pub pending: bool,
    pub current: i64,
    pub total: i64,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranslateUpdate {
    pub web_contents_id: u64,
    pub title: String,
    pub snapshot: Value,
}

pub fn clean_line(value: Option<&str>, max: usize) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let max = if max == 0 { 180 } else { max };
    let replaced: String = value
        .chars()
        .map(|ch| {
            if matches!(ch, '\u{0000}'..='\u{001f}' | '\u{007f}') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    slice_utf16(trim(&collapsed), max)
}

pub fn clean_token(value: Option<&str>, max: usize) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let text = trim(value);
    let limit = if max == 0 { 80 } else { max };
    if text.is_empty()
        || text.encode_utf16().count() > limit
        || text
            .chars()
            .any(|ch| matches!(ch, '\u{0000}'..='\u{001f}' | '\u{007f}'))
    {
        return String::new();
    }
    text.to_owned()
}

pub fn translate_window_title(subject: Option<&str>, language: Option<&str>) -> String {
    let subject_text = clean_line(subject, 180);
    let language_text = clean_line(language, 80);
    let core = if !subject_text.is_empty() && !language_text.is_empty() {
        format!("{subject_text} — {language_text}")
    } else if !subject_text.is_empty() {
        subject_text
    } else if !language_text.is_empty() {
        format!("Translation — {language_text}")
    } else {
        "Translation".to_owned()
    };
    format!("{} — Morrow Mail", slice_utf16(&core, 180))
}

pub fn sanitize_translate_seed(seed: &Value) -> Result<TranslateSeed, &'static str> {
    let Some(obj) = seed.as_object() else {
        return Err(OPEN_FAILED);
    };
    let req_id = clean_token(obj.get("reqId").and_then(Value::as_str), 80);
    let original = obj
        .get("original")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let filtered: String = original
        .chars()
        .filter(|ch| {
            !matches!(
                ch,
                '\u{0000}'..='\u{0008}' | '\u{000b}' | '\u{000c}' | '\u{000e}'..='\u{001f}' | '\u{007f}'
            )
        })
        .collect();
    let body = slice_utf16(&filtered, BODY_CAP);
    if req_id.is_empty() || trim(&body).is_empty() {
        return Err(OPEN_FAILED);
    }
    let mut node_ids = Vec::new();
    let mut seen = HashSet::new();
    if let Some(items) = obj.get("nodeIds").and_then(Value::as_array) {
        for item in items {
            let id = clean_token(item.as_str(), 80);
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            node_ids.push(id);
            if node_ids.len() >= MAX_NODES {
                break;
            }
        }
    }
    Ok(TranslateSeed {
        req_id,
        subject: clean_line(obj.get("subject").and_then(Value::as_str), 180),
        language: clean_line(obj.get("language").and_then(Value::as_str), 80),
        original: body,
        node_ids,
    })
}

pub fn translate_window_bounds(parent_bounds: Option<&Value>, index: f64) -> TranslateBounds {
    let safe = if index.is_finite() {
        index.max(0.0)
    } else {
        0.0
    };
    let shift = (safe % 6.0) * 28.0;
    let mut bounds = TranslateBounds {
        x: None,
        y: None,
        width: 1100.0,
        height: 760.0,
        min_width: 760.0,
        min_height: 480.0,
    };
    if let Some(parent) = parent_bounds.and_then(Value::as_object) {
        let px = parent.get("x").map(number).unwrap_or(f64::NAN);
        let py = parent.get("y").map(number).unwrap_or(f64::NAN);
        if px.is_finite() && py.is_finite() {
            bounds.x = Some(crate::round(px + 48.0 + shift));
            bounds.y = Some(crate::round(py + 48.0 + shift));
        }
    }
    bounds
}

impl TranslateRecord {
    pub fn from_seed(web_contents_id: u64, seed: TranslateSeed) -> Self {
        let total = seed.node_ids.len() as i64;
        Self {
            web_contents_id,
            req_id: seed.req_id,
            subject: seed.subject,
            language: seed.language,
            original: seed.original,
            node_ids: seed.node_ids,
            texts: BTreeMap::new(),
            translated: String::new(),
            error: String::new(),
            pending: true,
            current: 0,
            total,
            seq: 1,
        }
    }

    pub fn assemble_translation(&self) -> String {
        if !self.node_ids.is_empty() {
            self.node_ids
                .iter()
                .filter_map(|id| self.texts.get(id).filter(|t| !t.is_empty()).cloned())
                .collect::<Vec<_>>()
                .join("\n\n")
        } else {
            self.texts
                .values()
                .filter(|t| !t.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n")
        }
    }

    pub fn apply_event(&mut self, event: &Value) {
        if event.get("reqId").and_then(Value::as_str) != Some(self.req_id.as_str()) {
            return;
        }
        self.seq = self.seq.saturating_add(1);
        match event.get("type").and_then(Value::as_str) {
            Some("progress") => {
                if let Some(current) = event.get("current").and_then(Value::as_i64) {
                    self.current = current;
                }
                if let Some(total) = event.get("total").and_then(Value::as_i64) {
                    self.total = total;
                }
            }
            Some("node") => {
                let text = if event.get("status").and_then(Value::as_str) == Some("success") {
                    event
                        .get("translatedText")
                        .filter(|v| crate::truthy(v))
                        .map(crate::js_string)
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                if let Some(node_id) = event.get("nodeId").and_then(Value::as_str) {
                    self.texts.insert(node_id.to_owned(), text.clone());
                }
                self.translated = self.assemble_translation();
                if text.is_empty() {
                    if let Some(err) = event.get("error").filter(|v| crate::truthy(v)) {
                        self.error = crate::js_string(err);
                    }
                }
            }
            Some("error") => {
                self.error = event
                    .get("message")
                    .filter(|v| crate::truthy(v))
                    .map(crate::js_string)
                    .unwrap_or_else(|| "Translation failed.".to_owned());
                self.pending = false;
            }
            Some("done") => {
                self.pending = false;
            }
            _ => {}
        }
    }

    pub fn public_snapshot(&self) -> Value {
        json!({
            "seq": self.seq,
            "reqId": self.req_id,
            "subject": self.subject,
            "language": self.language,
            "original": self.original,
            "translated": self.translated,
            "error": self.error,
            "pending": self.pending,
            "current": self.current,
            "total": self.total,
        })
    }
}

#[derive(Default)]
pub struct TranslateRegistry {
    by_req: HashMap<String, TranslateRecord>,
    by_web: HashMap<u64, String>,
}

impl TranslateRegistry {
    pub fn open(
        &mut self,
        web_contents_id: u64,
        seed: &Value,
    ) -> Result<(Option<u64>, TranslateRecord), &'static str> {
        let clean = sanitize_translate_seed(seed)?;
        let replaced = self.by_req.remove(&clean.req_id).map(|prev| {
            self.by_web.remove(&prev.web_contents_id);
            prev.web_contents_id
        });
        let record = TranslateRecord::from_seed(web_contents_id, clean.clone());
        if let Some(prev_req_id) = self.by_web.insert(web_contents_id, clean.req_id.clone()) {
            if prev_req_id != clean.req_id
                && self
                    .by_req
                    .get(&prev_req_id)
                    .is_some_and(|prev| prev.web_contents_id == web_contents_id)
            {
                self.by_req.remove(&prev_req_id);
            }
        }
        self.by_req.insert(clean.req_id, record.clone());
        Ok((replaced, record))
    }

    pub fn pull_seed(&self, web_contents_id: u64) -> Option<Value> {
        let req_id = self.by_web.get(&web_contents_id)?;
        self.by_req
            .get(req_id)
            .map(TranslateRecord::public_snapshot)
    }

    pub fn report(&mut self, event: &Value) -> Option<TranslateUpdate> {
        let req_id = event.get("reqId").and_then(Value::as_str)?;
        let record = self.by_req.get_mut(req_id)?;
        record.apply_event(event);
        Some(TranslateUpdate {
            web_contents_id: record.web_contents_id,
            title: translate_window_title(Some(&record.subject), Some(&record.language)),
            snapshot: record.public_snapshot(),
        })
    }

    pub fn close(&mut self, web_contents_id: u64) {
        if let Some(req_id) = self.by_web.remove(&web_contents_id) {
            if self
                .by_req
                .get(&req_id)
                .is_some_and(|record| record.web_contents_id == web_contents_id)
            {
                self.by_req.remove(&req_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopen_on_same_window_evicts_previous_req_id_and_ignores_stale_updates() {
        let mut reg = TranslateRegistry::default();
        let seed_one = json!({
            "reqId": "req-1",
            "subject": "First",
            "language": "Japanese",
            "original": "Hello",
            "nodeIds": ["n1"],
        });
        let seed_two = json!({
            "reqId": "req-2",
            "subject": "Second",
            "language": "French",
            "original": "World",
            "nodeIds": ["n2"],
        });

        let (replaced1, _) = reg.open(42, &seed_one).unwrap();
        assert_eq!(replaced1, None);
        let (replaced2, _) = reg.open(42, &seed_two).unwrap();
        assert_eq!(replaced2, None);

        assert!(reg
            .report(&json!({
                "reqId": "req-1",
                "type": "node",
                "nodeId": "n1",
                "status": "success",
                "translatedText": "Stale"
            }))
            .is_none());
        let active_update = reg
            .report(&json!({
                "reqId": "req-2",
                "type": "node",
                "nodeId": "n2",
                "status": "success",
                "translatedText": "Monde"
            }))
            .expect("active reqId should still update");
        assert_eq!(active_update.web_contents_id, 42);
        assert_eq!(active_update.snapshot["translated"], "Monde");

        reg.close(42);
        assert!(reg
            .report(&json!({ "reqId": "req-1", "type": "done" }))
            .is_none());
        assert!(reg
            .report(&json!({ "reqId": "req-2", "type": "done" }))
            .is_none());
        assert!(reg.by_req.is_empty());
        assert!(reg.by_web.is_empty());
    }
}
