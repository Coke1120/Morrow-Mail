use std::fs;
use std::io::Read;
use std::path::Path;

use morrow_fs_guard::{is_unc_or_network_path, open_regular_file_nofollow};
use morrow_fs_guard::sqlite::SqliteSidecarMode;
use rusqlite::Connection;

use crate::StorageError;

/// Requested SQLite journaling policy for [`crate::MailDbEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalPolicy {
    /// Live profile WAL mode (`journal_mode = WAL`, `synchronous = NORMAL`,
    /// `wal_autocheckpoint = 1000`, `journal_size_limit = 64 MiB`), with
    /// automatic fallback to [`Self::LiveDeleteFallback`] on UNC/network paths
    /// and clean-shutdown settlement back to `DELETE` `[1, 1]`.
    LiveWal,
    /// Live profile `DELETE` mode (`journal_mode = DELETE`, `synchronous = FULL`),
    /// still routed through the Single-Writer Actor to eliminate `SQLITE_BUSY`.
    LiveDeleteFallback,
    /// Synthetic/fixture `DELETE` mode with strict sidecar rejection
    /// (`SqliteSidecarMode::StrictSynthetic`).
    StrictDelete,
}

/// Resolved runtime journal mode after checking UNC/network path safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveJournalMode {
    LiveWal,
    LiveDeleteFallback,
    StrictDelete,
}

impl EffectiveJournalMode {
    pub fn resolve(policy: JournalPolicy, canon_dir: &Path) -> Self {
        match policy {
            JournalPolicy::LiveWal => {
                if is_unc_or_network_path(canon_dir) {
                    Self::LiveDeleteFallback
                } else {
                    Self::LiveWal
                }
            }
            JournalPolicy::LiveDeleteFallback => Self::LiveDeleteFallback,
            JournalPolicy::StrictDelete => Self::StrictDelete,
        }
    }

    pub const fn sidecar_mode(self) -> SqliteSidecarMode {
        match self {
            Self::LiveWal | Self::LiveDeleteFallback => SqliteSidecarMode::LiveSqlite,
            Self::StrictDelete => SqliteSidecarMode::StrictSynthetic,
        }
    }

    pub const fn is_wal(self) -> bool {
        matches!(self, Self::LiveWal)
    }
}

/// Summary of a WAL checkpoint operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WalCheckpointStats {
    pub busy: i64,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
}

/// Configures the writer connection's journal mode and durability pragmas.
pub fn apply_writer_journal_pragmas(
    conn: &Connection,
    mode: EffectiveJournalMode,
    wal_autocheckpoint_pages: i64,
    journal_size_limit_bytes: i64,
) -> Result<(), StorageError> {
    match mode {
        EffectiveJournalMode::LiveWal => {
            let applied: String = conn.pragma_update_and_check(
                None,
                "journal_mode",
                "WAL",
                |row| row.get(0),
            )?;
            if !applied.eq_ignore_ascii_case("wal") {
                return Err(StorageError::new(
                    "mail_db",
                    format!("Failed to enable WAL journal_mode (got {applied})."),
                ));
            }
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.pragma_update(None, "wal_autocheckpoint", wal_autocheckpoint_pages)?;
            conn.pragma_update(None, "journal_size_limit", journal_size_limit_bytes)?;
        }
        EffectiveJournalMode::LiveDeleteFallback | EffectiveJournalMode::StrictDelete => {
            let applied: String = conn.pragma_update_and_check(
                None,
                "journal_mode",
                "DELETE",
                |row| row.get(0),
            )?;
            if !applied.eq_ignore_ascii_case("delete") {
                return Err(StorageError::new(
                    "mail_db",
                    format!("Failed to enable DELETE journal_mode (got {applied})."),
                ));
            }
            conn.pragma_update(None, "synchronous", "FULL")?;
        }
    }
    Ok(())
}

/// Runs a non-blocking `PRAGMA wal_checkpoint(PASSIVE)`.
pub fn run_passive_wal_checkpoint(conn: &Connection) -> Result<WalCheckpointStats, StorageError> {
    let mut stmt = conn.prepare("PRAGMA wal_checkpoint(PASSIVE)")?;
    let stats = stmt.query_row([], |row| {
        Ok(WalCheckpointStats {
            busy: row.get(0)?,
            log_frames: row.get(1)?,
            checkpointed_frames: row.get(2)?,
        })
    })?;
    Ok(stats)
}

/// Settles a `WAL` database cleanly back into single-file `DELETE` mode (`[1, 1]`).
/// Caller MUST have closed all reader connections before calling this function.
pub fn settle_wal_to_delete(conn: &Connection) -> Result<WalCheckpointStats, StorageError> {
    let mut stmt = conn.prepare("PRAGMA wal_checkpoint(TRUNCATE)")?;
    let stats = stmt.query_row([], |row| {
        Ok(WalCheckpointStats {
            busy: row.get(0)?,
            log_frames: row.get(1)?,
            checkpointed_frames: row.get(2)?,
        })
    })?;
    drop(stmt);

    let applied: String =
        conn.pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))?;
    if !applied.eq_ignore_ascii_case("delete") {
        return Err(StorageError::new(
            "mail_db",
            format!("Failed to settle journal_mode back to DELETE (got {applied})."),
        ));
    }
    Ok(stats)
}

/// Estimates the number of frames currently in the `-wal` file on disk.
/// SQLite WAL header is 32 bytes; each frame is `24 + page_size` bytes.
pub fn estimate_wal_frames(db_path: &Path, page_size: u64) -> u64 {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = Path::new(&wal_os);
    let len = match fs::symlink_metadata(wal_path) {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => return 0,
    };
    const WAL_HEADER_BYTES: u64 = 32;
    const FRAME_HEADER_BYTES: u64 = 24;
    let frame_bytes = FRAME_HEADER_BYTES.saturating_add(page_size.max(512));
    len.saturating_sub(WAL_HEADER_BYTES) / frame_bytes
}

/// Reads SQLite header format version bytes `[18, 19]` (`[1, 1]` = DELETE, `[2, 2]` = WAL).
pub fn read_sqlite_header_versions(db_path: &Path) -> Result<[u8; 2], StorageError> {
    let (mut file, _) = open_regular_file_nofollow(db_path)
        .map_err(|e| StorageError::new("mail_db", format!("Failed to read SQLite header: {e}")))?;
    let mut header = [0u8; 20];
    file.read_exact(&mut header)
        .map_err(|e| StorageError::new("mail_db", format!("Short SQLite header: {e}")))?;
    Ok([header[18], header[19]])
}
