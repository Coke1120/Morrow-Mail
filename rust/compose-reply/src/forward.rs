//! Review and verify archived originals. Metadata and bytes are supplied by
//! the caller in memory, and the caller retains ownership of any file I/O.
use crate::{string, trim};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::LazyLock};

const SELECTION: &str = "Choose up to 200 different messages from Local Folders.";
const UNAVAILABLE: &str =
    "A selected original is unavailable or changed. Review your selection again.";
const LIMIT: &str = "The selected originals exceed the 25 MiB outgoing attachment limit.";
const MAX_SAFE_SIZE: f64 = 9_007_199_254_740_991.0;
pub const MIME_TYPE: &str = "application/octet-stream";
static UNSAFE_FILENAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[\p{Cc}\p{Cf}\\/:*?"<>|]+"#).unwrap());

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Original<'a> {
    // Field order is the JS snapshot's JSON.stringify proof format.
    pub id: &'a str,
    pub folder_id: &'a str,
    pub from: &'a str,
    pub subject: &'a str,
    pub date: &'a Value,
    pub filename: String,
    size: u64,
    raw_sha: &'a str,
}

pub fn filename(subject: &str, index: usize) -> String {
    let safe = UNSAFE_FILENAME.replace_all(subject, " ");
    let title: String = trim(&safe).chars().take(56).collect();
    let title = trim(&title);
    let title = if title.is_empty() {
        "Untitled message"
    } else {
        title
    };
    format!("{} - {title}.eml", index + 1)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn snapshot<'a>(
    sources: &'a Value,
    mut metadata: impl FnMut(&str) -> Option<&'a Value>,
) -> Result<Vec<Original<'a>>, &'static str> {
    let sources = sources
        .as_array()
        .filter(|rows| (1..=200).contains(&rows.len()))
        .ok_or(SELECTION)?;
    let mut ids = HashSet::new();
    if !sources.iter().all(|row| {
        let id = string(&row["id"]);
        id.starts_with("local-message:") && ids.insert(id)
    }) {
        return Err(SELECTION);
    }

    sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let id = string(&source["id"]);
            let data = metadata(id).ok_or(UNAVAILABLE)?;
            let folder = data["folderId"]
                .as_str()
                .filter(|folder| source["folderId"] == *folder)
                .ok_or(UNAVAILABLE)?;
            let size = data["size"]
                .as_f64()
                .filter(|size| (1.0..=MAX_SAFE_SIZE).contains(size) && size.fract() == 0.0)
                .ok_or(UNAVAILABLE)?;
            let sha = string(&data["rawSha"]);
            if sha.len() != 64
                || !sha
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            {
                return Err(UNAVAILABLE);
            }
            let subject = string(&data["subject"]);
            let date = if crate::truthy(&data["date"]) {
                &data["date"]
            } else {
                &Value::Null
            };
            Ok(Original {
                id,
                folder_id: folder,
                from: string(&data["from"]),
                subject,
                date,
                filename: filename(subject, index),
                size: size as u64,
                raw_sha: sha,
            })
        })
        .collect()
}

fn total(items: &[Original<'_>]) -> f64 {
    items.iter().map(|item| item.size as f64).sum()
}

fn proof(items: &[Original<'_>]) -> String {
    digest(&serde_json::to_vec(items).expect("the in-memory snapshot serializes"))
}

pub fn review<'a>(
    sources: &'a Value,
    metadata: impl FnMut(&str) -> Option<&'a Value>,
    limit: f64,
) -> Result<Value, &'static str> {
    let selected = snapshot(sources, metadata)?;
    let total = total(&selected);
    let items: Vec<_> = selected
        .iter()
        .map(|item| {
            json!({
                "id": item.id, "from": item.from, "subject": item.subject, "date": item.date,
                "filename": item.filename, "size": item.size
            })
        })
        .collect();
    Ok(
        json!({ "items": items, "proof": proof(&selected), "totalBytes": total, "overLimit": total > limit }),
    )
}

/// Recheck ordered selection, snapshot integrity and the attachment limit
/// before asking the host to read any originals.
pub fn verify_selection<'a>(
    sources: &'a Value,
    metadata: impl FnMut(&str) -> Option<&'a Value>,
    reviewed: &str,
    limit: f64,
) -> Result<Vec<Original<'a>>, &'static str> {
    let selected = snapshot(sources, metadata)?;
    if proof(&selected) != reviewed {
        return Err(UNAVAILABLE);
    }
    if total(&selected) > limit {
        return Err(LIMIT);
    }
    Ok(selected)
}

impl Original<'_> {
    pub fn verify_bytes(&self, bytes: Option<&[u8]>) -> Result<(), &'static str> {
        if bytes
            .is_some_and(|bytes| bytes.len() as u64 == self.size && digest(bytes) == self.raw_sha)
        {
            Ok(())
        } else {
            Err(UNAVAILABLE)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_binds_order_metadata_and_bytes() {
        let first = json!({ "id": "local-message:one", "folderId": "archive" });
        let second = json!({ "id": "local-message:two", "folderId": "archive" });
        let sources = json!([first, second]);
        let reversed = json!([second, first]);
        let bytes = b"original";
        let data = json!({ "folderId": "archive", "size": bytes.len(), "rawSha": digest(bytes), "subject": "a/\u{200e}b" });
        let metadata = |_: &str| Some(&data);
        let result = review(&sources, metadata, 16.0).unwrap();
        let proof = string(&result["proof"]);
        assert_eq!(result["items"][0]["filename"], "1 - a b.eml");
        assert_eq!(result["overLimit"], false);
        let selected = verify_selection(&sources, metadata, proof, 16.0).unwrap();
        assert_eq!(selected[0].verify_bytes(Some(bytes)), Ok(()));
        assert_eq!(
            selected[0].verify_bytes(Some(b"changed!")),
            Err(UNAVAILABLE)
        );
        assert_eq!(
            verify_selection(&sources, metadata, proof, 15.0).unwrap_err(),
            LIMIT
        );
        assert_eq!(
            verify_selection(&reversed, metadata, proof, 16.0).unwrap_err(),
            UNAVAILABLE
        );
        let mut changed = data.clone();
        changed["subject"] = json!("a:b");
        assert_eq!(
            verify_selection(&sources, |_| Some(&changed), proof, 16.0).unwrap_err(),
            UNAVAILABLE
        );
    }
}
