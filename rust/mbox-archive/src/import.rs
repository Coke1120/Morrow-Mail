use crate::{is_sha256, HEADER_LIMIT, MESSAGE_LIMIT};
use serde::Deserialize;
use std::{collections::HashSet, path::Path};

pub const SOURCE_LIMIT: u64 = 100 * 1024 * 1024 * 1024;
pub const FILE_LIMIT: usize = 20;
const RUN_BYTES: u64 = 512 * 1024 * 1024;
const RUN_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Mbox,
    Eml,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Variant {
    Mboxrd,
    Mboxo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Files,
    Format,
    Read,
    Size,
    Variant,
    Frozen,
    Snapshot,
    Checkpoint,
    EmlInvalid,
    EmlTooLarge,
    EmlChanged,
    EmlRecognition,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ObservedFile {
    Regular(u64),
    Other,
    Unavailable,
}

#[derive(Debug, Deserialize)]
pub struct Candidate {
    pub path: String,
    pub observed: ObservedFile,
}

/// Pass lstat observations, in picker order. Returned paths retain the caller's spelling.
pub fn select(format: Format, files: &[Candidate]) -> Result<Vec<(&str, u64)>, Error> {
    if !(1..=FILE_LIMIT).contains(&files.len()) {
        return Err(Error::Files);
    }
    let mut seen = HashSet::new();
    let mut total = 0;
    files
        .iter()
        .filter(|file| seen.insert(file.path.as_str()))
        .map(|file| {
            let path = file.path.as_str();
            let allowed = match format {
                Format::Eml => Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("eml")),
                Format::Mbox => !path.rsplit_once('.').is_some_and(|(_, ext)| {
                    ext.eq_ignore_ascii_case("msf") || ext.eq_ignore_ascii_case("sbd")
                }),
            };
            if !allowed {
                return Err(Error::Format);
            }
            let size = match file.observed {
                ObservedFile::Regular(size) => size,
                ObservedFile::Other => return Err(Error::Format),
                ObservedFile::Unavailable => return Err(Error::Read),
            };
            if size > SOURCE_LIMIT - total {
                return Err(Error::Size);
            }
            total += size;
            Ok((path, size))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target<'a> {
    pub destination: &'a str,
    pub variant: Option<Variant>,
}

/// The caller verifies that the destination is an available Local Folder.
pub fn target<'a>(
    format: Format,
    saved: Option<Target<'a>>,
    destination: Option<&'a str>,
    variant: Option<&str>,
) -> Result<Target<'a>, Error> {
    let variant = if format == Format::Eml { None } else { variant };
    let requested = match variant {
        None | Some("") => None,
        Some("mboxrd") => Some(Variant::Mboxrd),
        Some("mboxo") => Some(Variant::Mboxo),
        Some(_) => {
            return Err(if saved.is_some() {
                Error::Frozen
            } else {
                Error::Variant
            })
        }
    };
    if let Some(saved) = saved {
        if destination.is_some_and(|id| !id.is_empty() && id != saved.destination)
            || requested.is_some() && requested != saved.variant
        {
            return Err(Error::Frozen);
        }
        if saved.destination.is_empty() || (format == Format::Mbox) != saved.variant.is_some() {
            return Err(Error::Checkpoint);
        }
        return Ok(saved);
    }
    if format == Format::Mbox && requested.is_none() {
        return Err(Error::Variant);
    }
    let destination = destination
        .filter(|id| !id.is_empty())
        .ok_or(Error::Checkpoint)?;
    Ok(Target {
        destination,
        variant: requested,
    })
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub struct FileCheckpoint {
    pub size: u64,
    pub offset: u64,
    #[serde(default)]
    pub staged: bool,
    #[serde(default)]
    pub processed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextFile {
    StageSnapshot,
    VerifySnapshot,
    ReadEml,
    Done,
}

impl FileCheckpoint {
    pub fn next(self, format: Format) -> Result<NextFile, Error> {
        use NextFile::*;
        if self.offset > self.size || self.size > SOURCE_LIMIT {
            return Err(Error::Checkpoint);
        }
        match format {
            Format::Eml
                if !self.staged && self.offset == if self.processed { self.size } else { 0 } =>
            {
                Ok(if self.processed { Done } else { ReadEml })
            }
            Format::Mbox if !self.processed && self.staged => Ok(if self.offset == self.size {
                Done
            } else {
                VerifySnapshot
            }),
            Format::Mbox if !self.processed && self.offset == 0 => Ok(StageSnapshot),
            _ => Err(Error::Checkpoint),
        }
    }

    /// Plan the offset/processed update for the same durable transaction as its outcome.
    pub fn commit(self, format: Format, start: u64, end: u64) -> Result<Self, Error> {
        let valid = match self.next(format)? {
            NextFile::VerifySnapshot => end > start && end <= self.size,
            NextFile::ReadEml => end == self.size,
            _ => false,
        };
        if start != self.offset || !valid {
            return Err(Error::Checkpoint);
        }
        Ok(Self {
            offset: end,
            processed: format == Format::Eml,
            ..self
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub total_bytes: u64,
    pub consumed_bytes: u64,
    pub snapshot_bytes_needed: u64,
    pub remaining: usize,
}

pub fn progress(format: Format, files: &[FileCheckpoint]) -> Result<Progress, Error> {
    let mut progress = Progress::default();
    if !(1..=FILE_LIMIT).contains(&files.len()) {
        return Err(Error::Checkpoint);
    }
    for file in files {
        let next = file.next(format)?;
        progress.total_bytes += file.size;
        progress.consumed_bytes += file.offset;
        progress.remaining += usize::from(next != NextFile::Done);
        if next == NextFile::StageSnapshot {
            progress.snapshot_bytes_needed += file.size;
        }
    }
    if progress.total_bytes > SOURCE_LIMIT {
        return Err(Error::Checkpoint);
    }
    Ok(progress)
}

impl Progress {
    /// Evaluate the run budget after a durable entry commit.
    pub fn should_pause(
        &self,
        format: Format,
        start_bytes: u64,
        elapsed_ms: u64,
    ) -> Result<bool, Error> {
        let advanced = self
            .consumed_bytes
            .checked_sub(start_bytes)
            .ok_or(Error::Checkpoint)?;
        Ok(match format {
            Format::Mbox => elapsed_ms > RUN_MS || advanced >= RUN_BYTES,
            Format::Eml => elapsed_ms > RUN_MS && self.remaining != 0,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct SnapshotEvidence<'a> {
    pub size: u64,
    pub sha: &'a str,
    pub before: &'a str,
    pub after: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedSnapshot<'a> {
    pub offset: u64,
    stamp: &'a str,
}

impl VerifiedSnapshot<'_> {
    pub fn check(&self, stamp: &str) -> Result<(), Error> {
        (stamp == self.stamp).then_some(()).ok_or(Error::Snapshot)
    }
}

/// The caller streams the entire snapshot into its digest and re-stats the open handle.
/// A restored snapshot may have a fresh identity if its bytes match the saved digest.
pub fn verify_snapshot<'a>(
    file: FileCheckpoint,
    saved_sha: &str,
    evidence: SnapshotEvidence<'a>,
) -> Result<VerifiedSnapshot<'a>, Error> {
    if !file.staged
        || file.next(Format::Mbox).is_err()
        || file.size != evidence.size
        || !is_sha256(saved_sha)
        || saved_sha != evidence.sha
        || evidence.before.is_empty()
        || evidence.before != evidence.after
    {
        return Err(Error::Snapshot);
    }
    Ok(VerifiedSnapshot {
        offset: file.offset,
        stamp: evidence.before,
    })
}

pub struct EmlSource<'a> {
    size: usize,
    stamp: &'a str,
}

impl<'a> EmlSource<'a> {
    pub fn new(size: u64, stamp: &'a str) -> Result<Self, Error> {
        if size == 0 {
            return Err(Error::EmlInvalid);
        }
        if size > MESSAGE_LIMIT as u64 {
            return Err(Error::EmlTooLarge);
        }
        Ok(Self {
            size: size as usize,
            stamp,
        })
    }

    /// Check both path and handle observations at their respective read boundaries.
    pub fn check(&self, regular: bool, stamp: &str) -> Result<(), Error> {
        (regular && !stamp.is_empty() && stamp == self.stamp)
            .then_some(())
            .ok_or(Error::EmlChanged)
    }

    pub fn preview<'b>(&self, raw: &'b [u8]) -> Result<EmlPreview<'b>, Error> {
        if raw.len() != self.size {
            return Err(Error::EmlChanged);
        }
        Ok(EmlPreview { raw })
    }
}

pub struct EmlPreview<'a> {
    raw: &'a [u8],
}

impl<'a> EmlPreview<'a> {
    pub fn request(&self) -> (&'static str, &[u8]) {
        let bytes = &self.raw[..self.raw.len().min(HEADER_LIMIT)];
        (
            if bytes.len() == self.raw.len() {
                "complete"
            } else {
                "truncated"
            },
            bytes,
        )
    }

    /// Supply a successful `eml-header` reply for this request after rechecking identity.
    pub fn recognize(self, reply: &[u8]) -> Result<&'a [u8], Error> {
        match reply {
            b"EML1:1\n" => Ok(self.raw),
            b"EML1:0\n" => Err(Error::EmlInvalid),
            _ => Err(Error::EmlRecognition),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_contiguous_commit_advances_saved_progress() {
        let file = FileCheckpoint {
            size: 5,
            offset: 2,
            staged: true,
            processed: false,
        };
        for (start, end) in [(1, 3), (2, 2), (2, 6)] {
            assert_eq!(
                file.commit(Format::Mbox, start, end),
                Err(Error::Checkpoint)
            );
        }
        let unstaged = FileCheckpoint {
            staged: false,
            ..file
        };
        assert_eq!(unstaged.next(Format::Mbox), Err(Error::Checkpoint));
        let empty = FileCheckpoint {
            size: 0,
            offset: 0,
            ..unstaged
        };
        assert_eq!(empty.next(Format::Eml), Ok(NextFile::ReadEml));
        assert_eq!(
            empty.commit(Format::Eml, 0, 0).unwrap().next(Format::Eml),
            Ok(NextFile::Done)
        );
    }

    #[test]
    fn budgets_follow_committed_mbox_bytes_and_pending_eml_files() {
        let mut progress = Progress {
            consumed_bytes: RUN_BYTES,
            ..Progress::default()
        };
        assert_eq!(progress.should_pause(Format::Mbox, 0, RUN_MS), Ok(true));
        assert_eq!(progress.should_pause(Format::Mbox, 1, RUN_MS), Ok(false));
        assert_eq!(
            progress.should_pause(Format::Mbox, RUN_BYTES + 1, 0),
            Err(Error::Checkpoint)
        );
        assert_eq!(progress.should_pause(Format::Eml, 0, RUN_MS + 1), Ok(false));
        progress.remaining = 1;
        assert_eq!(progress.should_pause(Format::Eml, 0, RUN_MS + 1), Ok(true));
    }

    #[test]
    fn rechecks_snapshot_identity_and_rejects_unknown_eml_replies() {
        let sha = "a".repeat(64);
        let file = FileCheckpoint {
            size: 2,
            offset: 1,
            staged: true,
            processed: false,
        };
        let evidence = SnapshotEvidence {
            size: 2,
            sha: &sha,
            before: "restored",
            after: "restored",
        };
        let resume = verify_snapshot(file, &sha, evidence).unwrap();
        assert_eq!(resume.offset, 1);
        assert_eq!(resume.check("changed"), Err(Error::Snapshot));

        let raw = b"Subject: fixture\r\n";
        let eml = EmlSource::new(raw.len() as u64, "selected").unwrap();
        assert_eq!(eml.check(true, "changed"), Err(Error::EmlChanged));
        assert_eq!(
            eml.preview(raw).unwrap().recognize(b"EML1:1\nmore"),
            Err(Error::EmlRecognition)
        );
    }
}
