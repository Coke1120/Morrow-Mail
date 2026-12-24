use std::fmt;

/// Structured error returned by `morrow-fs-guard` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsGuardError {
    pub code: &'static str,
    pub message: String,
    pub transient: bool,
}

impl FsGuardError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            transient: false,
        }
    }

    pub fn transient(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            transient: true,
        }
    }
}

impl fmt::Display for FsGuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for FsGuardError {}
