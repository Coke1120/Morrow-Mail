use std::fmt;

use morrow_fs_guard::FsGuardError;

/// Structured error returned by `morrow-storage-core` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageError {
    pub code: &'static str,
    pub message: String,
    pub transient: bool,
}

impl StorageError {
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

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for StorageError {}

impl From<FsGuardError> for StorageError {
    fn from(err: FsGuardError) -> Self {
        Self {
            code: err.code,
            message: err.message,
            transient: err.transient,
        }
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(err: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(code, _) = &err {
            match code.code {
                rusqlite::ErrorCode::OperationInterrupted => {
                    return Self::new("mail_cancelled", "SQLite operation was cancelled.");
                }
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
                    return Self::transient("mail_busy", format!("SQLite database busy: {err}"));
                }
                _ => {}
            }
        }
        Self::new("mail_db", format!("SQLite error: {err}"))
    }
}
