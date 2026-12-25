//! Local mail state actions, undo-op CAS journaling, Unread deferred-removal generation
//! tracking, and snooze timestamp bounds in `mail.sqlite`.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode, DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_ipc_dispatcher::cancel::CancelToken;
use morrow_storage_core::{MailDbEngine, ReadLane, StorageError, WritePriority};
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

const SNOOZE_MAX_MS: i64 = 365 * 24 * 60 * 60 * 1000;
/// Local 0ms Undo grace window (ms) for destructive/move actions before background remote settlement.
pub const LOCAL_UNDO_GRACE_MS: i64 = 4_000;
const RO_BUSY_TIMEOUT_MS: u64 = 5_000;
const RW_DEFAULT_BUSY_TIMEOUT_MS: u64 = 5_000;
const RW_RETRY_STEP_BUSY_TIMEOUT_MS: u64 = 1_300;
const MAX_TX_RETRY_ATTEMPTS: usize = 4;
const MAX_TX_RETRY_BUDGET_MS: u64 = 5_500;
const MAX_DB_CACHE_ENTRIES: usize = 128;

const SCHEMA_INIT_SQL: &str = "CREATE TABLE IF NOT EXISTS snooze (
    account_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    until_iso TEXT NOT NULL,
    PRIMARY KEY (account_id, thread_id)
);
CREATE TABLE IF NOT EXISTS ops (
    id TEXT PRIMARY KEY,
    payload_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS mail_actions (
    id TEXT PRIMARY KEY,
    batch_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    intent_json TEXT NOT NULL,
    prior_json TEXT NOT NULL,
    prior_row_json TEXT,
    source_json TEXT NOT NULL,
    phase TEXT NOT NULL,
    receipt TEXT,
    error TEXT,
    undo_op_id TEXT,
    created_at INTEGER NOT NULL,
    reconciled_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_mail_actions_message_generation
    ON mail_actions(message_id, generation DESC);
CREATE INDEX IF NOT EXISTS idx_mail_actions_message_open_phase
    ON mail_actions(message_id, phase) WHERE phase <> 'closed';
CREATE INDEX IF NOT EXISTS idx_mail_actions_open_phase_account
    ON mail_actions(phase, account_id, created_at ASC, generation ASC) WHERE phase <> 'closed';";

#[derive(Debug, Clone)]
pub struct StateError {
    pub code: &'static str,
    pub message: String,
}

impl StateError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
struct MessageRow {
    id: String,
    account_id: String,
    folder_path: String,
    uid: i64,
    uid_validity: i64,
    rfc_message_id: String,
    gmail_id: String,
    unread: i64,
    starred: i64,
    is_draft: i64,
}

#[derive(Debug, Clone)]
struct ActionRow {
    id: String,
    #[allow(dead_code)]
    batch_id: String,
    message_id: String,
    account_id: String,
    generation: i64,
    intent: Value,
    prior: Value,
    prior_row: Option<Value>,
    phase: String,
    receipt: Option<String>,
    reconciled_at: Option<i64>,
}

fn next_id(prefix: &str) -> String {
    static COUNTER: OnceLock<Mutex<u64>> = OnceLock::new();
    let seq = {
        let mut guard = COUNTER.get_or_init(|| Mutex::new(1)).lock().unwrap();
        let val = *guard;
        *guard += 1;
        val
    };
    let ts = now_millis();
    format!("{prefix}-{ts:x}-{seq}")
}

fn next_clock() -> i64 {
    static CLOCK: OnceLock<Mutex<i64>> = OnceLock::new();
    let mut guard = CLOCK.get_or_init(|| Mutex::new(0)).lock().unwrap();
    *guard += 1;
    *guard
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    let _ = meta;
    false
}

fn is_safe_regular_file(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() || !meta.is_file() || is_reparse_point(meta) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DbFileIdentity {
    path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    creation_time: u64,
}

impl DbFileIdentity {
    fn from_path_and_meta(path: PathBuf, meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                path,
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            Self {
                path,
                creation_time: meta.creation_time(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = meta;
            Self { path }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TableSchemaCaps {
    accounts_mail_transport: bool,
    messages_rfc_message_id: bool,
    messages_gmail_id: bool,
    messages_draft_pending: bool,
    folders_unread: bool,
    folders_total: bool,
    folders_provider_id: bool,
    mail_actions_reconciled_at: bool,
    gmail_messages_exists: bool,
    gmail_messages_local_uid: bool,
    inbox_rules_exists: bool,
}

impl TableSchemaCaps {
    fn probe(conn: &Connection) -> Self {
        let gmail_messages_exists = table_exists(conn, "gmail_messages");
        Self {
            accounts_mail_transport: column_exists(conn, "accounts", "mail_transport"),
            messages_rfc_message_id: column_exists(conn, "messages", "rfc_message_id"),
            messages_gmail_id: column_exists(conn, "messages", "gmail_id"),
            messages_draft_pending: column_exists(conn, "messages", "draft_pending"),
            folders_unread: column_exists(conn, "folders", "unread"),
            folders_total: column_exists(conn, "folders", "total"),
            folders_provider_id: column_exists(conn, "folders", "provider_id"),
            mail_actions_reconciled_at: column_exists(conn, "mail_actions", "reconciled_at"),
            gmail_messages_exists,
            gmail_messages_local_uid: gmail_messages_exists
                && column_exists(conn, "gmail_messages", "local_uid"),
            inbox_rules_exists: table_exists(conn, "inbox_rules"),
        }
    }
}

struct DbWriteBucket {
    locked: Mutex<bool>,
    cv: Condvar,
    foreground_waiting: AtomicUsize,
}

impl DbWriteBucket {
    fn new() -> Self {
        Self {
            locked: Mutex::new(false),
            cv: Condvar::new(),
            foreground_waiting: AtomicUsize::new(0),
        }
    }
}

pub struct MailDbWriteGuard {
    bucket: Arc<DbWriteBucket>,
}

impl Drop for MailDbWriteGuard {
    fn drop(&mut self) {
        let mut locked = self
            .bucket
            .locked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *locked = false;
        self.bucket.cv.notify_all();
    }
}

struct ForegroundWaiterGuard<'a> {
    bucket: &'a DbWriteBucket,
}

impl<'a> ForegroundWaiterGuard<'a> {
    fn new(bucket: &'a DbWriteBucket) -> Self {
        bucket.foreground_waiting.fetch_add(1, Ordering::AcqRel);
        GLOBAL_FOREGROUND_WAITING.fetch_add(1, Ordering::AcqRel);
        Self { bucket }
    }
}

impl Drop for ForegroundWaiterGuard<'_> {
    fn drop(&mut self) {
        self.bucket
            .foreground_waiting
            .fetch_sub(1, Ordering::AcqRel);
        GLOBAL_FOREGROUND_WAITING.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedDbSchema {
    schema_version: i64,
    caps: TableSchemaCaps,
}

static GLOBAL_FOREGROUND_WAITING: AtomicUsize = AtomicUsize::new(0);
static DB_WRITE_BUCKETS: OnceLock<Mutex<HashMap<PathBuf, Arc<DbWriteBucket>>>> = OnceLock::new();
static INITIALIZED_DBS: OnceLock<Mutex<HashMap<DbFileIdentity, CachedDbSchema>>> = OnceLock::new();

fn db_write_bucket(canonical_db_path: &Path) -> Arc<DbWriteBucket> {
    let mut map = DB_WRITE_BUCKETS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(bucket) = map.get(canonical_db_path) {
        return Arc::clone(bucket);
    }
    if map.len() >= MAX_DB_CACHE_ENTRIES {
        map.retain(|_, bucket| Arc::strong_count(bucket) > 1);
    }
    let bucket = Arc::new(DbWriteBucket::new());
    map.insert(canonical_db_path.to_path_buf(), Arc::clone(&bucket));
    bucket
}

fn acquire_db_write_gate(canonical_db_path: &Path, foreground: bool) -> MailDbWriteGuard {
    let bucket = db_write_bucket(canonical_db_path);
    let _waiter = if foreground {
        Some(ForegroundWaiterGuard::new(&bucket))
    } else {
        None
    };
    let mut locked = bucket
        .locked
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while *locked || (!foreground && bucket.foreground_waiting.load(Ordering::Acquire) > 0) {
        locked = bucket
            .cv
            .wait(locked)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *locked = true;
    drop(locked);
    drop(_waiter);
    MailDbWriteGuard { bucket }
}

pub fn lock_mail_db_write(
    profile_dir: &Path,
    foreground: bool,
) -> Result<MailDbWriteGuard, StateError> {
    let identity = validate_and_identify_mail_db(profile_dir)?;
    Ok(acquire_db_write_gate(&identity.path, foreground))
}

pub fn foreground_write_waiting_count(profile_dir: &Path) -> usize {
    let Ok(canonical_dir) = fs::canonicalize(profile_dir) else {
        return 0;
    };
    let db_path = canonical_dir.join("mail.sqlite");
    let map = DB_WRITE_BUCKETS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.get(&db_path)
        .map(|bucket| bucket.foreground_waiting.load(Ordering::Acquire))
        .unwrap_or(0)
}

pub fn any_foreground_write_waiting() -> bool {
    GLOBAL_FOREGROUND_WAITING.load(Ordering::Acquire) > 0
}

fn read_schema_version(conn: &Connection) -> Option<i64> {
    conn.pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))
        .ok()
}

fn lookup_initialized_db_entry(identity: &DbFileIdentity) -> Option<CachedDbSchema> {
    let map = INITIALIZED_DBS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.get(identity).copied()
}

fn lookup_initialized_db(identity: &DbFileIdentity, schema_version: i64) -> Option<TableSchemaCaps> {
    lookup_initialized_db_entry(identity)
        .filter(|entry| entry.schema_version == schema_version)
        .map(|entry| entry.caps)
}

fn record_initialized_db(identity: DbFileIdentity, entry: CachedDbSchema) {
    let mut map = INITIALIZED_DBS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if map.len() >= MAX_DB_CACHE_ENTRIES && !map.contains_key(&identity) {
        map.clear();
    }
    map.insert(identity, entry);
}

fn is_sqlite_busy_or_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn sanitized_sqlite_error_tag(err: &rusqlite::Error) -> String {
    match err.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy) => "sqlite_busy".to_string(),
        Some(ErrorCode::DatabaseLocked) => "sqlite_locked".to_string(),
        Some(ErrorCode::ReadOnly) => "sqlite_readonly".to_string(),
        Some(ErrorCode::DiskFull) => "sqlite_full".to_string(),
        Some(ErrorCode::DatabaseCorrupt) => "sqlite_corrupt".to_string(),
        Some(ErrorCode::SystemIoFailure) => "sqlite_ioerr".to_string(),
        Some(ErrorCode::ConstraintViolation) => "sqlite_constraint".to_string(),
        Some(ErrorCode::CannotOpen) => "sqlite_cantopen".to_string(),
        Some(code) => format!("sqlite_err_{}", code as i32),
        None => "sqlite_error".to_string(),
    }
}

fn retry_jitter_ms(attempt: usize) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let seq = next_clock() as u64;
    15 + ((nanos ^ seq.wrapping_mul(31) ^ ((attempt as u64).wrapping_mul(17))) % 46)
}

struct RestoreRwBusyTimeout<'a>(&'a Connection);

impl Drop for RestoreRwBusyTimeout<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .busy_timeout(Duration::from_millis(RW_DEFAULT_BUSY_TIMEOUT_MS));
    }
}

fn execute_batch_with_busy_retry(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    let _restore_timeout = RestoreRwBusyTimeout(conn);
    let started = Instant::now();
    let budget = Duration::from_millis(MAX_TX_RETRY_BUDGET_MS);
    let mut last_err: Option<rusqlite::Error> = None;
    for attempt in 0..MAX_TX_RETRY_ATTEMPTS {
        let elapsed = started.elapsed();
        let remaining = budget.saturating_sub(elapsed);
        if attempt > 0 && remaining < Duration::from_millis(50) {
            break;
        }
        let step_timeout = Duration::from_millis(RW_RETRY_STEP_BUSY_TIMEOUT_MS)
            .min(remaining.max(Duration::from_millis(50)));
        let _ = conn.busy_timeout(step_timeout);
        match conn.execute_batch(sql) {
            Ok(()) => return Ok(()),
            Err(err) if is_sqlite_busy_or_locked(&err) && attempt + 1 < MAX_TX_RETRY_ATTEMPTS => {
                last_err = Some(err);
                let remaining_after = budget.saturating_sub(started.elapsed());
                if remaining_after < Duration::from_millis(50) {
                    break;
                }
                let jitter = Duration::from_millis(retry_jitter_ms(attempt)).min(remaining_after);
                std::thread::sleep(jitter);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        )
    }))
}

fn validate_and_identify_mail_db(profile_dir: &Path) -> Result<DbFileIdentity, StateError> {
    match fs::symlink_metadata(profile_dir) {
        Ok(dir_meta) => {
            if !dir_meta.is_dir()
                || dir_meta.file_type().is_symlink()
                || is_reparse_point(&dir_meta)
            {
                return Err(StateError::new(
                    "mail_db",
                    "Synthetic database is unavailable.",
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(StateError::new(
                "mail_not_ready",
                "Local mail is still opening. Try again when the mailbox is ready.",
            ));
        }
        Err(_) => {
            return Err(StateError::new(
                "mail_db",
                "Synthetic database is unavailable.",
            ));
        }
    }
    let canonical_dir = fs::canonicalize(profile_dir)
        .map_err(|_| StateError::new("mail_db", "Synthetic database is unavailable."))?;
    let path = canonical_dir.join("mail.sqlite");
    let db_meta = match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !is_safe_regular_file(&meta) {
                return Err(StateError::new(
                    "mail_db",
                    "Synthetic database is unavailable.",
                ));
            }
            meta
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(StateError::new(
                "mail_not_ready",
                "Local mail is still opening. Try again when the mailbox is ready.",
            ));
        }
        Err(_) => {
            return Err(StateError::new(
                "mail_db",
                "Synthetic database is unavailable.",
            ));
        }
    };
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = canonical_dir.join(format!("mail.sqlite{suffix}"));
        match fs::symlink_metadata(&sidecar) {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Ok(meta) if is_safe_regular_file(&meta) => {}
            _ => {
                return Err(StateError::new(
                    "mail_db",
                    "Synthetic database is unavailable.",
                ));
            }
        }
    }
    Ok(DbFileIdentity::from_path_and_meta(path, &db_meta))
}

fn map_storage_error(err: StorageError) -> StateError {
    match err.code {
        "mail_cancelled" => StateError::new("cancelled", "Request was cancelled."),
        "mail_not_ready" | "mail_shutdown" | "mail_closed" => StateError::new(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ),
        _ => StateError::new("mail_db", "Synthetic database is unavailable."),
    }
}

fn open_mail_db_raw(
    profile_dir: &Path,
    flags: OpenFlags,
    busy_timeout_ms: u64,
) -> Result<(Connection, DbFileIdentity), StateError> {
    let identity = validate_and_identify_mail_db(profile_dir)?;
    let parent_dir = identity
        .path
        .parent()
        .ok_or_else(|| StateError::new("mail_db", "Synthetic database is unavailable."))?;
    let opts = SqliteOpenOptions {
        mode: SqliteSidecarMode::LiveSqlite,
        flags: flags | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        busy_timeout_ms,
        cache_size_kib: None,
        delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    };
    let conn = open_sqlite_guarded(parent_dir, "mail.sqlite", &opts)
        .map_err(|_| StateError::new("mail_db", "Synthetic database could not be opened."))?;
    conn.set_prepared_statement_cache_capacity(64);
    Ok((conn, identity))
}

fn ensure_mailbox_state_schema(conn: &Connection) -> Result<(), StateError> {
    if has_required_mailbox_state_schema(conn) {
        return Ok(());
    }
    execute_batch_with_busy_retry(conn, SCHEMA_INIT_SQL).map_err(|err| {
        StateError::new(
            "mail_db",
            format!(
                "Mailbox state schema initialization failed. ({})",
                sanitized_sqlite_error_tag(&err)
            ),
        )
    })?;
    if !column_exists(conn, "mail_actions", "reconciled_at") {
        if let Err(err) = execute_batch_with_busy_retry(
            conn,
            "ALTER TABLE mail_actions ADD COLUMN reconciled_at INTEGER;",
        ) {
            let is_duplicate = !is_sqlite_busy_or_locked(&err)
                && err
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("duplicate column name");
            if !is_duplicate {
                return Err(StateError::new(
                    "mail_db",
                    format!(
                        "Mailbox state schema migration failed. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn index_exists(conn: &Connection, index: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
        [index],
        |r| r.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .unwrap_or(false)
}

fn has_required_mailbox_state_schema(conn: &Connection) -> bool {
    table_exists(conn, "snooze")
        && table_exists(conn, "ops")
        && table_exists(conn, "mail_actions")
        && index_exists(conn, "idx_mail_actions_message_generation")
        && index_exists(conn, "idx_mail_actions_message_open_phase")
        && column_exists(conn, "mail_actions", "reconciled_at")
}

fn open_ro_mail_db_with_caps(
    profile_dir: &Path,
) -> Result<(Connection, TableSchemaCaps), StateError> {
    let (conn, identity) = open_mail_db_raw(
        profile_dir,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        RO_BUSY_TIMEOUT_MS,
    )?;
    let caps = read_schema_version(&conn)
        .and_then(|sv| lookup_initialized_db(&identity, sv))
        .unwrap_or_else(|| TableSchemaCaps::probe(&conn));
    Ok((conn, caps))
}

fn open_rw_mail_db_locked(
    profile_dir: &Path,
    foreground: bool,
) -> Result<(Connection, TableSchemaCaps, MailDbWriteGuard), StateError> {
    let (conn, identity) = open_mail_db_raw(
        profile_dir,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        RW_DEFAULT_BUSY_TIMEOUT_MS,
    )?;
    let gate = acquire_db_write_gate(&identity.path, foreground);
    let schema_version = read_schema_version(&conn);
    let cached_entry = lookup_initialized_db_entry(&identity);
    if let (Some(sv), Some(entry)) = (schema_version, cached_entry) {
        if entry.schema_version == sv {
            return Ok((conn, entry.caps, gate));
        }
    }
    ensure_mailbox_state_schema(&conn)?;
    let caps = TableSchemaCaps::probe(&conn);
    if let Some(final_sv) = read_schema_version(&conn) {
        record_initialized_db(
            identity,
            CachedDbSchema {
                schema_version: final_sv,
                caps,
            },
        );
    }
    Ok((conn, caps, gate))
}

#[cfg(test)]
fn open_rw_mail_db(profile_dir: &Path) -> Result<Connection, StateError> {
    open_rw_mail_db_locked(profile_dir, true).map(|(conn, _, _)| conn)
}

fn with_optional_engine_read<T, F>(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    lane: ReadLane,
    f: F,
) -> Result<T, StateError>
where
    F: FnOnce(&Connection, TableSchemaCaps) -> Result<T, StateError>,
{
    if let Some(eng) = engine {
        return eng
            .read(lane, None, |conn| {
                let caps = TableSchemaCaps::probe(conn);
                Ok(f(conn, caps))
            })
            .map_err(map_storage_error)?;
    }
    let (conn, caps) = open_ro_mail_db_with_caps(profile_dir)?;
    f(&conn, caps)
}

fn with_optional_engine_write<T, F>(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    priority: WritePriority,
    f: F,
) -> Result<T, StateError>
where
    T: Send + 'static,
    F: FnOnce(&Connection, TableSchemaCaps) -> Result<T, StateError> + Send + 'static,
{
    if let Some(eng) = engine {
        return eng
            .write_raw(priority, move |conn| {
                let inner = (|| -> Result<T, StateError> {
                    ensure_mailbox_state_schema(conn)?;
                    let caps = TableSchemaCaps::probe(conn);
                    f(conn, caps)
                })();
                Ok(inner)
            })
            .map_err(map_storage_error)?;
    }
    let foreground = matches!(priority, WritePriority::Foreground);
    let (conn, caps, gate) = open_rw_mail_db_locked(profile_dir, foreground)?;
    let res = f(&conn, caps);
    drop(conn);
    drop(gate);
    res
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if row.get::<_, String>(1).ok().as_deref() == Some(col) {
            return true;
        }
    }
    false
}

fn account_exists_with_caps(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
) -> Result<Option<String>, StateError> {
    let sql = if caps.accounts_mail_transport {
        "SELECT COALESCE(mail_transport, 'imap') FROM accounts WHERE id = ?1"
    } else {
        "SELECT 'imap' FROM accounts WHERE id = ?1"
    };
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|_| StateError::new("mail_db", "Account lookup failed."))?;
    stmt.query_row([account_id], |r| r.get::<_, String>(0))
        .optional()
        .map_err(|_| StateError::new("mail_db", "Account lookup failed."))
}

fn account_exists_cached(
    conn: &Connection,
    caps: &TableSchemaCaps,
    cache: &mut HashMap<String, Option<String>>,
    account_id: &str,
) -> Result<Option<String>, StateError> {
    if let Some(cached) = cache.get(account_id) {
        return Ok(cached.clone());
    }
    let found = account_exists_with_caps(conn, caps, account_id)?;
    cache.insert(account_id.to_owned(), found.clone());
    Ok(found)
}

fn load_message_with_caps(
    conn: &Connection,
    caps: &TableSchemaCaps,
    id: &str,
) -> Result<Option<MessageRow>, StateError> {
    let sql = match (caps.messages_rfc_message_id, caps.messages_gmail_id) {
        (true, true) => {
            "SELECT id, account_id, folder_path, uid, uid_validity, COALESCE(rfc_message_id, ''), COALESCE(gmail_id, ''), unread, starred, is_draft
             FROM messages WHERE id = ?1"
        }
        (true, false) => {
            "SELECT id, account_id, folder_path, uid, uid_validity, COALESCE(rfc_message_id, ''), '', unread, starred, is_draft
             FROM messages WHERE id = ?1"
        }
        (false, true) => {
            "SELECT id, account_id, folder_path, uid, uid_validity, '', COALESCE(gmail_id, ''), unread, starred, is_draft
             FROM messages WHERE id = ?1"
        }
        (false, false) => {
            "SELECT id, account_id, folder_path, uid, uid_validity, '', '', unread, starred, is_draft
             FROM messages WHERE id = ?1"
        }
    };
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|_| StateError::new("mail_db", "Message lookup failed."))?;
    stmt.query_row([id], |r| {
        Ok(MessageRow {
            id: r.get(0)?,
            account_id: r.get(1)?,
            folder_path: r.get(2)?,
            uid: r.get(3)?,
            uid_validity: r.get(4)?,
            rfc_message_id: r.get(5)?,
            gmail_id: r.get(6)?,
            unread: r.get(7)?,
            starred: r.get(8)?,
            is_draft: r.get(9)?,
        })
    })
    .optional()
    .map_err(|_| StateError::new("mail_db", "Message lookup failed."))
}

fn is_outlook_graph_transport(transport: &str) -> bool {
    matches!(
        transport.to_ascii_lowercase().as_str(),
        "graph" | "ms_graph" | "microsoft_graph" | "outlook"
    )
}

fn folder_by_path(conn: &Connection, account_id: &str, path: &str) -> Option<(String, String)> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT path, COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND path = ?2",
        )
        .ok()?;
    stmt.query_row(params![account_id, path], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok()
}

fn folder_by_path_with_provider(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    path: &str,
) -> Option<(String, String, String)> {
    let sql = if caps.folders_provider_id {
        "SELECT path, COALESCE(well_known, ''), COALESCE(NULLIF(TRIM(provider_id), ''), '') FROM folders WHERE account_id = ?1 AND path = ?2"
    } else {
        "SELECT path, COALESCE(well_known, ''), '' FROM folders WHERE account_id = ?1 AND path = ?2"
    };
    let mut stmt = conn.prepare_cached(sql).ok()?;
    stmt.query_row(params![account_id, path], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .ok()
}

fn folder_by_provider_id(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    provider_id: &str,
) -> Option<(String, String, String)> {
    if provider_id.is_empty() || !caps.folders_provider_id {
        return None;
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT path, COALESCE(well_known, ''), COALESCE(NULLIF(TRIM(provider_id), ''), '')
             FROM folders WHERE account_id = ?1 AND provider_id = ?2 LIMIT 1",
        )
        .ok()?;
    stmt.query_row(params![account_id, provider_id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .ok()
}

fn folder_by_well_known_with_provider(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    well_known: &str,
) -> Option<(String, String, String)> {
    let (path, wk) = folder_by_well_known(conn, account_id, well_known)?;
    let pid = if caps.folders_provider_id {
        folder_by_path_with_provider(conn, caps, account_id, &path)
            .map(|(_, _, p)| p)
            .unwrap_or_default()
    } else {
        String::new()
    };
    Some((path, wk, pid))
}

fn folder_by_well_known(
    conn: &Connection,
    account_id: &str,
    well_known: &str,
) -> Option<(String, String)> {
    let aliases: &[&str] = match well_known {
        "deleteditems" => &["deleteditems", "trash"],
        "junkemail" => &["junkemail", "spam", "junk"],
        "archive" => &["archive"],
        "all" => &["all"],
        "inbox" => &["inbox"],
        other => {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT path, COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND LOWER(well_known) = LOWER(?2) LIMIT 1",
                )
                .ok()?;
            return stmt
                .query_row(params![account_id, other], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok();
        }
    };
    let mut stmt = conn
        .prepare_cached(
            "SELECT path, COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND LOWER(well_known) = ?2 LIMIT 1",
        )
        .ok()?;
    for candidate in aliases {
        if let Ok(found) =
            stmt.query_row(params![account_id, candidate], |r| Ok((r.get(0)?, r.get(1)?)))
        {
            return Some(found);
        }
    }
    None
}

fn load_actions_for_message_with_caps(
    conn: &Connection,
    caps: &TableSchemaCaps,
    message_id: &str,
) -> Vec<ActionRow> {
    let sql = if caps.mail_actions_reconciled_at {
        "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, phase, receipt, reconciled_at
         FROM mail_actions WHERE message_id = ?1 ORDER BY generation DESC"
    } else {
        "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, phase, receipt, NULL
         FROM mail_actions WHERE message_id = ?1 ORDER BY generation DESC"
    };
    let Ok(mut stmt) = conn.prepare_cached(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([message_id], |r| {
        Ok(ActionRow {
            id: r.get(0)?,
            batch_id: r.get(1)?,
            message_id: r.get(2)?,
            account_id: r.get(3)?,
            generation: r.get(4)?,
            intent: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
            prior: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
            prior_row: r
                .get::<_, Option<String>>(7)?
                .and_then(|s| serde_json::from_str(&s).ok()),
            phase: r.get(8)?,
            receipt: r.get(9)?,
            reconciled_at: r.get(10)?,
        })
    }) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn max_action_generation(conn: &Connection, message_id: &str) -> i64 {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT COALESCE(MAX(generation), 0) FROM mail_actions WHERE message_id = ?1",
    ) else {
        return 0;
    };
    stmt.query_row([message_id], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
}

fn prior_of(msg: &MessageRow) -> Value {
    json!({
        "folderPath": msg.folder_path,
        "uid": msg.uid,
        "uidValidity": msg.uid_validity,
        "unread": if msg.unread != 0 { 1 } else { 0 },
        "starred": if msg.starred != 0 { 1 } else { 0 },
        "isDraft": if msg.is_draft != 0 { 1 } else { 0 },
    })
}

fn source_of(msg: &MessageRow) -> Value {
    let mut obj = json!({
        "folderPath": msg.folder_path,
        "uid": msg.uid,
        "uidValidity": msg.uid_validity,
        "confirmed": true,
    });
    if !msg.gmail_id.is_empty() {
        obj["gmailId"] = json!(msg.gmail_id);
    }
    obj
}

fn display_of(msg: Option<&MessageRow>) -> Value {
    let Some(m) = msg else { return Value::Null };
    json!({
        "isStarred": m.starred == 1,
        "unread": m.unread == 1,
        "isRead": m.unread != 1,
        "folderId": m.folder_path,
    })
}

fn changes_unread_to_read(prior: &Value, intent: &Value) -> bool {
    intent.get("kind").and_then(Value::as_str) == Some("read")
        && intent.get("unread").and_then(Value::as_i64) == Some(0)
        && prior.get("unread").and_then(Value::as_i64) == Some(1)
}

fn intent_matches_prior(prior: &Value, intent: &Value) -> bool {
    match intent.get("kind").and_then(Value::as_str) {
        Some("star") => {
            prior.get("starred").and_then(Value::as_i64)
                == intent.get("starred").and_then(Value::as_i64)
        }
        Some("read") => {
            prior.get("unread").and_then(Value::as_i64)
                == intent.get("unread").and_then(Value::as_i64)
        }
        Some("remove" | "move_provider")
            if intent.get("permanent").and_then(Value::as_bool) != Some(true) =>
        {
            prior.get("folderPath").and_then(Value::as_str)
                == intent.get("destPath").and_then(Value::as_str)
        }
        _ => false,
    }
}

fn assert_identity_ready_with_caps(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_cache: &mut HashMap<String, Option<String>>,
    message_id: &str,
    current_msg: Option<&MessageRow>,
) -> Result<Vec<ActionRow>, String> {
    let mut extra_ids = Vec::new();
    if let Some(msg) = current_msg {
        if account_exists_cached(conn, caps, account_cache, &msg.account_id)
            .ok()
            .flatten()
            .as_deref()
            == Some("gmail_api")
            && !msg.gmail_id.is_empty()
        {
            if let Ok(mut stmt) =
                conn.prepare_cached("SELECT id FROM messages WHERE account_id = ?1 AND gmail_id = ?2")
            {
                if let Ok(rows) = stmt.query_map(params![msg.account_id, msg.gmail_id], |r| {
                    r.get::<_, String>(0)
                }) {
                    for id in rows.flatten() {
                        if id != message_id && !extra_ids.contains(&id) {
                            extra_ids.push(id);
                        }
                    }
                }
            }
        }
    }
    let check_actions = |actions: &[ActionRow]| -> Result<(), String> {
        for action in actions {
            let kind = action.intent.get("kind").and_then(Value::as_str);
            if matches!(kind, Some("remove" | "move_provider" | "undo"))
                && matches!(action.phase.as_str(), "accepted" | "publishing")
            {
                return Err(
                    "This message is moving or being deleted. Wait for server confirmation, then try again."
                        .to_string(),
                );
            }
        }
        let max_completed_move_gen = actions
            .iter()
            .filter(|a| {
                matches!(
                    a.intent.get("kind").and_then(Value::as_str),
                    Some("remove" | "move_provider" | "undo")
                ) && a.phase == "closed"
                    && a.receipt.as_deref() == Some("completed")
            })
            .map(|a| a.generation)
            .max();
        for action in actions {
            let kind = action.intent.get("kind").and_then(Value::as_str);
            if matches!(kind, Some("remove" | "move_provider" | "undo"))
                && matches!(action.receipt.as_deref(), Some("unknown" | "superseded"))
            {
                if action.phase == "closed" && action.reconciled_at.is_some_and(|ts| ts > 0) {
                    continue;
                }
                if action.phase == "closed"
                    && action.receipt.as_deref() == Some("superseded")
                    && max_completed_move_gen.is_some_and(|g| g > action.generation)
                {
                    continue;
                }
                return Err(if action.phase == "closed" {
                    "The previous move or delete was not confirmed. Refresh the source and destination folders and select a confirmed server copy before acting again."
                } else {
                    "This message is moving or being deleted. Wait for server confirmation, then try again."
                }
                .to_string());
            }
        }
        Ok(())
    };
    let primary_actions = load_actions_for_message_with_caps(conn, caps, message_id);
    check_actions(&primary_actions)?;
    for id in extra_ids {
        let actions = load_actions_for_message_with_caps(conn, caps, &id);
        check_actions(&actions)?;
    }
    Ok(primary_actions)
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn load_gmail_labels_snapshot(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    gmail_id: &str,
) -> Option<Value> {
    if gmail_id.is_empty() || !caps.gmail_messages_exists {
        return None;
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT labels_json FROM gmail_messages WHERE account_id = ?1 AND provider_id = ?2",
        )
        .ok()?;
    let raw_json: Option<String> = stmt
        .query_row(params![account_id, gmail_id], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    raw_json.map(|raw| match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(labels) => json!(labels),
        Err(_) => Value::String(raw),
    })
}

fn try_restore_gmail_labels_snapshot(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    gmail_id: &str,
    snapshot: &Value,
) -> rusqlite::Result<()> {
    if gmail_id.is_empty() || !caps.gmail_messages_exists {
        return Ok(());
    }
    let next_json = match snapshot {
        Value::Array(_) => serde_json::to_string(snapshot).ok(),
        Value::String(raw) => Some(raw.clone()),
        _ => None,
    };
    let Some(labels_json) = next_json else {
        return Ok(());
    };
    let mut stmt = conn.prepare_cached(
        "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
    )?;
    stmt.execute(params![labels_json, account_id, gmail_id])?;
    Ok(())
}

fn try_sync_gmail_labels_on_move(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_cache: &mut HashMap<String, Option<String>>,
    msg: &MessageRow,
    src_path: &str,
    dest_path: &str,
) -> rusqlite::Result<()> {
    try_sync_gmail_labels_on_move_with_dest_label(
        conn,
        caps,
        account_cache,
        msg,
        src_path,
        dest_path,
        None,
    )
}

fn try_sync_gmail_labels_on_move_with_dest_label(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_cache: &mut HashMap<String, Option<String>>,
    msg: &MessageRow,
    src_path: &str,
    dest_path: &str,
    explicit_dest_label: Option<&str>,
) -> rusqlite::Result<()> {
    if src_path == dest_path
        || msg.gmail_id.is_empty()
        || !caps.gmail_messages_exists
        || account_exists_cached(conn, caps, account_cache, &msg.account_id)
            .ok()
            .flatten()
            .as_deref()
            != Some("gmail_api")
    {
        return Ok(());
    }
    let mut sel_stmt = conn.prepare_cached(
        "SELECT labels_json FROM gmail_messages WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let Ok(Some(raw_json)) = sel_stmt
        .query_row(params![msg.account_id, msg.gmail_id], |r| {
            r.get::<_, String>(0)
        })
        .optional()
    else {
        return Ok(());
    };
    let Ok(mut labels) = serde_json::from_str::<Vec<String>>(&raw_json) else {
        return Ok(());
    };

    let (src_label, src_well) = gmail_label_for_folder(conn, caps, &msg.account_id, src_path);
    let (resolved_dest_label, _) = gmail_label_for_folder(conn, caps, &msg.account_id, dest_path);
    let dest_label = explicit_dest_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or(resolved_dest_label);

    if !src_label.is_empty() && src_label != "__gmail_all__" && src_label != dest_label {
        labels.retain(|l| l != &src_label);
    }
    if matches!(src_well.as_str(), "deleteditems" | "trash") && dest_label != "TRASH" {
        labels.retain(|l| l != "TRASH");
    }
    if matches!(src_well.as_str(), "junkemail" | "spam" | "junk") && dest_label != "SPAM" {
        labels.retain(|l| l != "SPAM");
    }
    if !dest_label.is_empty()
        && dest_label != "__gmail_all__"
        && !labels.iter().any(|l| l == &dest_label)
    {
        labels.push(dest_label);
    }

    if let Ok(next_json) = serde_json::to_string(&labels) {
        let mut upd_stmt = conn.prepare_cached(
            "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
        )?;
        upd_stmt.execute(params![next_json, msg.account_id, msg.gmail_id])?;
    }
    Ok(())
}

fn mark_dirty_folder(
    dirty_folders: &mut Option<&mut BTreeSet<(String, String)>>,
    account_id: &str,
    folder_path: &str,
) {
    if !folder_path.is_empty() {
        if let Some(set) = dirty_folders.as_deref_mut() {
            set.insert((account_id.to_owned(), folder_path.to_owned()));
        }
    }
}

fn try_recompute_folder_counts_with_caps(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    folder_paths: &[&str],
) -> rusqlite::Result<()> {
    let has_unread = caps.folders_unread;
    let has_total = caps.folders_total;
    if !has_unread && !has_total {
        return Ok(());
    }
    let count_sql = if caps.messages_draft_pending {
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
         FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND COALESCE(draft_pending, 0) = 0"
    } else {
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
         FROM messages WHERE account_id = ?1 AND folder_path = ?2"
    };
    let mut count_stmt = conn.prepare_cached(count_sql)?;
    let mut seen = HashSet::new();
    for &fp in folder_paths {
        if fp.is_empty() || !seen.insert(fp) {
            continue;
        }
        if let Ok((total, unread)) = count_stmt.query_row(params![account_id, fp], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        }) {
            if has_unread && has_total {
                let mut upd = conn.prepare_cached(
                    "UPDATE folders SET total = ?1, unread = ?2 WHERE account_id = ?3 AND path = ?4",
                )?;
                upd.execute(params![total, unread, account_id, fp])?;
            } else if has_unread {
                let mut upd = conn.prepare_cached(
                    "UPDATE folders SET unread = ?1 WHERE account_id = ?2 AND path = ?3",
                )?;
                upd.execute(params![unread, account_id, fp])?;
            } else {
                let mut upd = conn.prepare_cached(
                    "UPDATE folders SET total = ?1 WHERE account_id = ?2 AND path = ?3",
                )?;
                upd.execute(params![total, account_id, fp])?;
            }
        }
    }
    Ok(())
}

fn flush_dirty_folder_counts(
    conn: &Connection,
    caps: &TableSchemaCaps,
    dirty_folders: &BTreeSet<(String, String)>,
) -> rusqlite::Result<()> {
    if dirty_folders.is_empty() {
        return Ok(());
    }
    let mut current_acc: Option<&str> = None;
    let mut batch_paths: Vec<&str> = Vec::new();
    for (acc, fp) in dirty_folders {
        if current_acc.is_some_and(|prev| prev != acc.as_str()) {
            if let Some(prev_acc) = current_acc {
                try_recompute_folder_counts_with_caps(conn, caps, prev_acc, &batch_paths)?;
            }
            batch_paths.clear();
        }
        current_acc = Some(acc.as_str());
        batch_paths.push(fp.as_str());
    }
    if let Some(last_acc) = current_acc {
        try_recompute_folder_counts_with_caps(conn, caps, last_acc, &batch_paths)?;
    }
    Ok(())
}

fn projected_message_after_intent(current: &MessageRow, intent: &Value) -> Option<MessageRow> {
    let kind = intent.get("kind").and_then(Value::as_str).unwrap_or("");
    let mut next = current.clone();
    match kind {
        "star" => {
            next.starred = intent.get("starred").and_then(Value::as_i64).unwrap_or(0);
            Some(next)
        }
        "read" => {
            next.unread = intent.get("unread").and_then(Value::as_i64).unwrap_or(0);
            Some(next)
        }
        "remove" if intent.get("permanent").and_then(Value::as_bool) == Some(true) => None,
        "remove" | "move_provider" => {
            next.folder_path = intent
                .get("destPath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            next.is_draft = if intent.get("destWell").and_then(Value::as_str) == Some("drafts") {
                1
            } else {
                0
            };
            Some(next)
        }
        "undo" => {
            if let Some(restore) = intent.get("restore") {
                next.folder_path = restore
                    .get("folderPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                next.uid = restore.get("uid").and_then(Value::as_i64).unwrap_or(0);
                next.uid_validity = restore
                    .get("uidValidity")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                next.is_draft = restore.get("isDraft").and_then(Value::as_i64).unwrap_or(0);
            }
            Some(next)
        }
        _ => Some(next),
    }
}

fn projected_message_after_prior(current: &MessageRow, action: &ActionRow) -> Option<MessageRow> {
    let kind = action
        .intent
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut next = current.clone();
    match kind {
        "read" => {
            next.unread = action
                .prior
                .get("unread")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some(next)
        }
        "star" => {
            next.starred = action
                .prior
                .get("starred")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some(next)
        }
        "remove" | "move_provider"
            if action.intent.get("permanent").and_then(Value::as_bool) != Some(true) =>
        {
            next.folder_path = action
                .prior
                .get("folderPath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            next.uid = action.prior.get("uid").and_then(Value::as_i64).unwrap_or(0);
            next.uid_validity = action
                .prior
                .get("uidValidity")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            next.is_draft = action
                .prior
                .get("isDraft")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some(next)
        }
        _ => Some(next),
    }
}

fn try_project_intent_with_caps(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_cache: &mut HashMap<String, Option<String>>,
    message_id: &str,
    prev: Option<&MessageRow>,
    intent: &Value,
    mut dirty_folders: Option<&mut BTreeSet<(String, String)>>,
) -> rusqlite::Result<()> {
    let kind = intent.get("kind").and_then(Value::as_str).unwrap_or("");
    let owned_prev;
    let prev = match prev {
        Some(p) => Some(p),
        None => {
            owned_prev = load_message_with_caps(conn, caps, message_id).ok().flatten();
            owned_prev.as_ref()
        }
    };
    match kind {
        "star" => {
            let val = intent.get("starred").and_then(Value::as_i64).unwrap_or(0);
            let mut stmt =
                conn.prepare_cached("UPDATE messages SET starred = ?1 WHERE id = ?2")?;
            stmt.execute(params![val, message_id])?;
        }
        "read" => {
            let val = intent.get("unread").and_then(Value::as_i64).unwrap_or(0);
            let mut stmt = conn.prepare_cached("UPDATE messages SET unread = ?1 WHERE id = ?2")?;
            stmt.execute(params![val, message_id])?;
            if let Some(p) = prev {
                if dirty_folders.is_some() {
                    mark_dirty_folder(&mut dirty_folders, &p.account_id, &p.folder_path);
                } else {
                    try_recompute_folder_counts_with_caps(
                        conn,
                        caps,
                        &p.account_id,
                        &[p.folder_path.as_str()],
                    )?;
                }
            }
        }
        "remove" if intent.get("permanent").and_then(Value::as_bool) == Some(true) => {
            let mut stmt = conn.prepare_cached("DELETE FROM messages WHERE id = ?1")?;
            stmt.execute([message_id])?;
            if let Some(p) = prev {
                if dirty_folders.is_some() {
                    mark_dirty_folder(&mut dirty_folders, &p.account_id, &p.folder_path);
                } else {
                    try_recompute_folder_counts_with_caps(
                        conn,
                        caps,
                        &p.account_id,
                        &[p.folder_path.as_str()],
                    )?;
                }
            }
        }
        "remove" | "move_provider" => {
            let dest_path = intent.get("destPath").and_then(Value::as_str).unwrap_or("");
            let explicit_dest_provider_id = intent
                .get("destination_provider_id")
                .or_else(|| intent.get("destinationProviderId"))
                .and_then(Value::as_str);
            let is_draft = if intent.get("destWell").and_then(Value::as_str) == Some("drafts") {
                1
            } else {
                0
            };
            let mut stmt = conn.prepare_cached(
                "UPDATE messages SET folder_path = ?1, is_draft = ?2 WHERE id = ?3",
            )?;
            stmt.execute(params![dest_path, is_draft, message_id])?;
            if let Some(p) = prev {
                try_sync_gmail_labels_on_move_with_dest_label(
                    conn,
                    caps,
                    account_cache,
                    p,
                    &p.folder_path,
                    dest_path,
                    explicit_dest_provider_id,
                )?;
                if dirty_folders.is_some() {
                    mark_dirty_folder(&mut dirty_folders, &p.account_id, &p.folder_path);
                    mark_dirty_folder(&mut dirty_folders, &p.account_id, dest_path);
                } else {
                    try_recompute_folder_counts_with_caps(
                        conn,
                        caps,
                        &p.account_id,
                        &[p.folder_path.as_str(), dest_path],
                    )?;
                }
            }
        }
        "undo" => {
            if let Some(restore) = intent.get("restore") {
                let fp = restore
                    .get("folderPath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uid = restore.get("uid").and_then(Value::as_i64).unwrap_or(0);
                let uv = restore
                    .get("uidValidity")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let is_draft = restore.get("isDraft").and_then(Value::as_i64).unwrap_or(0);
                let mut stmt = conn.prepare_cached(
                    "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
                )?;
                stmt.execute(params![fp, uid, uv, is_draft, message_id])?;
                if let Some(p) = prev {
                    try_sync_gmail_labels_on_move(
                        conn,
                        caps,
                        account_cache,
                        p,
                        &p.folder_path,
                        fp,
                    )?;
                    if dirty_folders.is_some() {
                        mark_dirty_folder(&mut dirty_folders, &p.account_id, &p.folder_path);
                        mark_dirty_folder(&mut dirty_folders, &p.account_id, fp);
                    } else {
                        try_recompute_folder_counts_with_caps(
                            conn,
                            caps,
                            &p.account_id,
                            &[p.folder_path.as_str(), fp],
                        )?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn list_table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn snapshot_message_row(conn: &Connection, message_id: &str) -> Option<Value> {
    let cols = list_table_columns(conn, "messages");
    if cols.is_empty() {
        return None;
    }
    let select_list = cols
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {select_list} FROM messages WHERE id = ?1 LIMIT 1");
    let mut stmt = conn.prepare(&sql).ok()?;
    let mut rows = stmt.query([message_id]).ok()?;
    let row = rows.next().ok()??;
    let mut map = serde_json::Map::with_capacity(cols.len());
    for (idx, col) in cols.into_iter().enumerate() {
        let val = match row.get_ref(idx).ok()? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(i) => json!(i),
            rusqlite::types::ValueRef::Real(f) => {
                serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
            }
            rusqlite::types::ValueRef::Text(bytes) => {
                Value::String(String::from_utf8_lossy(bytes).into_owned())
            }
            rusqlite::types::ValueRef::Blob(bytes) => {
                let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                json!({ "__blob_hex": hex })
            }
        };
        map.insert(col, val);
    }
    Some(Value::Object(map))
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let (chunks, _) = hex.as_bytes().as_chunks::<2>();
    for pair in chunks {
        let s = std::str::from_utf8(pair).ok()?;
        let byte = u8::from_str_radix(s, 16).ok()?;
        out.push(byte);
    }
    Some(out)
}

fn try_restore_message_row_with_conflict(
    conn: &Connection,
    row_val: &Value,
    replace: bool,
) -> rusqlite::Result<()> {
    let Some(obj) = row_val.as_object() else {
        return Ok(());
    };
    let valid_cols: HashSet<String> = list_table_columns(conn, "messages").into_iter().collect();
    if valid_cols.is_empty() {
        return Ok(());
    }
    let mut cols = Vec::with_capacity(obj.len());
    let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(obj.len());
    for (col, val) in obj {
        if !valid_cols.contains(col) {
            continue;
        }
        let sql_val = match val {
            Value::Null => rusqlite::types::Value::Null,
            Value::Bool(b) => rusqlite::types::Value::Integer(i64::from(*b)),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    rusqlite::types::Value::Integer(i)
                } else if let Some(f) = n.as_f64() {
                    rusqlite::types::Value::Real(f)
                } else {
                    rusqlite::types::Value::Null
                }
            }
            Value::String(s) => rusqlite::types::Value::Text(s.clone()),
            Value::Object(m) => {
                if let Some(bytes) = m
                    .get("__blob_hex")
                    .and_then(Value::as_str)
                    .and_then(decode_hex_bytes)
                {
                    rusqlite::types::Value::Blob(bytes)
                } else {
                    rusqlite::types::Value::Null
                }
            }
            Value::Array(_) => rusqlite::types::Value::Null,
        };
        cols.push(quote_ident(col));
        vals.push(sql_val);
    }
    if cols.is_empty() {
        return Ok(());
    }
    let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
    let verb = if replace {
        "INSERT OR REPLACE"
    } else {
        "INSERT OR IGNORE"
    };
    let sql = format!(
        "{verb} INTO messages ({}) VALUES ({})",
        cols.join(", "),
        placeholders.join(", ")
    );
    conn.execute(&sql, rusqlite::params_from_iter(vals))?;
    Ok(())
}

fn try_restore_message_row(conn: &Connection, row_val: &Value) -> rusqlite::Result<()> {
    try_restore_message_row_with_conflict(conn, row_val, false)
}

fn try_restore_message_row_replace(conn: &Connection, row_val: &Value) -> rusqlite::Result<()> {
    try_restore_message_row_with_conflict(conn, row_val, true)
}

fn try_write_prior_with_caps(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_cache: &mut HashMap<String, Option<String>>,
    action: &ActionRow,
    prev: Option<&MessageRow>,
    mut dirty_folders: Option<&mut BTreeSet<(String, String)>>,
) -> rusqlite::Result<()> {
    let kind = action
        .intent
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind == "undo" {
        return Ok(());
    }
    let owned_prev;
    let prev = match prev {
        Some(p) => Some(p),
        None => {
            owned_prev = load_message_with_caps(conn, caps, &action.message_id)
                .ok()
                .flatten();
            owned_prev.as_ref()
        }
    };
    if kind == "read" {
        let unread = action
            .prior
            .get("unread")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut stmt = conn.prepare_cached("UPDATE messages SET unread = ?1 WHERE id = ?2")?;
        stmt.execute(params![unread, action.message_id])?;
        if let Some(p) = prev {
            if dirty_folders.is_some() {
                mark_dirty_folder(&mut dirty_folders, &p.account_id, &p.folder_path);
            } else {
                try_recompute_folder_counts_with_caps(
                    conn,
                    caps,
                    &p.account_id,
                    &[p.folder_path.as_str()],
                )?;
            }
        }
        return Ok(());
    }
    if kind == "star" {
        let starred = action
            .prior
            .get("starred")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut stmt = conn.prepare_cached("UPDATE messages SET starred = ?1 WHERE id = ?2")?;
        stmt.execute(params![starred, action.message_id])?;
        return Ok(());
    }
    if action.intent.get("permanent").and_then(Value::as_bool) == Some(true) {
        if let Some(ref prior_row) = action.prior_row {
            try_restore_message_row(conn, prior_row)?;
            let fp = action
                .prior
                .get("folderPath")
                .and_then(Value::as_str)
                .or_else(|| prior_row.get("folder_path").and_then(Value::as_str))
                .unwrap_or("");
            if !fp.is_empty() {
                if dirty_folders.is_some() {
                    mark_dirty_folder(&mut dirty_folders, &action.account_id, fp);
                } else {
                    try_recompute_folder_counts_with_caps(conn, caps, &action.account_id, &[fp])?;
                }
            }
        }
        return Ok(());
    }
    let fp = action
        .prior
        .get("folderPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let uid = action.prior.get("uid").and_then(Value::as_i64).unwrap_or(0);
    let uv = action
        .prior
        .get("uidValidity")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let is_draft = action
        .prior
        .get("isDraft")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut stmt = conn.prepare_cached(
        "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
    )?;
    stmt.execute(params![fp, uid, uv, is_draft, action.message_id])?;
    if let Some(p) = prev {
        if let Some(gmail_snap) = action.prior.get("gmailLabels") {
            try_restore_gmail_labels_snapshot(conn, caps, &p.account_id, &p.gmail_id, gmail_snap)?;
        } else {
            try_sync_gmail_labels_on_move(conn, caps, account_cache, p, &p.folder_path, fp)?;
        }
        if dirty_folders.is_some() {
            mark_dirty_folder(&mut dirty_folders, &p.account_id, &p.folder_path);
            mark_dirty_folder(&mut dirty_folders, &p.account_id, fp);
        } else {
            try_recompute_folder_counts_with_caps(
                conn,
                caps,
                &p.account_id,
                &[p.folder_path.as_str(), fp],
            )?;
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Command {
    message_id: String,
    op_id: Option<String>,
    error: Option<(String, bool)>,
    intent: Value,
    source: Option<Value>,
    stop_batch: bool,
}

fn is_move_to_folder_batch(channel: &str, payload: &Value) -> bool {
    channel == "mail:moveToFolder"
        && payload.get("emailId").is_none_or(Value::is_null)
        && payload.get("items").and_then(Value::as_array).is_some()
}

fn verify_payload_account_targets(
    conn: &Connection,
    caps: &TableSchemaCaps,
    channel: &str,
    payload: &Value,
) -> Result<(), StateError> {
    let mismatch_err = || StateError::new("email-gone", "That message is no longer in this mailbox.");
    let top_acc_val = payload.get("accountId").filter(|v| !v.is_null());
    if top_acc_val.is_some_and(|v| v.as_str().is_none()) {
        return Err(mismatch_err());
    }
    let top_acc = top_acc_val.and_then(Value::as_str);

    let mut check_targets: Vec<(Option<&str>, Option<&str>)> = Vec::new();
    if channel.ends_with("Batch") || is_move_to_folder_batch(channel, payload) {
        if let Some(items) = payload.get("items").and_then(Value::as_array) {
            for item in items {
                let item_acc_val = item.get("accountId").filter(|v| !v.is_null());
                if item_acc_val.is_some_and(|v| v.as_str().is_none()) {
                    return Err(mismatch_err());
                }
                check_targets.push((
                    item_acc_val.and_then(Value::as_str).or(top_acc),
                    item.get("emailId")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str),
                ));
            }
        }
    } else if let Some(id) = payload.get("emailId").and_then(Value::as_str) {
        check_targets.push((top_acc, Some(id)));
    }

    for (hint_acc, msg_id) in check_targets {
        if let (Some(acc), Some(id)) = (hint_acc, msg_id.filter(|s| !s.is_empty())) {
            if let Some(row) = load_message_with_caps(conn, caps, id)? {
                if row.account_id != acc {
                    return Err(mismatch_err());
                }
            }
        }
    }
    Ok(())
}

fn is_trash_folder(conn: &Connection, account_id: &str, folder_path: &str) -> bool {
    let wk = folder_by_path(conn, account_id, folder_path)
        .map(|(_, w)| w)
        .unwrap_or_default();
    let trash_path = folder_by_well_known(conn, account_id, "deleteditems").map(|(p, _)| p);
    matches!(wk.to_ascii_lowercase().as_str(), "deleteditems" | "trash")
        || trash_path.as_deref() == Some(folder_path)
}

fn ids_from(
    conn: &Connection,
    caps: &TableSchemaCaps,
    channel: &str,
    params: &Value,
) -> Vec<String> {
    let mut ids = Vec::new();
    let is_thread = matches!(
        channel,
        "mail:threadArchive" | "mail:threadTrash" | "mail:threadMove"
    );
    let is_batch = channel.ends_with("Batch") || is_move_to_folder_batch(channel, params);
    let source_folder = params
        .get("sourceFolderId")
        .or_else(|| params.get("folderId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let exclude_drafts = matches!(channel, "mail:threadArchive" | "mail:threadTrash");
    if is_thread {
        if let (Some(account_id), Some(thread_id)) = (
            params.get("accountId").and_then(Value::as_str),
            params.get("threadId").and_then(Value::as_str),
        ) {
            if let Ok(mut stmt) = conn.prepare_cached(
                "SELECT id, folder_path, is_draft FROM messages WHERE account_id = ?1 AND thread_id = ?2",
            ) {
                if let Ok(rows) = stmt.query_map(params![account_id, thread_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                }) {
                    let mut folder_matched: Vec<(String, String)> = Vec::new();
                    for (id, fp, is_draft) in rows.flatten() {
                        if exclude_drafts && is_draft != 0 {
                            continue;
                        }
                        if source_folder.is_none_or(|sf| sf == fp) {
                            folder_matched.push((id, fp));
                        }
                    }
                    if source_folder.is_none()
                        && matches!(channel, "mail:threadArchive" | "mail:threadTrash")
                    {
                        let non_trash: Vec<String> = folder_matched
                            .iter()
                            .filter(|(_, fp)| !is_trash_folder(conn, account_id, fp))
                            .map(|(id, _)| id.clone())
                            .collect();
                        if !non_trash.is_empty() {
                            ids.extend(non_trash);
                        } else if channel == "mail:threadTrash" {
                            ids.extend(folder_matched.into_iter().map(|(id, _)| id));
                        }
                    } else {
                        ids.extend(folder_matched.into_iter().map(|(id, _)| id));
                    }
                }
            }
        }
    }
    if is_batch {
        if let Some(items) = params.get("items").and_then(Value::as_array) {
            for item in items {
                if let Some(id) = item
                    .get("emailId")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                {
                    ids.push(id.to_string());
                }
            }
        }
    } else if !is_thread {
        if let Some(id) = params.get("emailId").and_then(Value::as_str) {
            ids.push(id.to_string());
        }
    } else if ids.is_empty() {
        if let Some(id) = params.get("emailId").and_then(Value::as_str) {
            if let Ok(Some(row)) = load_message_with_caps(conn, caps, id) {
                let account_ok = params
                    .get("accountId")
                    .and_then(Value::as_str)
                    .is_none_or(|a| a == row.account_id);
                let draft_ok = !exclude_drafts || row.is_draft == 0;
                let folder_ok = source_folder.is_none_or(|sf| sf == row.folder_path);
                let trash_ok = channel != "mail:threadArchive"
                    || source_folder.is_some()
                    || !is_trash_folder(conn, &row.account_id, &row.folder_path);
                if account_ok && draft_ok && folder_ok && trash_ok {
                    ids.push(id.to_string());
                }
            }
        }
    }
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| !id.is_empty() && seen.insert(id.clone()))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_remove_command(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_cache: &mut HashMap<String, Option<String>>,
    message_id: &str,
    mut well: Option<&str>,
    target_path: Option<&str>,
    dest_provider_id: Option<&str>,
    force_move_provider: bool,
    mut permanent: bool,
) -> Command {
    let Ok(Some(row)) = load_message_with_caps(conn, caps, message_id) else {
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: Some(("Message or account is no longer available.".into(), true)),
            intent: json!({ "kind": "remove" }),
            source: None,
            stop_batch: true,
        };
    };
    let Ok(Some(transport)) = account_exists_cached(conn, caps, account_cache, &row.account_id)
    else {
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: Some(("Message or account is no longer available.".into(), true)),
            intent: json!({ "kind": "remove" }),
            source: None,
            stop_batch: true,
        };
    };
    let is_gmail = transport == "gmail_api";
    if permanent && is_gmail {
        permanent = false;
        well = Some("deleteditems");
    }
    if permanent {
        let in_trash =
            folder_by_path(conn, &row.account_id, &row.folder_path).is_some_and(|(_, wk)| {
                matches!(wk.to_ascii_lowercase().as_str(), "deleteditems" | "trash")
            });
        if !in_trash {
            return Command {
                message_id: message_id.to_string(),
                op_id: None,
                error: Some((
                    "This message is no longer in Trash. Refresh before deleting permanently."
                        .into(),
                    false,
                )),
                intent: json!({ "kind": "remove" }),
                source: None,
                stop_batch: true,
            };
        }
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: None,
            intent: json!({
                "kind": "remove",
                "permanent": true,
                "destPath": row.folder_path,
            }),
            source: None,
            stop_batch: true,
        };
    }
    let clean_dest_provider_id = dest_provider_id.map(str::trim).filter(|s| !s.is_empty());
    let folder = if let Some(tp) = target_path {
        folder_by_path_with_provider(conn, caps, &row.account_id, tp)
            .or_else(|| folder_by_provider_id(conn, caps, &row.account_id, tp))
    } else if let Some(dpid) = clean_dest_provider_id {
        folder_by_provider_id(conn, caps, &row.account_id, dpid)
            .or_else(|| folder_by_well_known_with_provider(conn, caps, &row.account_id, dpid))
            .or_else(|| folder_by_path_with_provider(conn, caps, &row.account_id, dpid))
    } else if let Some(wk) = well {
        folder_by_well_known_with_provider(conn, caps, &row.account_id, wk).or_else(|| {
            if wk == "archive" && is_gmail {
                folder_by_well_known_with_provider(conn, caps, &row.account_id, "all")
            } else {
                None
            }
        })
    } else {
        None
    };
    let Some((dest_path, dest_well, folder_provider_id)) = folder else {
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: Some(("That folder is not on this account.".into(), false)),
            intent: json!({ "kind": "remove" }),
            source: None,
            stop_batch: true,
        };
    };
    let resolved_provider_id = clean_dest_provider_id
        .map(ToOwned::to_owned)
        .filter(|s| !s.is_empty())
        .or_else(|| (!folder_provider_id.is_empty()).then_some(folder_provider_id))
        .unwrap_or_default();
    let use_move_provider = force_move_provider || clean_dest_provider_id.is_some();
    let mut intent = json!({
        "kind": if use_move_provider { "move_provider" } else { "remove" },
        "permanent": false,
        "destPath": dest_path,
        "destWell": dest_well,
        "well": well,
    });
    if !resolved_provider_id.is_empty() {
        intent["destination_provider_id"] = json!(resolved_provider_id);
    }
    Command {
        message_id: message_id.to_string(),
        op_id: None,
        error: None,
        intent,
        source: None,
        stop_batch: true,
    }
}

fn undo_commands(conn: &Connection, caps: &TableSchemaCaps, op_ids: &[String]) -> Vec<Command> {
    let mut commands = Vec::new();
    for op_id in op_ids {
        let payload_raw: Option<String> = conn
            .prepare_cached("SELECT payload_json FROM ops WHERE id = ?1")
            .ok()
            .and_then(|mut s| s.query_row([op_id], |r| r.get(0)).ok());
        let saved: Value = payload_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let moves = saved.get("moves").and_then(Value::as_array);
        if moves.is_none_or(|m| m.is_empty()) {
            commands.push(Command {
                message_id: String::new(),
                op_id: Some(op_id.clone()),
                error: Some(("This Undo is no longer available.".into(), false)),
                intent: json!({ "kind": "undo" }),
                source: None,
                stop_batch: false,
            });
            continue;
        }
        for snap in moves.unwrap() {
            let id = snap.get("id").and_then(Value::as_str).unwrap_or("");
            let acc = snap.get("accountId").and_then(Value::as_str).unwrap_or("");
            let dest = &snap["destination"];
            let d_path = dest.get("folderPath").and_then(Value::as_str).unwrap_or("");
            let d_uid = dest.get("uid").and_then(Value::as_i64).unwrap_or(-1);
            let d_uv = dest
                .get("uidValidity")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let row = load_message_with_caps(conn, caps, id).ok().flatten();
            let valid = row.as_ref().is_some_and(|r| {
                r.account_id == acc
                    && r.folder_path == d_path
                    && r.uid == d_uid
                    && r.uid_validity == d_uv
            });
            if !valid {
                commands.push(Command {
                    message_id: id.to_string(),
                    op_id: Some(op_id.clone()),
                    error: Some((
                        "Message changed since this operation. Refresh before acting again.".into(),
                        false,
                    )),
                    intent: json!({ "kind": "undo" }),
                    source: None,
                    stop_batch: false,
                });
                continue;
            }
            commands.push(Command {
                message_id: id.to_string(),
                op_id: Some(op_id.clone()),
                error: None,
                intent: json!({
                    "kind": "undo",
                    "opId": op_id,
                    "restore": {
                        "folderPath": snap["folderPath"],
                        "uid": snap["uid"],
                        "uidValidity": snap["uidValidity"],
                        "isDraft": snap["isDraft"].as_i64().unwrap_or(0),
                    },
                    "providerUndo": snap.get("providerUndo").cloned().unwrap_or(Value::Null),
                }),
                source: Some(dest.clone()),
                stop_batch: false,
            });
        }
    }
    commands
}

fn can_restore_read(
    conn: &Connection,
    caps: &TableSchemaCaps,
    msg: &MessageRow,
    generation: i64,
) -> bool {
    let actions = load_actions_for_message_with_caps(conn, caps, &msg.id);
    let Some(latest_read) = actions
        .into_iter()
        .find(|a| a.intent.get("kind").and_then(Value::as_str) == Some("read"))
    else {
        return false;
    };
    latest_read.generation == generation
        && latest_read.account_id == msg.account_id
        && (matches!(latest_read.phase.as_str(), "accepted" | "publishing")
            || latest_read.receipt.as_deref() == Some("completed"))
        && changes_unread_to_read(&latest_read.prior, &latest_read.intent)
}

fn try_remember_move_op(
    conn: &Connection,
    msg: &MessageRow,
    source: &Value,
    prior: &Value,
    dest_path: &str,
    dest_uv: i64,
) -> rusqlite::Result<String> {
    try_remember_move_op_with_dest(conn, msg, source, prior, dest_path, 0, dest_uv)
}

fn remember_move_op_with_dest(
    conn: &Connection,
    msg: &MessageRow,
    source: &Value,
    prior: &Value,
    dest_path: &str,
    dest_uid: i64,
    dest_uv: i64,
) -> Option<String> {
    try_remember_move_op_with_dest(conn, msg, source, prior, dest_path, dest_uid, dest_uv).ok()
}

fn try_remember_move_op_with_dest(
    conn: &Connection,
    msg: &MessageRow,
    source: &Value,
    prior: &Value,
    dest_path: &str,
    dest_uid: i64,
    dest_uv: i64,
) -> rusqlite::Result<String> {
    let op_id = next_id("op");
    let payload = json!({
        "moves": [{
            "id": msg.id,
            "accountId": msg.account_id,
            "folderPath": source["folderPath"],
            "uid": source["uid"],
            "uidValidity": source["uidValidity"],
            "isDraft": if prior["isDraft"].as_i64().unwrap_or(0) != 0 { 1 } else { 0 },
            "destination": {
                "folderPath": dest_path,
                "uid": dest_uid,
                "uidValidity": dest_uv,
            }
        }]
    });
    conn.execute(
        "INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?1, ?2)",
        params![op_id, payload.to_string()],
    )?;
    Ok(op_id)
}

fn has_unclosed_action_in_family(actions: &[ActionRow], kind: &str) -> bool {
    let target_family = intent_family(kind);
    actions.iter().any(|a| {
        a.phase != "closed"
            && a.intent
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| intent_family(k) == target_family)
    })
}

fn is_idempotent_flag_noop(current: &MessageRow, kind: &str, intent: &Value) -> bool {
    match kind {
        "read" => {
            intent.get("unread").and_then(Value::as_i64)
                == Some(if current.unread != 0 { 1 } else { 0 })
        }
        "star" => {
            intent.get("starred").and_then(Value::as_i64)
                == Some(if current.starred != 0 { 1 } else { 0 })
        }
        _ => false,
    }
}

fn find_open_action_in_family(actions: Vec<ActionRow>, kind: &str) -> Option<ActionRow> {
    let target_family = intent_family(kind);
    actions.into_iter().find(|a| {
        matches!(a.phase.as_str(), "accepted" | "publishing")
            && a.intent
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| intent_family(k) == target_family)
    })
}

#[allow(clippy::large_enum_variant)]
enum AcceptDbMode<'a> {
    Direct {
        profile_dir: &'a Path,
        ro_conn: Option<Connection>,
        rw_conn: Option<Connection>,
        rw_gate: Option<MailDbWriteGuard>,
    },
    EngineWriter {
        conn: &'a Connection,
    },
}

impl AcceptDbMode<'_> {
    fn current_conn(&self) -> Option<&Connection> {
        match self {
            Self::Direct {
                ro_conn, rw_conn, ..
            } => rw_conn.as_ref().or(ro_conn.as_ref()),
            Self::EngineWriter { conn } => Some(*conn),
        }
    }

    fn writer_conn(&self) -> Option<&Connection> {
        match self {
            Self::Direct { rw_conn, .. } => rw_conn.as_ref(),
            Self::EngineWriter { conn } => Some(*conn),
        }
    }
}

fn accept_all_core(
    mut db_mode: AcceptDbMode<'_>,
    ro_caps: TableSchemaCaps,
    commands: Vec<Command>,
) -> Result<(Value, Vec<(String, Value)>), StateError> {
    let batch_id = next_id("batch");
    let mut pending = Vec::new();
    let mut outcomes = Vec::new();
    let mut stopped = false;
    let mut gmail_seen = HashSet::new();
    let mut caps = ro_caps;
    let mut started_tx = false;
    let mut account_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut dirty_folders: BTreeSet<(String, String)> = BTreeSet::new();
    let mut touched_accounts: BTreeSet<String> = BTreeSet::new();
    let mut reasons: BTreeSet<&'static str> = BTreeSet::new();
    let mut did_mutate = false;

    let run_commands = || -> Result<(), StateError> {
        let mut queue: std::collections::VecDeque<Command> = commands.into_iter().collect();
        while let Some(cmd) = queue.pop_front() {
            let kind = cmd.intent.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "undo_accepted" {
                let target_action_id = cmd
                    .intent
                    .get("actionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                match &mut db_mode {
                    AcceptDbMode::Direct {
                        profile_dir,
                        ro_conn,
                        rw_conn,
                        rw_gate,
                    } => {
                        if rw_conn.is_none() {
                            drop(ro_conn.take());
                            match open_rw_mail_db_locked(profile_dir, true) {
                                Ok((opened, rw_caps, gate)) => {
                                    if opened.is_autocommit() {
                                        execute_batch_with_busy_retry(&opened, "BEGIN IMMEDIATE")
                                            .map_err(|err| {
                                                StateError::new(
                                                    "mail_db",
                                                    format!(
                                                        "Could not start mailbox state transaction. ({})",
                                                        sanitized_sqlite_error_tag(&err)
                                                    ),
                                                )
                                            })?;
                                        started_tx = true;
                                    }
                                    caps = rw_caps;
                                    *rw_conn = Some(opened);
                                    *rw_gate = Some(gate);
                                }
                                Err(err) => {
                                    outcomes.push(json!({
                                        "id": target_action_id,
                                        "actionId": target_action_id,
                                        "status": "failed",
                                        "error": err.message,
                                        "kind": "undo",
                                    }));
                                    continue;
                                }
                            }
                        }
                    }
                    AcceptDbMode::EngineWriter { conn } => {
                        if !started_tx && conn.is_autocommit() {
                            execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(
                                |err| {
                                    StateError::new(
                                        "mail_db",
                                        format!(
                                            "Could not start mailbox state transaction. ({})",
                                            sanitized_sqlite_error_tag(&err)
                                        ),
                                    )
                                },
                            )?;
                            started_tx = true;
                        }
                    }
                }
                let conn = db_mode.writer_conn().expect("rw_conn opened");
                let action_row: Option<(ActionRow, Option<String>)> = conn
                    .query_row(
                        "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, phase, receipt, undo_op_id
                         FROM mail_actions WHERE id = ?1",
                        [&target_action_id],
                        |r| {
                            Ok((
                                ActionRow {
                                    id: r.get(0)?,
                                    batch_id: r.get(1)?,
                                    message_id: r.get(2)?,
                                    account_id: r.get(3)?,
                                    generation: r.get(4)?,
                                    intent: serde_json::from_str(&r.get::<_, String>(5)?)
                                        .unwrap_or(Value::Null),
                                    prior: serde_json::from_str(&r.get::<_, String>(6)?)
                                        .unwrap_or(Value::Null),
                                    prior_row: r
                                        .get::<_, Option<String>>(7)?
                                        .and_then(|s| serde_json::from_str(&s).ok()),
                                    phase: r.get(8)?,
                                    receipt: r.get(9)?,
                                    reconciled_at: None,
                                },
                                r.get::<_, Option<String>>(10)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|_| StateError::new("mail_db", "Could not inspect mail action."))?;

                let Some((action, saved_undo_op_id)) = action_row else {
                    outcomes.push(json!({
                        "id": target_action_id,
                        "actionId": target_action_id,
                        "status": "failed",
                        "error": "This Undo is no longer available.",
                        "kind": "undo",
                    }));
                    continue;
                };

                let action_kind = action
                    .intent
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if action.phase == "accepted" {
                    if !matches!(action_kind, "remove" | "move_provider" | "read" | "star") {
                        outcomes.push(json!({
                            "id": action.message_id,
                            "actionId": action.id,
                            "generation": action.generation,
                            "status": "failed",
                            "error": "This Undo is no longer available.",
                            "kind": "undo",
                        }));
                        continue;
                    }
                    if has_newer_pending_in_family(
                        conn,
                        &action.message_id,
                        action.generation,
                        action_kind,
                    ) {
                        outcomes.push(json!({
                            "id": action.message_id,
                            "actionId": action.id,
                            "generation": action.generation,
                            "status": "failed",
                            "error": "Message changed since this operation. Refresh before acting again.",
                            "kind": "undo",
                        }));
                        continue;
                    }
                    let closed = conn
                        .execute(
                            "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', prior_row_json = NULL WHERE id = ?1 AND phase = 'accepted'",
                            [&action.id],
                        )
                        .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
                    if closed == 0 {
                        outcomes.push(json!({
                            "id": action.message_id,
                            "actionId": action.id,
                            "generation": action.generation,
                            "status": "failed",
                            "error": "This message is moving or being deleted. Wait for server confirmation, then try again.",
                            "kind": "undo",
                        }));
                        continue;
                    }
                    let current_before = load_message_with_caps(conn, &caps, &action.message_id)
                        .ok()
                        .flatten();
                    if let Some(ref cur) = current_before {
                        dirty_folders.insert((cur.account_id.clone(), cur.folder_path.clone()));
                    }
                    let is_permanent_remove = action_kind == "remove"
                        && action.intent.get("permanent").and_then(Value::as_bool) == Some(true);
                    if let (true, Some(prior_row)) = (
                        is_permanent_remove || current_before.is_none(),
                        action.prior_row.as_ref(),
                    ) {
                        try_restore_message_row_replace(conn, prior_row).map_err(|_| {
                            StateError::new("mail_db", "Could not restore mail state.")
                        })?;
                        if let Some(gmail_snap) = action.prior.get("gmailLabels") {
                            let gmail_id = current_before
                                .as_ref()
                                .map(|m| m.gmail_id.as_str())
                                .or_else(|| prior_row.get("gmail_id").and_then(Value::as_str))
                                .unwrap_or("");
                            try_restore_gmail_labels_snapshot(
                                conn,
                                &caps,
                                &action.account_id,
                                gmail_id,
                                gmail_snap,
                            )
                            .map_err(|_| {
                                StateError::new("mail_db", "Could not restore Gmail labels.")
                            })?;
                        }
                        if let Some(prior_fp) = action
                            .prior
                            .get("folderPath")
                            .and_then(Value::as_str)
                            .or_else(|| prior_row.get("folder_path").and_then(Value::as_str))
                            .filter(|s| !s.is_empty())
                        {
                            dirty_folders.insert((action.account_id.clone(), prior_fp.to_owned()));
                        }
                    } else {
                        try_write_prior_with_caps(
                            conn,
                            &caps,
                            &mut account_cache,
                            &action,
                            current_before.as_ref(),
                            Some(&mut dirty_folders),
                        )
                        .map_err(|_| {
                            StateError::new("mail_db", "Could not restore mail state.")
                        })?;
                    }
                    if let Some(ref op_id) = saved_undo_op_id {
                        let _ = conn.execute(
                            "INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?1, '{\"moves\":[]}')",
                            [op_id],
                        );
                    }
                    did_mutate = true;
                    touched_accounts.insert(action.account_id.clone());
                    reasons.insert("undo");
                    let restored_row = load_message_with_caps(conn, &caps, &action.message_id)
                        .ok()
                        .flatten();
                    outcomes.push(json!({
                        "id": action.message_id,
                        "actionId": action.id,
                        "generation": action.generation,
                        "status": "completed",
                        "kind": "undo",
                        "localFastPath": true,
                        "remoteCalls": 0,
                        "projection": display_of(restored_row.as_ref()),
                    }));
                    continue;
                }

                if action.phase == "closed" && action.receipt.as_deref() == Some("completed") {
                    if let Some(op_id) = saved_undo_op_id.filter(|s| !s.is_empty()) {
                        let fallback_cmds = undo_commands(conn, &caps, &[op_id]);
                        for fc in fallback_cmds.into_iter().rev() {
                            queue.push_front(fc);
                        }
                        continue;
                    }
                }

                let err_msg = if action.phase == "publishing" {
                    "This message is moving or being deleted. Wait for server confirmation, then try again."
                } else {
                    "This Undo is no longer available."
                };
                outcomes.push(json!({
                    "id": action.message_id,
                    "actionId": action.id,
                    "generation": action.generation,
                    "status": "failed",
                    "error": err_msg,
                    "kind": "undo",
                }));
                continue;
            }
            let pre_row = if let Some(conn) = db_mode.current_conn() {
                load_message_with_caps(conn, &caps, &cmd.message_id)
                    .ok()
                    .flatten()
            } else {
                None
            };
            if let (Some(conn), Some(row)) = (db_mode.current_conn(), pre_row.as_ref()) {
                if cmd.error.is_none()
                    && matches!(kind, "remove" | "move_provider" | "undo")
                    && account_exists_cached(conn, &caps, &mut account_cache, &row.account_id)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some("gmail_api")
                {
                    let ident = if !row.gmail_id.is_empty() {
                        format!("id:{}", row.gmail_id)
                    } else if row.uid > 0 && !row.rfc_message_id.is_empty() {
                        format!("rfc:{}", row.rfc_message_id)
                    } else {
                        String::new()
                    };
                    if !ident.is_empty()
                        && !gmail_seen.insert((row.account_id.clone(), kind.to_string(), ident))
                    {
                        continue;
                    }
                }
            }

            if stopped {
                outcomes.push(json!({
                    "id": if cmd.message_id.is_empty() { cmd.op_id.unwrap_or_default() } else { cmd.message_id },
                    "status": "not_attempted",
                    "kind": kind,
                }));
                continue;
            }
            if let Some((err_msg, _)) = cmd.error {
                if cmd.stop_batch {
                    stopped = true;
                }
                outcomes.push(json!({
                    "id": if cmd.message_id.is_empty() { cmd.op_id.unwrap_or_default() } else { cmd.message_id },
                    "status": "failed",
                    "error": err_msg,
                    "kind": kind,
                }));
                continue;
            }
            let conn = db_mode
                .current_conn()
                .expect("either rw_conn, ro_conn, or engine writer conn is open");
            let Some(current) = pre_row else {
                if cmd.stop_batch {
                    stopped = true;
                }
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "status": "failed",
                    "error": "Message or account is no longer available.",
                    "kind": kind,
                }));
                continue;
            };
            let actions = match assert_identity_ready_with_caps(
                conn,
                &caps,
                &mut account_cache,
                &cmd.message_id,
                Some(&current),
            ) {
                Ok(actions) => actions,
                Err(err_msg) => {
                    if cmd.stop_batch {
                        stopped = true;
                    }
                    let proj = display_of(Some(&current));
                    outcomes.push(json!({
                        "id": cmd.message_id,
                        "status": "failed",
                        "kind": kind,
                        "error": err_msg,
                        "projection": proj,
                        "generation": max_action_generation(conn, &cmd.message_id),
                    }));
                    continue;
                }
            };
            let transport =
                account_exists_cached(conn, &caps, &mut account_cache, &current.account_id)
                    .ok()
                    .flatten();
            let pre_source = cmd.source.clone().unwrap_or_else(|| source_of(&current));
            let pre_source_uid = pre_source.get("uid").and_then(Value::as_i64).unwrap_or(0);
            let restore_uid = cmd
                .intent
                .get("restore")
                .and_then(|r| r.get("uid"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if kind == "undo" && transport.is_some() && pre_source_uid <= 0 && restore_uid > 0 {
                if cmd.stop_batch {
                    stopped = true;
                }
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "status": "failed",
                    "kind": kind,
                    "error": "Message UID in the destination folder is unknown. Refresh before undoing.",
                    "projection": display_of(Some(&current)),
                    "generation": max_action_generation(conn, &cmd.message_id),
                }));
                continue;
            }
            if is_idempotent_flag_noop(&current, kind, &cmd.intent)
                && !has_unclosed_action_in_family(&actions, kind)
            {
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "status": "completed",
                    "kind": kind,
                    "readUndoable": if kind == "read" { Value::Bool(false) } else { Value::Null },
                    "projection": display_of(Some(&current)),
                }));
                continue;
            }
            let gmail_archive = transport.as_deref() == Some("gmail_api")
                && kind == "remove"
                && matches!(
                    cmd.intent.get("well").and_then(Value::as_str),
                    Some("archive")
                );
            let open = find_open_action_in_family(actions, kind);

            let mut just_opened_rw = false;
            match &mut db_mode {
                AcceptDbMode::Direct {
                    profile_dir,
                    ro_conn,
                    rw_conn,
                    rw_gate,
                } => {
                    if rw_conn.is_none() {
                        drop(ro_conn.take());
                        match open_rw_mail_db_locked(profile_dir, true) {
                            Ok((opened, rw_caps, gate)) => {
                                if opened.is_autocommit() {
                                    execute_batch_with_busy_retry(&opened, "BEGIN IMMEDIATE")
                                        .map_err(|err| {
                                            StateError::new(
                                                "mail_db",
                                                format!(
                                                    "Could not start mailbox state transaction. ({})",
                                                    sanitized_sqlite_error_tag(&err)
                                                ),
                                            )
                                        })?;
                                    started_tx = true;
                                }
                                caps = rw_caps;
                                *rw_conn = Some(opened);
                                *rw_gate = Some(gate);
                                just_opened_rw = true;
                            }
                            Err(err) => {
                                stopped = true;
                                outcomes.push(json!({
                                    "id": cmd.message_id,
                                    "status": "failed",
                                    "error": err.message,
                                    "kind": kind,
                                }));
                                continue;
                            }
                        }
                    }
                }
                AcceptDbMode::EngineWriter { conn } => {
                    if !started_tx && conn.is_autocommit() {
                        execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(|err| {
                            StateError::new(
                                "mail_db",
                                format!(
                                    "Could not start mailbox state transaction. ({})",
                                    sanitized_sqlite_error_tag(&err)
                                ),
                            )
                        })?;
                        started_tx = true;
                    }
                }
            }
            let conn = db_mode.writer_conn().expect("rw_conn opened");
            let (current, transport, gmail_archive, open) = if just_opened_rw {
                let Some(fresh_row) =
                    load_message_with_caps(conn, &caps, &cmd.message_id).ok().flatten()
                else {
                    if cmd.stop_batch {
                        stopped = true;
                    }
                    outcomes.push(json!({
                        "id": cmd.message_id,
                        "status": "failed",
                        "error": "Message or account is no longer available.",
                        "kind": kind,
                    }));
                    continue;
                };
                let fresh_actions = match assert_identity_ready_with_caps(
                    conn,
                    &caps,
                    &mut account_cache,
                    &cmd.message_id,
                    Some(&fresh_row),
                ) {
                    Ok(actions) => actions,
                    Err(err_msg) => {
                        if cmd.stop_batch {
                            stopped = true;
                        }
                        outcomes.push(json!({
                            "id": cmd.message_id,
                            "status": "failed",
                            "kind": kind,
                            "error": err_msg,
                            "projection": display_of(Some(&fresh_row)),
                            "generation": max_action_generation(conn, &cmd.message_id),
                        }));
                        continue;
                    }
                };
                if is_idempotent_flag_noop(&fresh_row, kind, &cmd.intent)
                    && !has_unclosed_action_in_family(&fresh_actions, kind)
                {
                    outcomes.push(json!({
                        "id": cmd.message_id,
                        "status": "completed",
                        "kind": kind,
                        "readUndoable": if kind == "read" { Value::Bool(false) } else { Value::Null },
                        "projection": display_of(Some(&fresh_row)),
                    }));
                    continue;
                }
                let fresh_transport =
                    account_exists_cached(conn, &caps, &mut account_cache, &fresh_row.account_id)
                        .ok()
                        .flatten();
                let fresh_gmail_archive = fresh_transport.as_deref() == Some("gmail_api")
                    && kind == "remove"
                    && matches!(
                        cmd.intent.get("well").and_then(Value::as_str),
                        Some("archive")
                    );
                let fresh_open = find_open_action_in_family(fresh_actions, kind);
                (fresh_row, fresh_transport, fresh_gmail_archive, fresh_open)
            } else {
                (current, transport, gmail_archive, open)
            };

            let reason_label: &'static str = match kind {
                "read" => "read",
                "star" => "star",
                "undo" => "undo",
                _ => "remove",
            };

            if let Some(open_row) = open {
                if open_row.phase == "accepted"
                    && open_row.intent.get("kind").and_then(Value::as_str) == Some(kind)
                {
                    let new_gen = max_action_generation(conn, &cmd.message_id) + 1;
                    {
                        let mut stmt = conn
                            .prepare_cached(
                                "UPDATE mail_actions SET generation = ?1, intent_json = ?2 WHERE id = ?3",
                            )
                            .map_err(|_| StateError::new("mail_db", "Could not update mail action."))?;
                        stmt.execute(params![new_gen, cmd.intent.to_string(), open_row.id])
                            .map_err(|_| StateError::new("mail_db", "Could not update mail action."))?;
                    }
                    did_mutate = true;
                    touched_accounts.insert(current.account_id.clone());
                    reasons.insert(reason_label);
                    if intent_matches_prior(&open_row.prior, &cmd.intent) && !gmail_archive {
                        let restored = ActionRow {
                            intent: cmd.intent.clone(),
                            generation: new_gen,
                            ..open_row
                        };
                        try_write_prior_with_caps(
                            conn,
                            &caps,
                            &mut account_cache,
                            &restored,
                            Some(&current),
                            Some(&mut dirty_folders),
                        )
                        .map_err(|_| StateError::new("mail_db", "Could not restore mail state."))?;
                        {
                            let mut stmt = conn
                                .prepare_cached(
                                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', prior_row_json = NULL WHERE id = ?1",
                                )
                                .map_err(|_| {
                                    StateError::new("mail_db", "Could not close mail action.")
                                })?;
                            stmt.execute([restored.id.clone()]).map_err(|_| {
                                StateError::new("mail_db", "Could not close mail action.")
                            })?;
                        }
                        let projected = projected_message_after_prior(&current, &restored);
                        outcomes.push(json!({
                            "id": cmd.message_id,
                            "actionId": restored.id,
                            "generation": new_gen,
                            "status": "completed",
                            "kind": kind,
                            "projection": display_of(projected.as_ref()),
                        }));
                        continue;
                    }
                    try_project_intent_with_caps(
                        conn,
                        &caps,
                        &mut account_cache,
                        &cmd.message_id,
                        Some(&current),
                        &cmd.intent,
                        Some(&mut dirty_folders),
                    )
                    .map_err(|_| StateError::new("mail_db", "Could not update mail state."))?;
                    let projected = projected_message_after_intent(&current, &cmd.intent);
                    pending.push(json!({
                        "id": cmd.message_id,
                        "actionId": open_row.id,
                        "generation": new_gen,
                        "readUndoable": changes_unread_to_read(&open_row.prior, &cmd.intent),
                        "projection": display_of(projected.as_ref()),
                    }));
                    continue;
                }
            }

            let mut prior = prior_of(&current);
            if transport.as_deref() == Some("gmail_api") {
                if let Some(labels_snap) = load_gmail_labels_snapshot(
                    conn,
                    &caps,
                    &current.account_id,
                    &current.gmail_id,
                ) {
                    prior["gmailLabels"] = labels_snap;
                }
            }
            let source = cmd.source.clone().unwrap_or_else(|| source_of(&current));
            let generation = max_action_generation(conn, &cmd.message_id) + 1;
            let act_id = next_id("act");
            let created_at = next_clock();
            let source_uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
            let has_account = transport.is_some();
            let is_remote_outlook_move = kind == "move_provider"
                && transport
                    .as_deref()
                    .is_some_and(is_outlook_graph_transport)
                && !current.gmail_id.is_empty();

            let settle_local = !has_account
                || (!is_remote_outlook_move
                    && source_uid == 0
                    && (kind != "undo" || restore_uid == 0));
            let is_permanent_remove =
                kind == "remove" && cmd.intent.get("permanent").and_then(Value::as_bool) == Some(true);
            let mut intent_to_store = cmd.intent.clone();
            if !settle_local
                && matches!(kind, "remove" | "move_provider")
                && !is_permanent_remove
                && intent_to_store.get("settleNotBeforeMs").is_none()
            {
                intent_to_store["settleNotBeforeMs"] =
                    json!(now_millis().saturating_add(LOCAL_UNDO_GRACE_MS));
            }
            let prior_row_json = if !settle_local && matches!(kind, "remove" | "move_provider") {
                snapshot_message_row(conn, &cmd.message_id).map(|v| v.to_string())
            } else {
                None
            };
            let applied_projection = kind != "undo" || settle_local;
            if applied_projection {
                try_project_intent_with_caps(
                    conn,
                    &caps,
                    &mut account_cache,
                    &cmd.message_id,
                    Some(&current),
                    &intent_to_store,
                    Some(&mut dirty_folders),
                )
                .map_err(|_| StateError::new("mail_db", "Could not update mail state."))?;
            }

            let mut undo_op_id: Option<String> = None;
            if settle_local {
                if kind == "undo" {
                    if let Some(op_id) = intent_to_store.get("opId").and_then(Value::as_str) {
                        let mut stmt = conn
                            .prepare_cached(
                                "INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?1, '{\"moves\":[]}')",
                            )
                            .map_err(|_| {
                                StateError::new("mail_db", "Could not record undo operation.")
                            })?;
                        stmt.execute([op_id]).map_err(|_| {
                            StateError::new("mail_db", "Could not record undo operation.")
                        })?;
                    }
                } else if matches!(kind, "remove" | "move_provider")
                    && intent_to_store.get("permanent").and_then(Value::as_bool) != Some(true)
                {
                    let dest_path = intent_to_store
                        .get("destPath")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let src_path = source
                        .get("folderPath")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let same_gmail =
                        transport.as_deref() == Some("gmail_api") && src_path == dest_path;
                    if !same_gmail {
                        undo_op_id = Some(
                            try_remember_move_op(
                                conn,
                                &current,
                                &source,
                                &prior,
                                dest_path,
                                source
                                    .get("uidValidity")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0),
                            )
                            .map_err(|_| {
                                StateError::new("mail_db", "Could not record undo operation.")
                            })?,
                        );
                    }
                }
            }

            let phase = if settle_local { "closed" } else { "accepted" };
            let receipt = if settle_local {
                Some("completed")
            } else {
                None
            };
            {
                let mut stmt = conn
                    .prepare_cached(
                        "INSERT INTO mail_actions (id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt, error, undo_op_id, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?13)",
                    )
                    .map_err(|_| StateError::new("mail_db", "Could not record mail action."))?;
                stmt.execute(params![
                    act_id,
                    batch_id,
                    cmd.message_id,
                    current.account_id,
                    generation,
                    intent_to_store.to_string(),
                    prior.to_string(),
                    prior_row_json,
                    source.to_string(),
                    phase,
                    receipt,
                    undo_op_id,
                    created_at,
                ])
                .map_err(|_| StateError::new("mail_db", "Could not record mail action."))?;
            }
            did_mutate = true;
            touched_accounts.insert(current.account_id.clone());
            reasons.insert(reason_label);

            let projected = if applied_projection {
                projected_message_after_intent(&current, &intent_to_store)
            } else {
                Some(current)
            };
            if settle_local {
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "actionId": act_id,
                    "generation": generation,
                    "status": "completed",
                    "kind": kind,
                    "readUndoable": if kind == "read" { Value::Bool(changes_unread_to_read(&prior, &intent_to_store)) } else { Value::Null },
                    "opId": undo_op_id,
                    "projection": display_of(projected.as_ref()),
                }));
            } else {
                let mut p = json!({
                    "id": cmd.message_id,
                    "actionId": act_id,
                    "generation": generation,
                    "projection": display_of(projected.as_ref()),
                });
                if let Some(not_before) = intent_to_store
                    .get("settleNotBeforeMs")
                    .and_then(Value::as_i64)
                {
                    p["settleNotBeforeMs"] = json!(not_before);
                }
                if changes_unread_to_read(&prior, &intent_to_store) {
                    p["readUndoable"] = json!(true);
                }
                pending.push(p);
            }
            if cmd.stop_batch && outcomes.last().is_some_and(|o| o["status"] == "failed") {
                stopped = true;
            }
        }
        Ok(())
    };

    let mut res = run_commands();
    if let Some(conn) = db_mode.writer_conn() {
        if res.is_ok() && !dirty_folders.is_empty() {
            if let Err(err) = flush_dirty_folder_counts(conn, &caps, &dirty_folders) {
                res = Err(StateError::new(
                    "mail_db",
                    format!(
                        "Could not update folder counts. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                ));
            }
        }
        match res {
            Ok(()) => {
                if started_tx && !conn.is_autocommit() {
                    if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
                        if !conn.is_autocommit() {
                            let _ = conn.execute_batch("ROLLBACK");
                        }
                        drop(db_mode);
                        return Err(StateError::new(
                            "mail_db",
                            format!(
                                "Could not commit mailbox state changes. ({})",
                                sanitized_sqlite_error_tag(&err)
                            ),
                        ));
                    }
                }
            }
            Err(err) => {
                if started_tx && !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                drop(db_mode);
                return Err(err);
            }
        }
    } else {
        res?;
    }

    drop(db_mode);

    let op_ids: Vec<String> = outcomes
        .iter()
        .filter(|o| o["status"] == "completed")
        .filter_map(|o| o["opId"].as_str().map(String::from))
        .collect();
    let mut events = Vec::new();
    if did_mutate || !pending.is_empty() {
        let mut acct_payload = json!({
            "source": "local",
            "accountIds": touched_accounts.into_iter().collect::<Vec<_>>(),
        });
        if reasons.len() == 1 {
            if let Some(reason) = reasons.into_iter().next() {
                acct_payload["reason"] = json!(reason);
            }
        } else if !reasons.is_empty() {
            acct_payload["reason"] = json!("mixed");
        }
        events.push(("mail:accountsUpdated".to_owned(), acct_payload));
    }
    if !outcomes.is_empty() {
        events.push((
            "mail:actionsSettled".to_owned(),
            json!({ "outcomes": outcomes, "opIds": op_ids }),
        ));
    }
    Ok((
        json!({
            "pending": pending,
            "outcomes": outcomes,
            "opIds": op_ids,
        }),
        events,
    ))
}

fn accept_all(
    profile_dir: &Path,
    ro_conn: Connection,
    ro_caps: TableSchemaCaps,
    commands: Vec<Command>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let (data, events) = accept_all_core(
        AcceptDbMode::Direct {
            profile_dir,
            ro_conn: Some(ro_conn),
            rw_conn: None,
            rw_gate: None,
        },
        ro_caps,
        commands,
    )?;
    for (ch, pl) in events {
        emit(&ch, pl);
    }
    Ok(data)
}

fn accept_all_on_engine(
    engine: &MailDbEngine,
    commands: Vec<Command>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let (data, events) = engine
        .write_raw(WritePriority::Foreground, move |conn| {
            let inner = (|| -> Result<(Value, Vec<(String, Value)>), StateError> {
                ensure_mailbox_state_schema(conn)?;
                let caps = TableSchemaCaps::probe(conn);
                accept_all_core(AcceptDbMode::EngineWriter { conn }, caps, commands)
            })();
            Ok(inner)
        })
        .map_err(map_storage_error)??;
    for (ch, pl) in events {
        emit(&ch, pl);
    }
    Ok(data)
}

pub fn handle_action(
    profile_dir: &Path,
    channel: &str,
    payload: &Value,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    handle_action_with_engine(profile_dir, None, None, channel, payload, emit)
}

pub fn handle_action_with_engine(
    profile_dir: &Path,
    engine: Option<Arc<MailDbEngine>>,
    cancel: Option<CancelToken>,
    channel: &str,
    payload: &Value,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    match channel {
        "mail:snoozeThread" => {
            return handle_snooze_with_engine(profile_dir, engine.as_deref(), payload, emit);
        }
        "mail:unsnoozeThread" => {
            return handle_unsnooze_with_engine(profile_dir, engine.as_deref(), payload, emit);
        }
        _ => {}
    }

    if let Some(eng) = engine.as_deref() {
        let (commands, toggle_star) = eng
            .read(ReadLane::Fast, cancel.as_ref(), |conn| {
                let caps = TableSchemaCaps::probe(conn);
                Ok(prepare_action_commands(conn, &caps, channel, payload))
            })
            .map_err(map_storage_error)??;
        let mut data = accept_all_on_engine(eng, commands, emit)?;
        if let Some(starred) = toggle_star {
            data["isStarred"] = json!(starred);
        }
        return Ok(data);
    }

    let (conn, caps) = open_ro_mail_db_with_caps(profile_dir)?;
    let (commands, toggle_star) = prepare_action_commands(&conn, &caps, channel, payload)?;
    let mut data = accept_all(profile_dir, conn, caps, commands, emit)?;
    if let Some(starred) = toggle_star {
        data["isStarred"] = json!(starred);
    }
    Ok(data)
}

fn prepare_action_commands(
    conn: &Connection,
    caps: &TableSchemaCaps,
    channel: &str,
    payload: &Value,
) -> Result<(Vec<Command>, Option<bool>), StateError> {
    match channel {
        "mail:markRead" | "mail:markReadBatch" => {
            if channel == "mail:markReadBatch"
                && payload.get("restoreRead").and_then(Value::as_bool) == Some(true)
            {
                let items = payload
                    .get("items")
                    .and_then(Value::as_array)
                    .ok_or_else(|| StateError::new("invalid", "Missing messages to restore."))?;
                let mut commands = Vec::new();
                for item in items {
                    let Some(id) = item
                        .get("emailId")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let Ok(Some(row)) = load_message_with_caps(conn, caps, id) else {
                        continue;
                    };
                    if let Some(acc_val) = item
                        .get("accountId")
                        .filter(|v| !v.is_null())
                        .or_else(|| payload.get("accountId").filter(|v| !v.is_null()))
                    {
                        if acc_val.as_str() != Some(row.account_id.as_str()) {
                            continue;
                        }
                    }
                    let Some(gen) = item.get("generation").and_then(Value::as_i64) else {
                        continue;
                    };
                    if !can_restore_read(conn, caps, &row, gen) {
                        continue;
                    }
                    commands.push(Command {
                        message_id: id.to_string(),
                        op_id: None,
                        error: None,
                        intent: json!({ "kind": "read", "unread": 1 }),
                        source: None,
                        stop_batch: true,
                    });
                }
                return Ok((commands, None));
            }
            if channel == "mail:markRead" {
                let Some(id) = payload
                    .get("emailId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                };
                if payload.get("isRead").and_then(Value::as_bool).is_none() {
                    return Err(StateError::new(
                        "flags",
                        "Read state needs a true or false value.",
                    ));
                }
                if load_message_with_caps(conn, caps, id)?.is_none() {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                }
            }
            let is_read = if channel == "mail:markRead" {
                payload["isRead"].as_bool().unwrap()
            } else {
                payload
                    .get("isRead")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            };
            verify_payload_account_targets(conn, caps, channel, payload)?;
            let ids = ids_from(conn, caps, channel, payload);
            if ids.is_empty() {
                return Err(StateError::new("invalid", "Select at least one message."));
            }
            let unread = if is_read { 0 } else { 1 };
            let commands = ids
                .into_iter()
                .map(|message_id| Command {
                    message_id,
                    op_id: None,
                    error: None,
                    intent: json!({ "kind": "read", "unread": unread }),
                    source: None,
                    stop_batch: true,
                })
                .collect();
            Ok((commands, None))
        }
        "mail:toggleStar" | "mail:toggleStarBatch" => {
            if channel == "mail:toggleStar" {
                let Some(id) = payload
                    .get("emailId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                };
                if load_message_with_caps(conn, caps, id)?.is_none() {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                }
            }
            let starred = payload
                .get("isStarred")
                .and_then(Value::as_bool)
                .ok_or_else(|| StateError::new("flags", "Star needs a true or false value."))?;
            verify_payload_account_targets(conn, caps, channel, payload)?;
            let ids = ids_from(conn, caps, channel, payload);
            if ids.is_empty() {
                return Err(StateError::new("invalid", "Select at least one message."));
            }
            let commands = ids
                .into_iter()
                .map(|message_id| Command {
                    message_id,
                    op_id: None,
                    error: None,
                    intent: json!({ "kind": "star", "starred": if starred { 1 } else { 0 } }),
                    source: None,
                    stop_batch: true,
                })
                .collect();
            Ok((
                commands,
                if channel == "mail:toggleStar" {
                    Some(starred)
                } else {
                    None
                },
            ))
        }
        "mail:undoRemoval" => {
            let op_ids: Vec<String> = payload
                .get("opIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let mut action_ids: Vec<String> = payload
                .get("actionIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(single_aid) = payload
                .get("actionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !action_ids.iter().any(|existing| existing == single_aid) {
                    action_ids.push(single_aid.to_owned());
                }
            }
            if op_ids.is_empty() && action_ids.is_empty() {
                return Err(StateError::new("invalid", "No operation to undo."));
            }
            let mut commands: Vec<Command> = action_ids
                .into_iter()
                .map(|action_id| Command {
                    message_id: String::new(),
                    op_id: None,
                    error: None,
                    intent: json!({
                        "kind": "undo_accepted",
                        "actionId": action_id,
                    }),
                    source: None,
                    stop_batch: false,
                })
                .collect();
            if !op_ids.is_empty() {
                commands.extend(undo_commands(conn, caps, &op_ids));
            }
            Ok((commands, None))
        }
        "mail:archive" | "mail:archiveBatch" | "mail:threadArchive" | "mail:delete"
        | "mail:deleteBatch" | "mail:threadTrash" | "mail:moveToFolder" => {
            let is_move_batch = is_move_to_folder_batch(channel, payload);
            if matches!(
                channel,
                "mail:archive" | "mail:delete" | "mail:moveToFolder"
            ) && !is_move_batch
                && payload
                    .get("emailId")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                return Err(StateError::new(
                    "email-gone",
                    "That message is no longer in the mailbox.",
                ));
            }
            if matches!(channel, "mail:threadArchive" | "mail:threadTrash")
                && (payload
                    .get("accountId")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                    || payload
                        .get("threadId")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty))
            {
                return Err(StateError::new("invalid", "Missing thread."));
            }
            let target_well_raw = payload
                .get("targetWellKnown")
                .or_else(|| payload.get("wellKnown"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let wants_junk_well = matches!(
                target_well_raw.to_ascii_lowercase().as_str(),
                "junkemail" | "spam" | "junk"
            );
            let dest_provider_id = if channel == "mail:moveToFolder" {
                payload
                    .get("destinationProviderId")
                    .or_else(|| payload.get("destination_provider_id"))
                    .or_else(|| payload.get("destinationId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            let force_move_provider = channel == "mail:moveToFolder"
                && payload
                    .get("intentKind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k == "move_provider");
            if channel == "mail:moveToFolder" {
                let target = payload
                    .get("targetFolderId")
                    .or_else(|| payload.get("destination"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_virtual = |candidate: &str| {
                    matches!(
                        candidate,
                        crate::virtual_folders::STARRED_ID
                            | crate::virtual_folders::UNREAD_ID
                            | "__morrow_all__"
                            | "__morrow_attention__"
                            | "__morrow_snoozed__"
                            | "__morrow_recent__"
                    ) || candidate.starts_with("__morrow_")
                };
                if is_virtual(target) || dest_provider_id.is_some_and(is_virtual) {
                    return Err(StateError::new(
                        "move",
                        "Choose a real folder. Filtered views cannot receive moved messages.",
                    ));
                }
                if target.is_empty() && dest_provider_id.is_none() && !wants_junk_well {
                    return Err(StateError::new("move", "Choose a folder."));
                }
            }

            verify_payload_account_targets(conn, caps, channel, payload)?;

            let ids = ids_from(conn, caps, channel, payload);
            if ids.is_empty() {
                return Err(StateError::new("invalid", "Select at least one message."));
            }
            let mut account_cache: HashMap<String, Option<String>> = HashMap::new();
            if payload.get("moveToTrashOnly").and_then(Value::as_bool) == Some(true) {
                if !matches!(
                    channel,
                    "mail:delete" | "mail:threadTrash" | "mail:deleteBatch"
                ) {
                    return Err(StateError::new(
                        "invalid",
                        "Choose the Move to Trash action.",
                    ));
                }
                for id in &ids {
                    if let Some(row) = load_message_with_caps(conn, caps, id)? {
                        if is_trash_folder(conn, &row.account_id, &row.folder_path) {
                            return Err(StateError::new(
                                "already-trash",
                                "A selected message is already in Trash. Refresh and use Move to folder to restore it. No message was deleted.",
                            ));
                        }
                    }
                }
            }

            let folder_well = payload
                .get("folderWellKnownName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let permanent = channel == "mail:deleteBatch"
                && payload.get("moveToTrashOnly").and_then(Value::as_bool) != Some(true)
                && matches!(folder_well, "deleteditems" | "trash");
            let (well, target_path) = if channel == "mail:moveToFolder" {
                let raw_target = payload
                    .get("targetFolderId")
                    .or_else(|| payload.get("destination"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if raw_target.is_none() && wants_junk_well {
                    (Some("junkemail"), None)
                } else {
                    (None, raw_target)
                }
            } else if !permanent {
                let wk = if matches!(
                    channel,
                    "mail:delete" | "mail:threadTrash" | "mail:deleteBatch"
                ) {
                    "deleteditems"
                } else {
                    "archive"
                };
                (Some(wk), None)
            } else {
                (None, None)
            };

            if channel == "mail:moveToFolder" {
                let is_junk_alias = wants_junk_well
                    || target_path.is_some_and(|tp| {
                        tp.eq_ignore_ascii_case("Junk")
                            || tp.eq_ignore_ascii_case("Spam")
                            || tp.eq_ignore_ascii_case("Junk Email")
                            || tp.eq_ignore_ascii_case("Junk E-mail")
                            || tp.eq_ignore_ascii_case("Bulk Mail")
                    });
                if is_junk_alias {
                    for id in &ids {
                        if let Some(row) = load_message_with_caps(conn, caps, id)? {
                            let is_imap = account_exists_cached(
                                conn,
                                caps,
                                &mut account_cache,
                                &row.account_id,
                            )?
                            .as_deref()
                                != Some("gmail_api");
                            let has_target = target_path
                                .and_then(|tp| folder_by_path(conn, &row.account_id, tp))
                                .is_some();
                            let has_junk =
                                folder_by_well_known(conn, &row.account_id, "junkemail").is_some();
                            if is_imap && !has_target && !has_junk {
                                return Err(StateError::new(
                                    "no_junk_folder",
                                    "This IMAP server has no Spam or Junk folder. Create a “Junk” folder in Folders & labels first, or use Move to trash.",
                                ));
                            }
                        }
                    }
                }
            }

            let commands = ids
                .into_iter()
                .map(|id| {
                    build_remove_command(
                        conn,
                        caps,
                        &mut account_cache,
                        &id,
                        well,
                        target_path,
                        dest_provider_id,
                        force_move_provider,
                        permanent,
                    )
                })
                .collect();
            Ok((commands, None))
        }
        _ => Err(StateError::new("unsupported", "Unsupported channel.")),
    }
}

fn run_snooze_write(
    conn: &Connection,
    account_id: &str,
    thread_id: &str,
    iso: &str,
) -> Result<(), StateError> {
    execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(|err| {
        StateError::new(
            "mail_db",
            format!(
                "Snooze update failed. ({})",
                sanitized_sqlite_error_tag(&err)
            ),
        )
    })?;
    if let Err(err) = conn.execute(
        "INSERT OR REPLACE INTO snooze (account_id, thread_id, until_iso) VALUES (?1, ?2, ?3)",
        params![account_id, thread_id, iso],
    ) {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(StateError::new(
            "mail_db",
            format!(
                "Snooze update failed. ({})",
                sanitized_sqlite_error_tag(&err)
            ),
        ));
    }
    if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(StateError::new(
            "mail_db",
            format!(
                "Snooze update failed. ({})",
                sanitized_sqlite_error_tag(&err)
            ),
        ));
    }
    Ok(())
}

fn handle_snooze_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    payload: &Value,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let raw_until = payload
        .get("snoozedUntil")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = now_millis();
    let Some(when) = parse_iso8601_millis(raw_until) else {
        return Err(StateError::new(
            "snoozed_until_in_past",
            "Pick a time in the future.",
        ));
    };
    if when <= now + 1000 {
        return Err(StateError::new(
            "snoozed_until_in_past",
            "Pick a time in the future.",
        ));
    }
    if when - now > SNOOZE_MAX_MS {
        return Err(StateError::new(
            "snoozed_until_too_far",
            "Snooze stays within a year.",
        ));
    }
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    let iso = format_iso8601_millis(when);
    if let Some(eng) = engine {
        let acc = account_id.to_owned();
        let tid = thread_id.to_owned();
        let iso_owned = iso.clone();
        eng.write_raw(WritePriority::Foreground, move |conn| {
            let res = (|| -> Result<(), StateError> {
                ensure_mailbox_state_schema(conn)?;
                run_snooze_write(conn, &acc, &tid, &iso_owned)
            })();
            Ok(res)
        })
        .map_err(map_storage_error)??;
    } else {
        let (conn, _caps, _gate) = open_rw_mail_db_locked(profile_dir, true)?;
        run_snooze_write(&conn, account_id, thread_id, &iso)?;
        drop(conn);
        drop(_gate);
    }
    emit(
        "mail:accountsUpdated",
        json!({ "source": "local", "reason": "snooze", "accountIds": [account_id] }),
    );
    Ok(json!({ "snoozedUntil": iso }))
}

fn run_unsnooze_write(
    conn: &Connection,
    account_id: &str,
    thread_id: &str,
) -> Result<(), StateError> {
    execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(|err| {
        StateError::new(
            "mail_db",
            format!(
                "Unsnooze update failed. ({})",
                sanitized_sqlite_error_tag(&err)
            ),
        )
    })?;
    if let Err(err) = conn.execute(
        "DELETE FROM snooze WHERE account_id = ?1 AND thread_id = ?2",
        params![account_id, thread_id],
    ) {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(StateError::new(
            "mail_db",
            format!(
                "Unsnooze update failed. ({})",
                sanitized_sqlite_error_tag(&err)
            ),
        ));
    }
    if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(StateError::new(
            "mail_db",
            format!(
                "Unsnooze update failed. ({})",
                sanitized_sqlite_error_tag(&err)
            ),
        ));
    }
    Ok(())
}

fn handle_unsnooze_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    payload: &Value,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    if let Some(eng) = engine {
        let acc = account_id.to_owned();
        let tid = thread_id.to_owned();
        eng.write_raw(WritePriority::Foreground, move |conn| {
            let res = (|| -> Result<(), StateError> {
                ensure_mailbox_state_schema(conn)?;
                run_unsnooze_write(conn, &acc, &tid)
            })();
            Ok(res)
        })
        .map_err(map_storage_error)??;
    } else {
        let (conn, _caps, _gate) = open_rw_mail_db_locked(profile_dir, true)?;
        run_unsnooze_write(&conn, account_id, thread_id)?;
        drop(conn);
        drop(_gate);
    }
    emit(
        "mail:accountsUpdated",
        json!({ "source": "local", "reason": "snooze", "accountIds": [account_id] }),
    );
    Ok(Value::Bool(true))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y.checked_sub(i64::from(m <= 2))?;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m as u32, d as u32)
}

fn parse_iso8601_millis(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if !s.is_ascii() {
        return None;
    }
    let (date_part, rest) = s.split_once('T')?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some()
        || !(0..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }

    let (time_part, offset_ms): (&str, i64) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0)
    } else {
        let idx = rest.rfind(['+', '-'])?;
        let (t, off) = rest.split_at(idx);
        let sign: i64 = if off.starts_with('+') { 1 } else { -1 };
        let (oh, om) = off[1..].split_once(':')?;
        let h: i64 = oh.parse().ok()?;
        let m: i64 = om.parse().ok()?;
        if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
            return None;
        }
        (t, sign * (h * 3600 + m * 60) * 1000)
    };

    let (hms, ms_str) = time_part.split_once('.').unwrap_or((time_part, "0"));
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if t.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    if !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms_padded = format!("{:0<3}", ms_str.get(..ms_str.len().min(3))?);
    let ms: i64 = ms_padded.parse().ok()?;

    let days = days_from_civil(year, month, day)?;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec)?;
    secs.checked_mul(1000)?
        .checked_add(ms)?
        .checked_sub(offset_ms)
}

pub fn format_iso8601_millis(epoch_ms: i64) -> String {
    let total_secs = epoch_ms.div_euclid(1000);
    let ms = epoch_ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let rem = total_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let h = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{sec:02}.{ms:03}Z")
}

#[derive(Debug, Clone)]
pub struct AcceptedImapMoveInfo {
    pub action_id: String,
    pub account_id: String,
    pub message_id: String,
    pub kind: String,
    pub src_folder: String,
    pub dest_folder: String,
    pub uid: i64,
    pub uid_validity: i64,
}

#[derive(Debug, Clone)]
pub enum ImapMoveSettlementKind {
    Completed { new_uid: i64, new_uid_validity: i64 },
    Failed { error: String },
    Unknown { error: String },
}

#[derive(Debug, Clone)]
pub struct PendingMailAction {
    pub action_id: String,
    pub account_id: String,
    pub mail_transport: String,
    pub message_id: String,
    pub generation: i64,
    pub kind: String,
    pub unread: Option<i64>,
    pub starred: Option<i64>,
    pub permanent: bool,
    pub well: Option<String>,
    pub dest_well: Option<String>,
    pub src_folder: String,
    pub dest_folder: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: String,
    pub src_label_id: String,
    pub dest_label_id: String,
    pub src_well: String,
    pub destination_provider_id: String,
    pub settle_not_before_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum ClaimActionOutcome {
    NotFound,
    NotAccepted,
    Superseded(Value),
    Claimed(Box<PendingMailAction>),
}

#[derive(Debug, Clone)]
pub enum MailActionSettlementKind {
    Completed {
        new_uid: Option<i64>,
        new_uid_validity: Option<i64>,
        gmail_labels: Option<Vec<String>>,
    },
    Failed {
        error: String,
    },
    Unknown {
        error: String,
    },
    Superseded,
}

fn intent_family(kind: &str) -> &str {
    match kind {
        "remove" | "move_provider" | "undo" => "move",
        other => other,
    }
}

fn gmail_label_for_folder(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    path: &str,
) -> (String, String) {
    if path.is_empty() {
        return (String::new(), String::new());
    }
    let sql = if caps.folders_provider_id {
        "SELECT COALESCE(NULLIF(TRIM(provider_id), ''), ''), COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND path = ?2"
    } else {
        "SELECT '', COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND path = ?2"
    };
    let (pid, wk) = conn
        .prepare_cached(sql)
        .ok()
        .and_then(|mut s| {
            s.query_row(params![account_id, path], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .ok()
        })
        .unwrap_or_else(|| (String::new(), String::new()));
    let label = if !pid.is_empty() {
        pid
    } else {
        match wk.trim().to_ascii_lowercase().as_str() {
            "inbox" => "INBOX".to_owned(),
            "sentitems" | "sent" => "SENT".to_owned(),
            "drafts" => "DRAFT".to_owned(),
            "deleteditems" | "trash" => "TRASH".to_owned(),
            "junkemail" | "spam" | "junk" => "SPAM".to_owned(),
            "all" => "__gmail_all__".to_owned(),
            _ => path.to_owned(),
        }
    };
    (label, wk.to_ascii_lowercase())
}

fn has_newer_pending_in_family(
    conn: &Connection,
    message_id: &str,
    generation: i64,
    kind: &str,
) -> bool {
    let target_family = intent_family(kind);
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT intent_json FROM mail_actions
         WHERE message_id = ?1 AND generation > ?2 AND phase IN ('accepted', 'publishing')",
    ) else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![message_id, generation], |r| r.get::<_, String>(0))
    else {
        return false;
    };
    for raw in rows.flatten() {
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let row_kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");
        if intent_family(row_kind) == target_family {
            return true;
        }
    }
    false
}

fn update_gmail_messages_labels(
    conn: &Connection,
    caps: &TableSchemaCaps,
    account_id: &str,
    gmail_id: &str,
    labels: &[String],
) {
    if gmail_id.is_empty() || !caps.gmail_messages_exists {
        return;
    }
    let Ok(labels_json) = serde_json::to_string(labels) else {
        return;
    };
    let updated = conn
        .execute(
            "UPDATE gmail_messages SET labels_json = ?3 WHERE account_id = ?1 AND provider_id = ?2",
            params![account_id, gmail_id, labels_json],
        )
        .unwrap_or(0);
    if updated == 0 {
        if caps.gmail_messages_local_uid {
            let next_uid: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(local_uid), 0) + 1 FROM gmail_messages WHERE account_id = ?1",
                    [account_id],
                    |r| r.get(0),
                )
                .unwrap_or(1);
            let _ = conn.execute(
                "INSERT INTO gmail_messages (account_id, provider_id, local_uid, labels_json) VALUES (?1, ?2, ?3, ?4)",
                params![account_id, gmail_id, next_uid, labels_json],
            );
        } else {
            let _ = conn.execute(
                "INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES (?1, ?2, ?3)",
                params![account_id, gmail_id, labels_json],
            );
        }
    }
}

pub fn list_pending_action_ids_for_account(
    profile_dir: &Path,
    account_id: &str,
) -> Result<Vec<String>, StateError> {
    list_pending_action_ids_for_account_with_engine(profile_dir, None, account_id)
}

pub fn list_pending_action_ids_for_account_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    account_id: &str,
) -> Result<Vec<String>, StateError> {
    with_optional_engine_read(profile_dir, engine, ReadLane::Pooled, |conn, _caps| {
        if !table_exists(conn, "mail_actions") {
            return Ok(Vec::new());
        }
        let mut stmt = conn
            .prepare(
                "SELECT id FROM mail_actions
                 WHERE account_id = ?1 AND phase = 'accepted' AND phase <> 'closed'
                 ORDER BY created_at ASC, generation ASC",
            )
            .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?;
        let ids = stmt
            .query_map([account_id], |r| r.get::<_, String>(0))
            .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?
            .filter_map(Result::ok)
            .collect();
        Ok(ids)
    })
}

pub fn list_due_pending_action_ids_for_account(
    profile_dir: &Path,
    account_id: &str,
    now_ms: i64,
    ignore_grace: bool,
) -> Result<Vec<String>, StateError> {
    list_due_pending_action_ids_for_account_with_engine(
        profile_dir,
        None,
        account_id,
        now_ms,
        ignore_grace,
    )
}

pub fn list_due_pending_action_ids_for_account_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    account_id: &str,
    now_ms: i64,
    ignore_grace: bool,
) -> Result<Vec<String>, StateError> {
    with_optional_engine_read(profile_dir, engine, ReadLane::Pooled, |conn, _caps| {
        if !table_exists(conn, "mail_actions") {
            return Ok(Vec::new());
        }
        let mut stmt = conn
            .prepare(
                "SELECT id, intent_json FROM mail_actions
                 WHERE account_id = ?1 AND phase = 'accepted' AND phase <> 'closed'
                 ORDER BY created_at ASC, generation ASC",
            )
            .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?;
        let ids = stmt
            .query_map([account_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?
            .filter_map(Result::ok)
            .filter(|(_, intent_raw)| {
                if ignore_grace {
                    return true;
                }
                let not_before = serde_json::from_str::<Value>(intent_raw)
                    .ok()
                    .and_then(|v| v.get("settleNotBeforeMs").and_then(Value::as_i64))
                    .unwrap_or(0);
                not_before <= now_ms
            })
            .map(|(id, _)| id)
            .collect();
        Ok(ids)
    })
}

pub fn next_pending_action_due_ms_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    account_id: &str,
) -> Result<Option<i64>, StateError> {
    with_optional_engine_read(profile_dir, engine, ReadLane::Pooled, |conn, _caps| {
        if !table_exists(conn, "mail_actions") {
            return Ok(None);
        }
        let mut stmt = conn
            .prepare(
                "SELECT intent_json FROM mail_actions
                 WHERE account_id = ?1 AND phase = 'accepted' AND phase <> 'closed'",
            )
            .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?;
        let mut earliest: Option<i64> = None;
        let rows = stmt
            .query_map([account_id], |r| r.get::<_, String>(0))
            .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?;
        for raw in rows.flatten() {
            let not_before = serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.get("settleNotBeforeMs").and_then(Value::as_i64))
                .unwrap_or(0);
            earliest = Some(match earliest {
                Some(prev) => prev.min(not_before),
                None => not_before,
            });
        }
        Ok(earliest)
    })
}

pub fn claim_pending_action(
    profile_dir: &Path,
    action_id: &str,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<ClaimActionOutcome, StateError> {
    claim_pending_action_with_engine(profile_dir, None, action_id, emit)
}

pub fn claim_pending_action_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    action_id: &str,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<ClaimActionOutcome, StateError> {
    let action_id_owned = action_id.to_owned();
    let (outcome, superseded_event) = with_optional_engine_write(
        profile_dir,
        engine,
        WritePriority::Background,
        move |conn, caps| {
            let action_id = action_id_owned.as_str();
            if !table_exists(conn, "mail_actions") {
                return Ok((ClaimActionOutcome::NotFound, None));
            }
            execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(|err| {
                StateError::new(
                    "mail_db",
                    format!(
                        "Could not start claim mail action transaction. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                )
            })?;
            let row = match conn
                .query_row(
                    "SELECT message_id, account_id, generation, intent_json, source_json, phase
                     FROM mail_actions WHERE id = ?1",
                    [action_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()
            {
                Ok(row) => row,
                Err(_) => {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(StateError::new(
                        "mail_db",
                        "Could not inspect pending mail action.",
                    ));
                }
            };
            let Some((message_id, account_id, generation, intent_raw, source_raw, phase)) = row
            else {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Ok((ClaimActionOutcome::NotFound, None));
            };
            if phase != "accepted" {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Ok((ClaimActionOutcome::NotAccepted, None));
            }
            let intent: Value = serde_json::from_str(&intent_raw).unwrap_or(Value::Null);
            let source: Value = serde_json::from_str(&source_raw).unwrap_or(Value::Null);
            let kind = intent
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            if has_newer_pending_in_family(conn, &message_id, generation, &kind) {
                if let Err(err) = conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'superseded', prior_row_json = NULL WHERE id = ?1 AND phase = 'accepted'",
                    [action_id],
                ) {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(StateError::new(
                        "mail_db",
                        format!(
                            "Could not supersede stale mail action. ({})",
                            sanitized_sqlite_error_tag(&err)
                        ),
                    ));
                }
                let fresh_row = load_message_with_caps(conn, &caps, &message_id)
                    .ok()
                    .flatten();
                if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(StateError::new(
                        "mail_db",
                        format!(
                            "Could not commit superseded mail action. ({})",
                            sanitized_sqlite_error_tag(&err)
                        ),
                    ));
                }
                let outcome_val = json!({
                    "id": message_id,
                    "actionId": action_id,
                    "generation": generation,
                    "status": "superseded",
                    "kind": kind,
                    "projection": display_of(fresh_row.as_ref()),
                });
                let event = json!({ "outcomes": [outcome_val.clone()], "opIds": [] });
                return Ok((ClaimActionOutcome::Superseded(outcome_val), Some(event)));
            }

            let claimed = match conn.execute(
                "UPDATE mail_actions SET phase = 'publishing' WHERE id = ?1 AND phase = 'accepted'",
                [action_id],
            ) {
                Ok(n) => n,
                Err(err) => {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(StateError::new(
                        "mail_db",
                        format!(
                            "Could not claim pending mail action. ({})",
                            sanitized_sqlite_error_tag(&err)
                        ),
                    ));
                }
            };
            if claimed == 0 {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Ok((ClaimActionOutcome::NotAccepted, None));
            }

            let mail_transport = match account_exists_with_caps(conn, &caps, &account_id) {
                Ok(found) => found.unwrap_or_else(|| "imap".to_owned()),
                Err(err) => {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(err);
                }
            };
            let msg_row = load_message_with_caps(conn, &caps, &message_id)
                .ok()
                .flatten();
            let gmail_id = msg_row
                .as_ref()
                .map(|m| m.gmail_id.clone())
                .unwrap_or_default();
            let uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
            let uid_validity = source
                .get("uidValidity")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let src_folder = source
                .get("folderPath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let dest_folder = if kind == "undo" {
                intent
                    .get("restore")
                    .and_then(|r| r.get("folderPath"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            } else {
                intent
                    .get("destPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let (src_label_id, src_well) =
                gmail_label_for_folder(conn, &caps, &account_id, &src_folder);
            let (dest_label_id, _) =
                gmail_label_for_folder(conn, &caps, &account_id, &dest_folder);
            let destination_provider_id = intent
                .get("destination_provider_id")
                .or_else(|| intent.get("destinationProviderId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    folder_by_path_with_provider(conn, &caps, &account_id, &dest_folder)
                        .map(|(_, _, pid)| pid)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            let settle_not_before_ms = intent.get("settleNotBeforeMs").and_then(Value::as_i64);

            if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(StateError::new(
                    "mail_db",
                    format!(
                        "Could not commit claimed mail action. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                ));
            }

            Ok((
                ClaimActionOutcome::Claimed(Box::new(PendingMailAction {
                    action_id: action_id.to_owned(),
                    account_id,
                    mail_transport,
                    message_id,
                    generation,
                    kind,
                    unread: intent.get("unread").and_then(Value::as_i64),
                    starred: intent.get("starred").and_then(Value::as_i64),
                    permanent: intent.get("permanent").and_then(Value::as_bool) == Some(true),
                    well: intent
                        .get("well")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    dest_well: intent
                        .get("destWell")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    src_folder,
                    dest_folder,
                    uid,
                    uid_validity,
                    gmail_id,
                    src_label_id,
                    dest_label_id,
                    src_well,
                    destination_provider_id,
                    settle_not_before_ms,
                })),
                None,
            ))
        },
    )?;
    if let Some(event) = superseded_event {
        emit("mail:actionsSettled", event);
    }
    Ok(outcome)
}

pub fn release_claimed_action(profile_dir: &Path, action_id: &str) -> Result<(), StateError> {
    release_claimed_action_with_engine(profile_dir, None, action_id)
}

pub fn release_claimed_action_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    action_id: &str,
) -> Result<(), StateError> {
    let action_id_owned = action_id.to_owned();
    with_optional_engine_write(
        profile_dir,
        engine,
        WritePriority::Background,
        move |conn, _caps| {
            let action_id = action_id_owned.as_str();
            if !table_exists(conn, "mail_actions") {
                return Ok(());
            }
            execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(|err| {
                StateError::new(
                    "mail_db",
                    format!(
                        "Could not release claimed mail action. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                )
            })?;
            if let Err(err) = conn.execute(
                "UPDATE mail_actions SET phase = 'accepted' WHERE id = ?1 AND phase = 'publishing'",
                [action_id],
            ) {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(StateError::new(
                    "mail_db",
                    format!(
                        "Could not release claimed mail action. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                ));
            }
            if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(StateError::new(
                    "mail_db",
                    format!(
                        "Could not release claimed mail action. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                ));
            }
            Ok(())
        },
    )
}

pub fn inspect_post_publish_state(
    profile_dir: &Path,
    action_id: &str,
    message_id: &str,
    generation: i64,
    kind: &str,
) -> Result<(bool, bool), StateError> {
    inspect_post_publish_state_with_engine(
        profile_dir,
        None,
        action_id,
        message_id,
        generation,
        kind,
    )
}

pub fn inspect_post_publish_state_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    action_id: &str,
    message_id: &str,
    generation: i64,
    kind: &str,
) -> Result<(bool, bool), StateError> {
    with_optional_engine_read(profile_dir, engine, ReadLane::Pooled, |conn, _caps| {
        if !table_exists(conn, "mail_actions") {
            return Ok((false, false));
        }
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM mail_actions WHERE id = ?1 LIMIT 1",
                [action_id],
                |_| Ok(true),
            )
            .optional()
            .map_err(|_| StateError::new("mail_db", "Could not inspect post-publish mail action."))?
            .unwrap_or(false);
        if !exists {
            return Ok((false, false));
        }
        let newer = has_newer_pending_in_family(conn, message_id, generation, kind);
        Ok((true, newer))
    })
}

fn resolved_move_uid_uv(
    transport: &str,
    src_folder: &str,
    dest_path: &str,
    fallback_uid: i64,
    fallback_uv: i64,
    new_uid: Option<i64>,
    new_uid_validity: Option<i64>,
) -> (i64, i64) {
    let is_provider_api = transport == "gmail_api" || is_outlook_graph_transport(transport);
    if !is_provider_api && src_folder != dest_path {
        match new_uid {
            Some(u) if u > 0 => (u, new_uid_validity.filter(|&uv| uv > 0).unwrap_or(0)),
            _ => (0, 0),
        }
    } else {
        let final_uid = match new_uid {
            Some(u) if u > 0 => u,
            Some(_) => 0,
            None => fallback_uid,
        };
        let final_uv = match new_uid_validity {
            Some(uv) if uv > 0 => uv,
            _ => fallback_uv,
        };
        (final_uid, final_uv)
    }
}

fn settle_action_on_conn(
    conn: &Connection,
    caps: &TableSchemaCaps,
    action: &ActionRow,
    source: &Value,
    outcome: MailActionSettlementKind,
) -> Result<Value, StateError> {
    let kind = action
        .intent
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let src_folder = source
        .get("folderPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut account_cache: HashMap<String, Option<String>> = HashMap::new();
    let transport = account_exists_cached(conn, caps, &mut account_cache, &action.account_id)?
        .unwrap_or_default();

    let settled_outcome = match outcome {
        MailActionSettlementKind::Superseded => {
            conn.execute(
                "UPDATE mail_actions SET phase = 'closed', receipt = 'superseded', prior_row_json = NULL WHERE id = ?1 AND phase IN ('accepted', 'publishing')",
                [&action.id],
            )
            .map_err(|_| StateError::new("mail_db", "Could not supersede mail action."))?;
            let fresh_row = load_message_with_caps(conn, caps, &action.message_id)
                .ok()
                .flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "superseded",
                "kind": kind,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
        MailActionSettlementKind::Completed {
            new_uid,
            new_uid_validity,
            gmail_labels,
        } => {
            let mut undo_op_id: Option<String> = None;
            let mut read_undoable = Value::Null;
            if kind == "read" || kind == "star" {
                let msg_row = load_message_with_caps(conn, caps, &action.message_id)
                    .ok()
                    .flatten();
                if let (Some(labels), Some(msg)) = (gmail_labels.as_ref(), msg_row.as_ref()) {
                    update_gmail_messages_labels(
                        conn,
                        caps,
                        &action.account_id,
                        &msg.gmail_id,
                        labels,
                    );
                }
                if kind == "read" {
                    read_undoable =
                        Value::Bool(changes_unread_to_read(&action.prior, &action.intent));
                    if let Some(ref msg) = msg_row {
                        try_recompute_folder_counts_with_caps(
                            conn,
                            caps,
                            &action.account_id,
                            &[msg.folder_path.as_str()],
                        )
                        .map_err(|_| {
                            StateError::new("mail_db", "Could not update folder counts.")
                        })?;
                    }
                }
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', prior_row_json = NULL WHERE id = ?1 AND phase IN ('accepted', 'publishing')",
                    [&action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            } else if kind == "remove"
                && action.intent.get("permanent").and_then(Value::as_bool) == Some(true)
            {
                try_recompute_folder_counts_with_caps(
                    conn,
                    caps,
                    &action.account_id,
                    &[src_folder.as_str()],
                )
                .map_err(|_| StateError::new("mail_db", "Could not update folder counts."))?;
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', prior_row_json = NULL WHERE id = ?1 AND phase IN ('accepted', 'publishing')",
                    [&action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            } else if kind == "undo" {
                let restore = &action.intent["restore"];
                let dest_path = restore
                    .get("folderPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let restore_uid = restore.get("uid").and_then(Value::as_i64).unwrap_or(0);
                let restore_uv = restore
                    .get("uidValidity")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let (final_uid, final_uv) = resolved_move_uid_uv(
                    &transport,
                    &src_folder,
                    &dest_path,
                    restore_uid,
                    restore_uv,
                    new_uid,
                    new_uid_validity,
                );
                let is_draft = restore.get("isDraft").and_then(Value::as_i64).unwrap_or(0);
                let prev_msg = load_message_with_caps(conn, caps, &action.message_id)
                    .ok()
                    .flatten();
                conn.execute(
                    "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
                    params![dest_path, final_uid, final_uv, is_draft, action.message_id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not restore moved message."))?;
                if let Some(ref msg) = prev_msg {
                    if let Some(ref labels) = gmail_labels {
                        update_gmail_messages_labels(
                            conn,
                            caps,
                            &action.account_id,
                            &msg.gmail_id,
                            labels,
                        );
                    } else {
                        try_sync_gmail_labels_on_move(
                            conn,
                            caps,
                            &mut account_cache,
                            msg,
                            &src_folder,
                            &dest_path,
                        )
                        .map_err(|_| {
                            StateError::new("mail_db", "Could not update Gmail labels.")
                        })?;
                    }
                }
                if let Some(op_id) = action.intent.get("opId").and_then(Value::as_str) {
                    let _ = conn.execute(
                        "INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?1, '{\"moves\":[]}')",
                        [op_id],
                    );
                }
                try_recompute_folder_counts_with_caps(
                    conn,
                    caps,
                    &action.account_id,
                    &[src_folder.as_str(), dest_path.as_str()],
                )
                .map_err(|_| StateError::new("mail_db", "Could not update folder counts."))?;
                let dest_well = folder_by_path(conn, &action.account_id, &dest_path)
                    .map(|(_, w)| w)
                    .unwrap_or_default();
                if (dest_well.eq_ignore_ascii_case("inbox")
                    || dest_path.eq_ignore_ascii_case("INBOX"))
                    && final_uid > 0
                    && caps.inbox_rules_exists
                {
                    let _ = conn.execute(
                        "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2",
                        params![final_uid, action.account_id],
                    );
                }
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', undo_op_id = ?1, prior_row_json = NULL WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                    params![undo_op_id, action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            } else {
                let dest_path = action
                    .intent
                    .get("destPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let source_uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
                let source_uv = source
                    .get("uidValidity")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let (final_uid, final_uv) = resolved_move_uid_uv(
                    &transport,
                    &src_folder,
                    &dest_path,
                    source_uid,
                    source_uv,
                    new_uid,
                    new_uid_validity,
                );
                let is_draft =
                    if action.intent.get("destWell").and_then(Value::as_str) == Some("drafts") {
                        1
                    } else {
                        0
                    };
                let prev_msg = load_message_with_caps(conn, caps, &action.message_id)
                    .ok()
                    .flatten();
                conn.execute(
                    "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
                    params![dest_path, final_uid, final_uv, is_draft, action.message_id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not update moved message."))?;
                if let Some(ref msg) = prev_msg {
                    if let Some(ref labels) = gmail_labels {
                        update_gmail_messages_labels(
                            conn,
                            caps,
                            &action.account_id,
                            &msg.gmail_id,
                            labels,
                        );
                    }
                }
                if let Some(msg) = load_message_with_caps(conn, caps, &action.message_id)? {
                    let same_gmail = transport == "gmail_api" && src_folder == dest_path;
                    let is_provider_api =
                        transport == "gmail_api" || is_outlook_graph_transport(&transport);
                    let missing_remote_move_uid =
                        !is_provider_api && src_folder != dest_path && final_uid <= 0;
                    if !same_gmail && !missing_remote_move_uid {
                        undo_op_id = remember_move_op_with_dest(
                            conn,
                            &msg,
                            source,
                            &action.prior,
                            &dest_path,
                            final_uid,
                            final_uv,
                        );
                    }
                }
                try_recompute_folder_counts_with_caps(
                    conn,
                    caps,
                    &action.account_id,
                    &[src_folder.as_str(), dest_path.as_str()],
                )
                .map_err(|_| StateError::new("mail_db", "Could not update folder counts."))?;
                let dest_well = folder_by_path(conn, &action.account_id, &dest_path)
                    .map(|(_, w)| w)
                    .unwrap_or_default();
                if (dest_well.eq_ignore_ascii_case("inbox")
                    || dest_path.eq_ignore_ascii_case("INBOX"))
                    && final_uid > 0
                    && caps.inbox_rules_exists
                {
                    let _ = conn.execute(
                        "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2",
                        params![final_uid, action.account_id],
                    );
                }
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', undo_op_id = ?1, prior_row_json = NULL WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                    params![undo_op_id, action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            }

            let fresh_row = load_message_with_caps(conn, caps, &action.message_id)
                .ok()
                .flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "completed",
                "kind": kind,
                "readUndoable": read_undoable,
                "opId": undo_op_id,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
        MailActionSettlementKind::Failed { error } => {
            try_write_prior_with_caps(conn, caps, &mut account_cache, action, None, None)
                .map_err(|_| StateError::new("mail_db", "Could not restore mail state."))?;
            conn.execute(
                "UPDATE mail_actions SET phase = 'closed', receipt = 'failed', error = ?1, prior_row_json = NULL WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                params![error, action.id],
            )
            .map_err(|_| StateError::new("mail_db", "Could not close failed mail action."))?;
            let fresh_row = load_message_with_caps(conn, caps, &action.message_id)
                .ok()
                .flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "failed",
                "kind": kind,
                "error": error,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
        MailActionSettlementKind::Unknown { error } => {
            try_write_prior_with_caps(conn, caps, &mut account_cache, action, None, None)
                .map_err(|_| StateError::new("mail_db", "Could not restore mail state."))?;
            conn.execute(
                "UPDATE mail_actions SET phase = 'closed', receipt = 'unknown', error = ?1, prior_row_json = NULL WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                params![error, action.id],
            )
            .map_err(|_| StateError::new("mail_db", "Could not close uncertain mail action."))?;
            let fresh_row = load_message_with_caps(conn, caps, &action.message_id)
                .ok()
                .flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "unknown",
                "kind": kind,
                "error": error,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
    };
    Ok(settled_outcome)
}

pub fn recover_interrupted_actions(profile_dir: &Path) -> Result<Vec<String>, StateError> {
    recover_interrupted_actions_with_engine(profile_dir, None)
}

pub fn recover_interrupted_actions_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
) -> Result<Vec<String>, StateError> {
    with_optional_engine_write(
        profile_dir,
        engine,
        WritePriority::Background,
        move |conn, caps| {
            if !table_exists(conn, "mail_actions") {
                return Ok(Vec::new());
            }
            execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(|err| {
                StateError::new(
                    "mail_db",
                    format!(
                        "Could not start interrupted mail action recovery transaction. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                )
            })?;
            let query_res: Result<Vec<(ActionRow, Value)>, ()> = (|| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt
                         FROM mail_actions
                         WHERE phase = 'publishing' AND phase <> 'closed'
                         ORDER BY created_at ASC, generation ASC",
                    )
                    .map_err(|_| ())?;
                let iter = stmt
                    .query_map([], |r| {
                        Ok((
                            ActionRow {
                                id: r.get(0)?,
                                batch_id: r.get(1)?,
                                message_id: r.get(2)?,
                                account_id: r.get(3)?,
                                generation: r.get(4)?,
                                intent: serde_json::from_str(&r.get::<_, String>(5)?)
                                    .unwrap_or(Value::Null),
                                prior: serde_json::from_str(&r.get::<_, String>(6)?)
                                    .unwrap_or(Value::Null),
                                prior_row: r
                                    .get::<_, Option<String>>(7)?
                                    .and_then(|s| serde_json::from_str(&s).ok()),
                                phase: r.get(9)?,
                                receipt: r.get(10)?,
                                reconciled_at: None,
                            },
                            serde_json::from_str::<Value>(&r.get::<_, String>(8)?)
                                .unwrap_or(Value::Null),
                        ))
                    })
                    .map_err(|_| ())?;
                Ok(iter.filter_map(Result::ok).collect())
            })();
            let rows = match query_res {
                Ok(rows) => rows,
                Err(()) => {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(StateError::new(
                        "mail_db",
                        "Could not query interrupted mail actions.",
                    ));
                }
            };

            if rows.is_empty() {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Ok(Vec::new());
            }

            let mut restored_remove_ids = Vec::new();
            for (action, source) in rows {
                let kind = action
                    .intent
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let outcome = if has_newer_pending_in_family(
                    conn,
                    &action.message_id,
                    action.generation,
                    &kind,
                ) {
                    MailActionSettlementKind::Superseded
                } else {
                    if matches!(kind.as_str(), "remove" | "move_provider")
                        && !restored_remove_ids.contains(&action.message_id)
                    {
                        restored_remove_ids.push(action.message_id.clone());
                    }
                    MailActionSettlementKind::Unknown {
                        error: "Action was interrupted before server confirmation.".to_owned(),
                    }
                };
                if let Err(err) = settle_action_on_conn(conn, &caps, &action, &source, outcome) {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(err);
                }
            }
            if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(StateError::new(
                    "mail_db",
                    format!(
                        "Could not commit interrupted mail action recovery. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                ));
            }
            Ok(restored_remove_ids)
        },
    )
}

pub fn settle_claimed_action(
    profile_dir: &Path,
    action_id: &str,
    outcome: MailActionSettlementKind,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Option<Value>, StateError> {
    settle_claimed_action_with_engine(profile_dir, None, action_id, outcome, emit)
}

pub fn settle_claimed_action_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    action_id: &str,
    outcome: MailActionSettlementKind,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Option<Value>, StateError> {
    let action_id_owned = action_id.to_owned();
    let settled = with_optional_engine_write(
        profile_dir,
        engine,
        WritePriority::Background,
        move |conn, caps| {
            let action_id = action_id_owned.as_str();
            if !table_exists(conn, "mail_actions") {
                return Ok(None);
            }
            execute_batch_with_busy_retry(conn, "BEGIN IMMEDIATE").map_err(|err| {
                StateError::new(
                    "mail_db",
                    format!(
                        "Could not start mail action settlement transaction. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                )
            })?;
            let row = match conn
                .query_row(
                    "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt
                     FROM mail_actions WHERE id = ?1",
                    [action_id],
                    |r| {
                        Ok((
                            ActionRow {
                                id: r.get(0)?,
                                batch_id: r.get(1)?,
                                message_id: r.get(2)?,
                                account_id: r.get(3)?,
                                generation: r.get(4)?,
                                intent: serde_json::from_str(&r.get::<_, String>(5)?)
                                    .unwrap_or(Value::Null),
                                prior: serde_json::from_str(&r.get::<_, String>(6)?)
                                    .unwrap_or(Value::Null),
                                prior_row: r
                                    .get::<_, Option<String>>(7)?
                                    .and_then(|s| serde_json::from_str(&s).ok()),
                                phase: r.get(9)?,
                                receipt: r.get(10)?,
                                reconciled_at: None,
                            },
                            serde_json::from_str::<Value>(&r.get::<_, String>(8)?)
                                .unwrap_or(Value::Null),
                        ))
                    },
                )
                .optional()
            {
                Ok(row) => row,
                Err(_) => {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(StateError::new(
                        "mail_db",
                        "Could not read pending mail action.",
                    ));
                }
            };

            let Some((action, source)) = row else {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Ok(None);
            };
            if !matches!(action.phase.as_str(), "accepted" | "publishing") {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(StateError::new("conflict", "Mail action already settled."));
            }

            let settled_outcome =
                match settle_action_on_conn(conn, &caps, &action, &source, outcome) {
                    Ok(val) => val,
                    Err(err) => {
                        if !conn.is_autocommit() {
                            let _ = conn.execute_batch("ROLLBACK");
                        }
                        return Err(err);
                    }
                };
            if let Err(err) = execute_batch_with_busy_retry(conn, "COMMIT") {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(StateError::new(
                    "mail_db",
                    format!(
                        "Could not commit mail action settlement. ({})",
                        sanitized_sqlite_error_tag(&err)
                    ),
                ));
            }

            let account_id = action.account_id;
            let reason = action
                .intent
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("remove")
                .to_owned();
            Ok(Some((settled_outcome, account_id, reason)))
        },
    )?;

    let Some((settled_outcome, account_id, reason)) = settled else {
        return Ok(None);
    };

    let op_ids: Vec<String> = settled_outcome
        .get("opId")
        .and_then(Value::as_str)
        .filter(|_| settled_outcome["status"] == "completed")
        .map(|s| vec![s.to_owned()])
        .unwrap_or_default();
    emit(
        "mail:accountsUpdated",
        json!({ "source": "local", "reason": reason, "accountIds": [account_id] }),
    );
    emit(
        "mail:actionsSettled",
        json!({ "outcomes": [settled_outcome], "opIds": op_ids }),
    );
    Ok(Some(settled_outcome))
}

pub fn read_accepted_imap_move_info(
    profile_dir: &Path,
    action_id: &str,
) -> Result<Option<AcceptedImapMoveInfo>, StateError> {
    read_accepted_imap_move_info_with_engine(profile_dir, None, action_id)
}

pub fn read_accepted_imap_move_info_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    action_id: &str,
) -> Result<Option<AcceptedImapMoveInfo>, StateError> {
    with_optional_engine_read(profile_dir, engine, ReadLane::Pooled, |conn, caps| {
        if !table_exists(conn, "mail_actions") {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT message_id, account_id, intent_json, source_json, phase
                 FROM mail_actions WHERE id = ?1",
                [action_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| StateError::new("mail_db", "Could not inspect pending mail action."))?;
        let Some((message_id, account_id, intent_raw, source_raw, phase)) = row else {
            return Ok(None);
        };
        if phase != "accepted" {
            return Ok(None);
        }
        if account_exists_with_caps(conn, &caps, &account_id)?.as_deref() != Some("imap") {
            return Ok(None);
        }
        let intent: Value = serde_json::from_str(&intent_raw).unwrap_or(Value::Null);
        let source: Value = serde_json::from_str(&source_raw).unwrap_or(Value::Null);
        let kind = intent
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !matches!(kind.as_str(), "remove" | "move_provider" | "undo") {
            return Ok(None);
        }
        if kind == "remove" && intent.get("permanent").and_then(Value::as_bool) == Some(true) {
            return Ok(None);
        }
        let uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
        if uid <= 0 {
            return Ok(None);
        }
        let uid_validity = source
            .get("uidValidity")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let src_folder = source
            .get("folderPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let dest_folder = if kind == "undo" {
            intent
                .get("restore")
                .and_then(|r| r.get("folderPath"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            intent
                .get("destPath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        if src_folder.is_empty() || dest_folder.is_empty() {
            return Ok(None);
        }
        Ok(Some(AcceptedImapMoveInfo {
            action_id: action_id.to_owned(),
            account_id,
            message_id,
            kind,
            src_folder,
            dest_folder,
            uid,
            uid_validity,
        }))
    })
}

pub fn settle_imap_move_action(
    profile_dir: &Path,
    action_id: &str,
    outcome: ImapMoveSettlementKind,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    settle_imap_move_action_with_engine(profile_dir, None, action_id, outcome, emit)
}

pub fn settle_imap_move_action_with_engine(
    profile_dir: &Path,
    engine: Option<&MailDbEngine>,
    action_id: &str,
    outcome: ImapMoveSettlementKind,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let mapped = match outcome {
        ImapMoveSettlementKind::Completed {
            new_uid,
            new_uid_validity,
        } => MailActionSettlementKind::Completed {
            new_uid: Some(new_uid),
            new_uid_validity: Some(new_uid_validity),
            gmail_labels: None,
        },
        ImapMoveSettlementKind::Failed { error } => MailActionSettlementKind::Failed { error },
        ImapMoveSettlementKind::Unknown { error } => MailActionSettlementKind::Unknown { error },
    };
    settle_claimed_action_with_engine(profile_dir, engine, action_id, mapped, emit)?
        .ok_or_else(|| StateError::new("not-found", "Mail action is no longer pending."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn fail_closed_and_rejected_actions_do_not_modify_mail_sqlite() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-state-ro-test-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, kind TEXT);
                 CREATE TABLE folders (account_id TEXT, path TEXT, well_known TEXT);
                 CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    account_id TEXT,
                    folder_path TEXT,
                    thread_id TEXT,
                    uid INTEGER,
                    uid_validity INTEGER,
                    gmail_id TEXT,
                    rfc_message_id TEXT,
                    is_read INTEGER,
                    is_starred INTEGER,
                    is_draft INTEGER
                 );",
            )
            .unwrap();
        }
        let before = fs::read(&db_path).unwrap();

        let empty = json!({});
        let channels = [
            "mail:delete",
            "mail:deleteBatch",
            "mail:archive",
            "mail:archiveBatch",
            "mail:threadArchive",
            "mail:threadTrash",
            "mail:moveToFolder",
            "mail:markRead",
            "mail:markReadBatch",
            "mail:toggleStar",
            "mail:toggleStarBatch",
            "mail:snoozeThread",
            "mail:unsnoozeThread",
            "mail:undoRemoval",
            "mail:unsupported",
        ];
        for ch in channels {
            let _ = handle_action(&dir, ch, &empty, &mut |_, _| {});
        }
        let _ = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "nonexistent-msg-id" }),
            &mut |_, _| {},
        );
        let _ = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "opIds": ["missing-op"] }),
            &mut |_, _| {},
        );

        let after = fs::read(&db_path).unwrap();
        assert_eq!(
            before, after,
            "fail-closed calls must leave mail.sqlite untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w1b_parse_iso8601_millis_handles_non_ascii_without_panic() {
        assert_eq!(parse_iso8601_millis("2026-12-1é"), None);
        assert_eq!(parse_iso8601_millis("2026-12-12T00:00:00.1é0Z"), None);
        assert_eq!(parse_iso8601_millis("2026-12-12T00:00:00.é€Z"), None);
        assert!(parse_iso8601_millis("2026-12-12T00:00:00.1234Z").is_some());
    }

    #[test]
    fn r7_parse_iso8601_millis_rejects_extreme_years_without_overflow_panic() {
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil((i64::MAX / 400) * 400, 1, 1), None);
        for bad in [
            "10000-01-01T00:00:00Z",
            "292278994-08-17T07:12:56Z",
            "999999999999999-01-01T00:00:00Z",
            "9223372036854775807-01-01T00:00:00Z",
            "-2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00+-5:00",
        ] {
            assert_eq!(parse_iso8601_millis(bad), None, "{bad}");
        }
        assert!(parse_iso8601_millis("9999-12-31T23:59:59.999Z").is_some());
        assert!(parse_iso8601_millis("0000-01-01T00:00:00.000Z").is_some());
    }

    fn init_r17_actions_db(dir: &Path) -> Connection {
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT DEFAULT '', well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, thread_id TEXT DEFAULT '', uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0, rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));",
        )
        .unwrap();
        conn
    }

    #[test]
    fn r17_w3a_imap_move_missing_new_uid_clears_stale_source_and_blocks_local_undo() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3a-bug5-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 3),
                   ('im1', 'Trash', 'deleteditems', 0, 0);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity) VALUES
                   ('m1', 'im1', 'INBOX', 101, 10),
                   ('m2', 'im1', 'INBOX', 202, 10),
                   ('m3', 'im1', 'INBOX', 303, 10);",
            )
            .unwrap();
        }

        // Case A: new_uid = Some(0) must NOT store source_uv or a uid=0 opId, and undoRemoval with uid=0 must NOT settle locally.
        let del1 = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "m1" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act1 = del1["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act1, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let s1 = settle_claimed_action(
            &dir,
            &act1,
            MailActionSettlementKind::Completed {
                new_uid: Some(0),
                new_uid_validity: Some(0),
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert!(
            s1["opId"].is_null(),
            "missing COPYUID must not emit broken opId: {s1}"
        );
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (fp, uid, uv): (String, i64, i64) = conn
                .query_row(
                    "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((fp.as_str(), uid, uv), ("Trash", 0, 0));
            conn.execute(
                "INSERT INTO ops (id, payload_json) VALUES (?1, ?2)",
                params![
                    "op-zero-uid",
                    json!({
                        "moves": [{
                            "id": "m1",
                            "accountId": "im1",
                            "folderPath": "INBOX",
                            "uid": 101,
                            "uidValidity": 10,
                            "isDraft": 0,
                            "destination": { "folderPath": "Trash", "uid": 0, "uidValidity": 0 }
                        }]
                    })
                    .to_string(),
                ],
            )
            .unwrap();
        }
        let undo1 = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "opIds": ["op-zero-uid"] }),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(undo1["pending"].as_array().unwrap().is_empty(), "{undo1}");
        assert_eq!(undo1["outcomes"][0]["status"], "failed", "{undo1}");
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let fp: String = conn
                .query_row(
                    "SELECT folder_path FROM messages WHERE id = 'm1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(fp, "Trash", "failed undo must leave m1 in Trash");
        }

        // Case B: new_uid = None on IMAP cross-folder move must NOT retain stale source UID/UV or emit opId.
        let del2 = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "m2" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act2 = del2["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act2, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let s2 = settle_claimed_action(
            &dir,
            &act2,
            MailActionSettlementKind::Completed {
                new_uid: None,
                new_uid_validity: None,
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert!(
            s2["opId"].is_null(),
            "missing new_uid must not emit opId with source UID: {s2}"
        );
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (fp, uid, uv): (String, i64, i64) = conn
                .query_row(
                    "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((fp.as_str(), uid, uv), ("Trash", 0, 0));
        }

        // Case C: valid new_uid > 0 still preserves undoRemoval flow.
        let del3 = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "m3" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act3 = del3["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act3, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let s3 = settle_claimed_action(
            &dir,
            &act3,
            MailActionSettlementKind::Completed {
                new_uid: Some(903),
                new_uid_validity: Some(77),
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        let op3 = s3["opId"].as_str().unwrap().to_owned();
        let undo3 = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "opIds": [op3] }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(undo3["pending"].as_array().unwrap().len(), 1, "{undo3}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3a_gmail_move_rollback_restores_preexisting_labels_snapshot() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3a-bug6-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('g1', 'gmail_api');
                 INSERT INTO folders (account_id, path, well_known, provider_id) VALUES
                   ('g1', 'INBOX', 'inbox', 'INBOX'),
                   ('g1', 'Work', '', 'Label_Work'),
                   ('g1', 'Trash', 'deleteditems', 'TRASH');
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, gmail_id) VALUES
                   ('gm1', 'g1', 'INBOX', 1, 1, 'gm-1'),
                   ('gm2', 'g1', 'INBOX', 2, 1, 'gm-2');
                 INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES
                   ('g1', 'gm-1', '[\"INBOX\",\"Label_Work\"]'),
                   ('g1', 'gm-2', '[\"INBOX\",\"Label_Work\",\"STARRED\"]');",
            )
            .unwrap();
        }

        let mv = handle_action(
            &dir,
            "mail:moveToFolder",
            &json!({ "emailId": "gm1", "targetFolderId": "Work" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act_id = mv["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act_id, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let _ = settle_claimed_action(
            &dir,
            &act_id,
            MailActionSettlementKind::Failed {
                error: "500".into(),
            },
            &mut |_, _| {},
        )
        .unwrap();

        let del = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "gm2" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act_del = del["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act_del, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let _ = settle_claimed_action(
            &dir,
            &act_del,
            MailActionSettlementKind::Unknown {
                error: "timeout".into(),
            },
            &mut |_, _| {},
        )
        .unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let fp1: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'gm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels1_raw: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels1: Vec<String> = serde_json::from_str(&labels1_raw).unwrap();
        assert_eq!(fp1, "INBOX");
        assert_eq!(
            labels1,
            vec!["INBOX".to_string(), "Label_Work".to_string()],
            "rollback must restore preexisting Label_Work: {labels1:?}"
        );

        let fp2: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'gm2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels2_raw: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels2: Vec<String> = serde_json::from_str(&labels2_raw).unwrap();
        assert_eq!(fp2, "INBOX");
        assert_eq!(
            labels2,
            vec![
                "INBOX".to_string(),
                "Label_Work".to_string(),
                "STARRED".to_string()
            ],
            "unknown rollback must restore preexisting labels snapshot: {labels2:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3a_settle_claimed_action_concurrent_preserves_folder_unread_counts() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base_dir = std::env::temp_dir().join(format!("morrow-r17-w3a-bug7-{unique}"));
        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&base_dir).unwrap();

        for trial in 0..200 {
            let dir = base_dir.join(format!("t{trial}"));
            fs::create_dir_all(&dir).unwrap();
            {
                let conn = init_r17_actions_db(&dir);
                conn.execute_batch(
                    "INSERT INTO accounts VALUES ('im1', 'imap');
                     INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                       ('im1', 'INBOX', 'inbox', 2, 2);
                     INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread) VALUES
                       ('m1', 'im1', 'INBOX', 1, 1, 1),
                       ('m2', 'im1', 'INBOX', 2, 1, 1);",
                )
                .unwrap();
            }
            let r1 = handle_action(
                &dir,
                "mail:markRead",
                &json!({ "emailId": "m1", "isRead": true }),
                &mut |_, _| {},
            )
            .unwrap();
            let act1 = r1["pending"][0]["actionId"].as_str().unwrap().to_owned();
            assert!(matches!(
                claim_pending_action(&dir, &act1, &mut |_, _| {}).unwrap(),
                ClaimActionOutcome::Claimed(_)
            ));

            let settle_kind = if trial % 4 == 0 {
                MailActionSettlementKind::Failed {
                    error: "reject".into(),
                }
            } else {
                MailActionSettlementKind::Completed {
                    new_uid: None,
                    new_uid_validity: None,
                    gmail_labels: None,
                }
            };
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let b1 = std::sync::Arc::clone(&barrier);
            let b2 = std::sync::Arc::clone(&barrier);
            let d1 = dir.clone();
            let d2 = dir.clone();
            let a1 = act1.clone();
            std::thread::scope(|s| {
                let h1 = s.spawn(move || {
                    b1.wait();
                    settle_claimed_action(&d1, &a1, settle_kind, &mut |_, _| {})
                });
                let h2 = s.spawn(move || {
                    b2.wait();
                    handle_action(
                        &d2,
                        "mail:markRead",
                        &json!({ "emailId": "m2", "isRead": true }),
                        &mut |_, _| {},
                    )
                });
                h1.join().unwrap().unwrap();
                h2.join().unwrap().unwrap();
            });

            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (actual_total, actual_unread): (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(unread), 0) FROM messages WHERE account_id = 'im1' AND folder_path = 'INBOX'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let (cached_total, cached_unread): (i64, i64) = conn
                .query_row(
                    "SELECT total, unread FROM folders WHERE account_id = 'im1' AND path = 'INBOX'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let _ = fs::remove_dir_all(&dir);
            assert_eq!(
                (cached_total, cached_unread),
                (actual_total, actual_unread),
                "folder counts drifted at trial={trial}"
            );
        }
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn mail_actions_indexes_auto_create_on_legacy_db_and_avoid_table_scans() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-mail-actions-idx-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Seed a legacy DB with mail_actions but without the secondary/partial indexes.
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "CREATE TABLE mail_actions (
                    id TEXT PRIMARY KEY,
                    batch_id TEXT NOT NULL,
                    message_id TEXT NOT NULL,
                    account_id TEXT NOT NULL,
                    generation INTEGER NOT NULL,
                    intent_json TEXT NOT NULL,
                    prior_json TEXT NOT NULL,
                    prior_row_json TEXT,
                    source_json TEXT NOT NULL,
                    phase TEXT NOT NULL,
                    receipt TEXT,
                    error TEXT,
                    undo_op_id TEXT,
                    created_at INTEGER NOT NULL,
                    reconciled_at INTEGER
                );
                INSERT INTO mail_actions VALUES
                    ('a1', 'b1', 'm1', 'im1', 1, '{}', '{}', NULL, '{}', 'closed', 'completed', NULL, NULL, 1, NULL),
                    ('a2', 'b2', 'm1', 'im1', 2, '{}', '{}', NULL, '{}', 'accepted', NULL, NULL, NULL, 2, NULL);",
            )
            .unwrap();
        }

        // Opening via startup/rw maintenance creates both indexes idempotently.
        let conn = open_rw_mail_db(&dir).unwrap();
        let _ = open_rw_mail_db(&dir).unwrap();

        let explain = |sql: &str| -> Vec<String> {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };

        let gen_plan = explain(
            "SELECT message_id, COALESCE(MAX(generation), 0)
             FROM main.mail_actions
             WHERE message_id COLLATE BINARY IN ('m1', 'm2')
             GROUP BY message_id",
        );
        assert!(
            gen_plan
                .iter()
                .any(|line| line.contains("idx_mail_actions_message_generation")),
            "expected idx_mail_actions_message_generation in plan: {gen_plan:?}"
        );
        assert!(
            !gen_plan
                .iter()
                .any(|line| line.contains("SCAN main.mail_actions")
                    || line.contains("SCAN mail_actions")),
            "unexpected full scan in plan: {gen_plan:?}"
        );

        let load_plan = explain(
            "SELECT id, generation FROM main.mail_actions WHERE message_id = 'm1' ORDER BY generation DESC",
        );
        assert!(
            load_plan
                .iter()
                .any(|line| line.contains("idx_mail_actions_message_generation")),
            "expected idx_mail_actions_message_generation in plan: {load_plan:?}"
        );
        assert!(
            !load_plan.iter().any(|line| line.contains("TEMP B-TREE")),
            "unexpected temp B-tree sort in plan: {load_plan:?}"
        );

        let open_phase_plan = explain(
            "SELECT EXISTS (SELECT 1 FROM main.mail_actions WHERE message_id COLLATE BINARY = 'm1' AND phase <> 'closed')",
        );
        assert!(
            open_phase_plan
                .iter()
                .any(|line| line.contains("idx_mail_actions_message_open_phase")),
            "expected idx_mail_actions_message_open_phase in plan: {open_phase_plan:?}"
        );
        assert!(
            !open_phase_plan
                .iter()
                .any(|line| line.contains("SCAN main.mail_actions")
                    || line.contains("SCAN mail_actions")),
            "unexpected full scan in plan: {open_phase_plan:?}"
        );

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thread_trash_respects_source_folder_and_skips_already_trashed_messages() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-thread-trash-folder-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 2),
                   ('im1', 'Trash', 'deleteditems', 0, 3);
                 INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, is_draft) VALUES
                   ('m1', 'im1', 'INBOX', 't1', 101, 10, 0),
                   ('m2', 'im1', 'Trash', 't1', 102, 10, 0),
                   ('m3', 'im1', 'INBOX', 't2', 103, 10, 0),
                   ('m4', 'im1', 'Trash', 't2', 104, 10, 0),
                   ('m5', 'im1', 'Trash', 't3', 105, 10, 0);",
            )
            .unwrap();
        }

        // Case A: explicit folderId = INBOX with moveToTrashOnly = true moves only m1, not failing on m2(Trash).
        let res = handle_action(
            &dir,
            "mail:threadTrash",
            &json!({
                "accountId": "im1",
                "threadId": "t1",
                "folderId": "INBOX",
                "moveToTrashOnly": true
            }),
            &mut |_, _| {},
        )
        .expect("threadTrash with folderId=INBOX should succeed for m1");
        let pending = res["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1, "expected only m1 pending: {res}");
        assert_eq!(pending[0]["id"], "m1");

        // Case B: omitted folderId with mixed INBOX + Trash thread skips m4(Trash) and moves only m3.
        let res2 = handle_action(
            &dir,
            "mail:threadTrash",
            &json!({
                "accountId": "im1",
                "threadId": "t2",
                "moveToTrashOnly": true
            }),
            &mut |_, _| {},
        )
        .expect("threadTrash without folderId should skip already-trashed m4");
        let pending2 = res2["pending"].as_array().unwrap();
        assert_eq!(pending2.len(), 1, "expected only m3 pending: {res2}");
        assert_eq!(pending2[0]["id"], "m3");

        // Case C: thread where every message is already in Trash still returns already-trash.
        let err = handle_action(
            &dir,
            "mail:threadTrash",
            &json!({
                "accountId": "im1",
                "threadId": "t3",
                "moveToTrashOnly": true
            }),
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "already-trash");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thread_archive_preserves_thread_drafts_without_clearing_is_draft() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-thread-archive-draft-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 2),
                   ('im1', 'Drafts', 'drafts', 0, 1),
                   ('im1', 'Archive', 'archive', 0, 0);
                 INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, is_draft) VALUES
                   ('m1', 'im1', 'INBOX', 't1', 201, 10, 0),
                   ('d1', 'im1', 'Drafts', 't1', 202, 10, 1),
                   ('d2', 'im1', 'INBOX', 't1', 203, 10, 1);",
            )
            .unwrap();
        }

        let res = handle_action(
            &dir,
            "mail:threadArchive",
            &json!({
                "accountId": "im1",
                "threadId": "t1"
            }),
            &mut |_, _| {},
        )
        .expect("threadArchive should succeed for non-draft message");
        let pending = res["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1, "only non-draft m1 should be archived: {res}");
        assert_eq!(pending[0]["id"], "m1");

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (d1_folder, d1_draft): (String, i64) = conn
            .query_row(
                "SELECT folder_path, is_draft FROM messages WHERE id = 'd1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((d1_folder.as_str(), d1_draft), ("Drafts", 1));
        let (d2_folder, d2_draft): (String, i64) = conn
            .query_row(
                "SELECT folder_path, is_draft FROM messages WHERE id = 'd2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((d2_folder.as_str(), d2_draft), ("INBOX", 1));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_all_merges_and_cancels_read_action_across_interleaved_star() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-accept-all-interleaved-star-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 1, 1);
                 INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, unread, starred, is_draft) VALUES
                   ('m1', 'im1', 'INBOX', 't1', 301, 10, 1, 0, 0);",
            )
            .unwrap();
        }

        let r1 = handle_action(
            &dir,
            "mail:markRead",
            &json!({ "emailId": "m1", "isRead": true }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(r1["pending"][0]["generation"], 1);

        let r2 = handle_action(
            &dir,
            "mail:toggleStar",
            &json!({ "emailId": "m1", "isStarred": true }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(r2["pending"][0]["generation"], 2);

        let r3 = handle_action(
            &dir,
            "mail:markReadBatch",
            &json!({
                "items": [{ "emailId": "m1", "generation": 1 }],
                "restoreRead": true
            }),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(
            r3["pending"].as_array().unwrap().is_empty(),
            "restoreRead must cancel locally with no extra read pending: {r3}"
        );
        let outcomes = r3["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), 1, "{r3}");
        assert_eq!(outcomes[0]["status"], "completed", "{r3}");
        assert_eq!(outcomes[0]["kind"], "read", "{r3}");

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (unread, starred): (i64, i64) = conn
            .query_row(
                "SELECT unread, starred FROM messages WHERE id = 'm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((unread, starred), (1, 1));

        let open_read: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE message_id = 'm1' AND phase <> 'closed' AND json_extract(intent_json, '$.kind') = 'read'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let open_star: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE message_id = 'm1' AND phase <> 'closed' AND json_extract(intent_json, '$.kind') = 'star'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open_read, 0, "expected zero open read actions");
        assert_eq!(open_star, 1, "interleaved star action must remain pending");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ms1_concurrent_bg_writer_and_shared_reader_50_mark_read_and_delete_zero_tx_errors() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-ms1-concurrent-stress-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 51, 51),
                   ('im1', 'Trash', 'deleteditems', 0, 0);",
            )
            .unwrap();
            for i in 0..50 {
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, unread, starred, is_draft)
                     VALUES (?1, 'im1', 'INBOX', ?2, ?3, 10, 1, 0, 0)",
                    params![format!("m{i}"), format!("t{i}"), (i + 1) as i64],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, unread, starred, is_draft)
                 VALUES ('bg-row', 'im1', 'INBOX', 't-bg', 999, 10, 1, 0, 0)",
                [],
            )
            .unwrap();
        }

        // Prime schema once before launching concurrent readers/writers.
        let _ = open_rw_mail_db(&dir).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let stop_reader = Arc::clone(&stop);
        let db_writer = dir.join("mail.sqlite");
        let db_reader = dir.join("mail.sqlite");

        std::thread::scope(|s| {
            // Background writer simulating mail-engine sync bursts.
            let h_writer = s.spawn(move || {
                let conn = Connection::open(&db_writer).unwrap();
                let _ = conn.busy_timeout(Duration::from_millis(200));
                let mut tick = 0i64;
                while !stop_writer.load(AtomicOrdering::Relaxed) {
                    if conn.execute_batch("BEGIN IMMEDIATE").is_ok() {
                        tick += 1;
                        let _ = conn.execute(
                            "UPDATE messages SET uid = ?1 WHERE id = 'bg-row'",
                            [1000 + tick],
                        );
                        std::thread::sleep(Duration::from_millis(2));
                        let _ = conn.execute_batch("COMMIT");
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });

            // Background SHARED reader holding intermittent cursors.
            let h_reader = s.spawn(move || {
                let conn = Connection::open_with_flags(
                    &db_reader,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .unwrap();
                let _ = conn.busy_timeout(Duration::from_millis(200));
                while !stop_reader.load(AtomicOrdering::Relaxed) {
                    if let Ok(mut stmt) =
                        conn.prepare("SELECT id FROM messages WHERE account_id = 'im1'")
                    {
                        if let Ok(mut rows) = stmt.query([]) {
                            let _ = rows.next();
                            std::thread::sleep(Duration::from_millis(5));
                            while rows.next().ok().flatten().is_some() {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });

            // Main thread: 50 consecutive markRead + 50 consecutive delete.
            for i in 0..50 {
                let id = format!("m{i}");
                let r_read = handle_action(
                    &dir,
                    "mail:markRead",
                    &json!({ "emailId": id, "isRead": true }),
                    &mut |_, _| {},
                );
                assert!(
                    r_read.is_ok(),
                    "markRead failed on {id} under contention: {r_read:?}"
                );
                let r_del = handle_action(
                    &dir,
                    "mail:delete",
                    &json!({ "emailId": id }),
                    &mut |_, _| {},
                );
                assert!(
                    r_del.is_ok(),
                    "delete failed on {id} under contention: {r_del:?}"
                );
            }

            stop.store(true, AtomicOrdering::Relaxed);
            h_writer.join().unwrap();
            h_reader.join().unwrap();
        });

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(
            mode.eq_ignore_ascii_case("delete"),
            "journal_mode must remain DELETE, got {mode}"
        );
        let (inbox_total, inbox_unread): (i64, i64) = conn
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'im1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (trash_total, trash_unread): (i64, i64) = conn
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'im1' AND path = 'Trash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((inbox_total, inbox_unread), (1, 1));
        assert_eq!((trash_total, trash_unread), (50, 0));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ms1_batch_end_recompute_and_accounts_updated_metadata_for_50_read_and_delete() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-ms1-batch-dedup-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('a1', 'imap'), ('a2', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('a1', 'INBOX', 'inbox', 30, 30),
                   ('a1', 'Trash', 'deleteditems', 0, 0),
                   ('a2', 'INBOX', 'inbox', 20, 20),
                   ('a2', 'Trash', 'deleteditems', 0, 0);",
            )
            .unwrap();
            for i in 0..30 {
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread)
                     VALUES (?1, 'a1', 'INBOX', ?2, 1, 1)",
                    params![format!("a1-m{i}"), (i + 1) as i64],
                )
                .unwrap();
            }
            for i in 0..20 {
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread)
                     VALUES (?1, 'a2', 'INBOX', ?2, 1, 1)",
                    params![format!("a2-m{i}"), (i + 1) as i64],
                )
                .unwrap();
            }
        }

        let items: Vec<Value> = (0..30)
            .map(|i| json!({ "emailId": format!("a1-m{i}") }))
            .chain((0..20).map(|i| json!({ "emailId": format!("a2-m{i}") })))
            .collect();

        let mut read_events = Vec::new();
        let res_read = handle_action(
            &dir,
            "mail:markReadBatch",
            &json!({ "items": items, "isRead": true }),
            &mut |ch, payload| read_events.push((ch.to_string(), payload)),
        )
        .unwrap();
        assert_eq!(res_read["pending"].as_array().unwrap().len(), 50);

        let acct_read = read_events
            .iter()
            .find(|(ch, _)| ch == "mail:accountsUpdated")
            .map(|(_, p)| p)
            .expect("mail:accountsUpdated emitted for markReadBatch");
        assert_eq!(acct_read["source"], "local");
        assert_eq!(acct_read["reason"], "read");
        assert_eq!(acct_read["accountIds"], json!(["a1", "a2"]));

        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (a1_t, a1_u): (i64, i64) = conn
                .query_row(
                    "SELECT total, unread FROM folders WHERE account_id = 'a1' AND path = 'INBOX'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let (a2_t, a2_u): (i64, i64) = conn
                .query_row(
                    "SELECT total, unread FROM folders WHERE account_id = 'a2' AND path = 'INBOX'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((a1_t, a1_u), (30, 0));
            assert_eq!((a2_t, a2_u), (20, 0));
        }

        let mut del_events = Vec::new();
        let res_del = handle_action(
            &dir,
            "mail:deleteBatch",
            &json!({ "items": items }),
            &mut |ch, payload| del_events.push((ch.to_string(), payload)),
        )
        .unwrap();
        assert_eq!(res_del["pending"].as_array().unwrap().len(), 50);

        let acct_del = del_events
            .iter()
            .find(|(ch, _)| ch == "mail:accountsUpdated")
            .map(|(_, p)| p)
            .expect("mail:accountsUpdated emitted for deleteBatch");
        assert_eq!(acct_del["source"], "local");
        assert_eq!(acct_del["reason"], "remove");
        assert_eq!(acct_del["accountIds"], json!(["a1", "a2"]));

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        for (acc, path, exp_total) in [
            ("a1", "INBOX", 0),
            ("a1", "Trash", 30),
            ("a2", "INBOX", 0),
            ("a2", "Trash", 20),
        ] {
            let (total, unread): (i64, i64) = conn
                .query_row(
                    "SELECT total, unread FROM folders WHERE account_id = ?1 AND path = ?2",
                    params![acc, path],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                (total, unread),
                (exp_total, 0),
                "unexpected counts for {acc}/{path}"
            );
        }

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ms1_idempotent_read_and_star_short_circuit_skips_write_unless_open_action_exists() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-ms1-idempotent-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 1, 2);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread, starred) VALUES
                   ('m_noop', 'im1', 'INBOX', 10, 1, 0, 1),
                   ('m_open', 'im1', 'INBOX', 11, 1, 1, 0);",
            )
            .unwrap();
        }

        // 1. Already read + no open action -> short-circuits with 0 mail_actions rows & 0 accountsUpdated.
        let mut events = Vec::new();
        let r_noop_read = handle_action(
            &dir,
            "mail:markRead",
            &json!({ "emailId": "m_noop", "isRead": true }),
            &mut |ch, payload| events.push((ch.to_string(), payload)),
        )
        .unwrap();
        assert!(r_noop_read["pending"].as_array().unwrap().is_empty());
        assert_eq!(r_noop_read["outcomes"][0]["status"], "completed");
        assert_eq!(r_noop_read["outcomes"][0]["readUndoable"], json!(false));
        assert!(
            !events.iter().any(|(ch, _)| ch == "mail:accountsUpdated"),
            "pure idempotent markRead must not emit accountsUpdated: {events:?}"
        );

        let mut star_events = Vec::new();
        let r_noop_star = handle_action(
            &dir,
            "mail:toggleStar",
            &json!({ "emailId": "m_noop", "isStarred": true }),
            &mut |ch, payload| star_events.push((ch.to_string(), payload)),
        )
        .unwrap();
        assert!(r_noop_star["pending"].as_array().unwrap().is_empty());
        assert_eq!(r_noop_star["outcomes"][0]["status"], "completed");
        assert_eq!(r_noop_star["isStarred"], json!(true));
        assert!(
            !star_events
                .iter()
                .any(|(ch, _)| ch == "mail:accountsUpdated"),
            "pure idempotent toggleStar must not emit accountsUpdated: {star_events:?}"
        );

        // 2. Message with an open `accepted` read action must NOT short-circuit when re-marked read.
        let r1 = handle_action(
            &dir,
            "mail:markRead",
            &json!({ "emailId": "m_open", "isRead": true }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(r1["pending"][0]["generation"], 1);
        assert_eq!(r1["pending"][0]["readUndoable"], json!(true));

        let r2 = handle_action(
            &dir,
            "mail:markRead",
            &json!({ "emailId": "m_open", "isRead": true }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(
            r2["pending"].as_array().unwrap().len(),
            1,
            "open read action must not be short-circuited: {r2}"
        );
        assert_eq!(r2["pending"][0]["generation"], 2);
        assert_eq!(r2["pending"][0]["readUndoable"], json!(true));

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let noop_actions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE message_id = 'm_noop'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(noop_actions, 0, "idempotent short-circuit must write 0 rows");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ms1_begin_immediate_failure_preserves_mail_db_code_prefix_and_sanitized_sqlite_tag() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-ms1-busy-error-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 1, 1);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread) VALUES
                   ('m1', 'im1', 'INBOX', 1, 1, 1);",
            )
            .unwrap();
        }
        // Prime schema so open_rw_mail_db_locked skips DDL and hits BEGIN IMMEDIATE directly.
        let _ = open_rw_mail_db(&dir).unwrap();

        // Hold an external IMMEDIATE (RESERVED) lock so ro_conn reads succeed,
        // while accept_all's BEGIN IMMEDIATE fails after bounded retry.
        let blocker = Connection::open(dir.join("mail.sqlite")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

        let started = Instant::now();
        let err = handle_action(
            &dir,
            "mail:markRead",
            &json!({ "emailId": "m1", "isRead": true }),
            &mut |_, _| {},
        )
        .unwrap_err();
        let elapsed = started.elapsed();

        let _ = blocker.execute_batch("ROLLBACK");
        drop(blocker);

        assert_eq!(err.code, "mail_db");
        assert!(
            err.message
                .starts_with("Could not start mailbox state transaction."),
            "unexpected error prefix: {}",
            err.message
        );
        assert!(
            err.message.contains("(sqlite_busy)"),
            "expected sanitized sqlite_busy tag in message: {}",
            err.message
        );
        assert!(
            elapsed <= Duration::from_secs(7),
            "retry budget must remain bounded (<=5.5s target), took {elapsed:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ms1_schema_version_invalidation_refreshes_inbox_rules_caps_on_settle_into_inbox() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-ms1-schema-version-inbox-rules-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 0),
                   ('im1', 'Archive', 'archive', 1, 1);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread) VALUES
                   ('m1', 'im1', 'Archive', 10, 1, 1);",
            )
            .unwrap();
        }

        // Step 1: Prime INITIALIZED_DBS via markRead BEFORE inbox_rules exists.
        let r1 = handle_action(
            &dir,
            "mail:markRead",
            &json!({ "emailId": "m1", "isRead": true }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(r1["pending"].as_array().unwrap().len(), 1);

        // Step 2: Lazily create inbox_rules on the same DB (simulating mail-rules).
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE inbox_rules (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    since_uid INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO inbox_rules (id, account_id, since_uid) VALUES ('rule-1', 'im1', 5);",
            )
            .unwrap();
        }

        // Step 3: Move message into INBOX and settle the claimed action with new_uid = 42.
        let move_res = handle_action(
            &dir,
            "mail:moveToFolder",
            &json!({ "emailId": "m1", "targetFolderId": "INBOX" }),
            &mut |_, _| {},
        )
        .unwrap();
        let action_id = move_res["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &action_id, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let settled = settle_claimed_action(
            &dir,
            &action_id,
            MailActionSettlementKind::Completed {
                new_uid: Some(42),
                new_uid_validity: Some(1),
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(settled["status"], "completed");

        // Step 4: Verify inbox_rules.since_uid was updated to 42 after schema_version invalidation.
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let since_uid: i64 = conn
            .query_row(
                "SELECT since_uid FROM inbox_rules WHERE id = 'rule-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            since_uid, 42,
            "inbox_rules.since_uid must be updated after schema_version changes"
        );

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ms1_busy_timeout_restored_to_5000ms_and_unsnooze_surfaces_busy_error() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-ms1-busy-timeout-unsnooze-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch("INSERT INTO accounts VALUES ('im1', 'imap');")
                .unwrap();
        }
        let conn = open_rw_mail_db(&dir).unwrap();
        let initial_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(initial_timeout, RW_DEFAULT_BUSY_TIMEOUT_MS as i64);

        // Verify execute_batch_with_busy_retry restores 5000ms on Ok.
        execute_batch_with_busy_retry(&conn, "BEGIN IMMEDIATE; COMMIT;").unwrap();
        let after_ok_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(after_ok_timeout, RW_DEFAULT_BUSY_TIMEOUT_MS as i64);

        // Hold an external IMMEDIATE lock so execute_batch_with_busy_retry fails with SQLITE_BUSY,
        // and verify timeout is still restored to 5000ms on Err.
        let blocker = Connection::open(dir.join("mail.sqlite")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

        let retry_err = execute_batch_with_busy_retry(&conn, "BEGIN IMMEDIATE").unwrap_err();
        assert!(is_sqlite_busy_or_locked(&retry_err));
        let after_err_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(after_err_timeout, RW_DEFAULT_BUSY_TIMEOUT_MS as i64);
        drop(conn);

        // Verify handle_unsnooze no longer swallows SQLITE_BUSY and returns Err(mail_db).
        let unsnooze_err = handle_action(
            &dir,
            "mail:unsnoozeThread",
            &json!({ "accountId": "im1", "threadId": "t1" }),
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(unsnooze_err.code, "mail_db");
        assert!(
            unsnooze_err.message.contains("(sqlite_busy)"),
            "expected sqlite_busy tag in unsnooze error: {}",
            unsnooze_err.message
        );

        let _ = blocker.execute_batch("ROLLBACK");
        drop(blocker);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w9_rust_2_accept_all_undo_missing_message_fails_without_panic() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-w9-rust-2-undo-missing-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch("INSERT INTO accounts VALUES ('im1', 'imap');")
                .unwrap();
        }

        let (ro_conn, ro_caps) = open_ro_mail_db_with_caps(&dir).unwrap();
        let commands = vec![Command {
            message_id: "deleted-before-accept".to_string(),
            op_id: Some("op-missing".to_string()),
            error: None,
            intent: json!({
                "kind": "undo",
                "opId": "op-missing",
                "restore": {
                    "folderPath": "INBOX",
                    "uid": 101,
                    "uidValidity": 10,
                    "isDraft": 0,
                },
                "providerUndo": Value::Null,
            }),
            source: Some(json!({
                "folderPath": "Trash",
                "uid": 501,
                "uidValidity": 20,
            })),
            stop_batch: false,
        }];

        let res = accept_all(&dir, ro_conn, ro_caps, commands, &mut |_, _| {}).unwrap();
        assert!(res["pending"].as_array().unwrap().is_empty(), "{res}");
        let outcomes = res["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), 1, "{res}");
        assert_eq!(outcomes[0]["id"], "deleted-before-accept");
        assert_eq!(outcomes[0]["status"], "failed");
        assert_eq!(outcomes[0]["kind"], "undo");
        assert_eq!(
            outcomes[0]["error"],
            "Message or account is no longer available."
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w9_rust_2_accept_all_undo_batch_second_message_deleted_before_rw() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-w9-rust-2-undo-batch-race-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "CREATE TABLE ops (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);
                 INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 0),
                   ('im1', 'Trash', 'deleteditems', 0, 2);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity) VALUES
                   ('m1', 'im1', 'Trash', 501, 20),
                   ('m2', 'im1', 'Trash', 502, 20);",
            )
            .unwrap();
            let op_payload = json!({
                "moves": [
                    {
                        "id": "m1",
                        "accountId": "im1",
                        "folderPath": "INBOX",
                        "uid": 101,
                        "uidValidity": 10,
                        "isDraft": 0,
                        "destination": { "folderPath": "Trash", "uid": 501, "uidValidity": 20 }
                    },
                    {
                        "id": "m2",
                        "accountId": "im1",
                        "folderPath": "INBOX",
                        "uid": 102,
                        "uidValidity": 10,
                        "isDraft": 0,
                        "destination": { "folderPath": "Trash", "uid": 502, "uidValidity": 20 }
                    }
                ]
            })
            .to_string();
            conn.execute(
                "INSERT INTO ops (id, payload_json) VALUES ('op-batch', ?1)",
                [op_payload],
            )
            .unwrap();
        }

        // Build undo commands on ro_conn while both rows exist, then simulate sync deleting m2
        // before accept_all upgrades to rw_conn and processes the second item in the batch.
        let (ro_conn, ro_caps) = open_ro_mail_db_with_caps(&dir).unwrap();
        let commands = undo_commands(&ro_conn, &ro_caps, &["op-batch".to_string()]);
        assert_eq!(commands.len(), 2);
        assert!(commands.iter().all(|c| c.error.is_none()));

        {
            let sync_conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            sync_conn
                .execute("DELETE FROM messages WHERE id = 'm2'", [])
                .unwrap();
        }

        let res = accept_all(&dir, ro_conn, ro_caps, commands, &mut |_, _| {}).unwrap();
        let pending = res["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1, "{res}");
        assert_eq!(pending[0]["id"], "m1");
        let outcomes = res["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), 1, "{res}");
        assert_eq!(outcomes[0]["id"], "m2");
        assert_eq!(outcomes[0]["status"], "failed");
        assert_eq!(outcomes[0]["kind"], "undo");
        assert_eq!(
            outcomes[0]["error"],
            "Message or account is no longer available."
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p1_w4_d_background_action_lifecycle_routes_through_mail_db_engine() {
        use morrow_storage_core::{JournalPolicy, MailDbConfig};

        let dir = std::env::temp_dir().join(format!(
            "morrow-p1-w4-d-actions-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 2, 2),
                   ('im1', 'Trash', 'deleteditems', 0, 0);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread) VALUES
                   ('m1', 'im1', 'INBOX', 101, 10, 1),
                   ('m2', 'im1', 'INBOX', 102, 10, 1);",
            )
            .unwrap();
        }

        let engine = Arc::new(
            MailDbEngine::open(
                MailDbConfig::new(&dir, "mail.sqlite").with_policy(JournalPolicy::LiveWal),
            )
            .expect("open MailDbEngine"),
        );

        // 1. Accept a delete (move to Trash) via MailDbEngine (foreground write).
        let del1 = handle_action_with_engine(
            &dir,
            Some(Arc::clone(&engine)),
            None,
            "mail:delete",
            &json!({ "accountId": "im1", "emailId": "m1", "permanent": false }),
            &mut |_, _| {},
        )
        .expect("accept delete m1");
        let act1 = del1["pending"][0]["actionId"]
            .as_str()
            .expect("actionId m1")
            .to_owned();

        // 2. Pooled reads: list_pending_action_ids_for_account + read_accepted_imap_move_info.
        let pending_ids =
            list_pending_action_ids_for_account_with_engine(&dir, Some(&engine), "im1")
                .expect("list pending");
        assert_eq!(pending_ids, vec![act1.clone()]);
        let move_info = read_accepted_imap_move_info_with_engine(&dir, Some(&engine), &act1)
            .expect("read imap move info")
            .expect("expected Some(AcceptedImapMoveInfo)");
        assert_eq!(move_info.src_folder, "INBOX");
        assert_eq!(move_info.dest_folder, "Trash");

        // 3. Background writes: claim -> release -> re-claim -> recover_interrupted_actions.
        let claimed = claim_pending_action_with_engine(&dir, Some(&engine), &act1, &mut |_, _| {})
            .expect("claim m1");
        assert!(matches!(claimed, ClaimActionOutcome::Claimed(_)));
        release_claimed_action_with_engine(&dir, Some(&engine), &act1).expect("release m1");
        let reclaimed =
            claim_pending_action_with_engine(&dir, Some(&engine), &act1, &mut |_, _| {})
                .expect("reclaim m1");
        assert!(matches!(reclaimed, ClaimActionOutcome::Claimed(_)));
        let restored = recover_interrupted_actions_with_engine(&dir, Some(&engine))
            .expect("recover interrupted");
        assert_eq!(restored, vec!["m1".to_owned()]);

        // 4. Accept second action, claim, inspect_post_publish_state, settle_claimed_action.
        let del2 = handle_action_with_engine(
            &dir,
            Some(Arc::clone(&engine)),
            None,
            "mail:markRead",
            &json!({ "accountId": "im1", "emailId": "m2", "isRead": true }),
            &mut |_, _| {},
        )
        .expect("accept markRead m2");
        let act2 = del2["pending"][0]["actionId"]
            .as_str()
            .expect("actionId m2")
            .to_owned();
        let claimed2 =
            claim_pending_action_with_engine(&dir, Some(&engine), &act2, &mut |_, _| {})
                .expect("claim m2");
        assert!(matches!(claimed2, ClaimActionOutcome::Claimed(_)));
        let (exists, newer) =
            inspect_post_publish_state_with_engine(&dir, Some(&engine), &act2, "m2", 1, "read")
                .expect("inspect post publish");
        assert!(exists);
        assert!(!newer);
        let mut emitted = Vec::new();
        let settled = settle_claimed_action_with_engine(
            &dir,
            Some(&engine),
            &act2,
            MailActionSettlementKind::Completed {
                new_uid: None,
                new_uid_validity: None,
                gmail_labels: None,
            },
            &mut |ch, _| emitted.push(ch.to_owned()),
        )
        .expect("settle m2");
        assert!(settled.is_some());
        assert!(emitted.iter().any(|c| c == "mail:actionsSettled"));

        let pre_stats = engine.stats();
        assert!(
            pre_stats.readers.pooled_idle >= 1,
            "expected pooled reader opened via MailDbEngine, got {:?}",
            pre_stats.readers
        );

        // Shutdown first so writer stats are settled without race, then verify MailDbEngine stats.
        engine.shutdown().expect("shutdown MailDbEngine");
        let stats = engine.stats();
        assert!(
            stats.writer.background_completed >= 5,
            "expected >=5 background writes via MailDbEngine, got {:?}",
            stats.writer
        );
        assert!(
            stats.writer.foreground_completed >= 2,
            "expected >=2 foreground writes via MailDbEngine, got {:?}",
            stats.writer
        );

        // Post-shutdown calls must map StorageError::mail_shutdown/mail_closed to mail_not_ready.
        let err = claim_pending_action_with_engine(&dir, Some(&engine), &act2, &mut |_, _| {})
            .expect_err("post-shutdown claim must fail");
        assert_eq!(err.code, "mail_not_ready");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p3_w1b_local_undo_fast_path_within_4s_grace_restores_prior_row_and_closes_without_remote() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-p3-w1b-local-undo-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                 CREATE TABLE folders (
                     account_id TEXT, path TEXT, well_known TEXT DEFAULT '',
                     provider_id TEXT DEFAULT '', unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                     uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                     gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER,
                     subject TEXT DEFAULT ''
                 );
                 INSERT INTO accounts (id, mail_transport) VALUES ('im1', 'imap');
                 INSERT INTO folders VALUES
                     ('im1', 'INBOX', 'inbox', '', 1, 1),
                     ('im1', 'Archive', 'archive', '', 0, 0);
                 INSERT INTO messages VALUES
                     ('m42', 'im1', 'INBOX', 42, 7, 't42', '<42@x>', '', 1, 1, 0, 'Quarterly Invoice');",
            )
            .unwrap();
        }

        let engine = Arc::new(
            MailDbEngine::open(
                morrow_storage_core::MailDbConfig::new(&dir, "mail.sqlite")
                    .with_policy(morrow_storage_core::JournalPolicy::LiveWal),
            )
            .expect("open MailDbEngine"),
        );

        let before_ms = now_millis();
        let archived = handle_action_with_engine(
            &dir,
            Some(Arc::clone(&engine)),
            None,
            "mail:archive",
            &json!({ "accountId": "im1", "emailId": "m42" }),
            &mut |_, _| {},
        )
        .expect("archive m42");
        let act_id = archived["pending"][0]["actionId"]
            .as_str()
            .expect("actionId")
            .to_owned();
        let not_before = archived["pending"][0]["settleNotBeforeMs"]
            .as_i64()
            .expect("settleNotBeforeMs");
        assert!(
            not_before >= before_ms + LOCAL_UNDO_GRACE_MS - 50,
            "expected ~4s grace window, got not_before={not_before}, before_ms={before_ms}"
        );

        // Within grace window: not due yet unless ignore_grace=true (Sync/shutdown drain).
        let due_now = list_due_pending_action_ids_for_account_with_engine(
            &dir,
            Some(&engine),
            "im1",
            before_ms,
            false,
        )
        .unwrap();
        assert!(due_now.is_empty(), "expected 0 due actions inside 4s grace");
        let due_flush = list_due_pending_action_ids_for_account_with_engine(
            &dir,
            Some(&engine),
            "im1",
            before_ms,
            true,
        )
        .unwrap();
        assert_eq!(due_flush, vec![act_id.clone()]);
        let due_after_grace = list_due_pending_action_ids_for_account_with_engine(
            &dir,
            Some(&engine),
            "im1",
            not_before,
            false,
        )
        .unwrap();
        assert_eq!(due_after_grace, vec![act_id.clone()]);
        assert_eq!(
            next_pending_action_due_ms_with_engine(&dir, Some(&engine), "im1").unwrap(),
            Some(not_before)
        );

        // Verify prior_row_json is stored while phase='accepted'.
        let has_prior_row: bool = engine
            .read(ReadLane::Fast, None, |conn| {
                conn.query_row(
                    "SELECT prior_row_json IS NOT NULL FROM mail_actions WHERE id = ?1",
                    [&act_id],
                    |r| r.get(0),
                )
                .map_err(|e| StorageError::new("mail_db", e.to_string()))
            })
            .unwrap();
        assert!(has_prior_row, "prior_row_json must be captured for accepted move");

        // 0ms local Undo fast-path while still phase='accepted'.
        let mut events = Vec::new();
        let undone = handle_action_with_engine(
            &dir,
            Some(Arc::clone(&engine)),
            None,
            "mail:undoRemoval",
            &json!({ "actionIds": [&act_id] }),
            &mut |ch, pl| events.push((ch.to_owned(), pl)),
        )
        .expect("local undo");
        assert!(
            undone["pending"].as_array().unwrap().is_empty(),
            "local undo fast-path must enqueue 0 remote actions"
        );
        assert_eq!(undone["outcomes"][0]["status"], "completed");
        assert_eq!(undone["outcomes"][0]["localFastPath"], true);
        assert_eq!(undone["outcomes"][0]["remoteCalls"], 0);
        assert_eq!(undone["outcomes"][0]["projection"]["folderId"], "INBOX");

        // Verify messages row restored from prior_row_json, folder counts restored, and action closed.
        let (fp, uid, unread, starred, subj): (String, i64, i64, i64, String) = engine
            .read(ReadLane::Fast, None, |conn| {
                conn.query_row(
                    "SELECT folder_path, uid, unread, starred, subject FROM messages WHERE id = 'm42'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .map_err(|e| StorageError::new("mail_db", e.to_string()))
            })
            .unwrap();
        assert_eq!(
            (fp.as_str(), uid, unread, starred, subj.as_str()),
            ("INBOX", 42, 1, 1, "Quarterly Invoice")
        );

        let (phase, receipt, prior_cleared): (String, Option<String>, bool) = engine
            .read(ReadLane::Fast, None, |conn| {
                conn.query_row(
                    "SELECT phase, receipt, prior_row_json IS NULL FROM mail_actions WHERE id = ?1",
                    [&act_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(|e| StorageError::new("mail_db", e.to_string()))
            })
            .unwrap();
        assert_eq!(phase, "closed");
        assert_eq!(receipt.as_deref(), Some("completed"));
        assert!(prior_cleared);

        let pending_after =
            list_pending_action_ids_for_account_with_engine(&dir, Some(&engine), "im1").unwrap();
        assert!(pending_after.is_empty(), "0 pending actions after local undo");

        let (inbox_counts, arch_counts): ((i64, i64), (i64, i64)) = engine
            .read(ReadLane::Fast, None, |conn| {
                let i = conn
                    .query_row(
                        "SELECT unread, total FROM folders WHERE account_id = 'im1' AND path = 'INBOX'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| StorageError::new("mail_db", e.to_string()))?;
                let a = conn
                    .query_row(
                        "SELECT unread, total FROM folders WHERE account_id = 'im1' AND path = 'Archive'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| StorageError::new("mail_db", e.to_string()))?;
                Ok((i, a))
            })
            .unwrap();
        assert_eq!(inbox_counts, (1, 1));
        assert_eq!(arch_counts, (0, 0));

        engine.shutdown().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p3_w1b_undo_after_grace_window_settled_creates_generation_plus_one_reverse_action() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-p3-w1b-post-grace-undo-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                 CREATE TABLE folders (
                     account_id TEXT, path TEXT, well_known TEXT DEFAULT '',
                     unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                     uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                     gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER
                 );
                 INSERT INTO accounts (id, mail_transport) VALUES ('im1', 'imap');
                 INSERT INTO folders VALUES ('im1', 'INBOX', 'inbox', 1, 1), ('im1', 'Archive', 'archive', 0, 0);
                 INSERT INTO messages VALUES ('m55', 'im1', 'INBOX', 55, 7, 't55', '<55@x>', '', 1, 0, 0);",
            )
            .unwrap();
        }

        let moved = handle_action(
            &dir,
            "mail:archive",
            &json!({ "accountId": "im1", "emailId": "m55" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act1 = moved["pending"][0]["actionId"].as_str().unwrap().to_owned();
        let gen1 = moved["pending"][0]["generation"].as_i64().unwrap();
        assert_eq!(gen1, 1);

        // Simulate grace expiry: claim and settle remotely.
        let claimed = claim_pending_action(&dir, &act1, &mut |_, _| {}).unwrap();
        assert!(matches!(claimed, ClaimActionOutcome::Claimed(_)));
        let settled = settle_claimed_action(
            &dir,
            &act1,
            MailActionSettlementKind::Completed {
                new_uid: Some(901),
                new_uid_validity: Some(7),
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(settled["status"], "completed");

        // Undo via actionIds after remote settlement must fall back to generation + 1 reverse undo.
        let undo_res = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "actionIds": [&act1] }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(undo_res["pending"].as_array().unwrap().len(), 1);
        let gen2 = undo_res["pending"][0]["generation"].as_i64().unwrap();
        let act2 = undo_res["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(gen2, gen1 + 1);
        assert_ne!(act2, act1);

        let claimed_undo = match claim_pending_action(&dir, &act2, &mut |_, _| {}).unwrap() {
            ClaimActionOutcome::Claimed(act) => *act,
            other => panic!("expected Claimed reverse undo, got {other:?}"),
        };
        assert_eq!(claimed_undo.kind, "undo");
        assert_eq!(claimed_undo.src_folder, "Archive");
        assert_eq!(claimed_undo.dest_folder, "INBOX");
        assert_eq!(claimed_undo.uid, 901);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p3_w1b_move_provider_outlook_destination_provider_id_and_gmail_label_swap_with_local_undo() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-p3-w1b-move-provider-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                 CREATE TABLE folders (
                     account_id TEXT, path TEXT, well_known TEXT DEFAULT '',
                     provider_id TEXT DEFAULT '', unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0
                 );
                 CREATE TABLE gmail_messages (
                     account_id TEXT, provider_id TEXT, labels_json TEXT,
                     PRIMARY KEY (account_id, provider_id)
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                     uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                     gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER
                 );
                 INSERT INTO accounts (id, mail_transport) VALUES
                     ('o1', 'graph'),
                     ('g1', 'gmail_api');
                 INSERT INTO folders VALUES
                     ('o1', 'INBOX', 'inbox', 'AAMk_Inbox', 2, 2),
                     ('o1', 'Projects', '', 'AAMk_Projects', 0, 0),
                     ('g1', 'INBOX', 'inbox', 'INBOX', 1, 1),
                     ('g1', 'Work', '', 'Label_Work', 0, 0);
                 INSERT INTO messages VALUES
                     ('om1', 'o1', 'INBOX', 0, 0, 'to1', '<om1@x>', 'graph_msg_1', 1, 0, 0),
                     ('om2', 'o1', 'INBOX', 0, 0, 'to2', '<om2@x>', 'graph_msg_2', 1, 0, 0),
                     ('gm1', 'g1', 'INBOX', 88, 1, 'tg1', '<gm1@x>', 'g_msg_88', 1, 0, 0);
                 INSERT INTO gmail_messages VALUES
                     ('g1', 'g_msg_88', '[\"INBOX\",\"UNREAD\"]');",
            )
            .unwrap();
        }

        // 1. Outlook Graph cross-folder move by destinationProviderId -> 0ms local projection + move_provider intent.
        let om1_move = handle_action(
            &dir,
            "mail:moveToFolder",
            &json!({
                "accountId": "o1",
                "emailId": "om1",
                "destinationProviderId": "AAMk_Projects"
            }),
            &mut |_, _| {},
        )
        .expect("outlook move om1");
        let om1_act = om1_move["pending"][0]["actionId"]
            .as_str()
            .expect("outlook actionId")
            .to_owned();
        assert_eq!(om1_move["pending"][0]["projection"]["folderId"], "Projects");

        let claimed_om1 = match claim_pending_action(&dir, &om1_act, &mut |_, _| {}).unwrap() {
            ClaimActionOutcome::Claimed(act) => *act,
            other => panic!("expected Claimed Outlook move_provider, got {other:?}"),
        };
        assert_eq!(claimed_om1.kind, "move_provider");
        assert_eq!(claimed_om1.dest_folder, "Projects");
        assert_eq!(claimed_om1.destination_provider_id, "AAMk_Projects");
        assert!(claimed_om1.settle_not_before_ms.is_some());

        // 2. Outlook Graph 0ms local Undo within grace window restores INBOX with 0 remote calls.
        let om2_move = handle_action(
            &dir,
            "mail:moveToFolder",
            &json!({
                "accountId": "o1",
                "emailId": "om2",
                "destinationId": "AAMk_Projects"
            }),
            &mut |_, _| {},
        )
        .expect("outlook move om2");
        let om2_act = om2_move["pending"][0]["actionId"]
            .as_str()
            .expect("om2 actionId")
            .to_owned();
        let om2_undo = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "actionIds": [&om2_act] }),
            &mut |_, _| {},
        )
        .expect("outlook local undo om2");
        assert_eq!(om2_undo["outcomes"][0]["localFastPath"], true);
        assert_eq!(om2_undo["outcomes"][0]["remoteCalls"], 0);
        assert_eq!(om2_undo["outcomes"][0]["projection"]["folderId"], "INBOX");

        // 3. Gmail move_provider swaps labels_json locally and 0ms Undo restores INBOX + labels_json.
        let gm_move = handle_action(
            &dir,
            "mail:moveToFolder",
            &json!({
                "accountId": "g1",
                "emailId": "gm1",
                "targetFolderId": "Work",
                "destinationProviderId": "Label_Work"
            }),
            &mut |_, _| {},
        )
        .expect("gmail move_provider gm1");
        let gm_act = gm_move["pending"][0]["actionId"]
            .as_str()
            .expect("gm actionId")
            .to_owned();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (fp, labels_raw): (String, String) = conn
                .query_row(
                    "SELECT m.folder_path, gm.labels_json FROM messages m
                     JOIN gmail_messages gm ON gm.account_id = m.account_id AND gm.provider_id = m.gmail_id
                     WHERE m.id = 'gm1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(fp, "Work");
            let labels: Vec<String> = serde_json::from_str(&labels_raw).unwrap();
            assert!(!labels.contains(&"INBOX".to_owned()));
            assert!(labels.contains(&"Label_Work".to_owned()));
            assert!(labels.contains(&"UNREAD".to_owned()));
        }

        let gm_undo = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "actionIds": [&gm_act] }),
            &mut |_, _| {},
        )
        .expect("gmail local undo gm1");
        assert_eq!(gm_undo["outcomes"][0]["localFastPath"], true);
        assert_eq!(gm_undo["outcomes"][0]["remoteCalls"], 0);
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (fp, labels_raw, phase): (String, String, String) = conn
                .query_row(
                    "SELECT m.folder_path, gm.labels_json, a.phase
                     FROM messages m
                     JOIN gmail_messages gm ON gm.account_id = m.account_id AND gm.provider_id = m.gmail_id
                     JOIN mail_actions a ON a.id = ?1
                     WHERE m.id = 'gm1'",
                    [&gm_act],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(fp, "INBOX");
            assert_eq!(phase, "closed");
            let labels: Vec<String> = serde_json::from_str(&labels_raw).unwrap();
            assert!(labels.contains(&"INBOX".to_owned()));
            assert!(!labels.contains(&"Label_Work".to_owned()));
            assert!(labels.contains(&"UNREAD".to_owned()));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p3_w1b_local_undo_preserves_concurrent_read_and_star_flags() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-p3-w1b-undo-flags-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                 CREATE TABLE folders (
                     account_id TEXT, path TEXT, well_known TEXT DEFAULT '',
                     provider_id TEXT DEFAULT '', unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                     uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                     gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER,
                     subject TEXT DEFAULT ''
                 );
                 INSERT INTO accounts (id, mail_transport) VALUES ('im1', 'imap');
                 INSERT INTO folders VALUES
                     ('im1', 'INBOX', 'inbox', '', 1, 1),
                     ('im1', 'Archive', 'archive', '', 0, 0);
                 INSERT INTO messages VALUES
                     ('m99', 'im1', 'INBOX', 99, 7, 't99', '<99@x>', '', 1, 0, 0, 'Original Subject');",
            )
            .unwrap();
        }

        let archived = handle_action(
            &dir,
            "mail:archive",
            &json!({ "accountId": "im1", "emailId": "m99" }),
            &mut |_, _| {},
        )
        .expect("archive m99");
        let act_archive = archived["pending"][0]["actionId"]
            .as_str()
            .expect("archive actionId")
            .to_owned();

        // Simulate concurrent read/star/body update arriving during the 4s grace window.
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute(
                "UPDATE messages SET unread = 0, starred = 1, subject = 'Updated Subject' WHERE id = 'm99'",
                [],
            )
            .unwrap();
        }

        // 0ms local Undo must restore folder/uid without clobbering concurrent unread/starred/body updates.
        let undone = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "actionIds": [&act_archive] }),
            &mut |_, _| {},
        )
        .expect("local undo m99");
        assert_eq!(undone["outcomes"][0]["status"], "completed");
        assert_eq!(undone["outcomes"][0]["localFastPath"], true);
        assert_eq!(undone["outcomes"][0]["remoteCalls"], 0);

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (fp, uid, unread, starred, subj): (String, i64, i64, i64, String) = conn
            .query_row(
                "SELECT folder_path, uid, unread, starred, subject FROM messages WHERE id = 'm99'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (fp.as_str(), uid, unread, starred, subj.as_str()),
            ("INBOX", 99, 0, 1, "Updated Subject")
        );

        let (phase, receipt, prior_cleared): (String, Option<String>, bool) = conn
            .query_row(
                "SELECT phase, receipt, prior_row_json IS NULL FROM mail_actions WHERE id = ?1",
                [&act_archive],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(phase, "closed");
        assert_eq!(receipt.as_deref(), Some("completed"));
        assert!(prior_cleared);

        let (inbox_unread, inbox_total): (i64, i64) = conn
            .query_row(
                "SELECT unread, total FROM folders WHERE account_id = 'im1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((inbox_unread, inbox_total), (0, 1));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p3_w1b_local_undo_rejects_accepted_undo_action_id() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-p3-w1b-reject-undo-kind-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                 CREATE TABLE folders (
                     account_id TEXT, path TEXT, well_known TEXT DEFAULT '',
                     unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                     uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                     gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER
                 );
                 INSERT INTO accounts (id, mail_transport) VALUES ('im1', 'imap');
                 INSERT INTO folders VALUES ('im1', 'INBOX', 'inbox', 1, 1), ('im1', 'Archive', 'archive', 0, 0);
                 INSERT INTO messages VALUES ('m66', 'im1', 'INBOX', 66, 7, 't66', '<66@x>', '', 1, 0, 0);",
            )
            .unwrap();
        }

        let moved = handle_action(
            &dir,
            "mail:archive",
            &json!({ "accountId": "im1", "emailId": "m66" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act1 = moved["pending"][0]["actionId"].as_str().unwrap().to_owned();
        let claimed = claim_pending_action(&dir, &act1, &mut |_, _| {}).unwrap();
        assert!(matches!(claimed, ClaimActionOutcome::Claimed(_)));
        settle_claimed_action(
            &dir,
            &act1,
            MailActionSettlementKind::Completed {
                new_uid: Some(966),
                new_uid_validity: Some(7),
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap();

        // Post-settlement undo enqueues a pending kind == "undo" action in phase == "accepted".
        let undo_res = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "actionIds": [&act1] }),
            &mut |_, _| {},
        )
        .unwrap();
        let act_undo = undo_res["pending"][0]["actionId"]
            .as_str()
            .expect("reverse undo actionId")
            .to_owned();

        // Passing a kind == "undo" actionId must NOT take local fast-path or fake completed.
        let nested_undo = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "actionIds": [&act_undo] }),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(nested_undo["pending"].as_array().unwrap().is_empty());
        assert_eq!(nested_undo["outcomes"][0]["status"], "failed");
        assert!(nested_undo["outcomes"][0].get("localFastPath").is_none());

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (phase, receipt): (String, Option<String>) = conn
            .query_row(
                "SELECT phase, receipt FROM mail_actions WHERE id = ?1",
                [&act_undo],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(phase, "accepted");
        assert_eq!(receipt, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p3_w1b_outlook_legacy_target_folder_id_move_stays_backward_compatible() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-p3-w1b-outlook-legacy-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                 CREATE TABLE folders (
                     account_id TEXT, path TEXT, well_known TEXT DEFAULT '',
                     provider_id TEXT DEFAULT '', unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                     uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                     gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER
                 );
                 INSERT INTO accounts (id, mail_transport) VALUES ('o1', 'graph');
                 INSERT INTO folders VALUES
                     ('o1', 'INBOX', 'inbox', 'AAMk_Inbox', 1, 1),
                     ('o1', 'Projects', '', 'AAMk_Projects', 0, 0);
                 INSERT INTO messages VALUES
                     ('om_legacy', 'o1', 'INBOX', 0, 0, 'to_leg', '<om_leg@x>', 'graph_msg_legacy', 1, 0, 0);",
            )
            .unwrap();
        }

        // Legacy Outlook moveToFolder with only targetFolderId (no destinationProviderId / moveProvider)
        // must keep kind == "remove" instead of prematurely emitting "move_provider".
        let legacy_move = handle_action(
            &dir,
            "mail:moveToFolder",
            &json!({
                "accountId": "o1",
                "emailId": "om_legacy",
                "targetFolderId": "Projects"
            }),
            &mut |_, _| {},
        )
        .expect("legacy outlook move");
        assert!(
            legacy_move["pending"].as_array().unwrap().is_empty(),
            "legacy targetFolderId-only Outlook move must not enqueue move_provider pending action"
        );
        assert_eq!(legacy_move["outcomes"][0]["status"], "completed");

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (intent_raw, fp): (String, String) = conn
            .query_row(
                "SELECT a.intent_json, m.folder_path
                 FROM mail_actions a
                 JOIN messages m ON m.id = a.message_id
                 WHERE a.message_id = 'om_legacy'
                 ORDER BY a.generation DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let intent: Value = serde_json::from_str(&intent_raw).unwrap();
        assert_eq!(intent["kind"], "remove");
        assert_eq!(fp, "Projects");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave_a_mail_actions_clears_prior_row_json_on_superseded_and_uses_open_phase_index() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-wave-a-prior-row-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT DEFAULT 'imap');
                 CREATE TABLE folders (
                     account_id TEXT, path TEXT, well_known TEXT DEFAULT '',
                     provider_id TEXT DEFAULT '', unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER,
                     uid_validity INTEGER, thread_id TEXT, rfc_message_id TEXT DEFAULT '',
                     gmail_id TEXT DEFAULT '', unread INTEGER, starred INTEGER, is_draft INTEGER,
                     text_body TEXT DEFAULT ''
                 );
                 INSERT INTO accounts (id, mail_transport) VALUES ('a1', 'imap');
                 INSERT INTO folders VALUES
                     ('a1', 'INBOX', 'inbox', '', 1, 1),
                     ('a1', 'Archive', 'archive', '', 0, 0),
                     ('a1', 'Trash', 'trash', '', 0, 0);
                 INSERT INTO messages VALUES
                     ('m1', 'a1', 'INBOX', 42, 7, 't1', '<m1@x>', '', 1, 0, 0, 'large-body-payload');",
            )
            .unwrap();
        }

        // Enqueue an accepted remove action (captures prior_row_json).
        let arch = handle_action(
            &dir,
            "mail:archive",
            &json!({ "accountId": "a1", "emailId": "m1" }),
            &mut |_, _| {},
        )
        .expect("archive");
        let first_action_id = arch["pending"][0]["actionId"]
            .as_str()
            .expect("first action id")
            .to_owned();

        // Verify prior_row_json is populated while accepted, then supersede it.
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let has_snap: bool = conn
                .query_row(
                    "SELECT prior_row_json IS NOT NULL FROM mail_actions WHERE id = ?1",
                    [&first_action_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(has_snap, "accepted archive action must capture prior_row_json");
        }

        let settled = settle_claimed_action(
            &dir,
            &first_action_id,
            MailActionSettlementKind::Superseded,
            &mut |_, _| {},
        )
        .expect("supersede settle")
        .expect("settled outcome");
        assert_eq!(settled["status"], "superseded");

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (phase, receipt, snap_cleared): (String, String, bool) = conn
            .query_row(
                "SELECT phase, receipt, prior_row_json IS NULL FROM mail_actions WHERE id = ?1",
                [&first_action_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(phase, "closed");
        assert_eq!(receipt, "superseded");
        assert!(
            snap_cleared,
            "superseded closed mail_actions row must clear prior_row_json to NULL"
        );

        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT id FROM mail_actions WHERE account_id = 'a1' AND phase = 'accepted' AND phase <> 'closed' ORDER BY created_at ASC, generation ASC",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|l| l.contains("idx_mail_actions_open_phase_account")),
            "expected idx_mail_actions_open_phase_account in plan: {plan:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
