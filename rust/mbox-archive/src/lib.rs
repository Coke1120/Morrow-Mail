#![forbid(unsafe_code)]

//! Archive policies for a caller that owns file identity, cancellation, and durable writes.
//! Binary-only helpers supply LF boundaries (`mbox-scan`), body quoting (`mboxrd-frame`),
//! and EML header recognition (`eml-header`).

pub mod export;
pub mod import;
pub mod ipc;
mod mime;
pub mod reader;
mod store;

use sha2::{Digest, Sha256};
use std::fmt::Write;

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
pub const HEADER_LIMIT: usize = 256 * 1024;
pub const MESSAGE_LIMIT: usize = 32 * 1024 * 1024;

fn sha256(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

fn is_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The legacy receipt namespace belongs to the original bytes in either input format.
pub fn content_key(bytes: &[u8]) -> String {
    format!("mbox-v1:{}", sha256(bytes))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint<'a> {
    pub generation: &'a str,
    pub sequence: u64,
}

impl Checkpoint<'_> {
    /// Compare the published state with the state returned by a successful storage replay.
    /// The storage engine verifies journal frames, applies transactions and repairs active tails.
    pub fn replayed_transactions(self, recovered: Self) -> Option<u64> {
        if self.generation.is_empty()
            || self.generation != recovered.generation
            || recovered.sequence > MAX_SAFE_INTEGER
        {
            return None;
        }
        recovered.sequence.checked_sub(self.sequence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovered_checkpoint_stays_in_its_generation_and_safe_number_range() {
        let before = Checkpoint {
            generation: "fixture",
            sequence: MAX_SAFE_INTEGER - 1,
        };
        assert_eq!(before.replayed_transactions(before), Some(0));
        assert_eq!(
            before.replayed_transactions(Checkpoint {
                sequence: MAX_SAFE_INTEGER,
                ..before
            }),
            Some(1)
        );
        assert_eq!(
            before.replayed_transactions(Checkpoint {
                sequence: MAX_SAFE_INTEGER + 1,
                ..before
            }),
            None
        );
        assert_eq!(
            before.replayed_transactions(Checkpoint {
                sequence: 0,
                ..before
            }),
            None
        );
        assert_eq!(
            before.replayed_transactions(Checkpoint {
                generation: "other",
                ..before
            }),
            None
        );
    }
}
