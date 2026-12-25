use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

#[cfg(unix)]
use crate::fs_ops::unix_open_flags;
use crate::fs_ops::{ensure_clean_dir_chain, stat_regular_nofollow};
#[cfg(windows)]
use crate::identity::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, GENERIC_READ,
};
use crate::path::validate_single_filename;
use crate::FsGuardError;

/// Default total retry window for transient Windows NTFS `DELETE_PENDING` / sharing-violation errors.
pub const DEFAULT_DELETE_PENDING_RETRY_BUDGET: Duration = Duration::from_secs(5);
const INITIAL_BACKOFF_MS: u64 = 10;
const MAX_BACKOFF_MS: u64 = 50;

/// Controls whether active SQLite journal/WAL sidecars are permitted during open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteSidecarMode {
    /// Reject `-wal`, `-shm`, `-journal`, `.live`, `.tmp`, and non-empty `.journal`/`.journal.pending`.
    StrictSynthetic,
    /// Permit single-link regular `-wal`, `-shm`, `-journal`; still reject `.live`, `.tmp`,
    /// symlinks/reparse points, hardlinks (`nlink > 1`), and non-empty `MORROWJ1` `.journal*`.
    LiveSqlite,
}

/// Configuration for [`open_sqlite_guarded`].
#[derive(Debug, Clone)]
pub struct SqliteOpenOptions {
    pub mode: SqliteSidecarMode,
    pub flags: OpenFlags,
    pub busy_timeout_ms: u64,
    pub cache_size_kib: Option<i64>,
    pub delete_pending_retry_budget: Duration,
}

impl SqliteOpenOptions {
    pub fn read_only(mode: SqliteSidecarMode, busy_timeout_ms: u64) -> Self {
        Self {
            mode,
            flags: OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            busy_timeout_ms,
            cache_size_kib: None,
            delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
        }
    }

    pub fn read_write_create(mode: SqliteSidecarMode, busy_timeout_ms: u64) -> Self {
        Self {
            mode,
            flags: OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            busy_timeout_ms,
            cache_size_kib: None,
            delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
        }
    }

    pub fn with_cache_size_kib(mut self, cache_size_kib: i64) -> Self {
        self.cache_size_kib = Some(cache_size_kib);
        self
    }

    pub fn with_delete_pending_retry_budget(mut self, budget: Duration) -> Self {
        self.delete_pending_retry_budget = budget;
        self
    }
}

fn is_sharing_violation(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        err.raw_os_error() == Some(32)
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

fn is_transient_windows_sidecar_err(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        is_sharing_violation(err) || err.kind() == io::ErrorKind::PermissionDenied
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

fn is_reparse_or_symlink_meta(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn is_single_link_sidecar_meta(meta: &fs::Metadata) -> bool {
    if is_reparse_or_symlink_meta(meta) || !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        // nlink == 0 is allowed when an active writer unlinks a transient rollback journal.
        if meta.nlink() > 1 {
            return false;
        }
    }
    true
}

fn open_sidecar_readonly_nofollow(path: &Path) -> io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(unix_open_flags());
    }
    #[cfg(windows)]
    {
        opts.access_mode(GENERIC_READ | FILE_READ_ATTRIBUTES);
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path)
}

fn verify_sidecar_once(
    canon_dir: &Path,
    db_name: &str,
    mode: SqliteSidecarMode,
) -> Result<(), FsGuardError> {
    for (suffix, journal) in [
        (".journal", true),
        (".journal.pending", true),
        (".live", false),
        (".tmp", false),
        ("-journal", false),
        ("-wal", false),
        ("-shm", false),
    ] {
        let sidecar_name = format!("{db_name}{suffix}");
        let sidecar_path = canon_dir.join(&sidecar_name);
        let transient_allowed = !journal
            && (suffix == "-journal"
                || (mode == SqliteSidecarMode::LiveSqlite && matches!(suffix, "-wal" | "-shm")));

        let lmeta = match fs::symlink_metadata(&sidecar_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                if transient_allowed && is_transient_windows_sidecar_err(&err) {
                    return Err(FsGuardError::transient(
                        "mail_sidecar",
                        "SQLite sidecar is transiently unavailable.",
                    ));
                }
                return Err(FsGuardError::new(
                    "mail_sidecar",
                    "SQLite sidecar failed safety verification.",
                ));
            }
            Ok(meta) => meta,
        };

        if !is_single_link_sidecar_meta(&lmeta) {
            return Err(FsGuardError::new(
                "mail_sidecar",
                "SQLite sidecar is a link, directory, or has extra hard links.",
            ));
        }

        let file = match open_sidecar_readonly_nofollow(&sidecar_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                if transient_allowed && is_transient_windows_sidecar_err(&err) {
                    return Err(FsGuardError::transient(
                        "mail_sidecar",
                        "SQLite sidecar is transiently locked or pending delete.",
                    ));
                }
                return Err(FsGuardError::new(
                    "mail_sidecar",
                    "SQLite sidecar could not be opened safely.",
                ));
            }
            Ok(file) => file,
        };

        let fmeta = file.metadata().map_err(|_| {
            FsGuardError::new("mail_sidecar", "SQLite sidecar metadata unavailable.")
        })?;
        if !is_single_link_sidecar_meta(&fmeta) {
            return Err(FsGuardError::new(
                "mail_sidecar",
                "SQLite sidecar is not a single-link regular file.",
            ));
        }
        #[cfg(unix)]
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return Err(FsGuardError::new(
                "mail_sidecar",
                "SQLite sidecar identity changed during verification.",
            ));
        }
        #[cfg(windows)]
        {
            let info = winapi_util::file::information(&file).map_err(|_| {
                FsGuardError::new("mail_sidecar", "SQLite sidecar metadata unavailable.")
            })?;
            if (info.file_attributes()
                & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
                != 0
                || info.number_of_links() > 1
            {
                return Err(FsGuardError::new(
                    "mail_sidecar",
                    "SQLite sidecar is a reparse point or has extra hard links.",
                ));
            }
        }

        if journal {
            if fmeta.len() == 0 {
                continue;
            }
            return Err(FsGuardError::new(
                "mail_journal",
                "The mail journal needs replay before the database can be opened.",
            ));
        }
        if matches!(suffix, ".live" | ".tmp") {
            return Err(FsGuardError::new(
                "mail_sidecar",
                "Unexpected staging sidecar present beside SQLite database.",
            ));
        }
        if mode == SqliteSidecarMode::LiveSqlite {
            continue;
        }
        if suffix == "-journal" {
            return Err(FsGuardError::transient(
                "mail_sidecar",
                "Active rollback journal present in strict mode.",
            ));
        }
        return Err(FsGuardError::new(
            "mail_sidecar",
            "Active SQLite sidecars are not allowed in strict mode.",
        ));
    }
    Ok(())
}

/// Verify the parent directory and all SQLite/MORROWJ1 sidecars, retrying transient
/// Windows NTFS `DELETE_PENDING` / sharing-violation errors with bounded `10..50ms` backoff.
pub fn verify_sqlite_sidecars(
    dir: &Path,
    filename: &str,
    mode: SqliteSidecarMode,
    retry_budget: Duration,
) -> Result<PathBuf, FsGuardError> {
    validate_single_filename(filename)?;
    let canon_dir = ensure_clean_dir_chain(dir)?;
    let deadline = Instant::now() + retry_budget;
    let mut backoff_ms = INITIAL_BACKOFF_MS;
    loop {
        match verify_sidecar_once(&canon_dir, filename, mode) {
            Ok(()) => return Ok(canon_dir),
            Err(err) if err.transient && Instant::now() < deadline => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let sleep_for = Duration::from_millis(backoff_ms).min(remaining);
                if !sleep_for.is_zero() {
                    thread::sleep(sleep_for);
                }
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
            }
            Err(err) => return Err(err),
        }
    }
}

fn map_main_db_stat_err(err: FsGuardError) -> FsGuardError {
    if err.transient {
        FsGuardError::transient("mail_db", "SQLite database is transiently locked.")
    } else {
        FsGuardError::new(
            "mail_db",
            "SQLite database must be a single-link regular file.",
        )
    }
}

fn verify_main_db_file(
    canon_db_path: &Path,
    allow_create: bool,
) -> Result<(), FsGuardError> {
    match fs::symlink_metadata(canon_db_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if allow_create {
                Ok(())
            } else {
                Err(FsGuardError::new("mail_db", "SQLite database not found."))
            }
        }
        Err(err) if is_sharing_violation(&err) => Err(FsGuardError::transient(
            "mail_db",
            "SQLite database is transiently locked.",
        )),
        Err(_) => Err(FsGuardError::new(
            "mail_db",
            "SQLite database is unavailable.",
        )),
        Ok(_) => stat_regular_nofollow(canon_db_path)
            .map(|_| ())
            .map_err(map_main_db_stat_err),
    }
}

/// Open a SQLite database after verifying its parent directory, main file, and sidecars,
/// enforcing `SQLITE_OPEN_NOFOLLOW | SQLITE_OPEN_NO_MUTEX`, `SQLITE_DBCONFIG_DEFENSIVE = true`,
/// `PRAGMA trusted_schema = OFF`, `PRAGMA temp_store = MEMORY`, and `busy_timeout`.
pub fn open_sqlite_guarded(
    dir: &Path,
    filename: &str,
    options: &SqliteOpenOptions,
) -> Result<Connection, FsGuardError> {
    let canon_dir = verify_sqlite_sidecars(
        dir,
        filename,
        options.mode,
        options.delete_pending_retry_budget,
    )?;
    let canon_db_path = canon_dir.join(filename);
    let allow_create = options.flags.contains(OpenFlags::SQLITE_OPEN_CREATE);

    let deadline = Instant::now() + options.delete_pending_retry_budget;
    let mut backoff_ms = INITIAL_BACKOFF_MS;
    let flags =
        options.flags | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let conn = loop {
        match verify_main_db_file(&canon_db_path, allow_create) {
            Ok(()) => {}
            Err(err) if err.transient && Instant::now() < deadline => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(Duration::from_millis(backoff_ms).min(remaining));
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
                continue;
            }
            Err(err) => return Err(err),
        }

        match Connection::open_with_flags(&canon_db_path, flags) {
            Ok(conn) => break conn,
            Err(err)
                if options.mode == SqliteSidecarMode::LiveSqlite
                    && matches!(
                        err.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::CannotOpen
                        )
                    )
                    && Instant::now() < deadline =>
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(Duration::from_millis(backoff_ms).min(remaining));
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
            }
            Err(_) => {
                return Err(FsGuardError::new(
                    "mail_db",
                    "SQLite database could not be opened.",
                ));
            }
        }
    };

    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(|_| {
            FsGuardError::new("mail_db", "Failed to enable SQLITE_DBCONFIG_DEFENSIVE.")
        })?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|_| FsGuardError::new("mail_db", "Failed to disable trusted_schema."))?;
    conn.pragma_update(None, "temp_store", "MEMORY")
        .map_err(|_| FsGuardError::new("mail_db", "Failed to configure temp_store."))?;
    conn.busy_timeout(Duration::from_millis(options.busy_timeout_ms))
        .map_err(|_| FsGuardError::new("mail_db", "Failed to configure busy_timeout."))?;
    if let Some(cache_kib) = options.cache_size_kib {
        conn.pragma_update(None, "cache_size", cache_kib)
            .map_err(|_| FsGuardError::new("mail_db", "Failed to configure cache_size."))?;
    }
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SQLITE_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct SqliteTempDir(PathBuf);

    impl SqliteTempDir {
        fn new(label: &str) -> Self {
            let seq = SQLITE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-fs-guard-sqlite-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let canonical = fs::canonicalize(&dir).unwrap_or(dir);
            Self(canonical)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for SqliteTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn open_sqlite_guarded_applies_defensive_config_and_pragmas() {
        let dir = SqliteTempDir::new("pragmas");
        let opts = SqliteOpenOptions::read_write_create(SqliteSidecarMode::LiveSqlite, 3500)
            .with_cache_size_kib(-16384);
        let conn = open_sqlite_guarded(dir.path(), "mail.sqlite", &opts).unwrap();

        let defensive = conn.db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE).unwrap();
        assert!(defensive, "SQLITE_DBCONFIG_DEFENSIVE must be enabled");

        let trusted_schema: i64 = conn
            .pragma_query_value(None, "trusted_schema", |row| row.get(0))
            .unwrap();
        assert_eq!(trusted_schema, 0, "trusted_schema must be OFF");

        let temp_store: i64 = conn
            .pragma_query_value(None, "temp_store", |row| row.get(0))
            .unwrap();
        assert_eq!(temp_store, 2, "temp_store must be MEMORY (2)");

        let busy_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 3500);
    }

    #[test]
    fn open_sqlite_guarded_rejects_non_empty_journal_and_unsafe_sidecars() {
        let dir = SqliteTempDir::new("sidecars");
        let opts_live = SqliteOpenOptions::read_write_create(SqliteSidecarMode::LiveSqlite, 1000)
            .with_delete_pending_retry_budget(Duration::from_millis(50));
        let conn = open_sqlite_guarded(dir.path(), "mail.sqlite", &opts_live).unwrap();
        conn.execute_batch("CREATE TABLE t(x INT); INSERT INTO t VALUES (1);")
            .unwrap();
        drop(conn);

        // Non-empty MORROWJ1 .journal must fail with mail_journal.
        let journal = dir.path().join("mail.sqlite.journal");
        fs::write(&journal, b"MORROWJ1").unwrap();
        let err = open_sqlite_guarded(dir.path(), "mail.sqlite", &opts_live).unwrap_err();
        assert_eq!(err.code, "mail_journal");
        fs::remove_file(&journal).unwrap();

        // Hardlinked -wal must be rejected even in LiveSqlite mode.
        let wal = dir.path().join("mail.sqlite-wal");
        let wal_alias = dir.path().join("wal-alias");
        fs::write(&wal, b"wal-bytes").unwrap();
        fs::hard_link(&wal, &wal_alias).unwrap();
        let err = open_sqlite_guarded(dir.path(), "mail.sqlite", &opts_live).unwrap_err();
        assert_eq!(err.code, "mail_sidecar");
        fs::remove_file(&wal_alias).unwrap();

        // Single-link -wal is rejected in StrictSynthetic, allowed in LiveSqlite.
        let opts_strict =
            SqliteOpenOptions::read_only(SqliteSidecarMode::StrictSynthetic, 1000)
                .with_delete_pending_retry_budget(Duration::from_millis(50));
        let err = open_sqlite_guarded(dir.path(), "mail.sqlite", &opts_strict).unwrap_err();
        assert_eq!(err.code, "mail_sidecar");
        fs::remove_file(&wal).unwrap();

        // Symlinked DB file must be rejected.
        #[cfg(unix)]
        {
            let link_db = dir.path().join("link.sqlite");
            std::os::unix::fs::symlink(dir.path().join("mail.sqlite"), &link_db).unwrap();
            let err = open_sqlite_guarded(dir.path(), "link.sqlite", &opts_live).unwrap_err();
            assert_eq!(err.code, "mail_db");
        }
    }

    #[test]
    fn verify_main_db_file_preserves_transient_stat_errors() {
        let transient = map_main_db_stat_err(FsGuardError::transient(
            "saved-location-unavailable",
            "The file is transiently locked.",
        ));
        assert_eq!(transient.code, "mail_db");
        assert!(transient.transient);

        let permanent = map_main_db_stat_err(FsGuardError::new(
            "saved-location-unavailable",
            "The file has unexpected extra links.",
        ));
        assert_eq!(permanent.code, "mail_db");
        assert!(!permanent.transient);

        #[cfg(windows)]
        {
            assert!(is_sharing_violation(&io::Error::from_raw_os_error(32)));
            assert!(!is_sharing_violation(&io::Error::new(
                io::ErrorKind::NotFound,
                "missing"
            )));
        }
    }
}
