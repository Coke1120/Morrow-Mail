use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::filename::{fit_leaf, normalize_leaf_parts, portable_leaf, PathStyle};
use crate::{js, EntryIdentity, Error, FILE_BYTES, ZIP_BYTES};

const NAME_BYTES: usize = 120;
const MAX_FILES: usize = 65_535;
const UNAVAILABLE: Error = Error::new(
    "destination-changed",
    "The reviewed folder is no longer available.",
);
const PATH_CHANGED: Error = Error::new("destination-changed", "The reviewed file path changed.");
const FILE_TOO_LARGE: Error = Error::new(
    "too-large",
    "This file exceeds the 64 MiB single-file download limit.",
);
const COMBINED_TOO_LARGE: Error = Error::new(
    "too-large",
    "Combined total size exceeds the 128 MiB download limit.",
);

#[derive(Debug, PartialEq, Eq)]
pub struct DirectoryIdentity {
    pub real: PathBuf,
    pub entry: EntryIdentity,
}

pub fn check_directory(
    reviewed: &DirectoryIdentity,
    current: Option<&DirectoryIdentity>,
) -> Result<(), Error> {
    // Compare the paths as reported by realpath, including their original spelling.
    if current.is_some_and(|dir| {
        dir.real.as_os_str() == reviewed.real.as_os_str() && dir.entry == reviewed.entry
    }) {
        Ok(())
    } else {
        Err(UNAVAILABLE)
    }
}

/// Join a reviewed leaf to an already resolved native directory. The caller rechecks directory/file identity around writes.
pub fn reviewed_target(directory: &Path, filename: &str) -> Result<PathBuf, Error> {
    if !directory.is_absolute()
        || directory.as_os_str().as_encoded_bytes().contains(&0)
        || filename.len() > NAME_BYTES
        || !portable_leaf(filename)
    {
        return Err(PATH_CHANGED);
    }
    Ok(directory.join(filename))
}

/// `current` is present only when a no-follow observation found a regular file.
pub fn check_target(created: &EntryIdentity, current: Option<&EntryIdentity>) -> Result<(), Error> {
    if current == Some(created) {
        Ok(())
    } else {
        Err(PATH_CHANGED)
    }
}

fn name_key(name: &str) -> String {
    name.nfc().collect::<String>().to_uppercase()
}

fn output_name(
    raw_name: &Value,
    taken: &mut HashSet<String>,
    cursors: &mut HashMap<String, usize>,
) -> String {
    let raw_name = js::string_or_empty(raw_name);
    let (stem, extension) = normalize_leaf_parts(&raw_name, true);
    let mut candidate = fit_leaf(&stem, &extension, "", NAME_BYTES);
    if candidate.is_empty() {
        candidate = "attachment".into();
    }
    let next = cursors.entry(name_key(&candidate)).or_insert(2);
    while !taken.insert(name_key(&candidate)) {
        candidate = fit_leaf(&stem, &extension, &format!("-{next}"), NAME_BYTES);
        *next += 1;
    }
    candidate
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveRow {
    pub account_id: String,
    pub email_id: String,
    pub attachment_id: String,
    pub filename: String,
}

/// Existing names come from the reviewed directory. Live source probes stay with the caller.
pub fn plan(
    directory: &Value,
    sources: &Value,
    existing: &[String],
    style: PathStyle,
) -> Result<Vec<SaveRow>, Error> {
    let sources = sources
        .as_array()
        .filter(|sources| (1..=MAX_FILES).contains(&sources.len()));
    let Some(sources) = sources.filter(|_| {
        directory
            .as_str()
            .is_some_and(|p| style.is_absolute(p) && !p.contains('\0'))
    }) else {
        return Err(Error::new(
            "invalid-review",
            "Choose a folder and at least one attachment.",
        ));
    };
    let mut seen = HashSet::new();
    let mut taken = existing.iter().map(|name| name_key(name)).collect();
    let mut cursors = HashMap::new();
    sources
        .iter()
        .map(|source| {
            let [Some(account_id), Some(email_id), Some(attachment_id)] =
                ["accountId", "emailId", "attachmentId"].map(|field| {
                    source[field]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 512)
                })
            else {
                return Err(Error::new(
                    "invalid-review",
                    "An attachment selection is no longer valid.",
                ));
            };
            if !seen.insert((account_id, email_id, attachment_id)) {
                return Err(Error::new(
                    "invalid-review",
                    "Review the duplicate attachment selection.",
                ));
            }
            Ok(SaveRow {
                account_id: account_id.into(),
                email_id: email_id.into(),
                attachment_id: attachment_id.into(),
                filename: output_name(&source["filename"], &mut taken, &mut cursors),
            })
        })
        .collect()
}

#[derive(Default)]
pub struct TransferBudget(usize);

impl TransferBudget {
    pub fn remaining_total(&self) -> usize {
        ZIP_BYTES - self.0
    }

    fn remaining(&self) -> usize {
        FILE_BYTES.min(self.remaining_total())
    }

    pub fn map_read_too_large(&self, declared_size: &Value) -> Error {
        if js::safe_integer(declared_size).is_some_and(|size| size > FILE_BYTES as i64)
            || self.remaining_total() >= FILE_BYTES
        {
            FILE_TOO_LARGE
        } else {
            COMBINED_TOO_LARGE
        }
    }

    pub fn read_limit(&self, declared_size: &Value) -> Result<usize, Error> {
        let remaining_total = self.remaining_total();
        let limit = self.remaining();
        let size = js::safe_integer(declared_size);
        if let Some(size) = size {
            if size > FILE_BYTES as i64 {
                return Err(FILE_TOO_LARGE);
            }
            if (remaining_total == 0 && size != 0) || size > remaining_total as i64 {
                return Err(COMBINED_TOO_LARGE);
            }
        } else if limit == 0 {
            return Err(COMBINED_TOO_LARGE);
        }
        Ok(limit)
    }

    pub fn charge(&mut self, size: usize) -> Result<(), Error> {
        let limit = self.remaining();
        self.0 = self.0.saturating_add(size).min(ZIP_BYTES);
        if size > FILE_BYTES {
            Err(FILE_TOO_LARGE)
        } else if size > limit {
            Err(COMBINED_TOO_LARGE)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_requires_the_created_entry() {
        let created = EntryIdentity {
            dev: 2,
            ino: 3,
            birthtime_ns: 4,
        };
        let recycled = EntryIdentity {
            birthtime_ns: 5,
            ..created.clone()
        };
        assert_eq!(check_target(&created, Some(&created)), Ok(()));
        assert_eq!(check_target(&created, Some(&recycled)), Err(PATH_CHANGED));
        assert_eq!(check_target(&created, None), Err(PATH_CHANGED));
    }

    #[test]
    fn plan_avoids_hidden_dotfile_for_pure_dot_stems() {
        let dir = if cfg!(windows) {
            serde_json::json!("C:\\temp")
        } else {
            serde_json::json!("/tmp")
        };
        let style = PathStyle::native();
        let dots_130 = format!("{}.txt", ".".repeat(130));
        let sources = serde_json::json!([
            { "accountId": "a1", "emailId": "e1", "attachmentId": "1", "filename": "..txt" },
            { "accountId": "a1", "emailId": "e1", "attachmentId": "2", "filename": ". .txt" },
            { "accountId": "a1", "emailId": "e1", "attachmentId": "3", "filename": dots_130 },
            { "accountId": "a1", "emailId": "e1", "attachmentId": "4", "filename": ".hidden" },
        ]);
        let rows = plan(&dir, &sources, &[], style).unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.filename.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "attachment.txt",
                "attachment-2.txt",
                "attachment-3.txt",
                ".hidden"
            ]
        );
    }
}
