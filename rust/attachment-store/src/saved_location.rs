use serde_json::Value;

use crate::filename::{controls, PathStyle};
use crate::{EntryIdentity, Error};

const TTL_MS: u32 = 300_000;
const UNAVAILABLE: Error = Error::new(
    "saved-location-unavailable",
    "This save location is no longer available. The file may have moved or changed.",
);

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderFrame {
    pub owner_url: Option<String>,
    pub frame_url: Option<String>,
    pub main_frame: bool,
    pub destroyed: bool,
    pub detached: bool,
}

impl ReaderFrame {
    fn allowed(&self, reader_url: &str) -> bool {
        if self.destroyed || self.detached || !self.main_frame || self.owner_url != self.frame_url {
            return false;
        }
        let Some(url) = &self.frame_url else {
            return false;
        };
        let page = url.split('#').next().unwrap_or_default();
        matches!(page.strip_prefix(reader_url), Some("" | "?role=reader"))
    }
}

/// Capture from the writing handle. Confirmation uses a fresh no-follow file observation.
#[derive(Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub entry: EntryIdentity,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    pub size: u64,
}

pub struct SavedFile {
    pub target: String,
    pub identity: FileIdentity,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicReceipt {
    pub token: String,
    pub filename: String,
    pub expires_in_ms: u32,
}

struct Receipt {
    token: String,
    file: SavedFile,
    expires: f64,
}

pub struct RevealCheck {
    generation: u64,
    receipt: Receipt,
}

impl RevealCheck {
    pub fn target(&self) -> &str {
        &self.receipt.file.target
    }
}

/// Keep one instance per live owner and advance its generation on main-frame navigation.
pub struct SavedLocations {
    reader_url: String,
    style: PathStyle,
    generation: u64,
    receipt: Option<Receipt>,
}

impl SavedLocations {
    pub fn new(reader_url: String, style: PathStyle) -> Self {
        Self {
            reader_url,
            style,
            generation: 0,
            receipt: None,
        }
    }

    pub fn navigated(&mut self) {
        self.generation += 1;
        self.receipt = None;
    }

    pub fn capture(&mut self, frame: &ReaderFrame) -> Option<u64> {
        if !frame.allowed(&self.reader_url) {
            return None;
        }
        self.navigated();
        Some(self.generation)
    }

    pub fn finish(
        &mut self,
        generation: u64,
        frame: &ReaderFrame,
        file: SavedFile,
        token: String,
        now: f64,
    ) -> Option<PublicReceipt> {
        if self.generation != generation
            || !frame.allowed(&self.reader_url)
            || !self.style.is_absolute(&file.target)
            || file.identity.entry.ino == 0
        {
            return None;
        }
        let filename = controls()
            .replace_all(self.style.basename(&file.target), "�")
            .into_owned();
        let public = PublicReceipt {
            token: token.clone(),
            filename,
            expires_in_ms: TTL_MS,
        };
        self.receipt = Some(Receipt {
            token,
            file,
            expires: now + f64::from(TTL_MS),
        });
        Some(public)
    }

    pub fn begin_reveal(
        &mut self,
        frame: &ReaderFrame,
        params: &Value,
        now: f64,
    ) -> Result<RevealCheck, Error> {
        let token = params
            .as_object()
            .filter(|p| p.len() == 1)
            .and_then(|p| p.get("token"))
            .and_then(Value::as_str);
        if !frame.allowed(&self.reader_url)
            || !self
                .receipt
                .as_ref()
                .is_some_and(|r| Some(r.token.as_str()) == token)
        {
            return Err(UNAVAILABLE);
        }
        let receipt = self.receipt.take().expect("matching receipt");
        if receipt.expires <= now {
            return Err(UNAVAILABLE);
        }
        Ok(RevealCheck {
            generation: self.generation,
            receipt,
        })
    }

    pub fn confirm_reveal(
        &self,
        check: RevealCheck,
        frame: &ReaderFrame,
        current: Option<&FileIdentity>,
        now: f64,
    ) -> Result<String, Error> {
        if current != Some(&check.receipt.file.identity)
            || self.generation != check.generation
            || check.receipt.expires <= now
            || !frame.allowed(&self.reader_url)
        {
            return Err(UNAVAILABLE);
        }
        Ok(check.receipt.file.target)
    }
}
