//! SQLite recovery journals, folder management, IMAP hierarchy moves, and cross-mailbox
//! destination-first copy/move execution with loopback HTTP provider support.

use std::{
    cell::RefCell,
    collections::{hash_map::RandomState, HashMap, HashSet},
    fs,
    hash::{BuildHasher as _, Hasher as _},
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, verify_sqlite_sidecars, SqliteOpenOptions, SqliteSidecarMode,
    DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_fs_guard::{
    ensure_clean_dir_chain, random_hex_token, read_regular_file_bounded,
};
use morrow_ipc_dispatcher::cancel::CancelToken;
use morrow_ipc_dispatcher::runtime_seam::HttpProfile;
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_storage_core::{MailDbEngine, ReadLane, WritePriority};
use reqwest::redirect::Policy;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    check_copy_transport, check_destination_with_transport, check_folder_receipt_owner,
    check_remote_move_source, check_source, destination_permission, folder_creation_allowed,
    folder_delete_block, folder_target, protected_folder,
    recovery::{
        copy_failure, move_failure, next_move_attempt, require_verified_copy, CopyAction,
        CopyPhase, FolderPhase, MovePhase,
    },
    validate_review, Backend, Folder, Item, Transfer,
};

const LOCAL_ACCOUNT_ID: &str = "__morrow_local__";
const MAX_COPY_COUNT: usize = 50;
const MAX_COPY_SINGLE_BYTES: usize = 32 * 1024 * 1024;
const MAX_COPY_BATCH_BYTES: usize = 256 * 1024 * 1024;
const MAX_PROVIDER_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_GMAIL_RAW_RESPONSE_BYTES: usize = MAX_COPY_SINGLE_BYTES * 4 / 3 + 256 * 1024;
const HTTP_DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_RAW_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_GRAPH_FOLDER_PAGES: usize = 50;
const MAX_PROVIDER_FOLDERS: usize = 5_000;
const REVIEW_TTL_SECS: u64 = 120;
const LABEL_GRACE_MS: i64 = 30_000;
const GMAIL_DEFAULT_API_BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const GRAPH_DEFAULT_API_BASE: &str = "https://graph.microsoft.com/v1.0/me";
const IMAP_IO_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestLoopbackEndpoints {
    gmail_port: Option<u16>,
    dest_gmail_port: Option<u16>,
    imap_port: Option<u16>,
    dest_imap_port: Option<u16>,
    graph_port: Option<u16>,
    api_port: Option<u16>,
    token_port: Option<u16>,
    now_ms: Option<i64>,
    folder_grace_ms: Option<i64>,
}

impl TestLoopbackEndpoints {
    fn from_env() -> Self {
        let Ok(raw) = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON") else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }
}

#[cfg(not(test))]
fn active_loopback_overrides() -> TestLoopbackEndpoints {
    TestLoopbackEndpoints::from_env()
}

#[cfg(test)]
thread_local! {
    static TEST_LOOPBACK_OVERRIDE: std::cell::RefCell<Option<TestLoopbackEndpoints>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_loopback(val: Option<Value>) {
    let parsed = val.map(|v| serde_json::from_value::<TestLoopbackEndpoints>(v).unwrap());
    TEST_LOOPBACK_OVERRIDE.with(|cell| {
        *cell.borrow_mut() = parsed;
    });
}

#[cfg(test)]
fn active_loopback_overrides() -> TestLoopbackEndpoints {
    TEST_LOOPBACK_OVERRIDE.with(|cell| {
        cell.borrow()
            .clone()
            .unwrap_or_else(TestLoopbackEndpoints::from_env)
    })
}

fn effective_label_grace_ms() -> i64 {
    active_loopback_overrides()
        .folder_grace_ms
        .map(|ms| ms.clamp(10, 60_000))
        .unwrap_or(LABEL_GRACE_MS)
}

#[derive(Debug, Clone)]
pub struct OpError {
    pub code: &'static str,
    pub message: String,
}

impl OpError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccountRow {
    pub id: String,
    pub email: String,
    pub username: String,
    pub profile: String,
    pub auth_kind: String,
    pub delimiter: String,
    pub mail_transport: String,
    pub gmail_generation: i64,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls: bool,
}

#[derive(Debug, Clone)]
pub struct FolderRow {
    pub path: String,
    pub name: String,
    pub well_known: String,
    pub provider_id: String,
    pub uid_validity: i64,
}

#[derive(Debug, Clone)]
pub struct MessageRow {
    pub id: String,
    pub account_id: String,
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub rfc_message_id: String,
    pub gmail_id: String,
    pub unread: bool,
    pub starred: bool,
    pub is_draft: bool,
    pub draft_pending: bool,
    pub date_iso: String,
    pub raw_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CopyReviewTicket {
    id: String,
    source_account_id: String,
    dest_account_id: String,
    dest_folder_id: String,
    sources: Vec<String>,
    created_at_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct MoveReviewTicket {
    id: String,
    source_account_id: String,
    dest_account_id: String,
    dest_folder_id: String,
    sources: Vec<String>,
    created_at_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderReviewTicket {
    id: String,
    account_id: String,
    intent: String,
    folder_id: String,
    provider_id: String,
    folder_name: String,
    expected_epoch: i64,
    created_at_secs: u64,
}

#[derive(Default)]
struct ProfileReviews {
    copy_reviews: HashMap<String, CopyReviewTicket>,
    move_reviews: HashMap<String, MoveReviewTicket>,
    folder_reviews: HashMap<String, FolderReviewTicket>,
}

fn review_store() -> &'static Mutex<HashMap<PathBuf, ProfileReviews>> {
    static STORE: OnceLock<Mutex<HashMap<PathBuf, ProfileReviews>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn recovered_folder_profiles() -> &'static Mutex<HashSet<PathBuf>> {
    static RECOVERED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    RECOVERED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn recovered_copy_journals() -> &'static Mutex<HashSet<PathBuf>> {
    static RECOVERED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    RECOVERED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn recovered_move_journals() -> &'static Mutex<HashSet<PathBuf>> {
    static RECOVERED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    RECOVERED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn inflight_copy_keys() -> &'static Mutex<HashSet<(PathBuf, String)>> {
    static INFLIGHT: OnceLock<Mutex<HashSet<(PathBuf, String)>>> = OnceLock::new();
    INFLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

fn inflight_move_keys() -> &'static Mutex<HashSet<(PathBuf, String)>> {
    static INFLIGHT: OnceLock<Mutex<HashSet<(PathBuf, String)>>> = OnceLock::new();
    INFLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

struct InflightCopyGuard {
    key: (PathBuf, String),
}

impl InflightCopyGuard {
    fn try_acquire(db_path: &Path, copy_key: &str) -> Option<Self> {
        let canonical = fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
        let key = (canonical, copy_key.to_string());
        let mut guard = inflight_copy_keys().lock().unwrap();
        if guard.insert(key.clone()) {
            Some(Self { key })
        } else {
            None
        }
    }
}

impl Drop for InflightCopyGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = inflight_copy_keys().lock() {
            guard.remove(&self.key);
        }
    }
}

struct InflightMoveGuard {
    key: (PathBuf, String),
}

impl InflightMoveGuard {
    fn try_acquire(db_path: &Path, source_key: &str) -> Option<Self> {
        let canonical = fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
        let key = (canonical, source_key.to_string());
        let mut guard = inflight_move_keys().lock().unwrap();
        if guard.insert(key.clone()) {
            Some(Self { key })
        } else {
            None
        }
    }
}

impl Drop for InflightMoveGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = inflight_move_keys().lock() {
            guard.remove(&self.key);
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Default)]
pub(crate) struct HostContext {
    storage: Option<Arc<MailDbEngine>>,
    cancel: Option<CancelToken>,
    runtime: Option<tokio::runtime::Handle>,
    http_standard: Option<Arc<reqwest::Client>>,
}

thread_local! {
    static ACTIVE_HOST_CONTEXT: RefCell<Option<HostContext>> = const { RefCell::new(None) };
}

struct HostContextGuard {
    previous: Option<HostContext>,
}

impl Drop for HostContextGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        ACTIVE_HOST_CONTEXT.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

pub fn with_host_context<T>(host: &dyn SpokeHost, f: impl FnOnce() -> T) -> T {
    let ctx = HostContext {
        storage: host
            .storage_handle()
            .as_ref()
            .and_then(MailDbEngine::from_storage_handle),
        cancel: host.request_cancel_token(),
        runtime: host
            .runtime_handle()
            .as_ref()
            .and_then(|h| h.downcast_ref::<tokio::runtime::Handle>())
            .cloned(),
        http_standard: host
            .http_client_handle(HttpProfile::StandardNoRedirect)
            .and_then(|h| h.downcast_arc::<reqwest::Client>(HttpProfile::StandardNoRedirect)),
    };
    with_captured_host_context(Some(ctx), f)
}

fn current_host_context() -> Option<HostContext> {
    ACTIVE_HOST_CONTEXT.with(|slot| slot.borrow().clone())
}

fn with_captured_host_context<T>(ctx: Option<HostContext>, f: impl FnOnce() -> T) -> T {
    let previous = ACTIVE_HOST_CONTEXT.with(|slot| slot.borrow_mut().replace(ctx.unwrap_or_default()));
    let _guard = HostContextGuard { previous };
    f()
}

fn map_storage_error(err: morrow_storage_core::StorageError) -> OpError {
    match err.code {
        "mail_shutdown" | "mail_closed" | "mail_cancelled" => OpError::new(err.code, err.message),
        "mail_db" | "mail_busy" => OpError::new("mail_db", "Synthetic database could not be opened."),
        other => OpError::new(other, err.message),
    }
}

fn with_mail_read<T, F>(profile_dir: &Path, f: F) -> Result<T, OpError>
where
    F: FnOnce(&Connection) -> Result<T, OpError>,
{
    let engine_and_cancel = ACTIVE_HOST_CONTEXT.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|ctx| ctx.storage.as_ref().map(|e| (Arc::clone(e), ctx.cancel.clone())))
    });
    if let Some((engine, cancel)) = engine_and_cancel {
        return engine
            .read(ReadLane::Pooled, cancel.as_ref(), |conn| Ok(f(conn)))
            .map_err(map_storage_error)?;
    }
    let conn = open_rw_sqlite(&profile_dir.join("mail.sqlite"))?;
    f(&conn)
}

fn with_mail_write<T, F>(
    profile_dir: &Path,
    priority: WritePriority,
    f: F,
) -> Result<T, OpError>
where
    T: Send + 'static,
    F: FnOnce(&mut Connection) -> Result<T, OpError> + Send + 'static,
{
    let engine = ACTIVE_HOST_CONTEXT.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|ctx| ctx.storage.as_ref().map(Arc::clone))
    });
    if let Some(engine) = engine {
        return engine
            .write_raw(priority, move |conn| Ok(f(conn)))
            .map_err(map_storage_error)?;
    }
    let mut conn = open_rw_sqlite(&profile_dir.join("mail.sqlite"))?;
    f(&mut conn)
}

fn csprng_hex_16() -> String {
    if let Ok(token) = random_hex_token(16) {
        return token;
    }
    let mut bytes = [0u8; 16];
    let h1 = RandomState::new().build_hasher().finish().to_le_bytes();
    let h2 = RandomState::new().build_hasher().finish().to_le_bytes();
    bytes[..8].copy_from_slice(&h1);
    bytes[8..].copy_from_slice(&h2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn next_id(prefix: &str) -> String {
    format!("{prefix}-{}-{}", now_ms(), csprng_hex_16())
}

fn open_rw_sqlite(path: &Path) -> Result<Connection, OpError> {
    let dir = path
        .parent()
        .ok_or_else(|| OpError::new("mail_db", "Synthetic database is invalid."))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| OpError::new("mail_db", "Synthetic database is invalid."))?;
    let opts = SqliteOpenOptions::read_write_create(SqliteSidecarMode::LiveSqlite, 5_000);
    open_sqlite_guarded(dir, file_name, &opts)
        .map_err(|_| OpError::new("mail_db", "Synthetic database is invalid."))
}

fn open_ro_sqlite(path: &Path) -> Result<Option<Connection>, OpError> {
    let dir = path
        .parent()
        .ok_or_else(|| OpError::new("mail_db", "Synthetic database is invalid."))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| OpError::new("mail_db", "Synthetic database is invalid."))?;
    let canonical_dir = verify_sqlite_sidecars(
        dir,
        file_name,
        SqliteSidecarMode::LiveSqlite,
        DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    )
    .map_err(|_| OpError::new("mail_db", "Synthetic database is invalid."))?;
    let canonical_path = canonical_dir.join(file_name);
    if matches!(
        fs::symlink_metadata(&canonical_path),
        Err(err) if err.kind() == ErrorKind::NotFound
    ) {
        return Ok(None);
    }
    let opts = SqliteOpenOptions::read_only(SqliteSidecarMode::LiveSqlite, 5_000);
    match open_sqlite_guarded(&canonical_dir, file_name, &opts) {
        Ok(conn) => Ok(Some(conn)),
        Err(_)
            if matches!(
                fs::symlink_metadata(&canonical_path),
                Err(io_err) if io_err.kind() == ErrorKind::NotFound
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(OpError::new("mail_db", "Synthetic database is invalid.")),
    }
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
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

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn load_account(conn: &Connection, account_id: &str) -> Result<Option<AccountRow>, OpError> {
    let has_user = column_exists(conn, "accounts", "username");
    let has_transport = column_exists(conn, "accounts", "mail_transport");
    let has_auth = column_exists(conn, "accounts", "auth_kind");
    let has_gen = column_exists(conn, "accounts", "gmail_generation");
    let has_imap_host = column_exists(conn, "accounts", "imap_host");
    let has_imap_port = column_exists(conn, "accounts", "imap_port");
    let has_imap_tls = column_exists(conn, "accounts", "imap_tls");
    let sql = format!(
        "SELECT id, email, {}, profile, {}, delimiter, {}, {}, {}, {}, {} FROM accounts WHERE id = ?1",
        if has_user {
            "COALESCE(username, email, '')"
        } else {
            "COALESCE(email, '')"
        },
        if has_auth {
            "COALESCE(auth_kind, 'password')"
        } else {
            "'password'"
        },
        if has_transport {
            "COALESCE(mail_transport, 'imap')"
        } else {
            "'imap'"
        },
        if has_gen {
            "COALESCE(gmail_generation, 0)"
        } else {
            "0"
        },
        if has_imap_host {
            "COALESCE(imap_host, '')"
        } else {
            "''"
        },
        if has_imap_port {
            "COALESCE(imap_port, 993)"
        } else {
            "993"
        },
        if has_imap_tls {
            "COALESCE(imap_tls, 1)"
        } else {
            "1"
        },
    );
    conn.query_row(&sql, [account_id], |row| {
        let port_raw: i64 = row.get(9)?;
        let port = u16::try_from(port_raw.clamp(0, i64::from(u16::MAX))).unwrap_or(993);
        Ok(AccountRow {
            id: row.get(0)?,
            email: row.get(1)?,
            username: row.get(2)?,
            profile: row.get(3)?,
            auth_kind: row.get(4)?,
            delimiter: row.get(5)?,
            mail_transport: row.get(6)?,
            gmail_generation: row.get(7)?,
            imap_host: row.get(8)?,
            imap_port: port,
            imap_tls: row.get::<_, i64>(10)? != 0,
        })
    })
    .optional()
    .map_err(|_| OpError::new("mail_db", "Accounts query failed."))
}

fn load_folders(conn: &Connection, account_id: &str) -> Result<Vec<FolderRow>, OpError> {
    let has_pid = column_exists(conn, "folders", "provider_id");
    let has_uv = column_exists(conn, "folders", "uid_validity");
    let sql = format!(
        "SELECT path, name, COALESCE(well_known, ''), {}, {} FROM folders WHERE account_id = ?1 ORDER BY path",
        if has_pid { "COALESCE(provider_id, '')" } else { "''" },
        if has_uv { "COALESCE(uid_validity, 0)" } else { "0" }
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|_| OpError::new("mail_db", "Folders query failed."))?;
    let rows = stmt
        .query_map([account_id], |row| {
            Ok(FolderRow {
                path: row.get(0)?,
                name: row.get(1)?,
                well_known: row.get(2)?,
                provider_id: row.get(3)?,
                uid_validity: row.get(4)?,
            })
        })
        .map_err(|_| OpError::new("mail_db", "Folders query failed."))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| OpError::new("mail_db", "Folders query failed."))
}

fn load_message(conn: &Connection, message_id: &str) -> Result<Option<MessageRow>, OpError> {
    let has_rfc = column_exists(conn, "messages", "rfc_message_id");
    let has_gmail = column_exists(conn, "messages", "gmail_id");
    let has_pending = column_exists(conn, "messages", "draft_pending");
    let has_raw = column_exists(conn, "messages", "raw_mime");
    let sql = format!(
        "SELECT id, account_id, folder_path, uid, uid_validity, {}, {}, unread, starred, is_draft, {}, date_iso, {} FROM messages WHERE id = ?1",
        if has_rfc { "COALESCE(rfc_message_id, '')" } else { "''" },
        if has_gmail { "COALESCE(gmail_id, '')" } else { "''" },
        if has_pending { "COALESCE(draft_pending, 0)" } else { "0" },
        if has_raw { "raw_mime" } else { "NULL" },
    );
    conn.query_row(&sql, [message_id], |row| {
        let raw_opt: Option<Vec<u8>> = row.get(12)?;
        Ok(MessageRow {
            id: row.get(0)?,
            account_id: row.get(1)?,
            folder_path: row.get(2)?,
            uid: row.get(3)?,
            uid_validity: row.get(4)?,
            rfc_message_id: row.get(5)?,
            gmail_id: row.get(6)?,
            unread: row.get::<_, i64>(7)? != 0,
            starred: row.get::<_, i64>(8)? != 0,
            is_draft: row.get::<_, i64>(9)? != 0,
            draft_pending: row.get::<_, i64>(10)? != 0,
            date_iso: row.get(11)?,
            raw_bytes: raw_opt,
        })
    })
    .optional()
    .map_err(|_| OpError::new("mail_db", "Message query failed."))
}

const GOOGLE_EXPIRY_MARGIN_MS: i64 = 60_000;
const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderSecret {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<i64>,
    #[serde(default)]
    expires_at_ms: Option<i64>,
    #[serde(default)]
    granted_scopes: Option<String>,
    #[serde(default)]
    api_base_url: Option<String>,
    #[serde(default)]
    google_client_id: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

impl ProviderSecret {
    fn effective_expiry_ms(&self) -> i64 {
        self.expires_at_ms
            .filter(|&v| v > 0)
            .or(self.expires_at)
            .unwrap_or(0)
    }

    fn needs_refresh(&self, current_ms: i64) -> bool {
        let exp = self.effective_expiry_ms();
        exp > 0 && current_ms.saturating_add(GOOGLE_EXPIRY_MARGIN_MS) >= exp
    }
}

pub trait FolderSecretProvider: Send + Sync {
    fn resolve_google_secret_json(
        &self,
        account_id: &str,
        force_refresh: bool,
        failed_token: Option<&str>,
    ) -> Result<String, OpError>;
}

fn effective_now_ms(overrides: &TestLoopbackEndpoints) -> i64 {
    overrides.now_ms.unwrap_or_else(now_ms)
}

fn find_google_secret_entry(
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    account_id: &str,
    provider: &str,
) -> Option<(String, String, ProviderSecret)> {
    let keys: Vec<String> = if provider == "microsoft" {
        // Microsoft Graph requires an organize/bundle Graph-audience token; never fall back to the
        // primary IMAP/SMTP secret at `account_id`.
        vec![
            format!("{account_id}:organize"),
            format!("{account_id}:bundle"),
        ]
    } else {
        vec![
            format!("{account_id}:organize"),
            format!("{account_id}:bundle"),
            account_id.to_string(),
        ]
    };
    for key in keys {
        if let Ok(Some(raw)) = read_secret(&key) {
            if let Ok(parsed) = serde_json::from_str::<ProviderSecret>(&raw) {
                let has_tok = parsed
                    .access_token
                    .as_deref()
                    .is_some_and(|t| !t.is_empty());
                let has_rt = parsed
                    .refresh_token
                    .as_deref()
                    .is_some_and(|t| !t.is_empty());
                if has_tok || (provider == "google" && has_rt) {
                    return Some((key, raw, parsed));
                }
            }
        }
    }
    None
}

pub fn read_google_secret_json(
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    account_id: &str,
) -> Result<(String, String), OpError> {
    if let Some((key, raw, parsed)) = find_google_secret_entry(read_secret, account_id, "google") {
        if parsed
            .access_token
            .as_deref()
            .is_some_and(|t| !t.is_empty())
        {
            return Ok((key, raw));
        }
    }
    Err(OpError::new(
        "oauth_missing",
        "Reconnect this account to authorize provider folder and label operations.",
    ))
}

fn parse_google_oauth_client_json(raw: &str) -> Option<(String, String)> {
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}').trim()).ok()?;
    let installed = val.get("installed").or(Some(&val))?;
    let client_id = installed
        .get("client_id")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    let client_secret = installed
        .get("client_secret")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if client_id.is_empty() || client_secret.is_empty() {
        return None;
    }
    Some((client_id, client_secret))
}

fn read_configured_google_oauth_client(profile_dir: &Path) -> Option<(String, String)> {
    if let Ok(path) = std::env::var("MORROW_GOOGLE_OAUTH_FILE") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            if let Ok(bytes) = read_regular_file_bounded(Path::new(trimmed), 65_536) {
                if let Ok(raw) = String::from_utf8(bytes) {
                    if let Some(parsed) = parse_google_oauth_client_json(&raw) {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    if let Ok(raw) = std::env::var("MORROW_GOOGLE_OAUTH_JSON")
        .or_else(|_| std::env::var("GOOGLE_DESKTOP_OAUTH_JSON"))
    {
        if let Some(parsed) = parse_google_oauth_client_json(&raw) {
            return Some(parsed);
        }
    }
    let canon_dir = ensure_clean_dir_chain(profile_dir).ok()?;
    let bytes = read_regular_file_bounded(&canon_dir.join("google-oauth.json"), 65_536).ok()?;
    let raw = String::from_utf8(bytes).ok()?;
    parse_google_oauth_client_json(&raw)
}

pub fn refresh_google_secret_with_client(
    profile_dir: &Path,
    client_override: Option<(String, String)>,
    raw_secret_json: &str,
) -> Result<String, OpError> {
    let parsed: ProviderSecret = serde_json::from_str(raw_secret_json).map_err(|_| {
        OpError::new(
            "oauth_missing",
            "Reconnect this account to authorize provider folder and label operations.",
        )
    })?;
    let (next_raw, _) =
        refresh_google_secret_raw_with_client(profile_dir, client_override, raw_secret_json, &parsed)?;
    Ok(next_raw)
}

fn refresh_google_secret_raw(
    profile_dir: &Path,
    raw_secret_json: &str,
    parsed: &ProviderSecret,
) -> Result<(String, ProviderSecret), OpError> {
    refresh_google_secret_raw_with_client(profile_dir, None, raw_secret_json, parsed)
}

fn refresh_google_secret_raw_with_client(
    profile_dir: &Path,
    client_override: Option<(String, String)>,
    raw_secret_json: &str,
    parsed: &ProviderSecret,
) -> Result<(String, ProviderSecret), OpError> {
    let refresh_tok = parsed
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            OpError::new(
                "needs_auth",
                "Sign in again to reconnect this mailbox.",
            )
        })?;
    let (client_id, client_secret) = client_override
        .or_else(|| read_configured_google_oauth_client(profile_dir))
        .ok_or_else(|| {
            OpError::new(
                "oauth_missing",
                "Google Desktop OAuth configuration is unavailable.",
            )
        })?;
    if let Some(ref grant_cid) = parsed.google_client_id {
        if grant_cid != &client_id {
            return Err(OpError::new(
                "oauth_missing",
                "Google Desktop OAuth client changed. Sign in again.",
            ));
        }
    }
    let overrides = active_loopback_overrides();
    let now = effective_now_ms(&overrides);
    let token_url = overrides
        .token_port
        .map(|port| format!("http://127.0.0.1:{port}/token"))
        .unwrap_or_else(|| GOOGLE_TOKEN_ENDPOINT.to_string());
    let form = [
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_tok.to_string()),
        ("client_id", client_id),
        ("client_secret", client_secret),
    ];
    let rt = resolve_http_runtime()
        .ok_or_else(|| OpError::new("PROVIDER_ERROR", "HTTP runtime setup failed."))?;
    let client = resolve_http_client(&token_url)
        .ok_or_else(|| OpError::new("PROVIDER_ERROR", "HTTP client setup failed."))?;
    let (st, bytes) = rt.block_on(async {
        let mut resp = client
            .post(&token_url)
            .timeout(HTTP_DEFAULT_TIMEOUT)
            .form(&form)
            .send()
            .await
            .map_err(|_| OpError::new("PROVIDER_ERROR", "OAuth token refresh failed."))?;
        let st = resp.status().as_u16();
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_PROVIDER_RESPONSE_BYTES as u64)
        {
            return Err(OpError::new(
                "PROVIDER_ERROR",
                "OAuth token refresh response exceeded size limit.",
            ));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|_| OpError::new("PROVIDER_ERROR", "OAuth token refresh failed."))?
        {
            if buf.len().saturating_add(chunk.len()) > MAX_PROVIDER_RESPONSE_BYTES {
                return Err(OpError::new(
                    "PROVIDER_ERROR",
                    "OAuth token refresh response exceeded size limit.",
                ));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok::<(u16, Vec<u8>), OpError>((st, buf))
    })?;
    if !(200..300).contains(&st) {
        return Err(OpError::new(
            if matches!(st, 400 | 401 | 403) {
                "needs_auth"
            } else {
                "PROVIDER_ERROR"
            },
            "Sign in again to reconnect this mailbox.",
        ));
    }
    let resp_val: Value = serde_json::from_slice(&bytes)
        .map_err(|_| OpError::new("PROVIDER_ERROR", "Invalid OAuth token refresh response."))?;
    let new_access = resp_val
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OpError::new("PROVIDER_ERROR", "OAuth token refresh returned no token."))?
        .to_string();
    let expires_in_secs = resp_val
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600)
        .max(0);
    let new_exp_ms = now.saturating_add(expires_in_secs.saturating_mul(1000));

    let mut next_val: Value = serde_json::from_str(raw_secret_json).unwrap_or_else(|_| json!({}));
    if let Some(obj) = next_val.as_object_mut() {
        obj.insert("accessToken".to_owned(), json!(new_access));
        obj.insert("expiresAt".to_owned(), json!(new_exp_ms));
        obj.insert("expiresAtMs".to_owned(), json!(new_exp_ms));
        if let Some(rt) = resp_val
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obj.insert("refreshToken".to_owned(), json!(rt));
        }
        if let Some(sc) = resp_val
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obj.insert("grantedScopes".to_owned(), json!(sc));
        }
    }
    let next_raw = next_val.to_string();
    let next_parsed: ProviderSecret = serde_json::from_value(next_val)
        .map_err(|_| OpError::new("PROVIDER_ERROR", "Could not update OAuth secret."))?;
    Ok((next_raw, next_parsed))
}

fn resolve_google_secret_standalone(
    profile_dir: &Path,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    account_id: &str,
    force_refresh: bool,
    failed_token: Option<&str>,
) -> Result<ProviderSecret, OpError> {
    let Some((_key, raw, parsed)) = find_google_secret_entry(read_secret, account_id, "google")
    else {
        return Err(OpError::new(
            "oauth_missing",
            "Reconnect this account to authorize provider folder and label operations.",
        ));
    };
    let overrides = active_loopback_overrides();
    let now = effective_now_ms(&overrides);
    let current_tok = parsed.access_token.as_deref().unwrap_or("");
    let changed_since_fail = failed_token
        .is_some_and(|ft| !current_tok.is_empty() && current_tok != ft);
    if !changed_since_fail
        && (current_tok.is_empty() || force_refresh || parsed.needs_refresh(now))
        && parsed
            .refresh_token
            .as_deref()
            .is_some_and(|rt| !rt.trim().is_empty())
    {
        let (_next_raw, next_parsed) = refresh_google_secret_raw(profile_dir, &raw, &parsed)?;
        return Ok(next_parsed);
    }
    if current_tok.is_empty() {
        return Err(OpError::new(
            "oauth_missing",
            "Reconnect this account to authorize provider folder and label operations.",
        ));
    }
    Ok(parsed)
}

struct GmailTransferAuth<'a> {
    profile_dir: &'a Path,
    account_id: &'a str,
    is_dest: bool,
    overrides: &'a TestLoopbackEndpoints,
    read_secret: &'a dyn Fn(&str) -> Result<Option<String>, String>,
    base: String,
    token: String,
}

impl<'a> GmailTransferAuth<'a> {
    fn open(
        profile_dir: &'a Path,
        account_id: &'a str,
        is_dest: bool,
        overrides: &'a TestLoopbackEndpoints,
        read_secret: &'a dyn Fn(&str) -> Result<Option<String>, String>,
    ) -> Result<Self, OpError> {
        let secret =
            resolve_google_secret_standalone(profile_dir, read_secret, account_id, false, None)?;
        check_google_secret_binding(profile_dir, &secret)?;
        let base = resolve_transfer_gmail_base(&secret, is_dest, overrides)?;
        let token = secret.access_token.unwrap_or_default();
        Ok(Self {
            profile_dir,
            account_id,
            is_dest,
            overrides,
            read_secret,
            base,
            token,
        })
    }

    fn request(&mut self, method: &str, path_and_query: &str, body: Option<&Value>) -> HttpOutcome {
        self.request_with_limit(
            method,
            path_and_query,
            body,
            MAX_PROVIDER_RESPONSE_BYTES,
            HTTP_DEFAULT_TIMEOUT,
        )
    }

    fn request_with_limit(
        &mut self,
        method: &str,
        path_and_query: &str,
        body: Option<&Value>,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> HttpOutcome {
        let mut res = http_json_with_limit(
            method,
            &format!("{}{}", self.base, path_and_query),
            &self.token,
            body,
            max_response_bytes,
            timeout,
        );
        if res.status == Some(401) {
            if let Ok(refreshed_secret) = resolve_google_secret_standalone(
                self.profile_dir,
                self.read_secret,
                self.account_id,
                true,
                Some(&self.token),
            ) {
                let refreshed_tok = refreshed_secret
                    .access_token
                    .as_deref()
                    .unwrap_or("")
                    .to_owned();
                if !refreshed_tok.is_empty()
                    && refreshed_tok != self.token
                    && check_google_secret_binding(self.profile_dir, &refreshed_secret).is_ok()
                {
                    if let Ok(next_base) =
                        resolve_transfer_gmail_base(&refreshed_secret, self.is_dest, self.overrides)
                    {
                        self.base = next_base;
                        self.token = refreshed_tok;
                        res = http_json_with_limit(
                            method,
                            &format!("{}{}", self.base, path_and_query),
                            &self.token,
                            body,
                            max_response_bytes,
                            timeout,
                        );
                    }
                }
            }
        }
        res
    }
}

fn provider_of(account: &AccountRow) -> &'static str {
    match (account.profile.as_str(), account.auth_kind.as_str()) {
        ("gmail", "oauth2") => "google",
        ("outlook" | "microsoft", "oauth2") => "microsoft",
        _ => "",
    }
}

fn read_provider_secret(
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    account_id: &str,
    provider: &str,
) -> Result<ProviderSecret, OpError> {
    if let Some((_k, _raw, parsed)) = find_google_secret_entry(read_secret, account_id, provider) {
        if parsed
            .access_token
            .as_deref()
            .is_some_and(|t| !t.is_empty())
        {
            return Ok(parsed);
        }
    }
    Err(OpError::new(
        "oauth_missing",
        "Reconnect this account to authorize provider folder and label operations.",
    ))
}

fn has_valid_loopback_port(rest: &str) -> bool {
    let port_part = rest.split(['/', '?', '#']).next().unwrap_or("");
    !port_part.is_empty() && port_part.bytes().all(|b| b.is_ascii_digit())
}

fn allowed_api_origin(url: &str) -> Result<&str, OpError> {
    let loopback_ok = url
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| url.strip_prefix("http://[::1]:"))
        .is_some_and(has_valid_loopback_port);
    if loopback_ok
        || url == "https://gmail.googleapis.com"
        || url.starts_with("https://gmail.googleapis.com/")
        || url == "https://graph.microsoft.com"
        || url.starts_with("https://graph.microsoft.com/")
    {
        Ok(url.trim_end_matches('/'))
    } else {
        Err(OpError::new(
            "PROVIDER_ERROR",
            "Provider endpoint URL is not permitted.",
        ))
    }
}

fn origin_prefix_with_slash(url: &str) -> Result<String, OpError> {
    let scheme_end = url
        .find("://")
        .ok_or_else(|| OpError::new("PROVIDER_ERROR", "Provider endpoint URL is not permitted."))?;
    let after_scheme = &url[scheme_end + 3..];
    let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() || authority.contains(['?', '#', '@']) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Provider endpoint URL is not permitted.",
        ));
    }
    Ok(format!("{}://{}/", &url[..scheme_end], authority))
}

#[derive(Debug)]
struct HttpOutcome {
    issued: bool,
    status: Option<u16>,
    body: Option<Value>,
}

fn shared_http_runtime() -> Option<&'static tokio::runtime::Runtime> {
    static RT: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
    })
    .as_ref()
}

enum HttpRuntime {
    Host(tokio::runtime::Handle),
    Local(&'static tokio::runtime::Runtime),
}

impl HttpRuntime {
    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        match self {
            Self::Host(handle) => handle.block_on(future),
            Self::Local(rt) => rt.block_on(future),
        }
    }
}

fn resolve_http_runtime() -> Option<HttpRuntime> {
    let host_rt = ACTIVE_HOST_CONTEXT.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|ctx| ctx.runtime.as_ref().cloned())
    });
    if let Some(handle) = host_rt {
        return Some(HttpRuntime::Host(handle));
    }
    shared_http_runtime().map(HttpRuntime::Local)
}

fn shared_http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .no_proxy()
                .build()
                .ok()
        })
        .as_ref()
}

fn resolve_http_client(url: &str) -> Option<reqwest::Client> {
    // Shared `StandardNoRedirect` enforces `https_only(true)`; keep local no-redirect fallback
    // for loopback `http://` test endpoints and unhosted standalone unit tests.
    let is_https = url
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"));
    if is_https {
        let host_client = ACTIVE_HOST_CONTEXT.with(|slot| {
            slot.borrow()
                .as_ref()
                .and_then(|ctx| ctx.http_standard.as_ref().map(|c| (**c).clone()))
        });
        if host_client.is_some() {
            return host_client;
        }
    }
    shared_http_client().cloned()
}

fn http_json(method: &str, url: &str, token: &str, payload: Option<&Value>) -> HttpOutcome {
    http_json_with_limit(
        method,
        url,
        token,
        payload,
        MAX_PROVIDER_RESPONSE_BYTES,
        HTTP_DEFAULT_TIMEOUT,
    )
}

fn http_json_with_limit(
    method: &str,
    url: &str,
    token: &str,
    payload: Option<&Value>,
    max_response_bytes: usize,
    timeout: Duration,
) -> HttpOutcome {
    let Some(rt) = resolve_http_runtime() else {
        return HttpOutcome {
            issued: false,
            status: None,
            body: None,
        };
    };
    let Some(client) = resolve_http_client(url) else {
        return HttpOutcome {
            issued: false,
            status: None,
            body: None,
        };
    };
    let encoded_body = match payload {
        Some(v) => match serde_json::to_vec(v) {
            Ok(b) => Some(b),
            Err(_) => {
                return HttpOutcome {
                    issued: false,
                    status: None,
                    body: None,
                }
            }
        },
        None => None,
    };

    rt.block_on(async move {
        let mut req = match method {
            "GET" => client.get(url),
            "POST" => client.post(url),
            "PATCH" => client.patch(url),
            "DELETE" => client.delete(url),
            _ => client.post(url),
        };
        req = req.timeout(timeout);
        if !token.is_empty() {
            req = req.bearer_auth(token);
        }
        if let Some(bytes) = encoded_body {
            req = req.header("content-type", "application/json").body(bytes);
        }
        match req.send().await {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                if resp
                    .content_length()
                    .is_some_and(|len| len > max_response_bytes as u64)
                {
                    return HttpOutcome {
                        issued: true,
                        status: None,
                        body: None,
                    };
                }
                let mut bytes = Vec::new();
                loop {
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            if bytes.len().saturating_add(chunk.len()) > max_response_bytes {
                                return HttpOutcome {
                                    issued: true,
                                    status: None,
                                    body: None,
                                };
                            }
                            bytes.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            return HttpOutcome {
                                issued: true,
                                status: None,
                                body: None,
                            };
                        }
                    }
                }
                let body = serde_json::from_slice::<Value>(&bytes).ok();
                HttpOutcome {
                    issued: true,
                    status: Some(status),
                    body,
                }
            }
            Err(_) => HttpOutcome {
                issued: true,
                status: None,
                body: None,
            },
        }
    })
}

fn resolve_provider_base(provider: &str, secret: &ProviderSecret) -> Result<String, OpError> {
    if let Some(raw) = secret
        .api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let base = allowed_api_origin(raw)?;
        if provider == "google" && base == "https://gmail.googleapis.com/gmail/v1" {
            return Ok(GMAIL_DEFAULT_API_BASE.to_string());
        }
        if provider == "microsoft" && base == "https://graph.microsoft.com/v1.0" {
            return Ok(GRAPH_DEFAULT_API_BASE.to_string());
        }
        return Ok(base.to_string());
    }
    let overrides = active_loopback_overrides();
    if provider == "google" {
        if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
            return Ok(format!("http://127.0.0.1:{port}/gmail/v1/users/me"));
        }
        return Ok(GMAIL_DEFAULT_API_BASE.to_string());
    }
    if let Some(port) = overrides.graph_port.or(overrides.api_port) {
        return Ok(format!("http://127.0.0.1:{port}/v1.0/me"));
    }
    Ok(GRAPH_DEFAULT_API_BASE.to_string())
}

fn extract_folders_array(body: Option<&Value>) -> Option<&Vec<Value>> {
    body.and_then(|b| {
        b.get("folders")
            .or_else(|| b.get("labels"))
            .or_else(|| b.get("value"))
    })
    .and_then(Value::as_array)
}

fn fetch_provider_folders(
    provider: &str,
    base: &str,
    token: &str,
    err_msg: &'static str,
) -> Result<Vec<Value>, OpError> {
    if provider == "google" {
        let res = http_json("GET", &format!("{base}/labels"), token, None);
        if !res.status.is_some_and(|s| (200..300).contains(&s)) {
            return Err(OpError::new("PROVIDER_ERROR", err_msg));
        }
        let arr = extract_folders_array(res.body.as_ref())
            .ok_or_else(|| OpError::new("PROVIDER_ERROR", err_msg))?;
        if arr.len() > MAX_PROVIDER_FOLDERS {
            return Err(OpError::new("PROVIDER_ERROR", err_msg));
        }
        return Ok(arr.clone());
    }

    let origin_slash = origin_prefix_with_slash(base)?;
    let mut next_url = format!("{base}/mailFolders");
    let mut seen_urls = HashSet::new();
    seen_urls.insert(next_url.clone());
    let mut out = Vec::new();
    let mut pages = 0usize;

    loop {
        pages += 1;
        let res = http_json("GET", &next_url, token, None);
        if !res.status.is_some_and(|s| (200..300).contains(&s)) {
            return Err(OpError::new("PROVIDER_ERROR", err_msg));
        }
        let body = res
            .body
            .as_ref()
            .ok_or_else(|| OpError::new("PROVIDER_ERROR", err_msg))?;
        let arr = extract_folders_array(Some(body))
            .ok_or_else(|| OpError::new("PROVIDER_ERROR", err_msg))?;
        if out.len().saturating_add(arr.len()) > MAX_PROVIDER_FOLDERS {
            return Err(OpError::new("PROVIDER_ERROR", err_msg));
        }
        out.extend(arr.iter().cloned());

        match body.get("@odata.nextLink") {
            None | Some(Value::Null) => break,
            Some(Value::String(next)) => {
                let trimmed = next.trim();
                if trimmed.is_empty() {
                    break;
                }
                if !trimmed.starts_with(&origin_slash)
                    || pages >= MAX_GRAPH_FOLDER_PAGES
                    || !seen_urls.insert(trimmed.to_string())
                {
                    return Err(OpError::new("PROVIDER_ERROR", err_msg));
                }
                next_url = trimmed.to_string();
            }
            Some(_) => return Err(OpError::new("PROVIDER_ERROR", err_msg)),
        }
    }

    Ok(out)
}

fn provider_folder_name(folder: &Value) -> Option<&str> {
    folder
        .get("displayName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            folder
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

fn is_microsoft_system_folder_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "inbox"
            | "drafts"
            | "sent items"
            | "deleted items"
            | "junk email"
            | "outbox"
            | "archive"
            | "conversation history"
            | "sync issues"
    )
}

fn normalize_provider_folder(mut folder: Value, provider: &str) -> Value {
    let editable = is_editable_provider_folder(&folder, provider);
    if provider != "microsoft" {
        if let Some(obj) = folder.as_object_mut() {
            obj.insert("editable".to_string(), Value::Bool(editable));
        }
        return folder;
    }
    let display_name = provider_folder_name(&folder).map(str::to_owned);
    let parent_folder_id = folder
        .get("parentFolderId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let well_known_name = folder
        .get("wellKnownName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(obj) = folder.as_object_mut() {
        if let Some(name) = display_name {
            let needs_name = obj
                .get("name")
                .and_then(Value::as_str)
                .is_none_or(|s| s.is_empty());
            if needs_name {
                obj.insert("name".to_string(), Value::String(name));
            }
        }
        if let Some(pid) = parent_folder_id {
            obj.entry("parentId").or_insert_with(|| Value::String(pid));
        }
        if let Some(wk) = well_known_name {
            obj.entry("wellKnown").or_insert_with(|| Value::String(wk));
        }
        obj.entry("editable").or_insert(Value::Bool(editable));
        obj.entry("type")
            .or_insert_with(|| Value::String(if editable { "user" } else { "system" }.to_string()));
    }
    folder
}

fn is_editable_provider_folder(folder: &Value, provider: &str) -> bool {
    let is_system = folder.get("type").and_then(Value::as_str) == Some("system");
    let has_well = folder
        .get("wellKnown")
        .or_else(|| folder.get("wellKnownName"))
        .and_then(Value::as_str)
        .is_some_and(|w| !w.is_empty());
    let editable = folder.get("editable").and_then(Value::as_bool);
    if is_system || has_well || editable == Some(false) {
        return false;
    }
    if provider == "google" {
        editable == Some(true) || folder.get("type").and_then(Value::as_str) == Some("user")
    } else {
        if editable == Some(true) || folder.get("type").and_then(Value::as_str) == Some("user") {
            return true;
        }
        if folder.get("isHidden").and_then(Value::as_bool) == Some(true) {
            return false;
        }
        let name = provider_folder_name(folder).unwrap_or("");
        !name.is_empty() && !is_microsoft_system_folder_name(name)
    }
}

fn upsert_folder_row(
    conn: &Connection,
    account_id: &str,
    path: &str,
    name: &str,
    well_known: &str,
    provider_id: &str,
) -> Result<(), OpError> {
    let has_pid = column_exists(conn, "folders", "provider_id");
    let has_wk = column_exists(conn, "folders", "well_known");
    let updated = if has_pid {
        conn.execute(
            "UPDATE folders SET name = ?1, provider_id = CASE WHEN ?2 != '' THEN ?2 ELSE provider_id END WHERE account_id = ?3 AND path = ?4",
            params![name, provider_id, account_id, path],
        )
    } else {
        conn.execute(
            "UPDATE folders SET name = ?1 WHERE account_id = ?2 AND path = ?3",
            params![name, account_id, path],
        )
    }
    .map_err(|_| OpError::new("mail_db", "Folder cache update failed."))?;

    if updated == 0 {
        let res = match (has_pid, has_wk) {
            (true, true) => conn.execute(
                "INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![account_id, path, name, well_known, provider_id],
            ),
            (true, false) => conn.execute(
                "INSERT INTO folders (account_id, path, name, provider_id) VALUES (?1, ?2, ?3, ?4)",
                params![account_id, path, name, provider_id],
            ),
            (false, true) => conn.execute(
                "INSERT INTO folders (account_id, path, name, well_known) VALUES (?1, ?2, ?3, ?4)",
                params![account_id, path, name, well_known],
            ),
            (false, false) => conn.execute(
                "INSERT INTO folders (account_id, path, name) VALUES (?1, ?2, ?3)",
                params![account_id, path, name],
            ),
        };
        res.map_err(|_| OpError::new("mail_db", "Folder cache insert failed."))?;
    }
    Ok(())
}

fn rename_folder_sqlite(
    conn: &Connection,
    account_id: &str,
    old_path: &str,
    new_path: &str,
    new_name: &str,
    provider_id: &str,
) -> Result<(), OpError> {
    let has_pid = column_exists(conn, "folders", "provider_id");
    let matched_old_path: Option<String> = if has_pid && !provider_id.is_empty() {
        conn.query_row(
            "SELECT path FROM folders WHERE account_id = ?1 AND provider_id = ?2 LIMIT 1",
            params![account_id, provider_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| OpError::new("mail_db", "Folder cache lookup failed."))?
    } else {
        None
    };
    let dest_exists: i64 = if new_path != old_path && matched_old_path.as_deref() != Some(new_path)
    {
        conn.query_row(
            "SELECT COUNT(*) FROM folders WHERE account_id = ?1 AND path = ?2",
            params![account_id, new_path],
            |r| r.get(0),
        )
        .unwrap_or(0)
    } else {
        0
    };
    if dest_exists > 0 {
        return Err(OpError::new(
            "conflict",
            "The local folder cache already has a folder at the target path.",
        ));
    }
    let updated = if has_pid && !provider_id.is_empty() {
        conn.execute(
            "UPDATE folders SET path = ?1, name = ?2 WHERE account_id = ?3 AND (path = ?4 OR provider_id = ?5)",
            params![new_path, new_name, account_id, old_path, provider_id],
        )
    } else {
        conn.execute(
            "UPDATE folders SET path = ?1, name = ?2 WHERE account_id = ?3 AND path = ?4",
            params![new_path, new_name, account_id, old_path],
        )
    }
    .map_err(|_| OpError::new("mail_db", "Folder cache rewrite failed."))?;
    if updated == 0 {
        upsert_folder_row(conn, account_id, new_path, new_name, "", provider_id)?;
    }
    if table_exists(conn, "messages") {
        if !old_path.is_empty() && old_path != new_path {
            conn.execute(
                "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                params![new_path, account_id, old_path],
            )
            .map_err(|_| OpError::new("mail_db", "Message folder cache rewrite failed."))?;
        }
        if let Some(actual_old) = matched_old_path.as_deref() {
            if !actual_old.is_empty() && actual_old != old_path && actual_old != new_path {
                conn.execute(
                    "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                    params![new_path, account_id, actual_old],
                )
                .map_err(|_| OpError::new("mail_db", "Message folder cache rewrite failed."))?;
            }
        }
    }
    Ok(())
}

fn recompute_folder_counts(conn: &Connection, account_id: &str, folder_paths: &[&str]) {
    let has_unread = column_exists(conn, "folders", "unread");
    let has_total = column_exists(conn, "folders", "total");
    if (!has_unread && !has_total) || !table_exists(conn, "messages") {
        return;
    }
    let not_pending = if column_exists(conn, "messages", "draft_pending") {
        "COALESCE(draft_pending, 0) = 0"
    } else {
        "1 = 1"
    };
    let mut seen = HashSet::new();
    for &fp in folder_paths {
        if fp.is_empty() || !seen.insert(fp) {
            continue;
        }
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
             FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending}"
        );
        if let Ok((total, unread)) = conn.query_row(&sql, params![account_id, fp], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        }) {
            if has_unread && has_total {
                let _ = conn.execute(
                    "UPDATE folders SET total = ?1, unread = ?2 WHERE account_id = ?3 AND path = ?4",
                    params![total, unread, account_id, fp],
                );
            } else if has_unread {
                let _ = conn.execute(
                    "UPDATE folders SET unread = ?1 WHERE account_id = ?2 AND path = ?3",
                    params![unread, account_id, fp],
                );
            } else {
                let _ = conn.execute(
                    "UPDATE folders SET total = ?1 WHERE account_id = ?2 AND path = ?3",
                    params![total, account_id, fp],
                );
            }
        }
    }
}

fn require_account_and_secret(
    profile_dir: &Path,
    account_id: &str,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<(AccountRow, Vec<FolderRow>, &'static str, ProviderSecret, String), OpError> {
    let (account, local_rows) = with_mail_read(profile_dir, |conn| {
        let account = load_account(conn, account_id)?
            .ok_or_else(|| OpError::new("no_account", "Connect the mailbox first."))?;
        let local_rows = load_folders(conn, &account.id)?;
        Ok((account, local_rows))
    })?;
    let provider = provider_of(&account);
    if provider != "google" && provider != "microsoft" {
        return Err(OpError::new(
            "imap_only",
            "These permissions need a Google or Microsoft account.",
        ));
    }
    let secret = read_provider_secret(read_secret, &account.id, provider)?;
    let base = resolve_provider_base(provider, &secret)?;
    Ok((account, local_rows, provider, secret, base))
}

pub fn handle_list_provider_folders(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<Value, OpError> {
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return Ok(json!({
            "api": false,
            "reason": "no_account",
            "folders": [],
            "accountId": Value::Null,
            "provider": "",
            "source": "imap"
        }));
    };
    let Some(account) = with_mail_read(profile_dir, |conn| load_account(conn, account_id))? else {
        return Ok(json!({
            "api": false,
            "reason": "no_account",
            "folders": [],
            "accountId": Value::Null,
            "provider": "",
            "source": "imap"
        }));
    };
    let provider = provider_of(&account);
    if provider != "google" && provider != "microsoft" {
        return Ok(json!({
            "api": false,
            "reason": "imap_only",
            "message": "These permissions need a Google or Microsoft account.",
            "folders": [],
            "provider": "",
            "accountId": account.id,
            "grantedScopes": "",
            "source": "imap"
        }));
    }
    let Ok(secret) = read_provider_secret(read_secret, &account.id, provider) else {
        return Ok(json!({
            "api": false,
            "reason": "oauth_missing",
            "message": "Grant Google or Microsoft organize permission first.",
            "folders": [],
            "provider": provider,
            "accountId": account.id,
            "grantedScopes": "",
            "source": "imap"
        }));
    };
    let base = resolve_provider_base(provider, &secret)?;
    let raw_folders = fetch_provider_folders(
        provider,
        &base,
        secret.access_token.as_deref().unwrap_or(""),
        "Could not list provider folders.",
    )?;
    let folders = Value::Array(
        raw_folders
            .into_iter()
            .map(|f| normalize_provider_folder(f, provider))
            .collect(),
    );
    Ok(json!({
        "api": true,
        "reason": "",
        "folders": folders,
        "provider": provider,
        "accountId": account.id,
        "grantedScopes": secret.granted_scopes.unwrap_or_default(),
        "source": if provider == "google" { "gmail" } else { "graph" }
    }))
}

pub fn handle_create_provider_folder(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    assert_folder_journal_ok(&profile_dir.join("folder-recovery.sqlite"))?;
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::new("no_account", "Connect the mailbox first."))?;
    let raw_name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OpError::new("invalid", "Enter a folder name."))?;
    let (acc, local_rows, provider, secret, base) =
        require_account_and_secret(profile_dir, account_id, read_secret)?;
    let token = secret.access_token.as_deref().unwrap_or("");
    let parent_id = payload
        .get("parentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (url, body, target_path, display_name) = if provider == "google" {
        let delimiter = if acc.delimiter.is_empty() {
            "/"
        } else {
            acc.delimiter.as_str()
        };
        let leaf = crate::folder_name(raw_name, delimiter)
            .map_err(|code| OpError::new(code, "Enter a valid folder name."))?;
        let full_name = if let Some(pid) = parent_id {
            let local_parent = local_rows
                .into_iter()
                .find(|f| (!f.provider_id.is_empty() && f.provider_id == pid) || f.path == pid);
            let parent_name = if let Some(p) = local_parent {
                if !p.well_known.is_empty() || p.path.eq_ignore_ascii_case("INBOX") {
                    return Err(OpError::new(
                        "unsupported",
                        "Folder creation is not permitted under this parent.",
                    ));
                }
                p.path
            } else {
                let folders = fetch_provider_folders(
                    "google",
                    &base,
                    token,
                    "Could not verify parent label.",
                )?;
                let found = folders
                    .iter()
                    .find(|f| {
                        f.get("id").and_then(Value::as_str) == Some(pid)
                            || f.get("name").and_then(Value::as_str) == Some(pid)
                    })
                    .ok_or_else(|| OpError::new("not-found", "Parent label was not found."))?;
                if !is_editable_provider_folder(found, provider) {
                    return Err(OpError::new(
                        "unsupported",
                        "Folder creation is not permitted under this parent.",
                    ));
                }
                found
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(pid)
                    .to_string()
            };
            format!("{parent_name}{delimiter}{leaf}")
        } else {
            leaf.to_string()
        };
        (
            format!("{base}/labels"),
            json!({ "name": full_name }),
            full_name.clone(),
            full_name,
        )
    } else {
        let delimiter = if acc.delimiter.is_empty() {
            "/"
        } else {
            acc.delimiter.as_str()
        };
        if let Some(pid) = parent_id {
            let local_parent = local_rows
                .into_iter()
                .find(|f| (!f.provider_id.is_empty() && f.provider_id == pid) || f.path == pid);
            let graph_parent_id = local_parent
                .as_ref()
                .filter(|p| !p.provider_id.is_empty())
                .map(|p| p.provider_id.as_str())
                .unwrap_or(pid);
            let full_path = local_parent
                .as_ref()
                .map(|p| format!("{}{delimiter}{raw_name}", p.path))
                .unwrap_or_else(|| raw_name.to_string());
            (
                format!(
                    "{base}/mailFolders/{}/childFolders",
                    percent_encode_segment(graph_parent_id)
                ),
                json!({ "displayName": raw_name }),
                full_path,
                raw_name.to_string(),
            )
        } else {
            (
                format!("{base}/mailFolders"),
                json!({ "displayName": raw_name }),
                raw_name.to_string(),
                raw_name.to_string(),
            )
        }
    };

    let res = http_json("POST", &url, token, Some(&body));
    if !res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Could not create provider folder.",
        ));
    }
    let out_raw = res.body.unwrap_or_else(|| {
        if provider == "google" {
            json!({ "name": target_path, "type": "user" })
        } else {
            json!({ "displayName": display_name })
        }
    });
    let created_pid = out_raw
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let returned_name = provider_folder_name(&out_raw)
        .unwrap_or(if provider == "google" {
            target_path.as_str()
        } else {
            display_name.as_str()
        })
        .to_string();
    let (created_path, created_name) = if provider == "google" {
        (returned_name.clone(), returned_name)
    } else if parent_id.is_some() {
        (target_path, returned_name)
    } else {
        (returned_name.clone(), returned_name)
    };
    let out = normalize_provider_folder(out_raw, provider);
    let acc_id = acc.id.clone();
    let created_path_w = created_path.clone();
    let created_name_w = created_name.clone();
    let created_pid_w = created_pid.clone();
    with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        upsert_folder_row(
            conn,
            &acc_id,
            &created_path_w,
            &created_name_w,
            "",
            &created_pid_w,
        )
    })?;
    emit("mail:accountsUpdated", json!({ "source": "server" }));
    emit(
        "mail:folderManagementChanged",
        json!({ "accountId": acc.id }),
    );
    Ok(out)
}

pub fn handle_rename_provider_folder(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    assert_folder_journal_ok(&profile_dir.join("folder-recovery.sqlite"))?;
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::new("no_account", "Connect the mailbox first."))?;
    let folder_id = payload
        .get("folderId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OpError::new("unsupported", "Choose a folder to rename."))?;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OpError::new("invalid", "Enter a new folder name."))?;
    let (acc, local_rows, provider, secret, base) =
        require_account_and_secret(profile_dir, account_id, read_secret)?;

    let token = secret.access_token.as_deref().unwrap_or("");
    let folders =
        fetch_provider_folders(provider, &base, token, "Could not verify folder listing.")?;
    let mut fetched_child: Option<Value> = None;
    let source = folders
        .iter()
        .find(|f| f.get("id").and_then(Value::as_str) == Some(folder_id))
        .or_else(|| {
            folders
                .iter()
                .find(|f| provider_folder_name(f) == Some(folder_id))
        });
    let source = match source {
        Some(found) => found,
        None if provider == "microsoft" => {
            let direct = http_json(
                "GET",
                &format!("{base}/mailFolders/{}", percent_encode_segment(folder_id)),
                token,
                None,
            );
            if direct.status.is_some_and(|s| (200..300).contains(&s)) {
                fetched_child = direct.body.filter(|b| b.get("id").is_some());
            }
            fetched_child.as_ref().ok_or_else(|| {
                OpError::new(
                    "unsupported",
                    "Choose an existing editable user folder or label in this mailbox. System folders are protected.",
                )
            })?
        }
        None => {
            return Err(OpError::new(
                "unsupported",
                "Choose an existing editable user folder or label in this mailbox. System folders are protected.",
            ));
        }
    };
    if !is_editable_provider_folder(source, provider) {
        return Err(OpError::new(
            "unsupported",
            "Choose an existing editable user folder or label in this mailbox. System folders are protected.",
        ));
    }
    let actual_id = source
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(folder_id);
    let old_name = provider_folder_name(source).unwrap_or(folder_id);
    let delimiter = if acc.delimiter.is_empty() {
        "/"
    } else {
        acc.delimiter.as_str()
    };

    if provider == "google" {
        let child_prefix = format!("{old_name}{delimiter}");
        let mut renames: Vec<(String, String, String)> = vec![(
            actual_id.to_string(),
            old_name.to_string(),
            name.to_string(),
        )];
        let mut children: Vec<(String, String)> = folders
            .iter()
            .filter_map(|f| {
                let id = f.get("id").and_then(Value::as_str)?;
                let cname = f.get("name").and_then(Value::as_str)?;
                if cname.starts_with(&child_prefix) {
                    Some((id.to_string(), cname.to_string()))
                } else {
                    None
                }
            })
            .collect();
        children.sort_by_key(|(_, cname)| cname.len());
        for (cid, cname) in children {
            let next_child = format!("{name}{}", &cname[old_name.len()..]);
            renames.push((cid, cname, next_child));
        }
        if renames
            .iter()
            .skip(1)
            .any(|(_, old_child, _)| old_child.eq_ignore_ascii_case(name))
        {
            return Err(OpError::new(
                "invalid",
                "A label cannot be renamed into one of its own sub-labels.",
            ));
        }
        let moving_ids: HashSet<&str> = renames.iter().map(|(id, _, _)| id.as_str()).collect();
        for (_, _, target) in &renames {
            let collision = folders.iter().any(|f| {
                let id = f.get("id").and_then(Value::as_str).unwrap_or("");
                let fname = f.get("name").and_then(Value::as_str).unwrap_or("");
                !moving_ids.contains(id) && fname.eq_ignore_ascii_case(target)
            });
            if collision {
                return Err(OpError::new(
                    "collision",
                    format!("“{target}” already exists, so this rename was not started."),
                ));
            }
        }

        let mut primary_body: Option<Value> = None;
        let mut new_root = name.to_string();
        let mut updated_steps: Vec<(String, String, String)> = Vec::new();
        for (idx, (lbl_id, old_lbl_path, next_lbl_path)) in renames.iter().enumerate() {
            let target_name = if idx == 0 {
                next_lbl_path.clone()
            } else {
                format!("{new_root}{}", &old_lbl_path[old_name.len()..])
            };
            let res = http_json(
                "PATCH",
                &format!("{base}/labels/{}", percent_encode_segment(lbl_id)),
                token,
                Some(&json!({ "name": target_name })),
            );
            if !res.status.is_some_and(|s| (200..300).contains(&s)) {
                if idx == 0 {
                    return Err(OpError::new(
                        "PROVIDER_ERROR",
                        "Could not rename provider folder.",
                    ));
                }
                let acc_id = acc.id.clone();
                let updated_steps_w = updated_steps.clone();
                let local_rows_w = local_rows.clone();
                with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
                    if let Ok(tx) =
                        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    {
                        for (u_id, u_old, u_new) in &updated_steps_w {
                            let db_old = local_rows_w
                                .iter()
                                .find(|r| {
                                    (!r.provider_id.is_empty() && r.provider_id == *u_id)
                                        || r.path == *u_old
                                })
                                .map(|r| r.path.as_str())
                                .unwrap_or(u_old.as_str());
                            let _ = rename_folder_sqlite(&tx, &acc_id, db_old, u_new, u_new, u_id);
                            if db_old != u_old && table_exists(&tx, "messages") {
                                let _ = tx.execute(
                                    "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                                    params![u_new, acc_id, u_old],
                                );
                            }
                        }
                        let _ = tx.commit();
                    }
                    Ok(())
                })?;
                emit("mail:accountsUpdated", json!({ "source": "server" }));
                emit(
                    "mail:folderManagementChanged",
                    json!({ "accountId": acc.id }),
                );
                return Err(OpError::new(
                    "partial",
                    "The label was renamed, but one or more nested child labels could not be renamed.",
                ));
            }
            if idx == 0 {
                if let Some(ref body) = res.body {
                    if let Some(returned) = provider_folder_name(body) {
                        new_root = returned.to_string();
                    }
                }
                primary_body = res.body;
            }
            let effective_next = if idx == 0 {
                new_root.clone()
            } else {
                target_name
            };
            updated_steps.push((lbl_id.clone(), old_lbl_path.clone(), effective_next));
        }

        let acc_id = acc.id.clone();
        let updated_steps_w = updated_steps.clone();
        let local_rows_w = local_rows.clone();
        with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| OpError::new("mail_db", "Folder cache transaction failed."))?;
            for (u_id, u_old, u_new) in &updated_steps_w {
                let db_old = local_rows_w
                    .iter()
                    .find(|r| (!r.provider_id.is_empty() && r.provider_id == *u_id) || r.path == *u_old)
                    .map(|r| r.path.as_str())
                    .unwrap_or(u_old.as_str());
                rename_folder_sqlite(&tx, &acc_id, db_old, u_new, u_new, u_id)?;
                if db_old != u_old && table_exists(&tx, "messages") {
                    tx.execute(
                        "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                        params![u_new, acc_id, u_old],
                    )
                    .map_err(|_| OpError::new("mail_db", "Message folder cache rewrite failed."))?;
                }
            }
            tx.commit()
                .map_err(|_| OpError::new("mail_db", "Folder cache commit failed."))?;
            Ok(())
        })?;
        let out_raw = primary_body
            .unwrap_or_else(|| json!({ "id": actual_id, "name": new_root, "type": "user" }));
        let out = normalize_provider_folder(out_raw, provider);
        emit("mail:accountsUpdated", json!({ "source": "server" }));
        emit(
            "mail:folderManagementChanged",
            json!({ "accountId": acc.id }),
        );
        return Ok(out);
    }

    let patch_url = format!("{base}/mailFolders/{}", percent_encode_segment(actual_id));
    let patch_body = json!({ "displayName": name });
    let res = http_json("PATCH", &patch_url, token, Some(&patch_body));
    if !res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Could not rename provider folder.",
        ));
    }
    let out_raw = res
        .body
        .unwrap_or_else(|| json!({ "id": actual_id, "displayName": name }));
    let new_display = provider_folder_name(&out_raw).unwrap_or(name).to_string();
    let old_path = local_rows
        .iter()
        .find(|r| (!r.provider_id.is_empty() && r.provider_id == actual_id) || r.path == old_name)
        .map(|r| r.path.as_str())
        .unwrap_or(old_name);
    let (new_path, new_name) = if let Some((parent_prefix, _)) = old_path.rsplit_once(delimiter) {
        (
            format!("{parent_prefix}{delimiter}{new_display}"),
            new_display,
        )
    } else {
        (new_display.clone(), new_display)
    };
    let out = normalize_provider_folder(out_raw, provider);
    let child_prefix = format!("{old_path}{delimiter}");
    let mut child_rows: Vec<&FolderRow> = local_rows
        .iter()
        .filter(|r| r.path.starts_with(&child_prefix))
        .collect();
    child_rows.sort_by_key(|r| r.path.len());
    let mut steps: Vec<(String, String, String, String)> = vec![(
        old_path.to_string(),
        new_path.clone(),
        new_name.clone(),
        actual_id.to_string(),
    )];
    for child in child_rows {
        let suffix = &child.path[old_path.len()..];
        let child_new_path = format!("{new_path}{suffix}");
        let child_name = if child.name.is_empty() {
            child_new_path
                .rsplit_once(delimiter)
                .map_or(child_new_path.as_str(), |(_, leaf)| leaf)
                .to_string()
        } else {
            child.name.clone()
        };
        steps.push((
            child.path.clone(),
            child_new_path,
            child_name,
            child.provider_id.clone(),
        ));
    }
    let acc_id = acc.id.clone();
    let old_path_w = old_path.to_owned();
    let new_path_w = new_path.clone();
    let child_prefix_w = child_prefix.clone();
    with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        let moving_old_paths: HashSet<&str> =
            steps.iter().map(|(old_p, _, _, _)| old_p.as_str()).collect();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| OpError::new("mail_db", "Folder cache transaction failed."))?;
        for (s_old, s_new, _, _) in &steps {
            if s_new != s_old && !moving_old_paths.contains(s_new.as_str()) {
                let dest_exists: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM folders WHERE account_id = ?1 AND path = ?2",
                        params![acc_id, s_new],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if dest_exists > 0 {
                    return Err(OpError::new(
                        "conflict",
                        "The local folder cache already has a folder at the target path.",
                    ));
                }
            }
        }
        for (s_old, s_new, s_name, s_pid) in &steps {
            rename_folder_sqlite(&tx, &acc_id, s_old, s_new, s_name, s_pid)?;
        }
        if old_path_w != new_path_w && table_exists(&tx, "messages") {
            let mut msg_paths_stmt = tx
                .prepare("SELECT DISTINCT folder_path FROM messages WHERE account_id = ?1")
                .map_err(|_| OpError::new("mail_db", "Message folder lookup failed."))?;
            let msg_paths: Vec<String> = msg_paths_stmt
                .query_map([&acc_id], |r| r.get(0))
                .map_err(|_| OpError::new("mail_db", "Message folder lookup failed."))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| OpError::new("mail_db", "Message folder lookup failed."))?;
            drop(msg_paths_stmt);
            for fp in msg_paths {
                if fp.starts_with(&child_prefix_w) {
                    let next_fp = format!("{new_path_w}{}", &fp[old_path_w.len()..]);
                    tx.execute(
                        "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                        params![next_fp, acc_id, fp],
                    )
                    .map_err(|_| OpError::new("mail_db", "Message folder cache rewrite failed."))?;
                }
            }
        }
        tx.commit()
            .map_err(|_| OpError::new("mail_db", "Folder cache commit failed."))?;
        Ok(())
    })?;
    emit("mail:accountsUpdated", json!({ "source": "server" }));
    emit(
        "mail:folderManagementChanged",
        json!({ "accountId": acc.id }),
    );
    Ok(out)
}

fn is_microsoft_system_folder_token(value: &str) -> bool {
    is_microsoft_system_folder_name(value)
        || matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "sentitems"
                | "deleteditems"
                | "junkemail"
                | "msgfolderroot"
                | "clutter"
                | "recoverableitemsdeletions"
                | "scheduled"
                | "searchfolders"
                | "trash"
                | "spam"
        )
}

fn is_microsoft_local_folder_protected(row: &FolderRow, delimiter: &str) -> bool {
    !folder_row_is_user(row)
        || (!row.provider_id.is_empty() && is_microsoft_system_folder_token(&row.provider_id))
        || (!row.path.contains(delimiter)
            && (is_microsoft_system_folder_token(&row.path)
                || is_microsoft_system_folder_token(&row.name)))
}

fn load_folder_parent_links(conn: &Connection, account_id: &str) -> HashMap<String, String> {
    let mut links = HashMap::new();
    if !column_exists(conn, "folders", "parent_id") {
        return links;
    }
    let has_pid = column_exists(conn, "folders", "provider_id");
    let sql = if has_pid {
        "SELECT path, COALESCE(provider_id, ''), COALESCE(parent_id, '') FROM folders WHERE account_id = ?1"
    } else {
        "SELECT path, '', COALESCE(parent_id, '') FROM folders WHERE account_id = ?1"
    };
    let Ok(mut stmt) = conn.prepare(sql) else {
        return links;
    };
    let Ok(rows) = stmt.query_map([account_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    }) else {
        return links;
    };
    for (path, pid, parent_id) in rows.flatten() {
        let parent = parent_id.trim();
        if parent.is_empty() {
            continue;
        }
        links.insert(path, parent.to_string());
        if !pid.is_empty() {
            links.insert(pid, parent.to_string());
        }
    }
    links
}

fn folder_parent_id_is_notnull(conn: &Connection) -> bool {
    let Ok(mut stmt) = conn.prepare("PRAGMA table_info(folders)") else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if row.get::<_, String>(1).ok().as_deref() == Some("parent_id") {
            return row.get::<_, i64>(3).unwrap_or(0) != 0;
        }
    }
    false
}

fn microsoft_local_folder_cycle(
    local_rows: &[FolderRow],
    parent_links: &HashMap<String, String>,
    source_path: &str,
    remote_source_id: &str,
    dest_raw: &str,
    local_dest: Option<&FolderRow>,
    delimiter: &str,
) -> bool {
    if dest_raw == remote_source_id || (!source_path.is_empty() && dest_raw == source_path) {
        return true;
    }
    let child_prefix = (!source_path.is_empty()).then(|| format!("{source_path}{delimiter}"));
    if let Some(dest) = local_dest {
        if (!source_path.is_empty()
            && (dest.path == source_path
                || child_prefix
                    .as_deref()
                    .is_some_and(|prefix| dest.path.starts_with(prefix))))
            || (!dest.provider_id.is_empty() && dest.provider_id == remote_source_id)
        {
            return true;
        }
    }
    if parent_links.is_empty() {
        return false;
    }
    let mut cursor = local_dest
        .map(|d| {
            if !d.provider_id.is_empty() {
                d.provider_id.as_str()
            } else {
                d.path.as_str()
            }
        })
        .unwrap_or(dest_raw);
    let mut seen = HashSet::new();
    for _ in 0..=local_rows.len() {
        if !seen.insert(cursor.to_string()) {
            break;
        }
        let Some(parent) = parent_links.get(cursor) else {
            break;
        };
        if parent == remote_source_id || (!source_path.is_empty() && parent == source_path) {
            return true;
        }
        cursor = parent.as_str();
    }
    false
}

fn fetch_microsoft_folder_by_id(base: &str, token: &str, folder_id: &str) -> Option<Value> {
    let res = http_json(
        "GET",
        &format!("{base}/mailFolders/{}", percent_encode_segment(folder_id)),
        token,
        None,
    );
    if res.status.is_some_and(|s| (200..300).contains(&s)) {
        res.body.filter(|b| b.get("id").is_some())
    } else {
        None
    }
}

fn remote_microsoft_folder_is_descendant(
    base: &str,
    token: &str,
    remote_source_id: &str,
    dest_folder: &Value,
) -> bool {
    let mut seen = HashSet::new();
    let mut current_id = dest_folder
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut next_parent = dest_folder
        .get("parentFolderId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    for _ in 0..64 {
        if current_id == remote_source_id || next_parent == remote_source_id {
            return true;
        }
        if next_parent.is_empty()
            || next_parent.eq_ignore_ascii_case("msgfolderroot")
            || !seen.insert(next_parent.clone())
        {
            break;
        }
        let Some(parent_val) = fetch_microsoft_folder_by_id(base, token, &next_parent) else {
            break;
        };
        current_id = parent_val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        next_parent = parent_val
            .get("parentFolderId")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
    }
    false
}

fn build_microsoft_move_steps(
    local_rows: &[FolderRow],
    old_path: &str,
    new_path: &str,
    moved_name: &str,
    moved_pid: &str,
    delimiter: &str,
) -> Vec<(String, String, String, String)> {
    let child_prefix = format!("{old_path}{delimiter}");
    let mut child_rows: Vec<&FolderRow> = local_rows
        .iter()
        .filter(|r| r.path.starts_with(&child_prefix))
        .collect();
    child_rows.sort_by_key(|r| r.path.len());
    let mut steps = vec![(
        old_path.to_string(),
        new_path.to_string(),
        moved_name.to_string(),
        moved_pid.to_string(),
    )];
    for child in child_rows {
        let suffix = &child.path[old_path.len()..];
        let child_new_path = format!("{new_path}{suffix}");
        let child_name = if child.name.is_empty() {
            child_new_path
                .rsplit_once(delimiter)
                .map_or(child_new_path.as_str(), |(_, leaf)| leaf)
                .to_string()
        } else {
            child.name.clone()
        };
        steps.push((
            child.path.clone(),
            child_new_path,
            child_name,
            child.provider_id.clone(),
        ));
    }
    steps
}

struct MicrosoftMoveEnv<'a> {
    profile_dir: &'a Path,
    acc: &'a AccountRow,
    base: &'a str,
    token: &'a str,
}

fn move_microsoft_provider_folder(
    env: &MicrosoftMoveEnv<'_>,
    local_rows: Vec<FolderRow>,
    folder_id: &str,
    destination_id: &str,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    let profile_dir = env.profile_dir;
    let acc = env.acc;
    let base = env.base;
    let token = env.token;
    let delimiter = if acc.delimiter.is_empty() {
        "/"
    } else {
        acc.delimiter.as_str()
    };
    let parent_links = with_mail_read(profile_dir, |conn| {
        Ok(load_folder_parent_links(conn, &acc.id))
    })?;

    if is_microsoft_system_folder_token(folder_id) {
        return Err(OpError::new(
            "unsupported",
            "Only user folders can be moved.",
        ));
    }

    let local_source = local_rows
        .iter()
        .find(|r| !r.provider_id.is_empty() && r.provider_id == folder_id)
        .or_else(|| local_rows.iter().find(|r| r.path == folder_id))
        .or_else(|| local_rows.iter().find(|r| r.name == folder_id));

    let remote_source_json = if let Some(src_row) = local_source {
        if is_microsoft_local_folder_protected(src_row, delimiter) {
            return Err(OpError::new(
                "unsupported",
                "Only user folders can be moved.",
            ));
        }
        None
    } else {
        let fetched = fetch_microsoft_folder_by_id(base, token, folder_id)
            .ok_or_else(|| OpError::new("not-found", "That folder is no longer in Outlook."))?;
        if !is_editable_provider_folder(&fetched, "microsoft") {
            return Err(OpError::new(
                "unsupported",
                "Only user folders can be moved.",
            ));
        }
        Some(fetched)
    };

    let remote_source_id = local_source
        .filter(|r| !r.provider_id.is_empty())
        .map(|r| r.provider_id.as_str())
        .or_else(|| {
            remote_source_json
                .as_ref()
                .and_then(|v| v.get("id").and_then(Value::as_str))
        })
        .unwrap_or(folder_id)
        .to_string();
    let old_path = local_source.map(|r| r.path.clone()).unwrap_or_default();
    let source_leaf = local_source
        .map(|r| {
            if !r.name.is_empty() {
                r.name.as_str()
            } else {
                r.path
                    .rsplit_once(delimiter)
                    .map_or(r.path.as_str(), |(_, leaf)| leaf)
            }
        })
        .or_else(|| remote_source_json.as_ref().and_then(provider_folder_name))
        .unwrap_or(folder_id)
        .to_string();

    let dest_raw = destination_id.trim();
    let moving_to_root = dest_raw.is_empty() || dest_raw.eq_ignore_ascii_case("msgfolderroot");

    let mut local_dest = None;
    let mut remote_dest_json = None;
    if !moving_to_root {
        if dest_raw == folder_id
            || microsoft_local_folder_cycle(
                &local_rows,
                &parent_links,
                &old_path,
                &remote_source_id,
                dest_raw,
                None,
                delimiter,
            )
        {
            return Err(OpError::new(
                "invalid",
                "A folder cannot move into itself or one of its own sub-folders.",
            ));
        }

        local_dest = local_rows
            .iter()
            .find(|r| !r.provider_id.is_empty() && r.provider_id == dest_raw)
            .or_else(|| local_rows.iter().find(|r| r.path == dest_raw))
            .or_else(|| {
                local_rows.iter().find(|r| {
                    !r.well_known.is_empty() && graph_well_known_matches(&r.well_known, dest_raw)
                })
            })
            .or_else(|| local_rows.iter().find(|r| r.name == dest_raw));

        if microsoft_local_folder_cycle(
            &local_rows,
            &parent_links,
            &old_path,
            &remote_source_id,
            dest_raw,
            local_dest,
            delimiter,
        ) {
            return Err(OpError::new(
                "invalid",
                "A folder cannot move into itself or one of its own sub-folders.",
            ));
        }

        if local_dest.is_none() && !is_microsoft_system_folder_token(dest_raw) {
            let dest_val = fetch_microsoft_folder_by_id(base, token, dest_raw)
                .ok_or_else(|| OpError::new("not-found", "Destination folder was not found."))?;
            if remote_microsoft_folder_is_descendant(base, token, &remote_source_id, &dest_val) {
                return Err(OpError::new(
                    "invalid",
                    "A folder cannot move into itself or one of its own sub-folders.",
                ));
            }
            remote_dest_json = Some(dest_val);
        }
    }

    let target_dest = if moving_to_root {
        "msgfolderroot".to_string()
    } else {
        local_dest
            .filter(|d| !d.provider_id.is_empty())
            .map(|d| d.provider_id.clone())
            .or_else(|| {
                remote_dest_json
                    .as_ref()
                    .and_then(|v| v.get("id").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .unwrap_or_else(|| dest_raw.to_string())
    };

    let dest_parent_path = if moving_to_root {
        String::new()
    } else if let Some(d) = local_dest {
        d.path.clone()
    } else {
        remote_dest_json
            .as_ref()
            .and_then(provider_folder_name)
            .unwrap_or("")
            .to_string()
    };

    if !old_path.is_empty() && !source_leaf.is_empty() {
        let tentative_new_path = if dest_parent_path.is_empty() {
            source_leaf.clone()
        } else {
            format!("{dest_parent_path}{delimiter}{source_leaf}")
        };
        if tentative_new_path != old_path {
            let planned = build_microsoft_move_steps(
                &local_rows,
                &old_path,
                &tentative_new_path,
                &source_leaf,
                &remote_source_id,
                delimiter,
            );
            let moving_old_paths: HashSet<&str> = planned
                .iter()
                .map(|(s_old, _, _, _)| s_old.as_str())
                .collect();
            for (_, s_new, _, _) in &planned {
                if local_rows.iter().any(|r| {
                    !moving_old_paths.contains(r.path.as_str())
                        && r.path.eq_ignore_ascii_case(s_new)
                }) {
                    return Err(OpError::new(
                        "collision",
                        format!("“{s_new}” already exists, so this move was not started."),
                    ));
                }
            }
        }
    }

    let url = format!(
        "{base}/mailFolders/{}/move",
        percent_encode_segment(&remote_source_id)
    );
    let res = http_json(
        "POST",
        &url,
        token,
        Some(&json!({ "destinationId": target_dest })),
    );
    if !res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Could not move provider folder.",
        ));
    }

    let out_raw = res
        .body
        .unwrap_or_else(|| json!({ "id": remote_source_id, "destinationId": target_dest }));
    let moved_pid = out_raw
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&remote_source_id)
        .to_string();
    let moved_name = provider_folder_name(&out_raw)
        .unwrap_or(&source_leaf)
        .to_string();
    let effective_parent_path = if !dest_parent_path.is_empty() || moving_to_root {
        dest_parent_path
    } else if let Some(pid) = out_raw
        .get("parentFolderId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("msgfolderroot"))
    {
        local_rows
            .iter()
            .find(|r| !r.provider_id.is_empty() && r.provider_id == pid)
            .map(|r| r.path.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let final_new_path = if effective_parent_path.is_empty() {
        moved_name.clone()
    } else {
        format!("{effective_parent_path}{delimiter}{moved_name}")
    };
    let new_parent_pid = if moving_to_root {
        String::new()
    } else {
        out_raw
            .get("parentFolderId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&target_dest)
            .to_string()
    };

    let acc_id = acc.id.clone();
    let delimiter_owned = delimiter.to_owned();
    let final_new_path_w = final_new_path.clone();
    let moved_name_w = moved_name.clone();
    let moved_pid_w = moved_pid.clone();
    let new_parent_pid_w = new_parent_pid.clone();
    with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| OpError::new("mail_db", "Folder cache transaction failed."))?;
        let effective_old_path = if !old_path.is_empty() {
            old_path
        } else {
            local_rows
                .iter()
                .find(|r| !r.provider_id.is_empty() && r.provider_id == moved_pid_w)
                .map(|r| r.path.clone())
                .unwrap_or_default()
        };
        if !effective_old_path.is_empty() {
            let steps = build_microsoft_move_steps(
                &local_rows,
                &effective_old_path,
                &final_new_path_w,
                &moved_name_w,
                &moved_pid_w,
                &delimiter_owned,
            );
            let moving_old_paths: HashSet<&str> = steps
                .iter()
                .map(|(s_old, _, _, _)| s_old.as_str())
                .collect();
            for (s_old, s_new, _, _) in &steps {
                if s_new != s_old && !moving_old_paths.contains(s_new.as_str()) {
                    let dest_exists: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM folders WHERE account_id = ?1 AND path = ?2",
                            params![acc_id, s_new],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    if dest_exists > 0 {
                        return Err(OpError::new(
                            "conflict",
                            "The local folder cache already has a folder at the target path.",
                        ));
                    }
                }
            }
            for (s_old, s_new, s_name, s_pid) in &steps {
                rename_folder_sqlite(&tx, &acc_id, s_old, s_new, s_name, s_pid)?;
            }
            if effective_old_path != final_new_path_w && table_exists(&tx, "messages") {
                let child_prefix = format!("{effective_old_path}{delimiter_owned}");
                let mut msg_paths_stmt = tx
                    .prepare("SELECT DISTINCT folder_path FROM messages WHERE account_id = ?1")
                    .map_err(|_| OpError::new("mail_db", "Message folder lookup failed."))?;
                let msg_paths: Vec<String> = msg_paths_stmt
                    .query_map([&acc_id], |r| r.get(0))
                    .map_err(|_| OpError::new("mail_db", "Message folder lookup failed."))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| OpError::new("mail_db", "Message folder lookup failed."))?;
                drop(msg_paths_stmt);
                for fp in msg_paths {
                    if fp == effective_old_path || fp.starts_with(&child_prefix) {
                        let next_fp = format!("{final_new_path_w}{}", &fp[effective_old_path.len()..]);
                        tx.execute(
                            "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                            params![next_fp, acc_id, fp],
                        )
                        .map_err(|_| OpError::new("mail_db", "Message folder cache rewrite failed."))?;
                    }
                }
            }
        } else {
            upsert_folder_row(&tx, &acc_id, &final_new_path_w, &moved_name_w, "", &moved_pid_w)?;
        }

        if column_exists(&tx, "folders", "parent_id") {
            if moving_to_root && !folder_parent_id_is_notnull(&tx) {
                tx.execute(
                    "UPDATE folders SET parent_id = NULL WHERE account_id = ?1 AND path = ?2",
                    params![acc_id, final_new_path_w],
                )
            } else {
                tx.execute(
                    "UPDATE folders SET parent_id = ?1 WHERE account_id = ?2 AND path = ?3",
                    params![new_parent_pid_w, acc_id, final_new_path_w],
                )
            }
            .map_err(|_| OpError::new("mail_db", "Folder parent cache update failed."))?;
        }

        tx.commit()
            .map_err(|_| OpError::new("mail_db", "Folder cache commit failed."))?;
        Ok(())
    })?;
    emit("mail:accountsUpdated", json!({ "source": "server" }));
    emit(
        "mail:folderManagementChanged",
        json!({ "accountId": acc.id }),
    );
    Ok(normalize_provider_folder(out_raw, "microsoft"))
}

pub fn handle_move_provider_folder(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    assert_folder_journal_ok(&profile_dir.join("folder-recovery.sqlite"))?;
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::new("no_account", "Connect the mailbox first."))?;
    let folder_id = payload
        .get("folderId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| OpError::new("invalid", "Missing folderId."))?;
    let destination_id = payload
        .get("destinationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (acc, local_rows, provider, secret, base) =
        require_account_and_secret(profile_dir, account_id, read_secret)?;
    let token = secret.access_token.as_deref().unwrap_or("");

    if provider == "google" {
        let delimiter = if acc.delimiter.is_empty() {
            "/"
        } else {
            acc.delimiter.as_str()
        };

        let labels =
            fetch_provider_folders("google", &base, token, "Could not verify Gmail labels.")?;
        let source = labels
            .iter()
            .find(|f| f.get("id").and_then(Value::as_str) == Some(folder_id))
            .or_else(|| {
                labels
                    .iter()
                    .find(|f| f.get("name").and_then(Value::as_str) == Some(folder_id))
            })
            .ok_or_else(|| OpError::new("not-found", "That label is no longer in Gmail."))?;
        if !is_editable_provider_folder(source, provider) {
            return Err(OpError::new(
                "unsupported",
                "Only user labels can be moved.",
            ));
        }
        let source_id = source
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(folder_id);
        if source_id.trim().is_empty() {
            return Err(OpError::new("invalid", "Missing provider label ID."));
        }
        let source_name = source
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(folder_id);
        let leaf = source_name
            .rfind(delimiter)
            .map_or(source_name, |idx| &source_name[idx + delimiter.len()..]);
        if leaf.is_empty() {
            return Err(OpError::new("invalid", "That label name cannot be moved."));
        }

        let new_name = if destination_id.is_empty() {
            leaf.to_string()
        } else {
            let dest_label = labels
                .iter()
                .find(|f| f.get("id").and_then(Value::as_str) == Some(destination_id))
                .or_else(|| {
                    labels
                        .iter()
                        .find(|f| f.get("name").and_then(Value::as_str) == Some(destination_id))
                })
                .ok_or_else(|| OpError::new("not-found", "Destination label was not found."))?;
            if !is_editable_provider_folder(dest_label, provider) {
                return Err(OpError::new(
                    "unsupported",
                    "Move into a user label or top level.",
                ));
            }
            let dest_name = dest_label
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(destination_id);
            let child_prefix = format!("{source_name}{delimiter}");
            if dest_name == source_name || dest_name.starts_with(&child_prefix) {
                return Err(OpError::new(
                    "invalid",
                    "A label cannot move into itself or one of its own sub-labels.",
                ));
            }
            format!("{dest_name}{delimiter}{leaf}")
        };
        if new_name == source_name {
            return Err(OpError::new("invalid", "This label is already there."));
        }

        let child_prefix = format!("{source_name}{delimiter}");
        let mut moves: Vec<(String, String, String)> = vec![(
            source_id.to_string(),
            source_name.to_string(),
            new_name.clone(),
        )];
        let mut children: Vec<(String, String)> = labels
            .iter()
            .filter_map(|f| {
                let id = f
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())?;
                let name = f.get("name").and_then(Value::as_str)?;
                if name.starts_with(&child_prefix) {
                    Some((id.to_string(), name.to_string()))
                } else {
                    None
                }
            })
            .collect();
        children.sort_by_key(|(_, name)| name.len());
        for (cid, cname) in children {
            let next_child = format!("{new_name}{}", &cname[source_name.len()..]);
            moves.push((cid, cname, next_child));
        }

        let moving_ids: HashSet<&str> = moves.iter().map(|(id, _, _)| id.as_str()).collect();
        for (_, _, target) in &moves {
            let collision = labels.iter().any(|f| {
                let id = f.get("id").and_then(Value::as_str).unwrap_or("");
                let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                !moving_ids.contains(id) && name.eq_ignore_ascii_case(target)
            });
            if collision {
                return Err(OpError::new(
                    "collision",
                    format!("“{target}” already exists, so this move was not started."),
                ));
            }
        }

        let mut primary_body: Option<Value> = None;
        let mut updated_steps: Vec<(String, String, String)> = Vec::new();
        for (idx, (lbl_id, old_path, next_path)) in moves.iter().enumerate() {
            let res = http_json(
                "PATCH",
                &format!("{base}/labels/{}", percent_encode_segment(lbl_id)),
                token,
                Some(&json!({ "name": next_path })),
            );
            if !res.status.is_some_and(|s| (200..300).contains(&s)) {
                if idx == 0 {
                    return Err(OpError::new(
                        "PROVIDER_ERROR",
                        "Could not move provider folder.",
                    ));
                }
                let acc_id = acc.id.clone();
                let updated_steps_w = updated_steps.clone();
                let local_rows_w = local_rows.clone();
                with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
                    for (u_id, u_old, u_new) in &updated_steps_w {
                        let db_old = local_rows_w
                            .iter()
                            .find(|r| {
                                (!u_id.trim().is_empty()
                                    && !r.provider_id.trim().is_empty()
                                    && r.provider_id == *u_id)
                                    || r.path == *u_old
                            })
                            .map(|r| r.path.as_str())
                            .unwrap_or(u_old.as_str());
                        let _ = rename_folder_sqlite(conn, &acc_id, db_old, u_new, u_new, u_id);
                    }
                    Ok(())
                })?;
                emit("mail:accountsUpdated", json!({ "source": "server" }));
                emit(
                    "mail:folderManagementChanged",
                    json!({ "accountId": acc.id }),
                );
                return Err(OpError::new(
                    "partial",
                    "The label moved, but one or more nested child labels could not be moved.",
                ));
            }
            if idx == 0 {
                primary_body = res.body;
            }
            updated_steps.push((lbl_id.clone(), old_path.clone(), next_path.clone()));
        }

        let acc_id = acc.id.clone();
        let updated_steps_w = updated_steps.clone();
        let local_rows_w = local_rows.clone();
        with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
            for (u_id, u_old, u_new) in &updated_steps_w {
                let db_old = local_rows_w
                    .iter()
                    .find(|r| {
                        (!u_id.trim().is_empty()
                            && !r.provider_id.trim().is_empty()
                            && r.provider_id == *u_id)
                            || r.path == *u_old
                    })
                    .map(|r| r.path.as_str())
                    .unwrap_or(u_old.as_str());
                rename_folder_sqlite(conn, &acc_id, db_old, u_new, u_new, u_id)?;
            }
            Ok(())
        })?;
        emit("mail:accountsUpdated", json!({ "source": "server" }));
        emit(
            "mail:folderManagementChanged",
            json!({ "accountId": acc.id }),
        );
        return Ok(primary_body.unwrap_or_else(|| {
            json!({
                "id": source_id,
                "name": new_name,
                "destinationId": destination_id,
            })
        }));
    }

    move_microsoft_provider_folder(
        &MicrosoftMoveEnv {
            profile_dir,
            acc: &acc,
            base: &base,
            token,
        },
        local_rows,
        folder_id,
        destination_id,
        emit,
    )
}

pub fn handle_move_folder(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    assert_folder_journal_ok(&profile_dir.join("folder-recovery.sqlite"))?;
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::new("not-found", "That account is not connected."))?;
    let (account, records) = with_mail_read(profile_dir, |conn| {
        let account = load_account(conn, account_id)?
            .ok_or_else(|| OpError::new("not-found", "That account is not connected."))?;
        let records = load_folders(conn, &account.id)?;
        Ok((account, records))
    })?;
    let delimiter = if account.delimiter.is_empty() {
        "/"
    } else {
        account.delimiter.as_str()
    };
    let source_id = payload
        .get("folderId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dest_parent = payload
        .get("destinationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = plan_imap_path_move(&records, source_id, dest_parent, delimiter)?;

    let secret = read_provider_secret(read_secret, &account.id, "")?;
    let base = allowed_api_origin(
        secret
            .api_base_url
            .as_deref()
            .unwrap_or("https://graph.microsoft.com/v1.0/me"),
    )?;
    let token = secret.access_token.as_deref().unwrap_or("");
    let rename_res = http_json(
        "POST",
        &format!("{base}/imap/renameFolder"),
        token,
        Some(&json!({ "from": plan.source, "to": plan.next })),
    );
    if !rename_res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Could not rename folder on mail server.",
        ));
    }
    let list_res = http_json("GET", &format!("{base}/imap/folders"), token, None);
    if !list_res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "partial",
            "The server renamed the folder, but the updated folder list could not be verified, so cached mail was left in place.",
        ));
    }
    let server_paths: HashSet<String> = list_res
        .body
        .as_ref()
        .and_then(|b| b.get("folders").and_then(Value::as_array))
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    f.get("path")
                        .or_else(|| f.get("id"))
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    if server_paths.is_empty() {
        return Err(OpError::new(
            "partial",
            "The server renamed the folder, but returned an empty folder list, so cached mail was left in place.",
        ));
    }

    let acc_id = account.id.clone();
    let plan_renames = plan.renames.clone();
    let plan_source = plan.source.clone();
    let moved = with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| OpError::new("mail_db", "Folder cache transaction failed."))?;
        let active_steps: Vec<&MoveStep> = plan_renames
            .iter()
            .filter(|step| server_paths.contains(&step.to))
            .collect();
        for step in &active_steps {
            let dest_exists: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM folders WHERE account_id = ?1 AND path = ?2",
                    params![acc_id, step.to],
                    |r| r.get(0),
                )
                .map_err(|_| OpError::new("mail_db", "Folder cache conflict check failed."))?;
            if dest_exists > 0 {
                return Err(OpError::new(
                    "partial",
                    "The server renamed the folder, but the local cache already had the new path, so cached mail was left in place.",
                ));
            }
        }
        let mut moved = Vec::with_capacity(active_steps.len());
        for step in active_steps {
            tx.execute(
                "UPDATE folders SET path = ?1, name = ?2 WHERE account_id = ?3 AND path = ?4",
                params![step.to, step.name, acc_id, step.from],
            )
            .map_err(|_| OpError::new("mail_db", "Folder cache rewrite failed."))?;
            tx.execute(
                "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                params![step.to, acc_id, step.from],
            )
            .map_err(|_| OpError::new("mail_db", "Message folder cache rewrite failed."))?;
            moved.push(step.clone());
        }
        if !moved.iter().any(|m| m.from == plan_source) {
            return Err(OpError::new(
                "partial",
                "The server did not show the folder at its new path, so cached mail was left in place.",
            ));
        }
        tx.commit()
            .map_err(|_| OpError::new("mail_db", "Folder cache commit failed."))?;
        Ok(moved)
    })?;
    emit("mail:accountsUpdated", json!({ "source": "server" }));
    emit(
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": plan.next, "folderIds": Value::Null }),
    );
    Ok(json!({
        "id": plan.next,
        "from": plan.source,
        "renames": moved.iter().map(|s| json!({ "from": s.from, "to": s.to })).collect::<Vec<_>>(),
        "warning": "",
    }))
}

#[derive(Debug, Clone)]
struct MoveStep {
    from: String,
    to: String,
    name: String,
}

struct ImapMovePlan {
    source: String,
    next: String,
    renames: Vec<MoveStep>,
}

fn plan_imap_path_move(
    rows: &[FolderRow],
    source_path: &str,
    dest_parent: &str,
    sep: &str,
) -> Result<ImapMovePlan, OpError> {
    let Some(row) = rows.iter().find(|r| r.path == source_path) else {
        return Err(OpError::new(
            "not-found",
            "That folder is not in this mailbox.",
        ));
    };
    if !row.well_known.is_empty() || source_path.eq_ignore_ascii_case("INBOX") {
        return Err(OpError::new("invalid", "This folder cannot be moved."));
    }
    let child_prefix = format!("{source_path}{sep}");
    if dest_parent == source_path
        || (!dest_parent.is_empty() && dest_parent.starts_with(&child_prefix))
    {
        return Err(OpError::new(
            "invalid",
            "A folder cannot move into itself or one of its own sub-folders.",
        ));
    }
    let known: HashSet<&str> = rows.iter().map(|r| r.path.as_str()).collect();
    let mut current_parent = "";
    let mut cursor = source_path;
    while let Some(cut) = cursor.rfind(sep) {
        if cut == 0 {
            break;
        }
        let maybe = &cursor[..cut];
        if known.contains(maybe) {
            current_parent = maybe;
            break;
        }
        cursor = maybe;
    }
    if dest_parent == current_parent {
        return Err(OpError::new("invalid", "This folder is already there."));
    }
    let leaf = match source_path.rfind(sep) {
        Some(pos) => &source_path[pos + sep.len()..],
        None => source_path,
    };
    if leaf.is_empty() {
        return Err(OpError::new("invalid", "That folder name cannot be moved."));
    }
    let next = if dest_parent.is_empty() {
        leaf.to_string()
    } else {
        format!("{dest_parent}{sep}{leaf}")
    };
    let moving: Vec<&FolderRow> = rows
        .iter()
        .filter(|r| r.path == source_path || r.path.starts_with(&child_prefix))
        .collect();
    let moving_paths: HashSet<&str> = moving.iter().map(|r| r.path.as_str()).collect();
    let mut renames = Vec::with_capacity(moving.len());
    let mut used = HashSet::new();
    for item in moving {
        let suffix = &item.path[source_path.len()..];
        let to = format!("{next}{suffix}");
        if rows
            .iter()
            .any(|r| r.path == to && !moving_paths.contains(r.path.as_str()))
            || !used.insert(to.clone())
        {
            return Err(OpError::new(
                "collision",
                format!("“{to}” already exists, so this move was not started."),
            ));
        }
        let name = to
            .rfind(sep)
            .map_or(to.as_str(), |idx| &to[idx + sep.len()..])
            .to_string();
        renames.push(MoveStep {
            from: item.path.clone(),
            to,
            name,
        });
    }
    Ok(ImapMovePlan {
        source: source_path.to_string(),
        next,
        renames,
    })
}

pub fn handle_modify_message_labels(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    let email_id = payload
        .get("emailId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::new("not-found", "That message is no longer in the mailbox."))?;
    let (msg, account, resolved_gid) = with_mail_read(profile_dir, |conn| {
        let msg = load_message(conn, email_id)?.ok_or_else(|| {
            OpError::new("not-found", "That message is no longer in the mailbox.")
        })?;
        if let Some(hint_acc) = payload.get("accountId").and_then(Value::as_str) {
            if hint_acc != msg.account_id {
                return Err(OpError::new(
                    "not-found",
                    "That message is no longer in the mailbox.",
                ));
            }
        }
        if msg.draft_pending {
            return Err(OpError::new(
                "conflict",
                "This selected message or mailbox connection changed. Refresh before retrying.",
            ));
        }
        let account = load_account(conn, &msg.account_id)?
            .ok_or_else(|| OpError::new("no_account", "Connect the mailbox first."))?;
        let resolved_gid = resolve_gmail_id(conn, &msg);
        Ok((msg, account, resolved_gid))
    })?;
    if provider_of(&account) != "google" {
        return Err(OpError::new(
            "invalid",
            "Outlook moves the message instead of editing Gmail labels.",
        ));
    }
    let secret = read_provider_secret(read_secret, &account.id, "google")?;
    let base = resolve_provider_base("google", &secret)?;
    let provider_id = if resolved_gid.is_empty() {
        msg.id.clone()
    } else {
        resolved_gid.clone()
    };
    let add_labels = payload
        .get("addLabelIds")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let remove_labels = payload
        .get("removeLabelIds")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let res = http_json(
        "POST",
        &format!(
            "{base}/messages/{}/modify",
            percent_encode_segment(&provider_id)
        ),
        secret.access_token.as_deref().unwrap_or(""),
        Some(&json!({
            "addLabelIds": add_labels,
            "removeLabelIds": remove_labels,
        })),
    );
    if !res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Could not update Gmail message labels.",
        ));
    }
    let result = res
        .body
        .unwrap_or_else(|| json!({ "messageId": provider_id, "labelIds": [] }));
    let result_labels: Option<Vec<String>> =
        result.get("labelIds").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let acc_id_w = account.id.clone();
    let msg_w = msg.clone();
    let resolved_gid_w = resolved_gid.clone();
    let provider_id_w = provider_id.clone();
    let add_labels_w = add_labels.clone();
    let remove_labels_w = remove_labels.clone();
    let result_w = result.clone();
    let result_labels_w = result_labels.clone();
    let labels_json = result.get("labelIds").unwrap_or(&json!([])).to_string();
    let spam_added = add_labels
        .as_array()
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("SPAM")))
        || result_labels
            .as_ref()
            .is_some_and(|arr| arr.iter().any(|l| l == "SPAM"));

    let affected_folders = with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| OpError::new("mail_db", "Gmail label update transaction failed."))?;
        if table_exists(&tx, "gmail_messages") {
            let updated = tx
                .execute(
                    "UPDATE gmail_messages SET labels_json = ?3 WHERE account_id = ?1 AND provider_id = ?2",
                    params![acc_id_w, provider_id_w, labels_json],
                )
                .map_err(|_| {
                    OpError::new("mail_db", "Failed to update Gmail message labels cache.")
                })?;
            if updated == 0 {
                if column_exists(&tx, "gmail_messages", "local_uid") {
                    let next_uid: i64 = tx
                        .query_row(
                            "SELECT COALESCE(MAX(local_uid), 0) + 1 FROM gmail_messages WHERE account_id = ?1",
                            [&acc_id_w],
                            |r| r.get(0),
                        )
                        .map_err(|_| {
                            OpError::new(
                                "mail_db",
                                "Failed to allocate local UID for Gmail labels cache.",
                            )
                        })?;
                    tx.execute(
                        "INSERT INTO gmail_messages (account_id, provider_id, local_uid, labels_json) VALUES (?1, ?2, ?3, ?4)",
                        params![acc_id_w, provider_id_w, next_uid, labels_json],
                    )
                    .map_err(|_| {
                        OpError::new("mail_db", "Failed to insert Gmail message labels cache.")
                    })?;
                } else {
                    tx.execute(
                        "INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES (?1, ?2, ?3)",
                        params![acc_id_w, provider_id_w, labels_json],
                    )
                    .map_err(|_| {
                        OpError::new("mail_db", "Failed to insert Gmail message labels cache.")
                    })?;
                }
            }
        }
        if spam_added {
            ensure_gmail_spam_folder(&tx, &acc_id_w)?;
        }
        let mut affected_folders: Vec<String> = vec![msg_w.folder_path.clone()];
        project_added_gmail_labels(
            &tx,
            &acc_id_w,
            &msg_w,
            &resolved_gid_w,
            &provider_id_w,
            &add_labels_w,
            &remove_labels_w,
            &result_w,
            &mut affected_folders,
        )?;
        if let Some(ref labels) = result_labels_w {
            let new_labels: HashSet<&str> = labels.iter().map(String::as_str).collect();
            let is_trashed_or_spam = new_labels.contains("TRASH") || new_labels.contains("SPAM");
            let requested_remove: HashSet<String> = remove_labels_w
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let folders = load_folders(&tx, &acc_id_w).unwrap_or_default();
            let mut by_path: HashMap<String, &FolderRow> = HashMap::new();
            for f in &folders {
                by_path.insert(f.path.clone(), f);
                let pid = f.provider_id.trim();
                if ((!pid.is_empty() && new_labels.contains(pid))
                    || requested_remove.contains(pid)
                    || requested_remove.contains(&f.path))
                    && !affected_folders.contains(&f.path)
                {
                    affected_folders.push(f.path.clone());
                }
            }
            let candidate_rows = load_gmail_sibling_message_rows(
                &tx,
                &acc_id_w,
                &msg_w.id,
                &resolved_gid_w,
                false,
            );
            for (row_id, row_fp) in candidate_rows {
                let folder_opt = by_path.get(&row_fp).copied();
                let should_remove = if let Some(f) = folder_opt {
                    let pid = f.provider_id.trim();
                    let is_all = f.well_known.eq_ignore_ascii_case("all") || pid == "__gmail_all__";
                    if is_all {
                        is_trashed_or_spam
                    } else if !pid.is_empty() {
                        if pid == "TRASH" || pid == "SPAM" {
                            !new_labels.contains(pid)
                        } else {
                            !new_labels.contains(pid) || is_trashed_or_spam
                        }
                    } else {
                        requested_remove.contains(&row_fp)
                    }
                } else {
                    requested_remove.contains(&row_fp)
                };
                if should_remove {
                    tx.execute("DELETE FROM messages WHERE id = ?1", [row_id])
                        .map_err(|_| {
                            OpError::new(
                                "mail_db",
                                "Failed to delete unlabelled sibling message row.",
                            )
                        })?;
                    if !affected_folders.contains(&row_fp) {
                        affected_folders.push(row_fp);
                    }
                }
            }
        }
        let count_refs: Vec<&str> = affected_folders.iter().map(String::as_str).collect();
        recompute_folder_counts(&tx, &acc_id_w, &count_refs);
        tx.commit()
            .map_err(|_| OpError::new("mail_db", "Gmail label update commit failed."))?;
        Ok(affected_folders)
    })?;
    emit(
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": msg.folder_path, "folderIds": affected_folders }),
    );
    Ok(result)
}

fn load_gmail_sibling_message_rows(
    conn: &Connection,
    account_id: &str,
    msg_id: &str,
    resolved_gid: &str,
    include_pending: bool,
) -> Vec<(String, String)> {
    let has_gmail_col = column_exists(conn, "messages", "gmail_id");
    let has_aliases = table_exists(conn, "gmail_aliases");
    let has_pending_col = column_exists(conn, "messages", "draft_pending");
    let not_pending = if !include_pending && has_pending_col {
        "COALESCE(draft_pending, 0) = 0"
    } else {
        "1 = 1"
    };
    let mut match_parts = vec!["id = ?2".to_string()];
    if !resolved_gid.is_empty() {
        if has_gmail_col {
            match_parts.push("gmail_id = ?3".to_string());
        }
        if has_aliases {
            match_parts.push(
                "EXISTS (SELECT 1 FROM gmail_aliases ga WHERE ga.account_id = messages.account_id AND ga.folder_path = messages.folder_path AND ga.uid = messages.uid AND ga.uid_validity = messages.uid_validity AND ga.provider_id = ?3)".to_string(),
            );
        }
    }
    let match_expr = match_parts.join(" OR ");
    let sql = format!(
        "SELECT id, folder_path FROM messages WHERE account_id = ?1 AND ({match_expr}) AND {not_pending}"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    if !resolved_gid.is_empty() && (has_gmail_col || has_aliases) {
        stmt.query_map(params![account_id, msg_id, resolved_gid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    } else {
        stmt.query_map(params![account_id, msg_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }
}

#[allow(clippy::too_many_arguments)]
fn project_added_gmail_labels(
    conn: &Connection,
    account_id: &str,
    msg: &MessageRow,
    resolved_gid: &str,
    provider_id: &str,
    add_labels: &Value,
    remove_labels: &Value,
    result: &Value,
    affected_paths: &mut Vec<String>,
) -> Result<(), OpError> {
    let add_set: HashSet<&str> = add_labels
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let rem_set: HashSet<&str> = remove_labels
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let result_set: Option<HashSet<&str>> = result
        .get("labelIds")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .map(|arr| arr.iter().filter_map(Value::as_str).collect());

    let effective_add: HashSet<&str> = match result_set {
        Some(ref rs) => add_set
            .iter()
            .copied()
            .filter(|id| rs.contains(id))
            .collect(),
        None => add_set.clone(),
    };

    let has_gmail_col = column_exists(conn, "messages", "gmail_id");
    let sibling_rows =
        load_gmail_sibling_message_rows(conn, account_id, &msg.id, resolved_gid, true);
    let update_sibling_flag = |col: &str, val: i64| -> Result<(), OpError> {
        let sql = format!("UPDATE messages SET {col} = ?1 WHERE account_id = ?2 AND id = ?3");
        for (sib_id, _) in &sibling_rows {
            conn.execute(&sql, params![val, account_id, sib_id])
                .map_err(|_| {
                    OpError::new("mail_db", "Failed to update sibling message flags.")
                })?;
        }
        Ok(())
    };

    if effective_add.contains("UNREAD") || rem_set.contains("UNREAD") {
        let val = if effective_add.contains("UNREAD") {
            1
        } else {
            0
        };
        update_sibling_flag("unread", val)?;
        for (_, sib_fp) in &sibling_rows {
            if !affected_paths.contains(sib_fp) {
                affected_paths.push(sib_fp.clone());
            }
        }
    }

    if effective_add.contains("STARRED") {
        update_sibling_flag("starred", 1)?;
    } else if rem_set.contains("STARRED") {
        update_sibling_flag("starred", 0)?;
    }

    if !effective_add.is_empty() || rem_set.contains("SPAM") || rem_set.contains("TRASH") {
        let folders = load_folders(conn, account_id).unwrap_or_default();
        let cols = table_column_names(conn, "messages");
        let restoring_from_trash_or_spam = (rem_set.contains("SPAM") || rem_set.contains("TRASH"))
            && !result_set
                .as_ref()
                .is_some_and(|rs| rs.contains("SPAM") || rs.contains("TRASH"));
        if !cols.is_empty() {
            for f in folders {
                let pid = f.provider_id.trim();
                let is_all = f.well_known.eq_ignore_ascii_case("all") || pid == "__gmail_all__";
                let restore_all = is_all && restoring_from_trash_or_spam;
                if pid == "__gmail_all__" && !restore_all {
                    continue;
                }
                let restore_label = restoring_from_trash_or_spam
                    && !is_all
                    && result_set.as_ref().is_some_and(|rs| {
                        (!pid.is_empty() && rs.contains(pid))
                            || (pid.is_empty() && rs.contains(f.path.as_str()))
                    });
                let matched = restore_all
                    || restore_label
                    || (!pid.is_empty() && effective_add.contains(pid))
                    || effective_add.contains(f.path.as_str());
                if !matched {
                    continue;
                }
                if !affected_paths.contains(&f.path) {
                    affected_paths.push(f.path.clone());
                }
                let already = sibling_rows.iter().any(|(_, fp)| fp == &f.path);
                if !already {
                    let projected_id = format!("{account_id}:{}:{provider_id}", f.path);
                    let col_list = cols.join(", ");
                    let write_resolved_gid = has_gmail_col && !resolved_gid.is_empty();
                    let select_list = cols
                        .iter()
                        .map(|c| match c.as_str() {
                            "id" => "?2".to_string(),
                            "folder_path" => "?3".to_string(),
                            "gmail_id" if write_resolved_gid => "?4".to_string(),
                            "unread" if effective_add.contains("UNREAD") => "1".to_string(),
                            "unread" if rem_set.contains("UNREAD") => "0".to_string(),
                            "starred" if effective_add.contains("STARRED") => "1".to_string(),
                            "starred" if rem_set.contains("STARRED") => "0".to_string(),
                            other => other.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let insert_sql = format!(
                        "INSERT OR IGNORE INTO messages ({col_list}) SELECT {select_list} FROM messages WHERE id = ?1"
                    );
                    if write_resolved_gid {
                        conn.execute(
                            &insert_sql,
                            params![msg.id, projected_id, f.path, resolved_gid],
                        )
                        .map_err(|_| {
                            OpError::new("mail_db", "Failed to project Gmail label message row.")
                        })?;
                    } else {
                        conn.execute(&insert_sql, params![msg.id, projected_id, f.path])
                            .map_err(|_| {
                                OpError::new(
                                    "mail_db",
                                    "Failed to project Gmail label message row.",
                                )
                            })?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn ensure_gmail_spam_folder(conn: &Connection, account_id: &str) -> Result<(), OpError> {
    if !table_exists(conn, "folders") {
        return Ok(());
    }
    let folders = load_folders(conn, account_id).unwrap_or_default();
    if let Some(existing) = folders.iter().find(|f| {
        f.provider_id.trim() == "SPAM"
            || f.path == "SPAM"
            || f.well_known.eq_ignore_ascii_case("junkemail")
            || f.well_known.eq_ignore_ascii_case("spam")
    }) {
        if existing.provider_id.trim().is_empty() || existing.well_known.trim().is_empty() {
            let fcols: HashSet<String> = table_column_names(conn, "folders").into_iter().collect();
            if fcols.contains("provider_id") && fcols.contains("well_known") {
                conn.execute(
                    "UPDATE folders
                     SET provider_id = CASE WHEN COALESCE(TRIM(provider_id), '') = '' THEN 'SPAM' ELSE provider_id END,
                         well_known = CASE WHEN COALESCE(TRIM(well_known), '') = '' THEN 'junkemail' ELSE well_known END
                     WHERE account_id = ?1 AND path = ?2",
                    params![account_id, existing.path],
                )
                .map_err(|_| OpError::new("mail_db", "Failed to update Gmail Spam folder metadata."))?;
            }
        }
        return Ok(());
    }
    let fcols: HashSet<String> = table_column_names(conn, "folders").into_iter().collect();
    if fcols.contains("provider_id") && fcols.contains("well_known") && fcols.contains("name") {
        conn.execute(
            "INSERT OR IGNORE INTO folders (account_id, path, name, well_known, provider_id)
             VALUES (?1, 'SPAM', 'Spam', 'junkemail', 'SPAM')",
            [account_id],
        )
        .map_err(|_| OpError::new("mail_db", "Failed to insert Gmail Spam folder."))?;
    } else if fcols.contains("well_known") && fcols.contains("name") {
        conn.execute(
            "INSERT OR IGNORE INTO folders (account_id, path, name, well_known)
             VALUES (?1, 'SPAM', 'Spam', 'junkemail')",
            [account_id],
        )
        .map_err(|_| OpError::new("mail_db", "Failed to insert Gmail Spam folder."))?;
    } else {
        conn.execute(
            "INSERT OR IGNORE INTO folders (account_id, path, well_known)
             VALUES (?1, 'SPAM', 'junkemail')",
            [account_id],
        )
        .map_err(|_| OpError::new("mail_db", "Failed to insert Gmail Spam folder."))?;
    }
    Ok(())
}

fn table_column_names(conn: &Connection, table: &str) -> Vec<String> {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn graph_well_known_matches(folder_wk: &str, dest_id: &str) -> bool {
    let wk = folder_wk.trim();
    let dest = dest_id.trim();
    if wk.is_empty() || dest.is_empty() {
        return false;
    }
    if wk.eq_ignore_ascii_case(dest) {
        return true;
    }
    let wk_lower = wk.to_ascii_lowercase();
    let dest_lower = dest.to_ascii_lowercase();
    matches!(
        (wk_lower.as_str(), dest_lower.as_str()),
        ("deleteditems", "trash")
            | ("trash", "deleteditems")
            | ("junkemail", "spam" | "junk")
            | ("spam" | "junk", "junkemail")
            | ("sentitems", "sent")
            | ("sent", "sentitems")
    )
}

pub fn handle_move_provider_message(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    let email_id = payload
        .get("emailId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::new("not-found", "That message is no longer in the mailbox."))?;
    let (msg, account) = with_mail_read(profile_dir, |conn| {
        let msg = load_message(conn, email_id)?.ok_or_else(|| {
            OpError::new("not-found", "That message is no longer in the mailbox.")
        })?;
        if let Some(hint_acc) = payload.get("accountId").and_then(Value::as_str) {
            if hint_acc != msg.account_id {
                return Err(OpError::new(
                    "not-found",
                    "That message is no longer in the mailbox.",
                ));
            }
        }
        let account = load_account(conn, &msg.account_id)?
            .ok_or_else(|| OpError::new("no_account", "Connect the mailbox first."))?;
        Ok((msg, account))
    })?;
    if provider_of(&account) != "microsoft" {
        return Err(OpError::new(
            "invalid",
            "Gmail changes labels instead of moving an Outlook folder.",
        ));
    }
    if msg.rfc_message_id.is_empty() || msg.rfc_message_id.contains(['\r', '\n', '\0']) {
        return Err(OpError::new(
            "invalid",
            "This message has no RFC Message-ID, so Outlook cannot move it.",
        ));
    }
    let destination_id = payload
        .get("destinationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OpError::new("invalid", "Choose a destination folder."))?;
    let secret = read_provider_secret(read_secret, &account.id, "microsoft")?;
    let base = resolve_provider_base("microsoft", &secret)?;
    let token = secret.access_token.as_deref().unwrap_or("");

    let odata_escaped_rfc_id = msg.rfc_message_id.replace('\'', "''");
    let filter_expr = format!("internetMessageId eq '{odata_escaped_rfc_id}'");
    let lookup_url = format!(
        "{base}/messages?$filter={}&$select=id,parentFolderId",
        percent_encode_segment(&filter_expr)
    );
    let lookup_res = http_json("GET", &lookup_url, token, None);
    if !lookup_res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Could not look up provider message.",
        ));
    }
    let matches = lookup_res
        .body
        .as_ref()
        .and_then(|b| b.get("value"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            OpError::new(
                "PROVIDER_ERROR",
                "Outlook returned an invalid lookup response.",
            )
        })?;
    if matches.is_empty() {
        return Err(OpError::new(
            "not-found",
            "That message was not found on Outlook.",
        ));
    }
    if matches.len() > 1 {
        return Err(OpError::new(
            "conflict",
            "Multiple Outlook messages match that Message-ID, so this move was not started.",
        ));
    }
    let graph_id = matches[0]
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            OpError::new(
                "PROVIDER_ERROR",
                "Outlook did not return a valid message ID.",
            )
        })?;

    let move_url = format!("{base}/messages/{}/move", percent_encode_segment(graph_id));
    let res = http_json(
        "POST",
        &move_url,
        token,
        Some(&json!({ "destinationId": destination_id })),
    );
    if !res.status.is_some_and(|s| (200..300).contains(&s)) {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Could not move provider message.",
        ));
    }

    let moved_parent_id = res
        .body
        .as_ref()
        .and_then(|b| b.get("parentFolderId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let acc_id = account.id.clone();
    let msg_id = msg.id.clone();
    let msg_folder_path = msg.folder_path.clone();
    let dest_id_w = destination_id.to_owned();
    let dest_folder_path = with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        let folders = load_folders(conn, &acc_id)?;
        let dest_folder_path = folders
            .iter()
            .find(|f| !f.provider_id.is_empty() && f.provider_id == dest_id_w)
            .or_else(|| folders.iter().find(|f| f.path == dest_id_w))
            .or_else(|| {
                folders.iter().find(|f| {
                    !f.well_known.is_empty() && graph_well_known_matches(&f.well_known, &dest_id_w)
                })
            })
            .or_else(|| {
                moved_parent_id.as_deref().and_then(|pid| {
                    folders
                        .iter()
                        .find(|f| !f.provider_id.is_empty() && f.provider_id == pid)
                })
            })
            .map(|f| f.path.clone())
            .unwrap_or_else(|| dest_id_w.clone());
        let _ = conn.execute(
            "UPDATE messages SET folder_path = ?1, uid = 0, uid_validity = 0 WHERE id = ?2 AND account_id = ?3",
            params![dest_folder_path, msg_id, acc_id],
        );
        recompute_folder_counts(conn, &acc_id, &[&msg_folder_path, &dest_folder_path]);
        Ok(dest_folder_path)
    })?;
    emit(
        "mail:emailsUpdated",
        json!({
            "accountId": account.id,
            "folderId": dest_folder_path,
            "folderIds": [msg.folder_path, dest_folder_path],
        }),
    );
    let mut out = res.body.unwrap_or_else(|| json!({ "id": msg.id }));
    if let Some(obj) = out.as_object_mut() {
        obj.entry("id").or_insert_with(|| json!(msg.id));
        obj.entry("destinationId")
            .or_insert_with(|| json!(destination_id));
        obj.insert("folderPath".to_string(), json!(dest_folder_path));
    }
    Ok(out)
}

fn open_folder_journal(file: &Path) -> Result<Connection, OpError> {
    assert_folder_journal_ok(file)?;
    let conn = open_rw_sqlite(file)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_operations (
            id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL,
            source_id TEXT NOT NULL,
            phase TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            body TEXT NOT NULL,
            sha TEXT NOT NULL
        );
        PRAGMA user_version = 1;",
    )
    .map_err(|_| OpError::new("folder_recovery", "Folder recovery storage could not be verified. No new folder write is allowed; keep its files for recovery."))?;
    Ok(conn)
}

fn assert_folder_journal_ok(file: &Path) -> Result<(), OpError> {
    if let Ok(meta) = fs::symlink_metadata(file) {
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            return Err(OpError::new(
                "folder_recovery",
                "Folder recovery storage could not be verified. No new folder write is allowed; keep its files for recovery.",
            ));
        }
    }
    Ok(())
}

fn folder_op_is_active(phase: &str) -> bool {
    matches!(
        phase,
        "pending" | "paused" | "running" | "recoverable" | "uncertain"
    )
}

fn decode_folder_op(body: &str, sha: &str) -> Result<Value, OpError> {
    if sha256_hex(body.as_bytes()) != sha {
        return Err(OpError::new(
            "folder_recovery",
            "Folder recovery storage could not be verified. No new folder write is allowed; keep its files for recovery.",
        ));
    }
    serde_json::from_str::<Value>(body).map_err(|_| {
        OpError::new(
            "folder_recovery",
            "Folder recovery storage could not be verified. No new folder write is allowed; keep its files for recovery.",
        )
    })
}

fn recover_folder_journal(conn: &Connection) -> Result<(), OpError> {
    let mut stmt = conn
        .prepare("SELECT id, phase, body, sha FROM folder_operations")
        .map_err(|_| OpError::new("folder_recovery", "Folder recovery read failed."))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| OpError::new("folder_recovery", "Folder recovery query failed."))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| OpError::new("folder_recovery", "Folder recovery query failed."))?;

    for (id, phase, body, sha) in rows {
        let mut val = decode_folder_op(&body, &sha)?;
        let cur = match phase.as_str() {
            "pending" => Some(FolderPhase::Pending),
            "running" => Some(FolderPhase::Running),
            _ => None,
        };
        if let Some((next_phase, reason)) = cur.and_then(|p| p.on_restart()) {
            let next_str = match next_phase {
                FolderPhase::Paused => "paused",
                FolderPhase::Uncertain => "uncertain",
                _ => "uncertain",
            };
            let ts = now_ms();
            val["phase"] = json!(next_str);
            val["reason"] = json!(reason);
            val["updatedAt"] = json!(ts);
            let encoded = val.to_string();
            let digest = sha256_hex(encoded.as_bytes());
            conn.execute(
                "UPDATE folder_operations SET phase = ?1, updated_at = ?2, body = ?3, sha = ?4 WHERE id = ?5",
                params![next_str, ts, encoded, digest, id],
            )
            .map_err(|_| OpError::new("folder_recovery", "Folder recovery update failed."))?;
        }
    }
    Ok(())
}

fn folder_row_is_user(row: &FolderRow) -> bool {
    row.well_known.is_empty() && !row.path.eq_ignore_ascii_case("INBOX")
}

fn folder_model_for_row(row: &FolderRow) -> Folder<'_> {
    let is_user = folder_row_is_user(row);
    Folder {
        id: &row.path,
        name: &row.name,
        kind: if is_user { "user" } else { "system" },
        well_known: &row.well_known,
        selectable: Some(true),
        read_only: false,
        editable: is_user,
    }
}

fn ui_folder_id(backend: Backend, row: &FolderRow) -> &str {
    if backend == Backend::Gmail && !row.provider_id.is_empty() {
        &row.provider_id
    } else {
        &row.path
    }
}

fn op_matches_folder(op: &Value, row: &FolderRow) -> bool {
    let sid = op.get("sourceId").and_then(Value::as_str).unwrap_or("");
    let fpath = op.get("folderPath").and_then(Value::as_str).unwrap_or("");
    let pid = op.get("providerId").and_then(Value::as_str).unwrap_or("");
    (!sid.is_empty()
        && (sid == row.path || (!row.provider_id.is_empty() && sid == row.provider_id)))
        || (!fpath.is_empty() && fpath == row.path)
        || (!pid.is_empty() && !row.provider_id.is_empty() && pid == row.provider_id)
}

fn refresh_op_for_client(mut op: Value, now: i64) -> Value {
    let phase = op.get("phase").and_then(Value::as_str).unwrap_or("");
    let remaining = if phase == "pending" {
        let deadline = op.get("deadlineMs").and_then(Value::as_i64).unwrap_or(0);
        (deadline - now).max(0)
    } else {
        0
    };
    if let Some(obj) = op.as_object_mut() {
        obj.insert("remainingMs".to_string(), json!(remaining));
        obj.remove("needsChangedEmit");
    }
    op
}

fn ensure_folder_journal_recovered(
    profile_dir: &Path,
    journal: &Connection,
) -> Result<(), OpError> {
    let key = fs::canonicalize(profile_dir).unwrap_or_else(|_| profile_dir.to_path_buf());
    let mut guard = recovered_folder_profiles().lock().unwrap();
    if !guard.contains(&key) {
        recover_folder_journal(journal)?;
        guard.insert(key);
    }
    Ok(())
}

fn list_folder_ops_raw(journal: &Connection, account_id: &str) -> Result<Vec<Value>, OpError> {
    let mut stmt = journal
        .prepare("SELECT body, sha FROM folder_operations WHERE account_id = ?1 ORDER BY updated_at DESC")
        .map_err(|_| OpError::new("folder_recovery", "Folder recovery read failed."))?;
    let rows = stmt
        .query_map([account_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|_| OpError::new("folder_recovery", "Folder recovery read failed."))?;
    let mut ops = Vec::new();
    for row in rows {
        let (body, sha) = row.map_err(|_| OpError::new("folder_recovery", "Corrupt row."))?;
        ops.push(decode_folder_op(&body, &sha)?);
    }
    Ok(ops)
}

const GMAIL_LABEL_CLEANUP_BATCH_SIZE: usize = 200;

fn cleanup_deleted_gmail_label_sqlite_batched(
    profile_dir: &Path,
    account_id: &str,
    folder_path: &str,
    provider_id: &str,
) -> (usize, usize) {
    // 1. Micro-tx: remove the deleted label folder metadata row.
    let acc_folder = account_id.to_owned();
    let path_folder = folder_path.to_owned();
    let pid_folder = provider_id.to_owned();
    let _ = with_mail_write(profile_dir, WritePriority::Background, move |mail_db| {
        if let Ok(tx) = mail_db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            if column_exists(&tx, "folders", "provider_id") && !pid_folder.is_empty() {
                let _ = tx.execute(
                    "DELETE FROM folders WHERE account_id = ?1 AND (path = ?2 OR provider_id = ?3)",
                    params![acc_folder, path_folder, pid_folder],
                );
            } else {
                let _ = tx.execute(
                    "DELETE FROM folders WHERE account_id = ?1 AND path = ?2",
                    params![acc_folder, path_folder],
                );
            }
            let _ = tx.commit();
        }
        Ok(())
    });

    // 2. Micro-tx loop: delete cached message projections for this label in bounded
    //    batches so foreground UI writes can interleave between commits.
    let mut deleted_messages_total = 0usize;
    if !folder_path.is_empty() {
        loop {
            let acc_msg = account_id.to_owned();
            let path_msg = folder_path.to_owned();
            let batch_deleted = with_mail_write(profile_dir, WritePriority::Background, move |mail_db| {
                if !table_exists(mail_db, "messages") {
                    return Ok(0usize);
                }
                let Ok(tx) = mail_db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
                    return Ok(0usize);
                };
                let deleted = tx
                    .execute(
                        "DELETE FROM messages
                         WHERE rowid IN (
                             SELECT rowid FROM messages
                             WHERE account_id = ?1 AND folder_path = ?2
                             LIMIT ?3
                         )",
                        params![acc_msg, path_msg, GMAIL_LABEL_CLEANUP_BATCH_SIZE as i64],
                    )
                    .unwrap_or(0);
                let _ = tx.commit();
                Ok(deleted)
            })
            .unwrap_or(0);
            deleted_messages_total = deleted_messages_total.saturating_add(batch_deleted);
            if batch_deleted < GMAIL_LABEL_CLEANUP_BATCH_SIZE {
                break;
            }
        }
    }

    // 3. Micro-tx loop: keyset-paginated strip of the deleted label from gmail_messages.labels_json.
    let mut updated_gmail_total = 0usize;
    let mut cursor_provider_id = String::new();
    loop {
        let acc_gm = account_id.to_owned();
        let path_gm = folder_path.to_owned();
        let pid_gm = provider_id.to_owned();
        let cursor_in = cursor_provider_id.clone();
        let step = with_mail_write(profile_dir, WritePriority::Background, move |mail_db| {
            if !table_exists(mail_db, "gmail_messages") {
                return Ok((0usize, 0usize, String::new()));
            }
            let rows: Vec<(String, String)> = mail_db
                .prepare(
                    "SELECT provider_id, COALESCE(labels_json, '')
                     FROM gmail_messages
                     WHERE account_id = ?1 AND provider_id > ?2
                     ORDER BY provider_id ASC
                     LIMIT ?3",
                )
                .ok()
                .and_then(|mut stmt| {
                    stmt.query_map(
                        params![acc_gm, cursor_in, GMAIL_LABEL_CLEANUP_BATCH_SIZE as i64],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .ok()
                    .map(|it| it.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            let fetched = rows.len();
            let next_cursor = rows
                .last()
                .map(|(pid, _)| pid.clone())
                .unwrap_or_default();
            let mut updates: Vec<(String, String)> = Vec::new();
            for (msg_pid, raw_json) in rows {
                if let Ok(mut arr) = serde_json::from_str::<Vec<String>>(&raw_json) {
                    let before = arr.len();
                    arr.retain(|lbl| lbl != &pid_gm && (path_gm.is_empty() || lbl != &path_gm));
                    if arr.len() != before {
                        if let Ok(next_json) = serde_json::to_string(&arr) {
                            updates.push((msg_pid, next_json));
                        }
                    }
                }
            }
            let mut updated = 0usize;
            if !updates.is_empty() {
                if let Ok(tx) = mail_db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
                    if let Ok(mut stmt) = tx.prepare_cached(
                        "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
                    ) {
                        for (msg_pid, next_json) in updates {
                            if stmt.execute(params![next_json, acc_gm, msg_pid]).is_ok() {
                                updated += 1;
                            }
                        }
                    }
                    let _ = tx.commit();
                }
            }
            Ok((fetched, updated, next_cursor))
        })
        .unwrap_or((0, 0, String::new()));
        let (fetched, updated, next_cursor) = step;
        updated_gmail_total = updated_gmail_total.saturating_add(updated);
        if fetched < GMAIL_LABEL_CLEANUP_BATCH_SIZE || next_cursor.is_empty() {
            break;
        }
        cursor_provider_id = next_cursor;
    }

    (deleted_messages_total, updated_gmail_total)
}

fn persist_failed_folder_delete(
    journal: &Connection,
    op_id: &str,
    op: &mut Value,
    from_background: bool,
    deletion_rejected: bool,
) -> OpError {
    let ts_done = now_ms();
    let (next_phase, reason) = FolderPhase::Running
        .on_failure(deletion_rejected)
        .unwrap_or((FolderPhase::Uncertain, "unconfirmed"));
    let (phase_str, can_undo, err_code, err_msg) = match next_phase {
        FolderPhase::Paused => (
            "paused",
            true,
            "provider_rejected",
            "Gmail rejected deleting that label. Cancel the pending deletion before trying again.",
        ),
        _ => (
            "uncertain",
            false,
            "folder_uncertain",
            "The provider deletion outcome could not be confirmed and will not replay automatically.",
        ),
    };
    op["phase"] = json!(phase_str);
    op["reason"] = json!(reason);
    op["updatedAt"] = json!(ts_done);
    op["remainingMs"] = json!(0);
    op["canUndo"] = json!(can_undo);
    if from_background {
        op["needsChangedEmit"] = json!(true);
    }
    let enc = op.to_string();
    let dig = sha256_hex(enc.as_bytes());
    let _ = journal.execute(
        "UPDATE folder_operations SET phase = ?1, updated_at = ?2, body = ?3, sha = ?4 WHERE id = ?5",
        params![phase_str, ts_done, enc, dig, op_id],
    );
    OpError::new(err_code, err_msg)
}

type SecretResolverFn<'a> = dyn Fn(bool, Option<&str>) -> Result<ProviderSecret, OpError> + 'a;

fn commit_pending_folder_delete_with(
    profile_dir: &Path,
    account_id: &str,
    expected_epoch: i64,
    op_id: &str,
    resolve_secret: &SecretResolverFn<'_>,
    from_background: bool,
) -> Result<Option<Value>, OpError> {
    let journal = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
    let row: Option<(String, String, String)> = journal
        .query_row(
            "SELECT phase, body, sha FROM folder_operations WHERE id = ?1 AND account_id = ?2",
            params![op_id, account_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|_| OpError::new("folder_recovery", "Folder recovery read failed."))?;
    let Some((phase, body, sha)) = row else {
        return Ok(None);
    };
    if phase != "pending" {
        return Ok(None);
    }
    let mut op = decode_folder_op(&body, &sha)?;

    let account_opt = with_mail_read(profile_dir, |mail_db| load_account(mail_db, account_id))?;
    let epoch_ok = account_opt
        .as_ref()
        .is_some_and(|acc| acc.gmail_generation == expected_epoch && provider_of(acc) == "google");
    if !epoch_ok {
        let ts_pause = now_ms();
        op["phase"] = json!("paused");
        op["reason"] = json!("connection_or_folder_changed");
        op["updatedAt"] = json!(ts_pause);
        op["remainingMs"] = json!(0);
        op["canUndo"] = json!(true);
        let enc_pause = op.to_string();
        let dig_pause = sha256_hex(enc_pause.as_bytes());
        let _ = journal.execute(
            "UPDATE folder_operations SET phase = 'paused', updated_at = ?1, body = ?2, sha = ?3 WHERE id = ?4 AND phase = 'pending'",
            params![ts_pause, enc_pause, dig_pause, op_id],
        );
        return Ok(None);
    }

    let ts_run = now_ms();
    op["phase"] = json!("running");
    op["updatedAt"] = json!(ts_run);
    op["remainingMs"] = json!(0);
    op["canUndo"] = json!(false);
    let enc_run = op.to_string();
    let dig_run = sha256_hex(enc_run.as_bytes());
    let claimed = journal
        .execute(
            "UPDATE folder_operations SET phase = 'running', updated_at = ?1, body = ?2, sha = ?3 WHERE id = ?4 AND phase = 'pending'",
            params![ts_run, enc_run, dig_run, op_id],
        )
        .map_err(|_| OpError::new("folder_recovery", "Could not lock folder operation."))?;
    if claimed != 1 {
        return Ok(None);
    }
    drop(journal);

    let target_provider_id = op
        .get("providerId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| op.get("sourceId").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let folder_path = op
        .get("folderPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target_provider_id)
        .to_string();

    let mut active_secret = match resolve_secret(false, None) {
        Ok(sec) => sec,
        Err(err) => {
            let journal = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
            let _ = persist_failed_folder_delete(&journal, op_id, &mut op, from_background, true);
            return Err(err);
        }
    };
    let mut base = match resolve_provider_base("google", &active_secret) {
        Ok(b) => b,
        Err(err) => {
            let journal = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
            let _ = persist_failed_folder_delete(&journal, op_id, &mut op, from_background, true);
            return Err(err);
        }
    };
    let mut token = active_secret.access_token.as_deref().unwrap_or("").to_owned();
    let enc_target_id = percent_encode_segment(&target_provider_id);
    let mut res = http_json(
        "DELETE",
        &format!("{base}/labels/{enc_target_id}"),
        &token,
        None,
    );
    if res.status == Some(401) {
        if let Ok(refreshed_secret) = resolve_secret(true, Some(&token)) {
            let refreshed_tok = refreshed_secret
                .access_token
                .as_deref()
                .unwrap_or("")
                .to_owned();
            if !refreshed_tok.is_empty() && refreshed_tok != token {
                if let Ok(next_base) = resolve_provider_base("google", &refreshed_secret) {
                    active_secret = refreshed_secret;
                    base = next_base;
                    token = refreshed_tok;
                    res = http_json(
                        "DELETE",
                        &format!("{base}/labels/{enc_target_id}"),
                        &token,
                        None,
                    );
                }
            }
        }
    }
    let _ = (&active_secret, &base);

    let journal = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
    let ts_done = now_ms();
    if res.status.is_some_and(|s| (200..300).contains(&s)) {
        op["phase"] = json!("deleted");
        op["updatedAt"] = json!(ts_done);
        op["remainingMs"] = json!(0);
        op["canUndo"] = json!(false);
        if from_background {
            op["needsChangedEmit"] = json!(true);
        }
        let enc_done = op.to_string();
        let dig_done = sha256_hex(enc_done.as_bytes());
        let _ = journal.execute(
            "UPDATE folder_operations SET phase = 'deleted', updated_at = ?1, body = ?2, sha = ?3 WHERE id = ?4",
            params![ts_done, enc_done, dig_done, op_id],
        );
        drop(journal);
        let _ = cleanup_deleted_gmail_label_sqlite_batched(
            profile_dir,
            account_id,
            &folder_path,
            &target_provider_id,
        );
        Ok(Some(op))
    } else {
        // Deterministic 4xx (excluding 408 timeout) confirms the label was not removed by an ambiguous write.
        let deletion_rejected =
            !res.issued || res.status.is_some_and(|s| (400..500).contains(&s) && s != 408);
        Err(persist_failed_folder_delete(
            &journal,
            op_id,
            &mut op,
            from_background,
            deletion_rejected,
        ))
    }
}

fn process_due_folder_deletions(
    profile_dir: &Path,
    account_id: &str,
    expected_epoch: i64,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    bg_provider: Option<&Arc<dyn FolderSecretProvider>>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<bool, OpError> {
    let journal = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
    let ops = list_folder_ops_raw(&journal, account_id)?;
    let now = now_ms();
    let mut changed = false;
    let mut deleted_any = false;
    let mut due_ids = Vec::new();
    for mut op in ops {
        let phase = op
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if phase == "pending" {
            let deadline = op
                .get("deadlineMs")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            if now >= deadline {
                if let Some(id) = op.get("id").and_then(Value::as_str) {
                    due_ids.push(id.to_string());
                }
            }
        } else if op.get("needsChangedEmit").and_then(Value::as_bool) == Some(true) {
            if let Some(id) = op.get("id").and_then(Value::as_str).map(str::to_string) {
                if let Some(obj) = op.as_object_mut() {
                    obj.remove("needsChangedEmit");
                }
                let encoded = op.to_string();
                let digest = sha256_hex(encoded.as_bytes());
                let _ = journal.execute(
                    "UPDATE folder_operations SET body = ?1, sha = ?2 WHERE id = ?3",
                    params![encoded, digest, id],
                );
                changed = true;
                if phase == "deleted" {
                    deleted_any = true;
                }
            }
        }
    }
    drop(journal);

    if !due_ids.is_empty() {
        let resolve_due = |force_refresh: bool, failed_tok: Option<&str>| -> Result<ProviderSecret, OpError> {
            if let Some(provider) = bg_provider {
                let raw = provider.resolve_google_secret_json(account_id, force_refresh, failed_tok)?;
                serde_json::from_str::<ProviderSecret>(&raw).map_err(|_| {
                    OpError::new(
                        "oauth_missing",
                        "Reconnect this account to authorize provider folder and label operations.",
                    )
                })
            } else {
                resolve_google_secret_standalone(
                    profile_dir,
                    read_secret,
                    account_id,
                    force_refresh,
                    failed_tok,
                )
            }
        };
        if find_google_secret_entry(read_secret, account_id, "google").is_some() || bg_provider.is_some() {
            for op_id in due_ids {
                match commit_pending_folder_delete_with(
                    profile_dir,
                    account_id,
                    expected_epoch,
                    &op_id,
                    &resolve_due,
                    false,
                ) {
                    Ok(Some(_)) => {
                        changed = true;
                        deleted_any = true;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        changed = true;
                    }
                }
            }
        }
    }

    if deleted_any {
        emit("mail:accountsUpdated", json!({ "source": "server" }));
    }
    if changed {
        emit(
            "mail:folderManagementChanged",
            json!({ "accountId": account_id }),
        );
    }
    Ok(deleted_any)
}

pub fn handle_folder_management(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    handle_folder_management_with_secret_provider(profile_dir, payload, read_secret, None, emit)
}

pub fn handle_folder_management_with_secret_provider(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    bg_provider: Option<Arc<dyn FolderSecretProvider>>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::new("account_removed", "That mailbox is no longer connected."))?;
    let account = with_mail_read(profile_dir, |mail_db| {
        load_account(mail_db, account_id)?
            .ok_or_else(|| OpError::new("account_removed", "That mailbox is no longer connected."))
    })?;
    let expected_epoch = payload
        .get("expectedEpoch")
        .and_then(Value::as_i64)
        .ok_or_else(|| OpError::new("account_removed", "That mailbox is no longer connected."))?;
    if expected_epoch != account.gmail_generation {
        return Err(OpError::new(
            "account_removed",
            "That mailbox connection changed. Refresh and review again.",
        ));
    }

    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let backend = if provider_of(&account) == "google" {
        Backend::Gmail
    } else {
        Backend::Imap
    };
    let backend_str = if backend == Backend::Gmail {
        "gmail"
    } else {
        "imap"
    };
    let owner_digest = sha256_hex(account.id.as_bytes());

    if action == "list" {
        let (mut folders, pending_writes) = with_mail_read(profile_dir, |mail_db| {
            let folders = load_folders(mail_db, &account.id)?;
            let pending_writes: i64 = if table_exists(mail_db, "mail_actions") {
                mail_db
                    .query_row(
                        "SELECT COUNT(*) FROM mail_actions WHERE account_id = ?1 AND phase IN ('accepted', 'publishing')",
                        [&account.id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0)
            } else {
                0
            };
            Ok((folders, pending_writes))
        })?;

        let journal_res = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))
            .and_then(|j| {
                ensure_folder_journal_recovered(profile_dir, &j)?;
                Ok(j)
            });
        let (recovery_available, recovery_error, ops) = match journal_res {
            Ok(j) => {
                drop(j);
                let deleted_any = process_due_folder_deletions(
                    profile_dir,
                    &account.id,
                    expected_epoch,
                    read_secret,
                    bg_provider.as_ref(),
                    emit,
                )
                .unwrap_or(false);
                if deleted_any {
                    if let Ok(reloaded) =
                        with_mail_read(profile_dir, |reloaded_db| load_folders(reloaded_db, &account.id))
                    {
                        folders = reloaded;
                    }
                }
                let j2 = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
                let list = list_folder_ops_raw(&j2, &account.id)?;
                (true, Value::Null, list)
            }
            Err(err) => (false, json!(err.message), Vec::new()),
        };

        let now = now_ms();
        let can_create_root =
            recovery_available && folder_creation_allowed(backend, &account.delimiter, None, false);
        let delimiter_val = if account.delimiter.is_empty() {
            Value::Null
        } else {
            json!(account.delimiter)
        };
        let folder_items: Vec<Value> = folders
            .iter()
            .map(|f| {
                let model = folder_model_for_row(f);
                let is_user = folder_row_is_user(f);
                let active_recovery = ops.iter().any(|o| {
                    op_matches_folder(o, f)
                        && o.get("phase")
                            .and_then(Value::as_str)
                            .is_some_and(folder_op_is_active)
                });
                let can_create = recovery_available
                    && folder_creation_allowed(backend, &account.delimiter, Some(&model), false);
                let deletion = if !recovery_available {
                    json!({ "enabled": false, "reason": recovery_error })
                } else if let Some(reason) = folder_delete_block(
                    &model,
                    backend,
                    account.profile == "gmail" && backend == Backend::Imap,
                    active_recovery,
                    pending_writes > 0,
                ) {
                    json!({ "enabled": false, "reason": reason })
                } else {
                    json!({
                        "enabled": true,
                        "mode": "label-grace",
                        "reason": "Only this label is removed. Messages and child labels stay. Undo cancels during the 30-second grace period before any write.",
                    })
                };
                json!({
                    "id": ui_folder_id(backend, f),
                    "name": if backend == Backend::Gmail { &f.path } else { &f.name },
                    "type": if is_user { "user" } else { "system" },
                    "wellKnown": f.well_known,
                    "providerId": f.provider_id,
                    "flags": [],
                    "selectable": true,
                    "readOnly": false,
                    "canCreate": can_create,
                    "protected": protected_folder(Some(&model)),
                    "deletion": deletion,
                })
            })
            .collect();
        let ops_out: Vec<Value> = ops
            .into_iter()
            .map(|op| refresh_op_for_client(op, now))
            .collect();
        return Ok(json!({
            "accountId": account.id,
            "backend": backend_str,
            "delimiter": delimiter_val,
            "recoveryAvailable": recovery_available,
            "recoveryError": recovery_error,
            "canCreate": can_create_root,
            "folders": folder_items,
            "operations": ops_out,
        }));
    }

    let journal = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
    ensure_folder_journal_recovered(profile_dir, &journal)?;

    match action {
        "operations" => {
            drop(journal);
            let _ = process_due_folder_deletions(
                profile_dir,
                &account.id,
                expected_epoch,
                read_secret,
                bg_provider.as_ref(),
                emit,
            )?;
            let journal = open_folder_journal(&profile_dir.join("folder-recovery.sqlite"))?;
            let now = now_ms();
            let ops_out: Vec<Value> = list_folder_ops_raw(&journal, &account.id)?
                .into_iter()
                .map(|op| refresh_op_for_client(op, now))
                .collect();
            Ok(json!({ "accountId": account.id, "operations": ops_out }))
        }
        "review" => {
            let intent = payload
                .get("intent")
                .and_then(Value::as_str)
                .unwrap_or("delete");
            if intent != "create" && intent != "delete" {
                return Err(OpError::new(
                    "unsupported",
                    "Unsupported folder review intent.",
                ));
            }
            let (folders, pending_writes) = with_mail_read(profile_dir, |mail_db| {
                let folders = load_folders(mail_db, &account.id)?;
                let pending_writes: i64 = if table_exists(mail_db, "mail_actions") {
                    mail_db
                        .query_row(
                            "SELECT COUNT(*) FROM mail_actions WHERE account_id = ?1 AND phase IN ('accepted', 'publishing')",
                            [&account.id],
                            |r| r.get(0),
                        )
                        .unwrap_or(0)
                } else {
                    0
                };
                Ok((folders, pending_writes))
            })?;
            if intent == "create" {
                let parent_id_opt = payload
                    .get("folderId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let (parent_path, parent_pid, parent_name) = if let Some(pid) = parent_id_opt {
                    let row = folders
                        .iter()
                        .find(|f| {
                            f.path == pid || (!f.provider_id.is_empty() && f.provider_id == pid)
                        })
                        .ok_or_else(|| {
                            OpError::new("conflict", "That folder is no longer in this mailbox.")
                        })?;
                    let model = folder_model_for_row(row);
                    if !folder_creation_allowed(backend, &account.delimiter, Some(&model), false) {
                        return Err(OpError::new(
                            "unsupported",
                            "This folder cannot accept subfolders.",
                        ));
                    }
                    let display = if backend == Backend::Gmail {
                        row.path.clone()
                    } else {
                        row.name.clone()
                    };
                    (row.path.clone(), row.provider_id.clone(), display)
                } else {
                    if !folder_creation_allowed(backend, &account.delimiter, None, false) {
                        return Err(OpError::new(
                            "unsupported",
                            "Top-level folder creation is not available for this mailbox.",
                        ));
                    }
                    (String::new(), String::new(), "Top level".to_string())
                };
                let review_id = next_id("frev");
                let ticket = FolderReviewTicket {
                    id: review_id.clone(),
                    account_id: account.id.clone(),
                    intent: "create".to_string(),
                    folder_id: parent_path.clone(),
                    provider_id: parent_pid,
                    folder_name: parent_name.clone(),
                    expected_epoch,
                    created_at_secs: now_secs(),
                };
                let mut store = review_store().lock().unwrap();
                let entry = store.entry(profile_dir.to_path_buf()).or_default();
                entry.folder_reviews.insert(review_id.clone(), ticket);
                return Ok(json!({
                    "reviewId": review_id,
                    "accountId": account.id,
                    "mailbox": account.email,
                    "intent": "create",
                    "folderId": if parent_path.is_empty() { Value::Null } else { json!(parent_path) },
                    "name": "",
                    "parentName": parent_name,
                    "disclosure": "",
                    "graceMs": 0,
                }));
            }

            let folder_id = payload
                .get("folderId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| OpError::new("unsupported", "Choose a folder."))?;
            let row = folders
                .iter()
                .find(|f| {
                    f.path == folder_id || (!f.provider_id.is_empty() && f.provider_id == folder_id)
                })
                .ok_or_else(|| {
                    OpError::new("conflict", "That folder is no longer in this mailbox.")
                })?;
            let model = folder_model_for_row(row);
            let ops = list_folder_ops_raw(&journal, &account.id)?;
            let active_recovery = ops.iter().any(|o| {
                op_matches_folder(o, row)
                    && o.get("phase")
                        .and_then(Value::as_str)
                        .is_some_and(folder_op_is_active)
            });
            let _ = &pending_writes;
            if let Some(reason) = folder_delete_block(
                &model,
                backend,
                account.profile == "gmail" && backend == Backend::Imap,
                active_recovery,
                pending_writes > 0,
            ) {
                return Err(OpError::new("unsupported", reason));
            }
            let grace_ms = effective_label_grace_ms();
            let review_id = next_id("frev");
            let ticket = FolderReviewTicket {
                id: review_id.clone(),
                account_id: account.id.clone(),
                intent: "delete".to_string(),
                folder_id: row.path.clone(),
                provider_id: row.provider_id.clone(),
                folder_name: if backend == Backend::Gmail {
                    row.path.clone()
                } else {
                    row.name.clone()
                },
                expected_epoch,
                created_at_secs: now_secs(),
            };
            let mut store = review_store().lock().unwrap();
            let entry = store.entry(profile_dir.to_path_buf()).or_default();
            entry.folder_reviews.insert(review_id.clone(), ticket);
            Ok(json!({
                "reviewId": review_id,
                "accountId": account.id,
                "mailbox": account.email,
                "intent": "delete",
                "folderId": ui_folder_id(backend, row),
                "name": if backend == Backend::Gmail { &row.path } else { &row.name },
                "parentName": "",
                "disclosure": "Only this label is removed. Messages and child labels stay. Undo cancels during the 30-second grace period before any write.",
                "mode": "label-grace",
                "graceMs": grace_ms,
            }))
        }
        "delete" => {
            if payload.get("confirmation").and_then(Value::as_str) != Some("confirm") {
                return Err(OpError::new(
                    "unsupported",
                    "Confirm folder deletion before continuing.",
                ));
            }
            let review_id = payload
                .get("reviewId")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("conflict", "Review folder deletion first."))?;
            let ticket = {
                let mut store = review_store().lock().unwrap();
                store
                    .entry(profile_dir.to_path_buf())
                    .or_default()
                    .folder_reviews
                    .remove(review_id)
                    .ok_or_else(|| {
                        OpError::new("conflict", "Folder review expired or already used.")
                    })?
            };
            if now_secs().saturating_sub(ticket.created_at_secs) > REVIEW_TTL_SECS
                || ticket.account_id != account.id
                || ticket.expected_epoch != expected_epoch
                || ticket.intent != "delete"
            {
                return Err(OpError::new(
                    "conflict",
                    "This mailbox or folder changed. Review the action again.",
                ));
            }
            if backend != Backend::Gmail {
                return Err(OpError::new(
                    "unsupported",
                    "Recoverable deletion is only supported for Gmail labels.",
                ));
            }
            let folders = with_mail_read(profile_dir, |mail_db| load_folders(mail_db, &account.id))?;
            let row_opt = folders.iter().find(|f| {
                f.path == ticket.folder_id
                    || (!ticket.provider_id.is_empty() && f.provider_id == ticket.provider_id)
            });
            let folder_path = row_opt
                .map(|r| r.path.clone())
                .unwrap_or_else(|| ticket.folder_id.clone());
            let target_provider_id = if !ticket.provider_id.is_empty() {
                ticket.provider_id.clone()
            } else if let Some(r) = row_opt.filter(|r| !r.provider_id.is_empty()) {
                r.provider_id.clone()
            } else {
                folder_path.clone()
            };
            let ui_source_id = if !target_provider_id.is_empty() {
                target_provider_id.clone()
            } else {
                folder_path.clone()
            };
            let folder_name = row_opt
                .map(|r| r.path.clone())
                .unwrap_or_else(|| ticket.folder_name.clone());

            let ops = list_folder_ops_raw(&journal, &account.id)?;
            if ops.iter().any(|o| {
                let sid = o.get("sourceId").and_then(Value::as_str).unwrap_or("");
                let fp = o.get("folderPath").and_then(Value::as_str).unwrap_or("");
                (sid == ui_source_id || sid == folder_path || fp == folder_path)
                    && o.get("phase")
                        .and_then(Value::as_str)
                        .is_some_and(folder_op_is_active)
            }) {
                return Err(OpError::new(
                    "conflict",
                    "This folder already has a pending or uncertain operation.",
                ));
            }

            let op_id = next_id("fop");
            let ts = now_ms();
            let grace_ms = effective_label_grace_ms();
            let op = json!({
                "id": op_id,
                "accountId": account.id,
                "owner": owner_digest,
                "intent": "delete",
                "mode": "label-grace",
                "sourceId": ui_source_id,
                "folderPath": folder_path,
                "providerId": target_provider_id,
                "name": folder_name,
                "phase": "pending",
                "updatedAt": ts,
                "deadlineMs": ts + grace_ms,
                "remainingMs": grace_ms,
                "reason": "",
                "canUndo": true,
                "canReview": false,
            });
            let commit_now = payload.get("commitNow").and_then(Value::as_bool) == Some(true);
            let encoded = op.to_string();
            let digest = sha256_hex(encoded.as_bytes());
            journal
                .execute(
                    "INSERT INTO folder_operations (id, account_id, source_id, phase, updated_at, body, sha) VALUES (?1, ?2, ?3, 'pending', ?4, ?5, ?6)",
                    params![op_id, account.id, ui_source_id, ts, encoded, digest],
                )
                .map_err(|_| OpError::new("folder_recovery", "Could not persist folder operation."))?;
            drop(journal);

            if commit_now {
                let acc_id = account.id.clone();
                let resolve_now = |force_refresh: bool, failed_tok: Option<&str>| -> Result<ProviderSecret, OpError> {
                    if let Some(ref provider) = bg_provider {
                        let raw = provider.resolve_google_secret_json(&acc_id, force_refresh, failed_tok)?;
                        serde_json::from_str::<ProviderSecret>(&raw).map_err(|_| {
                            OpError::new(
                                "oauth_missing",
                                "Reconnect this account to authorize provider folder and label operations.",
                            )
                        })
                    } else {
                        resolve_google_secret_standalone(
                            profile_dir,
                            read_secret,
                            &acc_id,
                            force_refresh,
                            failed_tok,
                        )
                    }
                };
                match commit_pending_folder_delete_with(
                    profile_dir,
                    &account.id,
                    expected_epoch,
                    &op_id,
                    &resolve_now,
                    false,
                ) {
                    Ok(Some(settled)) => {
                        emit("mail:accountsUpdated", json!({ "source": "server" }));
                        emit(
                            "mail:folderManagementChanged",
                            json!({ "accountId": account.id }),
                        );
                        return Ok(refresh_op_for_client(settled, now_ms()));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        emit(
                            "mail:folderManagementChanged",
                            json!({ "accountId": account.id }),
                        );
                        return Err(err);
                    }
                }
            } else if let Some(provider) = bg_provider.clone() {
                let bg_dir = profile_dir.to_path_buf();
                let bg_acc = account.id.clone();
                let bg_op = op_id.clone();
                let bg_ctx = current_host_context();
                std::thread::spawn(move || {
                    with_captured_host_context(bg_ctx, || {
                        std::thread::sleep(Duration::from_millis(grace_ms.max(0) as u64));
                        let resolve_bg = |force_refresh: bool, failed_tok: Option<&str>| -> Result<ProviderSecret, OpError> {
                            let raw = provider.resolve_google_secret_json(&bg_acc, force_refresh, failed_tok)?;
                            serde_json::from_str::<ProviderSecret>(&raw).map_err(|_| {
                                OpError::new(
                                    "oauth_missing",
                                    "Reconnect this account to authorize provider folder and label operations.",
                                )
                            })
                        };
                        let _ = commit_pending_folder_delete_with(
                            &bg_dir,
                            &bg_acc,
                            expected_epoch,
                            &bg_op,
                            &resolve_bg,
                            true,
                        );
                    });
                });
            } else if let Some((_k, captured_raw, captured_secret)) =
                find_google_secret_entry(read_secret, &account.id, "google")
            {
                let bg_dir = profile_dir.to_path_buf();
                let bg_acc = account.id.clone();
                let bg_op = op_id.clone();
                let bg_ctx = current_host_context();
                std::thread::spawn(move || {
                    with_captured_host_context(bg_ctx, || {
                        std::thread::sleep(Duration::from_millis(grace_ms.max(0) as u64));
                    let resolve_captured = |force_refresh: bool, failed_tok: Option<&str>| -> Result<ProviderSecret, OpError> {
                        let overrides = active_loopback_overrides();
                        let now = effective_now_ms(&overrides);
                        let current_tok = captured_secret.access_token.as_deref().unwrap_or("");
                        let changed_since_fail = failed_tok
                            .is_some_and(|ft| !current_tok.is_empty() && current_tok != ft);
                        if !changed_since_fail
                            && (current_tok.is_empty()
                                || force_refresh
                                || captured_secret.needs_refresh(now))
                            && captured_secret
                                .refresh_token
                                .as_deref()
                                .is_some_and(|rt| !rt.trim().is_empty())
                        {
                            let (_next_raw, next_parsed) = refresh_google_secret_raw(
                                &bg_dir,
                                &captured_raw,
                                &captured_secret,
                            )?;
                            return Ok(next_parsed);
                        }
                        if current_tok.is_empty() {
                            return Err(OpError::new(
                                "oauth_missing",
                                "Reconnect this account to authorize provider folder and label operations.",
                            ));
                        }
                        Ok(captured_secret.clone())
                    };
                    let _ = commit_pending_folder_delete_with(
                        &bg_dir,
                        &bg_acc,
                        expected_epoch,
                        &bg_op,
                        &resolve_captured,
                        true,
                    );
                    });
                });
            }

            emit(
                "mail:folderManagementChanged",
                json!({ "accountId": account.id }),
            );
            Ok(op)
        }
        "undo" => {
            let op_id = payload
                .get("operationId")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("conflict", "Choose a folder operation to cancel."))?;
            let row: Option<(String, String, String, String)> = journal
                .query_row(
                    "SELECT account_id, phase, body, sha FROM folder_operations WHERE id = ?1",
                    [op_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(|_| OpError::new("folder_recovery", "Folder recovery read failed."))?;
            let (op_account, phase, body, sha) = row.ok_or_else(|| {
                OpError::new("conflict", "That folder action could not be found.")
            })?;
            check_folder_receipt_owner(Some(&op_account), &account.id).map_err(|code| {
                OpError::new(code, "This recovery action belongs to a different mailbox.")
            })?;
            let mut val = decode_folder_op(&body, &sha)?;
            let phase_enum = match phase.as_str() {
                "pending" => FolderPhase::Pending,
                "paused" => FolderPhase::Paused,
                "running" => FolderPhase::Running,
                "uncertain" => FolderPhase::Uncertain,
                "deleted" => FolderPhase::Deleted,
                _ => FolderPhase::Cancelled,
            };
            let is_grace = val.get("mode").and_then(Value::as_str) == Some("label-grace");
            if !phase_enum.allows_cancel(is_grace) {
                return Err(OpError::new(
                    "conflict",
                    "This folder deletion already started or settled and cannot be undone.",
                ));
            }
            let ts = now_ms();
            val["phase"] = json!("cancelled");
            val["canUndo"] = json!(false);
            val["remainingMs"] = json!(0);
            val["updatedAt"] = json!(ts);
            let encoded = val.to_string();
            let digest = sha256_hex(encoded.as_bytes());
            let updated = journal
                .execute(
                    "UPDATE folder_operations SET phase = 'cancelled', updated_at = ?1, body = ?2, sha = ?3 WHERE id = ?4 AND phase IN ('pending', 'paused')",
                    params![ts, encoded, digest, op_id],
                )
                .map_err(|_| OpError::new("folder_recovery", "Could not update folder operation."))?;
            if updated != 1 {
                return Err(OpError::new(
                    "conflict",
                    "This folder deletion changed concurrently.",
                ));
            }
            emit(
                "mail:folderManagementChanged",
                json!({ "accountId": account.id }),
            );
            Ok(json!({ "cancelled": true, "operation": val }))
        }
        "create" => {
            let reviewed_parent =
                if let Some(review_id) = payload.get("reviewId").and_then(Value::as_str) {
                    let ticket = {
                        let mut store = review_store().lock().unwrap();
                        store
                            .entry(profile_dir.to_path_buf())
                            .or_default()
                            .folder_reviews
                            .remove(review_id)
                            .ok_or_else(|| {
                                OpError::new("conflict", "Folder review expired or already used.")
                            })?
                    };
                    if now_secs().saturating_sub(ticket.created_at_secs) > REVIEW_TTL_SECS
                        || ticket.account_id != account.id
                        || ticket.expected_epoch != expected_epoch
                        || ticket.intent != "create"
                    {
                        return Err(OpError::new(
                            "conflict",
                            "This mailbox or folder changed. Review the action again.",
                        ));
                    }
                    if ticket.folder_id.is_empty() {
                        None
                    } else {
                        Some(ticket.folder_id)
                    }
                } else {
                    payload
                        .get("parentId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };

            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("unsupported", "Enter a folder name."))?;
            let existing = with_mail_read(profile_dir, |mail_db| load_folders(mail_db, &account.id))?;
            let folder_models: Vec<Folder<'_>> =
                existing.iter().map(folder_model_for_row).collect();
            let parent_ref = reviewed_parent.as_deref().and_then(|p| {
                existing
                    .iter()
                    .position(|f| f.path == p || (!f.provider_id.is_empty() && f.provider_id == p))
                    .map(|idx| &folder_models[idx])
            });
            if reviewed_parent.is_some() && parent_ref.is_none() {
                return Err(OpError::new(
                    "conflict",
                    "Parent folder is no longer in this mailbox.",
                ));
            }
            if !folder_creation_allowed(backend, &account.delimiter, parent_ref, false) {
                return Err(OpError::new(
                    "unsupported",
                    "Folder creation is not permitted under this parent.",
                ));
            }
            let target = folder_target(
                name,
                &account.delimiter,
                backend,
                parent_ref,
                folder_models.iter(),
            )
            .map_err(|code| OpError::new(code, "That folder name conflicts or is unsupported."))?;

            drop(journal);

            if backend == Backend::Gmail {
                let resolve_label_secret = |force_refresh: bool, failed_tok: Option<&str>| -> Result<ProviderSecret, OpError> {
                    if let Some(ref provider) = bg_provider {
                        let raw = provider.resolve_google_secret_json(
                            &account.id,
                            force_refresh,
                            failed_tok,
                        )?;
                        serde_json::from_str::<ProviderSecret>(&raw).map_err(|_| {
                            OpError::new(
                                "oauth_missing",
                                "Reconnect this account to authorize provider folder and label operations.",
                            )
                        })
                    } else {
                        resolve_google_secret_standalone(
                            profile_dir,
                            read_secret,
                            &account.id,
                            force_refresh,
                            failed_tok,
                        )
                    }
                };
                let secret = resolve_label_secret(false, None)?;
                let mut base = resolve_provider_base("google", &secret)?;
                let mut token = secret.access_token.as_deref().unwrap_or("").to_owned();
                let label_body = json!({ "name": target });
                let mut res = http_json("POST", &format!("{base}/labels"), &token, Some(&label_body));
                if res.status == Some(401) {
                    if let Ok(refreshed_secret) = resolve_label_secret(true, Some(&token)) {
                        let refreshed_tok = refreshed_secret
                            .access_token
                            .as_deref()
                            .unwrap_or("")
                            .to_owned();
                        if !refreshed_tok.is_empty() && refreshed_tok != token {
                            if let Ok(next_base) =
                                resolve_provider_base("google", &refreshed_secret)
                            {
                                base = next_base;
                                token = refreshed_tok;
                                res = http_json(
                                    "POST",
                                    &format!("{base}/labels"),
                                    &token,
                                    Some(&label_body),
                                );
                            }
                        }
                    }
                }
                if !res.status.is_some_and(|s| (200..300).contains(&s)) {
                    return Err(OpError::new(
                        "PROVIDER_ERROR",
                        "Could not create Gmail label.",
                    ));
                }
                let created_pid = res
                    .body
                    .as_ref()
                    .and_then(|b| b.get("id").and_then(Value::as_str))
                    .unwrap_or("");
                let created_path = res
                    .body
                    .as_ref()
                    .and_then(|b| b.get("name").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&target);
                let acc_id_w = account.id.clone();
                let created_path_w = created_path.to_owned();
                let created_pid_w = created_pid.to_owned();
                with_mail_write(profile_dir, WritePriority::Foreground, move |mail_db| {
                    upsert_folder_row(
                        mail_db,
                        &acc_id_w,
                        &created_path_w,
                        &created_path_w,
                        "",
                        &created_pid_w,
                    )
                })?;
                emit("mail:accountsUpdated", json!({ "source": "server" }));
                emit(
                    "mail:folderManagementChanged",
                    json!({ "accountId": account.id }),
                );
                return Ok(json!({
                    "created": true,
                    "id": created_pid,
                    "path": created_path,
                    "name": created_path,
                }));
            }

            Err(OpError::new(
                "unsupported",
                "IMAP folder creation requires mail-engine IMAP transport.",
            ))
        }
        "cancelReview" => {
            if let Some(review_id) = payload.get("reviewId").and_then(Value::as_str) {
                let mut store = review_store().lock().unwrap();
                if let Some(entry) = store.get_mut(profile_dir) {
                    entry.folder_reviews.remove(review_id);
                }
            }
            Ok(Value::Bool(true))
        }
        _ => Err(OpError::new(
            "unsupported",
            "That folder-management action is not available.",
        )),
    }
}

fn open_copy_journal(file: &Path) -> Result<Connection, OpError> {
    if let Ok(meta) = fs::symlink_metadata(file) {
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            return Err(OpError::new(
                "copy_recovery",
                "Copy recovery storage could not be verified. No new upload is allowed; retain its files for recovery.",
            ));
        }
    }
    let conn = open_rw_sqlite(file)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mailbox_copies (
            id TEXT PRIMARY KEY,
            copy_key TEXT NOT NULL UNIQUE,
            source_key TEXT NOT NULL,
            destination_key TEXT NOT NULL,
            phase TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            body TEXT NOT NULL,
            sha TEXT NOT NULL
        );
        PRAGMA user_version = 1;",
    )
    .map_err(|_| OpError::new("copy_recovery", "Copy recovery storage failed."))?;
    Ok(conn)
}

fn open_move_journal(file: &Path) -> Result<Connection, OpError> {
    if let Ok(meta) = fs::symlink_metadata(file) {
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            return Err(OpError::new(
                "move_recovery",
                "Move recovery storage could not be verified. Source removal is blocked; keep the copies and recovery files.",
            ));
        }
    }
    let conn = open_rw_sqlite(file)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mailbox_moves (
            id TEXT PRIMARY KEY,
            source_key TEXT NOT NULL UNIQUE,
            phase TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            body TEXT NOT NULL,
            sha TEXT NOT NULL
        );
        PRAGMA user_version = 1;",
    )
    .map_err(|_| OpError::new("move_recovery", "Move recovery storage failed."))?;
    Ok(conn)
}

fn copy_phase_from_str(s: &str) -> Option<CopyPhase> {
    match s {
        "prepared" => Some(CopyPhase::Prepared),
        "unknown" => Some(CopyPhase::Unknown),
        "unverified" => Some(CopyPhase::Unverified),
        "verified" => Some(CopyPhase::Verified),
        "not_uploaded" => Some(CopyPhase::NotUploaded),
        _ => None,
    }
}

fn copy_phase_to_str(p: CopyPhase) -> &'static str {
    match p {
        CopyPhase::Prepared => "prepared",
        CopyPhase::Unknown => "unknown",
        CopyPhase::Unverified => "unverified",
        CopyPhase::Verified => "verified",
        CopyPhase::NotUploaded => "not_uploaded",
    }
}

fn move_phase_from_str(s: &str) -> Option<MovePhase> {
    match s {
        "prepared" => Some(MovePhase::Prepared),
        "source_unknown" => Some(MovePhase::SourceUnknown),
        "source_trashed" => Some(MovePhase::SourceTrashed),
        "not_trashed" => Some(MovePhase::NotTrashed),
        _ => None,
    }
}

fn move_phase_to_str(p: MovePhase) -> &'static str {
    match p {
        MovePhase::Prepared => "prepared",
        MovePhase::SourceUnknown => "source_unknown",
        MovePhase::SourceTrashed => "source_trashed",
        MovePhase::NotTrashed => "not_trashed",
    }
}

fn decode_move_receipt_row(
    id: &str,
    source_key: &str,
    phase_col: &str,
    body: &str,
    sha: &str,
) -> Result<(MovePhase, u32, Value), OpError> {
    if id.trim().is_empty() || source_key.trim().is_empty() || sha256_hex(body.as_bytes()) != sha {
        return Err(OpError::new(
            "move_recovery",
            "Move receipt integrity check failed.",
        ));
    }
    let phase = move_phase_from_str(phase_col)
        .ok_or_else(|| OpError::new("move_recovery", "Move receipt phase is invalid."))?;
    let v: Value = serde_json::from_str(body)
        .map_err(|_| OpError::new("move_recovery", "Move receipt JSON is invalid."))?;
    if !v.is_object() {
        return Err(OpError::new(
            "move_recovery",
            "Move receipt JSON is invalid.",
        ));
    }
    if v.get("phase").and_then(Value::as_str) != Some(phase_col) {
        return Err(OpError::new(
            "move_recovery",
            "Move receipt phase mismatch.",
        ));
    }
    if let Some(body_id) = v.get("id") {
        if body_id.as_str() != Some(id) {
            return Err(OpError::new(
                "move_recovery",
                "Move receipt identity mismatch.",
            ));
        }
    }
    if let Some(body_source_key) = v.get("sourceKey") {
        if body_source_key.as_str() != Some(source_key) {
            return Err(OpError::new(
                "move_recovery",
                "Move receipt sourceKey mismatch.",
            ));
        }
    }
    let attempt = v
        .get("attempt")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| crate::recovery::valid_move_attempt(n))
        .ok_or_else(|| OpError::new("move_recovery", "Move receipt attempt counter is invalid."))?;
    Ok((phase, attempt, v))
}

fn ensure_copy_journal_recovered(
    copy_db_path: &Path,
    copy_conn: &Connection,
) -> Result<(), OpError> {
    let key = fs::canonicalize(copy_db_path).unwrap_or_else(|_| copy_db_path.to_path_buf());
    let mut guard = recovered_copy_journals().lock().unwrap();
    if !guard.contains(&key) {
        recover_interrupted_transfers(copy_conn, None)?;
        guard.insert(key);
    }
    Ok(())
}

fn validate_move_journal_integrity(move_conn: &Connection) -> Result<(), OpError> {
    let mut stmt = move_conn
        .prepare("SELECT id, source_key, phase, body, sha FROM mailbox_moves")
        .map_err(|_| OpError::new("move_recovery", "Move recovery scan failed."))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|_| OpError::new("move_recovery", "Move recovery scan failed."))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| OpError::new("move_recovery", "Move recovery scan failed."))?;
    for (id, source_key, phase, body, sha) in rows {
        let _ = decode_move_receipt_row(&id, &source_key, &phase, &body, &sha)?;
    }
    Ok(())
}

fn ensure_move_journal_recovered(
    move_db_path: &Path,
    move_conn: &Connection,
) -> Result<(), OpError> {
    let key = fs::canonicalize(move_db_path).unwrap_or_else(|_| move_db_path.to_path_buf());
    let mut guard = recovered_move_journals().lock().unwrap();
    if !guard.contains(&key) {
        recover_interrupted_moves(move_conn)?;
        guard.insert(key);
    } else {
        validate_move_journal_integrity(move_conn)?;
    }
    Ok(())
}

fn recover_interrupted_moves(move_conn: &Connection) -> Result<(), OpError> {
    let ts = now_ms();
    let mut stmt = move_conn
        .prepare("SELECT id, source_key, phase, body, sha FROM mailbox_moves")
        .map_err(|_| OpError::new("move_recovery", "Move recovery scan failed."))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|_| OpError::new("move_recovery", "Move recovery scan failed."))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| OpError::new("move_recovery", "Move recovery scan failed."))?;
    for (id, source_key, phase, body, sha) in rows {
        let (cur_phase, _attempt, mut v) =
            decode_move_receipt_row(&id, &source_key, &phase, &body, &sha)?;
        let next = cur_phase.on_restart();
        if next != cur_phase {
            let next_str = move_phase_to_str(next);
            v["phase"] = json!(next_str);
            v["updatedAt"] = json!(ts);
            let enc = v.to_string();
            let dig = sha256_hex(enc.as_bytes());
            move_conn
                .execute(
                    "UPDATE mailbox_moves SET phase = ?1, updated_at = ?2, body = ?3, sha = ?4 WHERE id = ?5",
                    params![next_str, ts, enc, dig, id],
                )
                .map_err(|_| OpError::new("move_recovery", "Move recovery update failed."))?;
        }
    }
    Ok(())
}

/// Recover interrupted in-flight transfers before allowing new Copy/Move actions.
/// Prepared or unverified intents escalate cleanly to `unknown` / `source_unknown` so they NEVER auto-replay.
fn recover_interrupted_transfers(
    copy_conn: &Connection,
    move_conn: Option<&Connection>,
) -> Result<(), OpError> {
    let ts = now_ms();
    {
        let mut stmt = copy_conn
            .prepare("SELECT id, phase, body, sha FROM mailbox_copies WHERE phase IN ('prepared', 'unverified')")
            .map_err(|_| OpError::new("copy_recovery", "Copy recovery scan failed."))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|_| OpError::new("copy_recovery", "Copy recovery scan failed."))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| OpError::new("copy_recovery", "Copy recovery scan failed."))?;
        for (id, phase, body, sha) in rows {
            if sha256_hex(body.as_bytes()) != sha {
                return Err(OpError::new("copy_recovery", "Corrupt copy receipt."));
            }
            let Some(next) = copy_phase_from_str(&phase).map(|p| p.on_restart()) else {
                continue;
            };
            let next_str = copy_phase_to_str(next);
            let mut v: Value = serde_json::from_str(&body)
                .map_err(|_| OpError::new("copy_recovery", "Corrupt copy receipt JSON."))?;
            v["phase"] = json!(next_str);
            v["updatedAt"] = json!(ts);
            let enc = v.to_string();
            let dig = sha256_hex(enc.as_bytes());
            copy_conn
                .execute(
                    "UPDATE mailbox_copies SET phase = ?1, updated_at = ?2, body = ?3, sha = ?4 WHERE id = ?5",
                    params![next_str, ts, enc, dig, id],
                )
                .map_err(|_| OpError::new("copy_recovery", "Copy recovery update failed."))?;
        }
    }
    if let Some(mconn) = move_conn {
        recover_interrupted_moves(mconn)?;
    }
    Ok(())
}

fn base64_encode_table(bytes: &[u8], table: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
        out.push(table[((n >> 18) & 63) as usize] as char);
        out.push(table[((n >> 12) & 63) as usize] as char);
        out.push(table[((n >> 6) & 63) as usize] as char);
        out.push(table[(n & 63) as usize] as char);
        i += 3;
    }
    match bytes.len() - i {
        1 => {
            let n = (bytes[i] as u32) << 16;
            out.push(table[((n >> 18) & 63) as usize] as char);
            out.push(table[((n >> 12) & 63) as usize] as char);
            if pad {
                out.push('=');
                out.push('=');
            }
        }
        2 => {
            let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
            out.push(table[((n >> 18) & 63) as usize] as char);
            out.push(table[((n >> 12) & 63) as usize] as char);
            out.push(table[((n >> 6) & 63) as usize] as char);
            if pad {
                out.push('=');
            }
        }
        _ => {}
    }
    out
}

fn base64_encode_std(bytes: &[u8]) -> String {
    base64_encode_table(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
        true,
    )
}

fn base64_url_encode(bytes: &[u8]) -> String {
    base64_encode_table(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
        false,
    )
}

fn base64_url_decode(encoded: &str) -> Result<Vec<u8>, OpError> {
    let mut vals = Vec::with_capacity(encoded.len());
    for b in encoded.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => {
                return Err(OpError::new(
                    "PROVIDER_ERROR",
                    "Gmail returned invalid base64url raw message data.",
                ))
            }
        };
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Gmail returned truncated base64url raw message data.",
        ));
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6)
            | (vals[i + 3] as u32);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        i += 4;
    }
    match vals.len() - i {
        2 => {
            let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
            out.push(((n >> 16) & 0xff) as u8);
        }
        3 => {
            let n = ((vals[i] as u32) << 18)
                | ((vals[i + 1] as u32) << 12)
                | ((vals[i + 2] as u32) << 6);
            out.push(((n >> 16) & 0xff) as u8);
            out.push(((n >> 8) & 0xff) as u8);
        }
        _ => {}
    }
    if out.is_empty() {
        return Err(OpError::new(
            "PROVIDER_ERROR",
            "Gmail returned an empty raw message.",
        ));
    }
    Ok(out)
}

fn percent_encode_segment(seg: &str) -> String {
    if seg == "." {
        return "%2E".to_owned();
    }
    if seg == ".." {
        return "%2E%2E".to_owned();
    }
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn is_gmail_non_removable_folder(folder_path: &str, well_known: &str, provider_id: &str) -> bool {
    let wk = well_known.trim().to_ascii_lowercase();
    if matches!(
        wk.as_str(),
        "all" | "deleteditems" | "trash" | "junkemail" | "spam" | "sentitems" | "sent" | "drafts"
    ) {
        return true;
    }
    if matches!(
        provider_id.trim(),
        "__gmail_all__" | "TRASH" | "SPAM" | "SENT" | "DRAFT"
    ) {
        return true;
    }
    let lower = folder_path.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "[gmail]/all mail"
            | "[google mail]/all mail"
            | "[gmail]/trash"
            | "[google mail]/trash"
            | "[gmail]/bin"
            | "[google mail]/bin"
            | "[gmail]/spam"
            | "[google mail]/spam"
            | "[gmail]/sent mail"
            | "[google mail]/sent mail"
            | "[gmail]/drafts"
            | "[google mail]/drafts"
            | "sent"
            | "draft"
            | "drafts"
    )
}

fn resolve_gmail_id(mail_db: &Connection, msg: &MessageRow) -> String {
    let direct = msg.gmail_id.trim();
    if !direct.is_empty() {
        return direct.to_owned();
    }
    if table_exists(mail_db, "gmail_aliases") {
        if let Ok(Some(pid)) = mail_db
            .query_row(
                "SELECT provider_id FROM gmail_aliases
                 WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4
                 LIMIT 1",
                params![msg.account_id, msg.folder_path, msg.uid, msg.uid_validity],
                |r| r.get::<_, String>(0),
            )
            .optional()
        {
            if !pid.trim().is_empty() {
                return pid;
            }
        }
    }
    String::new()
}

fn load_local_message(profile_dir: &Path, message_id: &str) -> Result<Option<MessageRow>, OpError> {
    let local_path = profile_dir.join("local-folders.sqlite");
    let Some(conn) = open_ro_sqlite(&local_path)? else {
        return Ok(None);
    };
    if !table_exists(&conn, "messages") {
        return Ok(None);
    }
    let row = conn
        .query_row(
            "SELECT id, folder_id, info, raw, unread, starred FROM messages WHERE id = ?1",
            [message_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                    r.get::<_, i64>(4)? != 0,
                    r.get::<_, i64>(5)? != 0,
                ))
            },
        )
        .optional()
        .map_err(|_| OpError::new("mail_db", "Local message query failed."))?;
    Ok(row.map(|(id, folder_id, info_json, raw, unread, starred)| {
        let info: Value = serde_json::from_str(&info_json).unwrap_or(Value::Null);
        let date_iso = info
            .get("date")
            .and_then(Value::as_str)
            .unwrap_or("2026-01-01T00:00:00.000Z")
            .to_string();
        let rfc_message_id = info
            .get("messageId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        MessageRow {
            id,
            account_id: LOCAL_ACCOUNT_ID.to_string(),
            folder_path: folder_id,
            uid: 0,
            uid_validity: 0,
            rfc_message_id,
            gmail_id: String::new(),
            unread,
            starred,
            is_draft: false,
            draft_pending: false,
            date_iso,
            raw_bytes: Some(raw),
        }
    }))
}

fn load_any_source_message(
    profile_dir: &Path,
    mail_db: &Connection,
    email_id: &str,
    account_hint: Option<&str>,
) -> Result<(MessageRow, bool), OpError> {
    let looks_local =
        account_hint == Some(LOCAL_ACCOUNT_ID) || email_id.starts_with("local-message:");
    if looks_local {
        if let Some(local_msg) = load_local_message(profile_dir, email_id)? {
            return Ok((local_msg, true));
        }
    }
    let msg = load_message(mail_db, email_id)?
        .ok_or_else(|| OpError::new("copy_review", "Source message not found."))?;
    if let Some(hint) = account_hint.filter(|s| !s.is_empty()) {
        if hint != msg.account_id {
            return Err(OpError::new(
                "copy_conflict",
                "Source message ownership changed. Review these messages again.",
            ));
        }
    }
    Ok((msg, false))
}

fn validate_context_owners(
    payload: &Value,
    msg: &MessageRow,
    is_local: bool,
) -> Result<(), OpError> {
    if is_local {
        return Ok(());
    }
    let Some(owners) = payload.get("contextOwners").and_then(Value::as_array) else {
        return Ok(());
    };
    if owners.is_empty() {
        return Ok(());
    }
    let Some(owner) = owners
        .iter()
        .find(|o| o.get("emailId").and_then(Value::as_str) == Some(msg.id.as_str()))
    else {
        return Err(OpError::new(
            "copy_conflict",
            "Source ownership changed before transfer review.",
        ));
    };
    let owner_acc = owner.get("accountId").and_then(Value::as_str).unwrap_or("");
    let owner_folder = owner.get("folderId").and_then(Value::as_str).unwrap_or("");
    if (!owner_acc.is_empty() && owner_acc != msg.account_id)
        || (!owner_folder.is_empty() && owner_folder != msg.folder_path)
    {
        return Err(OpError::new(
            "copy_conflict",
            "Source message or folder changed. Review these messages again.",
        ));
    }
    Ok(())
}

fn read_configured_google_client_id(profile_dir: &Path) -> Option<String> {
    let canon_dir = ensure_clean_dir_chain(profile_dir).ok()?;
    let bytes = read_regular_file_bounded(&canon_dir.join("google-oauth.json"), 65_536).ok()?;
    let raw = String::from_utf8(bytes).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("installed")
        .and_then(|v| v.get("client_id"))
        .or_else(|| val.get("client_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn check_google_secret_binding(profile_dir: &Path, secret: &ProviderSecret) -> Result<(), OpError> {
    if let Some(configured_cid) = read_configured_google_client_id(profile_dir) {
        if let Some(ref grant_cid) = secret.google_client_id {
            if grant_cid != &configured_cid {
                return Err(OpError::new(
                    "oauth_missing",
                    "Google Desktop OAuth client changed. Sign in again.",
                ));
            }
        }
    }
    if let Some(ref scopes) = secret.granted_scopes {
        if !scopes.trim().is_empty()
            && !scopes.split_whitespace().any(|s| {
                matches!(
                    s,
                    "https://www.googleapis.com/auth/gmail.modify" | "https://mail.google.com/"
                )
            })
        {
            return Err(OpError::new(
                "oauth_missing",
                "Reconnect Gmail with gmail.modify permission before transferring messages.",
            ));
        }
    }
    Ok(())
}

fn resolve_transfer_gmail_base(
    secret: &ProviderSecret,
    is_dest: bool,
    overrides: &TestLoopbackEndpoints,
) -> Result<String, OpError> {
    if let Some(raw) = secret
        .api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let base = allowed_api_origin(raw)?;
        if base == "https://gmail.googleapis.com/gmail/v1" {
            return Ok(GMAIL_DEFAULT_API_BASE.to_string());
        }
        return Ok(base.to_string());
    }
    let port = if is_dest {
        overrides
            .dest_gmail_port
            .or(overrides.gmail_port)
            .or(overrides.api_port)
    } else {
        overrides.gmail_port.or(overrides.api_port)
    };
    if let Some(p) = port {
        return Ok(format!("http://127.0.0.1:{p}/gmail/v1/users/me"));
    }
    Ok(GMAIL_DEFAULT_API_BASE.to_string())
}

fn gmail_uses_legacy_mock_endpoints(account: &AccountRow, base: &str) -> bool {
    account.mail_transport != "gmail_api" && !base.contains("/gmail/v1/users/me")
}

/// Bidirectional IMAP byte stream (plaintext TCP or verified TLS stream).
pub trait ImapStream: Read + Write + Send {}
impl<T: Read + Write + Send> ImapStream for T {}

/// Endpoint and auth metadata passed to a `CrossMailboxImapTransport`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapConnectRequest {
    pub account_id: String,
    pub username: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub auth_kind: String,
    pub is_dest: bool,
    pub force_oauth_refresh: bool,
}

/// Connected IMAP stream and resolved credential (password or OAuth2 access token).
pub struct ImapStreamSession {
    pub stream: Box<dyn ImapStream>,
    pub credential: String,
    pub can_retry_oauth: bool,
}

/// Live transport hook supplied by `desktop-runtime` to provide TLS + OAuth refresh for IMAP.
pub trait CrossMailboxImapTransport {
    fn connect_imap(&mut self, req: &ImapConnectRequest) -> Result<ImapStreamSession, OpError>;
}

struct PlaintextImapTransport<'a> {
    read_secret: &'a dyn Fn(&str) -> Result<Option<String>, String>,
}

impl CrossMailboxImapTransport for PlaintextImapTransport<'_> {
    fn connect_imap(&mut self, req: &ImapConnectRequest) -> Result<ImapStreamSession, OpError> {
        let overrides = active_loopback_overrides();
        let account = AccountRow {
            id: req.account_id.clone(),
            email: String::new(),
            username: req.username.clone(),
            profile: String::new(),
            auth_kind: req.auth_kind.clone(),
            delimiter: String::new(),
            mail_transport: "imap".to_string(),
            gmail_generation: 0,
            imap_host: req.imap_host.clone(),
            imap_port: req.imap_port,
            imap_tls: req.imap_tls,
        };
        let (host, port) = resolve_imap_endpoint(&account, req.is_dest, &overrides)?;
        let credential = read_imap_credential(self.read_secret, &account)?;
        if req.username.contains(['\r', '\n', '\0']) || credential.contains(['\r', '\n', '\0']) {
            return Err(OpError::new(
                "auth",
                "Credentials contain unsupported control characters.",
            ));
        }
        let addr: SocketAddr = if host == "127.0.0.1" {
            SocketAddr::from((Ipv4Addr::LOCALHOST, port))
        } else {
            (host.as_str(), port)
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.next())
                .ok_or_else(|| OpError::new("PROVIDER_ERROR", "Could not resolve IMAP server."))?
        };
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
            .map_err(|_| OpError::new("PROVIDER_ERROR", "Could not connect to IMAP server."))?;
        let _ = stream.set_read_timeout(Some(IMAP_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IMAP_IO_TIMEOUT));
        Ok(ImapStreamSession {
            stream: Box::new(stream),
            credential,
            can_retry_oauth: false,
        })
    }
}

fn read_imap_credential(
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    account: &AccountRow,
) -> Result<String, OpError> {
    if account.auth_kind == "oauth2" {
        let sec = read_provider_secret(read_secret, &account.id, "")?;
        return Ok(sec.access_token.unwrap_or_default());
    }
    for key in [account.id.clone(), format!("{}:imap", account.id)] {
        if let Ok(Some(raw)) = read_secret(&key) {
            if let Ok(parsed) = serde_json::from_str::<ProviderSecret>(&raw) {
                if let Some(pw) = parsed
                    .password
                    .or(parsed.access_token)
                    .filter(|s| !s.is_empty())
                {
                    return Ok(pw);
                }
            } else if !raw.is_empty() {
                return Ok(raw);
            }
        }
    }
    Err(OpError::new(
        "auth",
        "Mailbox password or OAuth token is unavailable.",
    ))
}

fn resolve_imap_endpoint(
    account: &AccountRow,
    is_dest: bool,
    overrides: &TestLoopbackEndpoints,
) -> Result<(String, u16), OpError> {
    let override_port = if is_dest {
        overrides.dest_imap_port.or(overrides.imap_port)
    } else {
        overrides.imap_port
    };
    let is_loopback =
        override_port.is_some() || account.imap_host == "127.0.0.1" || !account.imap_tls;
    if account.imap_tls && !is_loopback {
        return Err(OpError::new(
            "imap_tls_unsupported",
            "Live TLS IMAP cross-mailbox transfer requires mail-engine TLS transport wiring; Copy and Move remain available for loopback/plaintext IMAP and Gmail API.",
        ));
    }
    let host = if override_port.is_some() || account.imap_host.is_empty() {
        "127.0.0.1".to_string()
    } else {
        account.imap_host.clone()
    };
    let port = override_port.unwrap_or(account.imap_port);
    if port == 0 {
        return Err(OpError::new(
            "imap_config",
            "IMAP server port is not configured.",
        ));
    }
    Ok((host, port))
}

fn escape_imap_quoted(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

fn extract_imap_capabilities(lines: &[String]) -> Vec<String> {
    let mut caps = Vec::new();
    for line in lines {
        let upper = line.to_ascii_uppercase();
        if let Some(idx) = upper.find("[CAPABILITY ") {
            let rest = &upper[idx + "[CAPABILITY ".len()..];
            let end = rest.find(']').unwrap_or(rest.len());
            for tok in rest[..end].split_whitespace() {
                caps.push(tok.to_owned());
            }
        } else if let Some(rest) = upper.strip_prefix("* CAPABILITY ") {
            for tok in rest.split_whitespace() {
                caps.push(tok.to_owned());
            }
        }
    }
    caps
}

fn extract_imap_uidvalidity(lines: &[String]) -> Option<i64> {
    for line in lines {
        let upper = line.to_ascii_uppercase();
        if let Some(idx) = upper.find("[UIDVALIDITY ") {
            let rest = &upper[idx + "[UIDVALIDITY ".len()..];
            if let Some(end) = rest.find(']') {
                if let Ok(val) = rest[..end].trim().parse::<i64>() {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn extract_imap_appenduid(line: &str) -> Option<(i64, i64)> {
    let upper = line.to_ascii_uppercase();
    let idx = upper.find("[APPENDUID ")?;
    let rest = &upper[idx + "[APPENDUID ".len()..];
    let end = rest.find(']')?;
    let mut parts = rest[..end].split_whitespace();
    let uv = parts.next()?.parse::<i64>().ok()?;
    let uid = parts.next()?.parse::<i64>().ok()?;
    if uid > 0 {
        Some((uv, uid))
    } else {
        None
    }
}

type ImapFetchTokens = (
    Option<i64>,
    Option<usize>,
    Option<usize>,
    Option<(bool, bool)>,
);

fn imap_fetch_body_start(line: &str) -> Option<usize> {
    let after_star = line.strip_prefix("* ")?;
    let bytes = after_star.as_bytes();
    let seq_end = bytes
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(bytes.len());
    if seq_end == 0 || !bytes.get(seq_end).is_some_and(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let mut pos = seq_end;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let kw = bytes.get(pos..pos + 5)?;
    if !kw.eq_ignore_ascii_case(b"FETCH") {
        return None;
    }
    pos += 5;
    if !bytes
        .get(pos)
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
    {
        return None;
    }
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if bytes.get(pos) == Some(&b'(') {
        Some(2 + pos + 1)
    } else {
        None
    }
}

fn is_untagged_imap_fetch_line(trimmed: &str) -> bool {
    let Some(after_star) = trimmed.strip_prefix("* ") else {
        return false;
    };
    let bytes = after_star.as_bytes();
    let seq_end = bytes
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(bytes.len());
    if seq_end == 0 || !bytes.get(seq_end).is_some_and(|b| b.is_ascii_whitespace()) {
        return false;
    }
    let mut pos = seq_end;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    bytes
        .get(pos..pos + 5)
        .is_some_and(|kw| kw.eq_ignore_ascii_case(b"FETCH"))
        && bytes
            .get(pos + 5)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
}

fn match_ascii_ci_token(bytes: &[u8], start: usize, kw: &[u8]) -> Option<usize> {
    let end = start.checked_add(kw.len())?;
    let slice = bytes.get(start..end)?;
    if !slice.eq_ignore_ascii_case(kw) {
        return None;
    }
    if end == bytes.len() || bytes[end].is_ascii_whitespace() || matches!(bytes[end], b'(' | b')') {
        Some(end)
    } else {
        None
    }
}

fn parse_imap_uint<T: std::str::FromStr>(seg: &str, start: usize) -> Option<(T, usize)> {
    let bytes = seg.as_bytes();
    let mut pos = start;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let d_start = pos;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos == d_start {
        return None;
    }
    if pos < bytes.len() && !bytes[pos].is_ascii_whitespace() && !matches!(bytes[pos], b'(' | b')')
    {
        return None;
    }
    let val = seg[d_start..pos].parse::<T>().ok()?;
    Some((val, pos))
}

fn parse_imap_flags_list(seg: &str, start: usize) -> Option<((bool, bool), usize)> {
    let bytes = seg.as_bytes();
    let mut pos = start;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'(') {
        return None;
    }
    let inner_start = pos + 1;
    let mut cursor = inner_start;
    let mut depth = 1usize;
    let mut in_quote = false;
    let mut escape = false;
    while cursor < bytes.len() {
        let b = bytes[cursor];
        if in_quote {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_quote = false;
            }
        } else {
            match b {
                b'"' => in_quote = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        let flag_str = &seg[inner_start..cursor];
                        let seen = flag_str
                            .split_whitespace()
                            .any(|f| f.eq_ignore_ascii_case("\\SEEN"));
                        let flagged = flag_str
                            .split_whitespace()
                            .any(|f| f.eq_ignore_ascii_case("\\FLAGGED"));
                        return Some(((!seen, flagged), cursor + 1));
                    }
                }
                _ => {}
            }
        }
        cursor += 1;
    }
    None
}

fn parse_imap_fetch_tokens(header_line: &str) -> ImapFetchTokens {
    let scan_start = imap_fetch_body_start(header_line).unwrap_or(0);
    let seg = &header_line[scan_start..];
    let bytes = seg.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut sub_depth = 0usize;
    let mut in_quote = false;
    let mut escape = false;

    let mut uid: Option<i64> = None;
    let mut rfc_size: Option<usize> = None;
    let mut flags: Option<(bool, bool)> = None;

    while i < len {
        let b = bytes[i];
        if in_quote {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quote = true;
            i += 1;
            continue;
        }
        if b == b'(' {
            sub_depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            sub_depth = sub_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        let delim_before = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'(';
        if sub_depth == 0 && delim_before {
            if let Some(after) = match_ascii_ci_token(bytes, i, b"UID") {
                if let Some((parsed_uid, next_i)) = parse_imap_uint::<i64>(seg, after) {
                    if uid.is_none() {
                        uid = Some(parsed_uid);
                    }
                    i = next_i;
                    continue;
                }
            } else if let Some(after) = match_ascii_ci_token(bytes, i, b"RFC822.SIZE") {
                if let Some((parsed_size, next_i)) = parse_imap_uint::<usize>(seg, after) {
                    if rfc_size.is_none() {
                        rfc_size = Some(parsed_size);
                    }
                    i = next_i;
                    continue;
                }
            } else if let Some(after) = match_ascii_ci_token(bytes, i, b"FLAGS") {
                if let Some((parsed_flags, next_i)) = parse_imap_flags_list(seg, after) {
                    flags = Some(parsed_flags);
                    i = next_i;
                    continue;
                }
            }
        }
        i += 1;
    }

    let literal_len = header_line.rfind('{').and_then(|open| {
        let after = &header_line[open + 1..];
        let close = after.find('}')?;
        if !after[close + 1..].trim().is_empty() {
            return None;
        }
        let digits = after[..close].trim_end_matches('+');
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            digits.parse::<usize>().ok()
        } else {
            None
        }
    });
    (uid, rfc_size, literal_len, flags)
}

fn scan_imap_paren_depth(seg: &str, depth: &mut usize, in_quote: &mut bool, escape: &mut bool) {
    for b in seg.bytes() {
        if *in_quote {
            if *escape {
                *escape = false;
            } else if b == b'\\' {
                *escape = true;
            } else if b == b'"' {
                *in_quote = false;
            }
            continue;
        }
        match b {
            b'"' => *in_quote = true,
            b'(' => *depth += 1,
            b')' => *depth = depth.saturating_sub(1),
            _ => {}
        }
    }
}

fn strip_trailing_imap_literal_token(line: &str) -> &str {
    if let Some(open) = line.rfind('{') {
        let after = &line[open + 1..];
        if let Some(close) = after.find('}') {
            if after[close + 1..].trim().is_empty() {
                let digits = after[..close].trim_end_matches('+');
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    return &line[..open];
                }
            }
        }
    }
    line
}

struct ImapClient {
    reader: BufReader<Box<dyn ImapStream>>,
    tag_seq: u32,
    capabilities: Vec<String>,
}

impl ImapClient {
    fn connect_and_auth(
        account: &AccountRow,
        is_dest: bool,
        transport: &mut dyn CrossMailboxImapTransport,
    ) -> Result<Self, OpError> {
        if account.username.contains(['\r', '\n', '\0']) {
            return Err(OpError::new(
                "auth",
                "Credentials contain unsupported control characters.",
            ));
        }
        for attempt in 0..=1 {
            let sess = transport.connect_imap(&ImapConnectRequest {
                account_id: account.id.clone(),
                username: account.username.clone(),
                imap_host: account.imap_host.clone(),
                imap_port: account.imap_port,
                imap_tls: account.imap_tls,
                auth_kind: account.auth_kind.clone(),
                is_dest,
                force_oauth_refresh: attempt == 1,
            })?;
            if sess.credential.contains(['\r', '\n', '\0']) {
                return Err(OpError::new(
                    "auth",
                    "Credentials contain unsupported control characters.",
                ));
            }
            let can_retry = sess.can_retry_oauth;
            let mut reader = BufReader::new(sess.stream);
            let mut greeting = String::new();
            reader
                .read_line(&mut greeting)
                .map_err(|_| OpError::new("PROVIDER_ERROR", "IMAP greeting failed."))?;
            if !greeting.starts_with("* OK") {
                return Err(OpError::new("PROVIDER_ERROR", "IMAP greeting rejected."));
            }
            let mut caps = extract_imap_capabilities(&[greeting]);

            let mut client = Self {
                reader,
                tag_seq: 0,
                capabilities: Vec::new(),
            };

            let tag = client.next_tag();
            let auth_cmd = if account.auth_kind == "oauth2" {
                let raw = format!(
                    "user={}\x01auth=Bearer {}\x01\x01",
                    account.username, sess.credential
                );
                let xoauth2 = base64_encode_std(raw.as_bytes());
                format!("{tag} AUTHENTICATE XOAUTH2 {xoauth2}\r\n")
            } else {
                format!(
                    "{tag} LOGIN \"{}\" \"{}\"\r\n",
                    escape_imap_quoted(&account.username),
                    escape_imap_quoted(&sess.credential)
                )
            };
            client
                .reader
                .get_mut()
                .write_all(auth_cmd.as_bytes())
                .and_then(|_| client.reader.get_mut().flush())
                .map_err(|_| OpError::new("auth", "IMAP authentication write failed."))?;

            let mut continuations = 0usize;
            let auth_prefix = format!("{tag} ");
            let mut auth_lines = Vec::new();
            let mut auth_rejected = false;
            let mut auth_ok_line = String::new();
            loop {
                let mut line = String::new();
                let n = client
                    .reader
                    .read_line(&mut line)
                    .map_err(|_| OpError::new("auth", "IMAP authentication failed."))?;
                if n == 0 {
                    return Err(OpError::new("auth", "IMAP server closed connection."));
                }
                let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                if trimmed.starts_with(&auth_prefix) {
                    if !trimmed.starts_with(&format!("{tag} OK")) {
                        auth_rejected = true;
                        break;
                    }
                    auth_ok_line = trimmed;
                    break;
                }
                if trimmed == "+" || trimmed.starts_with("+ ") {
                    continuations += 1;
                    if continuations > 4 {
                        return Err(OpError::new(
                            "auth",
                            "IMAP auth continuation exceeded limit.",
                        ));
                    }
                    client
                        .reader
                        .get_mut()
                        .write_all(b"\r\n")
                        .and_then(|_| client.reader.get_mut().flush())
                        .map_err(|_| OpError::new("auth", "IMAP continuation failed."))?;
                    continue;
                }
                auth_lines.push(trimmed);
            }
            if auth_rejected {
                if attempt == 0 && can_retry {
                    continue;
                }
                return Err(OpError::new("auth", "IMAP authentication rejected."));
            }
            let mut auth_caps = extract_imap_capabilities(&[auth_ok_line]);
            auth_caps.extend(extract_imap_capabilities(&auth_lines));
            if !auth_caps.is_empty() {
                caps = auth_caps;
            }
            let has_append_cap = caps
                .iter()
                .any(|c| c.eq_ignore_ascii_case("UIDPLUS") || c.eq_ignore_ascii_case("IMAP4REV2"));
            let has_move_cap = caps.iter().any(|c| c.eq_ignore_ascii_case("MOVE"));
            let needs_cap_cmd = if is_dest {
                !has_append_cap
            } else {
                !has_move_cap
            };

            if caps.is_empty() || needs_cap_cmd {
                let (cap_ok, cap_line, cap_lines) = client.command("CAPABILITY")?;
                if cap_ok {
                    let mut post_caps = extract_imap_capabilities(&[cap_line]);
                    post_caps.extend(extract_imap_capabilities(&cap_lines));
                    if !post_caps.is_empty() {
                        caps = post_caps;
                    }
                }
            }
            client.capabilities = caps;
            return Ok(client);
        }
        Err(OpError::new("auth", "IMAP authentication rejected."))
    }

    fn next_tag(&mut self) -> String {
        self.tag_seq += 1;
        format!("M{:03}", self.tag_seq)
    }

    fn has_cap(&self, name: &str) -> bool {
        self.capabilities
            .iter()
            .any(|c| c.eq_ignore_ascii_case(name))
    }

    fn read_tagged_lines(&mut self, tag: &str) -> Result<(bool, String, Vec<String>), OpError> {
        let prefix = format!("{tag} ");
        let mut lines = Vec::new();
        for _ in 0..1024 {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|_| OpError::new("PROVIDER_ERROR", "IMAP read failed."))?;
            if n == 0 {
                return Err(OpError::new("PROVIDER_ERROR", "IMAP connection closed."));
            }
            let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
            if trimmed.starts_with(&prefix) {
                let ok = trimmed.starts_with(&format!("{tag} OK"));
                return Ok((ok, trimmed, lines));
            }
            lines.push(trimmed);
        }
        Err(OpError::new(
            "PROVIDER_ERROR",
            "IMAP response exceeded line limit.",
        ))
    }

    fn command(&mut self, cmd: &str) -> Result<(bool, String, Vec<String>), OpError> {
        let tag = self.next_tag();
        self.reader
            .get_mut()
            .write_all(format!("{tag} {cmd}\r\n").as_bytes())
            .and_then(|_| self.reader.get_mut().flush())
            .map_err(|_| OpError::new("PROVIDER_ERROR", "IMAP command write failed."))?;
        self.read_tagged_lines(&tag)
    }

    fn select_folder(
        &mut self,
        folder: &str,
        expected_uv: i64,
        require_writable: bool,
    ) -> Result<i64, OpError> {
        if folder.contains(['\r', '\n', '\0']) {
            return Err(OpError::new(
                "invalid",
                "Folder path contains unsupported control characters.",
            ));
        }
        let (ok, ok_line, lines) =
            self.command(&format!("SELECT \"{}\"", escape_imap_quoted(folder)))?;
        if !ok {
            return Err(OpError::new(
                "PROVIDER_ERROR",
                "IMAP could not select folder.",
            ));
        }
        if require_writable && ok_line.to_ascii_uppercase().contains("[READ-ONLY]") {
            return Err(OpError::new(
                "copy_unsupported",
                "Destination folder is read-only.",
            ));
        }
        let uv = extract_imap_uidvalidity(&lines).unwrap_or(0);
        if expected_uv > 0 && uv > 0 && uv != expected_uv {
            return Err(OpError::new(
                "conflict",
                "Mailbox UIDVALIDITY changed; refresh before transferring.",
            ));
        }
        Ok(uv)
    }

    fn fetch_raw(
        &mut self,
        expected_uid: i64,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool, bool), OpError> {
        let tag = self.next_tag();
        let cmd = format!("{tag} UID FETCH {expected_uid} (UID RFC822.SIZE FLAGS BODY.PEEK[])\r\n");
        self.reader
            .get_mut()
            .write_all(cmd.as_bytes())
            .and_then(|_| self.reader.get_mut().flush())
            .map_err(|_| OpError::new("PROVIDER_ERROR", "IMAP FETCH write failed."))?;
        let prefix = format!("{tag} ");
        let mut fetched: Option<Vec<u8>> = None;
        let mut flags: Option<(bool, bool)> = None;
        let mut in_fetch = false;
        let mut fetch_meta = String::new();
        let mut fetch_literal_len: Option<usize> = None;
        let mut item_raw: Option<Vec<u8>> = None;
        let mut paren_depth = 0usize;
        let mut in_quote = false;
        let mut escape = false;

        let finalize_fetch = |meta: &str,
                              lit_len: Option<usize>,
                              item_raw: &mut Option<Vec<u8>>,
                              fetched: &mut Option<Vec<u8>>,
                              flags: &mut Option<(bool, bool)>|
         -> Result<(), OpError> {
            let (uid, rfc_size, _, parsed_flags) = parse_imap_fetch_tokens(meta);
            if let Some(raw) = item_raw.take() {
                if uid.is_some_and(|got_uid| got_uid != expected_uid) {
                    return Err(OpError::new(
                        "conflict",
                        "IMAP server returned a mismatched UID.",
                    ));
                }
                if let (Some(sz), Some(len)) = (rfc_size, lit_len) {
                    if sz != len {
                        return Err(OpError::new(
                            "PROVIDER_ERROR",
                            "IMAP literal length did not match RFC822.SIZE.",
                        ));
                    }
                }
                *fetched = Some(raw);
                if parsed_flags.is_some() {
                    *flags = parsed_flags;
                }
            } else if uid == Some(expected_uid) && parsed_flags.is_some() {
                *flags = parsed_flags;
            }
            Ok(())
        };

        for _ in 0..1024 {
            let mut line_buf = Vec::new();
            let n = self
                .reader
                .read_until(b'\n', &mut line_buf)
                .map_err(|_| OpError::new("PROVIDER_ERROR", "IMAP FETCH read failed."))?;
            if n == 0 {
                return Err(OpError::new(
                    "PROVIDER_ERROR",
                    "IMAP server closed before finishing FETCH.",
                ));
            }
            let line = String::from_utf8_lossy(&line_buf);
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.starts_with(&prefix) {
                if in_fetch {
                    finalize_fetch(
                        &fetch_meta,
                        fetch_literal_len,
                        &mut item_raw,
                        &mut fetched,
                        &mut flags,
                    )?;
                }
                if !trimmed.starts_with(&format!("{tag} OK")) {
                    return Err(OpError::new(
                        "PROVIDER_ERROR",
                        "IMAP server rejected message download.",
                    ));
                }
                let raw = fetched.filter(|b| !b.is_empty()).ok_or_else(|| {
                    OpError::new("PROVIDER_ERROR", "IMAP server returned empty message.")
                })?;
                let (unread, starred) = flags.unwrap_or((true, false));
                return Ok((raw, unread, starred));
            }

            if !in_fetch {
                if is_untagged_imap_fetch_line(trimmed) {
                    let scan_from = imap_fetch_body_start(trimmed)
                        .map(|idx| idx - 1)
                        .unwrap_or(0);
                    fetch_meta.clear();
                    fetch_literal_len = None;
                    item_raw = None;
                    paren_depth = 0;
                    in_quote = false;
                    escape = false;
                    in_fetch = true;

                    let meta_seg = strip_trailing_imap_literal_token(trimmed);
                    fetch_meta.push_str(meta_seg);
                    scan_imap_paren_depth(
                        &meta_seg[scan_from.min(meta_seg.len())..],
                        &mut paren_depth,
                        &mut in_quote,
                        &mut escape,
                    );
                    let (_, _, literal_len, _) = parse_imap_fetch_tokens(trimmed);
                    if let Some(len) = literal_len {
                        if len == 0 || len > max_bytes {
                            return Err(OpError::new(
                                "copy_limit",
                                "Message exceeds the 32 MiB cross-mailbox transfer limit.",
                            ));
                        }
                        let mut raw = vec![0u8; len];
                        self.reader.read_exact(&mut raw).map_err(|_| {
                            OpError::new("PROVIDER_ERROR", "IMAP message download truncated.")
                        })?;
                        item_raw = Some(raw);
                        fetch_literal_len = Some(len);
                    }
                    if paren_depth == 0 {
                        finalize_fetch(
                            &fetch_meta,
                            fetch_literal_len,
                            &mut item_raw,
                            &mut fetched,
                            &mut flags,
                        )?;
                        in_fetch = false;
                    }
                }
            } else {
                let meta_seg = strip_trailing_imap_literal_token(trimmed);
                if !fetch_meta.is_empty() && !meta_seg.is_empty() {
                    fetch_meta.push(' ');
                }
                fetch_meta.push_str(meta_seg);
                scan_imap_paren_depth(meta_seg, &mut paren_depth, &mut in_quote, &mut escape);
                if fetch_literal_len.is_none() {
                    let (_, _, literal_len, _) = parse_imap_fetch_tokens(trimmed);
                    if let Some(len) = literal_len {
                        if len == 0 || len > max_bytes {
                            return Err(OpError::new(
                                "copy_limit",
                                "Message exceeds the 32 MiB cross-mailbox transfer limit.",
                            ));
                        }
                        let mut raw = vec![0u8; len];
                        self.reader.read_exact(&mut raw).map_err(|_| {
                            OpError::new("PROVIDER_ERROR", "IMAP message download truncated.")
                        })?;
                        item_raw = Some(raw);
                        fetch_literal_len = Some(len);
                    }
                }
                if paren_depth == 0 {
                    finalize_fetch(
                        &fetch_meta,
                        fetch_literal_len,
                        &mut item_raw,
                        &mut fetched,
                        &mut flags,
                    )?;
                    in_fetch = false;
                }
            }
        }
        Err(OpError::new(
            "PROVIDER_ERROR",
            "IMAP FETCH response exceeded line limit.",
        ))
    }

    fn append_message(
        &mut self,
        dest_folder: &str,
        raw: &[u8],
        unread: bool,
        starred: bool,
    ) -> Result<(i64, i64), OpError> {
        if dest_folder.contains(['\r', '\n', '\0']) {
            return Err(OpError::new(
                "invalid",
                "Destination folder contains unsupported control characters.",
            ));
        }
        let mut flag_list = Vec::new();
        if !unread {
            flag_list.push("\\Seen");
        }
        if starred {
            flag_list.push("\\Flagged");
        }
        let flags = flag_list.join(" ");
        let tag = self.next_tag();
        let cmd = format!(
            "{tag} APPEND \"{}\" ({}) {{{}}}\r\n",
            escape_imap_quoted(dest_folder),
            flags,
            raw.len()
        );
        self.reader
            .get_mut()
            .write_all(cmd.as_bytes())
            .and_then(|_| self.reader.get_mut().flush())
            .map_err(|_| OpError::new("copy_rejected", "Failed sending IMAP APPEND."))?;

        let tag_prefix = format!("{tag} ");
        let mut ready = false;
        for _ in 0..256 {
            let mut cont = String::new();
            let n = self
                .reader
                .read_line(&mut cont)
                .map_err(|_| OpError::new("copy_rejected", "IMAP APPEND continuation failed."))?;
            if n == 0 {
                return Err(OpError::new(
                    "copy_rejected",
                    "IMAP server closed connection before APPEND continuation.",
                ));
            }
            let trimmed = cont.trim_end_matches(['\r', '\n']);
            if trimmed.starts_with('+') {
                ready = true;
                break;
            }
            if trimmed.starts_with(&tag_prefix) {
                return Err(OpError::new(
                    "copy_rejected",
                    "IMAP server rejected APPEND before accepting bytes.",
                ));
            }
            if trimmed.starts_with("* ") {
                continue;
            }
            return Err(OpError::new(
                "copy_rejected",
                "IMAP server sent unexpected response before APPEND continuation.",
            ));
        }
        if !ready {
            return Err(OpError::new(
                "copy_rejected",
                "IMAP APPEND continuation exceeded untagged response limit.",
            ));
        }
        self.reader
            .get_mut()
            .write_all(raw)
            .and_then(|_| self.reader.get_mut().write_all(b"\r\n"))
            .and_then(|_| self.reader.get_mut().flush())
            .map_err(|_| OpError::new("copy_unknown", "IMAP APPEND upload interrupted."))?;

        let (ok, ok_line, _) = self
            .read_tagged_lines(&tag)
            .map_err(|_| OpError::new("copy_unknown", "IMAP APPEND outcome was not confirmed."))?;
        if !ok {
            return Err(OpError::new(
                "copy_unknown",
                "IMAP APPEND was not accepted by destination.",
            ));
        }
        extract_imap_appenduid(&ok_line).ok_or_else(|| {
            OpError::new(
                "copy_unknown",
                "IMAP server did not return APPENDUID; destination state is uncertain.",
            )
        })
    }

    fn uid_move(&mut self, uid: i64, trash_folder: &str) -> Result<bool, OpError> {
        if trash_folder.contains(['\r', '\n', '\0']) {
            return Ok(false);
        }
        let tag = self.next_tag();
        let cmd = format!(
            "{tag} UID MOVE {uid} \"{}\"\r\n",
            escape_imap_quoted(trash_folder)
        );
        if self
            .reader
            .get_mut()
            .write_all(cmd.as_bytes())
            .and_then(|_| self.reader.get_mut().flush())
            .is_err()
        {
            return Err(OpError::new(
                "move_unknown",
                "IMAP UID MOVE outcome is uncertain after sending.",
            ));
        }
        match self.read_tagged_lines(&tag) {
            Ok((true, _, _)) => Ok(true),
            Ok((false, _, _)) => Ok(false),
            Err(_) => Err(OpError::new(
                "move_unknown",
                "IMAP UID MOVE outcome is uncertain after sending.",
            )),
        }
    }

    fn logout(mut self) {
        let tag = self.next_tag();
        let _ = self
            .reader
            .get_mut()
            .write_all(format!("{tag} LOGOUT\r\n").as_bytes());
        let _ = self.reader.get_mut().flush();
    }
}

fn readback_gmail_raw_matches(expected_raw: &[u8], expected_sha: &str, fetched_raw: &[u8]) -> bool {
    if sha256_hex(fetched_raw) == expected_sha {
        return true;
    }
    let split_msg = |bytes: &[u8]| -> Option<(String, Vec<u8>)> {
        let norm = String::from_utf8_lossy(bytes).replace("\r\n", "\n");
        let (hdr, body) = norm.split_once("\n\n")?;
        Some((hdr.to_string(), body.as_bytes().to_vec()))
    };
    let (Some((exp_hdr, exp_body)), Some((got_hdr, got_body))) =
        (split_msg(expected_raw), split_msg(fetched_raw))
    else {
        return false;
    };
    if exp_body != got_body {
        return false;
    }
    let unfold = |hdr: &str| -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for line in hdr.lines() {
            if (line.starts_with(' ') || line.starts_with('\t')) && !lines.is_empty() {
                if let Some(last) = lines.last_mut() {
                    last.push(' ');
                    last.push_str(line.trim());
                }
            } else if !line.trim().is_empty() {
                lines.push(line.trim().to_string());
            }
        }
        lines
    };
    let exp_lines = unfold(&exp_hdr);
    let got_lines = unfold(&got_hdr);
    if !exp_lines.iter().all(|l| got_lines.contains(l)) {
        return false;
    }
    got_lines.iter().all(|line| {
        exp_lines.contains(line) || {
            let name = line
                .split_once(':')
                .map(|(k, _)| k.trim().to_ascii_lowercase())
                .unwrap_or_default();
            matches!(
                name.as_str(),
                "delivered-to"
                    | "received"
                    | "x-received"
                    | "return-path"
                    | "received-spf"
                    | "authentication-results"
                    | "arc-seal"
                    | "arc-message-signature"
                    | "arc-authentication-results"
                    | "dkim-signature"
            )
        }
    })
}

fn cached_gmail_dest_label_id(
    mail_db: &Connection,
    dest_acc_id: &str,
    dest_folder_id: &str,
) -> Option<String> {
    if dest_folder_id.eq_ignore_ascii_case("INBOX") {
        return Some("INBOX".to_string());
    }
    if let Ok(folders) = load_folders(mail_db, dest_acc_id) {
        if let Some(f) = folders
            .iter()
            .find(|f| f.path == dest_folder_id || f.provider_id == dest_folder_id)
        {
            if !f.provider_id.is_empty() {
                return Some(f.provider_id.clone());
            }
        }
    }
    None
}

fn resolve_gmail_dest_label_id(
    cached_label_id: Option<&str>,
    dest_folder_id: &str,
    dest_auth: &mut GmailTransferAuth<'_>,
) -> Option<String> {
    if dest_folder_id.eq_ignore_ascii_case("INBOX") {
        return Some("INBOX".to_string());
    }
    if let Some(pid) = cached_label_id.filter(|s| !s.is_empty()) {
        return Some(pid.to_string());
    }
    let res = dest_auth.request("GET", "/labels", None);
    if res.status.is_some_and(|s| (200..300).contains(&s)) {
        if let Some(arr) = extract_folders_array(res.body.as_ref()) {
            for item in arr {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                if !id.is_empty() && (id == dest_folder_id || name == dest_folder_id) {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn resolve_gmail_source_label_id(
    folders: &[FolderRow],
    msg: &MessageRow,
    src_auth: &mut GmailTransferAuth<'_>,
) -> Result<String, String> {
    let folder = folders.iter().find(|f| f.path == msg.folder_path);
    let wk = folder.map(|f| f.well_known.as_str()).unwrap_or("");
    let pid = folder.map(|f| f.provider_id.as_str()).unwrap_or("");
    if is_gmail_non_removable_folder(&msg.folder_path, wk, pid) {
        return Err(
            "This Gmail view has no single removable label (All Mail / Sent / Drafts / Trash / Spam); the source message was preserved."
                .to_string(),
        );
    }
    if !pid.trim().is_empty() {
        return Ok(pid.trim().to_string());
    }
    if msg.folder_path.eq_ignore_ascii_case("INBOX") {
        return Ok("INBOX".to_string());
    }
    let res = src_auth.request("GET", "/labels", None);
    if res.status.is_some_and(|s| (200..300).contains(&s)) {
        if let Some(arr) = extract_folders_array(res.body.as_ref()) {
            for item in arr {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                if !id.is_empty()
                    && !matches!(id, "TRASH" | "SPAM" | "SENT" | "DRAFT")
                    && (name == msg.folder_path || id == msg.folder_path)
                {
                    return Ok(id.to_string());
                }
            }
        }
    }
    Err("No removable Gmail label ID was found for this source folder; the source message was preserved.".to_string())
}

fn folder_model_for_dest(row: &FolderRow) -> Folder<'_> {
    let is_inbox = row.path.eq_ignore_ascii_case("INBOX");
    let kind = if !row.well_known.is_empty() || is_inbox {
        "system"
    } else {
        "user"
    };
    Folder {
        id: &row.path,
        name: &row.name,
        kind,
        well_known: &row.well_known,
        selectable: Some(true),
        read_only: false,
        editable: kind == "user",
    }
}

fn build_dest_folders_payload(folders: &[FolderRow], backend: Backend) -> Vec<Value> {
    folders
        .iter()
        .map(|f| {
            let model = folder_model_for_dest(f);
            let reason = destination_permission(&model, backend);
            json!({
                "id": f.path,
                "name": f.name,
                "path": f.path,
                "wellKnown": f.well_known,
                "providerId": f.provider_id,
                "uidValidity": f.uid_validity,
                "enabled": reason.is_empty(),
                "reason": reason,
            })
        })
        .collect()
}

pub fn handle_cross_mailbox_copy(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<Value, OpError> {
    let mut plaintext = PlaintextImapTransport { read_secret };
    handle_cross_mailbox_copy_with_transport(profile_dir, payload, read_secret, &mut plaintext)
}

pub fn handle_cross_mailbox_copy_with_transport(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    transport: &mut dyn CrossMailboxImapTransport,
) -> Result<Value, OpError> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let copy_db_path = profile_dir.join("copy-recovery.sqlite");
    let copy_db = open_copy_journal(&copy_db_path)?;
    ensure_copy_journal_recovered(&copy_db_path, &copy_db)?;

    match action {
        "destinations" => {
            if let Some(dest_acc_id) = payload
                .get("destinationAccountId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if let Some(owner_acc) = payload
                    .get("destinationOwner")
                    .and_then(|o| o.get("accountId"))
                    .and_then(Value::as_str)
                {
                    if owner_acc != dest_acc_id {
                        return Err(OpError::new(
                            "copy_conflict",
                            "Destination mailbox ownership changed.",
                        ));
                    }
                }
                let (dest_acc, same_mailbox, unsupported_source, folders) =
                    with_mail_read(profile_dir, |mail_db| {
                        let dest_acc = load_account(mail_db, dest_acc_id)?.ok_or_else(|| {
                            OpError::new("copy_review", "Destination mailbox not found.")
                        })?;
                        let items = payload
                            .get("items")
                            .and_then(Value::as_array)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        let mut same_mailbox = false;
                        let mut unsupported_source = false;
                        for item in items {
                            let email_id = item
                                .get("emailId")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let account_hint = item.get("accountId").and_then(Value::as_str);
                            if !email_id.is_empty() {
                                let (msg, is_local) = load_any_source_message(
                                    profile_dir,
                                    mail_db,
                                    email_id,
                                    account_hint,
                                )?;
                                validate_context_owners(payload, &msg, is_local)?;
                                if !is_local {
                                    if msg.account_id == dest_acc.id {
                                        same_mailbox = true;
                                    }
                                    let src_acc = load_account(mail_db, &msg.account_id)?
                                        .ok_or_else(|| {
                                            OpError::new("copy_review", "Source mailbox not found.")
                                        })?;
                                    if check_copy_transport(&src_acc.mail_transport).is_err() {
                                        unsupported_source = true;
                                    }
                                }
                            }
                        }
                        let folders = load_folders(mail_db, &dest_acc.id)?;
                        Ok((dest_acc, same_mailbox, unsupported_source, folders))
                    })?;
                let backend = if dest_acc.mail_transport == "gmail_api" {
                    Backend::Gmail
                } else {
                    Backend::Imap
                };
                let mut copy_enabled = true;
                let mut copy_reason = String::new();
                let mut notices = Vec::<String>::new();
                if same_mailbox {
                    copy_enabled = false;
                    copy_reason = "Source and destination cannot be the same mailbox.".to_string();
                } else if check_destination_with_transport(false, true, &dest_acc.mail_transport)
                    .is_err()
                {
                    copy_enabled = false;
                    copy_reason =
                        "Destination mailbox transport does not support verified cross-mailbox Copy."
                            .to_string();
                } else if unsupported_source {
                    copy_enabled = false;
                    copy_reason =
                        "Source mailbox transport does not support verified cross-mailbox Copy."
                            .to_string();
                } else if dest_acc.mail_transport == "gmail_api" {
                    match read_provider_secret(read_secret, &dest_acc.id, "google") {
                        Ok(sec) => {
                            if let Err(e) = check_google_secret_binding(profile_dir, &sec) {
                                copy_enabled = false;
                                copy_reason = e.message;
                            } else {
                                notices.push(
                                    "Gmail imports preserve the original Date header for sorting and may classify or group messages."
                                        .to_string(),
                                );
                            }
                        }
                        Err(e) => {
                            copy_enabled = false;
                            copy_reason = e.message;
                        }
                    }
                } else if dest_acc.mail_transport == "imap" {
                    if !imap_uses_legacy_mock_http(&dest_acc, read_secret) {
                        match ImapClient::connect_and_auth(&dest_acc, true, transport) {
                            Ok(client) => {
                                if !client.has_cap("UIDPLUS") && !client.has_cap("IMAP4REV2") {
                                    copy_enabled = false;
                                    copy_reason = "Destination IMAP server lacks UIDPLUS or IMAP4rev2 APPENDUID support.".to_string();
                                }
                                client.logout();
                            }
                            Err(e) => {
                                copy_enabled = false;
                                copy_reason = e.message;
                            }
                        }
                    }
                } else {
                    copy_enabled = false;
                    copy_reason =
                        "Destination mailbox transport does not support verified cross-mailbox Copy."
                            .to_string();
                }
                return Ok(json!({
                    "accountId": dest_acc.id,
                    "copyEnabled": copy_enabled,
                    "copyReason": copy_reason,
                    "moveEnabled": false,
                    "moveReason": "Move checks source mailbox capabilities separately.",
                    "maxMessages": MAX_COPY_COUNT,
                    "maxBytes": MAX_COPY_SINGLE_BYTES,
                    "maxTotalBytes": MAX_COPY_BATCH_BYTES,
                    "notices": notices,
                    "folders": build_dest_folders_payload(&folders, backend),
                }));
            }

            let source_acc = payload
                .get("sourceAccountId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let out = with_mail_read(profile_dir, |mail_db| {
                let mut stmt = mail_db
                    .prepare("SELECT id FROM accounts")
                    .map_err(|_| OpError::new("mail_db", "Accounts query failed."))?;
                let account_ids = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|_| OpError::new("mail_db", "Accounts query failed."))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| OpError::new("mail_db", "Accounts query failed."))?;
                let mut out = Vec::new();
                for acc_id in account_ids {
                    let Some(acc) = load_account(mail_db, &acc_id)? else {
                        continue;
                    };
                    if acc.id == source_acc
                        || check_destination_with_transport(false, true, &acc.mail_transport).is_err()
                    {
                        continue;
                    }
                    let folders = load_folders(mail_db, &acc.id)?;
                    out.push(json!({
                        "accountId": acc.id,
                        "email": acc.email,
                        "profile": acc.profile,
                        "folders": folders.iter().map(|f| json!({
                            "id": f.path,
                            "name": f.name,
                            "wellKnown": f.well_known,
                        })).collect::<Vec<_>>(),
                    }));
                }
                Ok(out)
            })?;
            Ok(json!({ "destinations": out }))
        }
        "review" => {
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .ok_or_else(|| OpError::new("copy_review", "Select at least one message."))?;
            if items.is_empty() || items.len() > MAX_COPY_COUNT {
                return Err(OpError::new(
                    "copy_review",
                    "Select between 1 and 50 messages to copy.",
                ));
            }
            let dest_acc_id = payload
                .get("destinationAccountId")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("copy_review", "Choose a destination mailbox."))?;
            if let Some(owner_acc) = payload
                .get("destinationOwner")
                .and_then(|o| o.get("accountId"))
                .and_then(Value::as_str)
            {
                if owner_acc != dest_acc_id {
                    return Err(OpError::new(
                        "copy_conflict",
                        "Destination mailbox ownership changed.",
                    ));
                }
            }
            let dest_folder_id = payload
                .get("folderId")
                .or_else(|| payload.get("destinationFolderId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| OpError::new("copy_review", "Choose a destination folder."))?;
            let (dest_acc, dest_folders) = with_mail_read(profile_dir, |mail_db| {
                let dest_acc = load_account(mail_db, dest_acc_id)?
                    .ok_or_else(|| OpError::new("copy_review", "Destination mailbox not found."))?;
                let dest_folders = load_folders(mail_db, &dest_acc.id)?;
                Ok((dest_acc, dest_folders))
            })?;
            if let Err(code) =
                check_destination_with_transport(false, true, &dest_acc.mail_transport)
            {
                return Err(OpError::new(
                    code,
                    "Destination mailbox does not support verified copy.",
                ));
            }
            let dest_folder = dest_folders
                .iter()
                .find(|f| {
                    f.path == dest_folder_id
                        || (!f.provider_id.is_empty() && f.provider_id == dest_folder_id)
                })
                .ok_or_else(|| {
                    OpError::new(
                        "copy_conflict",
                        "Destination folder is no longer available.",
                    )
                })?;
            let dest_backend = if dest_acc.mail_transport == "gmail_api" {
                Backend::Gmail
            } else {
                Backend::Imap
            };
            let perm_reason =
                destination_permission(&folder_model_for_dest(dest_folder), dest_backend);
            if !perm_reason.is_empty() {
                return Err(OpError::new("copy_unsupported", perm_reason));
            }

            let mut source_ids = Vec::with_capacity(items.len());
            let mut source_labels = Vec::<String>::new();
            let mut source_acc_id = None;
            let mut total_bytes = 0usize;
            for item in items {
                let id = item
                    .get("emailId")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| OpError::new("copy_review", "Invalid message item."))?;
                let account_hint = item.get("accountId").and_then(Value::as_str);
                let (msg, is_local, label, server_id_ok) = with_mail_read(profile_dir, |mail_db| {
                    let (msg, is_local) =
                        load_any_source_message(profile_dir, mail_db, id, account_hint)?;
                    validate_context_owners(payload, &msg, is_local)?;
                    let label = if is_local {
                        "Local Folders".to_string()
                    } else {
                        let acc = load_account(mail_db, &msg.account_id)?.ok_or_else(|| {
                            OpError::new("copy_review", "Source mailbox not found.")
                        })?;
                        if let Err(code) = check_copy_transport(&acc.mail_transport) {
                            return Err(OpError::new(
                                code,
                                "Source mailbox does not support verified copy.",
                            ));
                        }
                        acc.email
                    };
                    let server_id_ok = if is_local {
                        true
                    } else {
                        (msg.uid > 0 && msg.uid_validity > 0)
                            || !resolve_gmail_id(mail_db, &msg).is_empty()
                    };
                    Ok((msg, is_local, label, server_id_ok))
                })?;
                if !source_labels.contains(&label) {
                    source_labels.push(label);
                }
                if let Err(code) = check_source(
                    &msg.account_id,
                    &dest_acc.id,
                    true,
                    is_local,
                    msg.is_draft,
                    server_id_ok,
                    false,
                ) {
                    return Err(OpError::new(
                        code,
                        "Source message does not support verified copy.",
                    ));
                }
                if let Some(prev) = &source_acc_id {
                    if prev != &msg.account_id {
                        return Err(OpError::new(
                            "copy_review",
                            "Copy messages from one source mailbox at a time.",
                        ));
                    }
                } else {
                    source_acc_id = Some(msg.account_id.clone());
                }
                let msg_len = msg.raw_bytes.as_ref().map_or(0, |b| b.len());
                if is_local && msg_len == 0 {
                    return Err(OpError::new(
                        "copy_rejected",
                        "Local message has empty raw MIME content and cannot be copied.",
                    ));
                }
                if msg_len > MAX_COPY_SINGLE_BYTES {
                    return Err(OpError::new(
                        "copy_limit",
                        "Message exceeds the 32 MiB cross-mailbox transfer limit.",
                    ));
                }
                total_bytes = total_bytes.saturating_add(msg_len);
                if total_bytes > MAX_COPY_BATCH_BYTES {
                    return Err(OpError::new(
                        "copy_review",
                        "Selected batch exceeds the 256 MiB transfer limit.",
                    ));
                }
                source_ids.push(msg.id);
            }
            let review_items: Vec<Item<'_>> = source_ids
                .iter()
                .map(|id| Item {
                    email_id: id,
                    account_id: source_acc_id.as_deref().unwrap_or(""),
                })
                .collect();
            validate_review(Transfer::Copy, &review_items, None)
                .map_err(|code| OpError::new(code, "Copy review parameters are invalid."))?;
            let review_id = next_id("crev");
            let created_secs = now_secs();
            let ticket = CopyReviewTicket {
                id: review_id.clone(),
                source_account_id: source_acc_id.unwrap_or_default(),
                dest_account_id: dest_acc.id.clone(),
                dest_folder_id: dest_folder.path.clone(),
                sources: source_ids.clone(),
                created_at_secs: created_secs,
            };
            review_store()
                .lock()
                .unwrap()
                .entry(profile_dir.to_path_buf())
                .or_default()
                .copy_reviews
                .insert(review_id.clone(), ticket);
            let expires_at = now_ms() + (REVIEW_TTL_SECS as i64) * 1000;
            Ok(json!({
                "reviewId": review_id,
                "accountId": dest_acc.id,
                "folderId": dest_folder.path,
                "sourceCount": source_ids.len(),
                "count": source_ids.len(),
                "sourceIds": source_ids,
                "destinationAccountId": dest_acc.id,
                "destinationFolderId": dest_folder.path,
                "sourceLabels": source_labels,
                "destinationLabel": format!("{} / {}", dest_acc.email, dest_folder.name),
                "notices": [],
                "expiresAt": expires_at,
                "maxMessages": MAX_COPY_COUNT,
                "maxBytes": MAX_COPY_SINGLE_BYTES,
                "maxTotalBytes": MAX_COPY_BATCH_BYTES,
            }))
        }
        "copy" => {
            let review_id = payload
                .get("reviewId")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("copy_review", "Review Copy before transferring."))?;
            let email_id = payload
                .get("emailId")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("copy_review", "Missing emailId."))?;
            let account_hint = payload.get("accountId").and_then(Value::as_str);
            let ticket = {
                let mut store = review_store().lock().unwrap();
                let reg = store.entry(profile_dir.to_path_buf()).or_default();
                let t = reg
                    .copy_reviews
                    .get(review_id)
                    .cloned()
                    .ok_or_else(|| OpError::new("copy_review", "Copy review expired."))?;
                if now_secs().saturating_sub(t.created_at_secs) > REVIEW_TTL_SECS
                    || !t.sources.iter().any(|s| s == email_id)
                {
                    return Err(OpError::new(
                        "copy_review",
                        "Copy review is no longer valid.",
                    ));
                }
                t
            };
            let (msg, is_local, src_gmail_id, src_acc, dest_acc, dest_expected_uv, dest_label_hint) =
                with_mail_read(profile_dir, |mail_db| {
                    let (msg, is_local) =
                        load_any_source_message(profile_dir, mail_db, email_id, account_hint)?;
                    if msg.account_id != ticket.source_account_id {
                        return Err(OpError::new(
                            "copy_conflict",
                            "Source mailbox changed after review.",
                        ));
                    }
                    let src_gmail_id = resolve_gmail_id(mail_db, &msg);
                    let src_acc = if is_local {
                        None
                    } else {
                        let acc = load_account(mail_db, &msg.account_id)?.ok_or_else(|| {
                            OpError::new("copy_review", "Source mailbox not found.")
                        })?;
                        if let Err(code) = check_copy_transport(&acc.mail_transport) {
                            return Err(OpError::new(
                                code,
                                "Source mailbox does not support verified copy.",
                            ));
                        }
                        Some(acc)
                    };
                    let dest_acc = load_account(mail_db, &ticket.dest_account_id)?.ok_or_else(
                        || OpError::new("copy_review", "Destination mailbox not found."),
                    )?;
                    if let Err(code) =
                        check_destination_with_transport(false, true, &dest_acc.mail_transport)
                    {
                        return Err(OpError::new(
                            code,
                            "Destination mailbox does not support verified copy.",
                        ));
                    }
                    let dest_folders = load_folders(mail_db, &dest_acc.id)?;
                    let dest_expected_uv = dest_folders
                        .iter()
                        .find(|f| f.path == ticket.dest_folder_id)
                        .map(|f| f.uid_validity)
                        .unwrap_or(0);
                    let dest_label_hint =
                        cached_gmail_dest_label_id(mail_db, &dest_acc.id, &ticket.dest_folder_id);
                    Ok((
                        msg,
                        is_local,
                        src_gmail_id,
                        src_acc,
                        dest_acc,
                        dest_expected_uv,
                        dest_label_hint,
                    ))
                })?;

            let overrides = active_loopback_overrides();
            let raw_bytes = if let Some(bytes) = msg.raw_bytes.clone().filter(|b| !b.is_empty()) {
                bytes
            } else if let Some(acc) = src_acc.as_ref() {
                fetch_source_raw_bytes(
                    profile_dir,
                    acc,
                    &msg,
                    &src_gmail_id,
                    &overrides,
                    read_secret,
                    transport,
                )?
            } else {
                return Err(OpError::new(
                    "copy_rejected",
                    "Local message has empty raw MIME content and cannot be copied.",
                ));
            };
            if raw_bytes.len() > MAX_COPY_SINGLE_BYTES {
                return Err(OpError::new(
                    "copy_limit",
                    "Original message exceeds the 32 MiB cross-mailbox limit.",
                ));
            }
            let raw_sha = sha256_hex(&raw_bytes);
            let source_key = sha256_hex(
                format!(
                    "{}:{}:{}:{}:{}",
                    msg.account_id, msg.folder_path, msg.uid, src_gmail_id, raw_sha
                )
                .as_bytes(),
            );
            let dest_key = sha256_hex(
                format!("{}:{}", ticket.dest_account_id, ticket.dest_folder_id).as_bytes(),
            );
            let copy_key = sha256_hex(format!("{source_key}:{dest_key}").as_bytes());
            let verify_existing =
                payload.get("verifyExisting").and_then(Value::as_bool) == Some(true);

            let existing: Option<(String, String, String, String)> = copy_db
                .query_row(
                    "SELECT id, phase, body, sha FROM mailbox_copies WHERE copy_key = ?1",
                    [&copy_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(|_| OpError::new("copy_recovery", "Copy recovery read failed."))?;
            let existing_phase = match existing.as_ref() {
                Some((_, p, b, sha)) => {
                    if sha256_hex(b.as_bytes()) != *sha {
                        return Err(OpError::new(
                            "copy_recovery",
                            "Copy receipt integrity check failed.",
                        ));
                    }
                    let phase = copy_phase_from_str(p).ok_or_else(|| {
                        OpError::new("copy_recovery", "Copy receipt phase is invalid.")
                    })?;
                    let body_val: Value = serde_json::from_str(b).map_err(|_| {
                        OpError::new("copy_recovery", "Copy receipt JSON is invalid.")
                    })?;
                    if !body_val.is_object() {
                        return Err(OpError::new(
                            "copy_recovery",
                            "Copy receipt JSON is invalid.",
                        ));
                    }
                    if body_val.get("phase").and_then(Value::as_str) != Some(p.as_str()) {
                        return Err(OpError::new(
                            "copy_recovery",
                            "Copy receipt phase mismatch.",
                        ));
                    }
                    Some(phase)
                }
                None => None,
            };

            let inflight_guard = InflightCopyGuard::try_acquire(&copy_db_path, &copy_key);
            // A leftover `Prepared` receipt when no copy for this `copy_key` is currently in flight
            // came from a preflight failure before any provider upload; treat it as `NotUploaded`.
            let effective_phase = match existing_phase {
                Some(CopyPhase::Prepared) if inflight_guard.is_some() => {
                    Some(CopyPhase::NotUploaded)
                }
                other => other,
            };

            match CopyPhase::action(effective_phase, verify_existing) {
                CopyAction::ReportUnknown => {
                    return Ok(json!({
                        "status": "unknown",
                        "receiptId": existing.as_ref().map(|e| e.0.as_str()).unwrap_or(""),
                        "phase": existing_phase.map(copy_phase_to_str).unwrap_or("unknown"),
                        "sourceRetained": true,
                        "destination": {
                            "accountId": ticket.dest_account_id,
                            "folderId": ticket.dest_folder_id,
                        },
                        "detail": "Destination copy state is ambiguous. Inspect the destination mailbox manually; Morrow will not re-upload.",
                    }));
                }
                CopyAction::VerifyExisting => {
                    let receipt_id = existing.as_ref().unwrap().0.clone();
                    let body_val: Value = serde_json::from_str(&existing.as_ref().unwrap().2)
                        .map_err(|_| OpError::new("copy_recovery", "Invalid copy receipt."))?;
                    return readback_and_verify_copy(
                        profile_dir,
                        dest_label_hint.as_deref(),
                        &copy_db,
                        &dest_acc,
                        &ticket.dest_folder_id,
                        &receipt_id,
                        body_val,
                        &raw_bytes,
                        &raw_sha,
                        msg.unread,
                        msg.starred,
                        read_secret,
                        transport,
                        None,
                        true,
                    );
                }
                CopyAction::Prepare => {
                    if inflight_guard.is_none() {
                        return Ok(json!({
                            "status": "unknown",
                            "receiptId": existing.as_ref().map(|e| e.0.as_str()).unwrap_or(""),
                            "phase": "prepared",
                            "sourceRetained": true,
                            "destination": {
                                "accountId": ticket.dest_account_id,
                                "folderId": ticket.dest_folder_id,
                            },
                            "detail": "A copy for this message and destination is already in progress.",
                        }));
                    }
                }
            }
            let _inflight_guard = inflight_guard;

            let receipt_id = existing
                .as_ref()
                .map(|e| e.0.clone())
                .unwrap_or_else(|| next_id("copy"));
            let ts = now_ms();
            let mut receipt_body = json!({
                "id": receipt_id,
                "copyKey": copy_key,
                "sourceKey": source_key,
                "destinationKey": dest_key,
                "phase": "prepared",
                "updatedAt": ts,
                "rawSha": raw_sha,
                "source": {
                    "accountId": msg.account_id,
                    "emailId": msg.id,
                    "folderPath": msg.folder_path,
                    "uid": msg.uid,
                    "uidValidity": msg.uid_validity,
                    "providerId": src_gmail_id,
                    "local": is_local,
                },
                "expected": {
                    "unread": msg.unread,
                    "starred": msg.starred,
                    "dateIso": msg.date_iso,
                },
                "destination": {
                    "accountId": ticket.dest_account_id,
                    "folderId": ticket.dest_folder_id,
                }
            });
            save_copy_receipt(
                &copy_db,
                &receipt_id,
                &copy_key,
                &source_key,
                &dest_key,
                CopyPhase::Prepared,
                ts,
                &receipt_body,
            )?;

            let mut use_mock_http = imap_uses_legacy_mock_http(&dest_acc, read_secret);

            if dest_acc.mail_transport == "gmail_api" {
                let mut dest_auth = GmailTransferAuth::open(
                    profile_dir,
                    &dest_acc.id,
                    true,
                    &overrides,
                    read_secret,
                )?;
                if gmail_uses_legacy_mock_endpoints(&dest_acc, &dest_auth.base) {
                    use_mock_http = true;
                } else {
                    let dest_label_id = resolve_gmail_dest_label_id(
                        dest_label_hint.as_deref(),
                        &ticket.dest_folder_id,
                        &mut dest_auth,
                    )
                    .ok_or_else(|| {
                        OpError::new(
                            "copy_rejected",
                            "Could not resolve destination Gmail label ID.",
                        )
                    })?;
                    let mut label_ids = vec![dest_label_id.clone()];
                    if msg.unread {
                        label_ids.push("UNREAD".to_string());
                    }
                    if msg.starred {
                        label_ids.push("STARRED".to_string());
                    }
                    let import_payload = json!({
                        "raw": base64_url_encode(&raw_bytes),
                        "labelIds": label_ids,
                    });
                    // Transition to Unknown immediately before network upload so pre-upload failures stay safely retryable.
                    save_copy_receipt(
                        &copy_db,
                        &receipt_id,
                        &copy_key,
                        &source_key,
                        &dest_key,
                        CopyPhase::Unknown,
                        now_ms(),
                        &receipt_body,
                    )?;
                    let up_res = dest_auth.request_with_limit(
                        "POST",
                        "/messages/import?internalDateSource=dateHeader",
                        Some(&import_payload),
                        MAX_PROVIDER_RESPONSE_BYTES,
                        HTTP_RAW_TRANSFER_TIMEOUT,
                    );
                    let import_rejected = up_res
                        .status
                        .is_some_and(|s| (400..500).contains(&s) && s != 408)
                        && up_res
                            .body
                            .as_ref()
                            .and_then(|b| b.get("operationIssued").and_then(Value::as_bool))
                            != Some(true);
                    if !up_res.status.is_some_and(|s| (200..300).contains(&s)) {
                        let next_phase = copy_failure(up_res.issued, Some(false), import_rejected);
                        save_copy_receipt(
                            &copy_db,
                            &receipt_id,
                            &copy_key,
                            &source_key,
                            &dest_key,
                            next_phase,
                            now_ms(),
                            &receipt_body,
                        )?;
                        if next_phase == CopyPhase::NotUploaded {
                            return Err(OpError::new(
                                "copy_rejected",
                                "Destination rejected the import before accepting a message.",
                            ));
                        }
                        return Ok(json!({
                            "status": "unknown",
                            "receiptId": receipt_id,
                            "phase": "unknown",
                            "sourceRetained": true,
                            "destination": {
                                "accountId": ticket.dest_account_id,
                                "folderId": ticket.dest_folder_id,
                            },
                            "detail": "Upload outcome could not be confirmed. Do not repeat without checking destination.",
                        }));
                    }
                    let uploaded = up_res.body.unwrap_or_else(|| json!({}));
                    let dest_msg_id = uploaded.get("id").and_then(Value::as_str).unwrap_or("");
                    receipt_body["destination"] = json!({
                        "accountId": ticket.dest_account_id,
                        "folderId": ticket.dest_folder_id,
                        "id": dest_msg_id,
                        "labelId": dest_label_id,
                    });
                }
            } else if dest_acc.mail_transport == "imap" && !use_mock_http {
                let mut client = ImapClient::connect_and_auth(&dest_acc, true, transport)?;
                if !client.has_cap("UIDPLUS") && !client.has_cap("IMAP4REV2") {
                    client.logout();
                    save_copy_receipt(
                        &copy_db,
                        &receipt_id,
                        &copy_key,
                        &source_key,
                        &dest_key,
                        CopyPhase::NotUploaded,
                        now_ms(),
                        &receipt_body,
                    )?;
                    return Err(OpError::new(
                        "copy_unsupported",
                        "Destination IMAP server does not support UIDPLUS or IMAP4rev2 APPENDUID.",
                    ));
                }
                if let Err(e) = client.select_folder(&ticket.dest_folder_id, dest_expected_uv, true) {
                    client.logout();
                    return Err(e);
                }
                // Transition to Unknown immediately before IMAP APPEND so auth/SELECT failures stay safely retryable.
                save_copy_receipt(
                    &copy_db,
                    &receipt_id,
                    &copy_key,
                    &source_key,
                    &dest_key,
                    CopyPhase::Unknown,
                    now_ms(),
                    &receipt_body,
                )?;
                let append_res = client.append_message(
                    &ticket.dest_folder_id,
                    &raw_bytes,
                    msg.unread,
                    msg.starred,
                );
                let (dest_uv, dest_uid) = match append_res {
                    Ok(pair) => pair,
                    Err(e) => {
                        client.logout();
                        let next_phase = if e.code == "copy_rejected" {
                            CopyPhase::NotUploaded
                        } else {
                            CopyPhase::Unknown
                        };
                        save_copy_receipt(
                            &copy_db,
                            &receipt_id,
                            &copy_key,
                            &source_key,
                            &dest_key,
                            next_phase,
                            now_ms(),
                            &receipt_body,
                        )?;
                        if next_phase == CopyPhase::NotUploaded {
                            return Err(e);
                        }
                        return Ok(json!({
                            "status": "unknown",
                            "receiptId": receipt_id,
                            "phase": "unknown",
                            "sourceRetained": true,
                            "destination": {
                                "accountId": ticket.dest_account_id,
                                "folderId": ticket.dest_folder_id,
                            },
                            "detail": e.message,
                        }));
                    }
                };
                receipt_body["destination"] = json!({
                    "accountId": ticket.dest_account_id,
                    "folderId": ticket.dest_folder_id,
                    "uid": dest_uid,
                    "uidValidity": dest_uv,
                });
                save_copy_receipt(
                    &copy_db,
                    &receipt_id,
                    &copy_key,
                    &source_key,
                    &dest_key,
                    CopyPhase::Unverified,
                    now_ms(),
                    &receipt_body,
                )?;
                let verify_res = verify_imap_readback(
                    &mut client,
                    &ticket.dest_folder_id,
                    dest_uv,
                    dest_uid,
                    &raw_sha,
                    msg.unread,
                    msg.starred,
                );
                client.logout();
                if let Err(detail) = verify_res {
                    save_copy_receipt(
                        &copy_db,
                        &receipt_id,
                        &copy_key,
                        &source_key,
                        &dest_key,
                        CopyPhase::Unknown,
                        now_ms(),
                        &receipt_body,
                    )?;
                    return Ok(json!({
                        "status": "unknown",
                        "receiptId": receipt_id,
                        "phase": "unknown",
                        "sourceRetained": true,
                        "destination": receipt_body["destination"],
                        "detail": detail,
                    }));
                }
                save_copy_receipt(
                    &copy_db,
                    &receipt_id,
                    &copy_key,
                    &source_key,
                    &dest_key,
                    CopyPhase::Verified,
                    now_ms(),
                    &receipt_body,
                )?;
                return Ok(json!({
                    "status": "copied",
                    "receiptId": receipt_id,
                    "phase": "verified",
                    "sourceRetained": true,
                    "destination": receipt_body["destination"],
                    "detail": "A complete destination copy was verified via IMAP APPENDUID and readback. The source message stayed in place.",
                }));
            } else if !use_mock_http {
                return Err(OpError::new(
                    "copy_unsupported",
                    "Destination mailbox does not support verified copy.",
                ));
            }

            if use_mock_http {
                let dest_secret = read_provider_secret(read_secret, &dest_acc.id, "")?;
                let dest_base = allowed_api_origin(
                    dest_secret
                        .api_base_url
                        .as_deref()
                        .unwrap_or("https://gmail.googleapis.com/gmail/v1"),
                )?;
                let dest_token = dest_secret.access_token.as_deref().unwrap_or("");
                let upload_payload = json!({
                    "folderId": ticket.dest_folder_id,
                    "rawText": String::from_utf8_lossy(&raw_bytes),
                    "rawSha": raw_sha,
                    "unread": msg.unread,
                    "starred": msg.starred,
                    "dateIso": msg.date_iso,
                });
                save_copy_receipt(
                    &copy_db,
                    &receipt_id,
                    &copy_key,
                    &source_key,
                    &dest_key,
                    CopyPhase::Unknown,
                    now_ms(),
                    &receipt_body,
                )?;
                let up_res = http_json(
                    "POST",
                    &format!("{dest_base}/importMessage"),
                    dest_token,
                    Some(&upload_payload),
                );
                let import_rejected = up_res.status.is_some_and(|s| (400..500).contains(&s))
                    && up_res
                        .body
                        .as_ref()
                        .and_then(|b| b.get("operationIssued").and_then(Value::as_bool))
                        == Some(false);
                if !up_res.status.is_some_and(|s| (200..300).contains(&s)) {
                    let next_phase = copy_failure(up_res.issued, Some(false), import_rejected);
                    save_copy_receipt(
                        &copy_db,
                        &receipt_id,
                        &copy_key,
                        &source_key,
                        &dest_key,
                        next_phase,
                        now_ms(),
                        &receipt_body,
                    )?;
                    if next_phase == CopyPhase::NotUploaded {
                        return Err(OpError::new(
                            "copy_rejected",
                            "Destination rejected the import before accepting a message.",
                        ));
                    }
                    return Ok(json!({
                        "status": "unknown",
                        "receiptId": receipt_id,
                        "phase": "unknown",
                        "sourceRetained": true,
                        "destination": {
                            "accountId": ticket.dest_account_id,
                            "folderId": ticket.dest_folder_id,
                        },
                        "detail": "Upload outcome could not be confirmed. Do not repeat without checking destination.",
                    }));
                }
                let mut uploaded_dest = up_res.body.unwrap_or_else(|| json!({}));
                uploaded_dest["accountId"] = json!(ticket.dest_account_id);
                uploaded_dest["folderId"] = json!(ticket.dest_folder_id);
                receipt_body["destination"] = uploaded_dest;
            }

            save_copy_receipt(
                &copy_db,
                &receipt_id,
                &copy_key,
                &source_key,
                &dest_key,
                CopyPhase::Unverified,
                now_ms(),
                &receipt_body,
            )?;

            readback_and_verify_copy(
                profile_dir,
                dest_label_hint.as_deref(),
                &copy_db,
                &dest_acc,
                &ticket.dest_folder_id,
                &receipt_id,
                receipt_body,
                &raw_bytes,
                &raw_sha,
                msg.unread,
                msg.starred,
                read_secret,
                transport,
                None,
                false,
            )
        }
        "cancelReview" => {
            if let Some(review_id) = payload.get("reviewId").and_then(Value::as_str) {
                if let Some(reg) = review_store().lock().unwrap().get_mut(profile_dir) {
                    reg.copy_reviews.remove(review_id);
                }
            }
            Ok(json!({ "cancelled": true }))
        }
        _ => Err(OpError::new(
            "copy_review",
            "Choose a supported mailbox Copy action.",
        )),
    }
}

fn verify_imap_readback(
    client: &mut ImapClient,
    dest_folder: &str,
    dest_uv: i64,
    dest_uid: i64,
    expected_sha: &str,
    expected_unread: bool,
    expected_starred: bool,
) -> Result<(), String> {
    if dest_uid <= 0 {
        return Err("Missing destination IMAP UID for readback.".to_string());
    }
    client
        .select_folder(dest_folder, dest_uv, false)
        .map_err(|e| e.message)?;
    let (fetched_raw, got_unread, got_starred) = client
        .fetch_raw(dest_uid, MAX_COPY_SINGLE_BYTES)
        .map_err(|e| e.message)?;
    if sha256_hex(&fetched_raw) != expected_sha {
        return Err("Destination IMAP readback bytes did not match original message.".to_string());
    }
    if got_unread != expected_unread || got_starred != expected_starred {
        return Err("Destination IMAP readback flags did not match original message.".to_string());
    }
    Ok(())
}

fn fetch_source_raw_bytes(
    profile_dir: &Path,
    src_acc: &AccountRow,
    msg: &MessageRow,
    src_gmail_id: &str,
    overrides: &TestLoopbackEndpoints,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    transport: &mut dyn CrossMailboxImapTransport,
) -> Result<Vec<u8>, OpError> {
    match src_acc.mail_transport.as_str() {
        "gmail_api" => {
            if src_gmail_id.is_empty() {
                return Err(OpError::new(
                    "copy_rejected",
                    "Gmail message identifier is missing; sync the folder first.",
                ));
            }
            let mut src_auth = GmailTransferAuth::open(
                profile_dir,
                &src_acc.id,
                false,
                overrides,
                read_secret,
            )?;
            let res = src_auth.request_with_limit(
                "GET",
                &format!(
                    "/messages/{}?format=raw",
                    percent_encode_segment(src_gmail_id)
                ),
                None,
                MAX_GMAIL_RAW_RESPONSE_BYTES,
                HTTP_RAW_TRANSFER_TIMEOUT,
            );
            if !res.status.is_some_and(|s| (200..300).contains(&s)) {
                return Err(OpError::new(
                    "copy_rejected",
                    "Could not download the original message from Gmail.",
                ));
            }
            let raw_b64 = res
                .body
                .as_ref()
                .and_then(|b| b.get("raw").and_then(Value::as_str))
                .ok_or_else(|| {
                    OpError::new("copy_rejected", "Gmail did not return raw MIME bytes.")
                })?;
            base64_url_decode(raw_b64)
        }
        "imap" => {
            let mut client = ImapClient::connect_and_auth(src_acc, false, transport)?;
            client.select_folder(&msg.folder_path, msg.uid_validity, false)?;
            let res = client.fetch_raw(msg.uid, MAX_COPY_SINGLE_BYTES);
            client.logout();
            res.map(|(bytes, _, _)| bytes)
        }
        _ => Err(OpError::new(
            "copy_unsupported",
            "Source mailbox does not support verified copy.",
        )),
    }
}

fn imap_uses_legacy_mock_http(
    account: &AccountRow,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> bool {
    account.mail_transport == "imap"
        && read_provider_secret(read_secret, &account.id, "")
            .ok()
            .and_then(|s| s.api_base_url)
            .is_some_and(|u| !u.trim().is_empty())
}

fn copy_source_matches(body: &Value, msg: &MessageRow, src_gmail_id: &str) -> bool {
    let source = &body["source"];
    let provider_matches = if !src_gmail_id.is_empty() {
        source["providerId"].as_str() == Some(src_gmail_id)
    } else {
        source
            .get("providerId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    };
    source["emailId"].as_str() == Some(msg.id.as_str())
        && source["accountId"].as_str() == Some(msg.account_id.as_str())
        && source["folderPath"].as_str() == Some(msg.folder_path.as_str())
        && source["uid"].as_i64() == Some(msg.uid)
        && source["uidValidity"].as_i64() == Some(msg.uid_validity)
        && provider_matches
}

fn copy_receipt_matches_move(
    body: &Value,
    copy_id: &str,
    dest_key: &str,
    dest_account_id: &str,
    dest_folder_id: &str,
    msg: &MessageRow,
    src_gmail_id: &str,
) -> bool {
    let raw_sha = body["rawSha"].as_str().unwrap_or("");
    if raw_sha.is_empty() {
        return false;
    }
    if body["id"].as_str() != Some(copy_id)
        || body["destinationKey"].as_str() != Some(dest_key)
        || body["destination"]["accountId"].as_str() != Some(dest_account_id)
        || body["destination"]["folderId"].as_str() != Some(dest_folder_id)
        || !copy_source_matches(body, msg, src_gmail_id)
    {
        return false;
    }
    let expected_source_key = sha256_hex(
        format!(
            "{}:{}:{}:{}:{}",
            msg.account_id, msg.folder_path, msg.uid, src_gmail_id, raw_sha
        )
        .as_bytes(),
    );
    let expected_copy_key = sha256_hex(format!("{expected_source_key}:{dest_key}").as_bytes());
    if body["sourceKey"].as_str() != Some(expected_source_key.as_str())
        || body["copyKey"].as_str() != Some(expected_copy_key.as_str())
    {
        return false;
    }
    if let Some(bytes) = msg.raw_bytes.as_ref().filter(|b| !b.is_empty()) {
        if sha256_hex(bytes) != raw_sha {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn readback_and_verify_copy(
    profile_dir: &Path,
    dest_label_hint: Option<&str>,
    copy_db: &Connection,
    dest_acc: &AccountRow,
    dest_folder_id: &str,
    receipt_id: &str,
    mut receipt_body: Value,
    expected_raw: &[u8],
    expected_sha: &str,
    expected_unread: bool,
    expected_starred: bool,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    transport: &mut dyn CrossMailboxImapTransport,
    source_for_raw: Option<(&AccountRow, &MessageRow, &str)>,
    is_reused: bool,
) -> Result<Value, OpError> {
    let copy_key = receipt_body["copyKey"].as_str().unwrap_or("").to_string();
    let source_key = receipt_body["sourceKey"].as_str().unwrap_or("").to_string();
    let dest_key = receipt_body["destinationKey"]
        .as_str()
        .unwrap_or("")
        .to_string();
    receipt_body["destination"]["accountId"] = json!(dest_acc.id);
    receipt_body["destination"]["folderId"] = json!(dest_folder_id);
    let overrides = active_loopback_overrides();

    let mark_unknown = |detail: &str| -> Result<Value, OpError> {
        save_copy_receipt(
            copy_db,
            receipt_id,
            &copy_key,
            &source_key,
            &dest_key,
            CopyPhase::Unknown,
            now_ms(),
            &receipt_body,
        )?;
        Ok(json!({
            "status": "unknown",
            "receiptId": receipt_id,
            "phase": "unknown",
            "sourceRetained": true,
            "destination": receipt_body["destination"],
            "detail": detail,
        }))
    };

    if dest_acc.mail_transport == "imap" && !imap_uses_legacy_mock_http(dest_acc, read_secret) {
        if expected_raw.is_empty() {
            if let Some((src_acc, src_msg, src_gmail_id)) = source_for_raw {
                let src_raw = fetch_source_raw_bytes(
                    profile_dir,
                    src_acc,
                    src_msg,
                    src_gmail_id,
                    &overrides,
                    read_secret,
                    transport,
                )?;
                if src_raw.len() > MAX_COPY_SINGLE_BYTES || sha256_hex(&src_raw) != expected_sha {
                    return Err(OpError::new(
                        "copy_unverified",
                        "Could not re-verify source message bytes against the copy receipt; destination copy and source were kept intact.",
                    ));
                }
            } else {
                return Err(OpError::new(
                    "copy_unverified",
                    "Original message bytes are unavailable to re-verify source message against the copy receipt; destination copy and source were kept intact.",
                ));
            }
        }
        let dest_uid = receipt_body["destination"]
            .get("uid")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if dest_uid <= 0 {
            return mark_unknown("Missing destination IMAP UID for readback.");
        }
        let dest_uv = receipt_body["destination"]["uidValidity"]
            .as_i64()
            .unwrap_or(0);
        let mut client = ImapClient::connect_and_auth(dest_acc, true, transport)?;
        let res = verify_imap_readback(
            &mut client,
            dest_folder_id,
            dest_uv,
            dest_uid,
            expected_sha,
            expected_unread,
            expected_starred,
        );
        client.logout();
        if let Err(detail) = res {
            return mark_unknown(&detail);
        }
    } else if dest_acc.mail_transport == "gmail_api" {
        let mut dest_auth = GmailTransferAuth::open(
            profile_dir,
            &dest_acc.id,
            true,
            &overrides,
            read_secret,
        )?;
        if gmail_uses_legacy_mock_endpoints(dest_acc, &dest_auth.base) {
            return verify_mock_http_readback(
                copy_db,
                receipt_id,
                receipt_body,
                expected_sha,
                expected_unread,
                expected_starred,
                &dest_auth.base,
                &dest_auth.token,
                is_reused,
            );
        }
        let dest_id = receipt_body["destination"]["id"]
            .as_str()
            .or_else(|| receipt_body["destination"]["messageId"].as_str())
            .unwrap_or("");
        if dest_id.is_empty() {
            return mark_unknown("Missing destination Gmail message ID.");
        }
        let enc_id = percent_encode_segment(dest_id);
        let raw_res = dest_auth.request_with_limit(
            "GET",
            &format!("/messages/{enc_id}?format=raw"),
            None,
            MAX_GMAIL_RAW_RESPONSE_BYTES,
            HTTP_RAW_TRANSFER_TIMEOUT,
        );
        let Some(raw_json) = raw_res
            .body
            .filter(|_| raw_res.status.is_some_and(|s| (200..300).contains(&s)))
        else {
            return mark_unknown("Could not read back copied Gmail raw message.");
        };
        if raw_json.get("id").and_then(Value::as_str) != Some(dest_id) {
            return mark_unknown("Gmail readback message ID did not match imported ID.");
        }
        let fetched_b64 = raw_json.get("raw").and_then(Value::as_str).unwrap_or("");
        let Ok(fetched_raw) = base64_url_decode(fetched_b64) else {
            return mark_unknown("Gmail readback returned invalid raw bytes.");
        };
        let refetched_src_raw: Vec<u8>;
        let effective_expected_raw: &[u8] = if !expected_raw.is_empty()
            || sha256_hex(&fetched_raw) == expected_sha
        {
            expected_raw
        } else if let Some((src_acc, src_msg, src_gmail_id)) = source_for_raw {
            // Production mail.sqlite omits raw_mime: re-fetch from source before header comparison
            // instead of feeding empty bytes into readback_gmail_raw_matches and poisoning receipt.
            let src_raw = fetch_source_raw_bytes(
                profile_dir,
                src_acc,
                src_msg,
                src_gmail_id,
                &overrides,
                read_secret,
                transport,
            )?;
            if src_raw.len() > MAX_COPY_SINGLE_BYTES || sha256_hex(&src_raw) != expected_sha {
                return Err(OpError::new(
                    "copy_unverified",
                    "Could not re-verify source message bytes against the copy receipt; destination copy and source were kept intact.",
                ));
            }
            refetched_src_raw = src_raw;
            &refetched_src_raw
        } else {
            return Err(OpError::new(
                "copy_unverified",
                "Original message bytes are unavailable to re-verify Gmail destination headers; destination copy and source were kept intact.",
            ));
        };
        if !readback_gmail_raw_matches(effective_expected_raw, expected_sha, &fetched_raw) {
            return mark_unknown(
                "Gmail destination readback did not preserve original headers or body.",
            );
        }

        let meta_res = dest_auth.request(
            "GET",
            &format!("/messages/{enc_id}?format=metadata"),
            None,
        );
        let Some(meta_json) = meta_res
            .body
            .filter(|_| meta_res.status.is_some_and(|s| (200..300).contains(&s)))
        else {
            return mark_unknown("Could not read back copied Gmail metadata.");
        };
        let labels: Vec<&str> = meta_json
            .get("labelIds")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let expected_label = receipt_body["destination"]["labelId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                resolve_gmail_dest_label_id(dest_label_hint, dest_folder_id, &mut dest_auth)
            });
        let Some(expected_label) = expected_label else {
            return mark_unknown(
                "Could not resolve expected destination Gmail label ID for readback verification.",
            );
        };
        let has_dest_label = labels.contains(&expected_label.as_str());
        let got_unread = labels.contains(&"UNREAD");
        let got_starred = labels.contains(&"STARRED");
        let is_trashed = labels.contains(&"TRASH");
        if !has_dest_label
            || got_unread != expected_unread
            || got_starred != expected_starred
            || is_trashed
        {
            return mark_unknown("Gmail destination labels or read/star flags did not match.");
        }
    } else if imap_uses_legacy_mock_http(dest_acc, read_secret) {
        let dest_secret = read_provider_secret(read_secret, &dest_acc.id, "")?;
        let dest_base = allowed_api_origin(
            dest_secret
                .api_base_url
                .as_deref()
                .unwrap_or("https://gmail.googleapis.com/gmail/v1"),
        )?;
        let dest_token = dest_secret.access_token.as_deref().unwrap_or("");
        return verify_mock_http_readback(
            copy_db,
            receipt_id,
            receipt_body,
            expected_sha,
            expected_unread,
            expected_starred,
            dest_base,
            dest_token,
            is_reused,
        );
    } else {
        return Err(OpError::new(
            "copy_unsupported",
            "Destination mailbox does not support verified copy.",
        ));
    }

    save_copy_receipt(
        copy_db,
        receipt_id,
        &copy_key,
        &source_key,
        &dest_key,
        CopyPhase::Verified,
        now_ms(),
        &receipt_body,
    )?;
    Ok(json!({
        "status": if is_reused { "reused" } else { "copied" },
        "receiptId": receipt_id,
        "phase": "verified",
        "sourceRetained": true,
        "destination": receipt_body["destination"],
        "detail": "A complete destination copy was verified. The source message stayed in place.",
    }))
}

#[allow(clippy::too_many_arguments)]
fn verify_mock_http_readback(
    copy_db: &Connection,
    receipt_id: &str,
    receipt_body: Value,
    expected_sha: &str,
    expected_unread: bool,
    expected_starred: bool,
    dest_base: &str,
    dest_token: &str,
    is_reused: bool,
) -> Result<Value, OpError> {
    let dest_id = receipt_body["destination"]["id"]
        .as_str()
        .or_else(|| receipt_body["destination"]["messageId"].as_str())
        .unwrap_or("");
    let copy_key = receipt_body["copyKey"].as_str().unwrap_or("").to_string();
    let source_key = receipt_body["sourceKey"].as_str().unwrap_or("").to_string();
    let dest_key = receipt_body["destinationKey"]
        .as_str()
        .unwrap_or("")
        .to_string();

    if dest_id.is_empty() {
        save_copy_receipt(
            copy_db,
            receipt_id,
            &copy_key,
            &source_key,
            &dest_key,
            CopyPhase::Unknown,
            now_ms(),
            &receipt_body,
        )?;
        return Ok(json!({
            "status": "unknown",
            "receiptId": receipt_id,
            "phase": "unknown",
            "sourceRetained": true,
            "destination": receipt_body["destination"],
        }));
    }
    let read_res = http_json(
        "GET",
        &format!("{dest_base}/messages/{}", percent_encode_segment(dest_id)),
        dest_token,
        None,
    );
    let Some(saved) = read_res
        .body
        .filter(|_| read_res.status.is_some_and(|s| (200..300).contains(&s)))
    else {
        save_copy_receipt(
            copy_db,
            receipt_id,
            &copy_key,
            &source_key,
            &dest_key,
            CopyPhase::Unknown,
            now_ms(),
            &receipt_body,
        )?;
        return Ok(json!({
            "status": "unknown",
            "receiptId": receipt_id,
            "phase": "unknown",
            "sourceRetained": true,
            "destination": receipt_body["destination"],
        }));
    };

    let saved_sha = saved
        .get("rawText")
        .and_then(Value::as_str)
        .map(|s| sha256_hex(s.as_bytes()))
        .or_else(|| {
            saved
                .get("rawSha")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_default();
    let saved_unread = saved.get("unread").and_then(Value::as_bool);
    let saved_starred = saved.get("starred").and_then(Value::as_bool);
    if saved_sha != expected_sha
        || saved_unread != Some(expected_unread)
        || saved_starred != Some(expected_starred)
    {
        save_copy_receipt(
            copy_db,
            receipt_id,
            &copy_key,
            &source_key,
            &dest_key,
            CopyPhase::Unknown,
            now_ms(),
            &receipt_body,
        )?;
        return Ok(json!({
            "status": "unknown",
            "receiptId": receipt_id,
            "phase": "unknown",
            "sourceRetained": true,
            "destination": receipt_body["destination"],
            "detail": "Destination readback did not match original bytes or flags.",
        }));
    }

    save_copy_receipt(
        copy_db,
        receipt_id,
        &copy_key,
        &source_key,
        &dest_key,
        CopyPhase::Verified,
        now_ms(),
        &receipt_body,
    )?;
    Ok(json!({
        "status": if is_reused { "reused" } else { "copied" },
        "receiptId": receipt_id,
        "phase": "verified",
        "sourceRetained": true,
        "destination": receipt_body["destination"],
        "detail": "A complete destination copy was verified. The source message stayed in place.",
    }))
}

#[allow(clippy::too_many_arguments)]
fn save_copy_receipt(
    copy_db: &Connection,
    receipt_id: &str,
    copy_key: &str,
    source_key: &str,
    dest_key: &str,
    phase: CopyPhase,
    updated_at: i64,
    body_val: &Value,
) -> Result<(), OpError> {
    let mut updated = body_val.clone();
    updated["phase"] = json!(copy_phase_to_str(phase));
    updated["updatedAt"] = json!(updated_at);
    let enc = updated.to_string();
    let sha = sha256_hex(enc.as_bytes());
    copy_db
        .execute(
            "INSERT OR REPLACE INTO mailbox_copies (id, copy_key, source_key, destination_key, phase, updated_at, body, sha)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                receipt_id,
                copy_key,
                source_key,
                dest_key,
                copy_phase_to_str(phase),
                updated_at,
                enc,
                sha,
            ],
        )
        .map_err(|_| OpError::new("copy_recovery", "Could not persist copy receipt."))?;
    Ok(())
}

fn evaluate_move_capabilities(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    transport: &mut dyn CrossMailboxImapTransport,
) -> Value {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if items.is_empty() {
        return json!({
            "moveEnabled": false,
            "sourceBackend": "",
            "sourceGmailOnly": false,
            "moveReason": "Select at least one message to check Move support.",
        });
    }
    struct MoveCapCheck {
        kind: &'static str,
        src_acc: AccountRow,
        folder_path: String,
        folders: Vec<FolderRow>,
    }
    let loaded = with_mail_read(profile_dir, |mail_db| {
        let mut backend_kind = "";
        let mut checks = Vec::with_capacity(items.len());
        for item in items {
            let email_id = item
                .get("emailId")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let acc_hint = item.get("accountId").and_then(Value::as_str);
            let Ok((msg, is_local)) =
                load_any_source_message(profile_dir, mail_db, email_id, acc_hint)
            else {
                return Ok(Err(json!({
                    "moveEnabled": false,
                    "sourceBackend": "",
                    "sourceGmailOnly": false,
                    "moveReason": "Source message is unavailable for Move.",
                })));
            };
            if is_local || msg.is_draft {
                return Ok(Err(json!({
                    "moveEnabled": false,
                    "sourceBackend": "",
                    "sourceGmailOnly": false,
                    "moveReason": "Local Folders and draft sources cannot use connected Move. Copy remains available.",
                })));
            }
            let Ok(Some(src_acc)) = load_account(mail_db, &msg.account_id) else {
                return Ok(Err(json!({
                    "moveEnabled": false,
                    "sourceBackend": "",
                    "sourceGmailOnly": false,
                    "moveReason": "Source mailbox is not connected.",
                })));
            };
            let Ok(kind) = check_remote_move_source(
                false,
                &src_acc.profile,
                &src_acc.auth_kind,
                &src_acc.mail_transport,
            ) else {
                return Ok(Err(json!({
                    "moveEnabled": false,
                    "sourceBackend": src_acc.mail_transport,
                    "sourceGmailOnly": false,
                    "moveReason": "This source mailbox transport does not support connected Move. Copy remains available.",
                })));
            };
            if backend_kind.is_empty() {
                backend_kind = kind;
            }
            let folders = load_folders(mail_db, &src_acc.id).unwrap_or_default();
            checks.push(MoveCapCheck {
                kind,
                src_acc,
                folder_path: msg.folder_path,
                folders,
            });
        }
        Ok(Ok((backend_kind, checks)))
    });
    let (backend_kind, checks) = match loaded {
        Ok(Ok(pair)) => pair,
        Ok(Err(early)) => return early,
        Err(_) => {
            return json!({
                "moveEnabled": false,
                "sourceBackend": "",
                "sourceGmailOnly": false,
                "moveReason": "Source message is unavailable for Move.",
            });
        }
    };

    let mut imap_accounts_checked: HashSet<String> = HashSet::new();
    for check in checks {
        if check.kind == "gmail_api" {
            let src_folder = check.folders.iter().find(|f| f.path == check.folder_path);
            let wk = src_folder.map(|f| f.well_known.as_str()).unwrap_or("");
            let pid = src_folder.map(|f| f.provider_id.as_str()).unwrap_or("");
            if is_gmail_non_removable_folder(&check.folder_path, wk, pid) {
                return json!({
                    "moveEnabled": false,
                    "sourceBackend": "gmail_api",
                    "sourceGmailOnly": false,
                    "moveReason": "This Gmail view has no single removable label (All Mail / Sent / Drafts / Trash / Spam). Open a specific label or Inbox to move, or choose Copy.",
                });
            }
            if let Err(e) = read_provider_secret(read_secret, &check.src_acc.id, "google")
                .and_then(|sec| check_google_secret_binding(profile_dir, &sec))
            {
                return json!({
                    "moveEnabled": false,
                    "sourceBackend": "gmail_api",
                    "sourceGmailOnly": false,
                    "moveReason": e.message,
                });
            }
        } else {
            let has_trash = check.folders.iter().any(|f| {
                matches!(
                    f.well_known.to_ascii_lowercase().as_str(),
                    "deleteditems" | "trash"
                ) && f.path != check.folder_path
            });
            if !has_trash {
                return json!({
                    "moveEnabled": false,
                    "sourceBackend": "imap",
                    "sourceGmailOnly": false,
                    "moveReason": "No separate Trash folder is available for this IMAP mailbox. Copy remains available.",
                });
            }
            if imap_accounts_checked.insert(check.src_acc.id.clone()) {
                match ImapClient::connect_and_auth(&check.src_acc, false, transport) {
                    Ok(client) => {
                        let has_move = client.has_cap("MOVE");
                        client.logout();
                        if !has_move {
                            return json!({
                                "moveEnabled": false,
                                "sourceBackend": "imap",
                                "sourceGmailOnly": false,
                                "moveReason": "IMAP server does not support RFC 6851 MOVE. Copy remains available without EXPUNGE.",
                            });
                        }
                    }
                    Err(e) => {
                        return json!({
                            "moveEnabled": false,
                            "sourceBackend": "imap",
                            "sourceGmailOnly": false,
                            "moveReason": e.message,
                        });
                    }
                }
            }
        }
    }

    json!({
        "enabled": true,
        "moveEnabled": true,
        "sourceBackend": backend_kind,
        "sourceGmailOnly": false,
        "moveReason": "",
    })
}

fn update_mail_sqlite_after_gmail_unlabel(
    profile_dir: &Path,
    account_id: &str,
    email_id: &str,
    folder_path: &str,
    provider_id: &str,
    removed_label: &str,
) -> (bool, Vec<String>) {
    let acc_id = account_id.to_owned();
    let email_id = email_id.to_owned();
    let folder_path_w = folder_path.to_owned();
    let provider_id = provider_id.to_owned();
    let removed_label = removed_label.to_owned();
    with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return Ok((false, Vec::new()));
        };
        if tx
            .execute(
                "DELETE FROM messages WHERE id = ?1 AND account_id = ?2 AND folder_path = ?3",
                params![email_id, acc_id, folder_path_w],
            )
            .is_err()
        {
            return Ok((false, Vec::new()));
        }
        if table_exists(&tx, "gmail_messages") && !provider_id.is_empty() {
            let existing_labels: Option<String> = tx
                .query_row(
                    "SELECT labels_json FROM gmail_messages WHERE account_id = ?1 AND provider_id = ?2 LIMIT 1",
                    params![acc_id, provider_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if let Some(raw_labels) = existing_labels {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw_labels) {
                    let filtered: Vec<Value> = arr
                        .into_iter()
                        .filter(|v| v.as_str() != Some(removed_label.as_str()))
                        .collect();
                    if let Ok(updated_json) = serde_json::to_string(&filtered) {
                        if tx
                            .execute(
                                "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
                                params![updated_json, acc_id, provider_id],
                            )
                            .is_err()
                        {
                            return Ok((false, Vec::new()));
                        }
                    }
                }
            }
        }
        recompute_folder_counts(&tx, &acc_id, &[folder_path_w.as_str()]);
        if tx.commit().is_err() {
            return Ok((false, Vec::new()));
        }
        Ok((true, vec![folder_path_w]))
    })
    .unwrap_or((false, Vec::new()))
}

fn update_mail_sqlite_after_imap_move(
    profile_dir: &Path,
    account_id: &str,
    email_id: &str,
    source_folder: &str,
    trash_folder: &str,
) -> bool {
    let acc_id = account_id.to_owned();
    let email_id = email_id.to_owned();
    let source_folder = source_folder.to_owned();
    let trash_folder = trash_folder.to_owned();
    with_mail_write(profile_dir, WritePriority::Foreground, move |conn| {
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return Ok(false);
        };
        if tx
            .execute(
                "DELETE FROM messages WHERE id = ?1 AND account_id = ?2 AND folder_path = ?3",
                params![email_id, acc_id, source_folder],
            )
            .is_err()
        {
            return Ok(false);
        }
        if table_exists(&tx, "folders") {
            let fcols: HashSet<String> = table_column_names(&tx, "folders").into_iter().collect();
            let mut fsets = Vec::new();
            if fcols.contains("uid_cursor") {
                fsets.push("uid_cursor = 0");
            }
            if fcols.contains("synced_at") {
                fsets.push("synced_at = NULL");
            }
            if fcols.contains("initial_sync_done") {
                fsets.push("initial_sync_done = 0");
            }
            if !fsets.is_empty() {
                let resync_sql = format!(
                    "UPDATE folders SET {} WHERE account_id = ?1 AND path = ?2",
                    fsets.join(", ")
                );
                if tx
                    .execute(&resync_sql, params![acc_id, trash_folder])
                    .is_err()
                {
                    return Ok(false);
                }
            }
        }
        recompute_folder_counts(&tx, &acc_id, &[source_folder.as_str(), trash_folder.as_str()]);
        Ok(tx.commit().is_ok())
    })
    .unwrap_or(false)
}

pub fn handle_cross_mailbox_move(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, OpError> {
    let mut plaintext = PlaintextImapTransport { read_secret };
    handle_cross_mailbox_move_with_transport(
        profile_dir,
        payload,
        read_secret,
        emit,
        &mut plaintext,
    )
}

pub fn handle_cross_mailbox_move_with_transport(
    profile_dir: &Path,
    payload: &Value,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    emit: &mut dyn FnMut(&str, Value),
    transport: &mut dyn CrossMailboxImapTransport,
) -> Result<Value, OpError> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let copy_db_path = profile_dir.join("copy-recovery.sqlite");
    let copy_db = open_copy_journal(&copy_db_path)?;
    let move_db_path = profile_dir.join("move-recovery.sqlite");
    let move_db = open_move_journal(&move_db_path)?;
    ensure_copy_journal_recovered(&copy_db_path, &copy_db)?;
    ensure_move_journal_recovered(&move_db_path, &move_db)?;

    match action {
        "capabilities" => Ok(evaluate_move_capabilities(
            profile_dir,
            payload,
            read_secret,
            transport,
        )),
        "review" => {
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .ok_or_else(|| OpError::new("move_review", "Select at least one message."))?;
            if items.is_empty() || items.len() > MAX_COPY_COUNT {
                return Err(OpError::new(
                    "move_limit",
                    "Select between 1 and 50 messages to move.",
                ));
            }
            let dest_acc_id = payload
                .get("destinationAccountId")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("move_review", "Choose a destination mailbox."))?;
            if let Some(owner_acc) = payload
                .get("destinationOwner")
                .and_then(|o| o.get("accountId"))
                .and_then(Value::as_str)
            {
                if owner_acc != dest_acc_id {
                    return Err(OpError::new(
                        "move_conflict",
                        "Destination mailbox ownership changed.",
                    ));
                }
            }
            let dest_folder_id = payload
                .get("folderId")
                .or_else(|| payload.get("destinationFolderId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| OpError::new("move_review", "Choose a destination folder."))?;
            let (dest_acc, dest_folders) = with_mail_read(profile_dir, |mail_db| {
                let dest_acc = load_account(mail_db, dest_acc_id)?
                    .ok_or_else(|| OpError::new("move_review", "Destination mailbox not found."))?;
                let dest_folders = load_folders(mail_db, &dest_acc.id)?;
                Ok((dest_acc, dest_folders))
            })?;
            if let Err(code) =
                check_destination_with_transport(false, true, &dest_acc.mail_transport)
            {
                return Err(OpError::new(
                    code,
                    "Destination mailbox does not support verified cross-mailbox transfer.",
                ));
            }
            let dest_folder = dest_folders
                .iter()
                .find(|f| {
                    f.path == dest_folder_id
                        || (!f.provider_id.is_empty() && f.provider_id == dest_folder_id)
                })
                .ok_or_else(|| {
                    OpError::new(
                        "move_conflict",
                        "Destination folder is no longer available.",
                    )
                })?;
            let dest_backend = if dest_acc.mail_transport == "gmail_api" {
                Backend::Gmail
            } else {
                Backend::Imap
            };
            let perm_reason =
                destination_permission(&folder_model_for_dest(dest_folder), dest_backend);
            if !perm_reason.is_empty() {
                return Err(OpError::new("move_unsupported", perm_reason));
            }
            let resolved_dest_folder_id = &dest_folder.path;
            let dest_folder_name = &dest_folder.name;

            let mut ids = Vec::with_capacity(items.len());
            let mut entries = Vec::with_capacity(items.len());
            let mut source_acc_id: Option<String> = None;
            let mut source_labels = Vec::<String>::new();
            let dest_key =
                sha256_hex(format!("{}:{}", dest_acc.id, resolved_dest_folder_id).as_bytes());

            for item in items {
                let email_id = item
                    .get("emailId")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| OpError::new("move_review", "Invalid item."))?;
                let account_hint = item.get("accountId").and_then(Value::as_str);
                let (msg, src_acc, _kind, resolved_src_gid) =
                    with_mail_read(profile_dir, |mail_db| {
                        let (msg, is_local) = load_any_source_message(
                            profile_dir,
                            mail_db,
                            email_id,
                            account_hint,
                        )?;
                        validate_context_owners(payload, &msg, is_local)?;
                        if is_local || msg.is_draft {
                            return Err(OpError::new(
                                "move_unsupported",
                                "Local Folders and draft sources cannot use connected Move.",
                            ));
                        }
                        let src_acc = load_account(mail_db, &msg.account_id)?
                            .ok_or_else(|| OpError::new("move_review", "Source account not found."))?;
                        if src_acc.id == dest_acc.id {
                            return Err(OpError::new(
                                "move_unsupported",
                                "Source and destination cannot be the same mailbox.",
                            ));
                        }
                        let kind = check_remote_move_source(
                            false,
                            &src_acc.profile,
                            &src_acc.auth_kind,
                            &src_acc.mail_transport,
                        )
                        .map_err(|code| {
                            OpError::new(
                                code,
                                "Source mailbox transport does not support connected Move.",
                            )
                        })?;
                        if kind == "gmail_api" {
                            let folders = load_folders(mail_db, &src_acc.id).unwrap_or_default();
                            let src_folder = folders.iter().find(|f| f.path == msg.folder_path);
                            let wk = src_folder.map(|f| f.well_known.as_str()).unwrap_or("");
                            let pid = src_folder.map(|f| f.provider_id.as_str()).unwrap_or("");
                            if is_gmail_non_removable_folder(&msg.folder_path, wk, pid) {
                                return Err(OpError::new(
                                    "move_unsupported",
                                    "This Gmail view has no single removable label (All Mail / Sent / Drafts / Trash / Spam); Move is disabled.",
                                ));
                            }
                        }
                        let resolved_src_gid = resolve_gmail_id(mail_db, &msg);
                        Ok((msg, src_acc, kind, resolved_src_gid))
                    })?;
                if !source_labels.contains(&src_acc.email) {
                    source_labels.push(src_acc.email.clone());
                }
                if let Some(prev) = &source_acc_id {
                    if prev != &src_acc.id {
                        return Err(OpError::new(
                            "move_review",
                            "Move messages from one source mailbox at a time.",
                        ));
                    }
                } else {
                    source_acc_id = Some(src_acc.id);
                }
                let mut copy_receipt_id = String::new();
                if let Some(raw) = msg.raw_bytes.as_ref().filter(|b| !b.is_empty()) {
                    let raw_sha = sha256_hex(raw);
                    let src_key = sha256_hex(
                        format!(
                            "{}:{}:{}:{}:{}",
                            msg.account_id,
                            msg.folder_path,
                            msg.uid,
                            resolved_src_gid,
                            raw_sha
                        )
                        .as_bytes(),
                    );
                    let ckey = sha256_hex(format!("{src_key}:{dest_key}").as_bytes());
                    if let Ok(Some(cid)) = copy_db
                        .query_row(
                            "SELECT id FROM mailbox_copies WHERE copy_key = ?1 AND phase = 'verified'",
                            [&ckey],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()
                    {
                        copy_receipt_id = cid;
                    }
                } else if let Ok(mut stmt) = copy_db.prepare(
                    "SELECT id, body, sha FROM mailbox_copies WHERE destination_key = ?1 AND phase = 'verified' ORDER BY updated_at DESC",
                ) {
                    if let Ok(rows) = stmt.query_map([&dest_key], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    }) {
                        for (cid, body_raw, sha) in rows.flatten() {
                            if sha256_hex(body_raw.as_bytes()) != sha {
                                continue;
                            }
                            if let Ok(bv) = serde_json::from_str::<Value>(&body_raw) {
                                if copy_receipt_matches_move(
                                    &bv,
                                    &cid,
                                    &dest_key,
                                    &dest_acc.id,
                                    resolved_dest_folder_id,
                                    &msg,
                                    &resolved_src_gid,
                                ) {
                                    copy_receipt_id = cid;
                                    break;
                                }
                            }
                        }
                    }
                }
                entries.push(json!({
                    "accountId": msg.account_id,
                    "emailId": msg.id,
                    "copyReceiptId": copy_receipt_id,
                }));
                ids.push(msg.id);
            }
            let review_id = next_id("mrev");
            let ticket = MoveReviewTicket {
                id: review_id.clone(),
                source_account_id: source_acc_id.unwrap_or_default(),
                dest_account_id: dest_acc.id.clone(),
                dest_folder_id: resolved_dest_folder_id.clone(),
                sources: ids.clone(),
                created_at_secs: now_secs(),
            };
            review_store()
                .lock()
                .unwrap()
                .entry(profile_dir.to_path_buf())
                .or_default()
                .move_reviews
                .insert(review_id.clone(), ticket);
            let expires_at = now_ms() + (REVIEW_TTL_SECS as i64) * 1000;
            Ok(json!({
                "reviewId": review_id,
                "accountId": dest_acc.id,
                "folderId": resolved_dest_folder_id,
                "sourceCount": ids.len(),
                "count": ids.len(),
                "sourceIds": ids,
                "entries": entries,
                "sourceLabels": source_labels,
                "destinationLabel": format!("{} / {}", dest_acc.email, dest_folder_name),
                "notices": [],
                "expiresAt": expires_at,
            }))
        }
        "move" => {
            if payload.get("confirmed").and_then(Value::as_bool) != Some(true) {
                return Err(OpError::new(
                    "move_review",
                    "Confirm the Move review before source removal.",
                ));
            }
            let review_id = payload
                .get("reviewId")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("move_review", "Review Move first."))?;
            let email_id = payload
                .get("emailId")
                .and_then(Value::as_str)
                .ok_or_else(|| OpError::new("move_review", "Missing emailId."))?;
            let ticket = review_store()
                .lock()
                .unwrap()
                .entry(profile_dir.to_path_buf())
                .or_default()
                .move_reviews
                .get(review_id)
                .cloned()
                .ok_or_else(|| OpError::new("move_review", "Move review expired or unknown."))?;
            if now_secs().saturating_sub(ticket.created_at_secs) > REVIEW_TTL_SECS
                || !ticket.sources.contains(&email_id.to_string())
            {
                return Err(OpError::new(
                    "move_review",
                    "This exact source is outside the Move review.",
                ));
            }

            let (msg, src_acc, dest_acc, src_gmail_id, src_folders, dest_label_hint) =
                with_mail_read(profile_dir, |mail_db| {
                    let msg = load_message(mail_db, email_id)?.ok_or_else(|| {
                        OpError::new("move_review", "Source message no longer exists.")
                    })?;
                    if msg.account_id != ticket.source_account_id {
                        return Err(OpError::new(
                            "move_conflict",
                            "Source mailbox changed after review.",
                        ));
                    }
                    if let Some(hint) = payload.get("accountId").and_then(Value::as_str) {
                        if hint != msg.account_id {
                            return Err(OpError::new(
                                "move_review",
                                "Source mailbox changed after review.",
                            ));
                        }
                    }
                    let src_acc = load_account(mail_db, &msg.account_id)?
                        .ok_or_else(|| OpError::new("move_review", "Source account not found."))?;
                    let dest_acc = load_account(mail_db, &ticket.dest_account_id)?.ok_or_else(
                        || OpError::new("move_review", "Destination account not found."),
                    )?;
                    let src_gmail_id = resolve_gmail_id(mail_db, &msg);
                    let src_folders = load_folders(mail_db, &src_acc.id)?;
                    let dest_label_hint =
                        cached_gmail_dest_label_id(mail_db, &dest_acc.id, &ticket.dest_folder_id);
                    Ok((
                        msg,
                        src_acc,
                        dest_acc,
                        src_gmail_id,
                        src_folders,
                        dest_label_hint,
                    ))
                })?;
            let dest_key = sha256_hex(
                format!("{}:{}", ticket.dest_account_id, ticket.dest_folder_id).as_bytes(),
            );
            let overrides = active_loopback_overrides();

            // Locate verified Copy receipt (using exact raw_sha if present in DB, or matching source tuple).
            let (copy_id, copy_phase_str, copy_body_raw, copy_sha) =
                if let Some(bytes) = msg.raw_bytes.as_ref().filter(|b| !b.is_empty()) {
                    let rsha = sha256_hex(bytes);
                    let skey = sha256_hex(
                        format!(
                            "{}:{}:{}:{}:{}",
                            msg.account_id,
                            msg.folder_path,
                            msg.uid,
                            src_gmail_id,
                            rsha
                        )
                        .as_bytes(),
                    );
                    let ckey = sha256_hex(format!("{skey}:{dest_key}").as_bytes());
                    copy_db
                        .query_row(
                            "SELECT id, phase, body, sha FROM mailbox_copies WHERE copy_key = ?1",
                            [&ckey],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()
                        .map_err(|_| OpError::new("copy_recovery", "Copy recovery read failed."))?
                } else {
                    let mut stmt = copy_db
                        .prepare("SELECT id, phase, body, sha FROM mailbox_copies WHERE destination_key = ?1 ORDER BY updated_at DESC")
                        .map_err(|_| OpError::new("copy_recovery", "Copy recovery read failed."))?;
                    let rows = stmt
                        .query_map([&dest_key], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        })
                        .map_err(|_| OpError::new("copy_recovery", "Copy recovery read failed."))?;
                    let mut matched = None;
                    for row in rows.flatten() {
                        if sha256_hex(row.2.as_bytes()) != row.3 {
                            continue;
                        }
                        if let Ok(bv) = serde_json::from_str::<Value>(&row.2) {
                            if copy_receipt_matches_move(
                                &bv,
                                &row.0,
                                &dest_key,
                                &ticket.dest_account_id,
                                &ticket.dest_folder_id,
                                &msg,
                                &src_gmail_id,
                            ) {
                                matched = Some(row);
                                break;
                            }
                        }
                    }
                    matched
                }
                .ok_or_else(|| {
                    OpError::new(
                        "copy_unverified",
                        "Complete and verify Copy for this exact source and destination before removing the source. No source was removed.",
                    )
                })?;

            if sha256_hex(copy_body_raw.as_bytes()) != copy_sha {
                return Err(OpError::new(
                    "copy_recovery",
                    "Copy receipt integrity error.",
                ));
            }
            let copy_body: Value = serde_json::from_str(&copy_body_raw)
                .map_err(|_| OpError::new("copy_recovery", "Invalid copy receipt JSON."))?;
            let copy_phase = copy_phase_from_str(&copy_phase_str);
            let receipt_matches = copy_receipt_matches_move(
                &copy_body,
                &copy_id,
                &dest_key,
                &ticket.dest_account_id,
                &ticket.dest_folder_id,
                &msg,
                &src_gmail_id,
            );
            require_verified_copy(copy_phase, receipt_matches).map_err(|code| {
                OpError::new(
                    code,
                    "Complete and verify Copy for this exact source and destination before removing the source. No source was removed.",
                )
            })?;
            let raw_sha = copy_body["rawSha"].as_str().unwrap_or("").to_string();
            let source_key = copy_body["sourceKey"].as_str().unwrap_or("").to_string();
            let expected_raw_for_verify: Vec<u8> =
                if let Some(bytes) = msg.raw_bytes.as_ref().filter(|b| !b.is_empty()) {
                    bytes.clone()
                } else {
                    let src_raw = fetch_source_raw_bytes(
                        profile_dir,
                        &src_acc,
                        &msg,
                        &src_gmail_id,
                        &overrides,
                        read_secret,
                        transport,
                    )?;
                    if src_raw.len() > MAX_COPY_SINGLE_BYTES || sha256_hex(&src_raw) != raw_sha {
                        return Err(OpError::new(
                            "copy_unverified",
                            "Could not re-verify source message bytes against the copy receipt; destination copy and source were kept intact.",
                        ));
                    }
                    src_raw
                };

            // Re-verify destination copy is live & intact before mutating source.
            let verify_res = readback_and_verify_copy(
                profile_dir,
                dest_label_hint.as_deref(),
                &copy_db,
                &dest_acc,
                &ticket.dest_folder_id,
                &copy_id,
                copy_body,
                &expected_raw_for_verify,
                &raw_sha,
                msg.unread,
                msg.starred,
                read_secret,
                transport,
                Some((&src_acc, &msg, &src_gmail_id)),
                false,
            )?;
            if verify_res["phase"] != "verified" {
                return Err(OpError::new(
                    "copy_unverified",
                    "Destination copy verification failed; source was kept intact.",
                ));
            }

            // Guard against concurrent in-flight moves for the same source key before inspecting or writing receipts.
            let _inflight_move_guard = InflightMoveGuard::try_acquire(&move_db_path, &source_key)
                .ok_or_else(|| {
                    OpError::new(
                        "move_conflict",
                        "A move for this source message is already in progress.",
                    )
                })?;

            // Check existing Move journal receipt; block automatic replay on Unknown/Prepared.
            let existing_move: Option<(String, String, String, String)> = move_db
                .query_row(
                    "SELECT id, phase, body, sha FROM mailbox_moves WHERE source_key = ?1",
                    [&source_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(|_| OpError::new("move_recovery", "Move recovery read failed."))?;
            let existing_move_receipt = match existing_move.as_ref() {
                Some((id, p, b, s)) => {
                    let (phase, attempt, _) = decode_move_receipt_row(id, &source_key, p, b, s)?;
                    Some((phase, attempt))
                }
                None => None,
            };
            let attempt = next_move_attempt(existing_move_receipt).map_err(|code| {
                OpError::new(
                    code,
                    "Previous source removal outcome is uncertain and cannot be replayed automatically.",
                )
            })?;

            let move_id = existing_move
                .as_ref()
                .map(|e| e.0.clone())
                .unwrap_or_else(|| next_id("move"));
            let mut move_body = json!({
                "id": move_id,
                "sourceKey": source_key,
                "phase": "prepared",
                "attempt": attempt,
                "updatedAt": now_ms(),
                "copy": { "id": copy_id, "proof": sha256_hex(copy_sha.as_bytes()) },
                "source": {
                    "accountId": msg.account_id,
                    "folderPath": msg.folder_path,
                    "uid": msg.uid,
                    "providerId": src_gmail_id,
                    "rawSha": raw_sha,
                    "binding": sha256_hex(msg.account_id.as_bytes()),
                },
                "destination": {
                    "accountId": ticket.dest_account_id,
                    "folderId": ticket.dest_folder_id,
                }
            });
            save_move_receipt(
                &move_db,
                &move_id,
                &source_key,
                MovePhase::Prepared,
                now_ms(),
                &move_body,
            )?;

            let kind = match check_remote_move_source(
                false,
                &src_acc.profile,
                &src_acc.auth_kind,
                &src_acc.mail_transport,
            ) {
                Ok(k) => k,
                Err(code) => {
                    let _ = save_move_receipt(
                        &move_db,
                        &move_id,
                        &source_key,
                        MovePhase::NotTrashed,
                        now_ms(),
                        &move_body,
                    );
                    return Err(OpError::new(
                        code,
                        "Source mailbox transport does not support connected Move.",
                    ));
                }
            };

            if kind == "gmail_api" {
                let mut src_auth = match GmailTransferAuth::open(
                    profile_dir,
                    &src_acc.id,
                    false,
                    &overrides,
                    read_secret,
                ) {
                    Ok(auth) => auth,
                    Err(e) => {
                        let _ = save_move_receipt(
                            &move_db,
                            &move_id,
                            &source_key,
                            MovePhase::NotTrashed,
                            now_ms(),
                            &move_body,
                        );
                        return Err(e);
                    }
                };
                let provider_id = src_gmail_id.clone();
                if provider_id.is_empty() {
                    save_move_receipt(
                        &move_db,
                        &move_id,
                        &source_key,
                        MovePhase::NotTrashed,
                        now_ms(),
                        &move_body,
                    )?;
                    return Ok(json!({
                        "status": "source_retained",
                        "receiptId": move_id,
                        "moveReceiptId": move_id,
                        "copyReceiptId": copy_id,
                        "phase": "not_trashed",
                        "sourceRetained": true,
                        "sourceTrashed": false,
                        "sourceRemoved": false,
                        "destination": move_body["destination"],
                        "detail": "Gmail message identifier was unavailable; the source message was retained.",
                    }));
                }
                let source_label_id =
                    match resolve_gmail_source_label_id(&src_folders, &msg, &mut src_auth) {
                        Ok(lid) => lid,
                        Err(detail) => {
                            save_move_receipt(
                                &move_db,
                                &move_id,
                                &source_key,
                                MovePhase::NotTrashed,
                                now_ms(),
                                &move_body,
                            )?;
                            return Ok(json!({
                                "status": "source_retained",
                                "receiptId": move_id,
                                "moveReceiptId": move_id,
                                "copyReceiptId": copy_id,
                                "phase": "not_trashed",
                                "sourceRetained": true,
                                "sourceTrashed": false,
                                "sourceRemoved": false,
                                "destination": move_body["destination"],
                                "detail": detail,
                            }));
                        }
                    };

                // Persist SourceUnknown BEFORE sending Gmail modify so interrupted calls never auto-replay.
                save_move_receipt(
                    &move_db,
                    &move_id,
                    &source_key,
                    MovePhase::SourceUnknown,
                    now_ms(),
                    &move_body,
                )?;

                let enc_gid = percent_encode_segment(&provider_id);
                let mod_res = src_auth.request(
                    "POST",
                    &format!("/messages/{enc_gid}/modify"),
                    Some(&json!({ "removeLabelIds": [source_label_id] })),
                );
                if !mod_res.status.is_some_and(|s| (200..300).contains(&s)) {
                    let explicit_issued = mod_res
                        .body
                        .as_ref()
                        .and_then(|b| b.get("operationIssued").and_then(Value::as_bool));
                    let deterministic_reject = mod_res
                        .status
                        .is_some_and(|s| (400..500).contains(&s) && s != 408)
                        && explicit_issued != Some(true);
                    let operation_issued = if deterministic_reject {
                        Some(false)
                    } else {
                        explicit_issued
                    };
                    let phase = move_failure(mod_res.issued, false, operation_issued)
                        .unwrap_or(MovePhase::SourceUnknown);
                    save_move_receipt(
                        &move_db,
                        &move_id,
                        &source_key,
                        phase,
                        now_ms(),
                        &move_body,
                    )?;
                    return if phase == MovePhase::NotTrashed {
                        Ok(json!({
                            "status": "source_retained",
                            "receiptId": move_id,
                            "moveReceiptId": move_id,
                            "copyReceiptId": copy_id,
                            "phase": "not_trashed",
                            "sourceRetained": true,
                            "sourceTrashed": false,
                            "sourceRemoved": false,
                            "destination": move_body["destination"],
                            "detail": "Gmail rejected removing the source label before applying it. The destination copy remains.",
                        }))
                    } else {
                        Ok(json!({
                            "status": "unknown",
                            "receiptId": move_id,
                            "moveReceiptId": move_id,
                            "copyReceiptId": copy_id,
                            "phase": "source_unknown",
                            "sourceRetained": Value::Null,
                            "sourceTrashed": Value::Null,
                            "sourceRemoved": Value::Null,
                            "destination": move_body["destination"],
                            "detail": "Gmail source label removal outcome is unconfirmed. Destination copy remains; no automatic retry will run.",
                        }))
                    };
                }

                // Readback metadata confirmation: source_label_id removed AND NOT moved to TRASH.
                let meta_res = src_auth.request(
                    "GET",
                    &format!("/messages/{enc_gid}?format=metadata"),
                    None,
                );
                let verified_unlabeled = meta_res
                    .body
                    .as_ref()
                    .filter(|_| meta_res.status.is_some_and(|s| (200..300).contains(&s)))
                    .is_some_and(|v| {
                        let id_ok = v
                            .get("id")
                            .or_else(|| v.get("messageId"))
                            .and_then(Value::as_str)
                            .is_none_or(|id| id == provider_id);
                        let labels: &[Value] = match v.get("labelIds") {
                            None | Some(Value::Null) => &[],
                            Some(Value::Array(arr)) => arr.as_slice(),
                            Some(_) => return false,
                        };
                        let still_has = labels
                            .iter()
                            .any(|l| l.as_str() == Some(source_label_id.as_str()));
                        let trashed = labels.iter().any(|l| l.as_str() == Some("TRASH"));
                        id_ok && !still_has && !trashed
                    });
                if !verified_unlabeled {
                    return Ok(json!({
                        "status": "unknown",
                        "receiptId": move_id,
                        "moveReceiptId": move_id,
                        "copyReceiptId": copy_id,
                        "phase": "source_unknown",
                        "sourceRetained": Value::Null,
                        "sourceTrashed": Value::Null,
                        "sourceRemoved": Value::Null,
                        "destination": move_body["destination"],
                        "detail": "Gmail label-removal readback could not confirm only the source label was cleared. Check Gmail before retrying.",
                    }));
                }

                move_body["unlabel"] = json!({
                    "providerId": provider_id,
                    "removedLabelId": source_label_id,
                });
                save_move_receipt(
                    &move_db,
                    &move_id,
                    &source_key,
                    MovePhase::SourceTrashed,
                    now_ms(),
                    &move_body,
                )?;
                let (cache_ok, affected_folders) = update_mail_sqlite_after_gmail_unlabel(
                    profile_dir,
                    &msg.account_id,
                    &msg.id,
                    &msg.folder_path,
                    &provider_id,
                    &source_label_id,
                );
                emit(
                    "mail:emailsUpdated",
                    json!({
                        "accountId": msg.account_id,
                        "folderId": msg.folder_path,
                        "folderIds": affected_folders,
                    }),
                );
                return Ok(json!({
                    "status": "moved",
                    "receiptId": move_id,
                    "moveReceiptId": move_id,
                    "copyReceiptId": copy_id,
                    "phase": "source_trashed",
                    "sourceRemoved": true,
                    "sourceTrashed": false,
                    "sourceRetained": false,
                    "removedLabelId": source_label_id,
                    "cacheRefreshPending": !cache_ok,
                    "destination": move_body["destination"],
                    "detail": format!(
                        "Destination copy verified and source Gmail label '{}' removed (other labels and All Mail preserved).",
                        source_label_id
                    ),
                }));
            }

            // IMAP source Move via RFC 6851 UID MOVE (never EXPUNGE fallback).
            let trash_path = src_folders
                .into_iter()
                .find(|f| {
                    matches!(
                        f.well_known.to_ascii_lowercase().as_str(),
                        "deleteditems" | "trash"
                    ) && f.path != msg.folder_path
                })
                .map(|f| f.path);
            let Some(trash_folder) = trash_path else {
                save_move_receipt(
                    &move_db,
                    &move_id,
                    &source_key,
                    MovePhase::NotTrashed,
                    now_ms(),
                    &move_body,
                )?;
                return Ok(json!({
                    "status": "source_retained",
                    "receiptId": move_id,
                    "moveReceiptId": move_id,
                    "copyReceiptId": copy_id,
                    "phase": "not_trashed",
                    "sourceRetained": true,
                    "sourceTrashed": false,
                    "sourceRemoved": false,
                    "destination": move_body["destination"],
                    "detail": "No separate Trash folder is available for this IMAP mailbox; original preserved without EXPUNGE.",
                }));
            };
            let mut client = match ImapClient::connect_and_auth(&src_acc, false, transport) {
                Ok(c) => c,
                Err(e) => {
                    let _ = save_move_receipt(
                        &move_db,
                        &move_id,
                        &source_key,
                        MovePhase::NotTrashed,
                        now_ms(),
                        &move_body,
                    );
                    return Err(e);
                }
            };
            if !client.has_cap("MOVE") {
                client.logout();
                save_move_receipt(
                    &move_db,
                    &move_id,
                    &source_key,
                    MovePhase::NotTrashed,
                    now_ms(),
                    &move_body,
                )?;
                return Ok(json!({
                    "status": "source_retained",
                    "receiptId": move_id,
                    "moveReceiptId": move_id,
                    "copyReceiptId": copy_id,
                    "phase": "not_trashed",
                    "sourceRetained": true,
                    "sourceTrashed": false,
                    "sourceRemoved": false,
                    "destination": move_body["destination"],
                    "detail": "IMAP server does not support RFC 6851 MOVE; original preserved without EXPUNGE.",
                }));
            }
            if let Err(e) = client.select_folder(&msg.folder_path, msg.uid_validity, false) {
                client.logout();
                save_move_receipt(
                    &move_db,
                    &move_id,
                    &source_key,
                    MovePhase::NotTrashed,
                    now_ms(),
                    &move_body,
                )?;
                return Ok(json!({
                    "status": "source_retained",
                    "receiptId": move_id,
                    "moveReceiptId": move_id,
                    "copyReceiptId": copy_id,
                    "phase": "not_trashed",
                    "sourceRetained": true,
                    "sourceTrashed": false,
                    "sourceRemoved": false,
                    "destination": move_body["destination"],
                    "detail": e.message,
                }));
            }

            // Persist SourceUnknown BEFORE sending IMAP UID MOVE.
            save_move_receipt(
                &move_db,
                &move_id,
                &source_key,
                MovePhase::SourceUnknown,
                now_ms(),
                &move_body,
            )?;
            let moved_res = client.uid_move(msg.uid, &trash_folder);
            client.logout();
            match moved_res {
                Ok(true) => {
                    move_body["imapMove"] = json!({
                        "uid": msg.uid,
                        "from": msg.folder_path,
                        "to": trash_folder,
                    });
                    save_move_receipt(
                        &move_db,
                        &move_id,
                        &source_key,
                        MovePhase::SourceTrashed,
                        now_ms(),
                        &move_body,
                    )?;
                    let cache_ok = update_mail_sqlite_after_imap_move(
                        profile_dir,
                        &msg.account_id,
                        &msg.id,
                        &msg.folder_path,
                        &trash_folder,
                    );
                    emit(
                        "mail:emailsUpdated",
                        json!({
                            "accountId": msg.account_id,
                            "folderId": msg.folder_path,
                            "folderIds": [msg.folder_path, trash_folder],
                        }),
                    );
                    Ok(json!({
                        "status": "moved",
                        "receiptId": move_id,
                        "moveReceiptId": move_id,
                        "copyReceiptId": copy_id,
                        "phase": "source_trashed",
                        "sourceRemoved": true,
                        "sourceTrashed": true,
                        "sourceRetained": false,
                        "cacheRefreshPending": !cache_ok,
                        "destination": move_body["destination"],
                        "detail": "Destination copy verified and IMAP source moved to Trash via RFC 6851 UID MOVE.",
                    }))
                }
                Ok(false) => {
                    save_move_receipt(
                        &move_db,
                        &move_id,
                        &source_key,
                        MovePhase::NotTrashed,
                        now_ms(),
                        &move_body,
                    )?;
                    Ok(json!({
                        "status": "source_retained",
                        "receiptId": move_id,
                        "moveReceiptId": move_id,
                        "copyReceiptId": copy_id,
                        "phase": "not_trashed",
                        "sourceRetained": true,
                        "sourceTrashed": false,
                        "sourceRemoved": false,
                        "destination": move_body["destination"],
                        "detail": "IMAP server refused UID MOVE; original preserved without EXPUNGE.",
                    }))
                }
                Err(_) => Ok(json!({
                    "status": "unknown",
                    "receiptId": move_id,
                    "moveReceiptId": move_id,
                    "copyReceiptId": copy_id,
                    "phase": "source_unknown",
                    "sourceRetained": Value::Null,
                    "sourceTrashed": Value::Null,
                    "sourceRemoved": Value::Null,
                    "destination": move_body["destination"],
                    "detail": "IMAP UID MOVE outcome is unconfirmed. Destination copy remains; no automatic retry will run.",
                })),
            }
        }
        "cancelReview" => {
            if let Some(review_id) = payload.get("reviewId").and_then(Value::as_str) {
                if let Some(reg) = review_store().lock().unwrap().get_mut(profile_dir) {
                    reg.move_reviews.remove(review_id);
                }
            }
            Ok(json!({ "cancelled": true }))
        }
        _ => Err(OpError::new(
            "move_review",
            "Choose a supported cross-mailbox Move action.",
        )),
    }
}

fn save_move_receipt(
    move_db: &Connection,
    move_id: &str,
    source_key: &str,
    phase: MovePhase,
    updated_at: i64,
    body_val: &Value,
) -> Result<(), OpError> {
    let mut updated = body_val.clone();
    updated["phase"] = json!(move_phase_to_str(phase));
    updated["updatedAt"] = json!(updated_at);
    let enc = updated.to_string();
    let sha = sha256_hex(enc.as_bytes());
    move_db
        .execute(
            "INSERT OR REPLACE INTO mailbox_moves (id, source_key, phase, updated_at, body, sha)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                move_id,
                source_key,
                move_phase_to_str(phase),
                updated_at,
                enc,
                sha,
            ],
        )
        .map_err(|_| OpError::new("move_recovery", "Could not persist move receipt."))?;
    Ok(())
}

pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in h {
        for b in word.to_be_bytes() {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn http_json_rejects_oversized_streaming_response_over_2mib() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"data\":\"",
                );
                let chunk = vec![b'a'; 64 * 1024];
                for _ in 0..34 {
                    if stream.write_all(&chunk).is_err() {
                        break;
                    }
                }
                let _ = stream.write_all(b"\"}");
            }
        });
        let outcome = http_json("GET", &format!("http://127.0.0.1:{port}/test"), "", None);
        assert!(outcome.issued);
        assert!(outcome.status.is_none());
        assert!(outcome.body.is_none());
    }

    #[test]
    fn gmail_modify_labels_spam_creates_spam_folder_and_not_spam_restores_all_mail() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-spam-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('g1', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total) VALUES
               ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1),
               ('g1', '[Gmail]/All Mail', 'All Mail', 'all', '__gmail_all__', 1, 1);
             INSERT INTO gmail_messages VALUES ('g1', 'gm-s1', '[\"INBOX\",\"UNREAD\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, gmail_id, subject, unread) VALUES
               ('g1:INBOX:gm-s1', 'g1', 'INBOX', 10, 1, 'th-1', 'gm-s1', 'Cold pitch', 1),
               ('g1:all:gm-s1', 'g1', '[Gmail]/All Mail', 10, 1, 'th-1', 'gm-s1', 'Cold pitch', 1);",
        )
        .unwrap();
        drop(conn);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            let mut in_spam = false;
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let body_val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                if body_val["addLabelIds"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x == "SPAM"))
                {
                    in_spam = true;
                } else if body_val["removeLabelIds"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x == "SPAM"))
                {
                    in_spam = false;
                }
                let resp = json!({
                    "id": "gm-s1",
                    "labelIds": if in_spam { json!(["SPAM", "UNREAD"]) } else { json!(["INBOX", "UNREAD"]) }
                })
                .to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let secret = json!({
            "accessToken": "tok-spam",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));
        let mut events = Vec::new();

        // 1. Mark as Spam: auto-creates SPAM folder, moves out of INBOX & All Mail.
        let res1 = handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:INBOX:gm-s1",
                "addLabelIds": ["SPAM"],
                "removeLabelIds": ["INBOX"]
            }),
            &read_secret,
            &mut |ch, pl| events.push((ch.to_owned(), pl)),
        )
        .unwrap();
        assert_eq!(res1["labelIds"], json!(["SPAM", "UNREAD"]));

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let spam_folder: (String, String, i64, i64) = conn
            .query_row(
                "SELECT well_known, provider_id, total, unread FROM folders WHERE account_id = 'g1' AND path = 'SPAM'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(spam_folder, ("junkemail".into(), "SPAM".into(), 1, 1));
        let inbox_counts: (i64, i64) = conn
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inbox_counts, (0, 0));
        let all_mail_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g1' AND folder_path = '[Gmail]/All Mail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(all_mail_rows, 0);
        drop(conn);

        // 2. Not Spam: removes SPAM, restores INBOX AND [Gmail]/All Mail.
        let res2 = handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:SPAM:gm-s1",
                "addLabelIds": ["INBOX"],
                "removeLabelIds": ["SPAM"]
            }),
            &read_secret,
            &mut |ch, pl| events.push((ch.to_owned(), pl)),
        )
        .unwrap();
        assert_eq!(res2["labelIds"], json!(["INBOX", "UNREAD"]));

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let inbox_after: (i64, i64) = conn
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inbox_after, (1, 1));
        let all_after: (i64, i64) = conn
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = '[Gmail]/All Mail'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(all_after, (1, 1));
        let spam_after: (i64, i64) = conn
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = 'SPAM'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(spam_after, (0, 0));

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_copy_preflight_auth_select_failure_allows_safe_retry() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-copy-retry-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let raw_msg = b"From: src@example.test\r\nSubject: Retry\r\n\r\nBody\r\n";
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('src', 'src@example.test', 'src@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', 993, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('dst-imap', 'dst@example.test', 'dst@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', 993, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('dst-gmail', 'g@gmail.com', 'g@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity) VALUES
              ('src', 'INBOX', 'Inbox', 'inbox', '', 11),
              ('dst-imap', 'Archive', 'Archive', 'archive', '', 22),
              ('dst-gmail', 'MyLabel', 'MyLabel', '', '', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, unread, starred, is_draft, date_iso, raw_mime) VALUES
              ('m1', 'src', 'INBOX', 10, 11, '<m1@example.test>', 0, 1, 0, '2026-12-08T10:00:00Z', ?1)",
            rusqlite::params![raw_msg.as_slice()],
        )
        .unwrap();
        drop(conn);

        // 1. IMAP destination: first attempt fails SELECT (read-only), second attempt succeeds.
        let select_fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let select_fail_srv = std::sync::Arc::clone(&select_fail);
        let stored_imap: std::sync::Arc<Mutex<Option<Vec<u8>>>> =
            std::sync::Arc::new(Mutex::new(None));
        let stored_imap_srv = std::sync::Arc::clone(&stored_imap);
        let imap_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_imap = std::sync::Arc::clone(&stop);
        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut stream, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 UIDPLUS] Ready\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("M001");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper == "CAPABILITY" {
                        let _ = stream.write_all(
                            format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK CAPABILITY\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("SELECT ") {
                        if select_fail_srv.load(std::sync::atomic::Ordering::SeqCst) {
                            let _ = stream
                                .write_all(format!("{tag} NO [TRYCREATE] Not ready\r\n").as_bytes());
                        } else {
                            let _ = stream.write_all(
                                format!("* OK [UIDVALIDITY 22] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                    .as_bytes(),
                            );
                        }
                    } else if upper.starts_with("APPEND ") {
                        let len = trimmed
                            .rsplit_once('{')
                            .and_then(|(_, r)| r.trim_end_matches('}').parse::<usize>().ok())
                            .unwrap_or(0);
                        let _ = stream.write_all(b"+ Ready\r\n");
                        let mut buf = vec![0u8; len];
                        let _ = reader.read_exact(&mut buf);
                        let mut crlf = String::new();
                        let _ = reader.read_line(&mut crlf);
                        *stored_imap_srv.lock().unwrap() = Some(buf);
                        let _ = stream.write_all(
                            format!("{tag} OK [APPENDUID 22 701] APPEND ok\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 701 ") {
                        let msg = stored_imap_srv.lock().unwrap().clone().unwrap_or_default();
                        let _ = stream.write_all(
                            format!(
                                "* 1 FETCH (UID 701 RFC822.SIZE {} FLAGS (\\Seen \\Flagged) BODY[] {{{}}}\r\n",
                                msg.len(),
                                msg.len()
                            )
                            .as_bytes(),
                        );
                        let _ = stream.write_all(&msg);
                        let _ = stream
                            .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ = stream.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                }
            }
        });

        // 2. Gmail destination: first attempt fails label resolution (no /messages/import sent), second succeeds.
        let labels_fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let labels_fail_srv = std::sync::Arc::clone(&labels_fail);
        let gmail_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gmail_port = gmail_listener.local_addr().unwrap().port();
        gmail_listener.set_nonblocking(true).unwrap();
        let stop_gmail = std::sync::Arc::clone(&stop);
        let gmail_srv = std::thread::spawn(move || {
            let mut imported: Option<Vec<u8>> = None;
            while !stop_gmail.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut stream, _)) = gmail_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let (status, resp) = if req_line.contains("/labels") {
                    if labels_fail_srv.load(std::sync::atomic::Ordering::SeqCst) {
                        ("500 Internal Server Error", json!({ "error": "transient" }))
                    } else {
                        (
                            "200 OK",
                            json!({ "labels": [{ "id": "Label_1", "name": "MyLabel" }] }),
                        )
                    }
                } else if req_line.contains("/messages/import") {
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let raw = base64_url_decode(v["raw"].as_str().unwrap_or("")).unwrap();
                    imported = Some(raw);
                    ("200 OK", json!({ "id": "gm-copy-1" }))
                } else if req_line.contains("/messages/gm-copy-1?format=raw") {
                    let raw = imported.clone().unwrap_or_default();
                    (
                        "200 OK",
                        json!({ "id": "gm-copy-1", "raw": base64_url_encode(&raw) }),
                    )
                } else if req_line.contains("/messages/gm-copy-1?format=metadata") {
                    (
                        "200 OK",
                        json!({ "id": "gm-copy-1", "labelIds": ["Label_1", "STARRED"] }),
                    )
                } else {
                    ("404 Not Found", json!({}))
                };
                let body_str = resp.to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body_str.len(),
                        body_str
                    )
                    .as_bytes(),
                );
            }
        });

        set_test_loopback(Some(json!({
            "destImapPort": imap_port,
            "destGmailPort": gmail_port,
        })));
        let read_secret = |key: &str| -> Result<Option<String>, String> {
            match key {
                "dst-imap" => Ok(Some(json!({ "password": "pw" }).to_string())),
                "dst-gmail" => Ok(Some(
                    json!({
                        "accessToken": "tok-dst",
                        "apiBaseUrl": format!("http://127.0.0.1:{gmail_port}/gmail/v1/users/me")
                    })
                    .to_string(),
                )),
                _ => Ok(None),
            }
        };
        let mut plaintext = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        // IMAP failure on SELECT -> safe retry succeeds.
        let imap_rev = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst-imap",
                "folderId": "Archive",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut plaintext,
        )
        .unwrap();
        let imap_rid = imap_rev["reviewId"].as_str().unwrap().to_string();
        assert!(handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": imap_rid, "emailId": "m1", "accountId": "src" }),
            &read_secret,
            &mut plaintext,
        )
        .is_err());
        {
            let cdb = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
            let phase: String = cdb
                .query_row("SELECT phase FROM mailbox_copies LIMIT 1", [], |r| r.get(0))
                .unwrap();
            assert_eq!(phase, "prepared");
        }

        select_fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let imap_retry = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": imap_rid, "emailId": "m1", "accountId": "src" }),
            &read_secret,
            &mut plaintext,
        )
        .unwrap();
        assert_eq!(imap_retry["status"], "copied");
        assert_eq!(imap_retry["phase"], "verified");

        // Gmail failure on /labels -> safe retry succeeds.
        let gm_rev = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst-gmail",
                "folderId": "MyLabel",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut plaintext,
        )
        .unwrap();
        let gm_rid = gm_rev["reviewId"].as_str().unwrap().to_string();
        assert!(handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": gm_rid, "emailId": "m1", "accountId": "src" }),
            &read_secret,
            &mut plaintext,
        )
        .is_err());
        {
            let cdb = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
            let phases: Vec<String> = cdb
                .prepare("SELECT phase FROM mailbox_copies ORDER BY updated_at DESC")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(phases.first().map(String::as_str), Some("prepared"));
        }

        labels_fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let gm_retry = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": gm_rid, "emailId": "m1", "accountId": "src" }),
            &read_secret,
            &mut plaintext,
        )
        .unwrap();
        assert_eq!(gm_retry["status"], "copied");
        assert_eq!(gm_retry["phase"], "verified");

        set_test_loopback(None);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        imap_srv.join().unwrap();
        gmail_srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_imap_fetch_raw_collects_trailer_flags_uid_and_size_after_literal() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let msg = b"From: a@b.test\r\nSubject: Trailer\r\n\r\nHello\r\n";
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 UIDPLUS] Ready\r\n");
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                let mut parts = trimmed.splitn(2, ' ');
                let tag = parts.next().unwrap_or("M001");
                let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                if upper.starts_with("LOGIN ") {
                    let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                } else if upper == "CAPABILITY" {
                    let _ = stream.write_all(
                        format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK CAPABILITY\r\n")
                            .as_bytes(),
                    );
                } else if upper.starts_with("UID FETCH 10 ") {
                    let _ = stream.write_all(
                        format!("* 1 FETCH (BODY[] {{{}}}\r\n", msg.len()).as_bytes(),
                    );
                    let _ = stream.write_all(msg);
                    let _ = stream.write_all(
                        format!(
                            "\r\n FLAGS (\\Seen \\Flagged) UID 10 RFC822.SIZE {})\r\n{tag} OK FETCH\r\n",
                            msg.len()
                        )
                        .as_bytes(),
                    );
                } else if upper.starts_with("UID FETCH 11 ") {
                    let _ = stream.write_all(
                        format!("* 2 FETCH (BODY[] {{{}}}\r\n", msg.len()).as_bytes(),
                    );
                    let _ = stream.write_all(msg);
                    let _ = stream.write_all(
                        format!(
                            " FLAGS (\\Seen) UID 99 RFC822.SIZE {})\r\n{tag} OK FETCH\r\n",
                            msg.len()
                        )
                        .as_bytes(),
                    );
                } else if upper.starts_with("UID FETCH 12 ") {
                    let _ = stream.write_all(
                        format!("* 3 FETCH (BODY[] {{{}}}\r\n", msg.len()).as_bytes(),
                    );
                    let _ = stream.write_all(msg);
                    let _ = stream.write_all(
                        format!(" FLAGS (\\Seen) UID 12 RFC822.SIZE 999)\r\n{tag} OK FETCH\r\n")
                            .as_bytes(),
                    );
                } else if upper == "LOGOUT" {
                    let _ = stream.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                    break;
                }
            }
        });

        set_test_loopback(Some(json!({ "imapPort": port })));
        let read_secret = |_k: &str| Ok(Some(json!({ "password": "pw" }).to_string()));
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };
        let account = AccountRow {
            id: "acc1".into(),
            email: "u@example.test".into(),
            username: "u@example.test".into(),
            profile: "custom".into(),
            auth_kind: "password".into(),
            delimiter: "/".into(),
            mail_transport: "imap".into(),
            gmail_generation: 0,
            imap_host: "127.0.0.1".into(),
            imap_port: port,
            imap_tls: false,
        };
        let mut client = ImapClient::connect_and_auth(&account, false, &mut transport).unwrap();
        let (fetched, unread, starred) = client.fetch_raw(10, MAX_COPY_SINGLE_BYTES).unwrap();
        assert_eq!(fetched, msg);
        assert!(!unread, "trailing FLAGS \\Seen must be parsed after literal");
        assert!(starred, "trailing FLAGS \\Flagged must be parsed after literal");

        let uid_err = client.fetch_raw(11, MAX_COPY_SINGLE_BYTES).unwrap_err();
        assert_eq!(uid_err.code, "conflict");

        let size_err = client.fetch_raw(12, MAX_COPY_SINGLE_BYTES).unwrap_err();
        assert_eq!(size_err.code, "PROVIDER_ERROR");

        client.logout();
        set_test_loopback(None);
        srv.join().unwrap();
    }

    #[test]
    fn r4_move_folder_rolls_back_parent_updates_on_child_conflict() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-move-tx-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let db_path = dir.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('acc1', 'u@example.test', 'u@example.test', 'custom', 'password', '/', 'imap', 0, 'imap.example.test', 993, 1);
             INSERT INTO folders (account_id, path, name) VALUES
               ('acc1', 'Archive', 'Archive'),
               ('acc1', 'Projects', 'Projects'),
               ('acc1', 'Projects/Sub', 'Sub');
             INSERT INTO messages (id, account_id, folder_path, uid) VALUES
               ('m1', 'acc1', 'Projects', 1),
               ('m2', 'acc1', 'Projects/Sub', 2);",
        )
        .unwrap();
        drop(conn);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let db_path_srv = db_path.clone();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let resp = if req_line.contains("/imap/renameFolder") {
                    json!({ "ok": true }).to_string()
                } else {
                    // Simulate concurrent cache insertion of child target during HTTP round-trip.
                    let inject = Connection::open(&db_path_srv).unwrap();
                    inject
                        .execute(
                            "INSERT INTO folders (account_id, path, name) VALUES ('acc1', 'Archive/Projects/Sub', 'Sub')",
                            [],
                        )
                        .unwrap();
                    json!({
                        "folders": [
                            { "path": "Archive" },
                            { "path": "Archive/Projects" },
                            { "path": "Archive/Projects/Sub" }
                        ]
                    })
                    .to_string()
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let secret = json!({
            "accessToken": "tok-mv",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/v1.0/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));
        let err = handle_move_folder(
            &dir,
            &json!({
                "accountId": "acc1",
                "folderId": "Projects",
                "destinationId": "Archive"
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "partial");

        let check = Connection::open(&db_path).unwrap();
        let mut stmt = check
            .prepare("SELECT path FROM folders WHERE account_id = 'acc1' ORDER BY path")
            .unwrap();
        let paths: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            paths,
            vec![
                "Archive".to_string(),
                "Archive/Projects/Sub".to_string(),
                "Projects".to_string(),
                "Projects/Sub".to_string(),
            ]
        );
        let m1_folder: String = check
            .query_row("SELECT folder_path FROM messages WHERE id = 'm1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let m2_folder: String = check
            .query_row("SELECT folder_path FROM messages WHERE id = 'm2'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(m1_folder, "Projects");
        assert_eq!(m2_folder, "Projects/Sub");

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r7_move_review_resolves_provider_id_and_rejects_mixed_source_accounts() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-move-review-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let raw = b"From: a@gmail.com\r\nSubject: Provider ID Move\r\n\r\nBody\r\n";
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);
             INSERT INTO accounts VALUES
               ('g1', 'g1@gmail.com', 'g1@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, '', 993, 1),
               ('g2', 'g2@gmail.com', 'g2@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, '', 993, 1),
               ('dst', 'dst@gmail.com', 'dst@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, '', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity) VALUES
               ('g1', 'Clients', 'Clients', '', 'Label_Clients', 1),
               ('g2', 'Clients', 'Clients', '', 'Label_Clients', 1),
               ('dst', 'Archive', 'Archive', '', 'Label_Archive', 1);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, raw_mime) VALUES
               ('m1', 'g1', 'Clients', 10, 1, '<m1@g>', 'gm1', ?1),
               ('m2', 'g2', 'Clients', 11, 1, '<m2@g>', 'gm2', ?1)",
            rusqlite::params![raw.as_slice()],
        )
        .unwrap();
        drop(conn);

        // Seed a verified copy receipt keyed on destination path ("Archive") as Copy review writes it.
        let copy_db = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
        let raw_sha = sha256_hex(raw);
        let src_key = sha256_hex(format!("g1:Clients:10:gm1:{raw_sha}").as_bytes());
        let dest_key = sha256_hex(b"dst:Archive");
        let copy_key = sha256_hex(format!("{src_key}:{dest_key}").as_bytes());
        let receipt_body = json!({
            "id": "copy-prov-1",
            "copyKey": copy_key,
            "sourceKey": src_key,
            "destinationKey": dest_key,
            "phase": "verified",
            "rawSha": raw_sha,
            "source": { "accountId": "g1", "emailId": "m1", "folderPath": "Clients" },
            "destination": { "accountId": "dst", "folderId": "Archive" }
        });
        save_copy_receipt(
            &copy_db,
            "copy-prov-1",
            &copy_key,
            &src_key,
            &dest_key,
            CopyPhase::Verified,
            1_000,
            &receipt_body,
        )
        .unwrap();
        drop(copy_db);

        let read_secret = |_k: &str| Ok(None);
        let mut plaintext = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        // 1. Passing destination provider_id ("Label_Archive") resolves folderId to path ("Archive") and matches copyReceiptId.
        let rev = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Label_Archive",
                "items": [{ "emailId": "m1", "accountId": "g1" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut plaintext,
        )
        .unwrap();
        assert_eq!(rev["folderId"], "Archive");
        assert_eq!(rev["entries"][0]["copyReceiptId"], "copy-prov-1");

        // 2. Mixed source accounts must be rejected in Move review.
        let mixed_err = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Archive",
                "items": [
                    { "emailId": "m1", "accountId": "g1" },
                    { "emailId": "m2", "accountId": "g2" }
                ]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut plaintext,
        )
        .unwrap_err();
        assert_eq!(mixed_err.code, "move_review");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r7_gmail_url_segment_encoding_blocks_path_traversal_and_query_injection() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-url-enc-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('g1', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total) VALUES
               ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, gmail_id, subject, unread) VALUES
               ('m-inj', 'g1', 'INBOX', 10, 1, 'th-1', '../other?x=1#frag', 'Inj', 1);",
        )
        .unwrap();
        drop(conn);

        let seen_paths: std::sync::Arc<Mutex<Vec<String>>> =
            std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen_paths_srv = std::sync::Arc::clone(&seen_paths);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                seen_paths_srv.lock().unwrap().push(target);
                let resp = json!({ "id": "../other?x=1#frag", "labelIds": ["INBOX"] }).to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let secret = json!({
            "accessToken": "tok-enc",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));
        let res = handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "m-inj",
                "addLabelIds": ["STARRED"],
                "removeLabelIds": []
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(res["labelIds"], json!(["INBOX"]));

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let paths = seen_paths.lock().unwrap();
        assert_eq!(
            paths.as_slice(),
            &["/gmail/v1/users/me/messages/..%2Fother%3Fx%3D1%23frag/modify"]
        );
        assert_eq!(percent_encode_segment(".."), "%2E%2E");
        assert_eq!(percent_encode_segment("."), "%2E");
        let _ = fs::remove_dir_all(&dir);
    }

    fn spawn_mock_http_server(
        handler: impl Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");
                let body_str = String::from_utf8_lossy(&body);
                let (status, resp) = handler(method, target, &body_str);
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });
        (port, stop, srv)
    }

    #[test]
    fn r10_gmail_user_label_gets_editable_flag_and_protects_system_labels() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-gmail-editable-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('g1', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);",
        )
        .unwrap();
        drop(conn);

        let (port, stop, srv) = spawn_mock_http_server(|_method, _target, _body| {
            (
                200,
                json!({
                    "labels": [
                        { "id": "INBOX", "name": "INBOX", "type": "system" },
                        { "id": "Label_1", "name": "Work", "type": "user" },
                        { "id": "Label_2", "name": "Work/2026", "type": "user" },
                        { "id": "Label_locked", "name": "Locked", "type": "user", "editable": false }
                    ]
                })
                .to_string(),
            )
        });
        let secret = json!({
            "accessToken": "tok-gm",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));
        let listed = handle_list_provider_folders(
            &dir,
            &json!({ "accountId": "g1" }),
            &read_secret,
        )
        .unwrap();
        let folders = listed["folders"].as_array().unwrap();
        assert_eq!(folders[0]["editable"], json!(false));
        assert_eq!(folders[1]["editable"], json!(true));
        assert_eq!(folders[2]["editable"], json!(true));
        assert_eq!(folders[3]["editable"], json!(false));

        let sys_spoof = normalize_provider_folder(
            json!({ "id": "SENT", "name": "SENT", "type": "system", "editable": true }),
            "google",
        );
        assert_eq!(sys_spoof["editable"], json!(false));

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r10_rename_provider_folder_gmail_cascades_children_and_sqlite_paths() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-gmail-rename-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let db_path = dir.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('g1', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, provider_id) VALUES
               ('g1', 'Work', 'Work', 'Label_1'),
               ('g1', 'Work/Projects', 'Work/Projects', 'Label_2'),
               ('g1', 'Work/Projects/2026', 'Work/Projects/2026', 'Label_3'),
               ('g1', 'Working', 'Working', 'Label_4');
             INSERT INTO messages (id, account_id, folder_path, uid) VALUES
               ('m1', 'g1', 'Work', 1),
               ('m2', 'g1', 'Work/Projects', 2),
               ('m3', 'g1', 'Work/Projects/2026', 3),
               ('m4', 'g1', 'Working', 4);",
        )
        .unwrap();
        drop(conn);

        let patches: std::sync::Arc<Mutex<Vec<(String, Value)>>> =
            std::sync::Arc::new(Mutex::new(Vec::new()));
        let patches_srv = std::sync::Arc::clone(&patches);
        let (port, stop, srv) = spawn_mock_http_server(move |method, target, body| {
            if method == "GET" && target.ends_with("/labels") {
                return (
                    200,
                    json!({
                        "labels": [
                            { "id": "Label_1", "name": "Work", "type": "user" },
                            { "id": "Label_2", "name": "Work/Projects", "type": "user" },
                            { "id": "Label_3", "name": "Work/Projects/2026", "type": "user" },
                            { "id": "Label_4", "name": "Working", "type": "user" }
                        ]
                    })
                    .to_string(),
                );
            }
            if method == "PATCH" {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let new_name = parsed.get("name").and_then(Value::as_str).unwrap_or("");
                let lbl_id = target.rsplit('/').next().unwrap_or("");
                patches_srv
                    .lock()
                    .unwrap()
                    .push((lbl_id.to_string(), parsed.clone()));
                return (
                    200,
                    json!({ "id": lbl_id, "name": new_name, "type": "user" }).to_string(),
                );
            }
            (404, "{}".to_string())
        });

        let secret = json!({
            "accessToken": "tok-gm-rn",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));

        let collision_err = handle_rename_provider_folder(
            &dir,
            &json!({ "accountId": "g1", "folderId": "Label_1", "name": "Working" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(collision_err.code, "collision");
        assert!(patches.lock().unwrap().is_empty());

        let out = handle_rename_provider_folder(
            &dir,
            &json!({ "accountId": "g1", "folderId": "Label_1", "name": "Clients" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(out["name"], json!("Clients"));
        assert_eq!(out["editable"], json!(true));

        let sent = patches.lock().unwrap();
        assert_eq!(
            sent.as_slice(),
            &[
                ("Label_1".to_string(), json!({ "name": "Clients" })),
                ("Label_2".to_string(), json!({ "name": "Clients/Projects" })),
                (
                    "Label_3".to_string(),
                    json!({ "name": "Clients/Projects/2026" })
                ),
            ]
        );

        let check = Connection::open(&db_path).unwrap();
        let mut stmt = check
            .prepare("SELECT path, name FROM folders WHERE account_id = 'g1' ORDER BY path")
            .unwrap();
        let folder_rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            folder_rows,
            vec![
                ("Clients".into(), "Clients".into()),
                ("Clients/Projects".into(), "Clients/Projects".into()),
                (
                    "Clients/Projects/2026".into(),
                    "Clients/Projects/2026".into()
                ),
                ("Working".into(), "Working".into()),
            ]
        );
        let mut mstmt = check
            .prepare("SELECT id, folder_path FROM messages WHERE account_id = 'g1' ORDER BY id")
            .unwrap();
        let msg_rows: Vec<(String, String)> = mstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            msg_rows,
            vec![
                ("m1".into(), "Clients".into()),
                ("m2".into(), "Clients/Projects".into()),
                ("m3".into(), "Clients/Projects/2026".into()),
                ("m4".into(), "Working".into()),
            ]
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r10_rename_provider_folder_outlook_cascades_sqlite_children_and_messages() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-outlook-rename-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let db_path = dir.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('o1', 'u@outlook.com', 'u@outlook.com', 'outlook', 'oauth2', '/', 'graph', 1, 'outlook.office365.com', 993, 1);
             INSERT INTO folders (account_id, path, name, provider_id) VALUES
               ('o1', 'Projects', 'Projects', 'f1'),
               ('o1', 'Projects/Q1', 'Q1', 'f2'),
               ('o1', 'Projects/Q1/Receipts', 'Receipts', 'f3'),
               ('o1', 'ProjectsOther', 'ProjectsOther', 'f4');
             INSERT INTO messages (id, account_id, folder_path, uid) VALUES
               ('m1', 'o1', 'Projects', 1),
               ('m2', 'o1', 'Projects/Q1', 2),
               ('m3', 'o1', 'Projects/Q1/Receipts', 3),
               ('m4', 'o1', 'ProjectsOther', 4);",
        )
        .unwrap();
        drop(conn);

        let (port, stop, srv) = spawn_mock_http_server(|method, target, body| {
            if method == "GET" && target.ends_with("/mailFolders") {
                return (
                    200,
                    json!({
                        "value": [
                            { "id": "f1", "displayName": "Projects", "parentFolderId": "msgfolderroot" },
                            { "id": "f4", "displayName": "ProjectsOther", "parentFolderId": "msgfolderroot" }
                        ]
                    })
                    .to_string(),
                );
            }
            if method == "PATCH" && target.ends_with("/mailFolders/f1") {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let name = parsed
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or("Clients");
                return (
                    200,
                    json!({ "id": "f1", "displayName": name, "parentFolderId": "msgfolderroot" })
                        .to_string(),
                );
            }
            (404, "{}".to_string())
        });

        let secret = json!({
            "accessToken": "tok-ms-rn",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/v1.0/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));

        let out = handle_rename_provider_folder(
            &dir,
            &json!({ "accountId": "o1", "folderId": "f1", "name": "Clients" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(out["name"], json!("Clients"));
        assert_eq!(out["editable"], json!(true));

        let check = Connection::open(&db_path).unwrap();
        let mut stmt = check
            .prepare("SELECT path, name FROM folders WHERE account_id = 'o1' ORDER BY path")
            .unwrap();
        let folder_rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            folder_rows,
            vec![
                ("Clients".into(), "Clients".into()),
                ("Clients/Q1".into(), "Q1".into()),
                ("Clients/Q1/Receipts".into(), "Receipts".into()),
                ("ProjectsOther".into(), "ProjectsOther".into()),
            ]
        );
        let mut mstmt = check
            .prepare("SELECT id, folder_path FROM messages WHERE account_id = 'o1' ORDER BY id")
            .unwrap();
        let msg_rows: Vec<(String, String)> = mstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            msg_rows,
            vec![
                ("m1".into(), "Clients".into()),
                ("m2".into(), "Clients/Q1".into()),
                ("m3".into(), "Clients/Q1/Receipts".into()),
                ("m4".into(), "ProjectsOther".into()),
            ]
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r13_s5_move_journal_fails_closed_on_corruption_without_bricking_valid_states() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-r13-s5-t1-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let raw_a = b"From: a@gmail.com\r\nSubject: Msg A\r\n\r\nBody A\r\n";
        let raw_b = b"From: b@gmail.com\r\nSubject: Msg B\r\n\r\nBody B\r\n";
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);
             INSERT INTO accounts VALUES
               ('src', 'src@gmail.com', 'src@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1),
               ('dst', 'dst@gmail.com', 'dst@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total) VALUES
               ('src', 'INBOX', 'Inbox', 'inbox', 'INBOX', 2, 2),
               ('dst', 'Archive', 'Archive', '', 'Label_Archive', 0, 0);
             INSERT INTO gmail_messages VALUES
               ('src', 'gm-a', '[\"INBOX\"]'),
               ('src', 'gm-b', '[\"INBOX\"]');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, gmail_id, unread, starred, raw_mime) VALUES
             ('mA', 'src', 'INBOX', 10, 1, 'gm-a', 0, 0, ?1),
             ('mB', 'src', 'INBOX', 20, 1, 'gm-b', 0, 0, ?2)",
            params![raw_a.as_slice(), raw_b.as_slice()],
        )
        .unwrap();
        drop(conn);

        let modify_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let modify_srv = Arc::clone(&modify_calls);
        let stored: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let stored_srv = Arc::clone(&stored);
        let (port, stop, srv) = spawn_mock_http_server(move |method, target, body| {
            if method == "GET" && target.ends_with("/labels") {
                return (
                    200,
                    json!({
                        "labels": [
                            { "id": "INBOX", "name": "INBOX", "type": "system" },
                            { "id": "Label_Archive", "name": "Archive", "type": "user" }
                        ]
                    })
                    .to_string(),
                );
            }
            if method == "POST" && target.contains("/messages/import") {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let raw = base64_url_decode(parsed["raw"].as_str().unwrap_or("")).unwrap();
                let dst_id = if raw == b"From: a@gmail.com\r\nSubject: Msg A\r\n\r\nBody A\r\n" {
                    "dst-a"
                } else {
                    "dst-b"
                };
                stored_srv.lock().unwrap().insert(dst_id.to_string(), raw);
                return (200, json!({ "id": dst_id }).to_string());
            }
            if method == "GET" && target.contains("?format=raw") {
                let id = target
                    .split("/messages/")
                    .nth(1)
                    .and_then(|s| s.split('?').next())
                    .unwrap_or("");
                let raw = stored_srv
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .unwrap_or_default();
                return (
                    200,
                    json!({ "id": id, "raw": base64_url_encode(&raw) }).to_string(),
                );
            }
            if method == "GET" && target.contains("?format=metadata") {
                let id = target
                    .split("/messages/")
                    .nth(1)
                    .and_then(|s| s.split('?').next())
                    .unwrap_or("");
                let labels = if id.starts_with("dst-") {
                    json!(["Label_Archive"])
                } else {
                    json!([])
                };
                return (200, json!({ "id": id, "labelIds": labels }).to_string());
            }
            if method == "POST" && target.ends_with("/modify") {
                modify_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let id = target
                    .split("/messages/")
                    .nth(1)
                    .and_then(|s| s.split('/').next())
                    .unwrap_or("");
                return (200, json!({ "id": id, "labelIds": [] }).to_string());
            }
            (404, "{}".to_string())
        });

        let secret = json!({
            "accessToken": "tok-t1",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        // Complete verified copy receipts for both messages.
        let copy_rev = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Archive",
                "items": [
                    { "emailId": "mA", "accountId": "src" },
                    { "emailId": "mB", "accountId": "src" }
                ]
            }),
            &read_secret,
            &mut transport,
        )
        .unwrap();
        let copy_rid = copy_rev["reviewId"].as_str().unwrap().to_string();
        for eid in ["mA", "mB"] {
            let res = handle_cross_mailbox_copy_with_transport(
                &dir,
                &json!({ "action": "copy", "reviewId": copy_rid, "emailId": eid, "accountId": "src" }),
                &read_secret,
                &mut transport,
            )
            .unwrap();
            assert_eq!(res["phase"], "verified");
        }

        let move_rev = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Archive",
                "items": [
                    { "emailId": "mA", "accountId": "src" },
                    { "emailId": "mB", "accountId": "src" }
                ]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        let move_rid = move_rev["reviewId"].as_str().unwrap().to_string();

        let source_key_a =
            sha256_hex(format!("src:INBOX:10:gm-a:{}", sha256_hex(raw_a)).as_bytes());
        let source_key_b =
            sha256_hex(format!("src:INBOX:20:gm-b:{}", sha256_hex(raw_b)).as_bytes());
        let move_db = open_move_journal(&dir.join("move-recovery.sqlite")).unwrap();

        // 1. Corruption variants must all fail closed with move_recovery and zero /modify calls.
        let bad_sha_body = json!({
            "id": "mv-corrupt-1",
            "sourceKey": source_key_a,
            "phase": "not_trashed",
            "attempt": 1,
            "updatedAt": 100
        })
        .to_string();
        let mismatch_body = json!({
            "id": "mv-corrupt-2",
            "sourceKey": source_key_a,
            "phase": "source_unknown",
            "attempt": 1,
            "updatedAt": 100
        })
        .to_string();
        let unknown_phase_body = json!({
            "id": "mv-corrupt-3",
            "sourceKey": source_key_a,
            "phase": "corrupt",
            "attempt": 1,
            "updatedAt": 100
        })
        .to_string();
        let truncated_attempt_body = json!({
            "id": "mv-corrupt-4",
            "sourceKey": source_key_a,
            "phase": "not_trashed",
            "attempt": 4294967297u64,
            "updatedAt": 100
        })
        .to_string();

        let corrupt_cases = [
            (
                "mv-corrupt-1",
                "not_trashed",
                bad_sha_body.clone(),
                "deadbeef".to_string(),
            ),
            (
                "mv-corrupt-2",
                "not_trashed",
                mismatch_body.clone(),
                sha256_hex(mismatch_body.as_bytes()),
            ),
            (
                "mv-corrupt-3",
                "corrupt",
                unknown_phase_body.clone(),
                sha256_hex(unknown_phase_body.as_bytes()),
            ),
            (
                "mv-corrupt-4",
                "not_trashed",
                truncated_attempt_body.clone(),
                sha256_hex(truncated_attempt_body.as_bytes()),
            ),
        ];

        for (cid, cphase, cbody, csha) in corrupt_cases {
            move_db.execute("DELETE FROM mailbox_moves", []).unwrap();
            move_db
                .execute(
                    "INSERT INTO mailbox_moves (id, source_key, phase, updated_at, body, sha)
                     VALUES (?1, ?2, ?3, 100, ?4, ?5)",
                    params![cid, source_key_a, cphase, cbody, csha],
                )
                .unwrap();

            for action_payload in [
                json!({ "action": "capabilities", "items": [{ "emailId": "mA", "accountId": "src" }] }),
                json!({
                    "action": "review",
                    "destinationAccountId": "dst",
                    "folderId": "Archive",
                    "items": [{ "emailId": "mA", "accountId": "src" }]
                }),
                json!({
                    "action": "move",
                    "reviewId": move_rid,
                    "emailId": "mA",
                    "accountId": "src",
                    "confirmed": true
                }),
            ] {
                let err = handle_cross_mailbox_move_with_transport(
                    &dir,
                    &action_payload,
                    &read_secret,
                    &mut |_, _| {},
                    &mut transport,
                )
                .unwrap_err();
                assert_eq!(err.code, "move_recovery", "unexpected code for {cid}");
            }
            assert_eq!(modify_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            let persisted_sha: String = move_db
                .query_row("SELECT sha FROM mailbox_moves WHERE id = ?1", [cid], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(persisted_sha, csha, "corrupt row must not be overwritten");
        }

        // Also check mailbox_copies unknown phase fails closed with copy_recovery.
        let copy_db = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
        let (orig_cid, orig_cphase, orig_cbody, orig_csha): (String, String, String, String) =
            copy_db
                .query_row(
                    "SELECT id, phase, body, sha FROM mailbox_copies LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
        let corrupt_copy_body = json!({ "id": orig_cid, "phase": "corrupt" }).to_string();
        let corrupt_copy_sha = sha256_hex(corrupt_copy_body.as_bytes());
        copy_db
            .execute(
                "UPDATE mailbox_copies SET phase = 'corrupt', body = ?1, sha = ?2 WHERE id = ?3",
                params![corrupt_copy_body, corrupt_copy_sha, orig_cid],
            )
            .unwrap();
        let copy_err = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": copy_rid, "emailId": "mA", "accountId": "src" }),
            &read_secret,
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(copy_err.code, "copy_recovery");
        copy_db
            .execute(
                "UPDATE mailbox_copies SET phase = ?1, body = ?2, sha = ?3 WHERE id = ?4",
                params![orig_cphase, orig_cbody, orig_csha, orig_cid],
            )
            .unwrap();
        drop(copy_db);

        // 2. Anti-bricking: simulate a fresh process restart so startup recovery runs once:
        // valid source_unknown on mA stays intact while valid prepared on mB transitions to
        // not_trashed and completes at attempt=2.
        let move_db_key = fs::canonicalize(dir.join("move-recovery.sqlite"))
            .unwrap_or_else(|_| dir.join("move-recovery.sqlite"));
        recovered_move_journals().lock().unwrap().remove(&move_db_key);
        move_db.execute("DELETE FROM mailbox_moves", []).unwrap();
        let body_a = json!({
            "id": "mv-a",
            "sourceKey": source_key_a,
            "phase": "source_unknown",
            "attempt": 1,
            "updatedAt": 100
        })
        .to_string();
        let body_b = json!({
            "id": "mv-b",
            "sourceKey": source_key_b,
            "phase": "prepared",
            "attempt": 1,
            "updatedAt": 100
        })
        .to_string();
        move_db
            .execute(
                "INSERT INTO mailbox_moves (id, source_key, phase, updated_at, body, sha) VALUES
                 ('mv-a', ?1, 'source_unknown', 100, ?2, ?3),
                 ('mv-b', ?4, 'prepared', 100, ?5, ?6)",
                params![
                    source_key_a,
                    body_a,
                    sha256_hex(body_a.as_bytes()),
                    source_key_b,
                    body_b,
                    sha256_hex(body_b.as_bytes()),
                ],
            )
            .unwrap();

        let caps = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "capabilities",
                "items": [
                    { "emailId": "mA", "accountId": "src" },
                    { "emailId": "mB", "accountId": "src" }
                ]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        assert_eq!(caps["moveEnabled"], json!(true));

        let rev2 = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Archive",
                "items": [
                    { "emailId": "mA", "accountId": "src" },
                    { "emailId": "mB", "accountId": "src" }
                ]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        let rev2_id = rev2["reviewId"].as_str().unwrap().to_string();

        let phase_a_mid: String = move_db
            .query_row(
                "SELECT phase FROM mailbox_moves WHERE id = 'mv-a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let phase_b_mid: String = move_db
            .query_row(
                "SELECT phase FROM mailbox_moves WHERE id = 'mv-b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase_a_mid, "source_unknown");
        assert_eq!(phase_b_mid, "not_trashed");

        let err_a = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "move",
                "reviewId": rev2_id,
                "emailId": "mA",
                "accountId": "src",
                "confirmed": true
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(err_a.code, "move_unknown");
        assert_eq!(modify_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        let res_b = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "move",
                "reviewId": rev2_id,
                "emailId": "mB",
                "accountId": "src",
                "confirmed": true
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        assert_eq!(res_b["status"], json!("moved"));
        assert_eq!(modify_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (phase_b_end, body_b_end): (String, String) = move_db
            .query_row(
                "SELECT phase, body FROM mailbox_moves WHERE id = 'mv-b'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(phase_b_end, "source_trashed");
        let parsed_b: Value = serde_json::from_str(&body_b_end).unwrap();
        assert_eq!(parsed_b["attempt"], json!(2));

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r13_s5_imap_verify_existing_without_uid_marks_unknown_without_http_fallthrough() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-r13-s5-t2-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let raw_msg = b"From: src@example.test\r\nSubject: Missing UID\r\n\r\nBody\r\n";
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);
             INSERT INTO accounts VALUES
               ('src', 'src@example.test', 'src@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', 1, 0),
               ('dst-pw', 'dstpw@example.test', 'dstpw@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', 1, 0),
               ('dst-oauth', 'dstoauth@outlook.com', 'dstoauth@outlook.com', 'outlook', 'oauth2', '/', 'imap', 0, '127.0.0.1', 1, 0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity) VALUES
               ('src', 'INBOX', 'Inbox', 'inbox', '', 11),
               ('dst-pw', 'Archive', 'Archive', 'archive', '', 22),
               ('dst-oauth', 'Archive', 'Archive', 'archive', '', 33);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread, starred, raw_mime)
             VALUES ('m1', 'src', 'INBOX', 10, 11, 0, 1, ?1)",
            params![raw_msg.as_slice()],
        )
        .unwrap();
        drop(conn);

        let http_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let http_hits_srv = Arc::clone(&http_hits);
        let (spy_port, stop, spy_srv) = spawn_mock_http_server(move |_m, _t, _b| {
            http_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (500, "{}".to_string())
        });
        set_test_loopback(Some(json!({ "apiPort": spy_port, "gmailPort": spy_port })));

        let raw_sha = sha256_hex(raw_msg);
        let source_key = sha256_hex(format!("src:INBOX:10::{raw_sha}").as_bytes());
        let copy_db = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();

        for (idx, dst_id) in ["dst-pw", "dst-oauth"].iter().enumerate() {
            let dest_key = sha256_hex(format!("{dst_id}:Archive").as_bytes());
            let copy_key = sha256_hex(format!("{source_key}:{dest_key}").as_bytes());
            let body = json!({
                "id": format!("copy-missing-uid-{idx}"),
                "copyKey": copy_key,
                "sourceKey": source_key,
                "destinationKey": dest_key,
                "phase": "unknown",
                "updatedAt": 100,
                "rawSha": raw_sha,
                "destination": {
                    "accountId": dst_id,
                    "folderId": "Archive"
                }
            });
            save_copy_receipt(
                &copy_db,
                &format!("copy-missing-uid-{idx}"),
                &copy_key,
                &source_key,
                &dest_key,
                CopyPhase::Unknown,
                100,
                &body,
            )
            .unwrap();
        }
        drop(copy_db);

        let read_secret = |key: &str| -> Result<Option<String>, String> {
            match key {
                "dst-pw" => Ok(Some(json!({ "password": "pw" }).to_string())),
                "dst-oauth" => Ok(Some(json!({ "accessToken": "tok-imap-oauth" }).to_string())),
                _ => Ok(None),
            }
        };

        struct SpyNoConnectTransport {
            connects: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl CrossMailboxImapTransport for SpyNoConnectTransport {
            fn connect_imap(
                &mut self,
                _req: &ImapConnectRequest,
            ) -> Result<ImapStreamSession, OpError> {
                self.connects
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(OpError::new("unexpected", "should not connect"))
            }
        }
        let imap_connects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut transport = SpyNoConnectTransport {
            connects: Arc::clone(&imap_connects),
        };

        for dst_id in ["dst-pw", "dst-oauth"] {
            let rev = handle_cross_mailbox_copy_with_transport(
                &dir,
                &json!({
                    "action": "review",
                    "destinationAccountId": dst_id,
                    "folderId": "Archive",
                    "items": [{ "emailId": "m1", "accountId": "src" }]
                }),
                &read_secret,
                &mut transport,
            )
            .unwrap();
            let rid = rev["reviewId"].as_str().unwrap().to_string();
            let res = handle_cross_mailbox_copy_with_transport(
                &dir,
                &json!({
                    "action": "copy",
                    "reviewId": rid,
                    "emailId": "m1",
                    "accountId": "src",
                    "verifyExisting": true
                }),
                &read_secret,
                &mut transport,
            )
            .unwrap();
            assert_eq!(res["status"], json!("unknown"));
            assert_eq!(res["phase"], json!("unknown"));
            assert_eq!(res["sourceRetained"], json!(true));
        }

        assert_eq!(http_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(imap_connects.load(std::sync::atomic::Ordering::SeqCst), 0);

        set_test_loopback(None);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        spy_srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r13_s5_imap_connect_queries_capability_when_greeting_omits_role_capability() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-r13-s5-t3-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        set_test_loopback(None);

        let spawn_cap_imap = |greeting: &'static str, cap_resp: &'static str| {
            let cap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let cap_hits_srv = Arc::clone(&cap_hits);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_srv = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let _ = stream.write_all(greeting.as_bytes());
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        let mut parts = trimmed.splitn(2, ' ');
                        let tag = parts.next().unwrap_or("M001");
                        let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                        if upper.starts_with("LOGIN ") {
                            let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                        } else if upper == "CAPABILITY" {
                            cap_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let _ = stream.write_all(
                                format!("{cap_resp}\r\n{tag} OK CAPABILITY\r\n").as_bytes(),
                            );
                        } else if upper == "LOGOUT" {
                            let _ = stream.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                            break;
                        }
                    }
                }
            });
            (port, cap_hits, stop, handle)
        };

        let (src_port, src_cap_hits, src_stop, src_srv) = spawn_cap_imap(
            "* OK [CAPABILITY IMAP4rev1 UIDPLUS] Ready\r\n",
            "* CAPABILITY IMAP4rev1 UIDPLUS MOVE",
        );
        let (dst_port, dst_cap_hits, dst_stop, dst_srv) = spawn_cap_imap(
            "* OK [CAPABILITY IMAP4rev1 MOVE] Ready\r\n",
            "* CAPABILITY IMAP4rev1 MOVE UIDPLUS",
        );

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('src', 'src@example.test', 'src@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', ?1, 0)",
            params![src_port],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('dst', 'dst@example.test', 'dst@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', ?1, 0)",
            params![dst_port],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES
               ('src', 'INBOX', 'Inbox', 'inbox'),
               ('src', 'Trash', 'Trash', 'deleteditems'),
               ('dst', 'Archive', 'Archive', 'archive');
             INSERT INTO messages (id, account_id, folder_path, uid) VALUES ('m1', 'src', 'INBOX', 10);",
        )
        .unwrap();
        drop(conn);

        let read_secret = |key: &str| -> Result<Option<String>, String> {
            match key {
                "src" | "dst" => Ok(Some(json!({ "password": "pw" }).to_string())),
                _ => Ok(None),
            }
        };
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        let move_caps = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({ "action": "capabilities", "items": [{ "emailId": "m1", "accountId": "src" }] }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        assert_eq!(move_caps["moveEnabled"], json!(true));
        assert!(src_cap_hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);

        let dests = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "destinations",
                "destinationAccountId": "dst",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut transport,
        )
        .unwrap();
        assert_eq!(dests["copyEnabled"], json!(true));
        assert!(dst_cap_hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);

        src_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        dst_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        src_srv.join().unwrap();
        dst_srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r13_s5_imap_fetch_isolates_unsolicited_flags_and_enforces_token_boundaries() {
        assert_eq!(
            parse_imap_fetch_tokens(
                "* 1 FETCH (FLAGS (X-THREADUID 999 \\Seen) X-THREADUID 888 UID 42 RFC822.SIZE 12 BODY[] {12}"
            ),
            (Some(42), Some(12), Some(12), Some((false, false)))
        );
        assert_eq!(
            parse_imap_fetch_tokens(
                "* 1 FETCH (BODY[HEADER.FIELDS (UID RFC822.SIZE)] \"UID 777\" FLAGS (\\Flagged) UID 42 RFC822.SIZE 12)"
            ),
            (Some(42), Some(12), None, Some((true, true)))
        );
        assert!(!is_untagged_imap_fetch_line("* OK Ready to FETCH"));
        assert!(is_untagged_imap_fetch_line("* 2 FETCH (FLAGS ())"));
        assert!(is_untagged_imap_fetch_line("* 2 FETCH(UID 10)"));

        set_test_loopback(None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let msg = b"From: a@b.test\r\nSubject: Unsolicited\r\n\r\nBody\r\n";
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 UIDPLUS MOVE] Ready\r\n");
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                let mut parts = trimmed.splitn(2, ' ');
                let tag = parts.next().unwrap_or("M001");
                let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                if upper.starts_with("LOGIN ") {
                    let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                } else if upper.starts_with("UID FETCH 10 ") {
                    let _ = stream.write_all(b"* OK Ready to FETCH\r\n");
                    let _ = stream.write_all(b"* 2 FETCH (FLAGS ())\r\n");
                    let _ = stream.write_all(
                        format!(
                            "* 1 FETCH (UID 10 RFC822.SIZE {} FLAGS (\\Seen \\Flagged) BODY[] {{{}}}\r\n",
                            msg.len(),
                            msg.len()
                        )
                        .as_bytes(),
                    );
                    let _ = stream.write_all(msg);
                    let _ = stream.write_all(b")\r\n");
                    let _ = stream.write_all(b"* 2 FETCH (FLAGS ())\r\n");
                    let _ = stream.write_all(b"* 3 FETCH (UID 99 FLAGS ())\r\n");
                    let _ =
                        stream.write_all(format!("{tag} OK UID FETCH completed\r\n").as_bytes());
                } else if upper == "LOGOUT" {
                    let _ = stream.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                    break;
                }
            }
        });

        let read_secret = |_k: &str| Ok(Some(json!({ "password": "pw" }).to_string()));
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };
        let account = AccountRow {
            id: "acc1".into(),
            email: "u@example.test".into(),
            username: "u@example.test".into(),
            profile: "custom".into(),
            auth_kind: "password".into(),
            delimiter: "/".into(),
            mail_transport: "imap".into(),
            gmail_generation: 0,
            imap_host: "127.0.0.1".into(),
            imap_port: port,
            imap_tls: false,
        };
        let mut client = ImapClient::connect_and_auth(&account, false, &mut transport).unwrap();
        let (fetched, unread, starred) = client.fetch_raw(10, MAX_COPY_SINGLE_BYTES).unwrap();
        assert_eq!(fetched, msg);
        assert!(!unread);
        assert!(starred);

        client.logout();
        srv.join().unwrap();
    }

    #[test]
    fn r13_s5_graph_pagination_well_known_move_and_gmail_alias_label_modify() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-r13-s5-t5-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(allowed_api_origin("https://graph.microsoft.com.evil.test/v1.0/me").is_err());
        assert!(allowed_api_origin("https://gmail.googleapis.com.evil.test/gmail/v1").is_err());

        let db_path = dir.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE gmail_aliases (account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, provider_id TEXT NOT NULL, PRIMARY KEY (account_id, folder_path, uid, uid_validity));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES
               ('o1', 'u@outlook.com', 'u@outlook.com', 'outlook', 'oauth2', '/', 'graph', 1, 'outlook.office365.com', 993, 1),
               ('g1', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total) VALUES
               ('o1', 'INBOX', 'Inbox', 'inbox', 'AAMkInbox', 1, 1),
               ('o1', 'Deleted Items', 'Deleted Items', 'deleteditems', 'AAMkTrash', 0, 0),
               ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1),
               ('g1', 'Projects', 'Projects', '', 'Label_Projects', 1, 1);
             INSERT INTO gmail_messages VALUES ('g1', 'gm-alias-1', '[\"INBOX\",\"Label_Projects\",\"UNREAD\"]');
             INSERT INTO gmail_aliases VALUES
               ('g1', 'INBOX', 10, 1, 'gm-alias-1'),
               ('g1', 'Projects', 20, 1, 'gm-alias-1');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, unread, starred) VALUES
               ('mo1', 'o1', 'INBOX', 1, 1, '<mo1@example.test>', '', 1, 0),
               ('g1:INBOX:10', 'g1', 'INBOX', 10, 1, '', '', 1, 0),
               ('g1:Projects:20', 'g1', 'Projects', 20, 1, '', '', 1, 0);",
        )
        .unwrap();
        drop(conn);

        let evil_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let evil_hits_srv = Arc::clone(&evil_hits);
        let (evil_port, evil_stop, evil_srv) = spawn_mock_http_server(move |_m, _t, _b| {
            evil_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (200, json!({ "value": [] }).to_string())
        });

        let override_next_link: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let override_next_srv = Arc::clone(&override_next_link);
        let graph_port_holder: Arc<Mutex<u16>> = Arc::new(Mutex::new(0));
        let graph_port_srv = Arc::clone(&graph_port_holder);
        let (graph_port, graph_stop, graph_srv) = spawn_mock_http_server(
            move |method, target, body| {
                let my_port = *graph_port_srv.lock().unwrap();
                if method == "GET" && target == "/v1.0/me/mailFolders" {
                    let next = override_next_srv
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| {
                            format!("http://127.0.0.1:{my_port}/v1.0/me/mailFolders?$skiptoken=p2")
                        });
                    return (
                    200,
                    json!({
                        "value": [{ "id": "f_page1", "displayName": "Page1", "parentFolderId": "msgfolderroot" }],
                        "@odata.nextLink": next
                    })
                    .to_string(),
                );
                }
                if method == "GET" && target == "/v1.0/me/mailFolders?$skiptoken=p2" {
                    return (
                    200,
                    json!({
                        "value": [{ "id": "f_page2", "displayName": "Page2", "parentFolderId": "msgfolderroot" }]
                    })
                    .to_string(),
                );
                }
                if method == "PATCH" && target == "/v1.0/me/mailFolders/f_page2" {
                    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                    let name = parsed["displayName"].as_str().unwrap_or("Page2Renamed");
                    return (
                    200,
                    json!({ "id": "f_page2", "displayName": name, "parentFolderId": "msgfolderroot" })
                        .to_string(),
                );
                }
                if method == "GET" && target.starts_with("/v1.0/me/messages?$filter=") {
                    return (
                        200,
                        json!({ "value": [{ "id": "graph-m1", "parentFolderId": "AAMkInbox" }] })
                            .to_string(),
                    );
                }
                if method == "POST" && target == "/v1.0/me/messages/graph-m1/move" {
                    return (200, json!({ "id": "graph-m1-moved" }).to_string());
                }
                (404, "{}".to_string())
            },
        );
        *graph_port_holder.lock().unwrap() = graph_port;

        let gmail_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let gmail_paths_srv = Arc::clone(&gmail_paths);
        let (gmail_port, gmail_stop, gmail_srv) =
            spawn_mock_http_server(move |method, target, _body| {
                gmail_paths_srv
                    .lock()
                    .unwrap()
                    .push(format!("{method} {target}"));
                if method == "POST" && target == "/gmail/v1/users/me/messages/gm-alias-1/modify" {
                    return (
                        200,
                        json!({ "id": "gm-alias-1", "labelIds": ["INBOX", "STARRED", "UNREAD"] })
                            .to_string(),
                    );
                }
                (404, "{}".to_string())
            });

        let read_secret = move |key: &str| -> Result<Option<String>, String> {
            match key {
                "o1:bundle" | "o1:organize" => Ok(Some(
                    json!({
                        "accessToken": "tok-o1",
                        "apiBaseUrl": format!("http://127.0.0.1:{graph_port}/v1.0/me")
                    })
                    .to_string(),
                )),
                "g1" => Ok(Some(
                    json!({
                        "accessToken": "tok-g1",
                        "apiBaseUrl": format!("http://127.0.0.1:{gmail_port}/gmail/v1/users/me")
                    })
                    .to_string(),
                )),
                _ => Ok(None),
            }
        };

        // 1. Graph pagination + rename folder on page 2 + reject cross-origin/loop nextLink.
        let listed =
            handle_list_provider_folders(&dir, &json!({ "accountId": "o1" }), &read_secret)
                .unwrap();
        let names: Vec<&str> = listed["folders"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert_eq!(names, vec!["Page1", "Page2"]);

        let renamed = handle_rename_provider_folder(
            &dir,
            &json!({ "accountId": "o1", "folderId": "Page2", "name": "Page2Renamed" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(renamed["name"], json!("Page2Renamed"));

        for bad_next in [
            format!("http://127.0.0.1:{evil_port}/v1.0/me/mailFolders"),
            "https://graph.microsoft.com.evil.test/v1.0/me/mailFolders".to_string(),
            "https://gmail.googleapis.com/gmail/v1/users/me/labels".to_string(),
            format!("http://127.0.0.1:{graph_port}/v1.0/me/mailFolders"),
        ] {
            *override_next_link.lock().unwrap() = Some(bad_next);
            let err =
                handle_list_provider_folders(&dir, &json!({ "accountId": "o1" }), &read_secret)
                    .unwrap_err();
            assert_eq!(err.code, "PROVIDER_ERROR");
        }
        assert_eq!(evil_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 2. Graph moveProviderMessage well_known mapping ('deleteditems' -> 'Deleted Items').
        let moved = handle_move_provider_message(
            &dir,
            &json!({ "accountId": "o1", "emailId": "mo1", "destinationId": "deleteditems" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(moved["folderPath"], json!("Deleted Items"));

        let check = Connection::open(&db_path).unwrap();
        let mo1_fp: String = check
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'mo1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mo1_fp, "Deleted Items");
        let o1_inbox_counts: (i64, i64) = check
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'o1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let o1_trash_counts: (i64, i64) = check
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'o1' AND path = 'Deleted Items'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(o1_inbox_counts, (0, 0));
        assert_eq!(o1_trash_counts, (1, 1));
        drop(check);

        // 3. Gmail modifyMessageLabels with empty messages.gmail_id via gmail_aliases.
        let modified = handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:INBOX:10",
                "addLabelIds": ["STARRED"],
                "removeLabelIds": ["Label_Projects"]
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(modified["id"], json!("gm-alias-1"));
        assert_eq!(
            gmail_paths.lock().unwrap().as_slice(),
            &["POST /gmail/v1/users/me/messages/gm-alias-1/modify"]
        );

        let check = Connection::open(&db_path).unwrap();
        let projects_row_count: i64 = check
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'g1:Projects:20'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(projects_row_count, 0);
        let inbox_starred: i64 = check
            .query_row(
                "SELECT starred FROM messages WHERE id = 'g1:INBOX:10'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_starred, 1);
        let g1_inbox_counts: (i64, i64) = check
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let g1_proj_counts: (i64, i64) = check
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = 'Projects'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(g1_inbox_counts, (1, 1));
        assert_eq!(g1_proj_counts, (0, 0));

        evil_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        graph_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        gmail_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        evil_srv.join().unwrap();
        graph_srv.join().unwrap();
        gmail_srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3b_graph_excluded_from_cross_mailbox_copy_destination_and_source() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3b-copy-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let raw_msg = b"From: a@example.test\r\nSubject: W3b Copy\r\n\r\nBody\r\n";
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);"
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('src-imap', 'src@example.test', 'src@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', 993, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('dst-graph', 'dst@outlook.com', 'dst@outlook.com', 'outlook', 'oauth2', '/', 'graph', 0, 'outlook.office365.com', 993, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('src-graph', 'sg@outlook.com', 'sg@outlook.com', 'outlook', 'oauth2', '/', 'graph', 0, 'outlook.office365.com', 993, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts VALUES ('dst-imap', 'di@example.test', 'di@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', 993, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity) VALUES
              ('src-imap', 'INBOX', 'Inbox', 'inbox', '', 11),
              ('dst-graph', 'Archive', 'Archive', 'archive', 'graph-arch', 0),
              ('src-graph', 'INBOX', 'Inbox', 'inbox', 'graph-inbox', 7),
              ('dst-imap', 'Archive', 'Archive', 'archive', '', 22)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, unread, starred, is_draft, date_iso, raw_mime) VALUES
              ('m-imap', 'src-imap', 'INBOX', 10, 11, '<m1@example.test>', 0, 0, 0, '2026-12-08T10:00:00Z', ?1),
              ('m-graph-null', 'src-graph', 'INBOX', 42, 7, '<m2@example.test>', 0, 0, 0, '2026-12-08T10:00:00Z', NULL),
              ('m-graph-raw', 'src-graph', 'INBOX', 43, 7, '<m3@example.test>', 0, 0, 0, '2026-12-08T10:00:00Z', ?1)",
            rusqlite::params![raw_msg.as_slice()],
        )
        .unwrap();
        drop(conn);

        let http_hits = Arc::new(AtomicUsize::new(0));
        let http_hits_srv = Arc::clone(&http_hits);
        let (port, stop, srv) = spawn_mock_http_server(move |_m, _t, _b| {
            http_hits_srv.fetch_add(1, Ordering::SeqCst);
            (500, "{}".to_string())
        });

        let read_secret = |key: &str| -> Result<Option<String>, String> {
            match key {
                "dst-graph:organize" | "src-graph:organize" => Ok(Some(
                    json!({
                        "accessToken": "tok-graph",
                        "apiBaseUrl": format!("http://127.0.0.1:{port}/v1.0/me")
                    })
                    .to_string(),
                )),
                "dst-imap" | "src-imap" => Ok(Some(json!({ "password": "pw" }).to_string())),
                _ => Ok(None),
            }
        };

        struct SpyImap {
            calls: usize,
        }
        impl CrossMailboxImapTransport for SpyImap {
            fn connect_imap(
                &mut self,
                _req: &ImapConnectRequest,
            ) -> Result<ImapStreamSession, OpError> {
                self.calls += 1;
                Err(OpError::new("spy_imap_called", "should not dial IMAP"))
            }
        }
        let mut spy = SpyImap { calls: 0 };

        // 1. Account listing omits Graph accounts while keeping IMAP accounts.
        let list = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "destinations", "sourceAccountId": "src-imap" }),
            &read_secret,
            &mut spy,
        )
        .unwrap();
        let dest_ids: Vec<&str> = list["destinations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["accountId"].as_str())
            .collect();
        assert!(!dest_ids.contains(&"dst-graph"));
        assert!(!dest_ids.contains(&"src-graph"));
        assert!(dest_ids.contains(&"dst-imap"));

        // 2. Destination capability check reports copyEnabled=false for Graph destination and Graph source.
        let dest_graph = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "destinations",
                "destinationAccountId": "dst-graph",
                "items": [{ "emailId": "m-imap", "accountId": "src-imap" }]
            }),
            &read_secret,
            &mut spy,
        )
        .unwrap();
        assert_eq!(dest_graph["copyEnabled"], false);

        let src_graph_dest = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "destinations",
                "destinationAccountId": "dst-imap",
                "items": [{ "emailId": "m-graph-null", "accountId": "src-graph" }]
            }),
            &read_secret,
            &mut spy,
        )
        .unwrap();
        assert_eq!(src_graph_dest["copyEnabled"], false);

        // 3. Review & Move-review reject Graph destinations and Graph sources without network/IMAP calls.
        let rev_dst_err = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst-graph",
                "folderId": "Archive",
                "items": [{ "emailId": "m-imap", "accountId": "src-imap" }]
            }),
            &read_secret,
            &mut spy,
        )
        .unwrap_err();
        assert_eq!(rev_dst_err.code, "copy_unsupported");

        let move_rev_dst_err = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst-graph",
                "folderId": "Archive",
                "items": [{ "emailId": "m-imap", "accountId": "src-imap" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut spy,
        )
        .unwrap_err();
        assert_eq!(move_rev_dst_err.code, "copy_unsupported");

        for mid in ["m-graph-null", "m-graph-raw"] {
            let rev_src_err = handle_cross_mailbox_copy_with_transport(
                &dir,
                &json!({
                    "action": "review",
                    "destinationAccountId": "dst-imap",
                    "folderId": "Archive",
                    "items": [{ "emailId": mid, "accountId": "src-graph" }]
                }),
                &read_secret,
                &mut spy,
            )
            .unwrap_err();
            assert_eq!(rev_src_err.code, "copy_unsupported");
        }

        // 4. Even with pre-seeded copy tickets, copy action itself blocks Graph source/destination.
        {
            let mut store = review_store().lock().unwrap();
            let reg = store.entry(dir.clone()).or_default();
            reg.copy_reviews.insert(
                "forged-dst".into(),
                CopyReviewTicket {
                    id: "forged-dst".into(),
                    source_account_id: "src-imap".into(),
                    dest_account_id: "dst-graph".into(),
                    dest_folder_id: "Archive".into(),
                    sources: vec!["m-imap".into()],
                    created_at_secs: now_secs(),
                },
            );
            reg.copy_reviews.insert(
                "forged-src".into(),
                CopyReviewTicket {
                    id: "forged-src".into(),
                    source_account_id: "src-graph".into(),
                    dest_account_id: "dst-imap".into(),
                    dest_folder_id: "Archive".into(),
                    sources: vec!["m-graph-null".into()],
                    created_at_secs: now_secs(),
                },
            );
        }
        let copy_dst_err = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": "forged-dst", "emailId": "m-imap", "accountId": "src-imap" }),
            &read_secret,
            &mut spy,
        )
        .unwrap_err();
        assert_eq!(copy_dst_err.code, "copy_unsupported");

        let copy_src_err = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": "forged-src", "emailId": "m-graph-null", "accountId": "src-graph" }),
            &read_secret,
            &mut spy,
        )
        .unwrap_err();
        assert_eq!(copy_src_err.code, "copy_unsupported");

        // 5. Direct fetch_source_raw_bytes defense-in-depth refuses Graph without IMAP connect.
        let graph_acc = AccountRow {
            id: "src-graph".into(),
            email: "sg@outlook.com".into(),
            username: "sg@outlook.com".into(),
            profile: "outlook".into(),
            auth_kind: "oauth2".into(),
            delimiter: "/".into(),
            mail_transport: "graph".into(),
            gmail_generation: 0,
            imap_host: "outlook.office365.com".into(),
            imap_port: 993,
            imap_tls: true,
        };
        let graph_msg = MessageRow {
            id: "m-graph-null".into(),
            account_id: "src-graph".into(),
            folder_path: "INBOX".into(),
            uid: 42,
            uid_validity: 7,
            rfc_message_id: String::new(),
            gmail_id: String::new(),
            unread: false,
            starred: false,
            is_draft: false,
            draft_pending: false,
            date_iso: String::new(),
            raw_bytes: None,
        };
        let fetch_err = fetch_source_raw_bytes(
            &dir,
            &graph_acc,
            &graph_msg,
            "",
            &TestLoopbackEndpoints::default(),
            &read_secret,
            &mut spy,
        )
        .unwrap_err();
        assert_eq!(fetch_err.code, "copy_unsupported");

        assert_eq!(http_hits.load(Ordering::SeqCst), 0);
        assert_eq!(spy.calls, 0);

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3b_graph_move_provider_folder_blocks_system_cycles_and_collisions_locally() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3b-guards-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', parent_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             INSERT INTO accounts VALUES ('ms-1', 'u@outlook.com', 'u@outlook.com', 'outlook', 'oauth2', '/', 'graph', 0, 'outlook.office365.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, parent_id) VALUES
               ('ms-1', 'Inbox', 'Inbox', 'inbox', 'graph-inbox', ''),
               ('ms-1', 'Deleted Items', 'Deleted Items', '', 'graph-deleted', ''),
               ('ms-1', 'Projects', 'Projects', '', 'graph-proj', ''),
               ('ms-1', 'Projects/Sub', 'Sub', '', 'graph-sub', 'graph-proj'),
               ('ms-1', 'DetachedLeaf', 'DetachedLeaf', '', 'graph-detached', 'graph-sub'),
               ('ms-1', 'Archive', 'Archive', 'archive', 'graph-arch', ''),
               ('ms-1', 'Archive/Projects', 'Projects', '', 'graph-arch-proj', 'graph-arch');"
        )
        .unwrap();
        drop(conn);

        let http_hits = Arc::new(AtomicUsize::new(0));
        let http_hits_srv = Arc::clone(&http_hits);
        let (port, stop, srv) = spawn_mock_http_server(move |_m, _t, _b| {
            http_hits_srv.fetch_add(1, Ordering::SeqCst);
            (200, "{}".to_string())
        });
        let read_secret = |key: &str| -> Result<Option<String>, String> {
            match key {
                "ms-1:organize" => Ok(Some(
                    json!({
                        "accessToken": "tok-ms",
                        "apiBaseUrl": format!("http://127.0.0.1:{port}/v1.0/me")
                    })
                    .to_string(),
                )),
                _ => Ok(None),
            }
        };

        for sys_id in ["graph-inbox", "graph-deleted", "inbox", "msgfolderroot"] {
            let err = handle_move_provider_folder(
                &dir,
                &json!({ "accountId": "ms-1", "folderId": sys_id, "destinationId": "graph-arch" }),
                &read_secret,
                &mut |_, _| {},
            )
            .unwrap_err();
            assert_eq!(err.code, "unsupported", "expected unsupported for {sys_id}");
        }

        for cyc_dest in [
            "graph-proj",
            "Projects",
            "graph-sub",
            "Projects/Sub",
            "graph-detached",
        ] {
            let err = handle_move_provider_folder(
                &dir,
                &json!({ "accountId": "ms-1", "folderId": "graph-proj", "destinationId": cyc_dest }),
                &read_secret,
                &mut |_, _| {},
            )
            .unwrap_err();
            assert_eq!(err.code, "invalid", "expected cycle block for {cyc_dest}");
        }

        let collision_err = handle_move_provider_folder(
            &dir,
            &json!({ "accountId": "ms-1", "folderId": "graph-proj", "destinationId": "graph-arch" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(collision_err.code, "collision");

        assert_eq!(http_hits.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3b_graph_move_provider_folder_syncs_sqlite_folders_children_messages_and_parent_id() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3b-sync-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', parent_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('ms-1', 'u@outlook.com', 'u@outlook.com', 'outlook', 'oauth2', '/', 'graph', 0, 'outlook.office365.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, parent_id) VALUES
               ('ms-1', 'Inbox', 'Inbox', 'inbox', 'graph-inbox', NULL),
               ('ms-1', 'Projects', 'Projects', '', 'graph-proj', NULL),
               ('ms-1', 'Projects/Sub', 'Sub', '', 'graph-sub', 'graph-proj'),
               ('ms-1', 'ProjectsOther', 'ProjectsOther', '', 'graph-other', NULL),
               ('ms-1', 'Archive', 'Archive', 'archive', 'graph-arch', NULL);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, date_iso) VALUES
               ('m-proj', 'ms-1', 'Projects', 1, 1, '2026-12-08T10:00:00Z'),
               ('m-sub', 'ms-1', 'Projects/Sub', 2, 1, '2026-12-08T10:00:00Z'),
               ('m-other', 'ms-1', 'ProjectsOther', 3, 1, '2026-12-08T10:00:00Z');"
        )
        .unwrap();
        drop(conn);

        let (port, stop, srv) = spawn_mock_http_server(|method, target, body| {
            if method == "POST" && target == "/v1.0/me/mailFolders/graph-proj/move" {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let dest = parsed["destinationId"].as_str().unwrap_or("");
                return (
                    200,
                    json!({ "id": "graph-proj", "displayName": "Projects", "parentFolderId": dest })
                        .to_string(),
                );
            }
            (404, "{}".to_string())
        });
        let read_secret = |key: &str| -> Result<Option<String>, String> {
            match key {
                "ms-1:organize" => Ok(Some(
                    json!({
                        "accessToken": "tok-ms",
                        "apiBaseUrl": format!("http://127.0.0.1:{port}/v1.0/me")
                    })
                    .to_string(),
                )),
                _ => Ok(None),
            }
        };

        // 1. Move Projects -> Archive
        let mut events = Vec::new();
        let moved = handle_move_provider_folder(
            &dir,
            &json!({ "accountId": "ms-1", "folderId": "graph-proj", "destinationId": "graph-arch" }),
            &read_secret,
            &mut |ch, p| events.push((ch.to_string(), p)),
        )
        .unwrap();
        assert_eq!(moved["id"], json!("graph-proj"));
        assert!(events.iter().any(|(ch, _)| ch == "mail:accountsUpdated"));
        assert!(events
            .iter()
            .any(|(ch, p)| ch == "mail:folderManagementChanged" && p["accountId"] == "ms-1"));

        let check = Connection::open(dir.join("mail.sqlite")).unwrap();
        let folders: Vec<(String, String, Option<String>)> = check
            .prepare("SELECT path, provider_id, parent_id FROM folders WHERE account_id = 'ms-1' ORDER BY path")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            folders,
            vec![
                ("Archive".into(), "graph-arch".into(), None),
                (
                    "Archive/Projects".into(),
                    "graph-proj".into(),
                    Some("graph-arch".into())
                ),
                (
                    "Archive/Projects/Sub".into(),
                    "graph-sub".into(),
                    Some("graph-proj".into())
                ),
                ("Inbox".into(), "graph-inbox".into(), None),
                ("ProjectsOther".into(), "graph-other".into(), None),
            ]
        );
        let msgs: Vec<(String, String)> = check
            .prepare("SELECT id, folder_path FROM messages WHERE account_id = 'ms-1' ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            msgs,
            vec![
                ("m-other".into(), "ProjectsOther".into()),
                ("m-proj".into(), "Archive/Projects".into()),
                ("m-sub".into(), "Archive/Projects/Sub".into()),
            ]
        );
        drop(check);

        // 2. Unnest Archive/Projects -> top level ("")
        let unnested = handle_move_provider_folder(
            &dir,
            &json!({ "accountId": "ms-1", "folderId": "graph-proj", "destinationId": "" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(unnested["parentId"], json!("msgfolderroot"));

        let check = Connection::open(dir.join("mail.sqlite")).unwrap();
        let proj_parent: Option<String> = check
            .query_row(
                "SELECT parent_id FROM folders WHERE account_id = 'ms-1' AND path = 'Projects'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(proj_parent, None);
        let sub_exists: i64 = check
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'ms-1' AND path = 'Projects/Sub'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sub_exists, 1);
        let msgs_after: Vec<(String, String)> = check
            .prepare("SELECT id, folder_path FROM messages WHERE account_id = 'ms-1' ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            msgs_after,
            vec![
                ("m-other".into(), "ProjectsOther".into()),
                ("m-proj".into(), "Projects".into()),
                ("m-sub".into(), "Projects/Sub".into()),
            ]
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3b_graph_move_provider_folder_remote_lookup_blocks_uncached_system_and_cycle() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3b-remote-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             INSERT INTO accounts VALUES ('ms-1', 'u@outlook.com', 'u@outlook.com', 'outlook', 'oauth2', '/', 'graph', 0, 'outlook.office365.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
               ('ms-1', 'Projects', 'Projects', '', 'graph-proj');"
        )
        .unwrap();
        drop(conn);

        let move_hits = Arc::new(AtomicUsize::new(0));
        let move_hits_srv = Arc::clone(&move_hits);
        let (port, stop, srv) = spawn_mock_http_server(move |method, target, _body| {
            if method == "GET" && target == "/v1.0/me/mailFolders/graph-remote-sys" {
                return (
                    200,
                    json!({ "id": "graph-remote-sys", "displayName": "Sent Items", "wellKnownName": "sentitems" })
                        .to_string(),
                );
            }
            if method == "GET" && target == "/v1.0/me/mailFolders/graph-remote-sub" {
                return (
                    200,
                    json!({ "id": "graph-remote-sub", "displayName": "Sub", "parentFolderId": "graph-proj" })
                        .to_string(),
                );
            }
            if method == "POST" && target.ends_with("/move") {
                move_hits_srv.fetch_add(1, Ordering::SeqCst);
                return (200, "{}".to_string());
            }
            (404, "{}".to_string())
        });
        let read_secret = |key: &str| -> Result<Option<String>, String> {
            match key {
                "ms-1:organize" => Ok(Some(
                    json!({
                        "accessToken": "tok-ms",
                        "apiBaseUrl": format!("http://127.0.0.1:{port}/v1.0/me")
                    })
                    .to_string(),
                )),
                _ => Ok(None),
            }
        };

        let sys_err = handle_move_provider_folder(
            &dir,
            &json!({ "accountId": "ms-1", "folderId": "graph-remote-sys", "destinationId": "" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(sys_err.code, "unsupported");

        let cyc_err = handle_move_provider_folder(
            &dir,
            &json!({ "accountId": "ms-1", "folderId": "graph-proj", "destinationId": "graph-remote-sub" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(cyc_err.code, "invalid");
        assert_eq!(move_hits.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_receipt_matches_move_verifies_full_identity_and_destination() {
        let raw = b"Message-ID: <id-1@example.com>\r\nSubject: Check\r\n\r\nhello";
        let raw_sha = sha256_hex(raw);
        let msg = MessageRow {
            id: "m1".to_string(),
            account_id: "src-1".to_string(),
            folder_path: "INBOX".to_string(),
            uid: 42,
            uid_validity: 7,
            rfc_message_id: "<id-1@example.com>".to_string(),
            gmail_id: "gm-42".to_string(),
            unread: false,
            starred: false,
            is_draft: false,
            draft_pending: false,
            date_iso: "2026-12-20T00:00:00Z".to_string(),
            raw_bytes: None,
        };
        let dest_key = sha256_hex(b"dst-1:Archive");
        let src_key = sha256_hex(format!("src-1:INBOX:42:gm-42:{raw_sha}").as_bytes());
        let copy_key = sha256_hex(format!("{src_key}:{dest_key}").as_bytes());
        let good = json!({
            "id": "copy-1",
            "copyKey": copy_key,
            "sourceKey": src_key,
            "destinationKey": dest_key,
            "rawSha": raw_sha,
            "source": {
                "accountId": "src-1",
                "emailId": "m1",
                "folderPath": "INBOX",
                "uid": 42,
                "uidValidity": 7,
                "providerId": "gm-42",
            },
            "destination": {
                "accountId": "dst-1",
                "folderId": "Archive",
            }
        });
        assert!(copy_receipt_matches_move(
            &good, "copy-1", &dest_key, "dst-1", "Archive", &msg, "gm-42"
        ));

        let mut bad_uid = good.clone();
        bad_uid["source"]["uid"] = json!(99);
        assert!(!copy_receipt_matches_move(
            &bad_uid, "copy-1", &dest_key, "dst-1", "Archive", &msg, "gm-42"
        ));

        let mut bad_uv = good.clone();
        bad_uv["source"]["uidValidity"] = json!(8);
        assert!(!copy_receipt_matches_move(
            &bad_uv, "copy-1", &dest_key, "dst-1", "Archive", &msg, "gm-42"
        ));

        let mut bad_provider = good.clone();
        bad_provider["source"]["providerId"] = json!("gm-other");
        assert!(!copy_receipt_matches_move(
            &bad_provider, "copy-1", &dest_key, "dst-1", "Archive", &msg, "gm-42"
        ));

        let mut bad_dest = good.clone();
        bad_dest["destination"]["folderId"] = json!("Other");
        assert!(!copy_receipt_matches_move(
            &bad_dest, "copy-1", &dest_key, "dst-1", "Archive", &msg, "gm-42"
        ));
    }

    #[test]
    fn move_review_matches_verified_receipt_by_provider_id_without_raw_mime() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-move-review-noraw-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);
             INSERT INTO accounts VALUES
               ('g1', 'g1@gmail.com', 'g1@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, '', 993, 1),
               ('dst', 'dst@gmail.com', 'dst@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, '', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity) VALUES
               ('g1', 'Clients', 'Clients', '', 'Label_Clients', 1),
               ('dst', 'Archive', 'Archive', '', 'Label_Archive', 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, raw_mime) VALUES
               ('m1', 'g1', 'Clients', 10, 7, '<m1@g>', 'gm1', NULL);",
        )
        .unwrap();
        drop(conn);

        let copy_db = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
        let raw_sha = sha256_hex(b"From: g1@gmail.com\r\nSubject: No Raw\r\n\r\nBody\r\n");
        let src_key = sha256_hex(format!("g1:Clients:10:gm1:{raw_sha}").as_bytes());
        let dest_key = sha256_hex(b"dst:Archive");
        let copy_key = sha256_hex(format!("{src_key}:{dest_key}").as_bytes());
        let valid_body = json!({
            "id": "copy-noraw-valid",
            "copyKey": copy_key,
            "sourceKey": src_key,
            "destinationKey": dest_key,
            "phase": "verified",
            "rawSha": raw_sha,
            "source": {
                "accountId": "g1",
                "emailId": "m1",
                "folderPath": "Clients",
                "uid": 10,
                "uidValidity": 7,
                "providerId": "gm1"
            },
            "destination": { "accountId": "dst", "folderId": "Archive" }
        });
        save_copy_receipt(
            &copy_db,
            "copy-noraw-valid",
            &copy_key,
            &src_key,
            &dest_key,
            CopyPhase::Verified,
            1_000,
            &valid_body,
        )
        .unwrap();
        // Newer receipt with matching source/destination but wrong copyKey must be skipped.
        let mut bad_body = valid_body.clone();
        bad_body["id"] = json!("copy-noraw-badkey");
        bad_body["copyKey"] = json!("deadbeef");
        save_copy_receipt(
            &copy_db,
            "copy-noraw-badkey",
            "deadbeef",
            &src_key,
            &dest_key,
            CopyPhase::Verified,
            2_000,
            &bad_body,
        )
        .unwrap();
        drop(copy_db);

        let read_secret = |_k: &str| Ok(None);
        let mut plaintext = PlaintextImapTransport {
            read_secret: &read_secret,
        };
        let rev = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Label_Archive",
                "items": [{ "emailId": "m1", "accountId": "g1" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut plaintext,
        )
        .unwrap();
        assert_eq!(rev["folderId"], "Archive");
        assert_eq!(rev["entries"][0]["copyReceiptId"], "copy-noraw-valid");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imap_uid_move_returns_move_unknown_on_write_failure() {
        struct FailingWriteStream;
        impl Read for FailingWriteStream {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Ok(0)
            }
        }
        impl Write for FailingWriteStream {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "write failed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut client = ImapClient {
            reader: BufReader::new(Box::new(FailingWriteStream)),
            tag_seq: 0,
            capabilities: vec!["MOVE".to_string()],
        };
        let err = client.uid_move(42, "Trash").unwrap_err();
        assert_eq!(err.code, "move_unknown");
    }

    #[test]
    fn handle_move_folder_aborts_on_failed_or_empty_folder_list() {
        use std::sync::atomic::Ordering;
        for (list_status, list_body) in [
            (500u16, json!({ "error": "boom" }).to_string()),
            (200u16, json!({ "folders": [] }).to_string()),
        ] {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir()
                .join(format!("morrow-1403-move-empty-{list_status}-{unique}"));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let db_path = dir.join("mail.sqlite");
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
                 CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO accounts VALUES ('acc1', 'u@example.test', 'u@example.test', 'custom', 'password', '/', 'imap', 0, 'imap.example.test', 993, 1);
                 INSERT INTO folders (account_id, path, name) VALUES ('acc1', 'Archive', 'Archive'), ('acc1', 'Projects', 'Projects');
                 INSERT INTO messages (id, account_id, folder_path, uid) VALUES ('m1', 'acc1', 'Projects', 1);",
            )
            .unwrap();
            drop(conn);

            let (port, stop, srv) = spawn_mock_http_server(move |_m, target, _b| {
                if target.contains("/imap/renameFolder") {
                    (200, json!({ "ok": true }).to_string())
                } else {
                    (list_status, list_body.clone())
                }
            });
            let secret = json!({
                "accessToken": "tok-mv",
                "apiBaseUrl": format!("http://127.0.0.1:{port}/v1.0/me")
            })
            .to_string();
            let read_secret = |_k: &str| Ok(Some(secret.clone()));
            let err = handle_move_folder(
                &dir,
                &json!({
                    "accountId": "acc1",
                    "folderId": "Projects",
                    "destinationId": "Archive"
                }),
                &read_secret,
                &mut |_, _| {},
            )
            .unwrap_err();
            assert_eq!(err.code, "partial");

            let check = Connection::open(&db_path).unwrap();
            let m1_folder: String = check
                .query_row("SELECT folder_path FROM messages WHERE id = 'm1'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(m1_folder, "Projects");

            stop.store(true, Ordering::SeqCst);
            srv.join().unwrap();
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn handle_move_provider_folder_rejects_empty_or_whitespace_provider_id() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-1403-provider-empty-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', parent_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             INSERT INTO accounts VALUES ('g1', 'g@example.com', 'g@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, provider_id) VALUES ('g1', 'Unrelated', 'Unrelated', ''), ('g1', 'Work', 'Work', '');",
        )
        .unwrap();
        drop(conn);

        let patch_hits = Arc::new(AtomicUsize::new(0));
        let patch_hits_srv = Arc::clone(&patch_hits);
        let (port, stop, srv) = spawn_mock_http_server(move |method, target, _b| {
            if method == "GET" && target.ends_with("/labels") {
                return (
                    200,
                    json!({
                        "labels": [
                            { "id": "", "name": "Work", "type": "user" },
                            { "id": "lbl-arch", "name": "Archive", "type": "user" }
                        ]
                    })
                    .to_string(),
                );
            }
            if method == "PATCH" {
                patch_hits_srv.fetch_add(1, Ordering::SeqCst);
            }
            (200, "{}".to_string())
        });
        let secret = json!({
            "accessToken": "tok-g",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));

        for bad_id in ["", "   "] {
            let err = handle_move_provider_folder(
                &dir,
                &json!({ "accountId": "g1", "folderId": bad_id, "destinationId": "lbl-arch" }),
                &read_secret,
                &mut |_, _| {},
            )
            .unwrap_err();
            assert_eq!(err.code, "invalid");
        }

        let err = handle_move_provider_folder(
            &dir,
            &json!({ "accountId": "g1", "folderId": "Work", "destinationId": "lbl-arch" }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid");
        assert_eq!(patch_hits.load(Ordering::SeqCst), 0);

        let check = Connection::open(&db_path).unwrap();
        let first_path: String = check
            .query_row(
                "SELECT path FROM folders WHERE account_id = 'g1' AND path = 'Unrelated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(first_path, "Unrelated");

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_local_message_opens_readonly_without_creating_or_changing_journal_mode() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let missing_dir = std::env::temp_dir().join(format!("morrow-1403-local-missing-{unique}"));
        let _ = fs::remove_dir_all(&missing_dir);
        fs::create_dir_all(&missing_dir).unwrap();
        assert!(load_local_message(&missing_dir, "local-message:1")
            .unwrap()
            .is_none());
        assert!(!missing_dir.join("local-folders.sqlite").exists());
        let _ = fs::remove_dir_all(&missing_dir);

        let wal_dir = std::env::temp_dir().join(format!("morrow-1403-local-wal-{unique}"));
        let _ = fs::remove_dir_all(&wal_dir);
        fs::create_dir_all(&wal_dir).unwrap();
        let db_path = wal_dir.join("local-folders.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        let mode_before: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode_before.to_ascii_lowercase(), "wal");
        conn.execute_batch(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT, info TEXT, raw BLOB, unread INTEGER, starred INTEGER);
             INSERT INTO messages (id, folder_id, info, raw, unread, starred) VALUES ('local-message:1', 'local:inbox', '{\"messageId\":\"<1@local>\"}', X'6869', 1, 0);",
        )
        .unwrap();
        drop(conn);

        let loaded = load_local_message(&wal_dir, "local-message:1")
            .unwrap()
            .expect("expected local message");
        assert_eq!(loaded.id, "local-message:1");
        assert_eq!(loaded.raw_bytes.as_deref(), Some(b"hi".as_slice()));

        let verify = Connection::open(&db_path).unwrap();
        let mode_after: String = verify
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode_after.to_ascii_lowercase(), "wal");
        drop(verify);
        let _ = fs::remove_dir_all(&wal_dir);
    }

    fn spawn_mock_http_server_with_auth(
        handler: impl Fn(&str, &str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                let mut auth_hdr = String::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    } else if lower.starts_with("authorization:") {
                        if let Some((_, val)) = h.split_once(':') {
                            auth_hdr = val.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");
                let body_str = String::from_utf8_lossy(&body);
                let (status, resp) = handler(method, target, &auth_hdr, &body_str);
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });
        (port, stop, srv)
    }

    #[test]
    fn gmail_copy_and_move_4xx_without_operation_issued_stay_retryable_and_refresh_on_401() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-oauth-4xx-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("google-oauth.json"),
            json!({ "installed": { "client_id": "cid-test", "client_secret": "csec-test" } })
                .to_string(),
        )
        .unwrap();

        let raw_msg = b"From: alice@example.com\r\nTo: bob@example.com\r\nMessage-ID: <m1@example.com>\r\nDate: Tue, 10 Mar 2026 10:00:00 +0000\r\nSubject: Hi\r\n\r\nHello world\r\n";
        let raw_b64 = base64_url_encode(raw_msg);

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);
             INSERT INTO accounts VALUES ('src', 'src@example.com', 'src@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO accounts VALUES ('dst', 'dst@example.com', 'dst@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES ('src', 'INBOX', 'Inbox', 'inbox', 'INBOX'), ('dst', 'Archive', 'Archive', '', 'lbl-arch');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, rfc_message_id, gmail_id, date_iso, unread, starred, is_draft) VALUES ('m1', 'src', 'INBOX', 1, 1, '<m1@example.com>', 'gm-src-1', '2026-03-10T10:00:00Z', 1, 0, 0);",
        )
        .unwrap();
        db.execute("UPDATE messages SET raw_mime = ?1 WHERE id = 'm1'", [raw_msg.as_slice()])
            .unwrap();
        drop(db);

        let import_calls = Arc::new(AtomicUsize::new(0));
        let import_calls_srv = Arc::clone(&import_calls);
        let modify_calls = Arc::new(AtomicUsize::new(0));
        let modify_calls_srv = Arc::clone(&modify_calls);
        let raw_b64_srv = raw_b64.clone();

        let (api_port, api_stop, api_srv) = spawn_mock_http_server_with_auth(
            move |method, target, auth, _body| {
                if method == "POST" && target.contains("/messages/import") {
                    let n = import_calls_srv.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Deterministic 400 from real Gmail (no operationIssued field)
                        return (
                            400,
                            json!({ "error": { "code": 400, "message": "Bad Request" } })
                                .to_string(),
                        );
                    }
                    if auth == "Bearer expired-dst" {
                        return (
                            401,
                            json!({ "error": { "code": 401, "message": "Invalid Credentials" } })
                                .to_string(),
                        );
                    }
                    assert_eq!(auth, "Bearer fresh-tok");
                    return (
                        200,
                        json!({ "id": "gm-dst-1", "labelIds": ["lbl-arch", "UNREAD"] }).to_string(),
                    );
                }
                if method == "GET" && target.contains("/messages/gm-dst-1?format=raw") {
                    if auth == "Bearer expired-dst" {
                        return (
                            401,
                            json!({ "error": { "code": 401, "message": "Invalid Credentials" } })
                                .to_string(),
                        );
                    }
                    assert_eq!(auth, "Bearer fresh-tok");
                    return (
                        200,
                        json!({
                            "id": "gm-dst-1",
                            "raw": raw_b64_srv,
                            "labelIds": ["lbl-arch", "UNREAD"]
                        })
                        .to_string(),
                    );
                }
                if method == "GET" && target.contains("/messages/gm-dst-1?format=metadata") {
                    assert_eq!(auth, "Bearer fresh-tok");
                    return (
                        200,
                        json!({
                            "id": "gm-dst-1",
                            "labelIds": ["lbl-arch", "UNREAD"]
                        })
                        .to_string(),
                    );
                }
                if method == "POST" && target.contains("/messages/gm-src-1/modify") {
                    let n = modify_calls_srv.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Deterministic 403 from real Gmail (no operationIssued field)
                        return (
                            403,
                            json!({ "error": { "code": 403, "message": "Insufficient Permission" } })
                                .to_string(),
                        );
                    }
                    if auth == "Bearer expired-src" {
                        return (
                            401,
                            json!({ "error": { "code": 401, "message": "Invalid Credentials" } })
                                .to_string(),
                        );
                    }
                    assert_eq!(auth, "Bearer fresh-tok");
                    return (200, json!({ "id": "gm-src-1", "labelIds": [] }).to_string());
                }
                if method == "GET" && target.contains("/messages/gm-src-1?format=metadata") {
                    assert_eq!(auth, "Bearer fresh-tok");
                    return (200, json!({ "id": "gm-src-1", "labelIds": [] }).to_string());
                }
                (404, "{}".to_string())
            },
        );

        let (tok_port, tok_stop, tok_srv) = spawn_mock_http_server(move |_m, target, _b| {
            if target == "/token" {
                (
                    200,
                    json!({ "access_token": "fresh-tok", "expires_in": 3600 }).to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        });

        set_test_loopback(Some(json!({ "tokenPort": tok_port })));

        let src_sec = json!({
            "accessToken": "expired-src",
            "refreshToken": "rt-src",
            "apiBaseUrl": format!("http://127.0.0.1:{api_port}/gmail/v1/users/me")
        })
        .to_string();
        let dst_sec = json!({
            "accessToken": "expired-dst",
            "refreshToken": "rt-dst",
            "apiBaseUrl": format!("http://127.0.0.1:{api_port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = move |k: &str| {
            if k.starts_with("src") {
                Ok(Some(src_sec.clone()))
            } else if k.starts_with("dst") {
                Ok(Some(dst_sec.clone()))
            } else {
                Ok(None)
            }
        };

        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };
        let copy_rev = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Archive",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut transport,
        )
        .unwrap();
        let copy_rid = copy_rev["reviewId"].as_str().unwrap().to_string();

        // 1st Copy attempt hits real Gmail 400 (no operationIssued) -> must be copy_rejected + not_uploaded (retryable)
        let err1 = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": copy_rid, "emailId": "m1", "accountId": "src" }),
            &read_secret,
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(err1.code, "copy_rejected");
        let cdb = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
        let phase_after_400: String = cdb
            .query_row("SELECT phase FROM mailbox_copies LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(phase_after_400, "not_uploaded");
        drop(cdb);

        // 2nd Copy attempt hits 401 -> refreshes token -> succeeds as copied/verified
        let copy_ok = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({ "action": "copy", "reviewId": copy_rid, "emailId": "m1", "accountId": "src" }),
            &read_secret,
            &mut transport,
        )
        .unwrap();
        assert_eq!(copy_ok["status"], "copied");
        assert_eq!(copy_ok["phase"], "verified");

        // Move review
        let move_rev = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Archive",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        let move_rid = move_rev["reviewId"].as_str().unwrap().to_string();

        // 1st Move attempt hits real Gmail 403 (no operationIssued) -> must be not_trashed (retryable)
        let mv1 = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "move",
                "reviewId": move_rid,
                "emailId": "m1",
                "accountId": "src",
                "confirmed": true
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        assert_eq!(mv1["phase"], "not_trashed");

        // 2nd Move attempt hits 401 -> refreshes token -> succeeds as moved/source_trashed
        let mv2 = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "move",
                "reviewId": move_rid,
                "emailId": "m1",
                "accountId": "src",
                "confirmed": true
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        assert_eq!(mv2["status"], "moved");
        assert_eq!(mv2["phase"], "source_trashed");

        set_test_loopback(None);
        api_stop.store(true, Ordering::SeqCst);
        tok_stop.store(true, Ordering::SeqCst);
        api_srv.join().unwrap();
        tok_srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_management_create_gmail_label_refreshes_on_401() {
        use std::sync::atomic::Ordering;
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-label-create-401-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("google-oauth.json"),
            json!({ "installed": { "client_id": "cid-lbl", "client_secret": "csec-lbl" } })
                .to_string(),
        )
        .unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             INSERT INTO accounts VALUES ('g1', 'g@example.com', 'g@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);",
        )
        .unwrap();
        drop(db);

        let (api_port, api_stop, api_srv) =
            spawn_mock_http_server_with_auth(move |method, target, auth, _body| {
                if method == "POST" && target.ends_with("/labels") {
                    if auth == "Bearer stale-lbl-tok" {
                        return (
                            401,
                            json!({ "error": { "code": 401, "message": "Invalid Credentials" } })
                                .to_string(),
                        );
                    }
                    assert_eq!(auth, "Bearer fresh-lbl-tok");
                    return (
                        200,
                        json!({ "id": "lbl-new", "name": "Projects" }).to_string(),
                    );
                }
                (404, "{}".to_string())
            });
        let (tok_port, tok_stop, tok_srv) = spawn_mock_http_server(move |_m, target, _b| {
            if target == "/token" {
                (
                    200,
                    json!({ "access_token": "fresh-lbl-tok", "expires_in": 3600 }).to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        });

        set_test_loopback(Some(json!({ "tokenPort": tok_port })));
        let sec = json!({
            "accessToken": "stale-lbl-tok",
            "refreshToken": "rt-lbl",
            "apiBaseUrl": format!("http://127.0.0.1:{api_port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = move |_k: &str| Ok(Some(sec.clone()));

        let res = handle_folder_management(
            &dir,
            &json!({
                "action": "create",
                "accountId": "g1",
                "expectedEpoch": 1,
                "name": "Projects"
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(res["created"], true);
        assert_eq!(res["id"], "lbl-new");

        set_test_loopback(None);
        api_stop.store(true, Ordering::SeqCst);
        tok_stop.store(true, Ordering::SeqCst);
        api_srv.join().unwrap();
        tok_srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_copy_call_does_not_clobber_inflight_unverified_receipt() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir1 = std::env::temp_dir().join(format!("morrow-copy-guard-1-{unique}"));
        let dir2 = std::env::temp_dir().join(format!("morrow-copy-guard-2-{unique}"));
        for d in [&dir1, &dir2] {
            let _ = fs::remove_dir_all(d);
            fs::create_dir_all(d).unwrap();
            let db = Connection::open(d.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
                 CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
                 INSERT INTO accounts VALUES ('a1', 'a1@example.com', 'a1@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);",
            )
            .unwrap();
        }

        let read_secret = |_k: &str| Ok(None);
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        // 1. First call on dir1 runs initial recovery guard.
        let _ = handle_cross_mailbox_copy_with_transport(
            &dir1,
            &json!({ "action": "destinations", "sourceAccountId": "a1" }),
            &read_secret,
            &mut transport,
        )
        .unwrap();

        // 2. Simulate an in-flight copy inserting an Unverified receipt into dir1.
        let cdb1 = open_copy_journal(&dir1.join("copy-recovery.sqlite")).unwrap();
        let body1 = json!({ "id": "cp-inflight", "phase": "unverified", "updatedAt": 100 }).to_string();
        cdb1.execute(
            "INSERT INTO mailbox_copies (id, copy_key, source_key, destination_key, phase, updated_at, body, sha)
             VALUES ('cp-inflight', 'ck1', 'sk1', 'dk1', 'unverified', 100, ?1, ?2)",
            params![body1, sha256_hex(body1.as_bytes())],
        )
        .unwrap();

        // 3. Concurrent call on dir1 must NOT clobber in-flight Unverified -> Unknown.
        let _ = handle_cross_mailbox_copy_with_transport(
            &dir1,
            &json!({ "action": "destinations", "sourceAccountId": "a1" }),
            &read_secret,
            &mut transport,
        )
        .unwrap();
        let phase1: String = cdb1
            .query_row("SELECT phase FROM mailbox_copies WHERE id = 'cp-inflight'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(phase1, "unverified");
        drop(cdb1);

        // 4. Separate dir2 with a pre-existing Unverified row MUST still recover to Unknown on first call.
        let cdb2 = open_copy_journal(&dir2.join("copy-recovery.sqlite")).unwrap();
        let body2 = json!({ "id": "cp-crashed", "phase": "unverified", "updatedAt": 100 }).to_string();
        cdb2.execute(
            "INSERT INTO mailbox_copies (id, copy_key, source_key, destination_key, phase, updated_at, body, sha)
             VALUES ('cp-crashed', 'ck2', 'sk2', 'dk2', 'unverified', 100, ?1, ?2)",
            params![body2, sha256_hex(body2.as_bytes())],
        )
        .unwrap();
        let _ = handle_cross_mailbox_copy_with_transport(
            &dir2,
            &json!({ "action": "destinations", "sourceAccountId": "a1" }),
            &read_secret,
            &mut transport,
        )
        .unwrap();
        let phase2: String = cdb2
            .query_row("SELECT phase FROM mailbox_copies WHERE id = 'cp-crashed'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(phase2, "unknown");
        drop(cdb2);

        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn folder_management_list_reloads_folders_after_due_gmail_deletion() {
        use std::sync::atomic::Ordering;
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-list-reload-del-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             INSERT INTO accounts VALUES ('g1', 'g@example.com', 'g@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX'), ('g1', 'OldLabel', 'OldLabel', '', 'lbl-old');",
        )
        .unwrap();
        drop(db);

        let (api_port, api_stop, api_srv) = spawn_mock_http_server(move |method, target, _b| {
            if method == "DELETE" && target.ends_with("/labels/lbl-old") {
                return (204, String::new());
            }
            (404, "{}".to_string())
        });

        let sec = json!({
            "accessToken": "tok-del",
            "apiBaseUrl": format!("http://127.0.0.1:{api_port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = move |_k: &str| Ok(Some(sec.clone()));

        // Initialize folder journal recovery first so our due pending op isn't paused as a restart leftover.
        let _ = handle_folder_management(
            &dir,
            &json!({ "action": "list", "accountId": "g1", "expectedEpoch": 1 }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();

        let journal = open_folder_journal(&dir.join("folder-recovery.sqlite")).unwrap();
        let op_body = json!({
            "id": "op-due-1",
            "accountId": "g1",
            "sourceId": "lbl-old",
            "providerId": "lbl-old",
            "folderPath": "OldLabel",
            "phase": "pending",
            "deadlineMs": 1,
            "updatedAt": 1,
            "canUndo": true
        })
        .to_string();
        journal
            .execute(
                "INSERT INTO folder_operations (id, account_id, source_id, phase, updated_at, body, sha) VALUES ('op-due-1', 'g1', 'lbl-old', 'pending', 1, ?1, ?2)",
                params![op_body, sha256_hex(op_body.as_bytes())],
            )
            .unwrap();
        drop(journal);

        let list_res = handle_folder_management(
            &dir,
            &json!({ "action": "list", "accountId": "g1", "expectedEpoch": 1 }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        let folder_names: Vec<&str> = list_res["folders"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f.get("name").and_then(Value::as_str))
            .collect();
        assert!(
            !folder_names.contains(&"OldLabel"),
            "deleted label must not appear in returned list: {folder_names:?}"
        );

        api_stop.store(true, Ordering::SeqCst);
        api_srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_mailbox_move_review_enforces_destination_permission_owner_and_same_mailbox() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-move-review-gates-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('src', 'src@example.com', 'src@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO accounts VALUES ('dst', 'dst@example.com', 'dst@example.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
                 ('src', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                 ('src', 'Work', 'Work', '', 'lbl-work'),
                 ('dst', 'Trash', 'Trash', 'trash', 'TRASH'),
                 ('dst', 'Archive', 'Archive', '', 'lbl-arch');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, gmail_id) VALUES ('m1', 'src', 'INBOX', 1, 1, 'gm-1');",
        )
        .unwrap();
        drop(db);

        let read_secret = |_k: &str| Ok(None);
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        // 1. Mismatched destinationOwner.accountId -> move_conflict
        let err_owner = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "destinationOwner": { "accountId": "other" },
                "folderId": "Archive",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(err_owner.code, "move_conflict");

        // 2. Protected Trash destination folder -> move_unsupported
        let err_perm = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "Trash",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(err_perm.code, "move_unsupported");

        // 3. Same mailbox (src -> src) -> move_unsupported
        let err_same = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "src",
                "folderId": "Work",
                "items": [{ "emailId": "m1", "accountId": "src" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(err_same.code, "move_unsupported");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w5_rust_2_gmail_untrash_and_unspam_restore_inbox_and_user_labels_from_result() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w5-untrash-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('g1', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total) VALUES
               ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1),
               ('g1', 'Work', 'Work', '', 'Label_work', 1, 1),
               ('g1', 'Other', 'Other', '', 'Label_other', 0, 0),
               ('g1', '[Gmail]/All Mail', 'All Mail', 'all', '__gmail_all__', 1, 1),
               ('g1', '[Gmail]/Trash', 'Trash', 'trash', 'TRASH', 0, 0),
               ('g1', 'SPAM', 'Spam', 'junkemail', 'SPAM', 0, 0);
             INSERT INTO gmail_messages VALUES ('g1', 'gm-u1', '[\"INBOX\",\"Label_work\",\"UNREAD\",\"STARRED\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, gmail_id, subject, unread, starred) VALUES
               ('g1:INBOX:gm-u1', 'g1', 'INBOX', 10, 1, 'th-1', 'gm-u1', 'Important', 1, 1),
               ('g1:Work:gm-u1', 'g1', 'Work', 10, 1, 'th-1', 'gm-u1', 'Important', 1, 1),
               ('g1:[Gmail]/All Mail:gm-u1', 'g1', '[Gmail]/All Mail', 10, 1, 'th-1', 'gm-u1', 'Important', 1, 1);",
        )
        .unwrap();
        drop(conn);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            let mut in_trash = false;
            let mut in_spam = false;
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let body_val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                if let Some(adds) = body_val["addLabelIds"].as_array() {
                    if adds.iter().any(|x| x == "TRASH") {
                        in_trash = true;
                    }
                    if adds.iter().any(|x| x == "SPAM") {
                        in_spam = true;
                    }
                }
                if let Some(rems) = body_val["removeLabelIds"].as_array() {
                    if rems.iter().any(|x| x == "TRASH") {
                        in_trash = false;
                    }
                    if rems.iter().any(|x| x == "SPAM") {
                        in_spam = false;
                    }
                }
                let mut labels = vec!["INBOX", "Label_work", "UNREAD", "STARRED"];
                if in_trash {
                    labels.push("TRASH");
                }
                if in_spam {
                    labels.push("SPAM");
                }
                let resp = json!({ "id": "gm-u1", "labelIds": labels }).to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let secret = json!({
            "accessToken": "tok-untrash",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret.clone()));

        // 1. Move to Trash: removes INBOX, Work, All Mail local rows; creates Trash row.
        handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:INBOX:gm-u1",
                "addLabelIds": ["TRASH"],
                "removeLabelIds": []
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();

        let count_in = |fp: &str| -> i64 {
            let c = Connection::open(dir.join("mail.sqlite")).unwrap();
            c.query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g1' AND folder_path = ?1",
                [fp],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count_in("[Gmail]/Trash"), 1);
        assert_eq!(count_in("INBOX"), 0);
        assert_eq!(count_in("Work"), 0);
        assert_eq!(count_in("[Gmail]/All Mail"), 0);

        // 2. Untrash with empty addLabelIds: must restore INBOX, Work, and All Mail from result.labelIds.
        handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:[Gmail]/Trash:gm-u1",
                "addLabelIds": [],
                "removeLabelIds": ["TRASH"]
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();

        assert_eq!(count_in("[Gmail]/Trash"), 0);
        assert_eq!(count_in("INBOX"), 1, "INBOX row must be restored on untrash");
        assert_eq!(count_in("Work"), 1, "user label row must be restored on untrash");
        assert_eq!(count_in("[Gmail]/All Mail"), 1, "All Mail row must be restored on untrash");
        assert_eq!(count_in("Other"), 0, "unrelated label must not be created");

        // 3. Move to Spam then Unspam with empty addLabelIds: must also restore INBOX, Work, All Mail without duplicates.
        handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:INBOX:gm-u1",
                "addLabelIds": ["SPAM"],
                "removeLabelIds": []
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(count_in("SPAM"), 1);
        assert_eq!(count_in("INBOX"), 0);
        assert_eq!(count_in("Work"), 0);

        handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:SPAM:gm-u1",
                "addLabelIds": [],
                "removeLabelIds": ["SPAM"]
            }),
            &read_secret,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(count_in("SPAM"), 0);
        assert_eq!(count_in("INBOX"), 1, "INBOX row must be restored on unspam");
        assert_eq!(count_in("Work"), 1, "user label row must be restored on unspam");
        assert_eq!(count_in("[Gmail]/All Mail"), 1, "All Mail row must be restored on unspam");
        assert_eq!(count_in("Other"), 0);

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w5_rust_2_move_recovery_once_guard_and_preflight_failure_reset() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w5-move-guard-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let raw_msg = b"From: a@example.com\r\nTo: b@example.com\r\nSubject: Hi\r\n\r\nBody\r\n";
        let raw_sha = sha256_hex(raw_msg);

        // Mock destination Gmail server for copy readback verification during move.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let raw_b64 = base64_url_encode(raw_msg);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let resp = if req_line.contains("format=raw") {
                    json!({ "id": "gm-dst-1", "raw": raw_b64 }).to_string()
                } else {
                    json!({ "id": "gm-dst-1", "labelIds": ["INBOX", "UNREAD"] }).to_string()
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, raw_mime BLOB);
             INSERT INTO accounts VALUES ('src-gmail', 'sg@gmail.com', 'sg@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO accounts VALUES ('src-imap', 'si@example.com', 'si@example.com', 'imap', 'password', '/', 'imap', 0, '127.0.0.1', 1, 0);
             INSERT INTO accounts VALUES ('dst', 'dst@gmail.com', 'dst@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
               ('src-gmail', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
               ('src-imap', 'INBOX', 'Inbox', 'inbox', ''),
               ('src-imap', 'Trash', 'Trash', 'trash', ''),
               ('dst', 'INBOX', 'Inbox', 'inbox', 'INBOX');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, gmail_id, unread, starred, raw_mime) VALUES ('m-gmail', 'src-gmail', 'INBOX', 1, 1, 'gm-src-1', 1, 0, ?1)",
            params![raw_msg.as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, gmail_id, unread, starred, raw_mime) VALUES ('m-imap', 'src-imap', 'INBOX', 2, 1, '', 1, 0, ?1)",
            params![raw_msg.as_slice()],
        )
        .unwrap();
        drop(db);

        let dest_key = sha256_hex(b"dst:INBOX");
        let copy_db = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
        let insert_verified_copy = |acc_id: &str, email_id: &str, uid: i64, gid: &str, cid: &str| {
            let skey = sha256_hex(format!("{acc_id}:INBOX:{uid}:{gid}:{raw_sha}").as_bytes());
            let ckey = sha256_hex(format!("{skey}:{dest_key}").as_bytes());
            let body = json!({
                "id": cid,
                "copyKey": ckey,
                "sourceKey": skey,
                "destinationKey": dest_key,
                "phase": "verified",
                "updatedAt": now_ms(),
                "rawSha": raw_sha,
                "source": {
                    "accountId": acc_id,
                    "emailId": email_id,
                    "folderPath": "INBOX",
                    "uid": uid,
                    "uidValidity": 1,
                    "providerId": gid,
                    "local": false
                },
                "destination": {
                    "accountId": "dst",
                    "folderId": "INBOX",
                    "id": "gm-dst-1",
                    "labelId": "INBOX"
                }
            });
            save_copy_receipt(
                &copy_db,
                cid,
                &ckey,
                &skey,
                &dest_key,
                CopyPhase::Verified,
                now_ms(),
                &body,
            )
            .unwrap();
            skey
        };
        let skey_gmail = insert_verified_copy("src-gmail", "m-gmail", 1, "gm-src-1", "copy-g1");
        let skey_imap = insert_verified_copy("src-imap", "m-imap", 2, "", "copy-i1");
        drop(copy_db);

        // Secret only available for dst (src-gmail auth will fail pre-mutation).
        let dst_secret = json!({
            "accessToken": "tok-dst",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = move |k: &str| {
            if k.contains("dst") {
                Ok(Some(dst_secret.clone()))
            } else {
                Ok(None)
            }
        };
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        // 1. Review initializes per-process move journal recovery once.
        let rev_gmail = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "INBOX",
                "items": [{ "emailId": "m-gmail", "accountId": "src-gmail" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        let rev_gmail_id = rev_gmail["reviewId"].as_str().unwrap().to_string();

        // Simulate an in-flight MovePhase::Prepared receipt in move-recovery.sqlite.
        let move_db = open_move_journal(&dir.join("move-recovery.sqlite")).unwrap();
        let prep_body = json!({
            "id": "move-inflight-1",
            "sourceKey": skey_gmail,
            "phase": "prepared",
            "attempt": 1,
            "updatedAt": now_ms(),
        });
        save_move_receipt(
            &move_db,
            "move-inflight-1",
            &skey_gmail,
            MovePhase::Prepared,
            now_ms(),
            &prep_body,
        )
        .unwrap();
        drop(move_db);

        // Another Move IPC must NOT clobber the in-flight Prepared receipt to NotTrashed.
        let _ = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({ "action": "capabilities" }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        let phase_after_ipc: String = open_move_journal(&dir.join("move-recovery.sqlite"))
            .unwrap()
            .query_row(
                "SELECT phase FROM mailbox_moves WHERE source_key = ?1",
                [&skey_gmail],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            phase_after_ipc, "prepared",
            "subsequent Move IPC must not clobber in-flight Prepared receipt"
        );

        // Concurrent move attempt for the same source must be rejected with move_conflict.
        let conflict_err = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "move",
                "confirmed": true,
                "reviewId": rev_gmail_id,
                "emailId": "m-gmail",
                "accountId": "src-gmail"
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(conflict_err.code, "move_conflict");

        // Clear simulated in-flight receipt so we can test InflightMoveGuard and pre-mutation auth failure reset.
        open_move_journal(&dir.join("move-recovery.sqlite"))
            .unwrap()
            .execute("DELETE FROM mailbox_moves WHERE source_key = ?1", [&skey_gmail])
            .unwrap();

        // While InflightMoveGuard is held for this source_key, concurrent move must fail with move_conflict.
        let move_db_path = dir.join("move-recovery.sqlite");
        {
            let _held = InflightMoveGuard::try_acquire(&move_db_path, &skey_gmail)
                .expect("first InflightMoveGuard acquire must succeed");
            assert!(
                InflightMoveGuard::try_acquire(&move_db_path, &skey_gmail).is_none(),
                "duplicate InflightMoveGuard acquire must fail"
            );
            let inflight_err = handle_cross_mailbox_move_with_transport(
                &dir,
                &json!({
                    "action": "move",
                    "confirmed": true,
                    "reviewId": rev_gmail_id,
                    "emailId": "m-gmail",
                    "accountId": "src-gmail"
                }),
                &read_secret,
                &mut |_, _| {},
                &mut transport,
            )
            .unwrap_err();
            assert_eq!(inflight_err.code, "move_conflict");
        }

        // 2. Gmail pre-mutation auth failure must reset Prepared -> NotTrashed (not leave Prepared stuck).
        let auth_err = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "move",
                "confirmed": true,
                "reviewId": rev_gmail_id,
                "emailId": "m-gmail",
                "accountId": "src-gmail"
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap_err();
        assert!(!auth_err.code.is_empty());
        let phase_after_gmail_auth_fail: String =
            open_move_journal(&dir.join("move-recovery.sqlite"))
                .unwrap()
                .query_row(
                    "SELECT phase FROM mailbox_moves WHERE source_key = ?1",
                    [&skey_gmail],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(
            phase_after_gmail_auth_fail, "not_trashed",
            "Gmail pre-mutation auth failure must reset Prepared to NotTrashed"
        );

        // 3. IMAP pre-mutation connect_and_auth failure must also reset Prepared -> NotTrashed.
        let rev_imap = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst",
                "folderId": "INBOX",
                "items": [{ "emailId": "m-imap", "accountId": "src-imap" }]
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap();
        let rev_imap_id = rev_imap["reviewId"].as_str().unwrap().to_string();
        let imap_err = handle_cross_mailbox_move_with_transport(
            &dir,
            &json!({
                "action": "move",
                "confirmed": true,
                "reviewId": rev_imap_id,
                "emailId": "m-imap",
                "accountId": "src-imap"
            }),
            &read_secret,
            &mut |_, _| {},
            &mut transport,
        )
        .unwrap_err();
        assert!(!imap_err.code.is_empty());
        let phase_after_imap_conn_fail: String =
            open_move_journal(&dir.join("move-recovery.sqlite"))
                .unwrap()
                .query_row(
                    "SELECT phase FROM mailbox_moves WHERE source_key = ?1",
                    [&skey_imap],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(
            phase_after_imap_conn_fail, "not_trashed",
            "IMAP pre-mutation connect failure must reset Prepared to NotTrashed"
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w5_rust_2_readback_verify_copy_fails_closed_when_expected_label_unresolvable() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w5-readback-label-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let raw_msg = b"From: a@example.com\r\nTo: b@example.com\r\nSubject: Verify\r\n\r\nHello\r\n";
        let raw_sha = sha256_hex(raw_msg);
        let raw_b64 = base64_url_encode(raw_msg);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let resp = if req_line.contains("format=raw") {
                    json!({ "id": "gm-dest-1", "raw": raw_b64 }).to_string()
                } else if req_line.contains("format=metadata") {
                    // Notice: no destination label present in labelIds!
                    json!({ "id": "gm-dest-1", "labelIds": ["UNREAD"] }).to_string()
                } else {
                    // GET /labels returns empty list so resolve_gmail_dest_label_id returns None.
                    json!({ "labels": [] }).to_string()
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let secret = json!({
            "accessToken": "tok-dst",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = move |_k: &str| Ok(Some(secret.clone()));
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        let copy_db = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
        let dest_acc = AccountRow {
            id: "dst".to_string(),
            email: "dst@gmail.com".to_string(),
            username: "dst@gmail.com".to_string(),
            profile: "gmail".to_string(),
            auth_kind: "oauth2".to_string(),
            delimiter: "/".to_string(),
            mail_transport: "gmail_api".to_string(),
            gmail_generation: 1,
            imap_host: "imap.gmail.com".to_string(),
            imap_port: 993,
            imap_tls: true,
        };
        let receipt_body = json!({
            "id": "copy-1",
            "copyKey": "ck-1",
            "sourceKey": "sk-1",
            "destinationKey": "dk-1",
            "phase": "unverified",
            "updatedAt": now_ms(),
            "rawSha": raw_sha,
            "destination": {
                "accountId": "dst",
                "folderId": "MissingLabel",
                "id": "gm-dest-1"
            }
        });
        save_copy_receipt(
            &copy_db,
            "copy-1",
            "ck-1",
            "sk-1",
            "dk-1",
            CopyPhase::Unverified,
            now_ms(),
            &receipt_body,
        )
        .unwrap();

        let res = readback_and_verify_copy(
            &dir,
            None,
            &copy_db,
            &dest_acc,
            "MissingLabel",
            "copy-1",
            receipt_body,
            raw_msg,
            &raw_sha,
            true,
            false,
            &read_secret,
            &mut transport,
            None,
            false,
        )
        .unwrap();

        assert_eq!(
            res["phase"], "unknown",
            "missing expected_label must fail-closed to unknown, never verified"
        );
        assert_eq!(res["status"], "unknown");
        let db_phase: String = copy_db
            .query_row(
                "SELECT phase FROM mailbox_copies WHERE id = 'copy-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(db_phase, "unknown");

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w9_gmail_raw_fetch_and_readback_accept_over_2mib_payload() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-w9-gmail-raw-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1.7 MiB raw MIME -> ~2.27 MiB base64url JSON response (> 2 MiB MAX_PROVIDER_RESPONSE_BYTES).
        let mut raw_msg = b"From: a@example.test\r\nTo: b@example.test\r\nSubject: Big\r\nMessage-ID: <big@example.test>\r\nDate: Wed, 24 Dec 2026 00:00:00 +0000\r\n\r\n".to_vec();
        raw_msg.extend(std::iter::repeat_n(b'X', 1_750_000));
        let raw_b64 = base64_url_encode(&raw_msg);
        let raw_sha = sha256_hex(&raw_msg);
        let raw_json_body = json!({
            "id": "gm-big-1",
            "raw": raw_b64,
        })
        .to_string();
        assert!(
            raw_json_body.len() > MAX_PROVIDER_RESPONSE_BYTES,
            "test fixture must exceed 2 MiB default provider response limit"
        );

        let raw_json_for_srv = raw_json_body.clone();
        let (port, stop, srv) = spawn_mock_http_server_with_auth(move |_method, target, _auth, _body| {
            if target.contains("/messages/gm-big-1?format=raw") {
                (200, raw_json_for_srv.clone())
            } else if target.contains("/messages/gm-big-1?format=metadata") {
                (
                    200,
                    json!({ "id": "gm-big-1", "labelIds": ["INBOX", "UNREAD"] }).to_string(),
                )
            } else if target.contains("/labels") {
                (
                    200,
                    json!({ "labels": [{ "id": "INBOX", "name": "INBOX" }] }).to_string(),
                )
            } else {
                (404, json!({ "error": "not_found" }).to_string())
            }
        });

        let read_secret = move |_k: &str| {
            Ok(Some(
                json!({
                    "accessToken": "tok-big",
                    "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
                })
                .to_string(),
            ))
        };
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };
        let acc = AccountRow {
            id: "gm-acc".to_string(),
            email: "u@gmail.com".to_string(),
            username: "u@gmail.com".to_string(),
            profile: "gmail".to_string(),
            auth_kind: "oauth2".to_string(),
            delimiter: "/".to_string(),
            mail_transport: "gmail_api".to_string(),
            gmail_generation: 1,
            imap_host: "imap.gmail.com".to_string(),
            imap_port: 993,
            imap_tls: true,
        };
        let msg = MessageRow {
            id: "gm-acc:INBOX:gm-big-1".to_string(),
            account_id: "gm-acc".to_string(),
            folder_path: "INBOX".to_string(),
            uid: 1,
            uid_validity: 1,
            rfc_message_id: "<big@example.test>".to_string(),
            gmail_id: "gm-big-1".to_string(),
            unread: true,
            starred: false,
            is_draft: false,
            draft_pending: false,
            date_iso: "2026-12-24T00:00:00Z".to_string(),
            raw_bytes: None,
        };
        let overrides = TestLoopbackEndpoints::default();
        let fetched = fetch_source_raw_bytes(
            &dir,
            &acc,
            &msg,
            "gm-big-1",
            &overrides,
            &read_secret,
            &mut transport,
        )
        .expect("fetch_source_raw_bytes must accept >2 MiB Gmail format=raw response");
        assert_eq!(fetched.len(), raw_msg.len());
        assert_eq!(sha256_hex(&fetched), raw_sha);

        let copy_db = open_copy_journal(&dir.join("copy-recovery.sqlite")).unwrap();
        let receipt_body = json!({
            "id": "copy-big-1",
            "copyKey": "ck-big-1",
            "sourceKey": "sk-big-1",
            "destinationKey": "dk-big-1",
            "phase": "unverified",
            "updatedAt": now_ms(),
            "rawSha": raw_sha,
            "destination": {
                "accountId": "gm-acc",
                "folderId": "INBOX",
                "id": "gm-big-1"
            }
        });
        save_copy_receipt(
            &copy_db,
            "copy-big-1",
            "ck-big-1",
            "sk-big-1",
            "dk-big-1",
            CopyPhase::Unverified,
            now_ms(),
            &receipt_body,
        )
        .unwrap();
        let verify = readback_and_verify_copy(
            &dir,
            Some("INBOX"),
            &copy_db,
            &acc,
            "INBOX",
            "copy-big-1",
            receipt_body,
            &raw_msg,
            &raw_sha,
            true,
            false,
            &read_secret,
            &mut transport,
            None,
            false,
        )
        .expect("readback_and_verify_copy must succeed for >2 MiB Gmail format=raw");
        assert_eq!(verify["phase"], "verified");
        assert_eq!(verify["status"], "copied");

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w9_local_zero_byte_raw_rejected_without_panic_in_review_and_copy() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-w9-local-empty-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mail_conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        mail_conn
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
                 CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO accounts VALUES ('dst1', 'dst@example.test', 'dst@example.test', 'custom', 'password', '/', 'imap', 0, '127.0.0.1', 993, 0);
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES ('dst1', 'Archive', 'Archive', '', 1);",
            )
            .unwrap();
        drop(mail_conn);

        let local_conn = Connection::open(dir.join("local-folders.sqlite")).unwrap();
        local_conn
            .execute_batch(
                "CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT, info TEXT, raw BLOB, unread INTEGER, starred INTEGER);
                 INSERT INTO messages (id, folder_id, info, raw, unread, starred) VALUES ('local-message:empty', 'local:inbox', '{\"messageId\":\"<empty@local>\"}', X'', 1, 0);",
            )
            .unwrap();
        drop(local_conn);

        let read_secret = |_k: &str| Ok(None);
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };

        // 1. review must reject 0-byte local raw.
        let rev_err = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "review",
                "destinationAccountId": "dst1",
                "destinationFolderId": "Archive",
                "items": [{ "emailId": "local-message:empty", "accountId": LOCAL_ACCOUNT_ID }]
            }),
            &read_secret,
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(rev_err.code, "copy_rejected");

        // 2. copy must reject 0-byte local raw with copy_rejected instead of panicking on src_acc.unwrap().
        let review_id = "crev-w9-empty-local".to_string();
        review_store()
            .lock()
            .unwrap()
            .entry(dir.clone())
            .or_default()
            .copy_reviews
            .insert(
                review_id.clone(),
                CopyReviewTicket {
                    id: review_id.clone(),
                    source_account_id: LOCAL_ACCOUNT_ID.to_string(),
                    dest_account_id: "dst1".to_string(),
                    dest_folder_id: "Archive".to_string(),
                    sources: vec!["local-message:empty".to_string()],
                    created_at_secs: now_secs(),
                },
            );
        let copy_err = handle_cross_mailbox_copy_with_transport(
            &dir,
            &json!({
                "action": "copy",
                "reviewId": review_id,
                "emailId": "local-message:empty",
                "accountId": LOCAL_ACCOUNT_ID
            }),
            &read_secret,
            &mut transport,
        )
        .unwrap_err();
        assert_eq!(copy_err.code, "copy_rejected");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w9_imap_append_skips_untagged_lines_and_rejects_tagged_no() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 UIDPLUS] Ready\r\n");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut append_count = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let tag = parts[0];
                let cmd = parts[1].to_ascii_uppercase();
                if cmd == "LOGIN" {
                    let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                } else if cmd == "APPEND" {
                    append_count += 1;
                    if append_count == 1 {
                        // Send RFC 3501 untagged responses before continuation '+'
                        let _ = stream.write_all(
                            b"* 5 EXISTS\r\n* OK [ALERT] mailbox updated\r\n+ Ready for literal data\r\n",
                        );
                        // Extract literal length {N}
                        let lit_len: usize = line
                            .rsplit_once('{')
                            .and_then(|(_, rest)| rest.split('}').next())
                            .and_then(|n| n.parse().ok())
                            .unwrap_or(0);
                        let mut buf = vec![0u8; lit_len];
                        let _ = reader.read_exact(&mut buf);
                        let mut crlf = String::new();
                        let _ = reader.read_line(&mut crlf);
                        let _ = stream.write_all(
                            format!("{tag} OK [APPENDUID 77 101] APPEND completed\r\n").as_bytes(),
                        );
                    } else {
                        // Untagged line followed by tagged NO rejection before '+'
                        let _ = stream.write_all(
                            format!("* 6 EXISTS\r\n{tag} NO [OVERQUOTA] Mailbox full\r\n")
                                .as_bytes(),
                        );
                    }
                } else if cmd == "LOGOUT" {
                    let _ = stream.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                    break;
                }
            }
        });

        set_test_loopback(Some(json!({ "destImapPort": port })));
        let read_secret = |_k: &str| Ok(Some(json!({ "password": "pw" }).to_string()));
        let mut transport = PlaintextImapTransport {
            read_secret: &read_secret,
        };
        let account = AccountRow {
            id: "dst-imap".into(),
            email: "dst@example.test".into(),
            username: "dst@example.test".into(),
            profile: "custom".into(),
            auth_kind: "password".into(),
            delimiter: "/".into(),
            mail_transport: "imap".into(),
            gmail_generation: 0,
            imap_host: "127.0.0.1".into(),
            imap_port: port,
            imap_tls: false,
        };
        let mut client = ImapClient::connect_and_auth(&account, true, &mut transport).unwrap();
        let (uv, uid) = client
            .append_message("Archive", b"Subject: hi\r\n\r\nbody", true, false)
            .expect("APPEND must skip untagged '* ' lines before '+'");
        assert_eq!((uv, uid), (77, 101));

        let err = client
            .append_message("Archive", b"Subject: hi\r\n\r\nbody", true, false)
            .expect_err("APPEND must reject tagged NO after untagged lines");
        assert_eq!(err.code, "copy_rejected");

        client.logout();
        set_test_loopback(None);
        srv.join().unwrap();
    }

    #[test]
    fn w9_http_json_reuses_shared_runtime_and_client_with_per_request_timeout() {
        let rt1 = shared_http_runtime().expect("shared runtime") as *const _;
        let rt2 = shared_http_runtime().expect("shared runtime") as *const _;
        assert_eq!(rt1, rt2, "Tokio runtime must be reused via OnceLock");

        let c1 = shared_http_client().expect("shared client") as *const _;
        let c2 = shared_http_client().expect("shared client") as *const _;
        assert_eq!(c1, c2, "reqwest Client must be reused via OnceLock");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                if req_line.contains("/slow") {
                    std::thread::sleep(Duration::from_millis(400));
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{\"ok\":1}\n",
                    );
                } else if req_line.contains("/redir") {
                    let _ = s.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 8\r\nConnection: close\r\n\r\n{\"ok\":1}",
                    );
                }
            }
        });

        // Short per-request timeout fires on /slow
        let slow = http_json_with_limit(
            "GET",
            &format!("http://127.0.0.1:{port}/slow"),
            "",
            None,
            MAX_PROVIDER_RESPONSE_BYTES,
            Duration::from_millis(120),
        );
        assert!(slow.issued);
        assert!(slow.status.is_none(), "per-request timeout must abort /slow");

        // Redirect policy remains Policy::none() (302 returned directly, not followed)
        let redir = http_json("GET", &format!("http://127.0.0.1:{port}/redir"), "", None);
        assert_eq!(redir.status, Some(302));

        // Normal request succeeds on same shared client/runtime
        let ok = http_json("GET", &format!("http://127.0.0.1:{port}/ok"), "", None);
        assert_eq!(ok.status, Some(200));
        assert_eq!(ok.body, Some(json!({ "ok": 1 })));

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
    }

    #[test]
    fn imap_move_sqlite_update_drops_source_without_uid0_orphan_and_resets_trash_cursor() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-imap-move-atomicity-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                well_known TEXT DEFAULT '',
                provider_id TEXT DEFAULT '',
                uid_validity INTEGER NOT NULL DEFAULT 0,
                uid_cursor INTEGER NOT NULL DEFAULT 0,
                synced_at TEXT,
                initial_sync_done INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0,
                total INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0,
                uid_validity INTEGER NOT NULL DEFAULT 1,
                unread INTEGER NOT NULL DEFAULT 1,
                draft_pending INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO folders (account_id, path, name, well_known, uid_validity, uid_cursor, synced_at, initial_sync_done, unread, total) VALUES
               ('imap1', 'INBOX', 'Inbox', 'inbox', 11, 42, '2026-12-01T00:00:00Z', 1, 1, 1),
               ('imap1', 'Trash', 'Trash', 'trash', 99, 77, '2026-12-01T00:00:00Z', 1, 0, 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread) VALUES
               ('m1', 'imap1', 'INBOX', 42, 11, 1),
               ('m-trash', 'imap1', 'Trash', 77, 99, 0);",
        )
        .unwrap();
        drop(conn);

        let ok = update_mail_sqlite_after_imap_move(&dir, "imap1", "m1", "INBOX", "Trash");
        assert!(ok);

        let verify = Connection::open(dir.join("mail.sqlite")).unwrap();
        let m1_count: i64 = verify
            .query_row("SELECT COUNT(*) FROM messages WHERE id = 'm1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(m1_count, 0, "moved source row must be deleted, not left in Trash");

        let orphan_count: i64 = verify
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE uid = 0 OR uid_validity = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_count, 0, "must never create uid=0/uid_validity=0 orphan rows");

        let trash_existing: i64 = verify
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-trash' AND folder_path = 'Trash' AND uid = 77",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trash_existing, 1);

        let (uid_cursor, synced_at, initial_sync_done, trash_total, trash_unread): (
            i64,
            Option<String>,
            i64,
            i64,
            i64,
        ) = verify
            .query_row(
                "SELECT uid_cursor, synced_at, initial_sync_done, total, unread
                 FROM folders WHERE account_id = 'imap1' AND path = 'Trash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(uid_cursor, 0);
        assert!(synced_at.is_none());
        assert_eq!(initial_sync_done, 0);
        assert_eq!((trash_total, trash_unread), (1, 0));

        let (inbox_total, inbox_unread): (i64, i64) = verify
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'imap1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((inbox_total, inbox_unread), (0, 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gmail_modify_labels_rolls_back_atomically_on_sibling_projection_error() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-ops-gmail-atomic-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, auth_kind TEXT, delimiter TEXT, mail_transport TEXT, gmail_generation INTEGER, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', subject TEXT DEFAULT '', snippet TEXT DEFAULT '', from_addr TEXT DEFAULT '', date_iso TEXT DEFAULT '', list_sort_ts INTEGER DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts VALUES ('g1', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', '/', 'gmail_api', 1, 'imap.gmail.com', 993, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, unread, total) VALUES
               ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1),
               ('g1', '[Gmail]/All Mail', 'All Mail', 'all', '__gmail_all__', 1, 1);
             INSERT INTO gmail_messages VALUES ('g1', 'gm-a1', '[\"INBOX\",\"UNREAD\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, gmail_id, subject, unread) VALUES
               ('g1:INBOX:gm-a1', 'g1', 'INBOX', 10, 1, 'th-1', 'gm-a1', 'Atomic check', 1),
               ('g1:all:gm-a1', 'g1', '[Gmail]/All Mail', 10, 1, 'th-1', 'gm-a1', 'Atomic check', 1);
             CREATE TRIGGER fail_msg_delete BEFORE DELETE ON messages
             BEGIN
               SELECT RAISE(ABORT, 'injected sibling delete failure');
             END;",
        )
        .unwrap();
        drop(conn);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = std::sync::Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let resp = json!({
                    "id": "gm-a1",
                    "labelIds": ["UNREAD"]
                })
                .to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let secret_json = json!({
            "accessToken": "tok-atomic",
            "apiBaseUrl": format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        })
        .to_string();
        let read_secret = |_k: &str| Ok(Some(secret_json.clone()));
        let mut emitted = Vec::new();
        let err = handle_modify_message_labels(
            &dir,
            &json!({
                "accountId": "g1",
                "emailId": "g1:INBOX:gm-a1",
                "addLabelIds": [],
                "removeLabelIds": ["INBOX"]
            }),
            &read_secret,
            &mut |ev, _| emitted.push(ev.to_owned()),
        )
        .unwrap_err();
        assert_eq!(err.code, "mail_db");
        assert!(emitted.is_empty(), "must not emit update event when tx rolls back");

        let verify = Connection::open(dir.join("mail.sqlite")).unwrap();
        let labels_json: String = verify
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-a1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            labels_json, "[\"INBOX\",\"UNREAD\"]",
            "gmail_messages update must roll back when sibling projection fails"
        );
        let msg_count: i64 = verify
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g1' AND gmail_id = 'gm-a1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(msg_count, 2, "messages rows must remain intact after rollback");

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave_a_gmail_label_delete_batched_micro_transactions() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-wave-a-gmail-batch-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE folders (
                     account_id TEXT NOT NULL, path TEXT NOT NULL, provider_id TEXT,
                     PRIMARY KEY (account_id, path)
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL
                 );
                 CREATE TABLE gmail_messages (
                     account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL,
                     PRIMARY KEY (account_id, provider_id)
                 );
                 INSERT INTO folders VALUES
                     ('g1', 'INBOX', 'INBOX'),
                     ('g1', 'Projects', 'Label_Projects');",
            )
            .unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            for i in 0..450usize {
                tx.execute(
                    "INSERT INTO messages (id, account_id, folder_path) VALUES (?1, 'g1', 'Projects')",
                    params![format!("g1:Projects:gm-{i:04}")],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES ('g1', ?1, ?2)",
                    params![
                        format!("gm-{i:04}"),
                        "[\"INBOX\",\"Label_Projects\",\"UNREAD\"]"
                    ],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO messages (id, account_id, folder_path) VALUES ('g1:INBOX:keep', 'g1', 'INBOX')",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES ('g1', 'gm-keep', '[\"INBOX\"]')",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let (deleted_msgs, updated_gm) = cleanup_deleted_gmail_label_sqlite_batched(
            &dir,
            "g1",
            "Projects",
            "Label_Projects",
        );
        assert_eq!(deleted_msgs, 450, "must delete all 450 label message projections across batches");
        assert_eq!(updated_gm, 450, "must strip deleted label from all 450 gmail_messages rows across batches");

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let remaining_folder: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = 'g1' AND path = 'Projects'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let remaining_label_msgs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g1' AND folder_path = 'Projects'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let kept_inbox_msgs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g1' AND folder_path = 'INBOX'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let sample_labels: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-0449'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_folder, 0);
        assert_eq!(remaining_label_msgs, 0);
        assert_eq!(kept_inbox_msgs, 1);
        assert_eq!(sample_labels, "[\"INBOX\",\"UNREAD\"]");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_deleted_gmail_label_sqlite_batched_handles_null_labels_across_batches() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-gmail-label-null-batch-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE folders (
                     account_id TEXT NOT NULL, path TEXT NOT NULL, provider_id TEXT,
                     PRIMARY KEY (account_id, path)
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL
                 );
                 CREATE TABLE gmail_messages (
                     account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT,
                     PRIMARY KEY (account_id, provider_id)
                 );
                 INSERT INTO folders VALUES
                     ('g1', 'INBOX', 'INBOX'),
                     ('g1', 'Projects', 'Label_Projects');",
            )
            .unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            // Insert 450 rows spanning multiple 200-row batches; sprinkle NULL labels_json
            // inside the first batch (e.g. indices 5, 100, 199) and later batches (250).
            for i in 0..450usize {
                let labels: Option<&str> = if matches!(i, 5 | 100 | 199 | 250) {
                    None
                } else {
                    Some("[\"INBOX\",\"Label_Projects\",\"UNREAD\"]")
                };
                tx.execute(
                    "INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES ('g1', ?1, ?2)",
                    params![format!("gm-{i:04}"), labels],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        let (_deleted_msgs, updated_gm) = cleanup_deleted_gmail_label_sqlite_batched(
            &dir,
            "g1",
            "Projects",
            "Label_Projects",
        );
        assert_eq!(
            updated_gm, 446,
            "NULL labels_json must not truncate 200-row pagination; all 446 non-NULL rows must be updated"
        );

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let tail_labels: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-0449'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let null_labels: Option<String> = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-0005'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tail_labels, "[\"INBOX\",\"UNREAD\"]");
        assert!(null_labels.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
