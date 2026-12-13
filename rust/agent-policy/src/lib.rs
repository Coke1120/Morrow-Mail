#![forbid(unsafe_code)]

//! Policies over captured Agent and Email Brain inputs. The host owns explicit
//! user actions, current-state reads, storage, cancellation and provider I/O.
//! JSON inputs are decoded by the caller. Clipped output carries UTF-16 code
//! units where JavaScript slicing can split a surrogate pair.

pub mod config;
pub mod consent;
pub mod context;
pub mod ipc;
pub mod persona;
pub mod provider;
pub mod refresh;

mod chatgpt;
mod js;
mod runtime;

use serde::Serialize;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Error {
    pub code: Option<&'static str>,
    pub message: String,
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    fn coded(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
