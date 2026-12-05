//! Validate model-provided persona facts and identity rows.

mod identity;

pub use identity::{is_weak_nickname, merge_identity, rewrite_identity_item, Identity, Rewrite};

use crate::{js, Error};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

const ROW_CAP: usize = 8;
const DOSSIER: [(&str, &str); 4] = [
    ("communication-style", "Communication style"),
    ("work-patterns", "Work patterns"),
    ("key-relationships", "Key relationships"),
    ("decision-preferences", "Decision preferences"),
];

static FACT_SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}\p{M}]+").expect("fact separator"));

fn compact_fact(value: &[u16]) -> String {
    let text = String::from_utf16_lossy(value)
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .replace('&', " and ");
    FACT_SEPARATOR.replace_all(&text, " ").trim().to_owned()
}

fn contains_fact(longer: &str, shorter: &str) -> bool {
    if shorter.is_empty() || !longer.contains(shorter) {
        return false;
    }
    let length = shorter.encode_utf16().count();
    shorter == longer
        || length >= 12
        || (length >= 8 && length * 5 >= longer.encode_utf16().count() * 3)
}

fn tokens(value: &str) -> String {
    compact_fact(&js::units(value, usize::MAX))
}

fn similar_tokens(left: &str, right: &str) -> bool {
    let left = tokens(left);
    let right = tokens(right);
    let significant = |token: &&str| {
        token.encode_utf16().count() > 1
            || (!token.is_empty() && token.bytes().all(|ch| ch.is_ascii_digit()))
    };
    let left: Vec<_> = left.split(' ').filter(significant).collect();
    let right: Vec<_> = right.split(' ').filter(significant).collect();
    if left.len() < 3 || right.len() < 3 {
        return false;
    }
    let left: HashSet<_> = left.into_iter().collect();
    let right: HashSet<_> = right.into_iter().collect();
    left.intersection(&right).count() * 5 >= left.union(&right).count() * 4
}

fn trim_units(value: &[u16]) -> &[u16] {
    let space = |unit: &u16| char::from_u32((*unit).into()).is_some_and(js::whitespace);
    let start = value
        .iter()
        .position(|ch| !space(ch))
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|ch| !space(ch))
        .map_or(start, |i| i + 1);
    &value[start..end]
}

fn near_duplicate(label_a: &[u16], value_a: &[u16], label_b: &[u16], value_b: &[u16]) -> bool {
    let (a, b) = (compact_fact(label_a), compact_fact(label_b));
    let (left, right) = (compact_fact(value_a), compact_fact(value_b));
    if (a.is_empty() && left.is_empty()) || (b.is_empty() && right.is_empty()) {
        return trim_units(label_a) == trim_units(label_b)
            && trim_units(value_a) == trim_units(value_b);
    }
    let labels_close = !a.is_empty() && !b.is_empty() && (a.contains(&b) || b.contains(&a));
    (a == b && left == right)
        || (left == right
            && left.encode_utf16().count() >= 12
            && (labels_close || a.is_empty() || b.is_empty()))
        || ((labels_close || (a.is_empty() && b.is_empty()))
            && (contains_fact(&left, &right)
                || contains_fact(&right, &left)
                || similar_tokens(&left, &right)))
}

fn dedupe<T>(entries: Vec<T>, cap: usize, same: impl Fn(&T, &T) -> bool) -> Vec<T> {
    let mut kept = Vec::new();
    for entry in entries {
        if kept.iter().any(|other| same(&entry, other)) {
            continue;
        }
        kept.push(entry);
        if kept.len() == cap {
            break;
        }
    }
    kept
}

fn text_value(value: &Value, limit: usize) -> Result<Vec<u16>, Error> {
    let text = if js::object(value) {
        js::string(value.get("value"))?
    } else {
        js::text(value)?
    };
    Ok(js::units(js::trim(&text), limit))
}

fn unique_text(entries: Vec<Vec<u16>>, cap: usize) -> Vec<Vec<u16>> {
    dedupe(entries, cap, |a, b| near_duplicate(&[], a, &[], b))
}

pub fn normalize_writing(input: &Value) -> Result<Vec<Vec<u16>>, Error> {
    let rows = js::list(input)
        .iter()
        .map(|row| text_value(row, usize::MAX))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(unique_text(
        rows.into_iter().filter(|row| !row.is_empty()).collect(),
        8,
    ))
}

pub fn normalize_quotes(input: &Value) -> Result<Vec<Vec<u16>>, Error> {
    let rows = js::list(input)
        .iter()
        .map(|row| js::clip(row, 200))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(unique_text(
        rows.into_iter().filter(|row| !row.is_empty()).collect(),
        6,
    ))
}

#[derive(Serialize)]
pub struct Section {
    pub id: Vec<u16>,
    pub title: Vec<u16>,
    pub rows: Vec<Fact>,
}

#[derive(Serialize)]
pub struct Fact {
    pub id: Vec<u16>,
    pub label: Vec<u16>,
    pub value: Vec<u16>,
}

fn normalize_section(section: &Value) -> Result<Section, Error> {
    let id = js::units(&js::text(js::or(&section["id"], &json!("section")))?, 40);
    let title = js::units(&js::text(js::or(&section["title"], &json!("Notes")))?, 80);
    let mut rows = Vec::new();
    for (index, row) in js::list(&section["rows"]).iter().take(48).enumerate() {
        let row_id = if js::truthy(&row["id"]) {
            js::units(&js::text(&row["id"])?, 80)
        } else {
            let mut row_id = id.clone();
            row_id.extend(format!(":{index}").encode_utf16());
            row_id
        };
        let label = js::clip(&row["label"], 80)?;
        let value = js::clip(js::or(&row["value"], &row["text"]), 400)?;
        if !label.is_empty() || !value.is_empty() {
            rows.push(Fact {
                id: row_id,
                label,
                value,
            });
        }
    }
    let rows = dedupe(rows, ROW_CAP, |a, b| {
        near_duplicate(&a.label, &a.value, &b.label, &b.value)
    });
    Ok(Section { id, title, rows })
}

pub fn normalize_sections(input: &Value) -> Result<Vec<Section>, Error> {
    let incoming = js::list(input);
    let mut by_id = HashMap::new();
    for section in incoming.iter().filter(|row| js::object(row)) {
        let id = js::clip(&section["id"], 40)?;
        if !id.is_empty() {
            by_id.insert(id, section);
        }
    }
    let mut ordered = Vec::new();
    for (id, title) in DOSSIER {
        let canonical = match by_id.remove(&js::units(id, 40)) {
            Some(section) => normalize_section(section)?,
            None => Section {
                id: js::units(id, 40),
                title: js::units(title, 80),
                rows: Vec::new(),
            },
        };
        ordered.push(canonical);
    }
    // The host looks the custom ID up again without clipping it.
    let mut custom = Vec::new();
    for section in incoming {
        let id = js::clip(&section["id"], usize::MAX)?;
        if let Some(row) = by_id.get(&id) {
            custom.push(*row);
        }
    }
    for section in custom.into_iter().take(8 - DOSSIER.len()) {
        ordered.push(normalize_section(section)?);
    }
    Ok(ordered)
}
