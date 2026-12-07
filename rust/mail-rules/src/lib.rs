#![forbid(unsafe_code)]

//! Pure inbox rules, vacation settings and scheduled-send transitions.

pub mod confirmed_writes;
pub mod drafts;
pub mod imap;
pub mod ipc;
pub mod net;
pub mod queue;
pub mod rules_store;
pub mod vacation;

mod js;

use serde::Serialize;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Error {
    pub code: &'static str,
    pub message: &'static str,
    pub status: u16,
    pub retryable: bool,
}

impl Error {
    pub const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            status: 0,
            retryable: false,
        }
    }

    const fn invalid(message: &'static str) -> Self {
        Self::new("invalid", message)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

/// Serialize a pure operation in the host's `ok`/`fail` envelope.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Reply<T> {
    Ok { success: bool, data: T },
    Fail { success: bool, error: Error },
}

impl<T> From<Result<T>> for Reply<T> {
    fn from(result: Result<T>) -> Self {
        match result {
            Ok(data) => Self::Ok {
                success: true,
                data,
            },
            Err(error) => Self::Fail {
                success: false,
                error,
            },
        }
    }
}
