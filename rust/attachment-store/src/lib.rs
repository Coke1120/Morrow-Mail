#![forbid(unsafe_code)]
//! Standalone attachment policies. Callers supply clocks, tokens and filesystem observations.

pub mod body_progress;
pub mod cache;
pub mod eml_preview;
pub mod filename;
pub mod fs_nofollow;
pub mod ipc;
pub mod preview;
pub mod requests;
pub mod save_list;
pub mod saved_location;
pub mod store;
pub mod zip_pack;

mod js;

pub const MIB: usize = 1024 * 1024;
pub const FILE_BYTES: usize = 64 * MIB;
pub const ZIP_BYTES: usize = 128 * MIB;

/// Encodes binary IPC payloads using standard padded RFC 4648 Base64 inside the
/// canonical `{ "type": "Buffer", "encoding": "base64", "data": "<b64>" }` envelope.
pub fn encode_ipc_bytes(bytes: &[u8]) -> serde_json::Value {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    serde_json::json!({
        "type": "Buffer",
        "encoding": "base64",
        "data": STANDARD.encode(bytes),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Error {
    pub code: &'static str,
    pub message: &'static str,
}

impl Error {
    pub(crate) const fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }
}

// Evidence shared by reviewed directories and regular files. Keep nanoseconds integral.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryIdentity {
    pub dev: u64,
    pub ino: u64,
    pub birthtime_ns: i128,
}
