use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{js_index, js_space};

pub const SEGMENT_CHARS: usize = 1600;
pub const BATCH_CHARS: usize = 3200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    TraditionalChinese,
    English,
    Spanish,
    French,
    German,
    Japanese,
}

impl Language {
    pub fn code(self) -> &'static str {
        match self {
            Self::TraditionalChinese => "zh-Hant",
            Self::English => "en",
            Self::Spanish => "es",
            Self::French => "fr",
            Self::German => "de",
            Self::Japanese => "ja",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::TraditionalChinese => "Traditional Chinese (繁體中文)",
            Self::English => "English",
            Self::Spanish => "Spanish",
            Self::French => "French",
            Self::German => "German",
            Self::Japanese => "Japanese",
        }
    }

    pub fn instruction(self) -> &'static str {
        match self {
            Self::TraditionalChinese => {
                "Traditional Chinese (zh-Hant), using Traditional characters, not Simplified Chinese"
            }
            _ => self.label(),
        }
    }
}

/// Non-string inputs have no supported alias, including JS numbers.
pub fn language(value: Option<&str>, loose: bool) -> Result<Language, &'static str> {
    use Language::*;
    let normalized = value
        .unwrap_or_default()
        .split(js_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    match normalized.as_str() {
        "zh-hant"
        | "zh-tw"
        | "zh-hk"
        | "zh-hans"
        | "zh-cn"
        | "chinese"
        | "simplified chinese"
        | "traditional chinese"
        | "繁體中文"
        | "繁体中文" => Ok(TraditionalChinese),
        "en" | "english" => Ok(English),
        "es" | "spanish" => Ok(Spanish),
        "fr" | "french" => Ok(French),
        "de" | "german" => Ok(German),
        "ja" | "japanese" => Ok(Japanese),
        _ if loose => Ok(TraditionalChinese),
        _ => Err("Translation language is not supported"),
    }
}

/// JS slice offsets are UTF-16 code units, so a hard cut may split a surrogate pair.
/// The caller supplies the numeric limit after any input coercion.
pub fn split_segment(mut text: &[u16], limit: f64) -> Vec<Vec<u16>> {
    let cap = if limit == 0.0 || limit.is_nan() {
        SEGMENT_CHARS as f64
    } else {
        limit.max(1.0)
    };
    let mut parts = Vec::new();
    while text.len() as f64 > cap {
        let cut = [&[10, 10][..], &[10], &[32]]
            .into_iter()
            .find_map(|token| {
                let last = (cap - token.len() as f64).max(0.0) as usize;
                let starts = (last + 1).min(text.len() + 1 - token.len());
                text.windows(token.len())
                    .take(starts)
                    .rposition(|candidate| candidate == token)
                    .filter(|&at| at >= (cap * 0.4) as usize)
                    .map(|at| at + token.len())
            })
            .unwrap_or(cap as usize);
        parts.push(text[..cut].to_vec());
        text = &text[cut..];
    }
    if !text.is_empty() {
        parts.push(text.to_vec());
    }
    parts
}

#[derive(Debug, Deserialize)]
pub struct Node<'a> {
    pub node_id: &'a str,
    pub text: &'a str,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Piece<'a> {
    pub node_id: String,
    pub parent_id: &'a str,
    pub text: Vec<u16>,
}

/// Return ordered batches; flattening them gives the original piece list.
pub fn plan_translate<'a>(nodes: &[Node<'a>]) -> Vec<Vec<Piece<'a>>> {
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut size = 0;
    for node in nodes.iter().filter(|node| !node.node_id.is_empty()) {
        let text: Vec<_> = node.text.encode_utf16().collect();
        for (index, text) in split_segment(&text, SEGMENT_CHARS as f64)
            .into_iter()
            .enumerate()
        {
            if size + text.len() > BATCH_CHARS {
                batches.push(std::mem::take(&mut batch));
                size = 0;
            }
            size += text.len();
            batch.push(Piece {
                node_id: format!("{}#{index}", node.node_id),
                parent_id: node.node_id,
                text,
            });
        }
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

#[derive(Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct NodeKey<'a> {
    pub req_id: &'a str,
    pub node_id: &'a str,
}

#[derive(Debug, Deserialize)]
pub struct NodeText<'a> {
    #[serde(borrow, flatten)]
    pub key: NodeKey<'a>,
    pub status: &'a str,
    #[serde(rename = "translatedText", default)]
    pub text: &'a str,
}

/// Assemble request-local node events already admitted by the host, with the
/// last event for each node winning and untranslated text omitted.
pub fn assemble_translation(req_id: &str, node_ids: &[&str], events: &[NodeText<'_>]) -> String {
    let mut texts = HashMap::new();
    let mut event_order = Vec::new();
    for row in events.iter().filter(|row| row.key.req_id == req_id) {
        let id = row.key.node_id;
        let text = if row.status == "success" {
            row.text
        } else {
            ""
        };
        if texts.insert(id, text).is_none() {
            event_order.push(id);
        }
    }
    let order = if node_ids.is_empty() {
        // Object.keys sorts array-index keys ahead of insertion-ordered keys.
        event_order.sort_by_key(|id| js_index(id).unwrap_or(u32::MAX));
        &event_order
    } else {
        node_ids
    };
    order
        .iter()
        .filter_map(|id| texts.get(id).copied().filter(|text| !text.is_empty()))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[derive(Debug, PartialEq, Eq)]
pub struct Selection {
    /// None represents the exact UI value "auto".
    pub source: Option<Language>,
    pub target: Language,
}

fn usable(text: &[u16], max: usize) -> bool {
    text.len() <= max
        && text
            .iter()
            .any(|&unit| !char::from_u32(unit.into()).is_some_and(js_space))
}

pub fn validate_selection(
    text: Option<&[u16]>,
    source: Option<&str>,
    target: Option<&str>,
) -> Result<Selection, &'static str> {
    if !text.is_some_and(|text| {
        usable(text, 3000)
            && !text
                .iter()
                .any(|unit| matches!(unit, 0..=8 | 11 | 12 | 14..=31 | 127))
    }) {
        return Err("Select 1–3,000 characters of authored draft text.");
    }
    let unsupported = "Translation could not finish. Your draft was not changed.";
    let source = if source == Some("auto") {
        None
    } else {
        Some(language(source, false).map_err(|_| unsupported)?)
    };
    let target = language(target, false).map_err(|_| unsupported)?;
    if source == Some(target) {
        return Err("Choose a different target language.");
    }
    Ok(Selection { source, target })
}

pub fn validate_output(text: Option<&[u16]>) -> Result<(), &'static str> {
    if text.is_some_and(|text| usable(text, 8000)) {
        Ok(())
    } else {
        Err("The model did not return usable translated text. Your draft was not changed.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_cuts_can_split_surrogates_or_include_a_leading_double_newline() {
        assert_eq!(
            split_segment(&[0xd83c, 0xdf14], 1.0),
            [vec![0xd83c], vec![0xdf14]]
        );
        assert_eq!(split_segment(&[10, 10, 65], 1.0), [vec![10, 10], vec![65]]);
    }
}
