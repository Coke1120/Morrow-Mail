#![forbid(unsafe_code)]
//! Pure update policy. The Node host supplies filesystem, clock and IPC observations.

pub mod auth;
pub mod download;
pub mod execution;
pub mod inflate;
pub mod launcher;
pub mod manifest;
pub mod quiescence;

use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error {
    message: &'static str,
    pub code: Option<&'static str>,
}

impl Error {
    const fn new(message: &'static str) -> Self {
        Self {
            message,
            code: None,
        }
    }

    const fn coded(message: &'static str, code: &'static str) -> Self {
        Self {
            message,
            code: Some(code),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

// ECMAScript whitespace, shared by the signature and error-text rules.
const JS_SPACE: &str =
    r"\x09-\x0d \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
