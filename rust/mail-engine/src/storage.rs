#![forbid(unsafe_code)]

use crate::credential_commit::{AccountIdentity, LoginType};
use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode, DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_fs_guard::{read_regular_file_bounded, stat_regular_nofollow};
use morrow_ipc_dispatcher::recipients::validate_bare_email;
use morrow_ipc_dispatcher::runtime_seam::HttpProfile;
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_client::redacted_diag::RedactedError;
use morrow_storage_core::{MailDbEngine, ReadLane, StorageError, WritePriority};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAIL_DB_PREPARED_STATEMENT_CACHE_CAPACITY: usize = 64;
pub(crate) const SYNC_WRITE_MICRO_BATCH_MAX_ITEMS: usize = 64;
pub(crate) const SYNC_WRITE_MICRO_BATCH_BUDGET: Duration = Duration::from_millis(35);

#[inline]
pub(crate) fn should_flush_sync_micro_batch(
    items_in_batch: usize,
    batch_started: Instant,
    max_items: usize,
    max_duration: Duration,
) -> bool {
    let cap = max_items.max(1);
    items_in_batch >= cap || (items_in_batch > 0 && batch_started.elapsed() >= max_duration)
}

#[inline]
pub(crate) fn yield_after_sync_micro_batch() {
    std::thread::yield_now();
}

const INTENT_JOURNAL_MAGIC: &[u8; 8] = b"MORROWJ1";
const JOURNAL_FILE: &str = "mail-writes.morrowj1";
const MAX_JOURNAL_BYTES: usize = 16 * 1024 * 1024;
const COMPACT_JOURNAL_TARGET_BYTES: usize = 12 * 1024 * 1024;
const MAX_JOURNAL_FRAME_BYTES: usize = 1024 * 1024;
static OUTBOX_JOURNAL_IO_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));
static OUTBOX_JOURNAL_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<BTreeMap<std::path::PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));

#[cfg(unix)]
fn canonical_or_raw_dir(dir: &Path) -> std::path::PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn with_outbox_journal_lock<R>(dir: &Path, f: impl FnOnce() -> R) -> R {
    if let Ok(canon) = fs::canonicalize(dir) {
        let lock = {
            let mut map = OUTBOX_JOURNAL_LOCKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.entry(canon)
                .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f()
    } else {
        let _guard = OUTBOX_JOURNAL_IO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f()
    }
}

pub fn ok(data: Value) -> Value {
    json!({ "value": { "success": true, "data": data } })
}

pub fn fail(code: &str, message: &str) -> Value {
    fail_with(code, message, 0, false)
}

pub fn fail_with(code: &str, message: &str, status: u16, retryable: bool) -> Value {
    json!({
        "value": {
            "success": false,
            "error": {
                "code": code,
                "message": message,
                "status": status,
                "retryable": retryable
            }
        }
    })
}

pub fn fail_redacted(err: &RedactedError, message: &str) -> Value {
    fail_with(err.code.as_str(), message, err.status, err.retryable)
}

pub fn fail_send(message: &str, delivery: &str) -> Value {
    json!({
        "value": {
            "success": false,
            "error": {
                "code": "send",
                "message": message,
                "status": 0,
                "retryable": false,
                "delivery": delivery
            }
        }
    })
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub fn try_random_hex(bytes: usize) -> Result<String, Value> {
    if bytes == 0 {
        return Ok(String::new());
    }
    let mut buf = vec![0u8; bytes];
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut buf)
        .map_err(|_| fail("crypto", "OS random generator is unavailable."))?;
    let mut out = String::with_capacity(bytes.saturating_mul(2));
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

pub fn random_hex(bytes: usize) -> String {
    try_random_hex(bytes).expect("OS CSPRNG unavailable")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn now_iso_utc(ms: i64) -> String {
    let clamped = ms.max(0) as u64;
    let secs = clamped / 1000;
    let millis = clamped % 1000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = (days as i64) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn check_single_link(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return false;
        }
    }
    let _ = meta;
    true
}

fn apply_nofollow_flags(opts: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW | O_NONBLOCK prevents symlink traversal and FIFO open hangs.
        #[cfg(target_os = "macos")]
        opts.custom_flags(0x0100 | 0x0004);
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        opts.custom_flags(0o400000 | 0o4000);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        opts.custom_flags(0o100000 | 0o4000);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT
        opts.custom_flags(0x0020_0000);
    }
    let _ = opts;
}

pub fn check_regular_file_metadata(
    path: &Path,
    allow_missing: bool,
    max_bytes: Option<u64>,
) -> Result<Option<fs::Metadata>, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_file() || !check_single_link(&meta) {
                return Err("Refusing symlink, non-regular, or multi-link file.");
            }
            if max_bytes.is_some_and(|cap| meta.len() > cap) {
                return Err("File exceeds size limit.");
            }
            if stat_regular_nofollow(path).is_err() {
                return Err("Refusing symlink, non-regular, or multi-link file.");
            }
            Ok(Some(meta))
        }
        Err(err) if allow_missing && err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("Failed to inspect file metadata."),
    }
}

pub fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, &'static str> {
    read_regular_file_bounded(path, max_bytes).map_err(|err| {
        if err.code == "file_too_large" {
            "File exceeds size limit."
        } else {
            "Could not read file."
        }
    })
}

fn open_append_regular_file(path: &Path) -> Result<File, &'static str> {
    check_regular_file_metadata(path, true, None)?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    apply_nofollow_flags(&mut opts);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(path)
        .map_err(|_| "Could not open journal file.")?;
    let fmeta = file
        .metadata()
        .map_err(|_| "Could not stat journal file.")?;
    if !fmeta.is_file() || !check_single_link(&fmeta) {
        return Err("Refusing unsafe journal file.");
    }
    if morrow_fs_guard::file_identity_from_open_file(&file, &fmeta).is_err() {
        return Err("Refusing unsafe journal file.");
    }
    Ok(file)
}

fn open_mail_db_with_flags(
    profile_dir: Option<&Path>,
    readonly: bool,
) -> Result<Connection, Value> {
    let dir = profile_dir.ok_or_else(|| {
        fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        )
    })?;
    let dir_meta = fs::symlink_metadata(dir)
        .map_err(|_| fail("mail_not_ready", "Local mail directory is unavailable."))?;
    if is_reparse_or_symlink(&dir_meta) || !dir_meta.is_dir() {
        return Err(fail("mail_db", "Local mail directory path is unsafe."));
    }
    let db_path = dir.join("mail.sqlite");
    if check_regular_file_metadata(&db_path, true, None)
        .map_err(|_| fail("mail_db", "Mailbox database path is unsafe."))?
        .is_none()
    {
        return Err(fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ));
    }
    let mode_flag = if readonly {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let opts = SqliteOpenOptions {
        mode: SqliteSidecarMode::LiveSqlite,
        flags: mode_flag | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        busy_timeout_ms: 5_000,
        cache_size_kib: None,
        delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    };
    let conn = open_sqlite_guarded(dir, "mail.sqlite", &opts)
        .map_err(|_| fail("mail_db", "Mailbox database could not be opened."))?;
    conn.set_prepared_statement_cache_capacity(MAIL_DB_PREPARED_STATEMENT_CACHE_CAPACITY);
    Ok(conn)
}

pub fn open_mail_db(profile_dir: Option<&Path>) -> Result<Connection, Value> {
    open_mail_db_with_flags(profile_dir, false)
}

pub fn open_mail_db_readonly(profile_dir: Option<&Path>) -> Result<Connection, Value> {
    open_mail_db_with_flags(profile_dir, true)
}

/// Extracts the shared [`MailDbEngine`] from a `SpokeHost`, if wired by `desktop-runtime`.
pub fn host_mail_db_engine(host: &dyn SpokeHost) -> Option<Arc<MailDbEngine>> {
    host.storage_handle()
        .and_then(|handle| MailDbEngine::from_storage_handle(&handle))
}

/// Derives the SQLite [`WritePriority`] from the host's [`QoSLane`], falling back to
/// `default_foreground` when the host does not specify a lane.
pub fn host_write_priority(host: &dyn SpokeHost, default_foreground: bool) -> WritePriority {
    match host.qos_lane() {
        Some(lane) if lane.is_foreground() => WritePriority::Foreground,
        Some(_) => WritePriority::Background,
        None if default_foreground => WritePriority::Foreground,
        None => WritePriority::Background,
    }
}

pub fn map_storage_error_value(err: StorageError) -> Value {
    match err.code {
        "mail_cancelled" => fail("cancelled", "Request was cancelled."),
        "mail_not_ready" | "mail_shutdown" | "mail_closed" => fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ),
        _ => fail("mail_db", "Mailbox database is unavailable."),
    }
}

/// Executes a read-only closure against `mail.sqlite`, preferring the host's shared
/// [`MailDbEngine`] read pool and falling back to a guarded direct read-only open.
pub fn with_host_mail_db_read<T, F>(
    host: &dyn SpokeHost,
    lane: ReadLane,
    f: F,
) -> Result<T, Value>
where
    F: FnOnce(&Connection) -> Result<T, Value>,
{
    if let Some(engine) = host_mail_db_engine(host) {
        let cancel = host.request_cancel_token();
        return engine
            .read(lane, cancel.as_ref(), |conn| Ok(f(conn)))
            .map_err(map_storage_error_value)?;
    }
    let conn = open_mail_db_readonly(host.profile_dir())?;
    f(&conn)
}

/// Executes a write closure against `mail.sqlite`, preferring the host's shared
/// [`MailDbEngine`] Single-Writer Actor with explicit [`WritePriority`] and falling back
/// to a guarded direct read-write open.
pub fn with_host_mail_db_write<T, F>(
    host: &dyn SpokeHost,
    priority: WritePriority,
    f: F,
) -> Result<T, Value>
where
    T: Send + 'static,
    F: FnOnce(&mut Connection) -> Result<T, Value> + Send + 'static,
{
    if let Some(engine) = host_mail_db_engine(host) {
        return engine
            .write_raw(priority, move |conn| Ok(f(conn)))
            .map_err(map_storage_error_value)?;
    }
    let mut conn = open_mail_db(host.profile_dir())?;
    f(&mut conn)
}

/// Returns `true` when `url` uses an explicit `https://` scheme (case-insensitive).
pub fn is_https_url(url: &str) -> bool {
    url.trim_start()
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
}

/// Process-local fallback Tokio runtime handle used only when `SpokeHost` does not
/// supply a shared `AppRuntime` handle (e.g., standalone unit/parity tests).
pub fn shared_fallback_runtime_handle() -> Result<&'static tokio::runtime::Handle, String> {
    static FALLBACK_RT: OnceLock<Result<tokio::runtime::Handle, String>> = OnceLock::new();
    FALLBACK_RT
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Result<tokio::runtime::Handle, String>>(1);
            std::thread::Builder::new()
                .name("morrow-mail-engine-rt".to_owned())
                .spawn(move || {
                    let rt = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(_) => {
                            let _ = tx.send(Err("Could not start network runtime.".to_owned()));
                            return;
                        }
                    };
                    let handle = rt.handle().clone();
                    let _ = tx.send(Ok(handle));
                    rt.block_on(std::future::pending::<()>());
                })
                .map_err(|_| "Could not start network runtime.".to_owned())?;
            rx.recv()
                .map_err(|_| "Could not start network runtime.".to_owned())?
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Resolves the shared `AppRuntime` [`tokio::runtime::Handle`] from `host`, falling back
/// to [`shared_fallback_runtime_handle`] when no host runtime is wired.
pub fn resolve_runtime_handle(
    host: Option<&dyn SpokeHost>,
) -> Result<tokio::runtime::Handle, String> {
    if let Some(shared) = host
        .and_then(SpokeHost::runtime_handle)
        .and_then(|rh| rh.downcast_ref::<tokio::runtime::Handle>().cloned())
    {
        return Ok(shared);
    }
    shared_fallback_runtime_handle().cloned()
}

/// Drives `fut` to completion on `handle`.
pub fn block_on_runtime<F: std::future::Future>(
    handle: &tokio::runtime::Handle,
    fut: F,
) -> F::Output {
    handle.block_on(fut)
}

/// Process-local fallback HTTP client (`Policy::none()`, permits loopback `http://` for
/// local/test endpoints when `StandardNoRedirect` `.https_only(true)` cannot be used).
pub fn shared_fallback_http_client() -> Result<&'static reqwest::Client, String> {
    static FALLBACK_HTTP: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    FALLBACK_HTTP
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .pool_idle_timeout(Duration::from_secs(15))
                .pool_max_idle_per_host(4)
                .build()
                .map_err(|_| "HTTP client setup failed.".to_owned())
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Resolves a pooled `reqwest::Client` for `url`:
/// - For `https://` URLs, prefers the host's shared `HttpProfile::StandardNoRedirect`
///   (`https_only(true)` + `Policy::none()`) pool when wired.
/// - For `http://` local/test endpoints or when no host pool is wired, falls back to the
///   process-local `Policy::none()` client.
pub fn resolve_http_client_for_url(
    host: Option<&dyn SpokeHost>,
    url: &str,
) -> Result<reqwest::Client, String> {
    if is_https_url(url) {
        if let Some(shared) = host
            .and_then(|h| h.http_client_handle(HttpProfile::StandardNoRedirect))
            .and_then(|h| {
                h.downcast_ref::<reqwest::Client>(HttpProfile::StandardNoRedirect)
                    .cloned()
            })
        {
            return Ok(shared);
        }
    }
    shared_fallback_http_client().cloned()
}

pub fn table_exists(db: &Connection, name: &str) -> bool {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        != 0
}

const TABLE_COLUMNS_CACHE_MAX_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StorageFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    creation_time: u64,
}

fn storage_file_identity(path: &str) -> Option<StorageFileIdentity> {
    if path.is_empty() {
        return None;
    }
    let meta = fs::symlink_metadata(Path::new(path)).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(StorageFileIdentity {
        #[cfg(unix)]
        dev: std::os::unix::fs::MetadataExt::dev(&meta),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(windows)]
        creation_time: std::os::windows::fs::MetadataExt::creation_time(&meta),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TableColumnsCacheKey {
    conn_path: String,
    file_identity: StorageFileIdentity,
    schema_version: i64,
    table: String,
}

struct TableColumnsCacheEntry {
    key: TableColumnsCacheKey,
    columns: HashSet<String>,
}

static TABLE_COLUMNS_CACHE: OnceLock<Mutex<Vec<TableColumnsCacheEntry>>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TABLE_COLUMNS_PRAGMA_EXECUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn table_columns_cache() -> &'static Mutex<Vec<TableColumnsCacheEntry>> {
    TABLE_COLUMNS_CACHE
        .get_or_init(|| Mutex::new(Vec::with_capacity(TABLE_COLUMNS_CACHE_MAX_ENTRIES)))
}

fn lookup_table_columns(key: &TableColumnsCacheKey) -> Option<HashSet<String>> {
    let mut entries = table_columns_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let pos = entries.iter().position(|entry| entry.key == *key)?;
    let entry = entries.remove(pos);
    let cols = entry.columns.clone();
    entries.push(entry);
    Some(cols)
}

fn store_table_columns(key: TableColumnsCacheKey, columns: HashSet<String>) {
    let mut entries = table_columns_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = entries.iter().position(|entry| {
        entry.key.conn_path == key.conn_path
            && entry.key.file_identity == key.file_identity
            && entry.key.table == key.table
    }) {
        entries.remove(pos);
    } else if entries.len() >= TABLE_COLUMNS_CACHE_MAX_ENTRIES {
        entries.remove(0);
    }
    entries.push(TableColumnsCacheEntry { key, columns });
}

pub fn table_columns(db: &Connection, table: &str) -> HashSet<String> {
    if table.is_empty() || !table.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return HashSet::new();
    }

    let cache_key = db.path().filter(|p| !p.is_empty()).and_then(|conn_path| {
        let file_identity = storage_file_identity(conn_path)?;
        let schema_version = db
            .pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0))
            .ok()
            .filter(|&sv| sv > 0)?;
        Some(TableColumnsCacheKey {
            conn_path: conn_path.to_owned(),
            file_identity,
            schema_version,
            table: table.to_owned(),
        })
    });

    if let Some(ref key) = cache_key {
        if let Some(cached) = lookup_table_columns(key) {
            return cached;
        }
    }

    #[cfg(test)]
    TABLE_COLUMNS_PRAGMA_EXECUTIONS.with(|c| c.set(c.get() + 1));

    let Ok(mut stmt) = db.prepare(&format!("PRAGMA main.table_info({table})")) else {
        return HashSet::new();
    };
    let cols: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect();

    if let Some(key) = cache_key {
        if db.is_autocommit() && !cols.is_empty() {
            store_table_columns(key, cols.clone());
        }
    }
    cols
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub id: String,
    pub email: String,
    pub username: String,
    pub profile: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls: bool,
    pub delimiter: String,
    pub auth_error: Option<String>,
    pub created_at: i64,
    pub display_name: Option<String>,
    pub label: Option<String>,
    pub auth_kind: String,
    pub mail_transport: String,
    pub gmail_generation: Option<i64>,
    pub send_as_json: Option<String>,
}

impl AccountRecord {
    pub fn provider(&self) -> &'static str {
        let p = self.profile.to_ascii_lowercase();
        if p == "gmail" || p == "google" {
            "google"
        } else if p == "outlook" || p == "microsoft" || p == "office365" {
            "microsoft"
        } else {
            ""
        }
    }

    pub fn login_type(&self) -> LoginType {
        if self.auth_kind == "oauth2" {
            match self.provider() {
                "google" => LoginType::OAuthGoogle,
                "microsoft" => LoginType::OAuthMicrosoft,
                _ => LoginType::Password,
            }
        } else {
            LoginType::Password
        }
    }

    pub fn identity(&self, google_client_id: Option<String>) -> AccountIdentity {
        AccountIdentity {
            account_id: self.id.clone(),
            incarnation: u64::try_from(self.created_at.max(0)).unwrap_or(0),
            login_type: self.login_type(),
            credential_revision: u64::try_from(self.gmail_generation.unwrap_or(0).max(0))
                .unwrap_or(0),
            google_client_id,
            email: self.email.clone(),
        }
    }
}

fn select_accounts_sql(cols: &HashSet<String>, where_clause: &str) -> String {
    let col = |name: &str, def: &str| -> String {
        if cols.contains(name) {
            name.to_owned()
        } else {
            format!("{def} AS {name}")
        }
    };
    format!(
        "SELECT id, email, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM accounts {where_clause}",
        col("username", "email"),
        col("profile", "'custom'"),
        col("imap_host", "''"),
        col("imap_port", "993"),
        col("imap_tls", "1"),
        col("smtp_host", "''"),
        col("smtp_port", "465"),
        col("smtp_tls", "1"),
        col("delimiter", "'/'"),
        col("auth_error", "NULL"),
        col("created_at", "0"),
        col("display_name", "NULL"),
        col("label", "NULL"),
        col("auth_kind", "'password'"),
        col("mail_transport", "'imap'"),
        col("gmail_generation", "NULL"),
        col("send_as_json", "NULL"),
    )
}

fn map_account_row(row: &Row<'_>) -> rusqlite::Result<AccountRecord> {
    Ok(AccountRecord {
        id: row.get(0)?,
        email: row.get(1)?,
        username: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        profile: row
            .get::<_, Option<String>>(3)?
            .unwrap_or_else(|| "custom".into()),
        imap_host: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        imap_port: u16::try_from(row.get::<_, i64>(5).unwrap_or(993).clamp(0, 65535))
            .unwrap_or(993),
        imap_tls: row.get::<_, i64>(6).unwrap_or(1) != 0,
        smtp_host: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
        smtp_port: u16::try_from(row.get::<_, i64>(8).unwrap_or(465).clamp(0, 65535))
            .unwrap_or(465),
        smtp_tls: row.get::<_, i64>(9).unwrap_or(1) != 0,
        delimiter: row
            .get::<_, Option<String>>(10)?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/".into()),
        auth_error: row.get(11)?,
        created_at: row.get::<_, i64>(12).unwrap_or(0),
        display_name: row.get(13)?,
        label: row.get(14)?,
        auth_kind: row
            .get::<_, Option<String>>(15)?
            .unwrap_or_else(|| "password".into()),
        mail_transport: row
            .get::<_, Option<String>>(16)?
            .unwrap_or_else(|| "imap".into()),
        gmail_generation: row.get(17)?,
        send_as_json: row.get(18)?,
    })
}

pub fn list_accounts(db: &Connection) -> Vec<AccountRecord> {
    let cols = table_columns(db, "accounts");
    if cols.is_empty() {
        return Vec::new();
    }
    let order = if cols.contains("created_at") {
        "ORDER BY created_at ASC, id ASC"
    } else {
        "ORDER BY id ASC"
    };
    let sql = select_accounts_sql(&cols, order);
    let Ok(mut stmt) = db.prepare(&sql) else {
        return Vec::new();
    };
    stmt.query_map([], map_account_row)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect()
}

pub fn account_by_id(db: &Connection, id: &str) -> Option<AccountRecord> {
    if id.is_empty() {
        return None;
    }
    let cols = table_columns(db, "accounts");
    if cols.is_empty() {
        return None;
    }
    let sql = select_accounts_sql(&cols, "WHERE id = ?1 LIMIT 1");
    db.query_row(&sql, [id], map_account_row)
        .optional()
        .ok()
        .flatten()
}

pub fn account_by_email(db: &Connection, email: &str) -> Option<AccountRecord> {
    let needle = email.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    list_accounts(db)
        .into_iter()
        .find(|row| row.email.trim().to_ascii_lowercase() == needle)
}

#[derive(Debug, Clone)]
pub struct FolderRecord {
    pub path: String,
    pub name: String,
    pub well_known: Option<String>,
    pub provider_id: Option<String>,
    pub unread: i64,
    pub total: i64,
    pub uid_validity: i64,
    pub uid_cursor: i64,
    pub synced_at: Option<i64>,
    pub initial_sync_done: bool,
}

pub fn folders_for(db: &Connection, account_id: &str) -> Vec<FolderRecord> {
    let cols = table_columns(db, "folders");
    if cols.is_empty() {
        return Vec::new();
    }
    let col = |name: &str, def: &str| -> String {
        if cols.contains(name) {
            name.to_owned()
        } else {
            format!("{def} AS {name}")
        }
    };
    let sql = format!(
        "SELECT path, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM folders WHERE account_id = ?1 ORDER BY path ASC",
        col("name", "path"),
        col("well_known", "NULL"),
        col("provider_id", "NULL"),
        col("unread", "0"),
        col("total", "0"),
        col("uid_validity", "0"),
        col("uid_cursor", "0"),
        col("synced_at", "NULL"),
        col("initial_sync_done", "1"),
    );
    let Ok(mut stmt) = db.prepare(&sql) else {
        return Vec::new();
    };
    stmt.query_map([account_id], |row| {
        Ok(FolderRecord {
            path: row.get(0)?,
            name: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            well_known: row.get(2)?,
            provider_id: row.get(3)?,
            unread: row.get::<_, i64>(4).unwrap_or(0),
            total: row.get::<_, i64>(5).unwrap_or(0),
            uid_validity: row.get::<_, i64>(6).unwrap_or(0),
            uid_cursor: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
            synced_at: row.get::<_, Option<i64>>(8)?,
            initial_sync_done: row.get::<_, Option<i64>>(9)?.unwrap_or(1) != 0,
        })
    })
    .ok()
    .into_iter()
    .flatten()
    .filter_map(Result::ok)
    .collect()
}

pub fn account_view(db: &Connection, row: &AccountRecord, index: usize) -> Value {
    const PRIMARY_ORDER: [&str; 6] = [
        "inbox",
        "sentitems",
        "drafts",
        "archive",
        "junkemail",
        "deleteditems",
    ];
    let folders = folders_for(db, &row.id);
    let mut primary = Vec::new();
    let mut more = Vec::new();
    let mut inbox_unread = 0i64;
    for f in folders {
        if f.well_known.as_deref() == Some("inbox") {
            inbox_unread = f.unread;
        }
        let well = f.well_known.clone();
        let is_primary = well.as_deref().is_some_and(|w| PRIMARY_ORDER.contains(&w));
        let view = json!({
            "id": f.path,
            "providerId": f.provider_id,
            "name": if f.name.is_empty() { &f.path } else { &f.name },
            "wellKnownName": well,
            "unreadCount": f.unread,
            "totalCount": f.total,
            "type": if well.is_some() { "system" } else { "user" },
            "children": [],
        });
        if is_primary {
            primary.push(view);
        } else {
            more.push(view);
        }
    }
    primary.sort_by_key(|v| {
        let w = v["wellKnownName"].as_str().unwrap_or("");
        PRIMARY_ORDER
            .iter()
            .position(|&p| p == w)
            .unwrap_or(usize::MAX)
    });

    let mut view = json!({
        "id": row.id,
        "email": row.email,
        "displayEmail": row.email,
        "senderName": row.display_name,
        "defaultSenderName": row.display_name,
        "name": row.display_name,
        "label": row.label,
        "platform": "imap",
        "needsReauth": row.auth_error.as_deref().is_some_and(|s| !s.is_empty()),
        "reauthReason": row.auth_error,
        "reauthDetectedAt": row.auth_error.as_ref().map(|_| row.created_at),
        "suspended": false,
        "isConnected": row.auth_error.as_deref().is_none_or(str::is_empty),
        "isDefault": index == 0,
        "unreadCount": inbox_unread,
        "cachedPrimaryUnreadCount": inbox_unread,
        "promoSignatureEnabled": false,
        "folders": { "primary": primary, "more": more },
        "groups": [],
        "imapSmtpProfile": row.profile,
        "delimiter": row.delimiter,
        "imapUsername": row.username,
        "authKind": row.auth_kind,
        "bodyEpoch": 0,
        "bodyVersion": 0,
        "mailTransport": row.mail_transport,
        "gmailMigrationAvailable": row.profile == "gmail" && row.auth_kind == "oauth2" && row.mail_transport != "gmail_api",
    });
    if row.profile == "custom" {
        view["imapSmtpCustom"] = json!({
            "imap": { "host": row.imap_host, "port": row.imap_port, "tls": row.imap_tls },
            "smtp": { "host": row.smtp_host, "port": row.smtp_port, "tls": row.smtp_tls },
        });
    }
    view
}

pub fn account_views(db: &Connection) -> Vec<Value> {
    list_accounts(db)
        .iter()
        .enumerate()
        .map(|(i, row)| account_view(db, row, i))
        .collect()
}

pub fn set_account_label(
    db: &Connection,
    account_id: &str,
    label: Option<&str>,
) -> Result<(), Value> {
    let cols = table_columns(db, "accounts");
    if !cols.contains("label") {
        let _ = db.execute("ALTER TABLE accounts ADD COLUMN label TEXT", []);
    }
    db.execute(
        "UPDATE accounts SET label = ?1 WHERE id = ?2",
        params![label, account_id],
    )
    .map_err(|_| fail("mail_db", "Could not update account label."))?;
    Ok(())
}

pub fn set_auth_error(db: &Connection, account_id: &str, msg: Option<&str>) {
    let _ = db.execute(
        "UPDATE accounts SET auth_error = ?1 WHERE id = ?2",
        params![msg, account_id],
    );
}

#[derive(Debug, Clone)]
pub struct UpsertAccountInput<'a> {
    pub id: &'a str,
    pub email: &'a str,
    pub username: &'a str,
    pub profile: &'a str,
    pub imap_host: &'a str,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub smtp_host: &'a str,
    pub smtp_port: u16,
    pub smtp_tls: bool,
    pub delimiter: &'a str,
    pub auth_kind: &'a str,
    pub mail_transport: &'a str,
    pub display_name: Option<&'a str>,
    pub created_at: i64,
}

pub type FolderSpec = (String, String, Option<String>, Option<String>);

pub fn upsert_account_and_folders(
    db: &mut Connection,
    existing: bool,
    input: &UpsertAccountInput<'_>,
    folders: Option<&[FolderSpec]>,
    enable_gmail_api: bool,
) -> Result<usize, Value> {
    let cols = table_columns(db, "accounts");
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| fail("storage", "Could not start account transaction."))?;
    if input.auth_kind == "password"
        && input.mail_transport == "imap"
        && !enable_gmail_api
        && cols.contains("auth_kind")
        && cols.contains("mail_transport")
    {
        if existing {
            let existing_mode: Option<(String, String)> = tx
                .query_row(
                    "SELECT COALESCE(auth_kind, 'password'), COALESCE(mail_transport, 'imap')
                     FROM accounts WHERE id = ?1 LIMIT 1",
                    [input.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|_| fail("storage", "Could not inspect existing account."))?;
            if existing_mode
                .as_ref()
                .is_some_and(|(ak, mt)| ak != "password" || mt != "imap")
            {
                return Err(fail(
                    "conflict",
                    "This email address is already connected with OAuth. Reconnect or remove that account instead of replacing it with IMAP password credentials.",
                ));
            }
        }
        let conflicting_email: Option<String> = tx
            .query_row(
                "SELECT id FROM accounts
                 WHERE LOWER(TRIM(email)) = LOWER(TRIM(?1))
                   AND (COALESCE(auth_kind, 'password') != 'password' OR COALESCE(mail_transport, 'imap') != 'imap')
                 LIMIT 1",
                [input.email],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| fail("storage", "Could not inspect existing accounts."))?;
        if conflicting_email.is_some() {
            return Err(fail(
                "conflict",
                "This email address is already connected with OAuth. Reconnect or remove that account instead of replacing it with IMAP password credentials.",
            ));
        }
    }
    if existing {
        if cols.contains("auth_kind") && cols.contains("mail_transport") {
            tx.execute(
                "UPDATE accounts
                 SET username = ?1, profile = ?2, imap_host = ?3, imap_port = ?4, imap_tls = ?5,
                     smtp_host = ?6, smtp_port = ?7, smtp_tls = ?8, delimiter = ?9,
                     auth_kind = ?10, mail_transport = ?11, auth_error = NULL,
                     display_name = COALESCE(?12, display_name)
                 WHERE id = ?13",
                params![
                    input.username,
                    input.profile,
                    input.imap_host,
                    i64::from(input.imap_port),
                    i64::from(input.imap_tls),
                    input.smtp_host,
                    i64::from(input.smtp_port),
                    i64::from(input.smtp_tls),
                    input.delimiter,
                    input.auth_kind,
                    input.mail_transport,
                    input.display_name,
                    input.id,
                ],
            )
            .map_err(|_| fail("storage", "Could not update account."))?;
        } else {
            tx.execute(
                "UPDATE accounts
                 SET username = ?1, profile = ?2, imap_host = ?3, imap_port = ?4, imap_tls = ?5,
                     smtp_host = ?6, smtp_port = ?7, smtp_tls = ?8, delimiter = ?9, auth_error = NULL
                 WHERE id = ?10",
                params![
                    input.username,
                    input.profile,
                    input.imap_host,
                    i64::from(input.imap_port),
                    i64::from(input.imap_tls),
                    input.smtp_host,
                    i64::from(input.smtp_port),
                    i64::from(input.smtp_tls),
                    input.delimiter,
                    input.id,
                ],
            )
            .map_err(|_| fail("storage", "Could not update account."))?;
        }
    } else if cols.contains("auth_kind") && cols.contains("mail_transport") {
        tx.execute(
            "INSERT INTO accounts (
                id, email, username, profile, imap_host, imap_port, imap_tls,
                smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at,
                display_name, auth_kind, mail_transport
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?13, ?14, ?15)",
            params![
                input.id,
                input.email,
                input.username,
                input.profile,
                input.imap_host,
                i64::from(input.imap_port),
                i64::from(input.imap_tls),
                input.smtp_host,
                i64::from(input.smtp_port),
                i64::from(input.smtp_tls),
                input.delimiter,
                input.created_at,
                input.display_name,
                input.auth_kind,
                input.mail_transport,
            ],
        )
        .map_err(|_| fail("storage", "Could not save account."))?;
    } else {
        tx.execute(
            "INSERT INTO accounts (
                id, email, username, profile, imap_host, imap_port, imap_tls,
                smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?13)",
            params![
                input.id,
                input.email,
                input.username,
                input.profile,
                input.imap_host,
                i64::from(input.imap_port),
                i64::from(input.imap_tls),
                input.smtp_host,
                i64::from(input.smtp_port),
                i64::from(input.smtp_tls),
                input.delimiter,
                input.created_at,
                input.display_name,
            ],
        )
        .map_err(|_| fail("storage", "Could not save account."))?;
    }

    if let Some(folder_rows) = folders {
        if table_exists(&tx, "folders") {
            let fcols = table_columns(&tx, "folders");
            tx.execute("DELETE FROM folders WHERE account_id = ?1", [input.id])
                .map_err(|_| fail("storage", "Could not replace folders."))?;
            for (path, name, well_known, provider_id) in folder_rows {
                if fcols.contains("provider_id") {
                    tx.execute(
                        "INSERT INTO folders (account_id, path, name, well_known, provider_id)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![input.id, path, name, well_known, provider_id],
                    )
                    .map_err(|_| fail("storage", "Could not save folder."))?;
                } else {
                    tx.execute(
                        "INSERT INTO folders (account_id, path, name, well_known)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![input.id, path, name, well_known],
                    )
                    .map_err(|_| fail("storage", "Could not save folder."))?;
                }
            }
        }
    }

    let mut detached_drafts = 0usize;
    if enable_gmail_api {
        let gen = (now_ms().abs() % 2_000_000_000).max(1);
        if cols.contains("mail_transport") {
            if cols.contains("gmail_generation") {
                tx.execute(
                    "UPDATE accounts SET mail_transport = 'gmail_api', gmail_generation = ?1 WHERE id = ?2",
                    params![gen, input.id],
                )
                .map_err(|_| fail("storage", "Could not enable Gmail API."))?;
            } else {
                tx.execute(
                    "UPDATE accounts SET mail_transport = 'gmail_api' WHERE id = ?1",
                    [input.id],
                )
                .map_err(|_| fail("storage", "Could not enable Gmail API."))?;
            }
        }
        if table_exists(&tx, "imap_dispositions") {
            let _ = tx.execute(
                "DELETE FROM imap_dispositions WHERE account_id = ?1",
                [input.id],
            );
        }
        if table_exists(&tx, "messages") {
            let mcols = table_columns(&tx, "messages");
            if mcols.contains("draft_pending") {
                detached_drafts = tx
                    .query_row(
                        "SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND draft_pending = 1 AND uid > 0",
                        [input.id],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0)
                    .max(0) as usize;
                let draft_id_reset = if mcols.contains("gmail_draft_id") {
                    ", gmail_draft_id = NULL"
                } else {
                    ""
                };
                let _ = tx.execute(
                    &format!(
                        "UPDATE messages SET uid = 0, uid_validity = 0, gmail_id = NULL{draft_id_reset} WHERE account_id = ?1 AND draft_pending = 1"
                    ),
                    [input.id],
                );
            }
        }
    }

    tx.commit()
        .map_err(|_| fail("storage", "Could not commit account storage."))?;
    Ok(detached_drafts)
}

/// Reconciles the local `folders` table for an IMAP account against a live `LIST "" "*"`
/// response, preserving cached `unread`/`total`/`uid_validity`/`synced_at`/`uid_cursor`
/// on surviving folders while adding new folders and pruning deleted ones.
pub fn reconcile_imap_folder_list(
    db: &mut Connection,
    account_id: &str,
    delimiter: &str,
    folders: &[FolderSpec],
) -> Result<(), Value> {
    if folders.is_empty() || !table_exists(db, "folders") {
        return Ok(());
    }
    let mut deduped: Vec<&FolderSpec> = Vec::with_capacity(folders.len());
    let mut server_paths: HashSet<&str> = HashSet::with_capacity(folders.len());
    for spec in folders {
        if !spec.0.is_empty() && server_paths.insert(spec.0.as_str()) {
            deduped.push(spec);
        }
    }
    if deduped.is_empty() {
        return Ok(());
    }
    let acols = table_columns(db, "accounts");
    let fcols = table_columns(db, "folders");
    let has_provider_id = fcols.contains("provider_id");
    let has_messages = table_exists(db, "messages");
    let mcols = if has_messages {
        table_columns(db, "messages")
    } else {
        HashSet::new()
    };
    let can_prune_messages =
        has_messages && mcols.contains("account_id") && mcols.contains("folder_path");
    let has_draft_pending = mcols.contains("draft_pending");
    let existing_paths: Vec<String> = {
        let mut stmt = db
            .prepare_cached("SELECT path FROM folders WHERE account_id = ?1")
            .map_err(|_| fail("storage", "Could not inspect existing folders."))?;
        let rows: Vec<String> = stmt
            .query_map([account_id], |r| r.get(0))
            .map_err(|_| fail("storage", "Could not inspect existing folders."))?
            .filter_map(Result::ok)
            .collect();
        rows
    };
    let existing_set: HashSet<String> = existing_paths.iter().cloned().collect();
    let stale_paths: Vec<&String> = existing_paths
        .iter()
        .filter(|path| !server_paths.contains(path.as_str()))
        .collect();

    let mut tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| {
            fail(
                "storage",
                "Could not start folder reconciliation transaction.",
            )
        })?;
    let mut batch_started = Instant::now();
    let mut ops_in_tx = 0usize;

    if !delimiter.is_empty() && acols.contains("delimiter") {
        if let Ok(mut stmt) = tx.prepare_cached("UPDATE accounts SET delimiter = ?1 WHERE id = ?2")
        {
            let _ = stmt.execute(params![delimiter, account_id]);
            ops_in_tx += 1;
        }
    }

    for (idx, path) in stale_paths.iter().enumerate() {
        if can_prune_messages {
            let delete_msg_sql = if has_draft_pending {
                "DELETE FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND COALESCE(draft_pending, 0) = 0"
            } else {
                "DELETE FROM messages WHERE account_id = ?1 AND folder_path = ?2"
            };
            {
                let mut stmt = tx
                    .prepare_cached(delete_msg_sql)
                    .map_err(|_| fail("storage", "Could not prune stale folder messages."))?;
                stmt.execute(params![account_id, *path])
                    .map_err(|_| fail("storage", "Could not prune stale folder messages."))?;
            }
            ops_in_tx += 1;
        }
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM folders WHERE account_id = ?1 AND path = ?2")
                .map_err(|_| fail("storage", "Could not prune stale folder."))?;
            stmt.execute(params![account_id, *path])
                .map_err(|_| fail("storage", "Could not prune stale folder."))?;
        }
        ops_in_tx += 1;
        let has_more = idx + 1 < stale_paths.len() || !deduped.is_empty();
        if has_more
            && should_flush_sync_micro_batch(
                ops_in_tx,
                batch_started,
                SYNC_WRITE_MICRO_BATCH_MAX_ITEMS,
                SYNC_WRITE_MICRO_BATCH_BUDGET,
            )
        {
            tx.commit()
                .map_err(|_| fail("storage", "Could not commit folder reconciliation."))?;
            yield_after_sync_micro_batch();
            tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| {
                    fail(
                        "storage",
                        "Could not start folder reconciliation transaction.",
                    )
                })?;
            batch_started = Instant::now();
            ops_in_tx = 0;
        }
    }

    for (idx, (path, name, well_known, provider_id)) in deduped.iter().enumerate() {
        if existing_set.contains(path.as_str()) {
            if let Ok(mut stmt) = tx.prepare_cached(
                "UPDATE folders SET name = ?1, well_known = ?2 WHERE account_id = ?3 AND path = ?4",
            ) {
                let _ = stmt.execute(params![name, well_known, account_id, path]);
            }
        } else if has_provider_id {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO folders (account_id, path, name, well_known, provider_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|_| fail("storage", "Could not save reconciled folder."))?;
            stmt.execute(params![account_id, path, name, well_known, provider_id])
                .map_err(|_| fail("storage", "Could not save reconciled folder."))?;
        } else {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO folders (account_id, path, name, well_known)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|_| fail("storage", "Could not save reconciled folder."))?;
            stmt.execute(params![account_id, path, name, well_known])
                .map_err(|_| fail("storage", "Could not save reconciled folder."))?;
        }
        ops_in_tx += 1;
        let has_more = idx + 1 < deduped.len();
        if has_more
            && should_flush_sync_micro_batch(
                ops_in_tx,
                batch_started,
                SYNC_WRITE_MICRO_BATCH_MAX_ITEMS,
                SYNC_WRITE_MICRO_BATCH_BUDGET,
            )
        {
            tx.commit()
                .map_err(|_| fail("storage", "Could not commit folder reconciliation."))?;
            yield_after_sync_micro_batch();
            tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| {
                    fail(
                        "storage",
                        "Could not start folder reconciliation transaction.",
                    )
                })?;
            batch_started = Instant::now();
            ops_in_tx = 0;
        }
    }
    tx.commit()
        .map_err(|_| fail("storage", "Could not commit folder reconciliation."))?;
    Ok(())
}

pub(crate) fn ensure_mail_actions_reconciled_column(db: &Connection) {
    if table_exists(db, "mail_actions")
        && !table_columns(db, "mail_actions").contains("reconciled_at")
    {
        let _ = db.execute(
            "ALTER TABLE mail_actions ADD COLUMN reconciled_at INTEGER",
            [],
        );
    }
}

fn flag_held(
    db: &Connection,
    account_id: &str,
    message_id: &str,
    kind: &str,
    has_generation: bool,
    has_reconciled_at: bool,
) -> bool {
    let order_by = if has_generation {
        "ORDER BY generation DESC, rowid DESC"
    } else {
        "ORDER BY rowid DESC"
    };
    let reconciled_expr = if has_reconciled_at {
        "COALESCE(reconciled_at, 0)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT phase, receipt, intent_json, {reconciled_expr} FROM mail_actions
         WHERE account_id = ?1 AND message_id = ?2 {order_by}"
    );
    let Ok(mut stmt) = db.prepare(&sql) else {
        return true;
    };
    let Ok(rows) = stmt.query_map(params![account_id, message_id], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            r.get::<_, i64>(3).unwrap_or(0),
        ))
    }) else {
        return true;
    };
    for (phase, receipt, intent_raw, reconciled_at) in rows.flatten() {
        let Ok(intent) = serde_json::from_str::<Value>(&intent_raw) else {
            continue;
        };
        if intent.get("kind").and_then(Value::as_str) != Some(kind)
            || receipt.as_deref() == Some("superseded")
            || (phase == "closed" && reconciled_at > 0)
        {
            continue;
        }
        return matches!(phase.as_str(), "accepted" | "publishing")
            || receipt.as_deref() == Some("unknown");
    }
    false
}

fn move_resolved_by_newer_completed(
    db: &Connection,
    account_id: &str,
    message_id: &str,
    superseded_generation: i64,
    has_reconciled_at: bool,
) -> bool {
    let reconciled_expr = if has_reconciled_at {
        "COALESCE(reconciled_at, 0)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT generation, phase, receipt, intent_json, {reconciled_expr}
         FROM mail_actions
         WHERE account_id = ?1 AND message_id = ?2
         ORDER BY generation DESC, rowid DESC"
    );
    let Ok(mut stmt) = db.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![account_id, message_id], |r| {
        Ok((
            r.get::<_, i64>(0).unwrap_or(0),
            r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            r.get::<_, i64>(4).unwrap_or(0),
        ))
    }) else {
        return false;
    };
    for (gen, phase, receipt, intent_raw, reconciled_at) in rows.flatten() {
        let Ok(intent) = serde_json::from_str::<Value>(&intent_raw) else {
            continue;
        };
        let kind = intent.get("kind").and_then(Value::as_str);
        if !matches!(kind, Some("remove" | "undo")) {
            continue;
        }
        if gen <= superseded_generation {
            break;
        }
        if matches!(phase.as_str(), "accepted" | "publishing") {
            return false;
        }
        if receipt.as_deref() == Some("unknown") && reconciled_at == 0 {
            return false;
        }
        if phase == "closed" && receipt.as_deref() == Some("completed") {
            return true;
        }
    }
    false
}

pub fn gmail_migration_blockers(db: &Connection, account_id: &str) -> i64 {
    let mut blockers = 0i64;
    if table_exists(db, "mail_actions") {
        let cols = table_columns(db, "mail_actions");
        if cols.contains("receipt") {
            let has_generation = cols.contains("generation");
            let has_reconciled_at = cols.contains("reconciled_at");
            let gen_expr = if has_generation { "generation" } else { "0" };
            let rec_expr = if has_reconciled_at {
                "COALESCE(reconciled_at, 0)"
            } else {
                "0"
            };
            let sql = format!(
                "SELECT message_id, phase, receipt, intent_json, {gen_expr}, {rec_expr} FROM mail_actions
                 WHERE account_id = ?1 AND (phase IN ('accepted', 'publishing') OR receipt IN ('unknown', 'superseded'))"
            );
            if let Ok(mut stmt) = db.prepare(&sql) {
                if let Ok(rows) = stmt.query_map([account_id], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        r.get::<_, i64>(4).unwrap_or(0),
                        r.get::<_, i64>(5).unwrap_or(0),
                    ))
                }) {
                    for (message_id, phase, receipt, intent_raw, generation, reconciled_at) in
                        rows.flatten()
                    {
                        if matches!(phase.as_str(), "accepted" | "publishing") {
                            blockers += 1;
                            continue;
                        }
                        if reconciled_at > 0 {
                            continue;
                        }
                        let kind = serde_json::from_str::<Value>(&intent_raw)
                            .ok()
                            .and_then(|v| v.get("kind").and_then(Value::as_str).map(str::to_owned));
                        match kind.as_deref() {
                            Some(k @ ("read" | "star")) => {
                                if receipt.as_deref() != Some("superseded")
                                    && flag_held(
                                        db,
                                        account_id,
                                        &message_id,
                                        k,
                                        has_generation,
                                        has_reconciled_at,
                                    )
                                {
                                    blockers += 1;
                                }
                            }
                            Some("remove" | "undo") => {
                                if receipt.as_deref() == Some("superseded")
                                    && has_generation
                                    && generation > 0
                                    && move_resolved_by_newer_completed(
                                        db,
                                        account_id,
                                        &message_id,
                                        generation,
                                        has_reconciled_at,
                                    )
                                {
                                    continue;
                                }
                                blockers += 1;
                            }
                            _ => blockers += 1,
                        }
                    }
                }
            }
        } else {
            blockers += db
                .query_row(
                    "SELECT COUNT(*) FROM mail_actions
                     WHERE account_id = ?1 AND phase IN ('accepted', 'publishing') AND phase <> 'closed'",
                    [account_id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0);
        }
    }
    if table_exists(db, "scheduled_sends") {
        blockers += db
            .query_row(
                "SELECT COUNT(*) FROM scheduled_sends WHERE account_id = ?1 AND status = 'sending'",
                [account_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
    }
    blockers
}

pub fn remove_account(db: &mut Connection, account_id: &str) -> Result<(), Value> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| fail("mail_db", "Could not start account removal transaction."))?;
    for table in [
        "folders",
        "messages",
        "inbox_rules",
        "blocked_sender_rules",
        "scheduled_sends",
        "signatures",
        "signature_domains",
        "mail_templates",
        "snooze",
        "sent_followups",
        "personal_followups",
        "sent_followup_history",
        "followup_thread_closures",
        "followup_semantic_cache",
        "reminder_notification_state",
        "gmail_messages",
        "gmail_aliases",
        "gmail_sync",
        "gmail_dispositions",
        "imap_dispositions",
        "mail_actions",
        "mail_folder_counts",
        "mail_summary_revision",
        "mail_changes",
        "attachment_bytes",
        "zip_attachments",
    ] {
        if table_exists(&tx, table) {
            let deletion = tx.execute(
                &format!("DELETE FROM {table} WHERE account_id = ?1"),
                [account_id],
            );
            if matches!(
                table,
                "followup_thread_closures" | "followup_semantic_cache" | "reminder_notification_state"
            ) {
                deletion.map_err(|_| fail("mail_db", "Could not remove account follow-ups."))?;
            }
        }
    }
    tx.execute("DELETE FROM accounts WHERE id = ?1", [account_id])
        .map_err(|_| fail("mail_db", "Could not remove account."))?;
    tx.commit()
        .map_err(|_| fail("mail_db", "Could not commit account removal."))?;
    Ok(())
}

pub fn list_from_cache(
    db: &Connection,
    account_id: &str,
    folder_id: &str,
    limit: i64,
    offset: i64,
) -> Value {
    if !table_exists(db, "messages") {
        return json!({
            "emails": [],
            "total": 0,
            "initialSyncDone": true,
            "hasMoreInCache": false,
        });
    }
    let mcols = table_columns(db, "messages");
    let has_body_expr = if mcols.contains("has_body") {
        "messages.has_body"
    } else {
        "COALESCE(messages.body_complete, 1)"
    };
    let has_gmail_id = mcols.contains("gmail_id");
    let has_gmail_messages = has_gmail_id && table_exists(db, "gmail_messages");
    let folder = folders_for(db, account_id)
        .into_iter()
        .find(|f| f.path == folder_id);
    let label_filter_pid = folder
        .as_ref()
        .and_then(|f| f.provider_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_all_mail = folder.as_ref().is_some_and(|f| {
        f.well_known.as_deref() == Some("all") || f.provider_id.as_deref() == Some("__gmail_all__")
    });

    let mut extra_where = String::new();
    let mut filter_label_param: Option<String> = None;
    if has_gmail_messages {
        if is_all_mail {
            extra_where.push_str(
                " AND (messages.gmail_id IS NULL OR messages.gmail_id = '' OR NOT EXISTS (
                    SELECT 1 FROM gmail_messages gm
                    WHERE gm.account_id = messages.account_id
                      AND gm.provider_id = messages.gmail_id
                      AND json_valid(gm.labels_json)
                      AND json_type(gm.labels_json) = 'array'
                      AND EXISTS (
                          SELECT 1 FROM json_each(gm.labels_json) jl
                          WHERE jl.value IN ('TRASH', 'SPAM')
                      )
                ))",
            );
        } else if let Some(pid) = label_filter_pid {
            if pid == "TRASH" || pid == "SPAM" {
                extra_where.push_str(
                    " AND (messages.gmail_id IS NULL OR messages.gmail_id = '' OR NOT EXISTS (
                        SELECT 1 FROM gmail_messages gm
                        WHERE gm.account_id = messages.account_id
                          AND gm.provider_id = messages.gmail_id
                          AND json_valid(gm.labels_json)
                          AND json_type(gm.labels_json) = 'array'
                          AND NOT EXISTS (
                              SELECT 1 FROM json_each(gm.labels_json) jl
                              WHERE jl.value = ?3
                          )
                    ))",
                );
            } else {
                extra_where.push_str(
                    " AND (messages.gmail_id IS NULL OR messages.gmail_id = '' OR NOT EXISTS (
                        SELECT 1 FROM gmail_messages gm
                        WHERE gm.account_id = messages.account_id
                          AND gm.provider_id = messages.gmail_id
                          AND json_valid(gm.labels_json)
                          AND json_type(gm.labels_json) = 'array'
                          AND (
                              NOT EXISTS (
                                  SELECT 1 FROM json_each(gm.labels_json) jl
                                  WHERE jl.value = ?3
                              )
                              OR EXISTS (
                                  SELECT 1 FROM json_each(gm.labels_json) jl
                                  WHERE jl.value IN ('TRASH', 'SPAM')
                              )
                          )
                    ))",
                );
            }
            filter_label_param = Some(pid);
        }
    }

    let count_sql = format!(
        "SELECT COUNT(*) FROM messages WHERE messages.account_id = ?1 AND messages.folder_path = ?2{extra_where}"
    );
    let total: i64 = if let Some(ref pid) = filter_label_param {
        db.query_row(&count_sql, params![account_id, folder_id, pid], |r| {
            r.get(0)
        })
        .unwrap_or(0)
    } else {
        db.query_row(&count_sql, params![account_id, folder_id], |r| r.get(0))
            .unwrap_or(0)
    };
    let gmail_id_expr = if has_gmail_id {
        "messages.gmail_id"
    } else {
        "NULL AS gmail_id"
    };
    let has_att_expr = if mcols.contains("has_attachments") {
        "COALESCE(messages.has_attachments, 0)"
    } else {
        "0"
    };
    let att_json_expr = if mcols.contains("attachments_json") {
        "COALESCE(messages.attachments_json, '[]')"
    } else {
        "'[]'"
    };
    let (labels_select_expr, labels_join_clause) = if has_gmail_messages {
        (
            "gm_lbl.labels_json",
            "\n         LEFT JOIN gmail_messages gm_lbl\n           ON gm_lbl.account_id = messages.account_id\n          AND gm_lbl.provider_id = messages.gmail_id\n          AND messages.gmail_id IS NOT NULL\n          AND messages.gmail_id != ''",
        )
    } else {
        ("NULL AS labels_json", "")
    };
    let (limit_ph, offset_ph) = if filter_label_param.is_some() {
        ("?4", "?5")
    } else {
        ("?3", "?4")
    };
    let sql = format!(
        "SELECT messages.id, messages.account_id, messages.folder_path, messages.subject,
                messages.from_addr, messages.from_address, messages.from_display_name,
                messages.date_iso, messages.unread, {has_body_expr}, messages.thread_id,
                messages.snippet, messages.list_sort_ts, {gmail_id_expr},
                {has_att_expr}, {att_json_expr}, {labels_select_expr}
         FROM messages{labels_join_clause}
         WHERE messages.account_id = ?1 AND messages.folder_path = ?2{extra_where}
         ORDER BY messages.list_sort_ts DESC, messages.id DESC
         LIMIT {limit_ph} OFFSET {offset_ph}"
    );
    let mut emails = Vec::new();
    if let Ok(mut stmt) = db.prepare(&sql) {
        let map_row = |row: &Row<'_>| -> rusqlite::Result<Value> {
            let from_raw: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let from_addr: Option<String> = row.get(5)?;
            let from_name: Option<String> = row.get(6)?;
            let from = match (from_name, from_addr) {
                (Some(n), Some(a)) if !n.is_empty() && !a.is_empty() => format!("{n} <{a}>"),
                (_, Some(a)) if !a.is_empty() => a,
                _ => from_raw,
            };
            let gid: Option<String> = row.get(13)?;
            let has_att = row.get::<_, Option<i64>>(14)?.unwrap_or(0) != 0;
            let att_raw = row
                .get::<_, Option<String>>(15)?
                .unwrap_or_else(|| "[]".to_owned());
            let att_val: Value = serde_json::from_str(&att_raw).unwrap_or_else(|_| json!([]));
            let labels_raw: Option<String> = row.get(16)?;
            let mut item = json!({
                "id": row.get::<_, String>(0)?,
                "accountId": row.get::<_, String>(1)?,
                "folderId": row.get::<_, String>(2)?,
                "subject": row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                "from": from,
                "date": row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                "unread": row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
                "hasBody": row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
                "hasAttachments": has_att,
                "attachments": att_val,
                "threadId": row.get::<_, Option<String>>(10)?,
                "snippet": row.get::<_, Option<String>>(11)?.unwrap_or_default(),
                "listSortTs": row.get::<_, Option<i64>>(12)?.unwrap_or(0),
            });
            if gid.as_deref().is_some_and(|s| !s.is_empty()) {
                if let Some(raw_str) = labels_raw {
                    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw_str) {
                        item["labelIds"] = Value::Array(arr);
                    }
                }
            }
            Ok(item)
        };
        if let Some(ref pid) = filter_label_param {
            emails = stmt
                .query_map(params![account_id, folder_id, pid, limit, offset], map_row)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .collect();
        } else {
            emails = stmt
                .query_map(params![account_id, folder_id, limit, offset], map_row)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .collect();
        }
    }
    let has_more = offset + (emails.len() as i64) < total;
    let initial_sync_done = is_folder_initial_sync_done(db, account_id, folder_id);
    json!({
        "emails": emails,
        "total": total,
        "initialSyncDone": initial_sync_done,
        "hasMoreInCache": has_more,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailFolderSyncState {
    #[serde(default)]
    pub history_id: String,
    #[serde(default)]
    pub page_token: String,
    #[serde(default)]
    pub initial_sync_done: bool,
    #[serde(default)]
    pub horizon_days: Option<u32>,
    #[serde(default)]
    pub has_stored_horizon: bool,
}

impl GmailFolderSyncState {
    pub fn stored_horizon(&self) -> Option<Option<u32>> {
        self.has_stored_horizon.then_some(self.horizon_days)
    }
}

pub fn ensure_messages_sync_columns(db: &Connection) {
    ensure_and_get_messages_sync_columns(db);
}

pub(crate) fn ensure_and_get_messages_sync_columns(db: &Connection) -> HashSet<String> {
    if !table_exists(db, "messages") {
        return HashSet::new();
    }
    let mut cols = table_columns(db, "messages");
    for (col, def) in [
        ("cc_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("in_reply_to", "TEXT"),
        ("recipient_headers_json", "TEXT"),
        ("is_draft", "INTEGER NOT NULL DEFAULT 0"),
        ("draft_pending", "INTEGER NOT NULL DEFAULT 0"),
        ("html_body", "TEXT"),
        ("body_complete", "INTEGER NOT NULL DEFAULT 0"),
        ("body_warning", "TEXT"),
        ("body_retry_blocked", "INTEGER NOT NULL DEFAULT 0"),
        ("gmail_id", "TEXT"),
        ("gmail_draft_id", "TEXT"),
    ] {
        if !cols.contains(col)
            && db
                .execute(&format!("ALTER TABLE messages ADD COLUMN {col} {def}"), [])
                .is_ok()
        {
            cols.insert(col.to_owned());
        }
    }

    // One-time idempotent self-heal for v2.1.4 metadata-only poisoned cache rows.
    if cols.contains("body_complete")
        && cols.contains("html_body")
        && cols.contains("recipient_headers_json")
    {
        let pending_guard = if cols.contains("draft_pending") {
            "COALESCE(draft_pending, 0) = 0"
        } else {
            "1 = 1"
        };
        let heal_sql = format!(
            "UPDATE messages SET body_complete = 0
             WHERE {pending_guard}
               AND COALESCE(body_complete, 0) = 1
               AND html_body IS NULL
               AND recipient_headers_json IS NULL"
        );
        let _ = db.execute(&heal_sql, []);
    }

    let index_defs: [(&[&str], &str); 6] = [
        (
            &["account_id", "folder_path", "list_sort_ts", "id"],
            "CREATE INDEX IF NOT EXISTS idx_messages_account_folder_sort ON messages(account_id, folder_path, list_sort_ts DESC, id DESC)",
        ),
        (
            &["account_id", "folder_path", "list_sort_ts", "id"],
            "CREATE INDEX IF NOT EXISTS idx_messages_folder_nocase_sort ON messages(account_id, folder_path COLLATE NOCASE, list_sort_ts DESC, id DESC)",
        ),
        (
            &["list_sort_ts", "id"],
            "CREATE INDEX IF NOT EXISTS idx_messages_global_sort ON messages(list_sort_ts DESC, id DESC)",
        ),
        (
            &["account_id", "unread", "list_sort_ts", "id"],
            "CREATE INDEX IF NOT EXISTS idx_messages_account_unread_sort ON messages(account_id, unread, list_sort_ts DESC, id DESC)",
        ),
        (
            &["account_id", "gmail_id"],
            "CREATE INDEX IF NOT EXISTS idx_messages_account_gmail ON messages(account_id, gmail_id)",
        ),
        (
            &["account_id", "folder_path", "uid", "uid_validity"],
            "CREATE INDEX IF NOT EXISTS idx_messages_account_folder_uid ON messages(account_id, folder_path, uid, uid_validity)",
        ),
    ];
    for (needed_cols, sql) in index_defs {
        if needed_cols.iter().all(|c| cols.contains(*c)) {
            let _ = db.execute(sql, []);
        }
    }
    cols
}

pub fn ensure_folder_sync_columns(db: &Connection) {
    if !table_exists(db, "folders") {
        return;
    }
    let cols = table_columns(db, "folders");
    if !cols.contains("uid_cursor") {
        let _ = db.execute(
            "ALTER TABLE folders ADD COLUMN uid_cursor INTEGER NOT NULL DEFAULT 0",
            [],
        );
    }
    if !cols.contains("synced_at") {
        let _ = db.execute("ALTER TABLE folders ADD COLUMN synced_at INTEGER", []);
    }
    if !cols.contains("initial_sync_done") {
        let _ = db.execute(
            "ALTER TABLE folders ADD COLUMN initial_sync_done INTEGER NOT NULL DEFAULT 1",
            [],
        );
    }
}

pub fn ensure_gmail_sync_table(db: &Connection) {
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS gmail_sync (
            account_id TEXT NOT NULL,
            folder_path TEXT NOT NULL,
            state_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (account_id, folder_path)
        )",
    );
}

pub fn load_gmail_folder_sync_state(
    db: &Connection,
    account_id: &str,
    folder_path: &str,
) -> GmailFolderSyncState {
    if !table_exists(db, "gmail_sync") {
        return GmailFolderSyncState::default();
    }
    let cols = table_columns(db, "gmail_sync");
    if cols.contains("folder_path") && cols.contains("state_json") {
        let raw: Option<String> = db
            .query_row(
                "SELECT state_json FROM gmail_sync WHERE account_id = ?1 AND folder_path = ?2 LIMIT 1",
                params![account_id, folder_path],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        if let Some(txt) = raw {
            if let Ok(state) = serde_json::from_str::<GmailFolderSyncState>(&txt) {
                return state;
            }
        }
    } else if cols.contains("state_json") {
        let raw: Option<String> = db
            .query_row(
                "SELECT state_json FROM gmail_sync WHERE account_id = ?1 LIMIT 1",
                params![account_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        if let Some(txt) = raw {
            if let Ok(map) = serde_json::from_str::<BTreeMap<String, GmailFolderSyncState>>(&txt) {
                if let Some(state) = map.get(folder_path) {
                    return state.clone();
                }
            }
        }
    }
    GmailFolderSyncState::default()
}

pub fn save_gmail_folder_sync_state(
    db: &Connection,
    account_id: &str,
    folder_path: &str,
    state: &GmailFolderSyncState,
    now: i64,
) -> Result<(), Value> {
    if !table_exists(db, "gmail_sync") {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS gmail_sync (
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                state_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, folder_path)
            )",
        )
        .map_err(|_| fail("storage", "Could not initialize Gmail sync state table."))?;
    }
    let cols = table_columns(db, "gmail_sync");
    if cols.contains("folder_path") && cols.contains("state_json") {
        let encoded = serde_json::to_string(state)
            .map_err(|_| fail("storage", "Could not serialize Gmail sync state."))?;
        db.execute(
            "INSERT INTO gmail_sync (account_id, folder_path, state_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, folder_path) DO UPDATE SET
                state_json = excluded.state_json,
                updated_at = excluded.updated_at",
            params![account_id, folder_path, encoded, now],
        )
        .map_err(|_| fail("storage", "Could not save Gmail folder sync state."))?;
        Ok(())
    } else if cols.contains("state_json") {
        let existing: Option<String> = db
            .query_row(
                "SELECT state_json FROM gmail_sync WHERE account_id = ?1 LIMIT 1",
                params![account_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| fail("storage", "Could not read Gmail folder sync state."))?;
        let mut map: BTreeMap<String, GmailFolderSyncState> = existing
            .as_deref()
            .and_then(|txt| serde_json::from_str(txt).ok())
            .unwrap_or_default();
        map.insert(folder_path.to_owned(), state.clone());
        let encoded = serde_json::to_string(&map)
            .map_err(|_| fail("storage", "Could not serialize Gmail sync state."))?;
        db.execute(
            "INSERT OR REPLACE INTO gmail_sync (account_id, state_json) VALUES (?1, ?2)",
            params![account_id, encoded],
        )
        .map_err(|_| fail("storage", "Could not save Gmail folder sync state."))?;
        Ok(())
    } else {
        Err(fail(
            "storage",
            "Gmail sync state table is missing required columns.",
        ))
    }
}

pub fn is_folder_initial_sync_done(db: &Connection, account_id: &str, folder_path: &str) -> bool {
    if account_id.is_empty() || folder_path.is_empty() {
        return true;
    }
    let is_gmail = account_by_id(db, account_id).is_some_and(|a| a.mail_transport == "gmail_api");
    if is_gmail {
        if table_exists(db, "gmail_sync") {
            let st = load_gmail_folder_sync_state(db, account_id, folder_path);
            if st.has_stored_horizon && !st.initial_sync_done {
                return false;
            }
        }
        return true;
    }
    if table_exists(db, "folders") {
        let fcols = table_columns(db, "folders");
        if fcols.contains("initial_sync_done") {
            if let Ok(Some(done)) = db
                .query_row(
                    "SELECT COALESCE(initial_sync_done, 1) FROM folders WHERE account_id = ?1 AND path = ?2 LIMIT 1",
                    params![account_id, folder_path],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
            {
                return done != 0;
            }
        }
    }
    true
}

#[derive(Debug, Clone)]
pub struct SyncedMessage<'a> {
    pub id: &'a str,
    pub account_id: &'a str,
    pub folder_path: &'a str,
    pub uid: i64,
    pub uid_validity: i64,
    pub thread_id: &'a str,
    pub rfc_message_id: Option<&'a str>,
    pub in_reply_to: Option<&'a str>,
    pub subject: &'a str,
    pub snippet: &'a str,
    pub from_addr: &'a str,
    pub from_address: &'a str,
    pub from_display_name: &'a str,
    pub to_json: &'a str,
    pub cc_json: &'a str,
    pub recipient_headers_json: &'a str,
    pub date_iso: &'a str,
    pub list_sort_ts: i64,
    pub unread: bool,
    pub is_draft: bool,
    pub text_body: Option<&'a str>,
    pub html_body: Option<&'a str>,
    pub has_attachments: bool,
    pub attachments_json: Option<&'a str>,
    pub body_complete: bool,
    pub gmail_id: Option<&'a str>,
    pub list_unsubscribe_json: Option<&'a str>,
}

fn normalized_recipient_headers_json(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "{\"replyTo\":[]}"
    } else {
        trimmed
    }
}

fn prepare_and_run_upsert<'a>(
    conn: &Connection,
    sql: &str,
    msg: &SyncedMessage<'a>,
    mcols: &HashSet<String>,
) -> rusqlite::Result<usize> {
    let att_json = msg.attachments_json.unwrap_or("[]");
    let cc_json = if msg.cc_json.trim().is_empty() {
        "[]"
    } else {
        msg.cc_json
    };
    let rh_json = normalized_recipient_headers_json(msg.recipient_headers_json);
    let has_body = i64::from(
        msg.text_body.is_some_and(|s| !s.is_empty())
            || msg.html_body.is_some_and(|s| !s.is_empty()),
    );
    let mut values: Vec<rusqlite::types::Value> = vec![
        msg.id.to_owned().into(),
        msg.account_id.to_owned().into(),
        msg.folder_path.to_owned().into(),
        msg.uid.into(),
        msg.uid_validity.into(),
        msg.thread_id.to_owned().into(),
        msg.rfc_message_id.map(str::to_owned).into(),
        msg.subject.to_owned().into(),
        msg.snippet.to_owned().into(),
        msg.from_addr.to_owned().into(),
        msg.to_json.to_owned().into(),
        msg.date_iso.to_owned().into(),
        msg.list_sort_ts.into(),
        i64::from(msg.unread).into(),
        msg.text_body.map(str::to_owned).into(),
    ];
    if mcols.contains("from_address") {
        values.push(msg.from_address.to_owned().into());
    }
    if mcols.contains("from_display_name") {
        values.push(msg.from_display_name.to_owned().into());
    }
    if mcols.contains("cc_json") {
        values.push(cc_json.to_owned().into());
    }
    if mcols.contains("in_reply_to") {
        values.push(msg.in_reply_to.map(str::to_owned).into());
    }
    if mcols.contains("recipient_headers_json") {
        values.push(rh_json.to_owned().into());
    }
    if mcols.contains("is_draft") {
        values.push(i64::from(msg.is_draft).into());
    }
    if mcols.contains("html_body") {
        values.push(msg.html_body.map(str::to_owned).into());
    }
    if mcols.contains("has_attachments") {
        values.push(i64::from(msg.has_attachments).into());
    }
    if mcols.contains("attachments_json") {
        values.push(att_json.to_owned().into());
    }
    if mcols.contains("body_complete") {
        values.push(i64::from(msg.body_complete).into());
    }
    if mcols.contains("has_body") {
        values.push(has_body.into());
    }
    if mcols.contains("gmail_id") {
        values.push(msg.gmail_id.map(str::to_owned).into());
    }
    if mcols.contains("list_unsubscribe_json") {
        values.push(msg.list_unsubscribe_json.map(str::to_owned).into());
    }
    let mut stmt = conn.prepare_cached(sql)?;
    stmt.execute(rusqlite::params_from_iter(values))
}

fn build_has_attachments_update_sql(
    existing_prefix: &str,
    incoming_expr: &str,
    preserve_guard: Option<&str>,
) -> String {
    let guard_clause = preserve_guard
        .map(|g| format!("WHEN {g} THEN COALESCE({existing_prefix}has_attachments, 0) "))
        .unwrap_or_default();
    format!(
        "has_attachments = CASE {guard_clause}WHEN {incoming_expr} != 0 THEN 1 ELSE COALESCE({existing_prefix}has_attachments, 0) END"
    )
}

fn build_attachments_json_update_sql(
    existing_prefix: &str,
    incoming_expr: &str,
    preserve_guard: Option<&str>,
) -> String {
    let guard_clause = preserve_guard
        .map(|g| format!("WHEN {g} THEN COALESCE({existing_prefix}attachments_json, '[]') "))
        .unwrap_or_default();
    format!(
        "attachments_json = CASE {guard_clause}WHEN {incoming_expr} != '[]' AND {incoming_expr} != '' THEN {incoming_expr} ELSE COALESCE({existing_prefix}attachments_json, '[]') END"
    )
}

fn build_compact_upsert_synced_sql(mcols: &HashSet<String>) -> String {
    let mut cols = vec![
        "id",
        "account_id",
        "folder_path",
        "uid",
        "uid_validity",
        "thread_id",
        "rfc_message_id",
        "subject",
        "snippet",
        "from_addr",
        "to_json",
        "date_iso",
        "list_sort_ts",
        "unread",
        "text_body",
    ];
    for opt in [
        "from_address",
        "from_display_name",
        "cc_json",
        "in_reply_to",
        "recipient_headers_json",
        "is_draft",
        "html_body",
        "has_attachments",
        "attachments_json",
        "body_complete",
        "has_body",
        "gmail_id",
        "list_unsubscribe_json",
    ] {
        if mcols.contains(opt) {
            cols.push(opt);
        }
    }
    let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
    let has_complete = mcols.contains("body_complete");
    let mut updates = vec![
        "account_id = excluded.account_id".to_owned(),
        "folder_path = excluded.folder_path".to_owned(),
        "uid = excluded.uid".to_owned(),
        "uid_validity = excluded.uid_validity".to_owned(),
        "thread_id = excluded.thread_id".to_owned(),
        "rfc_message_id = COALESCE(excluded.rfc_message_id, messages.rfc_message_id)".to_owned(),
        "subject = excluded.subject".to_owned(),
        "snippet = CASE WHEN excluded.snippet != '' THEN excluded.snippet ELSE messages.snippet END"
            .to_owned(),
        "from_addr = excluded.from_addr".to_owned(),
        "to_json = excluded.to_json".to_owned(),
        "date_iso = excluded.date_iso".to_owned(),
        "list_sort_ts = excluded.list_sort_ts".to_owned(),
        "unread = excluded.unread".to_owned(),
        if has_complete {
            "text_body = CASE WHEN COALESCE(messages.body_complete, 0) = 1 AND COALESCE(messages.text_body, '') != '' THEN messages.text_body ELSE COALESCE(NULLIF(excluded.text_body, ''), messages.text_body) END".to_owned()
        } else {
            "text_body = COALESCE(NULLIF(excluded.text_body, ''), messages.text_body)".to_owned()
        },
    ];
    if mcols.contains("from_address") {
        updates.push("from_address = excluded.from_address".to_owned());
    }
    if mcols.contains("from_display_name") {
        updates.push("from_display_name = excluded.from_display_name".to_owned());
    }
    if mcols.contains("cc_json") {
        updates.push("cc_json = excluded.cc_json".to_owned());
    }
    if mcols.contains("in_reply_to") {
        updates
            .push("in_reply_to = COALESCE(excluded.in_reply_to, messages.in_reply_to)".to_owned());
    }
    if mcols.contains("recipient_headers_json") {
        updates.push(
            "recipient_headers_json = COALESCE(NULLIF(excluded.recipient_headers_json, ''), messages.recipient_headers_json)".to_owned(),
        );
    }
    if mcols.contains("is_draft") {
        updates.push("is_draft = excluded.is_draft".to_owned());
    }
    if mcols.contains("html_body") {
        updates.push(if has_complete {
            "html_body = CASE WHEN COALESCE(messages.body_complete, 0) = 1 AND COALESCE(messages.html_body, '') != '' THEN messages.html_body ELSE COALESCE(excluded.html_body, messages.html_body) END".to_owned()
        } else {
            "html_body = COALESCE(excluded.html_body, messages.html_body)".to_owned()
        });
    }
    let preserve_complete_attachments_guard = if has_complete {
        if mcols.contains("is_draft") {
            Some("COALESCE(messages.is_draft, 0) = 0 AND COALESCE(messages.body_complete, 0) = 1 AND COALESCE(excluded.body_complete, 0) = 0")
        } else {
            Some("COALESCE(messages.body_complete, 0) = 1 AND COALESCE(excluded.body_complete, 0) = 0")
        }
    } else {
        None
    };
    if mcols.contains("has_attachments") {
        updates.push(build_has_attachments_update_sql(
            "messages.",
            "excluded.has_attachments",
            preserve_complete_attachments_guard,
        ));
    }
    if mcols.contains("attachments_json") {
        updates.push(build_attachments_json_update_sql(
            "messages.",
            "excluded.attachments_json",
            preserve_complete_attachments_guard,
        ));
    }
    if has_complete {
        updates.push(
            "body_complete = CASE WHEN COALESCE(messages.body_complete, 0) = 1 THEN 1 ELSE excluded.body_complete END".to_owned(),
        );
    }
    if mcols.contains("has_body") {
        updates.push(
            "has_body = CASE WHEN COALESCE(messages.has_body, 0) != 0 THEN 1 ELSE excluded.has_body END".to_owned(),
        );
    }
    if mcols.contains("gmail_id") {
        updates.push("gmail_id = COALESCE(excluded.gmail_id, messages.gmail_id)".to_owned());
    }
    if mcols.contains("list_unsubscribe_json") {
        updates.push(
            "list_unsubscribe_json = COALESCE(excluded.list_unsubscribe_json, messages.list_unsubscribe_json)"
                .to_owned(),
        );
    }
    if mcols.contains("body_retry_blocked") {
        let identity_changed = if mcols.contains("gmail_id") {
            "((excluded.gmail_id IS NOT NULL AND trim(excluded.gmail_id) != '' AND COALESCE(messages.gmail_id, '') != excluded.gmail_id) OR ((excluded.gmail_id IS NULL OR trim(excluded.gmail_id) = '') AND (COALESCE(messages.uid, 0) != excluded.uid OR COALESCE(messages.uid_validity, 0) != excluded.uid_validity)))"
        } else {
            "(COALESCE(messages.uid, 0) != excluded.uid OR COALESCE(messages.uid_validity, 0) != excluded.uid_validity)"
        };
        updates.push(format!(
            "body_retry_blocked = CASE WHEN {identity_changed} THEN 0 ELSE COALESCE(messages.body_retry_blocked, 0) END"
        ));
        if mcols.contains("body_warning") {
            updates.push(format!(
                "body_warning = CASE WHEN {identity_changed} THEN '' ELSE messages.body_warning END"
            ));
        }
    }
    let pending_guard = if mcols.contains("draft_pending") {
        " WHERE COALESCE(messages.draft_pending, 0) = 0"
    } else {
        ""
    };
    format!(
        "INSERT INTO messages ({}) VALUES ({}) ON CONFLICT(id) DO UPDATE SET {}{}",
        cols.join(", "),
        placeholders.join(", "),
        updates.join(", "),
        pending_guard,
    )
}

pub fn upsert_synced_message(db: &Connection, msg: &SyncedMessage<'_>) -> Result<(), Value> {
    if !table_exists(db, "messages") {
        return Ok(());
    }
    let mcols = table_columns(db, "messages");
    let sql = build_compact_upsert_synced_sql(&mcols);
    prepare_and_run_upsert(db, &sql, msg, &mcols)
        .map_err(|_| fail("mail_db", "Could not persist synced message."))?;
    Ok(())
}

/// Persists a batch of synced messages in bounded SQLite micro-batches
/// (<= 64 rows or <= 35 ms per commit, yielding between commits) so background
/// folder sync does not starve foreground read/delete transactions.
pub fn upsert_synced_messages_batch(
    db: &mut Connection,
    msgs: &[SyncedMessage<'_>],
) -> Result<usize, Value> {
    let (written, _) = upsert_synced_messages_batch_with_limits(
        db,
        msgs,
        SYNC_WRITE_MICRO_BATCH_MAX_ITEMS,
        SYNC_WRITE_MICRO_BATCH_BUDGET,
    )?;
    Ok(written)
}

pub(crate) fn upsert_synced_messages_batch_with_limits(
    db: &mut Connection,
    msgs: &[SyncedMessage<'_>],
    max_items: usize,
    max_duration: Duration,
) -> Result<(usize, usize), Value> {
    if msgs.is_empty() || !table_exists(db, "messages") {
        return Ok((0, 0));
    }
    let mcols = table_columns(db, "messages");
    let sql = build_compact_upsert_synced_sql(&mcols);
    let mut tx_count = 0usize;
    let mut idx = 0usize;
    while idx < msgs.len() {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| fail("mail_db", "Could not start sync transaction."))?;
        let batch_started = Instant::now();
        let mut in_tx = 0usize;
        while idx < msgs.len() {
            prepare_and_run_upsert(&tx, &sql, &msgs[idx], &mcols)
                .map_err(|_| fail("mail_db", "Could not persist synced message."))?;
            idx += 1;
            in_tx += 1;
            if idx < msgs.len()
                && should_flush_sync_micro_batch(in_tx, batch_started, max_items, max_duration)
            {
                break;
            }
        }
        tx.commit()
            .map_err(|_| fail("mail_db", "Could not commit sync transaction."))?;
        tx_count += 1;
        if idx < msgs.len() {
            yield_after_sync_micro_batch();
        }
    }
    Ok((msgs.len(), tx_count))
}

pub fn set_folder_provider_id(
    db: &Connection,
    account_id: &str,
    folder_path: &str,
    provider_id: &str,
) {
    if provider_id.trim().is_empty() || !table_exists(db, "folders") {
        return;
    }
    let fcols = table_columns(db, "folders");
    if !fcols.contains("provider_id") {
        return;
    }
    let _ = db.execute(
        "UPDATE folders SET provider_id = ?1 WHERE account_id = ?2 AND path = ?3 AND (provider_id IS NULL OR trim(provider_id) = '')",
        params![provider_id, account_id, folder_path],
    );
}

#[derive(Debug, Default)]
pub struct PendingMailActionGuards {
    pub protected_read_ids: HashSet<String>,
    pub protected_star_ids: HashSet<String>,
    pub protected_move_ids: HashSet<String>,
    pub protected_label_gmail_ids: HashSet<String>,
    pub protected_move_gmail_ids: HashSet<String>,
    pub suppressed_source_gids: HashSet<String>,
    pub suppressed_source_uids: HashSet<(i64, i64)>,
}

impl PendingMailActionGuards {
    pub fn is_suppressed_imap_source(&self, uid: i64, uid_validity: i64) -> bool {
        if uid <= 0 {
            return false;
        }
        self.suppressed_source_uids.contains(&(uid, uid_validity))
            || self.suppressed_source_uids.contains(&(uid, 0))
    }
}

pub fn load_pending_action_guards(
    db: &Connection,
    account_id: &str,
    folder_id: &str,
) -> PendingMailActionGuards {
    let mut guards = PendingMailActionGuards::default();
    if !table_exists(db, "mail_actions") {
        return guards;
    }
    let has_gmail_id =
        table_exists(db, "messages") && table_columns(db, "messages").contains("gmail_id");
    let sql = if has_gmail_id {
        "SELECT ma.message_id, ma.intent_json, ma.source_json, COALESCE(m.gmail_id, '')
         FROM mail_actions ma
         LEFT JOIN messages m ON m.id = ma.message_id
         WHERE ma.account_id = ?1 AND ma.phase IN ('accepted', 'publishing') AND ma.phase <> 'closed'"
    } else {
        "SELECT ma.message_id, ma.intent_json, ma.source_json, ''
         FROM mail_actions ma
         WHERE ma.account_id = ?1 AND ma.phase IN ('accepted', 'publishing') AND ma.phase <> 'closed'"
    };
    let Ok(mut stmt) = db.prepare_cached(sql) else {
        return guards;
    };
    let Ok(rows) = stmt.query_map([account_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    }) else {
        return guards;
    };
    for (msg_id, intent_raw, source_raw, gmail_id) in rows.flatten() {
        let intent: Value = serde_json::from_str(&intent_raw).unwrap_or(Value::Null);
        let source: Value = serde_json::from_str(&source_raw).unwrap_or(Value::Null);
        let kind = intent.get("kind").and_then(Value::as_str).unwrap_or("");
        if !gmail_id.is_empty() {
            guards.protected_label_gmail_ids.insert(gmail_id.clone());
        }
        match kind {
            "read" => {
                guards.protected_read_ids.insert(msg_id);
            }
            "star" => {
                guards.protected_star_ids.insert(msg_id);
            }
            "remove" | "undo" => {
                guards.protected_move_ids.insert(msg_id);
                if !gmail_id.is_empty() {
                    guards.protected_move_gmail_ids.insert(gmail_id.clone());
                }
                if source.get("folderPath").and_then(Value::as_str) == Some(folder_id) {
                    let uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
                    let uv = source
                        .get("uidValidity")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if uid > 0 {
                        guards.suppressed_source_uids.insert((uid, uv));
                    }
                    if !gmail_id.is_empty() {
                        guards.suppressed_source_gids.insert(gmail_id);
                    }
                }
            }
            _ => {}
        }
    }
    guards
}

pub(crate) fn delete_matching_ids_unless_protected(
    tx: &Connection,
    select_sql: &str,
    params_slice: &[&dyn rusqlite::ToSql],
    protected_ids: &HashSet<String>,
) -> bool {
    let Ok(mut stmt) = tx.prepare_cached(select_sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params_slice, |r| r.get::<_, String>(0)) else {
        return false;
    };
    let mut all_removed = true;
    let ids: Vec<String> = rows
        .filter_map(|row| match row {
            Ok(id) if !protected_ids.contains(&id) => Some(id),
            _ => {
                all_removed = false;
                None
            }
        })
        .collect();
    let Ok(mut delete) = tx.prepare_cached("DELETE FROM messages WHERE id = ?1") else {
        return false;
    };
    for id in ids {
        all_removed &= matches!(delete.execute([id]), Ok(1));
    }
    all_removed
}

struct GmailActionCandidate {
    action_id: String,
    gmail_id: String,
    src_folder: String,
}

fn load_unreconciled_gmail_candidates(
    conn: &Connection,
    account_id: &str,
) -> Vec<GmailActionCandidate> {
    if !table_exists(conn, "mail_actions") {
        return Vec::new();
    }
    let cols = table_columns(conn, "mail_actions");
    if !cols.contains("receipt") {
        return Vec::new();
    }
    let has_source = cols.contains("source_json");
    let has_reconciled = cols.contains("reconciled_at");
    let has_msg_gid =
        table_exists(conn, "messages") && table_columns(conn, "messages").contains("gmail_id");
    let source_expr = if has_source {
        "COALESCE(ma.source_json, '{}')"
    } else {
        "'{}'"
    };
    let rec_filter = if has_reconciled {
        "AND COALESCE(ma.reconciled_at, 0) = 0"
    } else {
        ""
    };
    let sql = if has_msg_gid {
        format!(
            "SELECT ma.id, {source_expr}, COALESCE(m.gmail_id, ''), COALESCE(m.folder_path, '')
             FROM mail_actions ma
             LEFT JOIN messages m ON m.id = ma.message_id
             WHERE ma.account_id = ?1 AND ma.phase = 'closed' AND ma.receipt IN ('unknown', 'superseded') {rec_filter}"
        )
    } else {
        format!(
            "SELECT ma.id, {source_expr}, '', ''
             FROM mail_actions ma
             WHERE ma.account_id = ?1 AND ma.phase = 'closed' AND ma.receipt IN ('unknown', 'superseded') {rec_filter}"
        )
    };
    let Ok(mut stmt) = conn.prepare_cached(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([account_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    }) else {
        return Vec::new();
    };
    rows.flatten()
        .map(|(action_id, src_raw, msg_gid, msg_fp)| {
            let src: Value = serde_json::from_str(&src_raw).unwrap_or(Value::Null);
            let gmail_id = src
                .get("gmailId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&msg_gid)
                .to_owned();
            let src_folder = src
                .get("folderPath")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&msg_fp)
                .to_owned();
            GmailActionCandidate {
                action_id,
                gmail_id,
                src_folder,
            }
        })
        .collect()
}

pub(crate) fn load_unreconciled_gmail_probe_gids(
    db: &Connection,
    account_id: &str,
    folder_id: &str,
) -> Vec<String> {
    if !table_exists(db, "mail_actions") {
        return Vec::new();
    }
    let cols = table_columns(db, "mail_actions");
    if !cols.contains("receipt") {
        return Vec::new();
    }
    let has_source = cols.contains("source_json");
    let has_reconciled = cols.contains("reconciled_at");
    let has_msg_gid =
        table_exists(db, "messages") && table_columns(db, "messages").contains("gmail_id");
    let source_expr = if has_source {
        "COALESCE(ma.source_json, '{}')"
    } else {
        "'{}'"
    };
    let rec_filter = if has_reconciled {
        "AND COALESCE(ma.reconciled_at, 0) = 0"
    } else {
        ""
    };
    let sql = if has_msg_gid {
        format!(
            "SELECT {source_expr}, COALESCE(ma.intent_json, '{{}}'), COALESCE(m.gmail_id, ''), COALESCE(m.folder_path, '')
             FROM mail_actions ma
             LEFT JOIN messages m ON m.id = ma.message_id
             WHERE ma.account_id = ?1 AND ma.phase = 'closed' AND ma.receipt IN ('unknown', 'superseded') {rec_filter}"
        )
    } else {
        format!(
            "SELECT {source_expr}, COALESCE(ma.intent_json, '{{}}'), '', ''
             FROM mail_actions ma
             WHERE ma.account_id = ?1 AND ma.phase = 'closed' AND ma.receipt IN ('unknown', 'superseded') {rec_filter}"
        )
    };
    let Ok(mut stmt) = db.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([account_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut gids = Vec::new();
    for (src_raw, intent_raw, msg_gid, msg_fp) in rows.flatten() {
        let src: Value = serde_json::from_str(&src_raw).unwrap_or(Value::Null);
        let intent: Value = serde_json::from_str(&intent_raw).unwrap_or(Value::Null);
        let gid = src
            .get("gmailId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&msg_gid);
        if gid.is_empty() {
            continue;
        }
        let src_folder = src.get("folderPath").and_then(Value::as_str).unwrap_or("");
        let dest_folder = intent
            .get("destPath")
            .or_else(|| intent.get("restore").and_then(|r| r.get("folderPath")))
            .and_then(Value::as_str)
            .unwrap_or("");
        let relevant = src_folder == folder_id
            || dest_folder == folder_id
            || msg_fp == folder_id
            || src_folder.is_empty();
        if relevant && seen.insert(gid.to_owned()) {
            gids.push(gid.to_owned());
        }
    }
    gids
}

#[allow(clippy::too_many_arguments)]
pub fn reconcile_gmail_folder_sync(
    db: &mut Connection,
    account_id: &str,
    folder_id: &str,
    label_id: &str,
    is_all_mail: bool,
    complete_list: bool,
    listed_gids: &HashSet<String>,
    excluded_gids: &[String],
    label_updates: &[(String, String)],
    msgs: &[SyncedMessage<'_>],
) -> Result<(), Value> {
    reconcile_gmail_folder_page(
        db,
        account_id,
        folder_id,
        label_id,
        is_all_mail,
        complete_list,
        listed_gids,
        excluded_gids,
        label_updates,
        msgs,
        &mut None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_gmail_folder_page(
    db: &mut Connection,
    account_id: &str,
    folder_id: &str,
    label_id: &str,
    is_all_mail: bool,
    complete_list: bool,
    listed_gids: &HashSet<String>,
    excluded_gids: &[String],
    label_updates: &[(String, String)],
    msgs: &[SyncedMessage<'_>],
    pruned_data_version: &mut Option<i64>,
) -> Result<(), Value> {
    let _ = reconcile_gmail_folder_page_with_limits(
        db,
        account_id,
        folder_id,
        label_id,
        is_all_mail,
        complete_list,
        listed_gids,
        excluded_gids,
        label_updates,
        msgs,
        pruned_data_version,
        SYNC_WRITE_MICRO_BATCH_MAX_ITEMS,
        SYNC_WRITE_MICRO_BATCH_BUDGET,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_gmail_folder_page_with_limits(
    db: &mut Connection,
    account_id: &str,
    folder_id: &str,
    label_id: &str,
    is_all_mail: bool,
    complete_list: bool,
    listed_gids: &HashSet<String>,
    excluded_gids: &[String],
    label_updates: &[(String, String)],
    msgs: &[SyncedMessage<'_>],
    pruned_data_version: &mut Option<i64>,
    max_items: usize,
    max_duration: Duration,
) -> Result<usize, Value> {
    if !table_exists(db, "messages") {
        return Ok(0);
    }
    ensure_messages_sync_columns(db);
    ensure_mail_actions_reconciled_column(db);
    let mcols = table_columns(db, "messages");
    let has_gmail_id = mcols.contains("gmail_id");
    let has_pending = mcols.contains("draft_pending");
    let extended = has_gmail_id && mcols.contains("body_complete");
    let has_gmail_messages = table_exists(db, "gmail_messages");
    let gcols = if has_gmail_messages {
        table_columns(db, "gmail_messages")
    } else {
        HashSet::new()
    };

    let mut tx_count = 0usize;
    let mut tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| fail("mail_db", "Could not start Gmail sync transaction."))?;
    let mut batch_started = Instant::now();
    let mut ops_in_tx = 0usize;
    let mut prune_verified = false;
    let mut guards = load_pending_action_guards(&tx, account_id, folder_id);
    let action_candidates = load_unreconciled_gmail_candidates(&tx, account_id);

    if has_gmail_messages && !label_updates.is_empty() {
        let has_local_uid = gcols.contains("local_uid");
        if has_local_uid {
            let _ = tx.execute(
                "CREATE INDEX IF NOT EXISTS idx_gmail_messages_account_local_uid
                 ON gmail_messages(account_id, local_uid)",
                [],
            );
        }
        let mut max_uid = None;
        let insert_sql = if has_local_uid {
            "INSERT INTO gmail_messages (account_id, provider_id, labels_json, local_uid) VALUES (?1, ?2, ?3, ?4)"
        } else {
            "INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES (?1, ?2, ?3)"
        };
        for (idx, (gid, labels_json)) in label_updates.iter().enumerate() {
            if guards.protected_label_gmail_ids.contains(gid) {
                continue;
            }
            let updated = tx
                .prepare_cached(
                    "UPDATE gmail_messages SET labels_json = ?3 WHERE account_id = ?1 AND provider_id = ?2",
                )
                .ok()
                .and_then(|mut stmt| stmt.execute(params![account_id, gid, labels_json]).ok())
                .unwrap_or(0);
            if updated == 0 {
                if let Ok(mut stmt) = tx.prepare_cached(insert_sql) {
                    if has_local_uid {
                        let max = max_uid.get_or_insert_with(|| {
                            tx.query_row(
                                "SELECT COALESCE(MAX(local_uid), 0) FROM gmail_messages WHERE account_id = ?1",
                                [account_id],
                                |r| r.get::<_, i64>(0),
                            )
                            .unwrap_or(0)
                        });
                        let next_uid = max.checked_add(1).unwrap_or(1);
                        if matches!(
                            stmt.execute(params![account_id, gid, labels_json, next_uid]),
                            Ok(1)
                        ) {
                            *max = (*max).max(next_uid);
                        }
                    } else {
                        let _ = stmt.execute(params![account_id, gid, labels_json]);
                    }
                }
            }
            ops_in_tx += 1;
            let has_more = idx + 1 < label_updates.len() || !msgs.is_empty();
            if has_more
                && should_flush_sync_micro_batch(ops_in_tx, batch_started, max_items, max_duration)
            {
                *pruned_data_version = None;
                tx.commit()
                    .map_err(|_| fail("mail_db", "Could not commit Gmail sync transaction."))?;
                tx_count += 1;
                yield_after_sync_micro_batch();
                tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|_| fail("mail_db", "Could not start Gmail sync transaction."))?;
                batch_started = Instant::now();
                ops_in_tx = 0;
                max_uid = None;
                guards = load_pending_action_guards(&tx, account_id, folder_id);
            }
        }
    }

    let insert_sql = build_compact_upsert_synced_sql(&mcols);
    for (idx, msg) in msgs.iter().enumerate() {
        let gid = msg.gmail_id.unwrap_or(msg.id);
        if guards.suppressed_source_gids.contains(gid) {
            continue;
        }
        let existing_rows: Vec<(String, i64)> = if has_gmail_id {
            let pending_expr = if has_pending {
                "COALESCE(draft_pending, 0)"
            } else {
                "0"
            };
            let query = format!(
                "SELECT id, {pending_expr} FROM messages
                 WHERE account_id = ?1 AND folder_path = ?2 AND gmail_id = ?3
                 ORDER BY rowid ASC"
            );
            let mut stmt = tx
                .prepare_cached(&query)
                .map_err(|_| fail("mail_db", "Could not query existing synced rows."))?;
            let found: Vec<(String, i64)> = stmt
                .query_map(params![account_id, folder_id, gid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(|_| fail("mail_db", "Could not query existing synced rows."))?
                .filter_map(Result::ok)
                .collect();
            found
        } else {
            Vec::new()
        };

        if let Some((kept_id, pending)) = existing_rows.first() {
            for (dup_id, dup_pending) in existing_rows.iter().skip(1) {
                if *dup_pending == 0 && !guards.protected_move_ids.contains(dup_id) {
                    if let Ok(mut del) = tx.prepare_cached("DELETE FROM messages WHERE id = ?1") {
                        let _ = del.execute([dup_id]);
                    }
                }
            }
            if *pending != 0 {
                continue;
            }
            let keep_unread = guards.protected_read_ids.contains(kept_id);
            if extended {
                let mut sets = vec![
                    "uid = ?1".to_owned(),
                    "uid_validity = ?2".to_owned(),
                    "thread_id = ?3".to_owned(),
                    "rfc_message_id = COALESCE(?4, rfc_message_id)".to_owned(),
                    "subject = ?5".to_owned(),
                    "snippet = ?6".to_owned(),
                    "from_addr = ?7".to_owned(),
                    "from_address = ?8".to_owned(),
                    "from_display_name = ?9".to_owned(),
                    "to_json = ?10".to_owned(),
                    "date_iso = ?11".to_owned(),
                    "list_sort_ts = ?12".to_owned(),
                    "unread = CASE WHEN ?17 != 0 THEN unread ELSE ?13 END".to_owned(),
                    "text_body = CASE WHEN COALESCE(body_complete, 0) = 1 AND COALESCE(text_body, '') != '' THEN text_body ELSE COALESCE(NULLIF(text_body, ''), ?14) END".to_owned(),
                    "gmail_id = ?15".to_owned(),
                ];
                let mut vals: Vec<rusqlite::types::Value> = vec![
                    msg.uid.into(),
                    msg.uid_validity.into(),
                    msg.thread_id.to_owned().into(),
                    msg.rfc_message_id.map(str::to_owned).into(),
                    msg.subject.to_owned().into(),
                    msg.snippet.to_owned().into(),
                    msg.from_addr.to_owned().into(),
                    msg.from_address.to_owned().into(),
                    msg.from_display_name.to_owned().into(),
                    msg.to_json.to_owned().into(),
                    msg.date_iso.to_owned().into(),
                    msg.list_sort_ts.into(),
                    i64::from(msg.unread).into(),
                    msg.text_body.map(str::to_owned).into(),
                    msg.gmail_id.map(str::to_owned).into(),
                    kept_id.to_owned().into(),
                    i64::from(keep_unread).into(),
                ];
                if mcols.contains("cc_json") {
                    let p = vals.len() + 1;
                    sets.push(format!("cc_json = ?{p}"));
                    let cc_val = if msg.cc_json.trim().is_empty() {
                        "[]"
                    } else {
                        msg.cc_json
                    };
                    vals.push(cc_val.to_owned().into());
                }
                if mcols.contains("in_reply_to") {
                    let p = vals.len() + 1;
                    sets.push(format!("in_reply_to = COALESCE(?{p}, in_reply_to)"));
                    vals.push(msg.in_reply_to.map(str::to_owned).into());
                }
                if mcols.contains("recipient_headers_json") {
                    let p = vals.len() + 1;
                    sets.push(format!("recipient_headers_json = ?{p}"));
                    vals.push(
                        normalized_recipient_headers_json(msg.recipient_headers_json)
                            .to_owned()
                            .into(),
                    );
                }
                if mcols.contains("is_draft") {
                    let p = vals.len() + 1;
                    sets.push(format!("is_draft = ?{p}"));
                    vals.push(i64::from(msg.is_draft).into());
                }
                if mcols.contains("html_body") {
                    let p = vals.len() + 1;
                    sets.push(format!(
                        "html_body = CASE WHEN COALESCE(body_complete, 0) = 1 AND COALESCE(html_body, '') != '' THEN html_body ELSE COALESCE(?{p}, html_body) END"
                    ));
                    vals.push(msg.html_body.map(str::to_owned).into());
                }
                if mcols.contains("body_complete") {
                    let p = vals.len() + 1;
                    sets.push(format!(
                        "body_complete = CASE WHEN COALESCE(body_complete, 0) = 1 THEN 1 ELSE ?{p} END"
                    ));
                    vals.push(i64::from(msg.body_complete).into());
                }
                let preserve_complete_attachments_guard = if !msg.body_complete {
                    if mcols.contains("is_draft") {
                        Some("COALESCE(is_draft, 0) = 0 AND COALESCE(body_complete, 0) = 1")
                    } else {
                        Some("COALESCE(body_complete, 0) = 1")
                    }
                } else {
                    None
                };
                if mcols.contains("has_attachments") {
                    let p = vals.len() + 1;
                    let expr = format!("?{p}");
                    sets.push(build_has_attachments_update_sql(
                        "",
                        &expr,
                        preserve_complete_attachments_guard,
                    ));
                    vals.push(i64::from(msg.has_attachments).into());
                }
                if mcols.contains("attachments_json") {
                    let p = vals.len() + 1;
                    let expr = format!("?{p}");
                    sets.push(build_attachments_json_update_sql(
                        "",
                        &expr,
                        preserve_complete_attachments_guard,
                    ));
                    vals.push(msg.attachments_json.unwrap_or("[]").to_owned().into());
                }
                if mcols.contains("list_unsubscribe_json") {
                    let p = vals.len() + 1;
                    sets.push(format!(
                        "list_unsubscribe_json = COALESCE(?{p}, list_unsubscribe_json)"
                    ));
                    vals.push(msg.list_unsubscribe_json.map(str::to_owned).into());
                }
                let update_sql = format!("UPDATE messages SET {} WHERE id = ?16", sets.join(", "));
                let mut stmt = tx
                    .prepare_cached(&update_sql)
                    .map_err(|_| fail("mail_db", "Could not update synced message."))?;
                stmt.execute(rusqlite::params_from_iter(vals))
                    .map_err(|_| fail("mail_db", "Could not update synced message."))?;
            } else {
                let mut owned_msg = msg.clone();
                owned_msg.id = kept_id;
                if keep_unread {
                    if let Ok(mut stmt) =
                        tx.prepare_cached("SELECT unread FROM messages WHERE id = ?1")
                    {
                        if let Ok(cur_unread) = stmt.query_row([kept_id], |r| r.get::<_, i64>(0)) {
                            owned_msg.unread = cur_unread != 0;
                        }
                    }
                }
                prepare_and_run_upsert(&tx, &insert_sql, &owned_msg, &mcols)
                    .map_err(|_| fail("mail_db", "Could not persist synced message."))?;
            }
        } else {
            if guards.protected_move_gmail_ids.contains(gid) {
                continue;
            }

            let candidate_primary = if folder_id == "INBOX" {
                format!("{account_id}:{gid}")
            } else {
                format!("{account_id}:{folder_id}:{gid}")
            };
            let mut chosen_id = candidate_primary.clone();
            let mut suffix = 1usize;
            while tx
                .prepare_cached("SELECT 1 FROM messages WHERE id = ?1 LIMIT 1")
                .ok()
                .and_then(|mut stmt| stmt.query_row([&chosen_id], |_| Ok(1)).optional().ok())
                .flatten()
                .is_some()
            {
                chosen_id = format!("{candidate_primary}:{suffix}");
                suffix += 1;
            }
            let mut owned_msg = msg.clone();
            owned_msg.id = &chosen_id;
            prepare_and_run_upsert(&tx, &insert_sql, &owned_msg, &mcols)
                .map_err(|_| fail("mail_db", "Could not persist synced message."))?;
        }
        ops_in_tx += 1;
        let has_more = idx + 1 < msgs.len();
        if has_more
            && should_flush_sync_micro_batch(ops_in_tx, batch_started, max_items, max_duration)
        {
            *pruned_data_version = None;
            tx.commit()
                .map_err(|_| fail("mail_db", "Could not commit Gmail sync transaction."))?;
            tx_count += 1;
            yield_after_sync_micro_batch();
            tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| fail("mail_db", "Could not start Gmail sync transaction."))?;
            batch_started = Instant::now();
            ops_in_tx = 0;
            guards = load_pending_action_guards(&tx, account_id, folder_id);
        }
    }

    if should_flush_sync_micro_batch(ops_in_tx, batch_started, max_items, max_duration) {
        *pruned_data_version = None;
        tx.commit()
            .map_err(|_| fail("mail_db", "Could not commit Gmail sync transaction."))?;
        tx_count += 1;
        yield_after_sync_micro_batch();
        tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| fail("mail_db", "Could not start Gmail sync transaction."))?;
        batch_started = Instant::now();
        ops_in_tx = 0;
        guards = load_pending_action_guards(&tx, account_id, folder_id);
    }

    let data_version = tx
        .query_row("PRAGMA main.data_version", [], |row| row.get::<_, i64>(0))
        .ok();

    if has_gmail_id {
        let not_pending = if has_pending {
            "COALESCE(draft_pending, 0) = 0"
        } else {
            "1 = 1"
        };
        for gid in excluded_gids {
            if guards.protected_move_gmail_ids.contains(gid) {
                continue;
            }
            let sel_sql = format!(
                "SELECT id FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND gmail_id = ?3 AND {not_pending}"
            );
            delete_matching_ids_unless_protected(
                &tx,
                &sel_sql,
                params![account_id, folder_id, gid],
                &guards.protected_move_ids,
            );
        }
        if complete_list {
            let stale_sql = format!(
                "SELECT id, gmail_id FROM messages
                 WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending}
                   AND gmail_id IS NOT NULL AND gmail_id != ''"
            );
            let stale_ids: Vec<String> = {
                let mut stmt = tx
                    .prepare_cached(&stale_sql)
                    .map_err(|_| fail("mail_db", "Could not scan stale synced rows."))?;
                let collected: Vec<String> = stmt
                    .query_map(params![account_id, folder_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|_| fail("mail_db", "Could not scan stale synced rows."))?
                    .filter_map(Result::ok)
                    .filter(|(id, gid)| {
                        !listed_gids.contains(gid) && !guards.protected_move_ids.contains(id)
                    })
                    .map(|(id, _)| id)
                    .collect();
                collected
            };
            for (idx, id) in stale_ids.iter().enumerate() {
                if !guards.protected_move_ids.contains(id) {
                    if let Ok(mut del) = tx.prepare_cached("DELETE FROM messages WHERE id = ?1") {
                        let _ = del.execute([id]);
                        ops_in_tx += 1;
                    }
                }
                if idx + 1 < stale_ids.len()
                    && should_flush_sync_micro_batch(
                        ops_in_tx,
                        batch_started,
                        max_items,
                        max_duration,
                    )
                {
                    *pruned_data_version = None;
                    tx.commit()
                        .map_err(|_| fail("mail_db", "Could not commit Gmail sync transaction."))?;
                    tx_count += 1;
                    yield_after_sync_micro_batch();
                    tx = db
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(|_| fail("mail_db", "Could not start Gmail sync transaction."))?;
                    batch_started = Instant::now();
                    ops_in_tx = 0;
                    guards = load_pending_action_guards(&tx, account_id, folder_id);
                }
            }
        }
        if has_gmail_messages {
            let membership = "EXISTS (SELECT 1 FROM json_each(gm.labels_json) WHERE value = ?3)";
            let trashed =
                "EXISTS (SELECT 1 FROM json_each(gm.labels_json) WHERE value IN ('TRASH', 'SPAM'))";
            let mismatch = if is_all_mail {
                format!("?3 IS NOT NULL AND {trashed}")
            } else if label_id == "TRASH" || label_id == "SPAM" {
                format!("NOT {membership}")
            } else {
                format!("NOT {membership} OR {trashed}")
            };
            // shortcut: whole-folder prune on a new connection or after another writer;
            // cross-run narrowing needs durable tracking of all writers.
            // Between pages on this connection, only Gmail checkpoints are written.
            let prune_data_version = tx
                .query_row("PRAGMA main.data_version", [], |row| row.get::<_, i64>(0))
                .ok();
            let incremental = prune_data_version.is_some()
                && prune_data_version == *pruned_data_version
                && prune_data_version == data_version;
            let prune_sql = |source, gid_filter| {
                format!(
                    "SELECT id FROM {source}
                 WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending}
                   AND gmail_id IS NOT NULL AND gmail_id != '' {gid_filter}
                   AND EXISTS (
                       SELECT 1 FROM gmail_messages gm
                       WHERE gm.account_id = messages.account_id
                         AND gm.provider_id = messages.gmail_id
                         AND json_valid(gm.labels_json)
                         AND json_type(gm.labels_json) = 'array'
                         AND ({mismatch})
                   )"
                )
            };
            if incremental {
                let by_gid = prune_sql(
                    "messages INDEXED BY idx_messages_account_gmail",
                    "AND gmail_id = ?4",
                );
                let affected_gids: HashSet<&str> = label_updates
                    .iter()
                    .map(|(gid, _)| gid.as_str())
                    .chain(msgs.iter().map(|msg| msg.gmail_id.unwrap_or(msg.id)))
                    .collect();
                prune_verified = true;
                for gid in affected_gids {
                    prune_verified &= delete_matching_ids_unless_protected(
                        &tx,
                        &by_gid,
                        params![account_id, folder_id, label_id, gid],
                        &guards.protected_move_ids,
                    );
                }
            }
            if !prune_verified {
                prune_verified = delete_matching_ids_unless_protected(
                    &tx,
                    &prune_sql("messages", ""),
                    params![account_id, folder_id, label_id],
                    &guards.protected_move_ids,
                );
            }
        }
    }

    if table_exists(&tx, "folders") {
        let fcols = table_columns(&tx, "folders");
        let has_is_draft = mcols.contains("is_draft");
        let not_pending = if label_id == "DRAFT" {
            if has_pending {
                "COALESCE(draft_pending, 0) = 0"
            } else {
                "1 = 1"
            }
        } else {
            match (has_pending, has_is_draft) {
                (true, true) => "COALESCE(draft_pending, 0) = 0 AND COALESCE(is_draft, 0) = 0",
                (true, false) => "COALESCE(draft_pending, 0) = 0",
                (false, true) => "COALESCE(is_draft, 0) = 0",
                (false, false) => "1 = 1",
            }
        };
        let count_sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
             FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending}"
        );
        let (db_total, db_unread) = tx
            .prepare_cached(&count_sql)
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row(params![account_id, folder_id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .ok()
            })
            .unwrap_or((0, 0));
        let mut fsets = Vec::new();
        let mut fvals: Vec<rusqlite::types::Value> = Vec::new();
        if fcols.contains("total") {
            fvals.push(db_total.into());
            fsets.push(format!("total = ?{}", fvals.len()));
        }
        if fcols.contains("unread") {
            fvals.push(db_unread.into());
            fsets.push(format!("unread = ?{}", fvals.len()));
        }
        if fcols.contains("synced_at") {
            fvals.push(now_ms().into());
            fsets.push(format!("synced_at = ?{}", fvals.len()));
        }
        if !fsets.is_empty() {
            fvals.push(account_id.to_owned().into());
            let acct_p = fvals.len();
            fvals.push(folder_id.to_owned().into());
            let fld_p = fvals.len();
            let fsql = format!(
                "UPDATE folders SET {} WHERE account_id = ?{acct_p} AND path = ?{fld_p}",
                fsets.join(", ")
            );
            if let Ok(mut stmt) = tx.prepare_cached(&fsql) {
                let _ = stmt.execute(rusqlite::params_from_iter(fvals));
            }
        }
    }

    if !action_candidates.is_empty() && table_columns(&tx, "mail_actions").contains("reconciled_at")
    {
        let mut checked_gids: HashSet<&str> = HashSet::new();
        for (gid, _) in label_updates {
            checked_gids.insert(gid.as_str());
        }
        for msg in msgs {
            checked_gids.insert(msg.gmail_id.unwrap_or(msg.id));
        }
        for gid in excluded_gids {
            checked_gids.insert(gid.as_str());
        }
        let reconciled_ts = now_ms().max(1);
        if let Ok(mut stmt) = tx.prepare_cached(
            "UPDATE mail_actions SET reconciled_at = ?1 WHERE id = ?2 AND phase = 'closed'",
        ) {
            for cand in action_candidates {
                let gid_confirmed =
                    !cand.gmail_id.is_empty() && checked_gids.contains(cand.gmail_id.as_str());
                let folder_confirmed = complete_list && cand.src_folder == folder_id;
                if gid_confirmed || folder_confirmed {
                    let _ = stmt.execute(params![reconciled_ts, cand.action_id]);
                }
            }
        }
    }

    let final_data_version = tx
        .query_row("PRAGMA main.data_version", [], |row| row.get::<_, i64>(0))
        .ok();
    tx.commit()
        .map_err(|_| fail("mail_db", "Could not commit Gmail sync transaction."))?;
    tx_count += 1;
    *pruned_data_version = if prune_verified {
        final_data_version
    } else {
        None
    };
    Ok(tx_count)
}

pub fn bare_address(raw: &str) -> String {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_suffix('>')
        .and_then(|head| head.rsplit_once('<'))
        .map_or(trimmed, |(_, addr)| addr.trim());
    if let Some((local, domain)) = candidate.split_once('@') {
        if !local.is_empty() && domain.contains('.') && !candidate.contains(char::is_whitespace) {
            return candidate.to_ascii_lowercase();
        }
    }
    String::new()
}

/// Validates `fromAddress` against the account's primary email and verified `send_as_json`
/// identities, preventing display-name address spoofing (`AGENTS.md:26-27`).
pub fn validate_outgoing_from(
    account: &AccountRecord,
    requested_from: Option<&str>,
    requested_name: Option<&str>,
) -> Result<(String, String), Value> {
    if account.email.chars().any(char::is_control) {
        return Err(fail("invalid_from", "Invalid sender email address."));
    }
    let Some(default_addr) = validate_bare_email(account.email.trim()) else {
        return Err(fail("invalid_from", "Invalid sender email address."));
    };
    let mut allowed: HashSet<String> = HashSet::new();
    allowed.insert(default_addr.clone());
    if let Some(raw_json) = account.send_as_json.as_deref() {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw_json) {
            if let Some(arr) = parsed["identities"].as_array() {
                for item in arr {
                    if item["verified"].as_bool() != Some(false) {
                        if let Some(addr) = item["email"].as_str() {
                            if !addr.chars().any(char::is_control) {
                                let bare = bare_address(addr);
                                if let Some(valid) = validate_bare_email(&bare) {
                                    allowed.insert(valid);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let chosen_addr = match requested_from.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            if raw.chars().any(char::is_control) {
                return Err(fail("invalid_from", "Invalid sender email address."));
            }
            let bare = bare_address(raw);
            let Some(valid) = validate_bare_email(&bare) else {
                return Err(fail("invalid_from", "Invalid sender email address."));
            };
            if !allowed.contains(&valid) {
                return Err(fail(
                    "invalid_from",
                    "The selected From address is not verified for this mailbox.",
                ));
            }
            valid
        }
        None => default_addr,
    };
    let name = requested_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
        .map(ToOwned::to_owned)
        .or_else(|| account.display_name.clone())
        .unwrap_or_default();
    Ok((chosen_addr, name))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxState {
    IntentLogged,
    Confirmed,
    FailedPreSend,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxIntent {
    pub request_id: String,
    pub account_id: String,
    pub op: String,
    pub payload_sha256: String,
    pub state: OutboxState,
    pub receipt_id: Option<String>,
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct JournalFileStamp {
    len: u64,
    dev_ino: (u64, u64),
}

#[cfg(unix)]
impl JournalFileStamp {
    fn from_meta(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            dev_ino: (meta.dev(), meta.ino()),
        }
    }
}

enum PrepareDecision {
    Replay(OutboxIntent),
    NewIntent(OutboxIntent),
}

#[derive(Debug, Default)]
pub struct OutboxJournal {
    records: BTreeMap<String, OutboxIntent>,
    record_order: BTreeMap<String, u64>,
    next_seq: u64,
    quarantined_ids: BTreeSet<String>,
    quarantined_tuples: BTreeSet<(String, String, String)>,
    #[cfg(unix)]
    synced_dir: Option<std::path::PathBuf>,
    #[cfg(unix)]
    synced_stamp: Option<JournalFileStamp>,
}

impl OutboxJournal {
    fn encode_frame(rec: &OutboxIntent) -> Result<Vec<u8>, Value> {
        let json = serde_json::to_vec(rec)
            .map_err(|_| fail("storage", "Could not encode outbox intent."))?;
        if json.len() > MAX_JOURNAL_FRAME_BYTES {
            return Err(fail("storage", "Outbox intent frame too large."));
        }
        let len = u32::try_from(json.len())
            .map_err(|_| fail("storage", "Outbox intent frame too large."))?;
        let mut frame = Vec::with_capacity(12 + json.len());
        frame.extend_from_slice(INTENT_JOURNAL_MAGIC);
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&json);
        Ok(frame)
    }

    fn write_compacted_file_atomic(&self, dir: &Path, path: &Path) -> Result<(), ()> {
        let mut must_keep: Vec<(u64, &OutboxIntent)> = Vec::new();
        let mut confirmed: Vec<(u64, &OutboxIntent)> = Vec::new();
        for (req_id, rec) in &self.records {
            let seq = self.record_order.get(req_id).copied().unwrap_or(0);
            match rec.state {
                OutboxState::Unknown | OutboxState::IntentLogged => must_keep.push((seq, rec)),
                OutboxState::Confirmed => confirmed.push((seq, rec)),
                OutboxState::FailedPreSend => {}
            }
        }
        must_keep.sort_by_key(|(seq, _)| *seq);
        // Keep newest Confirmed records first up to target budget so older entries compact cleanly.
        confirmed.sort_by_key(|a| std::cmp::Reverse(a.0));

        let mut must_frames = Vec::new();
        let mut used_bytes = 0usize;
        for (_, rec) in must_keep {
            if let Ok(frame) = Self::encode_frame(rec) {
                used_bytes = used_bytes.saturating_add(frame.len());
                must_frames.push(frame);
            }
        }
        let mut kept_confirmed: Vec<(u64, Vec<u8>)> = Vec::new();
        for (seq, rec) in confirmed {
            if let Ok(frame) = Self::encode_frame(rec) {
                if used_bytes.saturating_add(frame.len()) > COMPACT_JOURNAL_TARGET_BYTES {
                    break;
                }
                used_bytes = used_bytes.saturating_add(frame.len());
                kept_confirmed.push((seq, frame));
            }
        }
        kept_confirmed.sort_by_key(|(seq, _)| *seq);

        let nonce = try_random_hex(8).map_err(|_| ())?;
        let tmp_path = dir.join(format!("{JOURNAL_FILE}.compact.{nonce}"));
        check_regular_file_metadata(&tmp_path, true, None).map_err(|_| ())?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        apply_nofollow_flags(&mut opts);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut tmp_file = opts.open(&tmp_path).map_err(|_| ())?;
        let write_res = (|| -> std::io::Result<()> {
            for frame in &must_frames {
                tmp_file.write_all(frame)?;
            }
            for (_, frame) in &kept_confirmed {
                tmp_file.write_all(frame)?;
            }
            tmp_file.sync_all()
        })();
        drop(tmp_file);
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
            return Err(());
        }
        if fs::rename(&tmp_path, path).is_err() {
            let _ = fs::remove_file(&tmp_path);
            return Err(());
        }
        #[cfg(unix)]
        {
            if let Ok(dir_file) = File::open(dir) {
                let _ = dir_file.sync_all();
            }
        }
        Ok(())
    }

    fn apply_record(&mut self, rec: OutboxIntent) {
        if rec.state == OutboxState::Unknown {
            self.quarantined_ids.insert(rec.request_id.clone());
            self.quarantined_tuples.insert((
                rec.account_id.clone(),
                rec.op.clone(),
                rec.payload_sha256.clone(),
            ));
        }
        self.next_seq = self.next_seq.saturating_add(1);
        self.record_order
            .insert(rec.request_id.clone(), self.next_seq);
        self.records.insert(rec.request_id.clone(), rec);
    }

    fn matches_synced_disk(&self, dir: &Path, meta: &fs::Metadata) -> bool {
        #[cfg(unix)]
        {
            let canon_dir = canonical_or_raw_dir(dir);
            let stamp = JournalFileStamp::from_meta(meta);
            self.synced_dir.as_ref() == Some(&canon_dir)
                && self.synced_stamp.as_ref() == Some(&stamp)
        }
        #[cfg(not(unix))]
        {
            let _ = (dir, meta);
            false
        }
    }

    fn record_synced_disk(&mut self, dir: &Path, meta: Option<&fs::Metadata>) {
        #[cfg(unix)]
        {
            self.synced_dir = Some(canonical_or_raw_dir(dir));
            self.synced_stamp = meta.map(JournalFileStamp::from_meta);
        }
        #[cfg(not(unix))]
        {
            let _ = (dir, meta);
        }
    }

    fn merge_disk_locked(&mut self, dir: &Path) -> Result<u64, Value> {
        let path = dir.join(JOURNAL_FILE);
        let Some(lmeta) = check_regular_file_metadata(&path, true, None)
            .map_err(|_| fail("storage", "Could not open outbox intent journal."))?
        else {
            self.record_synced_disk(dir, None);
            return Ok(0);
        };
        if self.matches_synced_disk(dir, &lmeta) {
            return Ok(lmeta.len());
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        apply_nofollow_flags(&mut opts);
        let file = opts
            .open(&path)
            .map_err(|_| fail("storage", "Could not open outbox intent journal."))?;
        let fmeta = file
            .metadata()
            .map_err(|_| fail("storage", "Could not open outbox intent journal."))?;
        if !fmeta.is_file() || !check_single_link(&fmeta) {
            return Err(fail("storage", "Could not open outbox intent journal."));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
                return Err(fail("storage", "Could not open outbox intent journal."));
            }
        }
        let _ = lmeta;
        let file_len = fmeta.len();
        let mut reader = std::io::BufReader::new(file);
        let mut header = [0u8; 12];
        while reader.read_exact(&mut header).is_ok() {
            if &header[..8] != INTENT_JOURNAL_MAGIC {
                break;
            }
            let len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
            if len == 0 || len > MAX_JOURNAL_FRAME_BYTES {
                break;
            }
            let mut payload = vec![0u8; len];
            if reader.read_exact(&mut payload).is_err() {
                break;
            }
            if let Ok(rec) = serde_json::from_slice::<OutboxIntent>(&payload) {
                self.apply_record(rec);
            }
        }
        self.record_synced_disk(dir, Some(&fmeta));
        Ok(file_len)
    }

    pub fn load(profile_dir: Option<&Path>) -> Self {
        let mut journal = Self::default();
        let Some(dir) = profile_dir else {
            return journal;
        };
        with_outbox_journal_lock(dir, || {
            let Ok(file_len) = journal.merge_disk_locked(dir) else {
                return Self::default();
            };
            let path = dir.join(JOURNAL_FILE);
            if file_len > MAX_JOURNAL_BYTES as u64
                && journal.write_compacted_file_atomic(dir, &path).is_ok()
            {
                let meta = check_regular_file_metadata(&path, true, None)
                    .ok()
                    .flatten();
                journal.record_synced_disk(dir, meta.as_ref());
            }
            journal
        })
    }

    fn append_frame_locked(dir: &Path, rec: &OutboxIntent) -> Result<fs::Metadata, Value> {
        let frame = Self::encode_frame(rec)?;
        let mut file = open_append_regular_file(&dir.join(JOURNAL_FILE))
            .map_err(|_| fail("storage", "Could not open outbox intent journal."))?;
        file.write_all(&frame)
            .and_then(|()| file.sync_data())
            .map_err(|_| fail("storage", "Could not persist outbox intent journal."))?;
        file.metadata()
            .map_err(|_| fail("storage", "Could not stat outbox intent journal."))
    }

    fn prepare_decision(
        &self,
        request_id: &str,
        account_id: &str,
        op: &str,
        payload_sha256: &str,
    ) -> Result<PrepareDecision, Value> {
        if self.quarantined_ids.contains(request_id)
            || self.quarantined_tuples.contains(&(
                account_id.to_owned(),
                op.to_owned(),
                payload_sha256.to_owned(),
            ))
        {
            return Err(fail(
                "unknown_mutation_quarantined",
                "Previous write outcome is unknown; automatic retry and requestId reissue are blocked.",
            ));
        }
        if let Some(existing) = self.records.get(request_id) {
            if existing.state == OutboxState::Unknown {
                return Err(fail(
                    "unknown_mutation_quarantined",
                    "Previous write outcome is unknown; automatic retry and requestId reissue are blocked.",
                ));
            }
            if existing.account_id != account_id
                || existing.op != op
                || existing.payload_sha256 != payload_sha256
            {
                return Err(fail(
                    "request_id_conflict",
                    "requestId cannot be reused for a different account, operation, or payload.",
                ));
            }
            if existing.state == OutboxState::IntentLogged {
                return Err(fail(
                    "unknown_mutation_quarantined",
                    "Previous send intent has not settled; automatic retry and requestId reissue are blocked.",
                ));
            }
            if existing.state == OutboxState::Confirmed {
                return Ok(PrepareDecision::Replay(existing.clone()));
            }
        }
        if self.records.values().any(|rec| {
            rec.state == OutboxState::IntentLogged
                && rec.account_id == account_id
                && rec.op == op
                && rec.payload_sha256 == payload_sha256
        }) {
            return Err(fail(
                "unknown_mutation_quarantined",
                "Previous send intent has not settled; automatic retry and requestId reissue are blocked.",
            ));
        }
        Ok(PrepareDecision::NewIntent(OutboxIntent {
            request_id: request_id.to_owned(),
            account_id: account_id.to_owned(),
            op: op.to_owned(),
            payload_sha256: payload_sha256.to_owned(),
            state: OutboxState::IntentLogged,
            receipt_id: None,
        }))
    }

    pub fn prepare(
        &mut self,
        profile_dir: Option<&Path>,
        request_id: &str,
        account_id: &str,
        op: &str,
        payload_bytes: &[u8],
    ) -> Result<OutboxIntent, Value> {
        let payload_sha256 = sha256_hex(payload_bytes);
        let Some(dir) = profile_dir else {
            return match self.prepare_decision(request_id, account_id, op, &payload_sha256)? {
                PrepareDecision::Replay(existing) => Ok(existing),
                PrepareDecision::NewIntent(rec) => {
                    self.apply_record(rec.clone());
                    Ok(rec)
                }
            };
        };
        with_outbox_journal_lock(dir, || {
            self.merge_disk_locked(dir)?;
            match self.prepare_decision(request_id, account_id, op, &payload_sha256)? {
                PrepareDecision::Replay(existing) => Ok(existing),
                PrepareDecision::NewIntent(rec) => {
                    let fmeta = Self::append_frame_locked(dir, &rec)?;
                    self.record_synced_disk(dir, Some(&fmeta));
                    self.apply_record(rec.clone());
                    Ok(rec)
                }
            }
        })
    }

    pub fn record_outcome(
        &mut self,
        profile_dir: Option<&Path>,
        request_id: &str,
        state: OutboxState,
        receipt_id: Option<String>,
    ) -> Result<(), Value> {
        let Some(dir) = profile_dir else {
            let Some(mut rec) = self.records.get(request_id).cloned() else {
                return Ok(());
            };
            rec.state = state;
            rec.receipt_id = receipt_id;
            self.apply_record(rec);
            return Ok(());
        };
        with_outbox_journal_lock(dir, || {
            self.merge_disk_locked(dir)?;
            let Some(mut rec) = self.records.get(request_id).cloned() else {
                return Ok(());
            };
            rec.state = state;
            rec.receipt_id = receipt_id;
            let fmeta = Self::append_frame_locked(dir, &rec)?;
            self.record_synced_disk(dir, Some(&fmeta));
            self.apply_record(rec);
            Ok(())
        })
    }
}

pub fn record_unknown_delivery_recovery(
    db: &Connection,
    account_id: &str,
    message_id: &str,
    payload: &Value,
    error_msg: &str,
) {
    if !table_exists(db, "scheduled_sends") {
        return;
    }
    let id = format!("unknown-{}", random_hex(8));
    let payload_json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
    let now = now_ms();
    let _ = db.execute(
        "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, created_at)
         VALUES (?1, ?2, ?3, ?4, 'unknown', ?5, ?6, ?7)",
        params![id, account_id, payload_json, now, error_msg, message_id, now],
    );
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubmittedDraftRemoteRef {
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: Option<String>,
    pub gmail_draft_id: Option<String>,
}

fn refresh_folder_total(db: &Connection, account_id: &str, folder_path: &str) {
    if folder_path.trim().is_empty()
        || !table_exists(db, "folders")
        || !table_exists(db, "messages")
    {
        return;
    }
    let fcols = table_columns(db, "folders");
    if !fcols.contains("total") {
        return;
    }
    let _ = db.execute(
        "UPDATE folders
         SET total = (SELECT COUNT(*) FROM messages WHERE account_id = ?1 AND folder_path = ?2)
         WHERE account_id = ?1 AND path = ?2",
        params![account_id, folder_path],
    );
}

pub fn cleanup_submitted_draft(
    db: &Connection,
    account_id: &str,
    draft_id: Option<&str>,
    draft_revision: Option<&str>,
) -> bool {
    cleanup_submitted_draft_with_remote(db, account_id, draft_id, draft_revision).0
}

pub fn cleanup_submitted_draft_with_remote(
    db: &Connection,
    account_id: &str,
    draft_id: Option<&str>,
    draft_revision: Option<&str>,
) -> (bool, Option<SubmittedDraftRemoteRef>) {
    let Some(did) = draft_id.filter(|s| !s.is_empty()) else {
        return (true, None);
    };
    let Some(rev) =
        draft_revision.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return (false, None);
    };
    if !table_exists(db, "messages") {
        return (false, None);
    }
    let cols = table_columns(db, "messages");
    let col_or_null = |col: &str| {
        if cols.contains(col) {
            col.to_owned()
        } else {
            format!("NULL AS {col}")
        }
    };
    let sql = format!(
        "SELECT id, account_id, COALESCE(folder_path, ''), rfc_message_id,
                COALESCE(thread_id, ''), in_reply_to, COALESCE(subject, ''),
                COALESCE(from_addr, ''), {from_address}, {from_display_name},
                COALESCE(to_json, '[]'), COALESCE(cc_json, '[]'), COALESCE(bcc_json, '[]'),
                html_body, text_body, COALESCE(attachments_json, '[]'),
                COALESCE(date_iso, ''), {disposition_json},
                {uid}, {uid_validity}, {gmail_id}, {gmail_draft_id}
         FROM messages WHERE id = ?1 AND account_id = ?2 AND is_draft = 1",
        from_address = col_or_null("from_address"),
        from_display_name = col_or_null("from_display_name"),
        disposition_json = col_or_null("disposition_json"),
        uid = col_or_null("uid"),
        uid_validity = col_or_null("uid_validity"),
        gmail_id = col_or_null("gmail_id"),
        gmail_draft_id = col_or_null("gmail_draft_id"),
    );
    let row = db
        .query_row(&sql, params![did, account_id], |r| {
            let folder_path: String = r.get(2)?;
            let from_addr: String = r.get(7)?;
            let from_address = r
                .get::<_, Option<String>>(8)?
                .unwrap_or_else(|| bare_address(&from_addr));
            let from_display_name = r.get::<_, Option<String>>(9)?.unwrap_or_default();
            let disposition_json = r.get::<_, Option<String>>(17)?;
            let uid = r.get::<_, Option<i64>>(18)?.unwrap_or(0);
            let uid_validity = r.get::<_, Option<i64>>(19)?.unwrap_or(0);
            let gmail_id = r
                .get::<_, Option<String>>(20)?
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let gmail_draft_id = r
                .get::<_, Option<String>>(21)?
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let mut parts = vec![
                json!(r.get::<_, String>(0)?),
                json!(r.get::<_, String>(1)?),
                json!(folder_path.clone()),
                json!(r.get::<_, Option<String>>(3)?),
                json!(r.get::<_, String>(4)?),
                json!(r.get::<_, Option<String>>(5)?),
                json!(r.get::<_, String>(6)?),
                json!(from_addr.clone()),
                json!(r.get::<_, String>(10)?),
                json!(r.get::<_, String>(11)?),
                json!(r.get::<_, String>(12)?),
                json!(r.get::<_, Option<String>>(13)?),
                json!(r.get::<_, Option<String>>(14)?),
                json!(r.get::<_, String>(15)?),
                json!(r.get::<_, String>(16)?),
            ];
            if let Some(disp) = disposition_json.filter(|s| !s.is_empty()) {
                parts.push(json!(disp));
            }
            if !from_display_name.is_empty() {
                let addr = bare_address(&from_address);
                let matches_cached = !addr.is_empty()
                    && from_addr
                        .strip_prefix(&from_display_name)
                        .is_some_and(|tail| tail.to_lowercase() == format!(" <{addr}>"));
                if !matches_cached {
                    parts.push(json!(from_display_name));
                }
            }
            Ok((
                parts,
                SubmittedDraftRemoteRef {
                    folder_path,
                    uid,
                    uid_validity,
                    gmail_id,
                    gmail_draft_id,
                },
            ))
        })
        .optional()
        .ok()
        .flatten();
    let Some((parts, remote_ref)) = row else {
        return (true, None);
    };
    let candidate = sha256_hex(&serde_json::to_vec(&parts).unwrap_or_default());
    if candidate != rev && rev != sha256_hex(did.as_bytes()) {
        return (false, None);
    }
    let deleted = db
        .execute(
            "DELETE FROM messages WHERE id = ?1 AND account_id = ?2 AND is_draft = 1",
            params![did, account_id],
        )
        .unwrap_or(0);
    if deleted > 0 {
        refresh_folder_total(db, account_id, &remote_ref.folder_path);
        (true, Some(remote_ref))
    } else {
        (true, None)
    }
}

pub struct SentMessageLocal<'a> {
    pub account_id: &'a str,
    pub rfc_message_id: &'a str,
    pub from_addr: &'a str,
    pub from_display_name: &'a str,
    pub to_list: &'a [String],
    pub cc_list: &'a [String],
    pub bcc_list: &'a [String],
    pub in_reply_to: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub subject: &'a str,
    pub html_body: &'a str,
    pub text_body: &'a str,
    pub has_attachments: bool,
    pub attachments_json: &'a str,
    pub gmail_id: Option<&'a str>,
}

pub fn file_sent_message_locally(db: &Connection, info: &SentMessageLocal<'_>) -> Option<String> {
    if !table_exists(db, "messages") || !table_exists(db, "folders") {
        return None;
    }
    let sent_folder: Option<String> = db
        .query_row(
            "SELECT path FROM folders WHERE account_id = ?1 AND well_known = 'sentitems' LIMIT 1",
            [info.account_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let sent_path = sent_folder?;
    let email_id = format!("sent-{}", random_hex(8));
    let now = now_ms();
    let date_iso = now_iso_utc(now);
    let to_json = serde_json::to_string(info.to_list).unwrap_or_else(|_| "[]".into());
    let cc_json = serde_json::to_string(info.cc_list).unwrap_or_else(|_| "[]".into());
    let bcc_json = serde_json::to_string(info.bcc_list).unwrap_or_else(|_| "[]".into());
    let from_full = if info.from_display_name.is_empty() {
        info.from_addr.to_owned()
    } else {
        format!("{} <{}>", info.from_display_name, info.from_addr)
    };
    let effective_thread = info
        .thread_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&email_id);
    let snippet_src = if info.text_body.trim().is_empty() {
        info.html_body
    } else {
        info.text_body
    };
    let snippet: String = snippet_src.chars().take(160).collect();
    let stored_text = if info.text_body.is_empty() {
        info.html_body
    } else {
        info.text_body
    };
    let msg = SyncedMessage {
        id: &email_id,
        account_id: info.account_id,
        folder_path: &sent_path,
        uid: 0,
        uid_validity: 0,
        thread_id: effective_thread,
        rfc_message_id: Some(info.rfc_message_id),
        in_reply_to: info.in_reply_to,
        subject: info.subject,
        snippet: &snippet,
        from_addr: &from_full,
        from_address: info.from_addr,
        from_display_name: info.from_display_name,
        to_json: &to_json,
        cc_json: &cc_json,
        recipient_headers_json: "{\"replyTo\":[]}",
        date_iso: &date_iso,
        list_sort_ts: now,
        unread: false,
        is_draft: false,
        text_body: Some(stored_text),
        html_body: (!info.html_body.is_empty()).then_some(info.html_body),
        has_attachments: info.has_attachments,
        attachments_json: Some(if info.attachments_json.is_empty() {
            "[]"
        } else {
            info.attachments_json
        }),
        body_complete: true,
        gmail_id: info.gmail_id,
        list_unsubscribe_json: None,
    };
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate).ok()?;
    let mcols = table_columns(&tx, "messages");
    let sql = build_compact_upsert_synced_sql(&mcols);
    if prepare_and_run_upsert(&tx, &sql, &msg, &mcols).is_err() {
        return None;
    }
    if mcols.contains("html_body") {
        let html_val = (!info.html_body.is_empty()).then_some(info.html_body);
        let _ = tx.execute(
            "UPDATE messages SET html_body = ?1 WHERE id = ?2",
            params![html_val, email_id],
        );
    }
    if mcols.contains("has_attachments") {
        let _ = tx.execute(
            "UPDATE messages SET has_attachments = ?1 WHERE id = ?2",
            params![i64::from(info.has_attachments), email_id],
        );
    }
    if mcols.contains("attachments_json") {
        let att_json = if info.attachments_json.is_empty() {
            "[]"
        } else {
            info.attachments_json
        };
        let _ = tx.execute(
            "UPDATE messages SET attachments_json = ?1 WHERE id = ?2",
            params![att_json, email_id],
        );
    }
    if mcols.contains("cc_json") {
        let _ = tx.execute(
            "UPDATE messages SET cc_json = ?1 WHERE id = ?2",
            params![cc_json, email_id],
        );
    }
    if mcols.contains("bcc_json") {
        let _ = tx.execute(
            "UPDATE messages SET bcc_json = ?1 WHERE id = ?2",
            params![bcc_json, email_id],
        );
    }
    if mcols.contains("in_reply_to") && info.in_reply_to.is_some() {
        let _ = tx.execute(
            "UPDATE messages SET in_reply_to = ?1 WHERE id = ?2",
            params![info.in_reply_to, email_id],
        );
    }
    if mcols.contains("has_body") {
        let _ = tx.execute(
            "UPDATE messages SET has_body = 1 WHERE id = ?1",
            [&email_id],
        );
    }
    refresh_folder_total(&tx, info.account_id, &sent_path);
    tx.commit().ok()?;
    Some(email_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csprng_and_bounded_regular_file_guards() {
        let a = try_random_hex(32).unwrap();
        let b = try_random_hex(32).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert_ne!(a, b);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-b42-storage-{nanos}"));
        fs::create_dir_all(&dir).unwrap();

        let big = dir.join("big.bin");
        fs::write(&big, vec![b'a'; 128]).unwrap();
        assert!(read_bounded_regular_file(&big, 64).is_err());
        assert_eq!(read_bounded_regular_file(&big, 128).unwrap().len(), 128);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_db = dir.join("real.sqlite");
            Connection::open(&real_db).unwrap();
            symlink(&real_db, dir.join("mail.sqlite")).unwrap();
            assert!(open_mail_db(Some(&dir)).is_err());
            fs::remove_file(dir.join("mail.sqlite")).unwrap();
            fs::hard_link(&real_db, dir.join("mail.sqlite")).unwrap();
            assert!(open_mail_db(Some(&dir)).is_err());

            symlink(&big, dir.join(JOURNAL_FILE)).unwrap();
            assert!(open_append_regular_file(&dir.join(JOURNAL_FILE)).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_mail_db_sets_busy_timeout_and_batch_upsert_commits_single_tx() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-qw3-storage-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let init = Connection::open(&db_path).unwrap();
            init.execute_batch(
                "CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    folder_path TEXT NOT NULL,
                    uid INTEGER NOT NULL,
                    uid_validity INTEGER NOT NULL,
                    thread_id TEXT NOT NULL,
                    rfc_message_id TEXT,
                    subject TEXT NOT NULL DEFAULT '',
                    snippet TEXT NOT NULL DEFAULT '',
                    from_addr TEXT NOT NULL DEFAULT '',
                    from_address TEXT,
                    from_display_name TEXT,
                    to_json TEXT NOT NULL DEFAULT '[]',
                    date_iso TEXT NOT NULL,
                    list_sort_ts INTEGER NOT NULL,
                    unread INTEGER NOT NULL DEFAULT 0,
                    text_body TEXT,
                    body_complete INTEGER NOT NULL DEFAULT 1,
                    gmail_id TEXT
                );",
            )
            .unwrap();
        }

        let mut db = open_mail_db(Some(&dir)).unwrap();
        let timeout_ms: i64 = db
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(timeout_ms, 5_000);
        let journal_mode: String = db
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert!(journal_mode.eq_ignore_ascii_case("delete"));

        assert_eq!(upsert_synced_messages_batch(&mut db, &[]).unwrap(), 0);

        let rows: Vec<(String, String, String, i64)> = (0..25)
            .map(|i| {
                (
                    format!("acct-1:gm-{i}"),
                    format!("gm-{i}"),
                    format!("Subject {i}"),
                    1_700_000_000_000 + i,
                )
            })
            .collect();
        let batch: Vec<SyncedMessage<'_>> = rows
            .iter()
            .map(|(id, gid, subj, ts)| SyncedMessage {
                id,
                account_id: "acct-1",
                folder_path: "INBOX",
                uid: *ts % 1_000_000_000,
                uid_validity: 1,
                thread_id: gid,
                rfc_message_id: None,
                in_reply_to: None,
                subject: subj,
                snippet: "snippet",
                from_addr: "Sender <sender@example.test>",
                from_address: "sender@example.test",
                from_display_name: "",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-07T00:00:00.000Z",
                list_sort_ts: *ts,
                unread: true,
                is_draft: false,
                text_body: Some("snippet"),
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: true,
                gmail_id: Some(gid),
                list_unsubscribe_json: None,
            })
            .collect();
        assert_eq!(upsert_synced_messages_batch(&mut db, &batch).unwrap(), 25);
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 25);

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_submitted_draft_matches_15_field_revision_and_legacy_fallback() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                rfc_message_id TEXT, thread_id TEXT NOT NULL, in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT, from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                bcc_json TEXT NOT NULL DEFAULT '[]', html_body TEXT, text_body TEXT,
                attachments_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                disposition_json TEXT, is_draft INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES (
                'd-1', 'acct-1', 'Drafts', '<msg@example.test>', 'thr-1', '<parent@example.test>',
                'Subj', 'owner@example.test', 'owner@example.test', 'Alias Name',
                '[\"to@example.test\"]', '[]', '[]', '<p>Body</p>', 'Body',
                '[{\"id\":\"b1\"}]', '2026-12-09T00:00:00Z', '{\"kind\":\"reply\"}', 1
            )",
            [],
        )
        .unwrap();

        let wrong_rev = "0".repeat(64);
        assert!(!cleanup_submitted_draft(
            &db,
            "acct-1",
            Some("d-1"),
            Some(&wrong_rev)
        ));
        let legacy_rev = sha256_hex(b"d-1");
        assert!(cleanup_submitted_draft(
            &db,
            "acct-1",
            Some("d-1"),
            Some(&legacy_rev)
        ));
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn ensure_messages_sync_columns_creates_indexes_and_heals_v214_cache_idempotently() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0,
                uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '',
                rfc_message_id TEXT,
                subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                to_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL DEFAULT '',
                list_sort_ts INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0,
                text_body TEXT,
                html_body TEXT,
                body_complete INTEGER NOT NULL DEFAULT 1,
                gmail_id TEXT
            );
            INSERT INTO messages (id, account_id, folder_path, list_sort_ts, text_body, html_body, body_complete, gmail_id)
            VALUES
                ('poisoned-v214', 'acct-1', 'INBOX', 100, 'snippet only', NULL, 1, 'gm-p'),
                ('already-html', 'acct-1', 'INBOX', 101, 'full text', '<p>full</p>', 1, 'gm-h');",
        )
        .unwrap();

        ensure_messages_sync_columns(&db);
        // Mark a local pending draft and a plain-text message that already has recipient_headers_json
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, list_sort_ts, text_body, html_body, body_complete, draft_pending, is_draft, recipient_headers_json)
             VALUES
                ('local-draft', 'acct-1', 'Drafts', 102, 'draft', NULL, 1, 1, 1, NULL),
                ('plain-with-rh', 'acct-1', 'INBOX', 103, 'plain', NULL, 1, 0, 0, '{\"replyTo\":[]}')",
            [],
        )
        .unwrap();

        // Re-run idempotently
        ensure_messages_sync_columns(&db);

        let poisoned_complete: i64 = db
            .query_row(
                "SELECT body_complete FROM messages WHERE id = 'poisoned-v214'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let html_complete: i64 = db
            .query_row(
                "SELECT body_complete FROM messages WHERE id = 'already-html'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let draft_complete: i64 = db
            .query_row(
                "SELECT body_complete FROM messages WHERE id = 'local-draft'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let plain_complete: i64 = db
            .query_row(
                "SELECT body_complete FROM messages WHERE id = 'plain-with-rh'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(poisoned_complete, 0, "v2.1.4 poisoned row must reset to 0");
        assert_eq!(html_complete, 1);
        assert_eq!(draft_complete, 1, "draft_pending=1 must not be touched");
        assert_eq!(
            plain_complete, 1,
            "row with recipient_headers_json must not be reset"
        );

        let indexes: HashSet<String> = {
            let mut stmt = db
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'messages'",
                )
                .unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .filter_map(Result::ok)
                .collect()
        };
        for expected in [
            "idx_messages_account_folder_sort",
            "idx_messages_folder_nocase_sort",
            "idx_messages_global_sort",
            "idx_messages_account_unread_sort",
            "idx_messages_account_gmail",
            "idx_messages_account_folder_uid",
        ] {
            assert!(
                indexes.contains(expected),
                "missing index {expected}: {indexes:?}"
            );
        }
    }

    #[test]
    fn upsert_synced_message_on_conflict_preserves_starred_draft_pending_and_complete_body() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0,
                uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '',
                rfc_message_id TEXT,
                in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT,
                from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]',
                recipient_headers_json TEXT,
                date_iso TEXT NOT NULL DEFAULT '',
                list_sort_ts INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0,
                starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0,
                draft_pending INTEGER NOT NULL DEFAULT 0,
                html_body TEXT,
                text_body TEXT,
                has_attachments INTEGER NOT NULL DEFAULT 0,
                attachments_json TEXT NOT NULL DEFAULT '[]',
                body_complete INTEGER NOT NULL DEFAULT 0,
                has_body INTEGER,
                gmail_id TEXT
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, unread, starred, html_body, text_body, body_complete, has_body, gmail_id)
             VALUES ('m-1', 'acct-1', 'INBOX', 1, 1, 't1', 'Orig', 'snip', 'a@ex', '[]', '2026-12-09T00:00:00Z', 100, 0, 1, '<p>Full HTML</p>', 'Full text', 1, 1, 'gm-1'),
                    ('d-pend', 'acct-1', 'Drafts', 2, 1, 't2', 'Local Edited Draft', 'local', 'a@ex', '[]', '2026-12-09T00:00:00Z', 200, 0, 0, '<p>Local Edit</p>', 'Local Edit', 1, 1, 'gm-d')",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE messages SET is_draft = 1, draft_pending = 1 WHERE id = 'd-pend'",
            [],
        )
        .unwrap();

        let msg_update = SyncedMessage {
            id: "m-1",
            account_id: "acct-1",
            folder_path: "INBOX",
            uid: 1,
            uid_validity: 1,
            thread_id: "t1",
            rfc_message_id: Some("<m1@ex>"),
            in_reply_to: Some("<parent@ex>"),
            subject: "Updated Subj",
            snippet: "snip",
            from_addr: "a@ex",
            from_address: "a@ex",
            from_display_name: "",
            to_json: "[\"to@ex\"]",
            cc_json: "[\"cc@ex\"]",
            recipient_headers_json: "{\"replyTo\":[{\"address\":\"rt@ex\",\"name\":\"\"}]}",
            date_iso: "2026-12-09T00:00:00Z",
            list_sort_ts: 100,
            unread: false,
            is_draft: false,
            text_body: Some("snip"),
            html_body: None,
            has_attachments: false,
            attachments_json: None,
            body_complete: false,
            gmail_id: Some("gm-1"),
            list_unsubscribe_json: None,
        };
        upsert_synced_message(&db, &msg_update).unwrap();

        let (starred, html, rh, cc, irt): (i64, Option<String>, Option<String>, String, Option<String>) = db
            .query_row(
                "SELECT starred, html_body, recipient_headers_json, cc_json, in_reply_to FROM messages WHERE id = 'm-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(starred, 1, "ON CONFLICT DO UPDATE must preserve starred");
        assert_eq!(html.as_deref(), Some("<p>Full HTML</p>"));
        assert!(rh.unwrap().contains("rt@ex"));
        assert_eq!(cc, "[\"cc@ex\"]");
        assert_eq!(irt.as_deref(), Some("<parent@ex>"));

        let draft_overwrite = SyncedMessage {
            id: "d-pend",
            subject: "Remote Stale Draft",
            text_body: Some("Remote"),
            is_draft: true,
            ..msg_update
        };
        upsert_synced_message(&db, &draft_overwrite).unwrap();
        let (d_subj, d_html): (String, Option<String>) = db
            .query_row(
                "SELECT subject, html_body FROM messages WHERE id = 'd-pend'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(d_subj, "Local Edited Draft");
        assert_eq!(d_html.as_deref(), Some("<p>Local Edit</p>"));
    }

    #[test]
    fn gmail_migration_blockers_ignores_superseded_and_resolved_flags_while_blocking_unsettled_actions(
    ) {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE mail_actions (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                message_id TEXT NOT NULL,
                generation INTEGER NOT NULL DEFAULT 1,
                intent_json TEXT NOT NULL,
                phase TEXT NOT NULL,
                receipt TEXT
             );
             CREATE TABLE scheduled_sends (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                status TEXT NOT NULL
             );",
        )
        .unwrap();

        // Superseded read/star flags and unknown flags superseded by a newer completed flag must not strand migration.
        db.execute_batch(
            "INSERT INTO mail_actions (id, account_id, message_id, generation, intent_json, phase, receipt) VALUES
                ('a-sup-read', 'g1', 'm1', 1, '{\"kind\":\"read\",\"unread\":0}', 'closed', 'superseded'),
                ('a-unk-read', 'g1', 'm1', 2, '{\"kind\":\"read\",\"unread\":1}', 'closed', 'unknown'),
                ('a-ok-read', 'g1', 'm1', 3, '{\"kind\":\"read\",\"unread\":0}', 'closed', 'completed'),
                ('a-sup-star', 'g1', 'm1', 1, '{\"kind\":\"star\",\"starred\":1}', 'closed', 'superseded');",
        )
        .unwrap();
        assert_eq!(gmail_migration_blockers(&db, "g1"), 0);

        // Unresolved unknown flag still blocks genuine migration.
        db.execute(
            "INSERT INTO mail_actions (id, account_id, message_id, generation, intent_json, phase, receipt)
             VALUES ('a-unk-star', 'g1', 'm1', 2, '{\"kind\":\"star\",\"starred\":1}', 'closed', 'unknown')",
            [],
        )
        .unwrap();
        assert_eq!(gmail_migration_blockers(&db, "g1"), 1);

        // Resolving that star with a newer completed star clears the blocker.
        db.execute(
            "INSERT INTO mail_actions (id, account_id, message_id, generation, intent_json, phase, receipt)
             VALUES ('a-ok-star', 'g1', 'm1', 3, '{\"kind\":\"star\",\"starred\":0}', 'closed', 'completed')",
            [],
        )
        .unwrap();
        assert_eq!(gmail_migration_blockers(&db, "g1"), 0);

        // Superseded/unknown move/undo, open accepted/publishing actions, and sending scheduled mail still block.
        db.execute_batch(
            "INSERT INTO mail_actions (id, account_id, message_id, generation, intent_json, phase, receipt) VALUES
                ('a-sup-move', 'g1', 'm2', 1, '{\"kind\":\"remove\",\"destPath\":\"Trash\"}', 'closed', 'superseded'),
                ('a-acc-read', 'g1', 'm3', 1, '{\"kind\":\"read\",\"unread\":0}', 'accepted', NULL);
             INSERT INTO scheduled_sends (id, account_id, status) VALUES ('s1', 'g1', 'sending');",
        )
        .unwrap();
        assert_eq!(gmail_migration_blockers(&db, "g1"), 3);

        // Minimal mail_actions table without receipt/generation columns still detects open phases.
        let min_db = Connection::open_in_memory().unwrap();
        min_db
            .execute_batch(
                "CREATE TABLE mail_actions (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, message_id TEXT NOT NULL, intent_json TEXT NOT NULL, phase TEXT NOT NULL);
                 INSERT INTO mail_actions VALUES ('m-acc', 'g2', 'm1', '{\"kind\":\"star\"}', 'accepted'), ('m-done', 'g2', 'm2', '{\"kind\":\"star\"}', 'closed');",
            )
            .unwrap();
        assert_eq!(gmail_migration_blockers(&min_db, "g2"), 1);
    }

    #[test]
    fn w2a_gmail_migration_blockers_clears_after_reconciliation_and_completed_move_while_blocking_active(
    ) {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                well_known TEXT,
                provider_id TEXT,
                unread INTEGER DEFAULT 0,
                total INTEGER DEFAULT 0,
                synced_at INTEGER,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL DEFAULT '',
                list_sort_ts INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1,
                starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                draft_pending INTEGER NOT NULL DEFAULT 0, body_complete INTEGER NOT NULL DEFAULT 1,
                has_attachments INTEGER NOT NULL DEFAULT 0, attachments_json TEXT NOT NULL DEFAULT '[]',
                html_body TEXT, text_body TEXT, gmail_id TEXT
             );
             CREATE TABLE gmail_messages (
                account_id TEXT NOT NULL, provider_id TEXT NOT NULL, local_uid INTEGER, labels_json TEXT NOT NULL,
                PRIMARY KEY (account_id, provider_id)
             );
             CREATE TABLE mail_actions (
                id TEXT PRIMARY KEY, batch_id TEXT NOT NULL, message_id TEXT NOT NULL,
                account_id TEXT NOT NULL, generation INTEGER NOT NULL,
                intent_json TEXT NOT NULL, prior_json TEXT NOT NULL, prior_row_json TEXT,
                source_json TEXT NOT NULL, phase TEXT NOT NULL, receipt TEXT, error TEXT,
                undo_op_id TEXT, created_at INTEGER NOT NULL
             );
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
             VALUES ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, gmail_id)
             VALUES ('g1:gm1', 'g1', 'INBOX', 1, 1, 't1', 'Subj', '2026-12-10T00:00:00Z', 100, 'gm1');
             INSERT INTO gmail_messages VALUES ('g1', 'gm1', 1, '[\"INBOX\"]');
             INSERT INTO mail_actions VALUES
                ('a-unk-move', 'b1', 'g1:gm1', 'g1', 1, '{\"kind\":\"remove\",\"destPath\":\"Trash\"}', '{}', NULL, '{\"folderPath\":\"INBOX\",\"gmailId\":\"gm1\"}', 'closed', 'unknown', NULL, NULL, 1),
                ('a-sup-undo', 'b2', 'g1:m2', 'g1', 1, '{\"kind\":\"undo\",\"restore\":{\"folderPath\":\"INBOX\"}}', '{}', NULL, '{\"folderPath\":\"Trash\"}', 'closed', 'superseded', NULL, NULL, 2),
                ('a-ok-undo', 'b3', 'g1:m2', 'g1', 2, '{\"kind\":\"undo\",\"restore\":{\"folderPath\":\"INBOX\"}}', '{}', NULL, '{\"folderPath\":\"Trash\"}', 'closed', 'completed', NULL, NULL, 3),
                ('a-active', 'b4', 'g1:m3', 'g1', 1, '{\"kind\":\"remove\",\"destPath\":\"Archive\"}', '{}', NULL, '{\"folderPath\":\"INBOX\"}', 'publishing', NULL, NULL, NULL, 4);",
        )
        .unwrap();

        // a-sup-undo is already resolved by a-ok-undo (newer completed move); a-unk-move and a-active still block.
        assert_eq!(gmail_migration_blockers(&db, "g1"), 2);

        // Reconcile INBOX with gm1 label_updates -> clears a-unk-move, while active publishing a-active STILL blocks.
        let mut listed = HashSet::new();
        listed.insert("gm1".to_owned());
        reconcile_gmail_folder_sync(
            &mut db,
            "g1",
            "INBOX",
            "INBOX",
            false,
            true,
            &listed,
            &[],
            &[("gm1".to_owned(), "[\"INBOX\"]".to_owned())],
            &[],
        )
        .unwrap();
        assert_eq!(gmail_migration_blockers(&db, "g1"), 1);

        // Even if reconciled_at were somehow populated on an active phase, active phase NEVER bypasses blockers.
        db.execute(
            "UPDATE mail_actions SET reconciled_at = 999 WHERE id = 'a-active'",
            [],
        )
        .unwrap();
        assert_eq!(gmail_migration_blockers(&db, "g1"), 1);

        // Closing the active action drops blockers to 0.
        db.execute(
            "UPDATE mail_actions SET phase = 'closed', receipt = 'completed' WHERE id = 'a-active'",
            [],
        )
        .unwrap();
        assert_eq!(gmail_migration_blockers(&db, "g1"), 0);
    }

    #[test]
    fn w3_p2_reconcile_gmail_folder_sync_persists_list_unsubscribe_on_actual_row_ids() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                well_known TEXT, provider_id TEXT, unread INTEGER DEFAULT 0,
                total INTEGER DEFAULT 0, synced_at INTEGER,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL DEFAULT '',
                list_sort_ts INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1,
                starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                draft_pending INTEGER NOT NULL DEFAULT 0, body_complete INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0, attachments_json TEXT NOT NULL DEFAULT '[]',
                html_body TEXT, text_body TEXT, gmail_id TEXT, list_unsubscribe_json TEXT
             );
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
             VALUES ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                    ('g1', 'Sent', 'Sent', 'sentitems', 'SENT');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, gmail_id, list_unsubscribe_json)
             VALUES ('g1:gm-shared', 'g1', 'INBOX', 1, 1, 't1', 'In Inbox', '2026-12-10T00:00:00Z', 100, 'gm-shared', '{\"version\":1,\"urls\":[\"https://inbox.example/u\"],\"oneClick\":true}'),
                    ('g1:Sent:gm-collide', 'g1', 'Sent', 2, 1, 't2', 'Old Other', '2026-12-10T00:00:00Z', 101, 'gm-other', NULL),
                    ('g1:Sent:gm-pend', 'g1', 'Sent', 3, 1, 't3', 'Pending Draft', '2026-12-10T00:00:00Z', 102, 'gm-pend', '{\"version\":1,\"urls\":[\"https://keep.example/u\"],\"oneClick\":false}');
             UPDATE messages SET draft_pending = 1 WHERE id = 'g1:Sent:gm-pend';",
        )
        .unwrap();

        let lu_shared =
            "{\"version\":1,\"urls\":[\"https://sent.example/shared\"],\"oneClick\":false}";
        let lu_collide =
            "{\"version\":1,\"urls\":[\"https://sent.example/collide\"],\"oneClick\":true}";
        let lu_pend =
            "{\"version\":1,\"urls\":[\"https://overwrite.example/bad\"],\"oneClick\":false}";
        let msgs = vec![
            SyncedMessage {
                id: "g1:gm-shared",
                account_id: "g1",
                folder_path: "Sent",
                uid: 10,
                uid_validity: 1,
                thread_id: "t1",
                rfc_message_id: None,
                in_reply_to: None,
                subject: "In Sent",
                snippet: "s",
                from_addr: "a@ex",
                from_address: "a@ex",
                from_display_name: "",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-10T00:00:00Z",
                list_sort_ts: 100,
                unread: false,
                is_draft: false,
                text_body: Some("s"),
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: false,
                gmail_id: Some("gm-shared"),
                list_unsubscribe_json: Some(lu_shared),
            },
            SyncedMessage {
                id: "g1:gm-collide",
                account_id: "g1",
                folder_path: "Sent",
                uid: 11,
                uid_validity: 1,
                thread_id: "t2",
                rfc_message_id: None,
                in_reply_to: None,
                subject: "Collision",
                snippet: "s",
                from_addr: "a@ex",
                from_address: "a@ex",
                from_display_name: "",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-10T00:00:00Z",
                list_sort_ts: 101,
                unread: false,
                is_draft: false,
                text_body: Some("s"),
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: false,
                gmail_id: Some("gm-collide"),
                list_unsubscribe_json: Some(lu_collide),
            },
            SyncedMessage {
                id: "g1:gm-pend",
                account_id: "g1",
                folder_path: "Sent",
                uid: 12,
                uid_validity: 1,
                thread_id: "t3",
                rfc_message_id: None,
                in_reply_to: None,
                subject: "Remote",
                snippet: "s",
                from_addr: "a@ex",
                from_address: "a@ex",
                from_display_name: "",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-10T00:00:00Z",
                list_sort_ts: 102,
                unread: false,
                is_draft: true,
                text_body: Some("s"),
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: false,
                gmail_id: Some("gm-pend"),
                list_unsubscribe_json: Some(lu_pend),
            },
        ];
        reconcile_gmail_folder_sync(
            &mut db,
            "g1",
            "Sent",
            "SENT",
            false,
            false,
            &HashSet::new(),
            &[],
            &[],
            &msgs,
        )
        .unwrap();

        let inbox_lu: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g1:gm-shared'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let sent_shared_lu: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g1:Sent:gm-shared'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let sent_collide_lu: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g1:Sent:gm-collide:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let pend_lu: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g1:Sent:gm-pend'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        assert_eq!(
            inbox_lu.as_deref(),
            Some("{\"version\":1,\"urls\":[\"https://inbox.example/u\"],\"oneClick\":true}")
        );
        assert_eq!(sent_shared_lu.as_deref(), Some(lu_shared));
        assert_eq!(sent_collide_lu.as_deref(), Some(lu_collide));
        assert_eq!(
            pend_lu.as_deref(),
            Some("{\"version\":1,\"urls\":[\"https://keep.example/u\"],\"oneClick\":false}")
        );

        // Existing kept_id update path (extended=true) also updates list_unsubscribe_json on g1:Sent:gm-shared.
        let lu_updated = "{\"version\":1,\"urls\":[\"https://sent.example/v2\"],\"oneClick\":true}";
        let update_msg = vec![SyncedMessage {
            list_unsubscribe_json: Some(lu_updated),
            ..msgs[0].clone()
        }];
        reconcile_gmail_folder_sync(
            &mut db,
            "g1",
            "Sent",
            "SENT",
            false,
            false,
            &HashSet::new(),
            &[],
            &[],
            &update_msg,
        )
        .unwrap();
        let sent_v2: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g1:Sent:gm-shared'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sent_v2.as_deref(), Some(lu_updated));
    }

    #[test]
    fn r3_w2b_outbox_journal_over_16mib_preserves_keys_and_blocks_intent_logged() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r3-w2b-journal-{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Seed a journal > 16 MiB (16 MiB + 1B) containing an early Unknown quarantine,
        //    an unsettled IntentLogged entry, filler Confirmed entries, and a recent Confirmed entry.
        let mut seed_frames = Vec::new();
        let push_frame = |buf: &mut Vec<u8>, rec: &OutboxIntent| {
            let json = serde_json::to_vec(rec).unwrap();
            let len = u32::try_from(json.len()).unwrap();
            buf.extend_from_slice(INTENT_JOURNAL_MAGIC);
            buf.extend_from_slice(&len.to_be_bytes());
            buf.extend_from_slice(&json);
        };
        let unk_hash = sha256_hex(b"unk-payload");
        push_frame(
            &mut seed_frames,
            &OutboxIntent {
                request_id: "req-unk-early".to_owned(),
                account_id: "acct-j".to_owned(),
                op: "smtp.send".to_owned(),
                payload_sha256: unk_hash,
                state: OutboxState::Unknown,
                receipt_id: None,
            },
        );
        let inflight_hash = sha256_hex(b"inflight-payload");
        push_frame(
            &mut seed_frames,
            &OutboxIntent {
                request_id: "req-inflight-early".to_owned(),
                account_id: "acct-j".to_owned(),
                op: "smtp.send".to_owned(),
                payload_sha256: inflight_hash,
                state: OutboxState::IntentLogged,
                receipt_id: None,
            },
        );
        let mut idx = 0usize;
        while seed_frames.len() <= MAX_JOURNAL_BYTES + 1 {
            let filler_id = format!("req-old-{idx:06}");
            push_frame(
                &mut seed_frames,
                &OutboxIntent {
                    request_id: filler_id,
                    account_id: "acct-j".to_owned(),
                    op: "smtp.send".to_owned(),
                    payload_sha256: format!("{idx:064x}"),
                    state: OutboxState::Confirmed,
                    receipt_id: Some(format!("rcpt-{idx}")),
                },
            );
            idx += 1;
        }
        let recent_confirmed_hash = sha256_hex(b"recent-confirmed-payload");
        push_frame(
            &mut seed_frames,
            &OutboxIntent {
                request_id: "req-confirmed-recent".to_owned(),
                account_id: "acct-j".to_owned(),
                op: "smtp.send".to_owned(),
                payload_sha256: recent_confirmed_hash,
                state: OutboxState::Confirmed,
                receipt_id: Some("rcpt-recent".to_owned()),
            },
        );
        let journal_path = dir.join(JOURNAL_FILE);
        fs::write(&journal_path, &seed_frames).unwrap();
        assert!(fs::metadata(&journal_path).unwrap().len() > MAX_JOURNAL_BYTES as u64);

        // 2. Loading > 16 MiB journal must NOT silently return an empty journal; it must preserve
        //    Unknown quarantine, IntentLogged isolation, and recent Confirmed idempotency keys,
        //    and compact the file below MAX_JOURNAL_BYTES.
        let mut loaded = OutboxJournal::load(Some(&dir));
        let unk_retry = loaded.prepare(
            Some(&dir),
            "req-unk-reissue",
            "acct-j",
            "smtp.send",
            b"unk-payload",
        );
        assert!(
            unk_retry.is_err(),
            "Unknown quarantine must survive > 16 MiB journal load"
        );
        let recent_replay = loaded
            .prepare(
                Some(&dir),
                "req-confirmed-recent",
                "acct-j",
                "smtp.send",
                b"recent-confirmed-payload",
            )
            .expect("recent Confirmed idempotency key must survive > 16 MiB load");
        assert_eq!(recent_replay.state, OutboxState::Confirmed);
        assert_eq!(recent_replay.receipt_id.as_deref(), Some("rcpt-recent"));

        // 3. Unsettled IntentLogged must block both same requestId and reissued requestId with same tuple.
        let same_inflight = loaded.prepare(
            Some(&dir),
            "req-inflight-early",
            "acct-j",
            "smtp.send",
            b"inflight-payload",
        );
        assert!(
            same_inflight.is_err(),
            "unsettled IntentLogged must block duplicate send on same requestId"
        );
        let reissue_inflight = loaded.prepare(
            Some(&dir),
            "req-inflight-reissue",
            "acct-j",
            "smtp.send",
            b"inflight-payload",
        );
        assert!(
            reissue_inflight.is_err(),
            "unsettled IntentLogged must block duplicate send on reissued requestId"
        );
        assert!(
            fs::metadata(&journal_path).unwrap().len() <= MAX_JOURNAL_BYTES as u64,
            "compacted journal on disk must fit within MAX_JOURNAL_BYTES"
        );

        // 4. Reloading the compacted journal from disk preserves all keys and FailedPreSend allows retry.
        let mut reloaded = OutboxJournal::load(Some(&dir));
        assert!(reloaded
            .prepare(
                Some(&dir),
                "req-unk-reissue-2",
                "acct-j",
                "smtp.send",
                b"unk-payload",
            )
            .is_err());
        assert!(reloaded
            .prepare(
                Some(&dir),
                "req-inflight-reissue-2",
                "acct-j",
                "smtp.send",
                b"inflight-payload",
            )
            .is_err());
        let recent_replay_2 = reloaded
            .prepare(
                Some(&dir),
                "req-confirmed-recent",
                "acct-j",
                "smtp.send",
                b"recent-confirmed-payload",
            )
            .unwrap();
        assert_eq!(recent_replay_2.state, OutboxState::Confirmed);

        let pre_send = reloaded
            .prepare(
                Some(&dir),
                "req-fail-pre",
                "acct-j",
                "smtp.send",
                b"pre-send-payload",
            )
            .unwrap();
        assert_eq!(pre_send.state, OutboxState::IntentLogged);
        reloaded
            .record_outcome(Some(&dir), "req-fail-pre", OutboxState::FailedPreSend, None)
            .unwrap();
        let retried_after_pre = reloaded
            .prepare(
                Some(&dir),
                "req-fail-pre",
                "acct-j",
                "smtp.send",
                b"pre-send-payload",
            )
            .unwrap();
        assert_eq!(retried_after_pre.state, OutboxState::IntentLogged);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_outgoing_from_rejects_malformed_account_email_and_control_chars() {
        let base = AccountRecord {
            id: "acct-from-test".into(),
            email: "sender@example.test".into(),
            username: "sender@example.test".into(),
            profile: "custom".into(),
            imap_host: "127.0.0.1".into(),
            imap_port: 993,
            imap_tls: true,
            smtp_host: "127.0.0.1".into(),
            smtp_port: 465,
            smtp_tls: true,
            delimiter: "/".into(),
            auth_error: None,
            created_at: 1000,
            display_name: Some("Sender".into()),
            label: None,
            auth_kind: "password".into(),
            mail_transport: "imap".into(),
            gmail_generation: None,
            send_as_json: None,
        };
        assert_eq!(
            validate_outgoing_from(&base, None, None).unwrap(),
            ("sender@example.test".to_owned(), "Sender".to_owned())
        );

        for bad_email in [
            "sender@example.test\r\nRCPT TO:<evil@attacker.test>",
            "sender@example.test\n",
            "sender@example.test\0",
            "<sender@example.test>",
            "Sender <sender@example.test>",
            "sender@example.test>",
            "not-an-email",
            "",
        ] {
            let mut acct = base.clone();
            acct.email = bad_email.to_owned();
            let err = validate_outgoing_from(&acct, None, None).unwrap_err();
            assert_eq!(
                err["value"]["error"]["code"], "invalid_from",
                "must reject account.email={bad_email:?}"
            );
        }

        let nul_req = validate_outgoing_from(&base, Some("sender@example.test\0"), None)
            .unwrap_err();
        assert_eq!(nul_req["value"]["error"]["code"], "invalid_from");
    }

    #[test]
    fn r10_remove_account_cleans_attachment_bytes_and_zip_attachments() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r10-rm-att-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        let mut db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL);
             CREATE TABLE attachment_bytes (
                 account_id TEXT NOT NULL,
                 email_id TEXT NOT NULL,
                 attachment_id TEXT NOT NULL,
                 filename TEXT,
                 mime TEXT,
                 data BLOB NOT NULL,
                 PRIMARY KEY (account_id, email_id, attachment_id)
             );
             CREATE TABLE zip_attachments (
                 account_id TEXT NOT NULL,
                 email_id TEXT NOT NULL,
                 attachment_id TEXT NOT NULL,
                 filename TEXT,
                 data BLOB NOT NULL,
                 PRIMARY KEY (account_id, email_id, attachment_id)
             );
             INSERT INTO accounts (id, email) VALUES ('acct-1', 'a1@ex.test'), ('acct-2', 'a2@ex.test');
             INSERT INTO messages (id, account_id) VALUES ('m-1', 'acct-1'), ('m-2', 'acct-2');
             INSERT INTO attachment_bytes VALUES ('acct-1', 'm-1', 'att-1', 'a.txt', 'text/plain', X'61'),
                                                 ('acct-2', 'm-2', 'att-2', 'b.txt', 'text/plain', X'62');
             INSERT INTO zip_attachments VALUES ('acct-1', 'm-1', 'z-1', 'a.zip', X'504b'),
                                                ('acct-2', 'm-2', 'z-2', 'b.zip', X'504b');",
        )
        .unwrap();

        remove_account(&mut db, "acct-1").unwrap();

        let count = |conn: &Connection, table: &str, acct: &str| -> i64 {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE account_id = ?1"),
                [acct],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count(&db, "attachment_bytes", "acct-1"), 0);
        assert_eq!(count(&db, "zip_attachments", "acct-1"), 0);
        assert_eq!(count(&db, "attachment_bytes", "acct-2"), 1);
        assert_eq!(count(&db, "zip_attachments", "acct-2"), 1);

        // Removing an account when attachment_bytes / zip_attachments tables are absent must still succeed.
        db.execute_batch("DROP TABLE attachment_bytes; DROP TABLE zip_attachments;")
            .unwrap();
        remove_account(&mut db, "acct-2").unwrap();
        let remaining_accts: i64 = db
            .query_row("SELECT COUNT(*) FROM accounts WHERE id = 'acct-2'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(remaining_accts, 0);

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r10_w2_remove_account_cleans_blocked_sender_rules() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
             CREATE TABLE blocked_sender_rules (
                 account_id TEXT NOT NULL,
                 rule_id TEXT NOT NULL,
                 sender_email TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 PRIMARY KEY (account_id, rule_id)
             );
             INSERT INTO accounts (id, email) VALUES ('acct-1', 'a1@ex.test'), ('acct-2', 'a2@ex.test');
             INSERT INTO blocked_sender_rules VALUES
                 ('acct-1', 'rule-1', 'spam@bad.test', 100),
                 ('acct-1', 'rule-2', 'phish@bad.test', 101),
                 ('acct-2', 'rule-3', 'other@bad.test', 102);",
        )
        .unwrap();

        remove_account(&mut db, "acct-1").unwrap();
        let acct1_rules: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM blocked_sender_rules WHERE account_id = 'acct-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let acct2_rules: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM blocked_sender_rules WHERE account_id = 'acct-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(acct1_rules, 0);
        assert_eq!(acct2_rules, 1);

        db.execute_batch("DROP TABLE blocked_sender_rules;").unwrap();
        remove_account(&mut db, "acct-2").unwrap();
    }

    #[test]
    fn r10_w2_draft_send_updates_drafts_and_sent_folder_totals() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
             CREATE TABLE folders (
                 account_id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 name TEXT NOT NULL,
                 well_known TEXT,
                 provider_id TEXT,
                 unread INTEGER NOT NULL DEFAULT 0,
                 total INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL DEFAULT 0,
                 uid_validity INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 rfc_message_id TEXT,
                 in_reply_to TEXT,
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 from_address TEXT,
                 from_display_name TEXT,
                 to_json TEXT NOT NULL DEFAULT '[]',
                 cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]',
                 recipient_headers_json TEXT,
                 html_body TEXT,
                 text_body TEXT,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 attachments_json TEXT NOT NULL DEFAULT '[]',
                 date_iso TEXT NOT NULL DEFAULT '',
                 list_sort_ts INTEGER NOT NULL DEFAULT 0,
                 unread INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0,
                 draft_pending INTEGER NOT NULL DEFAULT 0,
                 body_complete INTEGER NOT NULL DEFAULT 0,
                 has_body INTEGER NOT NULL DEFAULT 0,
                 gmail_id TEXT,
                 gmail_draft_id TEXT,
                 list_unsubscribe_json TEXT
             );
             INSERT INTO accounts VALUES ('acct-1', 'owner@ex.test');
             INSERT INTO folders VALUES
                 ('acct-1', 'Drafts', 'Drafts', 'drafts', 'DRAFT', 0, 2),
                 ('acct-1', 'Sent', 'Sent', 'sentitems', 'SENT', 0, 1);
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id,
                 subject, from_addr, to_json, date_iso, is_draft, gmail_id, gmail_draft_id
             ) VALUES
                 ('d-1', 'acct-1', 'Drafts', 41, 71, 't1', '<m1@ex.test>', 'S1', 'owner@ex.test', '[]', '2026-12-10T00:00:00Z', 1, 'gm-d1', 'gdraft-1'),
                 ('d-2', 'acct-1', 'Drafts', 42, 71, 't2', '<m2@ex.test>', 'S2', 'owner@ex.test', '[]', '2026-12-10T00:01:00Z', 1, NULL, NULL),
                 ('s-1', 'acct-1', 'Sent', 10, 72, 't0', '<s1@ex.test>', 'Prev', 'owner@ex.test', '[]', '2026-12-09T00:00:00Z', 0, NULL, NULL);",
        )
        .unwrap();

        let bad_rev = "0".repeat(64);
        assert_eq!(
            cleanup_submitted_draft_with_remote(&db, "acct-1", Some("d-1"), Some(&bad_rev)),
            (false, None)
        );
        let rev = sha256_hex(b"d-1");
        let (ok_clean, remote_ref) =
            cleanup_submitted_draft_with_remote(&db, "acct-1", Some("d-1"), Some(&rev));
        assert!(ok_clean);
        assert_eq!(
            remote_ref,
            Some(SubmittedDraftRemoteRef {
                folder_path: "Drafts".to_owned(),
                uid: 41,
                uid_validity: 71,
                gmail_id: Some("gm-d1".to_owned()),
                gmail_draft_id: Some("gdraft-1".to_owned()),
            })
        );

        let drafts_total: i64 = db
            .query_row(
                "SELECT total FROM folders WHERE account_id = 'acct-1' AND path = 'Drafts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(drafts_total, 1);

        let sent_id = file_sent_message_locally(
            &db,
            &SentMessageLocal {
                account_id: "acct-1",
                rfc_message_id: "<new@ex.test>",
                from_addr: "owner@ex.test",
                from_display_name: "Owner",
                to_list: &["dest@ex.test".to_owned()],
                cc_list: &[],
                bcc_list: &[],
                in_reply_to: None,
                thread_id: Some("t1"),
                subject: "S1",
                html_body: "<p>Hi</p>",
                text_body: "Hi",
                has_attachments: false,
                attachments_json: "[]",
                gmail_id: Some("gm-sent-1"),
            },
        );
        assert!(sent_id.is_some());
        let sent_total: i64 = db
            .query_row(
                "SELECT total FROM folders WHERE account_id = 'acct-1' AND path = 'Sent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sent_total, 2);
    }

    #[test]
    fn r10_w2_upsert_account_refuses_password_overwrite_of_oauth_or_gmail_api() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                 id TEXT PRIMARY KEY,
                 email TEXT NOT NULL,
                 username TEXT,
                 profile TEXT,
                 imap_host TEXT,
                 imap_port INTEGER,
                 imap_tls INTEGER,
                 smtp_host TEXT,
                 smtp_port INTEGER,
                 smtp_tls INTEGER,
                 delimiter TEXT,
                 auth_error TEXT,
                 created_at INTEGER,
                 display_name TEXT,
                 auth_kind TEXT,
                 mail_transport TEXT
             );
             INSERT INTO accounts (
                 id, email, username, profile, imap_host, imap_port, imap_tls,
                 smtp_host, smtp_port, smtp_tls, delimiter, created_at, auth_kind, mail_transport
             ) VALUES (
                 'acct-oa', 'User@Gmail.com', 'User@Gmail.com', 'gmail', 'imap.gmail.com', 993, 1,
                 'smtp.gmail.com', 465, 1, '/', 1000, 'oauth2', 'gmail_api'
             );",
        )
        .unwrap();

        let input_existing = UpsertAccountInput {
            id: "acct-oa",
            email: "user@gmail.com",
            username: "user@gmail.com",
            profile: "gmail",
            imap_host: "imap.gmail.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.gmail.com",
            smtp_port: 465,
            smtp_tls: true,
            delimiter: "/",
            auth_kind: "password",
            mail_transport: "imap",
            display_name: None,
            created_at: 2000,
        };
        let err = upsert_account_and_folders(&mut db, true, &input_existing, None, false)
            .expect_err("must refuse overwriting gmail_api with password imap");
        assert_eq!(err["value"]["error"]["code"], "conflict");

        let input_new_same_email = UpsertAccountInput {
            id: "imap-dup",
            ..input_existing
        };
        let err_dup =
            upsert_account_and_folders(&mut db, false, &input_new_same_email, None, false)
                .expect_err("must refuse inserting password imap row for existing oauth email");
        assert_eq!(err_dup["value"]["error"]["code"], "conflict");

        let row = account_by_id(&db, "acct-oa").unwrap();
        assert_eq!(row.auth_kind, "oauth2");
        assert_eq!(row.mail_transport, "gmail_api");
    }

    #[test]
    fn r10_w2_sync_preserves_complete_non_draft_attachments_across_upsert_and_gmail_reconcile() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                well_known TEXT, provider_id TEXT, unread INTEGER DEFAULT 0,
                total INTEGER DEFAULT 0, synced_at INTEGER,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                bcc_json TEXT NOT NULL DEFAULT '[]', recipient_headers_json TEXT,
                date_iso TEXT NOT NULL DEFAULT '', list_sort_ts INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0,
                attachments_json TEXT NOT NULL DEFAULT '[]',
                html_body TEXT, text_body TEXT, body_complete INTEGER NOT NULL DEFAULT 0,
                has_body INTEGER, gmail_id TEXT, list_unsubscribe_json TEXT
             );
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
             VALUES ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                    ('g1', 'Drafts', 'Drafts', 'drafts', 'DRAFT');
             INSERT INTO messages (
                id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                from_addr, to_json, date_iso, list_sort_ts, is_draft, draft_pending,
                has_attachments, attachments_json, html_body, text_body, body_complete, gmail_id
             ) VALUES
                ('g1:gm-sig', 'g1', 'INBOX', 1, 1, 't1', 'Sig', 's', 'a@ex', '[]', '2026-12-10T00:00:00Z', 100, 0, 0, 0, '[]', '<p>ok</p>', 'ok', 1, 'gm-sig'),
                ('g1:gm-mix', 'g1', 'INBOX', 2, 1, 't2', 'Mix', 's', 'a@ex', '[]', '2026-12-10T00:00:00Z', 101, 0, 0, 1, '[{\"filename\":\"report.pdf\"}]', '<p>ok</p>', 'ok', 1, 'gm-mix'),
                ('g1:gm-inc', 'g1', 'INBOX', 3, 1, 't3', 'Inc', 's', 'a@ex', '[]', '2026-12-10T00:00:00Z', 102, 0, 0, 0, '[]', NULL, 's', 0, 'gm-inc'),
                ('g1:Drafts:gm-srv-draft', 'g1', 'Drafts', 4, 1, 't4', 'Draft', 's', 'a@ex', '[]', '2026-12-10T00:00:00Z', 103, 1, 0, 0, '[]', '<p>d</p>', 'd', 1, 'gm-srv-draft');",
        )
        .unwrap();

        let ghost_sig = "[{\"filename\":\"sig.png\"}]";
        let ghost_mix = "[{\"filename\":\"logo.png\"},{\"filename\":\"report.pdf\"}]";
        let draft_att = "[{\"filename\":\"draft-spec.pdf\"}]";
        let inc_att = "[{\"filename\":\"inc.pdf\"}]";

        // 1. Direct upsert_synced_message (build_compact_upsert_synced_sql ON CONFLICT path)
        let base_msg = SyncedMessage {
            id: "g1:gm-sig",
            account_id: "g1",
            folder_path: "INBOX",
            uid: 1,
            uid_validity: 1,
            thread_id: "t1",
            rfc_message_id: None,
            in_reply_to: None,
            subject: "Sig",
            snippet: "s",
            from_addr: "a@ex",
            from_address: "a@ex",
            from_display_name: "",
            to_json: "[]",
            cc_json: "[]",
            recipient_headers_json: "{\"replyTo\":[]}",
            date_iso: "2026-12-10T00:00:00Z",
            list_sort_ts: 100,
            unread: false,
            is_draft: false,
            text_body: Some("s"),
            html_body: None,
            has_attachments: true,
            attachments_json: Some(ghost_sig),
            body_complete: false,
            gmail_id: Some("gm-sig"),
            list_unsubscribe_json: None,
        };
        upsert_synced_message(&db, &base_msg).unwrap();
        upsert_synced_message(
            &db,
            &SyncedMessage {
                id: "g1:gm-mix",
                thread_id: "t2",
                subject: "Mix",
                attachments_json: Some(ghost_mix),
                gmail_id: Some("gm-mix"),
                ..base_msg
            },
        )
        .unwrap();
        // Server draft (is_draft = 1, draft_pending = 0) with body_complete = 1 MUST still accept attachment updates.
        upsert_synced_message(
            &db,
            &SyncedMessage {
                id: "g1:Drafts:gm-srv-draft",
                folder_path: "Drafts",
                thread_id: "t4",
                subject: "Draft",
                is_draft: true,
                attachments_json: Some(draft_att),
                gmail_id: Some("gm-srv-draft"),
                ..base_msg
            },
        )
        .unwrap();

        let (sig_has, sig_json): (i64, String) = db
            .query_row(
                "SELECT has_attachments, attachments_json FROM messages WHERE id = 'g1:gm-sig'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((sig_has, sig_json.as_str()), (0, "[]"));
        let (mix_has, mix_json): (i64, String) = db
            .query_row(
                "SELECT has_attachments, attachments_json FROM messages WHERE id = 'g1:gm-mix'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((mix_has, mix_json.as_str()), (1, "[{\"filename\":\"report.pdf\"}]"));
        let (draft_has, draft_json): (i64, String) = db
            .query_row(
                "SELECT has_attachments, attachments_json FROM messages WHERE id = 'g1:Drafts:gm-srv-draft'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((draft_has, draft_json.as_str()), (1, draft_att));

        // 2. reconcile_gmail_folder_sync path (extended = true): preserves complete non-draft, updates incomplete row & server draft.
        let inbox_msgs = vec![
            base_msg.clone(),
            SyncedMessage {
                id: "g1:gm-mix",
                thread_id: "t2",
                subject: "Mix",
                attachments_json: Some(ghost_mix),
                gmail_id: Some("gm-mix"),
                ..base_msg
            },
            SyncedMessage {
                id: "g1:gm-inc",
                thread_id: "t3",
                subject: "Inc",
                attachments_json: Some(inc_att),
                gmail_id: Some("gm-inc"),
                ..base_msg
            },
        ];
        reconcile_gmail_folder_sync(
            &mut db,
            "g1",
            "INBOX",
            "INBOX",
            false,
            false,
            &HashSet::new(),
            &[],
            &[],
            &inbox_msgs,
        )
        .unwrap();

        let (sig_has2, sig_json2): (i64, String) = db
            .query_row(
                "SELECT has_attachments, attachments_json FROM messages WHERE id = 'g1:gm-sig'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((sig_has2, sig_json2.as_str()), (0, "[]"));
        let (mix_has2, mix_json2): (i64, String) = db
            .query_row(
                "SELECT has_attachments, attachments_json FROM messages WHERE id = 'g1:gm-mix'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((mix_has2, mix_json2.as_str()), (1, "[{\"filename\":\"report.pdf\"}]"));
        let (inc_has, inc_json): (i64, String) = db
            .query_row(
                "SELECT has_attachments, attachments_json FROM messages WHERE id = 'g1:gm-inc'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((inc_has, inc_json.as_str()), (1, inc_att));

        // 3. Complete non-draft row DOES update when incoming msg has body_complete = true.
        let full_att = "[{\"filename\":\"updated-full.pdf\"}]";
        upsert_synced_message(
            &db,
            &SyncedMessage {
                attachments_json: Some(full_att),
                body_complete: true,
                ..base_msg
            },
        )
        .unwrap();
        let (sig_has3, sig_json3): (i64, String) = db
            .query_row(
                "SELECT has_attachments, attachments_json FROM messages WHERE id = 'g1:gm-sig'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((sig_has3, sig_json3.as_str()), (1, full_att));
    }

    #[test]
    fn outbox_journal_concurrent_instances_deduplicate_same_request_and_tuple() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-r13-w4b-outbox-dedup-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Sequential stale-snapshot check across two pre-loaded instances:
        //    same requestId and reissued requestId with same tuple must both be rejected.
        let mut j1 = OutboxJournal::load(Some(&dir));
        let mut j2 = OutboxJournal::load(Some(&dir));
        let first = j1
            .prepare(
                Some(&dir),
                "req-seq-1",
                "acct-1",
                "smtp.send",
                b"payload-seq",
            )
            .unwrap();
        assert_eq!(first.state, OutboxState::IntentLogged);
        let dup_same_id = j2
            .prepare(
                Some(&dir),
                "req-seq-1",
                "acct-1",
                "smtp.send",
                b"payload-seq",
            )
            .unwrap_err();
        assert_eq!(
            dup_same_id["value"]["error"]["code"],
            "unknown_mutation_quarantined"
        );
        let dup_reissued_id = j2
            .prepare(
                Some(&dir),
                "req-seq-2",
                "acct-1",
                "smtp.send",
                b"payload-seq",
            )
            .unwrap_err();
        assert_eq!(
            dup_reissued_id["value"]["error"]["code"],
            "unknown_mutation_quarantined"
        );

        // Once j1 confirms on disk, j2 (loaded before j1.prepare) replays Confirmed without appending.
        j1.record_outcome(
            Some(&dir),
            "req-seq-1",
            OutboxState::Confirmed,
            Some("rcpt-seq-1".to_owned()),
        )
        .unwrap();
        let replay = j2
            .prepare(
                Some(&dir),
                "req-seq-1",
                "acct-1",
                "smtp.send",
                b"payload-seq",
            )
            .unwrap();
        assert_eq!(replay.state, OutboxState::Confirmed);
        assert_eq!(replay.receipt_id.as_deref(), Some("rcpt-seq-1"));

        // 2. Concurrent threads loading independent OutboxJournal instances for the same profile dir
        //    must admit at most one IntentLogged frame for a given payload/requestId.
        let worker_count = 8usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(worker_count));
        let mut handles = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let dir_c = dir.clone();
            let barrier_c = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut journal = OutboxJournal::load(Some(&dir_c));
                barrier_c.wait();
                let req_id = if idx % 2 == 0 {
                    "req-race-shared".to_owned()
                } else {
                    format!("req-race-{idx}")
                };
                journal.prepare(
                    Some(&dir_c),
                    &req_id,
                    "acct-race",
                    "smtp.send",
                    b"payload-race",
                )
            }));
        }
        let mut ok_count = 0usize;
        let mut err_count = 0usize;
        for h in handles {
            match h.join().unwrap() {
                Ok(intent) => {
                    assert_eq!(intent.state, OutboxState::IntentLogged);
                    ok_count += 1;
                }
                Err(err) => {
                    assert_eq!(
                        err["value"]["error"]["code"],
                        "unknown_mutation_quarantined"
                    );
                    err_count += 1;
                }
            }
        }
        assert_eq!(ok_count, 1);
        assert_eq!(err_count, worker_count - 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bg_body_1_upsert_resets_body_retry_blocked_only_when_remote_identity_changes() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0,
                uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '',
                rfc_message_id TEXT,
                subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                to_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL DEFAULT '',
                list_sort_ts INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0,
                text_body TEXT,
                body_complete INTEGER NOT NULL DEFAULT 0,
                gmail_id TEXT
            );",
        )
        .unwrap();
        ensure_messages_sync_columns(&db);
        let cols = table_columns(&db, "messages");
        assert!(cols.contains("body_retry_blocked"));
        assert!(cols.contains("body_warning"));

        db.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, body_complete, body_retry_blocked, body_warning, gmail_id)
             VALUES
                ('im-1:imap:1:10', 'im-1', 'INBOX', 10, 1, 't1', 'Subj', 'snip', 'a@ex', '2026-12-15T00:00:00Z', 100, 'snip', 0, 1, 'Reached the 3 MiB source limit; available content is kept.', NULL),
                ('gm-1:msg-1', 'gm-1', 'INBOX', 100, 1, 't2', 'SubjG', 'snip', 'a@ex', '2026-12-15T00:00:00Z', 101, 'snip', 0, 1, 'Reached the 3 MiB source limit; available content is kept.', 'gid-1');",
        )
        .unwrap();

        let base_imap = SyncedMessage {
            id: "im-1:imap:1:10",
            account_id: "im-1",
            folder_path: "INBOX",
            uid: 10,
            uid_validity: 1,
            thread_id: "t1",
            rfc_message_id: None,
            in_reply_to: None,
            subject: "Subj",
            snippet: "snip",
            from_addr: "a@ex",
            from_address: "a@ex",
            from_display_name: "",
            to_json: "[]",
            cc_json: "[]",
            recipient_headers_json: "{\"replyTo\":[]}",
            date_iso: "2026-12-15T00:00:00Z",
            list_sort_ts: 100,
            unread: false,
            is_draft: false,
            text_body: Some("snip"),
            html_body: None,
            has_attachments: false,
            attachments_json: None,
            body_complete: false,
            gmail_id: None,
            list_unsubscribe_json: None,
        };
        // Same IMAP (uid, uid_validity) preserves body_retry_blocked=1 and body_warning.
        upsert_synced_message(&db, &base_imap).unwrap();
        let (im_blocked, im_warn): (i64, String) = db
            .query_row(
                "SELECT body_retry_blocked, COALESCE(body_warning, '') FROM messages WHERE id = 'im-1:imap:1:10'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(im_blocked, 1);
        assert!(im_warn.contains("3 MiB"));

        // Same Gmail gmail_id preserves body_retry_blocked=1 even if synthetic uid differs.
        let same_gmail = SyncedMessage {
            id: "gm-1:msg-1",
            account_id: "gm-1",
            uid: 999,
            uid_validity: 1,
            gmail_id: Some("gid-1"),
            ..base_imap
        };
        upsert_synced_message(&db, &same_gmail).unwrap();
        let gm_blocked: i64 = db
            .query_row(
                "SELECT body_retry_blocked FROM messages WHERE id = 'gm-1:msg-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gm_blocked, 1);

        // Changed IMAP uid resets body_retry_blocked=0 and clears body_warning.
        let changed_imap = SyncedMessage {
            uid: 11,
            ..base_imap
        };
        upsert_synced_message(&db, &changed_imap).unwrap();
        let (im_blocked_after, im_warn_after): (i64, String) = db
            .query_row(
                "SELECT body_retry_blocked, COALESCE(body_warning, '') FROM messages WHERE id = 'im-1:imap:1:10'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(im_blocked_after, 0);
        assert_eq!(im_warn_after, "");

        // Changed Gmail gmail_id resets body_retry_blocked=0 and clears body_warning.
        let changed_gmail = SyncedMessage {
            gmail_id: Some("gid-2"),
            ..same_gmail
        };
        upsert_synced_message(&db, &changed_gmail).unwrap();
        let (gm_blocked_after, gm_warn_after): (i64, String) = db
            .query_row(
                "SELECT body_retry_blocked, COALESCE(body_warning, '') FROM messages WHERE id = 'gm-1:msg-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(gm_blocked_after, 0);
        assert_eq!(gm_warn_after, "");
    }

    #[test]
    fn me1_open_mail_db_enables_prepared_statement_cache_and_preserves_delete_mode() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-me1-stmt-cache-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let init = Connection::open(&db_path).unwrap();
            init.execute_batch("CREATE TABLE kv (k INTEGER PRIMARY KEY, v TEXT);")
                .unwrap();
        }

        let db = open_mail_db(Some(&dir)).unwrap();
        assert_eq!(MAIL_DB_PREPARED_STATEMENT_CACHE_CAPACITY, 64);
        let timeout_ms: i64 = db
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(timeout_ms, 5_000);
        let journal_mode: String = db
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert!(journal_mode.eq_ignore_ascii_case("delete"));
        let trusted_schema: i64 = db
            .query_row("PRAGMA trusted_schema", [], |row| row.get(0))
            .unwrap();
        assert_eq!(trusted_schema, 0);

        // Exercise >16 distinct statements through prepare_cached to verify expanded cache capacity.
        for i in 0..32i64 {
            let sql = format!("SELECT {i}");
            let mut stmt = db.prepare_cached(&sql).unwrap();
            let val: i64 = stmt.query_row([], |r| r.get(0)).unwrap();
            assert_eq!(val, i);
        }

        let ro = open_mail_db_readonly(Some(&dir)).unwrap();
        let mut ro_stmt = ro.prepare_cached("SELECT COUNT(*) FROM kv").unwrap();
        let cnt: i64 = ro_stmt.query_row([], |r| r.get(0)).unwrap();
        assert_eq!(cnt, 0);

        drop(ro_stmt);
        drop(ro);
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn me1_batch_upsert_splits_large_batches_into_multiple_short_commits() {
        let mut db = Connection::open_in_memory().unwrap();
        db.set_prepared_statement_cache_capacity(MAIL_DB_PREPARED_STATEMENT_CACHE_CAPACITY);
        db.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL,
                uid_validity INTEGER NOT NULL,
                thread_id TEXT NOT NULL,
                rfc_message_id TEXT,
                subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT,
                from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL,
                list_sort_ts INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0,
                text_body TEXT,
                body_complete INTEGER NOT NULL DEFAULT 1,
                gmail_id TEXT
            );",
        )
        .unwrap();

        let rows: Vec<(String, String, String, i64)> = (0..150)
            .map(|i| {
                (
                    format!("acct-me1:gm-{i}"),
                    format!("gm-{i}"),
                    format!("Microbatch Subject {i}"),
                    1_700_000_000_000 + i,
                )
            })
            .collect();
        let batch: Vec<SyncedMessage<'_>> = rows
            .iter()
            .map(|(id, gid, subj, ts)| SyncedMessage {
                id,
                account_id: "acct-me1",
                folder_path: "INBOX",
                uid: *ts % 1_000_000_000,
                uid_validity: 1,
                thread_id: gid,
                rfc_message_id: None,
                in_reply_to: None,
                subject: subj,
                snippet: "snippet",
                from_addr: "Sender <sender@example.test>",
                from_address: "sender@example.test",
                from_display_name: "Sender",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-23T00:00:00.000Z",
                list_sort_ts: *ts,
                unread: true,
                is_draft: false,
                text_body: Some("body"),
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: true,
                gmail_id: Some(gid),
                list_unsubscribe_json: None,
            })
            .collect();

        // 150 rows with cap=64 splits into 3 short commits (64 + 64 + 22).
        let (written, tx_count) = upsert_synced_messages_batch_with_limits(
            &mut db,
            &batch,
            SYNC_WRITE_MICRO_BATCH_MAX_ITEMS,
            SYNC_WRITE_MICRO_BATCH_BUDGET,
        )
        .unwrap();
        assert_eq!(written, 150);
        assert_eq!(tx_count, 3);
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 150);

        // Idempotent re-upsert with zero time budget flushes every row into its own commit.
        let (re_written, time_split_txs) =
            upsert_synced_messages_batch_with_limits(&mut db, &batch[..5], 64, Duration::ZERO)
                .unwrap();
        assert_eq!(re_written, 5);
        assert_eq!(time_split_txs, 5);
        let count_after: i64 = db
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_after, 150);
    }

    #[test]
    fn me1_reconcile_gmail_folder_page_micro_batches_and_preserves_counts_and_guards() {
        let mut db = Connection::open_in_memory().unwrap();
        db.set_prepared_statement_cache_capacity(MAIL_DB_PREPARED_STATEMENT_CACHE_CAPACITY);
        db.execute_batch(
            "CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                well_known TEXT,
                total INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0,
                synced_at INTEGER,
                PRIMARY KEY (account_id, path)
            );
            CREATE TABLE gmail_messages (
                account_id TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                labels_json TEXT NOT NULL,
                local_uid INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, provider_id)
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL,
                uid_validity INTEGER NOT NULL,
                thread_id TEXT NOT NULL,
                rfc_message_id TEXT,
                subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT,
                from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL,
                list_sort_ts INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0,
                text_body TEXT,
                body_complete INTEGER NOT NULL DEFAULT 1,
                gmail_id TEXT
            );
            CREATE TABLE mail_actions (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                message_id TEXT NOT NULL,
                phase TEXT NOT NULL,
                receipt TEXT,
                intent_json TEXT NOT NULL,
                source_json TEXT NOT NULL
            );
            INSERT INTO folders (account_id, path, name, well_known)
            VALUES ('acct-g', 'INBOX', 'Inbox', 'inbox');
            INSERT INTO messages (
                id, account_id, folder_path, uid, uid_validity, thread_id,
                subject, snippet, from_addr, date_iso, list_sort_ts, unread, gmail_id
            ) VALUES (
                'acct-g:gid-0', 'acct-g', 'INBOX', 1, 1, 'gid-0',
                'Existing', 'snip', 'a@ex', '2026-12-23T00:00:00.000Z', 100, 0, 'gid-0'
            );
            INSERT INTO mail_actions (id, account_id, message_id, phase, intent_json, source_json)
            VALUES ('act-1', 'acct-g', 'acct-g:gid-0', 'accepted', '{\"kind\":\"read\",\"unread\":false}', '{}');",
        )
        .unwrap();

        let rows: Vec<(String, String, String, i64)> = (0..140)
            .map(|i| {
                (
                    format!("acct-g:gid-{i}"),
                    format!("gid-{i}"),
                    format!("Gmail Msg {i}"),
                    1_700_000_000_000 + i,
                )
            })
            .collect();
        let msgs: Vec<SyncedMessage<'_>> = rows
            .iter()
            .enumerate()
            .map(|(idx, (id, gid, subj, ts))| SyncedMessage {
                id,
                account_id: "acct-g",
                folder_path: "INBOX",
                uid: (idx as i64) + 1,
                uid_validity: 1,
                thread_id: gid,
                rfc_message_id: None,
                in_reply_to: None,
                subject: subj,
                snippet: "snippet",
                from_addr: "Sender <sender@example.test>",
                from_address: "sender@example.test",
                from_display_name: "Sender",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-23T00:00:00.000Z",
                list_sort_ts: *ts,
                unread: true,
                is_draft: false,
                text_body: Some("body"),
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: true,
                gmail_id: Some(gid),
                list_unsubscribe_json: None,
            })
            .collect();
        let listed_gids: HashSet<String> = rows.iter().map(|(_, g, _, _)| g.clone()).collect();
        let label_updates: Vec<(String, String)> = rows
            .iter()
            .map(|(_, g, _, _)| (g.clone(), "[\"INBOX\",\"UNREAD\"]".to_owned()))
            .collect();
        let mut pruned_dv = None;

        let tx_count = reconcile_gmail_folder_page_with_limits(
            &mut db,
            "acct-g",
            "INBOX",
            "INBOX",
            false,
            true,
            &listed_gids,
            &[],
            &label_updates,
            &msgs,
            &mut pruned_dv,
            SYNC_WRITE_MICRO_BATCH_MAX_ITEMS,
            SYNC_WRITE_MICRO_BATCH_BUDGET,
        )
        .unwrap();

        assert!(
            tx_count >= 4,
            "expected >=4 micro-batch commits for 140 labels + 140 messages, got {tx_count}"
        );
        assert!(pruned_dv.is_some());

        let (total, unread): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'acct-g' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // gid-0 was protected by pending read action (kept unread=0); remaining 139 are unread=1.
        assert_eq!(total, 140);
        assert_eq!(unread, 139);

        let protected_unread: i64 = db
            .query_row(
                "SELECT unread FROM messages WHERE id = 'acct-g:gid-0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(protected_unread, 0);
    }

    #[test]
    fn w8_reconcile_imap_folder_list_prunes_stale_folder_messages_and_keeps_pending_drafts() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, delimiter TEXT);
             CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                well_known TEXT,
                provider_id TEXT,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                draft_pending INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO accounts (id, delimiter) VALUES ('acc-1', '/'), ('acc-2', '/');
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
                ('acc-1', 'INBOX', 'INBOX', 'inbox', NULL),
                ('acc-1', 'Archive/Old', 'Old', NULL, NULL),
                ('acc-2', 'Archive/Old', 'Old', NULL, NULL);
             INSERT INTO messages (id, account_id, folder_path, draft_pending) VALUES
                ('m-inbox', 'acc-1', 'INBOX', 0),
                ('m-stale-orphan', 'acc-1', 'Archive/Old', 0),
                ('m-stale-draft', 'acc-1', 'Archive/Old', 1),
                ('m-other-acct', 'acc-2', 'Archive/Old', 0);",
        )
        .unwrap();

        reconcile_imap_folder_list(
            &mut db,
            "acc-1",
            "/",
            &[("INBOX".into(), "INBOX".into(), Some("inbox".into()), None)],
        )
        .unwrap();

        let remaining: Vec<String> = {
            let mut stmt = db
                .prepare("SELECT id FROM messages ORDER BY id")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            remaining,
            vec![
                "m-inbox".to_owned(),
                "m-other-acct".to_owned(),
                "m-stale-draft".to_owned(),
            ],
            "stale folder messages with draft_pending=0 must be pruned while keeping draft_pending=1 and other folders/accounts"
        );
    }

    #[test]
    fn w8_list_from_cache_joins_gmail_labels_without_n1() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                well_known TEXT,
                provider_id TEXT,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                subject TEXT,
                from_addr TEXT,
                from_address TEXT,
                from_display_name TEXT,
                date_iso TEXT,
                unread INTEGER NOT NULL DEFAULT 0,
                has_body INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT,
                snippet TEXT,
                list_sort_ts INTEGER NOT NULL DEFAULT 0,
                gmail_id TEXT,
                has_attachments INTEGER NOT NULL DEFAULT 0,
                attachments_json TEXT NOT NULL DEFAULT '[]'
             );
             CREATE TABLE gmail_messages (
                account_id TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                labels_json TEXT NOT NULL,
                PRIMARY KEY (account_id, provider_id)
             );
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
             VALUES ('g1', 'INBOX', 'INBOX', 'inbox', 'INBOX');
             INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES
                ('g1', 'gm-1', '[\"INBOX\",\"STARRED\"]'),
                ('g1', 'gm-trash', '[\"TRASH\"]');
             INSERT INTO messages (id, account_id, folder_path, subject, list_sort_ts, gmail_id) VALUES
                ('m1', 'g1', 'INBOX', 'With labels', 300, 'gm-1'),
                ('m2', 'g1', 'INBOX', 'No gmail row', 200, 'gm-missing'),
                ('m3', 'g1', 'INBOX', 'Empty gmail id', 100, ''),
                ('m4', 'g1', 'INBOX', 'Trashed filtered out', 50, 'gm-trash');",
        )
        .unwrap();

        let out = list_from_cache(&db, "g1", "INBOX", 20, 0);
        assert_eq!(out["total"], 3);
        let emails = out["emails"].as_array().unwrap();
        assert_eq!(emails.len(), 3);
        assert_eq!(emails[0]["id"], "m1");
        assert_eq!(emails[0]["labelIds"], json!(["INBOX", "STARRED"]));
        assert_eq!(emails[1]["id"], "m2");
        assert!(emails[1].get("labelIds").is_none());
        assert_eq!(emails[2]["id"], "m3");
        assert!(emails[2].get("labelIds").is_none());
    }

    #[test]
    fn w8_save_gmail_folder_sync_state_returns_err_on_readonly_db() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w8-sync-ro-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let rw = Connection::open(&db_path).unwrap();
            ensure_gmail_sync_table(&rw);
        }
        let ro = Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        let state = GmailFolderSyncState {
            history_id: "999".to_owned(),
            page_token: String::new(),
            initial_sync_done: true,
            horizon_days: Some(30),
            has_stored_horizon: true,
        };
        let err = save_gmail_folder_sync_state(&ro, "g1", "INBOX", &state, 1_700_000_000)
            .expect_err("read-only SQLite DB must surface an error instead of swallowing it");
        assert_eq!(err["value"]["success"], false);
        assert_eq!(err["value"]["error"]["code"], "storage");
        drop(ro);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p1_w4_a_http_client_gates_standard_no_redirect_to_https_with_loopback_http_fallback() {
        use morrow_ipc_dispatcher::runtime_seam::HttpClientHandle;
        use morrow_ipc_dispatcher::Window;
        use std::io::Write as _;
        use std::net::TcpListener;

        struct HttpsOnlyHost {
            client: Arc<reqwest::Client>,
        }

        impl SpokeHost for HttpsOnlyHost {
            fn profile_dir(&self) -> Option<&Path> {
                None
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _channel: &str, _payload: Value) {}
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
            fn http_client_handle(&self, profile: HttpProfile) -> Option<HttpClientHandle> {
                if profile == HttpProfile::StandardNoRedirect {
                    Some(HttpClientHandle::new(profile, Arc::clone(&self.client)))
                } else {
                    None
                }
            }
        }

        let https_only = Arc::new(
            reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        );
        let host = HttpsOnlyHost {
            client: Arc::clone(&https_only),
        };

        let rt = resolve_runtime_handle(Some(&host)).unwrap();

        // 1. HTTPS URL selects the host's https_only(true) StandardNoRedirect client.
        let https_client = resolve_http_client_for_url(Some(&host), "HTTPS://example.com/api").unwrap();
        let rejected = block_on_runtime(&rt, https_client.get("http://127.0.0.1:1/fail").send());
        assert!(
            rejected.is_err(),
            "StandardNoRedirect https_only client must reject plain http:// URLs"
        );

        // 2. Local http://127.0.0.1 URL selects the safe Policy::none() fallback and succeeds.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 512];
                let _ = std::io::Read::read(&mut stream, &mut req_buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        let http_url = format!("http://127.0.0.1:{}/ping", addr.port());
        let fallback_client = resolve_http_client_for_url(Some(&host), &http_url).unwrap();
        let status = block_on_runtime(&rt, async {
            let resp = fallback_client.get(&http_url).send().await.unwrap();
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap();
            (code, text)
        });
        server.join().unwrap();
        assert_eq!(status, (200, "ok".to_owned()));
    }

    #[test]
    fn p1_w4_a_host_mail_db_routes_dual_priority_and_preserves_wal() {
        use morrow_ipc_dispatcher::runtime_seam::StorageHandle;
        use morrow_ipc_dispatcher::Window;
        use morrow_storage_core::{EffectiveJournalMode, JournalPolicy, MailDbConfig};

        struct StorageHost {
            dir: std::path::PathBuf,
            engine: Arc<MailDbEngine>,
        }

        impl SpokeHost for StorageHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir)
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _channel: &str, _payload: Value) {}
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
            fn storage_handle(&self) -> Option<StorageHandle> {
                Some(Arc::clone(&self.engine).into_storage_handle())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "morrow-p1-w4-a-engine-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Arc::new(
            MailDbEngine::open(
                MailDbConfig::new(&dir, "mail.sqlite").with_policy(JournalPolicy::LiveWal),
            )
            .unwrap(),
        );
        let host = StorageHost {
            dir: dir.clone(),
            engine: Arc::clone(&engine),
        };

        with_host_mail_db_write(&host, WritePriority::Foreground, |conn| {
            conn.execute_batch("CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT NOT NULL);")
                .map_err(|_| fail("mail_db", "ddl failed"))?;
            conn.execute("INSERT INTO kv(k, v) VALUES ('fg', '1')", [])
                .map_err(|_| fail("mail_db", "fg insert failed"))?;
            Ok(())
        })
        .unwrap();

        with_host_mail_db_write(&host, WritePriority::Background, |conn| {
            conn.execute("INSERT INTO kv(k, v) VALUES ('bg', '2')", [])
                .map_err(|_| fail("mail_db", "bg insert failed"))?;
            Ok(())
        })
        .unwrap();

        let count: i64 = with_host_mail_db_read(&host, ReadLane::Fast, |conn| {
            conn.query_row("SELECT COUNT(*) FROM kv", [], |r| r.get(0))
                .map_err(|_| fail("mail_db", "count failed"))
        })
        .unwrap();
        assert_eq!(count, 2);

        let pre_stats = engine.stats();
        assert!(pre_stats.readers.fast_open);

        // Direct fallback open_mail_db must NOT force journal_mode back to DELETE.
        if pre_stats.effective_mode == EffectiveJournalMode::LiveWal {
            let direct = open_mail_db(Some(&dir)).unwrap();
            let mode: String = direct
                .pragma_query_value(None, "journal_mode", |r| r.get(0))
                .unwrap_or_default();
            assert!(
                mode.eq_ignore_ascii_case("wal"),
                "open_mail_db must not force journal_mode=DELETE on WAL db; got {mode}"
            );
            drop(direct);
        }

        // Join writer thread before asserting writer stats to avoid fetch_add timing race.
        let _ = engine.shutdown();
        let stats = engine.stats();
        assert_eq!(stats.writer.foreground_completed, 1);
        assert_eq!(stats.writer.background_completed, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p2_account_upsert_and_remove_use_immediate_transactions_under_wal() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-p2-immediate-storage-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");

        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE accounts (
                 id TEXT PRIMARY KEY,
                 email TEXT NOT NULL,
                 username TEXT NOT NULL,
                 profile TEXT NOT NULL,
                 imap_host TEXT NOT NULL,
                 imap_port INTEGER NOT NULL,
                 imap_tls INTEGER NOT NULL,
                 smtp_host TEXT NOT NULL,
                 smtp_port INTEGER NOT NULL,
                 smtp_tls INTEGER NOT NULL,
                 delimiter TEXT NOT NULL,
                 auth_kind TEXT,
                 mail_transport TEXT,
                 auth_error TEXT,
                 display_name TEXT,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE folders (
                 account_id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 name TEXT NOT NULL,
                 well_known TEXT,
                 provider_id TEXT,
                 PRIMARY KEY (account_id, path)
             );
             INSERT INTO accounts VALUES (
                 'acc-oauth', 'user@example.com', 'user@example.com', 'gmail',
                 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/',
                 'oauth2', 'gmail_api', NULL, 'OAuth User', 1700000000
             );",
        )
        .unwrap();

        let input_conflict = UpsertAccountInput {
            id: "acc-imap",
            email: "user@example.com",
            username: "user@example.com",
            profile: "custom",
            imap_host: "imap.example.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.example.com",
            smtp_port: 465,
            smtp_tls: true,
            delimiter: "/",
            auth_kind: "password",
            mail_transport: "imap",
            display_name: Some("IMAP User"),
            created_at: 1700000001,
        };

        // Hold an IMMEDIATE write lock on a second connection in WAL mode.
        // With DEFERRED transactions, upsert_account_and_folders would enter the
        // transaction, run its conflict SELECT on the WAL snapshot, and return
        // "conflict" instead of failing at BEGIN IMMEDIATE.
        let blocker = Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let upsert_err =
            upsert_account_and_folders(&mut conn, false, &input_conflict, None, false)
                .expect_err("BEGIN IMMEDIATE must fail immediately while another writer holds lock");
        assert_eq!(upsert_err["value"]["error"]["code"], "storage");
        assert_eq!(
            upsert_err["value"]["error"]["message"],
            "Could not start account transaction."
        );

        let remove_err = remove_account(&mut conn, "acc-oauth")
            .expect_err("remove_account BEGIN IMMEDIATE must fail immediately while locked");
        assert_eq!(remove_err["value"]["error"]["code"], "mail_db");
        assert_eq!(
            remove_err["value"]["error"]["message"],
            "Could not start account removal transaction."
        );

        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(blocker);

        // Concurrent WAL writer: under DEFERRED, reading a snapshot then upgrading
        // after another writer commits raises immediate SQLITE_BUSY ignoring
        // busy_timeout. With IMMEDIATE, busy_timeout waits cleanly and succeeds.
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let db_path_bg = db_path.clone();
        let writer_thread = std::thread::spawn(move || {
            let bg = Connection::open(&db_path_bg).unwrap();
            bg.execute_batch("BEGIN IMMEDIATE;").unwrap();
            tx_locked.send(()).unwrap();
            bg.execute(
                "INSERT INTO folders (account_id, path, name, well_known, provider_id)
                 VALUES ('acc-oauth', 'INBOX', 'Inbox', 'inbox', NULL)",
                [],
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            bg.execute_batch("COMMIT;").unwrap();
        });
        rx_locked.recv().unwrap();

        let input_ok = UpsertAccountInput {
            id: "acc-new",
            email: "other@example.com",
            username: "other@example.com",
            profile: "custom",
            imap_host: "imap.example.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.example.com",
            smtp_port: 465,
            smtp_tls: true,
            delimiter: "/",
            auth_kind: "password",
            mail_transport: "imap",
            display_name: Some("Other User"),
            created_at: 1700000002,
        };
        let folders = vec![(
            "INBOX".to_owned(),
            "Inbox".to_owned(),
            Some("inbox".to_owned()),
            None,
        )];
        conn.busy_timeout(std::time::Duration::from_secs(2)).unwrap();
        let detached = upsert_account_and_folders(&mut conn, false, &input_ok, Some(&folders), false)
            .expect("IMMEDIATE upsert should wait for concurrent WAL writer and succeed");
        assert_eq!(detached, 0);
        writer_thread.join().unwrap();

        let inserted_folders: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'acc-new'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inserted_folders, 1);

        // Concurrent WAL writer during remove_account.
        let (tx_locked2, rx_locked2) = std::sync::mpsc::channel();
        let db_path_bg2 = db_path.clone();
        let writer_thread2 = std::thread::spawn(move || {
            let bg = Connection::open(&db_path_bg2).unwrap();
            bg.execute_batch("BEGIN IMMEDIATE;").unwrap();
            tx_locked2.send(()).unwrap();
            bg.execute(
                "UPDATE accounts SET display_name = 'Updated' WHERE id = 'acc-oauth'",
                [],
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            bg.execute_batch("COMMIT;").unwrap();
        });
        rx_locked2.recv().unwrap();

        remove_account(&mut conn, "acc-new")
            .expect("IMMEDIATE remove_account should wait for concurrent WAL writer and succeed");
        writer_thread2.join().unwrap();

        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM accounts WHERE id = 'acc-new'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w7_table_columns_cache_hit_invalidation_tx_rollback_and_memory_bypass() {
        let execs = || TABLE_COLUMNS_PRAGMA_EXECUTIONS.with(|c| c.get());
        let dir = std::env::temp_dir().join(format!(
            "morrow-w7-table-cols-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE messages (id TEXT PRIMARY KEY, subject TEXT);")
            .unwrap();

        // Invalid table name and missing table return empty without poisoning cache.
        let before_invalid = execs();
        assert!(table_columns(&conn, "messages; DROP TABLE messages").is_empty());
        assert_eq!(execs(), before_invalid);
        assert!(table_columns(&conn, "nonexistent_table").is_empty());
        assert_eq!(execs(), before_invalid + 1);

        // First call populates cache; repeated calls + fresh connection run 0 PRAGMA table_info queries.
        let before_first = execs();
        let mut first = table_columns(&conn, "messages");
        assert_eq!(execs(), before_first + 1);
        assert!(first.contains("id") && first.contains("subject") && first.len() == 2);
        // Mutating caller's HashSet must not affect cached entries.
        first.insert("caller_local_only".to_owned());

        for _ in 0..10 {
            let hit = table_columns(&conn, "messages");
            assert_eq!(hit.len(), 2);
            assert!(!hit.contains("caller_local_only"));
        }
        assert_eq!(
            execs(),
            before_first + 1,
            "repeated table_columns calls on steady schema_version must execute 0 PRAGMA table_info"
        );

        let conn2 = Connection::open(&db_path).unwrap();
        let hit2 = table_columns(&conn2, "messages");
        assert_eq!(hit2.len(), 2);
        assert_eq!(
            execs(),
            before_first + 1,
            "fresh handle to same file + schema_version must hit cache with 0 PRAGMA executions"
        );
        drop(conn2);

        // ALTER TABLE bumps schema_version and invalidates cache immediately.
        conn.execute_batch("ALTER TABLE messages ADD COLUMN w7_added TEXT;")
            .unwrap();
        let before_alter = execs();
        let after_alter = table_columns(&conn, "messages");
        assert_eq!(execs(), before_alter + 1);
        assert!(after_alter.contains("w7_added"));
        let after_alter_hit = table_columns(&conn, "messages");
        assert_eq!(execs(), before_alter + 1);
        assert!(after_alter_hit.contains("w7_added"));

        // Uncommitted DDL rollback (!is_autocommit()) must NEVER poison cache for subsequent committed DDL.
        conn.execute_batch("BEGIN IMMEDIATE; ALTER TABLE messages ADD COLUMN rolled_back_col TEXT;")
            .unwrap();
        assert!(!conn.is_autocommit());
        let in_tx_cols = table_columns(&conn, "messages");
        assert!(in_tx_cols.contains("rolled_back_col"));
        conn.execute_batch("ROLLBACK;").unwrap();
        assert!(conn.is_autocommit());

        // Commit a different ALTER TABLE that lands on the same schema_version the rolled-back tx used.
        conn.execute_batch("ALTER TABLE messages ADD COLUMN committed_alt_col TEXT;")
            .unwrap();
        let after_committed = table_columns(&conn, "messages");
        assert!(
            after_committed.contains("committed_alt_col"),
            "must observe newly committed column"
        );
        assert!(
            !after_committed.contains("rolled_back_col"),
            "rolled-back uncommitted DDL must never poison table_columns cache"
        );

        // :memory: databases always bypass cache (prevents stack/handle ABA).
        let mem = Connection::open_in_memory().unwrap();
        mem.execute_batch("CREATE TABLE messages (id TEXT PRIMARY KEY);")
            .unwrap();
        let before_mem = execs();
        assert_eq!(table_columns(&mem, "messages").len(), 1);
        assert_eq!(table_columns(&mem, "messages").len(), 1);
        assert_eq!(
            execs(),
            before_mem + 2,
            ":memory: DB must always bypass table_columns cache"
        );

        // Non-regular files (directories, empty path) and Unix symlinks are rejected by symlink_metadata.
        assert!(storage_file_identity("").is_none());
        assert!(storage_file_identity(dir.to_str().unwrap()).is_none());
        assert!(storage_file_identity(db_path.to_str().unwrap()).is_some());
        #[cfg(unix)]
        {
            let link_path = dir.join("mail-link.sqlite");
            std::os::unix::fs::symlink(&db_path, &link_path).unwrap();
            assert!(storage_file_identity(link_path.to_str().unwrap()).is_none());
        }

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
