use crate::{is_sha256, reader, sha256, MAX_SAFE_INTEGER, MESSAGE_LIMIT};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::OnceLock};

const MAX_MESSAGES: usize = 50;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const ENVELOPE: &[u8] = b"From - Thu Jan  1 00:00:00 1970\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Selection,
    Originals,
    Limit,
    ReviewChanged,
    Unavailable,
    Changed,
    Unsupported(usize),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub id: String,
    pub folder_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Original {
    pub folder_id: String,
    pub size: u64,
    pub raw_sha: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub subject: String,
    pub date: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item<'a> {
    pub id: &'a str,
    pub folder_id: &'a str,
    pub from: &'a str,
    pub subject: &'a str,
    pub date: Option<&'a str>,
    pub filename: String,
    pub size: u64,
    pub raw_sha: &'a str,
}

pub struct Review<'a> {
    items: Vec<Item<'a>>,
    proof: String,
    total_bytes: u64,
}

pub fn sanitize_eml_stem(subject: &str) -> String {
    static UNSAFE: OnceLock<Regex> = OnceLock::new();
    let cleaned = UNSAFE
        .get_or_init(|| Regex::new(r#"[\p{Cc}\p{Cf}\\/:*?"<>|]"#).unwrap())
        .replace_all(subject, |capture: &regex::Captures<'_>| {
            if capture[0].len() == 1 && b"\\/:*?\"<>|".contains(&capture[0].as_bytes()[0]) {
                " "
            } else {
                ""
            }
        });
    let title: String = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['.', ' '])
        .chars()
        .take(80)
        .collect();
    let title = title.trim_end_matches(['.', ' ']);
    if title.is_empty() {
        return "Untitled message".to_owned();
    }
    let device = title
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let numbered = device
        .strip_prefix("COM")
        .or_else(|| device.strip_prefix("LPT"));
    if matches!(
        device.as_str(),
        "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX" | "NUL"
    ) || numbered.is_some_and(|n| {
        matches!(
            n,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    }) {
        let prefixed: String = std::iter::once('_').chain(title.chars()).take(80).collect();
        let trimmed = prefixed.trim_end_matches(['.', ' ']);
        if trimmed.is_empty() {
            "Untitled message".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        title.to_owned()
    }
}

fn filename(subject: &str, index: usize) -> String {
    static UNSAFE: OnceLock<Regex> = OnceLock::new();
    let cleaned = UNSAFE
        .get_or_init(|| Regex::new(r#"[\p{Cc}\p{Cf}\\/:*?"<>|]+"#).unwrap())
        .replace_all(subject, " ");
    let title: String = cleaned.trim().chars().take(56).collect();
    let title = title.trim();
    format!(
        "{} - {}.eml",
        index + 1,
        if title.is_empty() {
            "Untitled message"
        } else {
            title
        }
    )
}

/// `originals` are the metadata observations for `sources`, in selection order.
pub fn review<'a>(
    sources: &'a [Source],
    originals: &'a [Option<Original>],
) -> Result<Review<'a>, Error> {
    if !(1..=MAX_MESSAGES).contains(&sources.len()) {
        return Err(Error::Selection);
    }
    let mut ids = HashSet::new();
    if originals.len() != sources.len()
        || sources
            .iter()
            .any(|s| !s.id.starts_with("local-message:") || !ids.insert(&s.id))
    {
        return Err(Error::Originals);
    }
    let mut items = Vec::with_capacity(sources.len());
    for (index, (source, original)) in sources.iter().zip(originals).enumerate() {
        let original = original.as_ref().ok_or(Error::Unavailable)?;
        if original.folder_id != source.folder_id
            || !(1..=MAX_SAFE_INTEGER).contains(&original.size)
            || !is_sha256(&original.raw_sha)
        {
            return Err(Error::Unavailable);
        }
        items.push(Item {
            id: &source.id,
            folder_id: &source.folder_id,
            from: &original.from,
            subject: &original.subject,
            date: original.date.as_deref().filter(|date| !date.is_empty()),
            filename: filename(&original.subject, index),
            size: original.size,
            raw_sha: &original.raw_sha,
        });
    }
    let total_bytes = items.iter().map(|item| item.size).sum();
    if total_bytes > MAX_BYTES || items.iter().any(|item| item.size > MESSAGE_LIMIT as u64) {
        return Err(Error::Limit);
    }
    let proof = sha256(&serde_json::to_vec(&items).map_err(|_| Error::Unavailable)?);
    Ok(Review {
        items,
        proof,
        total_bytes,
    })
}

impl<'a> Review<'a> {
    pub fn items(&self) -> &[Item<'a>] {
        &self.items
    }
    pub fn proof(&self) -> &str {
        &self.proof
    }
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Compare the proof before opening the picker and again against a fresh review after it.
    pub fn authorize(&self, proof: &str) -> Result<SavePlan<'_, 'a>, Error> {
        (proof == self.proof)
            .then_some(SavePlan { items: &self.items })
            .ok_or(Error::ReviewChanged)
    }
}

pub struct SavePlan<'r, 'a> {
    items: &'r [Item<'a>],
}

impl SavePlan<'_, '_> {
    /// Recheck the original immediately before staging its framed bytes.
    pub fn frame<'b>(
        &self,
        index: usize,
        latest: Option<&Original>,
        raw: &'b [u8],
    ) -> Result<Frame<'b>, Error> {
        let item = self.items.get(index).ok_or(Error::Unavailable)?;
        let latest = latest.ok_or(Error::Unavailable)?;
        if latest.folder_id != item.folder_id
            || latest.raw_sha != item.raw_sha
            || latest.size != item.size
        {
            return Err(Error::Unavailable);
        }
        if raw.len() as u64 != item.size || sha256(raw) != item.raw_sha {
            return Err(Error::Changed);
        }
        let divider = raw
            .iter()
            .enumerate()
            .filter(|&(_, byte)| *byte == b'\n')
            .find_map(|(i, _)| {
                let after = &raw[i + 1..];
                if after.starts_with(b"\n") {
                    Some(i + 2)
                } else if after.starts_with(b"\r\n") {
                    Some(i + 3)
                } else {
                    None
                }
            });
        let end = divider
            .filter(|_| raw.ends_with(b"\n"))
            .ok_or(Error::Unsupported(index))?;
        let (header, body) = raw.split_at(end);
        Ok(Frame {
            index,
            header,
            body,
        })
    }

    /// Verify staged mboxrd entries through clean EOF. For each entry, supply the
    /// reader result and whether metadata parsed with both flags clear.
    /// After success, sync and close the staged file, then make an exclusive hard link.
    pub fn verify<B: AsRef<[u8]>>(
        &self,
        staged: impl IntoIterator<Item = Result<(B, bool), reader::Error>>,
    ) -> Result<(), Error> {
        let mut staged = staged.into_iter();
        for (index, item) in self.items.iter().enumerate() {
            let (raw, flags_clear) = staged
                .next()
                .and_then(Result::ok)
                .ok_or(Error::Unsupported(index))?;
            let bytes = raw.as_ref();
            if !flags_clear || bytes.len() as u64 != item.size || sha256(bytes) != item.raw_sha {
                return Err(Error::Unsupported(index));
            }
        }
        staged
            .next()
            .is_none()
            .then_some(())
            .ok_or(Error::Unsupported(self.items.len()))
    }
}

pub struct Frame<'a> {
    index: usize,
    header: &'a [u8],
    body: &'a [u8],
}

impl<'a> Frame<'a> {
    pub fn body(&self) -> &'a [u8] {
        self.body
    }

    /// Accept a canonical `mboxrd-frame` reply for this body.
    pub fn parts<'b>(&'b self, reply: &'b [u8]) -> Result<[&'b [u8]; 3], Error> {
        let invalid = Error::Unsupported(self.index);
        let framed = reply.strip_prefix(b"MFR1").ok_or(invalid)?;
        let mut original = self.body;
        for line in framed.split_inclusive(|&b| b == b'\n') {
            let unquoted = match reader::from_quote_depth(line) {
                Some(0) => return Err(invalid),
                Some(_) => &line[1..],
                None => line,
            };
            original = original.strip_prefix(unquoted).ok_or(invalid)?;
        }
        if !original.is_empty() {
            return Err(invalid);
        }
        Ok([ENVELOPE, self.header, framed])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_complete_canonical_helper_reply() {
        let frame = Frame {
            index: 0,
            header: b"Subject: example\r\n\r\n",
            body: b"From body\n>From quoted\r\n",
        };
        assert!(frame.parts(b"MFR1>From body\n>>From quoted\r\n").is_ok());
        for reply in [
            b"MFR1From body\n>>From quoted\r\n".as_slice(),
            b"MFR1>From body\n",
            b"WRONG>From body\n>>From quoted\r\n",
        ] {
            assert_eq!(frame.parts(reply), Err(Error::Unsupported(0)));
        }
    }

    #[test]
    fn refuses_to_publish_when_the_reader_errors_after_the_final_expected_entry() {
        let raw = b"Subject: fixture\r\n\r\n";
        let sources = [Source {
            id: "local-message:1".into(),
            folder_id: "archive".into(),
        }];
        let originals = [Some(Original {
            folder_id: "archive".into(),
            size: raw.len() as u64,
            raw_sha: sha256(raw),
            from: String::new(),
            subject: String::new(),
            date: None,
        })];
        let review = review(&sources, &originals).unwrap();
        assert!(matches!(
            review.authorize("old proof"),
            Err(Error::ReviewChanged)
        ));
        let plan = review.authorize(review.proof()).unwrap();
        assert_eq!(
            plan.verify([Ok((raw, true)), Err(reader::Error::Input)]),
            Err(Error::Unsupported(1))
        );
    }
}

#[cfg(test)]
#[test]
fn eml_stem_handles_cross_platform_names_and_unicode() {
    assert_eq!(sanitize_eml_stem(" . N\u{202e}UL.txt : / ::: "), "_NUL.txt");
    assert_eq!(
        sanitize_eml_stem("  報告?  東京\0 | 📬..  "),
        "報告 東京 📬"
    );
    assert_eq!(sanitize_eml_stem(" ...\u{200e}"), "Untitled message");
    assert_eq!(sanitize_eml_stem("com9.eml"), "_com9.eml");
    assert_eq!(sanitize_eml_stem(&"界".repeat(81)).chars().count(), 80);
}

#[cfg(test)]
#[test]
fn w21_sanitize_eml_stem_blocks_conin_conout_and_caps_device_prefix_at_80_chars() {
    assert_eq!(sanitize_eml_stem("CONIN$.txt"), "_CONIN$.txt");
    assert_eq!(sanitize_eml_stem("conout$.eml"), "_conout$.eml");
    let long_device = format!("CON.{}", "a".repeat(76));
    let stem = sanitize_eml_stem(&long_device);
    assert!(stem.starts_with("_CON."));
    assert_eq!(stem.chars().count(), 80);
    let dot_edge = format!("CON.{}.x", "a".repeat(74));
    let trimmed = sanitize_eml_stem(&dot_edge);
    assert!(trimmed.starts_with("_CON."));
    assert!(!trimmed.ends_with('.'));
    assert_eq!(trimmed.chars().count(), 79);
}
