use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode, DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_ipc_dispatcher::{spoke::SpokeHost, Window};
use morrow_storage_core::{MailDbEngine, ReadLane, StorageError, WritePriority};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

use crate::cache::{self, CompletedCache, Limits as CacheLimits};
use crate::eml_preview;
use crate::filename::{self, PathStyle};
use crate::fs_nofollow;
use crate::requests;
use crate::save_list::{self, DirectoryIdentity, TransferBudget};
use crate::saved_location::{ReaderFrame, SavedFile, SavedLocations};
use crate::zip_pack::{self, ZipPart};
use crate::{Error, FILE_BYTES};

pub const ATTACHMENT_CAP: usize = 25 * 1024 * 1024;
pub const LOCAL_ACCOUNT_ID: &str = "__morrow_local__";
const MAX_UPLOAD_BYTES: usize = 64 * crate::MIB;
const MAX_UPLOAD_ENTRIES: usize = 64;
const READER_BASE_URL: &str = "morrow://renderer/index.html";
const MAX_ACTIVE_REQUESTS: usize = 16;
const MAX_SAVE_FILES: usize = 65535;
const TEMP_OPEN_DIR: &str = "morrow-mail-attachments";
const TEMP_OPEN_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const TEMP_OPEN_CLEANUP_SCAN_LIMIT: usize = 128;
const TEMP_OPEN_CLEANUP_DELETE_LIMIT: usize = 32;

static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();
static RUNTIME: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<ProfileRuntime>>>>> = OnceLock::new();
static NEXT_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> f64 {
    MONOTONIC_EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64()
        * 1000.0
}

fn current_now_ms(rt: &ProfileRuntime) -> f64 {
    #[cfg(test)]
    {
        now_ms() + rt.test_clock_offset_ms
    }
    #[cfg(not(test))]
    {
        let _ = rt;
        now_ms()
    }
}
fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn next_unique_hex(bytes_len: usize) -> String {
    let seq = NEXT_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let pid = u128::from(std::process::id());
    let mut mixed = nanos ^ (u128::from(seq) << 64) ^ (pid << 32);
    let mut out = String::with_capacity(bytes_len * 2);
    for _ in 0..bytes_len {
        mixed = mixed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let byte = ((mixed >> 56) & 0xff) as u8;
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn next_uuid_like() -> String {
    let hex = next_unique_hex(16);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

pub fn check_cancelled_after_write(
    guard: &RequestGuard,
    written_path: &Path,
    identity: &crate::saved_location::FileIdentity,
    created_new: bool,
) -> Result<(), Error> {
    if guard.is_cancelled() {
        if created_new {
            let _ = fs_nofollow::remove_matching_regular_file(written_path, identity);
        }
        return Err(err("cancelled", "cancelled"));
    }
    Ok(())
}

fn err(code: &'static str, message: &'static str) -> Error {
    Error::new(code, message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowRole {
    Main,
    Reader,
    Compose,
}

impl WindowRole {
    pub fn from_window(window: Window) -> Option<Self> {
        match window {
            Window::Main => Some(Self::Main),
            Window::Reader => Some(Self::Reader),
            Window::Compose => Some(Self::Compose),
            Window::Translate | Window::AiSetup | Window::ReceiptPdf => None,
        }
    }

    pub fn is_reader_surface(self) -> bool {
        matches!(self, Self::Main | Self::Reader)
    }
}

struct UploadEntry {
    account_id: Option<String>,
    bytes: Vec<u8>,
}

pub struct ProfileRuntime {
    cache: CompletedCache,
    uploads: HashMap<String, UploadEntry>,
    upload_order: VecDeque<String>,
    upload_bytes: usize,
    windows: HashMap<WindowRole, WindowRuntime>,
    #[cfg(test)]
    test_clock_offset_ms: f64,
    #[cfg(test)]
    test_prepare_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ProfileRuntime {
    fn new() -> Self {
        Self {
            cache: CompletedCache::new(CacheLimits::default()),
            uploads: HashMap::new(),
            upload_order: VecDeque::new(),
            upload_bytes: 0,
            windows: HashMap::new(),
            #[cfg(test)]
            test_clock_offset_ms: 0.0,
            #[cfg(test)]
            test_prepare_hook: None,
        }
    }

    fn window_mut(&mut self, role: WindowRole) -> &mut WindowRuntime {
        self.windows.entry(role).or_insert_with(WindowRuntime::new)
    }

    fn insert_upload(&mut self, storage_url: String, account_id: Option<String>, bytes: Vec<u8>) {
        let size = bytes.len();
        if size > MAX_UPLOAD_BYTES {
            return;
        }
        self.remove_upload(&storage_url);
        while self.uploads.len() >= MAX_UPLOAD_ENTRIES
            || self.upload_bytes.saturating_add(size) > MAX_UPLOAD_BYTES
        {
            let Some(oldest) = self.upload_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.uploads.remove(&oldest) {
                self.upload_bytes = self.upload_bytes.saturating_sub(removed.bytes.len());
            }
        }
        self.upload_order.push_back(storage_url.clone());
        self.upload_bytes = self.upload_bytes.saturating_add(size);
        self.uploads
            .insert(storage_url, UploadEntry { account_id, bytes });
    }

    fn remove_upload(&mut self, storage_url: &str) -> bool {
        if let Some(removed) = self.uploads.remove(storage_url) {
            self.upload_bytes = self.upload_bytes.saturating_sub(removed.bytes.len());
            self.upload_order.retain(|url| url != storage_url);
            true
        } else {
            false
        }
    }

    fn clear_uploads(&mut self) {
        self.uploads.clear();
        self.upload_order.clear();
        self.upload_bytes = 0;
    }

    fn invalidate_account(&mut self, account_id: &str) {
        self.cache.invalidate_account(account_id);
        let mut removed_urls = Vec::new();
        self.uploads.retain(|url, entry| {
            if entry.account_id.as_deref() == Some(account_id) {
                self.upload_bytes = self.upload_bytes.saturating_sub(entry.bytes.len());
                removed_urls.push(url.clone());
                false
            } else {
                true
            }
        });
        if !removed_urls.is_empty() {
            self.upload_order
                .retain(|url| !removed_urls.iter().any(|r| r == url));
        }
        for win in self.windows.values_mut() {
            if let Some(session) = win.save_session.as_mut() {
                if !session.busy {
                    session.entries.retain(|e| e.account_id != account_id);
                    session.entry_index.clear();
                    for (idx, item) in session.entries.iter().enumerate() {
                        session.entry_index.insert(item.id.clone(), idx);
                    }
                    session.review = None;
                    if session.entries.is_empty() {
                        win.save_session = None;
                    }
                }
            }
        }
    }
}

fn runtime_for_profile(profile_dir: Option<&Path>) -> Arc<Mutex<ProfileRuntime>> {
    let key = match profile_dir {
        Some(path) => fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        None => PathBuf::from("__memory__"),
    };
    let map = RUNTIME.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(ProfileRuntime::new())))
        .clone()
}

struct SaveListEntry {
    id: String,
    account_id: String,
    email_id: String,
    attachment_id: String,
    folder_id: String,
    filename: String,
    size: Option<i64>,
    storage_url: Option<String>,
    display: Value,
    snapshot_fingerprint: String,
}

struct PreparedSavePlan {
    review_id: String,
    directory: DirectoryIdentity,
    sources: Vec<SaveListEntry>,
    files: Vec<save_list::SaveRow>,
}

#[derive(PartialEq, Eq)]
enum RetryStage {
    Review,
    Results,
}

struct SaveListSession {
    entries: Vec<SaveListEntry>,
    entry_index: HashMap<String, usize>,
    review: Option<PreparedSavePlan>,
    busy: bool,
    retry_stage: Option<RetryStage>,
}

impl SaveListSession {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            entry_index: HashMap::new(),
            review: None,
            busy: false,
            retry_stage: None,
        }
    }

    fn display_list(&self) -> Vec<Value> {
        self.entries.iter().map(|e| e.display.clone()).collect()
    }

    fn insert_or_update(&mut self, entry: SaveListEntry) -> Result<(), Error> {
        if let Some(&idx) = self.entry_index.get(&entry.id) {
            self.entries[idx] = entry;
        } else {
            if self.entries.len() >= MAX_SAVE_FILES {
                return Err(err("invalid-review", "The save list is full."));
            }
            let idx = self.entries.len();
            self.entry_index.insert(entry.id.clone(), idx);
            self.entries.push(entry);
        }
        self.review = None;
        Ok(())
    }

    fn remove_by_id(&mut self, id: &str) {
        if let Some(idx) = self.entry_index.remove(id) {
            self.entries.remove(idx);
            self.entry_index.clear();
            for (i, item) in self.entries.iter().enumerate() {
                self.entry_index.insert(item.id.clone(), i);
            }
        }
        self.review = None;
    }
}

struct RequestSlot {
    cancelled: Arc<AtomicBool>,
    owner_thread: Option<std::thread::ThreadId>,
    adopted: bool,
}

struct WindowRuntime {
    saved_locations: SavedLocations,
    last_reader_seed_key: Option<String>,
    requests: HashMap<String, RequestSlot>,
    save_session: Option<SaveListSession>,
}

impl WindowRuntime {
    fn new() -> Self {
        Self {
            saved_locations: SavedLocations::new(READER_BASE_URL.into(), PathStyle::native()),
            last_reader_seed_key: None,
            requests: HashMap::new(),
            save_session: None,
        }
    }
}

pub struct PreflightRequest {
    runtime: Arc<Mutex<ProfileRuntime>>,
    role: WindowRole,
    request_id: String,
    cancelled: Arc<AtomicBool>,
}

impl PreflightRequest {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancelled_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }
}

impl Drop for PreflightRequest {
    fn drop(&mut self) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let win = rt.window_mut(self.role);
        win.requests.remove(&self.request_id);
    }
}

pub fn begin_preflight_request(
    host: &dyn SpokeHost,
    payload: &Value,
) -> Result<Option<PreflightRequest>, Error> {
    let Some(role) = WindowRole::from_window(host.window()) else {
        return Ok(None);
    };
    let Some(req_val) = payload.get("requestId").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(request_id) = requests::request_id(req_val)?.map(ToOwned::to_owned) else {
        return Ok(None);
    };
    let runtime = runtime_for_profile(host.profile_dir());
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
        let win = rt.window_mut(role);
        if win.requests.contains_key(&request_id) || win.requests.len() >= MAX_ACTIVE_REQUESTS {
            return Err(err(
                "attachment",
                "This attachment request is already running, or too many requests are open.",
            ));
        }
        win.requests.insert(
            request_id.clone(),
            RequestSlot {
                cancelled: Arc::clone(&cancelled),
                owner_thread: Some(std::thread::current().id()),
                adopted: false,
            },
        );
    }
    Ok(Some(PreflightRequest {
        runtime,
        role,
        request_id,
        cancelled,
    }))
}

pub struct RequestGuard {
    runtime: Arc<Mutex<ProfileRuntime>>,
    role: WindowRole,
    request_id: String,
    cancelled: Arc<AtomicBool>,
    owns_slot: bool,
    account_id: Option<String>,
    last_phase: Option<String>,
    last_step_index: Option<u64>,
    last_progress_ms: f64,
}

impl RequestGuard {
    pub fn acquire_for_host(host: &dyn SpokeHost, payload: &Value) -> Result<Self, Error> {
        let role = WindowRole::from_window(host.window())
            .ok_or_else(|| err("invalid", "Unsupported window for attachment action."))?;
        let rt = runtime_for_profile(host.profile_dir());
        Self::acquire(rt, role, payload)
    }

    fn acquire(
        runtime: Arc<Mutex<ProfileRuntime>>,
        role: WindowRole,
        payload: &Value,
    ) -> Result<Self, Error> {
        let req_id_val = match payload.get("requestId") {
            Some(v) if !v.is_null() => v.clone(),
            _ => Value::String(next_uuid_like()),
        };
        let request_id = requests::request_id(&req_id_val)?
            .map(ToOwned::to_owned)
            .unwrap_or_else(next_uuid_like);
        let cur_thread = std::thread::current().id();
        let (cancelled, owns_slot) = {
            let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
            let win = rt.window_mut(role);
            if let Some(existing) = win.requests.get_mut(&request_id) {
                if existing.owner_thread == Some(cur_thread) && !existing.adopted {
                    existing.adopted = true;
                    (Arc::clone(&existing.cancelled), false)
                } else {
                    return Err(err(
                        "attachment",
                        "This attachment request is already running, or too many requests are open.",
                    ));
                }
            } else if win.requests.len() >= MAX_ACTIVE_REQUESTS {
                return Err(err(
                    "attachment",
                    "This attachment request is already running, or too many requests are open.",
                ));
            } else {
                let cancelled = Arc::new(AtomicBool::new(false));
                win.requests.insert(
                    request_id.clone(),
                    RequestSlot {
                        cancelled: Arc::clone(&cancelled),
                        owner_thread: None,
                        adopted: true,
                    },
                );
                (cancelled, true)
            }
        };
        Ok(Self {
            runtime,
            role,
            request_id,
            cancelled,
            owns_slot,
            account_id: None,
            last_phase: None,
            last_step_index: None,
            last_progress_ms: 0.0,
        })
    }

    pub fn cancelled_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn check_cancelled(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(err("cancelled", "cancelled"))
        } else {
            Ok(())
        }
    }

    pub fn emit_progress(&mut self, host: &mut dyn SpokeHost, phase: &str, extra: Value) {
        if self.is_cancelled() {
            return;
        }
        let step_index = extra.get("index").and_then(Value::as_u64);
        let step_total = extra
            .get("total")
            .or_else(|| extra.get("count"))
            .and_then(Value::as_u64);
        let now = now_ms();
        let same_step = self.last_phase.as_deref() == Some(phase)
            && (step_index == self.last_step_index || step_total.is_some_and(|t| t > 64));
        if same_step && now - self.last_progress_ms < 100.0 {
            return;
        }
        self.last_phase = Some(phase.to_string());
        self.last_step_index = step_index;
        self.last_progress_ms = now;
        let mut obj = serde_json::Map::new();
        obj.insert("requestId".into(), Value::String(self.request_id.clone()));
        obj.insert("phase".into(), Value::String(phase.to_string()));
        if let Value::Object(map) = extra {
            for (k, v) in map {
                obj.insert(k, v);
            }
        }
        host.emit_event("mail:attachmentProgress", Value::Object(obj));
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if self.owns_slot {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let win = rt.window_mut(self.role);
            win.requests.remove(&self.request_id);
        }
        let _ = &self.account_id;
    }
}

fn build_reader_frame(
    host: &dyn SpokeHost,
    payload: &Value,
) -> Result<(ReaderFrame, Option<String>), Error> {
    let window = host.window();
    let role = WindowRole::from_window(window)
        .ok_or_else(|| err("invalid", "Unsupported window for attachment action."))?;
    let owner_destroyed = payload
        .get("ownerDestroyed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let detached = payload
        .get("detached")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let main_frame = payload
        .get("mainFrame")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let default_url = match role {
        WindowRole::Main => READER_BASE_URL.to_string(),
        WindowRole::Reader => format!("{READER_BASE_URL}?role=reader"),
        WindowRole::Compose => format!("{READER_BASE_URL}?role=compose"),
    };
    let frame_url = payload
        .get("frameUrl")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_url.clone());
    let owner_url = payload
        .get("ownerUrl")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| frame_url.clone());

    let seed_key = if role == WindowRole::Reader {
        let Some(seed) = host.reader_seed() else {
            let frame: ReaderFrame = serde_json::from_value(json!({
                "frameUrl": "",
                "ownerUrl": "",
                "mainFrame": false,
                "destroyed": true,
                "detached": true
            }))
            .map_err(|_| err("invalid", "Reader state invalid."))?;
            return Ok((frame, None));
        };
        let acct = seed["accountId"].as_str().unwrap_or("");
        let msg = seed["messageId"].as_str().unwrap_or("");
        Some(format!("{acct}\0{msg}"))
    } else {
        None
    };

    let destroyed = owner_destroyed || !role.is_reader_surface();
    let frame: ReaderFrame = serde_json::from_value(json!({
        "frameUrl": frame_url,
        "ownerUrl": owner_url,
        "mainFrame": main_frame,
        "destroyed": destroyed,
        "detached": detached,
    }))
    .map_err(|_| err("invalid", "Reader frame invalid."))?;
    Ok((frame, seed_key))
}

fn check_reader_seed_scope(host: &dyn SpokeHost, payload: &Value) -> Result<(), Error> {
    if host.window() == Window::Reader {
        let Some(seed) = host.reader_seed() else {
            return Err(err("not-found", "Reader is closed."));
        };
        let seed_account = seed["accountId"].as_str().unwrap_or("");
        let seed_message = seed["messageId"].as_str().unwrap_or("");
        if let Some(acct) = payload.get("accountId").and_then(Value::as_str) {
            if acct != seed_account {
                return Err(err(
                    "invalid",
                    "That attachment does not belong to this reader.",
                ));
            }
        }
        let req_msg = payload
            .get("messageId")
            .or_else(|| payload.get("emailId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !req_msg.is_empty() && req_msg != seed_message {
            return Err(err(
                "invalid",
                "That attachment does not belong to this reader.",
            ));
        }
    }
    Ok(())
}

fn sync_reader_navigation(rt: &mut ProfileRuntime, role: WindowRole, seed_key: Option<String>) {
    let win = rt.window_mut(role);
    if role == WindowRole::Reader && win.last_reader_seed_key != seed_key {
        win.saved_locations.navigated();
        win.last_reader_seed_key = seed_key;
    }
}

#[allow(dead_code)]
pub(crate) fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    fs_nofollow::strip_windows_verbatim(path)
}

fn storage_engine(host: &dyn SpokeHost) -> Option<Arc<MailDbEngine>> {
    host.storage_handle()
        .and_then(|handle| MailDbEngine::from_storage_handle(&handle))
}

fn map_mail_guard_err(e: morrow_fs_guard::FsGuardError) -> Error {
    let code = match e.code {
        "mail_sidecar" | "mail_journal" | "mail_db" => e.code,
        _ => "mail_db",
    };
    err(code, "Mailbox database could not be opened.")
}

fn open_mail_readonly(profile_dir: Option<&Path>) -> Result<Option<Connection>, Error> {
    let Some(dir) = profile_dir else {
        return Ok(None);
    };
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    let db_path = dir.join("mail.sqlite");
    if matches!(
        fs::symlink_metadata(&db_path),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        return Ok(None);
    }
    let opts = SqliteOpenOptions::read_only(SqliteSidecarMode::LiveSqlite, 5_000)
        .with_cache_size_kib(-16_384);
    open_sqlite_guarded(dir, "mail.sqlite", &opts)
        .map(Some)
        .map_err(map_mail_guard_err)
}

fn with_mail_readonly_opt<T, F>(host: &dyn SpokeHost, f: F) -> Result<T, Error>
where
    F: FnOnce(Option<&Connection>) -> Result<T, Error>,
{
    if let Some(engine) = storage_engine(host) {
        let cancel = host.request_cancel_token();
        let mut out: Option<Result<T, Error>> = None;
        engine
            .read(ReadLane::Pooled, cancel.as_ref(), |conn| {
                out = Some(f(Some(conn)));
                Ok(())
            })
            .map_err(|e| {
                if e.code == "mail_cancelled" {
                    err("cancelled", "cancelled")
                } else {
                    err("mail_db", "Mailbox database could not be opened.")
                }
            })?;
        return out.unwrap_or_else(|| Err(err("mail_db", "Mailbox database could not be opened.")));
    }
    let conn = open_mail_readonly(host.profile_dir())?;
    f(conn.as_ref())
}

fn with_mail_readonly_required<T, F>(
    host: &dyn SpokeHost,
    missing_err: fn() -> Error,
    f: F,
) -> Result<T, Error>
where
    F: FnOnce(&Connection) -> Result<T, Error>,
{
    with_mail_readonly_opt(host, |conn| {
        let c = conn.ok_or_else(missing_err)?;
        f(c)
    })
}

#[cfg(test)]
thread_local! {
    static TEST_SNAPSHOT_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_SCHEMA_PRAGMAS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_test_query_counters() {
    TEST_SNAPSHOT_LOADS.with(|c| c.set(0));
    TEST_SCHEMA_PRAGMAS.with(|c| c.set(0));
}

#[cfg(test)]
fn test_query_counters() -> (usize, usize) {
    (
        TEST_SNAPSHOT_LOADS.with(std::cell::Cell::get),
        TEST_SCHEMA_PRAGMAS.with(std::cell::Cell::get),
    )
}

fn table_has_columns(conn: &Connection, table: &str) -> HashSet<String> {
    #[cfg(test)]
    TEST_SCHEMA_PRAGMAS.with(|c| c.set(c.get() + 1));
    let mut cols = HashSet::new();
    let sql = format!("SELECT name FROM pragma_table_info('{table}') WHERE 1=1");
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for col in rows.flatten() {
                cols.insert(col);
            }
        }
    }
    cols
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    #[cfg(test)]
    TEST_SCHEMA_PRAGMAS.with(|c| c.set(c.get() + 1));
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list(?) WHERE schema = 'main' AND type = 'table')",
        [table],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

#[derive(Default)]
struct MailSchemaCache {
    messages_cols: Option<Option<HashSet<String>>>,
    accounts_cols: Option<Option<HashSet<String>>>,
    table_present: HashMap<&'static str, bool>,
}

impl MailSchemaCache {
    fn has_table(&mut self, conn: &Connection, table: &'static str) -> bool {
        *self
            .table_present
            .entry(table)
            .or_insert_with(|| table_exists(conn, table))
    }

    fn messages_columns(&mut self, conn: &Connection) -> Option<&HashSet<String>> {
        if self.messages_cols.is_none() {
            let cols = if self.has_table(conn, "messages") {
                Some(table_has_columns(conn, "messages"))
            } else {
                None
            };
            self.messages_cols = Some(cols);
        }
        self.messages_cols.as_ref().and_then(Option::as_ref)
    }

    fn accounts_columns(&mut self, conn: &Connection) -> Option<&HashSet<String>> {
        if self.accounts_cols.is_none() {
            let cols = if self.has_table(conn, "accounts") {
                Some(table_has_columns(conn, "accounts"))
            } else {
                None
            };
            self.accounts_cols = Some(cols);
        }
        self.accounts_cols.as_ref().and_then(Option::as_ref)
    }
}

#[derive(Clone)]
struct MessageSnapshot {
    row_json: Value,
    account_id: String,
    folder_path: String,
    subject: String,
    from_addr: String,
    date_iso: String,
    attachments: Vec<Value>,
    snapshot_key: String,
}

fn load_message_snapshot(
    conn: &Connection,
    account_filter: Option<&str>,
    email_id: &str,
) -> Result<Option<MessageSnapshot>, Error> {
    let mut schema = MailSchemaCache::default();
    load_message_snapshot_with_schema(conn, &mut schema, account_filter, email_id)
}

fn load_message_snapshot_with_schema(
    conn: &Connection,
    schema: &mut MailSchemaCache,
    account_filter: Option<&str>,
    email_id: &str,
) -> Result<Option<MessageSnapshot>, Error> {
    #[cfg(test)]
    TEST_SNAPSHOT_LOADS.with(|c| c.set(c.get() + 1));
    let Some(cols) = schema.messages_columns(conn) else {
        return Ok(None);
    };
    let col_or_null = |name: &str, fallback: &str| {
        if cols.contains(name) {
            name.to_string()
        } else {
            format!("{fallback} AS {name}")
        }
    };
    let sql = format!(
        "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM main.messages WHERE id COLLATE BINARY = ?1",
        "id",
        col_or_null("account_id", "''"),
        col_or_null("folder_path", "''"),
        col_or_null("subject", "''"),
        col_or_null("from_addr", "''"),
        col_or_null("date_iso", "''"),
        col_or_null("attachments_json", "'[]'"),
        col_or_null("uid", "0"),
        col_or_null("uid_validity", "0"),
        col_or_null("gmail_id", "NULL"),
        col_or_null("rfc_message_id", "NULL"),
    );

    let row = conn
        .query_row(&sql, [email_id], |r| {
            let attachments_raw: String = r
                .get::<_, Option<String>>(6)?
                .unwrap_or_else(|| "[]".into());
            let rfc_col = r.get::<_, Option<String>>(10).ok().flatten();
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                attachments_raw,
                r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                r.get::<_, Option<String>>(9)?,
                rfc_col,
            ))
        })
        .optional()
        .map_err(|_| err("mail_db", "Message lookup failed."))?;

    let Some((
        id,
        account_id,
        folder_path,
        subject,
        from_addr,
        date_iso,
        attachments_raw,
        uid,
        uid_validity,
        gmail_id,
        rfc_col,
    )) = row
    else {
        return Ok(None);
    };

    if let Some(expected_acct) = account_filter {
        if !expected_acct.is_empty() && expected_acct != account_id {
            return Err(err(
                "attachment",
                "That attachment does not belong to this mailbox.",
            ));
        }
    }

    let attachments: Vec<Value> = serde_json::from_str(&attachments_raw).unwrap_or_default();
    let row_json = json!({
        "id": id,
        "account_id": account_id,
        "folder_path": folder_path,
        "uid": uid,
        "uid_validity": uid_validity,
        "gmail_id": gmail_id,
        "rfc_message_id": rfc_col,
        "attachments_json": attachments_raw,
    });

    let acct_row = load_account_json_with_schema(conn, schema, &account_id);
    let conn_key = cache::connection_key(&acct_row);
    let snapshot_key = cache::snapshot_key(
        &Value::String(account_id.clone()),
        &json!(0),
        &conn_key,
        &row_json,
    );

    Ok(Some(MessageSnapshot {
        row_json,
        account_id,
        folder_path,
        subject,
        from_addr,
        date_iso,
        attachments,
        snapshot_key,
    }))
}

fn load_account_json_with_schema(
    conn: &Connection,
    schema: &mut MailSchemaCache,
    account_id: &str,
) -> Value {
    let Some(cols) = schema.accounts_columns(conn) else {
        return json!({ "id": account_id });
    };
    let pick = |name: &str| {
        if cols.contains(name) {
            name.to_string()
        } else {
            format!("NULL AS {name}")
        }
    };
    let sql = format!(
        "SELECT {}, {}, {}, {}, {}, {}, {}, {} FROM main.accounts WHERE id COLLATE BINARY = ?1",
        pick("created_at"),
        pick("auth_kind"),
        pick("mail_transport"),
        pick("gmail_generation"),
        pick("username"),
        pick("imap_host"),
        pick("imap_port"),
        pick("imap_tls"),
    );
    conn.query_row(&sql, [account_id], |r| {
        let sql_json = |idx: usize| -> Value {
            match r.get::<_, rusqlite::types::Value>(idx) {
                Ok(rusqlite::types::Value::Integer(n)) => json!(n),
                Ok(rusqlite::types::Value::Real(f)) => json!(f),
                Ok(rusqlite::types::Value::Text(s)) => Value::String(s),
                _ => Value::Null,
            }
        };
        Ok(json!({
            "id": account_id,
            "created_at": sql_json(0),
            "auth_kind": sql_json(1),
            "mail_transport": sql_json(2),
            "gmail_generation": sql_json(3),
            "username": sql_json(4),
            "imap_host": sql_json(5),
            "imap_port": sql_json(6),
            "imap_tls": sql_json(7),
        }))
    })
    .optional()
    .unwrap_or(None)
    .unwrap_or_else(|| json!({ "id": account_id }))
}

fn resolve_file_bytes(
    rt: &Arc<Mutex<ProfileRuntime>>,
    conn: Option<&Connection>,
    snap: &MessageSnapshot,
    file: &Value,
    max_bytes: usize,
    use_completed: bool,
) -> Result<Vec<u8>, Error> {
    let mut schema = MailSchemaCache::default();
    resolve_file_bytes_with_schema(rt, conn, &mut schema, snap, file, max_bytes, use_completed)
}

fn base64_decoded_len_bound(raw: &[u8]) -> usize {
    let trimmed = if raw.ends_with(b"==") {
        raw.len() - 2
    } else if raw.ends_with(b"=") {
        raw.len() - 1
    } else {
        raw.len()
    };
    (trimmed / 4)
        .saturating_mul(3)
        .saturating_add(match trimmed % 4 {
            2 => 1,
            3 => 2,
            _ => 0,
        })
}

fn query_bounded_blob<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let row = conn
        .query_row(sql, params, |r| {
            let len: Option<i64> = r.get(0)?;
            let data: Option<Vec<u8>> = r.get(1)?;
            Ok((len, data))
        })
        .optional();
    let Ok(Some((Some(len), data_opt))) = row else {
        return Ok(None);
    };
    if len < 0 || usize::try_from(len).map_or(true, |n| n > max_bytes) {
        return Err(err(
            "too-large",
            "This attachment exceeds the maximum allowed size.",
        ));
    }
    let Some(data) = data_opt else {
        return Ok(None);
    };
    if data.len() > max_bytes {
        return Err(err(
            "too-large",
            "This attachment exceeds the maximum allowed size.",
        ));
    }
    Ok(Some(data))
}

fn decode_upload_base64(text: &str) -> Result<Vec<u8>, Error> {
    if base64_decoded_len_bound(text.as_bytes()) > ATTACHMENT_CAP {
        return Err(err(
            "too-large",
            "That file exceeds the 25 MB upload attachment limit.",
        ));
    }
    STANDARD
        .decode(text.as_bytes())
        .or_else(|_| URL_SAFE_NO_PAD.decode(text.as_bytes()))
        .map_err(|_| err("invalid", "Invalid base64 attachment bytes."))
}

fn resolve_file_bytes_with_schema(
    rt: &Arc<Mutex<ProfileRuntime>>,
    conn: Option<&Connection>,
    schema: &mut MailSchemaCache,
    snap: &MessageSnapshot,
    file: &Value,
    max_bytes: usize,
    use_completed: bool,
) -> Result<Vec<u8>, Error> {
    let att_id = file.get("id").map(crate::js::string).unwrap_or_default();
    let part_key = cache::part_key(&snap.snapshot_key, file.get("id"));
    let now_epoch = now_epoch_ms();
    let max_bytes_sql = i64::try_from(max_bytes).unwrap_or(i64::MAX);

    if use_completed
        || !file
            .get("storageUrl")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("local:"))
    {
        let mut guard = rt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = guard.cache.hit(&part_key, now_epoch) {
            if hit.len() > max_bytes {
                return Err(err(
                    "too-large",
                    "This attachment exceeds the maximum allowed size.",
                ));
            }
            return Ok(hit.to_vec());
        }
    }

    if let Some(storage_url) = file.get("storageUrl").and_then(Value::as_str) {
        if let Some(blob_id) = storage_url.strip_prefix("local:") {
            if let Some(c) = conn {
                if schema.has_table(c, "blobs") {
                    if let Some(data) = query_bounded_blob(
                        c,
                        "SELECT length(data), CASE WHEN length(data) <= ?2 THEN data ELSE NULL END
                         FROM main.blobs
                         WHERE id COLLATE BINARY = ?1",
                        params![blob_id, max_bytes_sql],
                        max_bytes,
                    )? {
                        return Ok(data);
                    }
                }
            }
            let guard = rt.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.uploads.get(storage_url) {
                if entry.bytes.len() > max_bytes {
                    return Err(err(
                        "too-large",
                        "This attachment exceeds the maximum allowed size.",
                    ));
                }
                return Ok(entry.bytes.clone());
            }
            return Err(err(
                "not-found",
                "That local attachment is no longer available. Attach the file again.",
            ));
        }
    }

    if let Some(c) = conn {
        if schema.has_table(c, "zip_attachments") {
            let email_id = snap.row_json["id"].as_str().unwrap_or("");
            if let Some(data) = query_bounded_blob(
                c,
                "SELECT length(data), CASE WHEN length(data) <= ?4 THEN data ELSE NULL END
                 FROM main.zip_attachments
                 WHERE account_id COLLATE BINARY = ?1
                   AND email_id COLLATE BINARY = ?2
                   AND attachment_id COLLATE BINARY = ?3",
                params![&snap.account_id, email_id, &att_id, max_bytes_sql],
                max_bytes,
            )? {
                let mut guard = rt.lock().unwrap_or_else(|e| e.into_inner());
                guard.cache.store(
                    part_key,
                    snap.account_id.clone(),
                    snap.snapshot_key.clone(),
                    data.clone(),
                    now_epoch,
                );
                return Ok(data);
            }
        }
        if schema.has_table(c, "attachment_bytes") {
            let email_id = snap.row_json["id"].as_str().unwrap_or("");
            if let Some(data) = query_bounded_blob(
                c,
                "SELECT length(data), CASE WHEN length(data) <= ?4 THEN data ELSE NULL END
                 FROM main.attachment_bytes
                 WHERE account_id COLLATE BINARY = ?1
                   AND email_id COLLATE BINARY = ?2
                   AND attachment_id COLLATE BINARY = ?3",
                params![&snap.account_id, email_id, &att_id, max_bytes_sql],
                max_bytes,
            )? {
                let mut guard = rt.lock().unwrap_or_else(|e| e.into_inner());
                guard.cache.store(
                    part_key,
                    snap.account_id.clone(),
                    snap.snapshot_key.clone(),
                    data.clone(),
                    now_epoch,
                );
                return Ok(data);
            }
        }
    }

    if let Some(b64) = file.get("dataBase64").and_then(Value::as_str) {
        if base64_decoded_len_bound(b64.as_bytes()) > max_bytes {
            return Err(err(
                "too-large",
                "This attachment exceeds the maximum allowed size.",
            ));
        }
        if let Ok(data) = STANDARD.decode(b64.as_bytes()) {
            if data.len() > max_bytes {
                return Err(err(
                    "too-large",
                    "This attachment exceeds the maximum allowed size.",
                ));
            }
            return Ok(data);
        }
    }

    Err(err("not-found", "That attachment is no longer available."))
}

fn decode_upload_bytes(payload: &Value) -> Result<Vec<u8>, Error> {
    let raw = payload
        .get("fileBytes")
        .or_else(|| payload.get("bytes"))
        .or_else(|| payload.get("data"))
        .ok_or_else(|| err("invalid", "That file is empty."))?;
    let bytes = match raw {
        Value::Array(items) => {
            if items.len() > ATTACHMENT_CAP {
                return Err(err(
                    "too-large",
                    "That file exceeds the 25 MB upload attachment limit.",
                ));
            }
            let mut buf = Vec::with_capacity(items.len());
            for item in items {
                let n = item
                    .as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| err("invalid", "Invalid attachment byte array."))?;
                buf.push(n);
            }
            buf
        }
        Value::Object(map) if map.get("encoding").and_then(Value::as_str) == Some("base64") => {
            let text = map
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| err("invalid", "Invalid base64 attachment bytes."))?;
            decode_upload_base64(text)?
        }
        Value::Object(map) if map.get("type").and_then(Value::as_str) == Some("Buffer") => {
            let arr = map
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| err("invalid", "Invalid Buffer payload."))?;
            if arr.len() > ATTACHMENT_CAP {
                return Err(err(
                    "too-large",
                    "That file exceeds the 25 MB upload attachment limit.",
                ));
            }
            let mut buf = Vec::with_capacity(arr.len());
            for item in arr {
                let n = item
                    .as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| err("invalid", "Invalid Buffer byte."))?;
                buf.push(n);
            }
            buf
        }
        Value::String(text) => decode_upload_base64(text)?,
        _ => return Err(err("invalid", "That file is empty.")),
    };
    if bytes.is_empty() {
        return Err(err("invalid", "That file is empty."));
    }
    if bytes.len() > ATTACHMENT_CAP {
        return Err(err(
            "too-large",
            "That file exceeds the 25 MB upload attachment limit.",
        ));
    }
    Ok(bytes)
}

pub fn handle_upload_attachment(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, Error> {
    if !matches!(host.window(), Window::Main | Window::Compose) {
        return Err(err("invalid", "Unsupported window."));
    }
    let bytes = decode_upload_bytes(payload)?;
    let size = bytes.len();
    let raw_name = payload
        .get("filename")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");
    let filename = sanitize_upload_filename(raw_name);
    let mime = payload
        .get("mimeType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream")
        .to_string();
    let id = next_unique_hex(9);
    let storage_url = format!("local:{id}");

    if let Some(engine) = storage_engine(host) {
        let blob_id = id.clone();
        let blob_name = filename.clone();
        let blob_mime = mime.clone();
        engine
            .write(WritePriority::Foreground, move |tx| {
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
                )
                .map_err(|_| StorageError::new("mail_db", "Could not prepare attachment storage."))?;
                tx.execute(
                    "INSERT OR REPLACE INTO blobs (id, filename, mime, data) VALUES (?1, ?2, ?3, ?4)",
                    params![&blob_id, &blob_name, &blob_mime, &bytes],
                )
                .map_err(|_| StorageError::new("mail_db", "Could not save uploaded attachment."))?;
                Ok(())
            })
            .map_err(|_| err("mail_db", "Could not save uploaded attachment."))?;
    } else {
        let mut persisted_to_db = false;
        if let Some(dir) = host.profile_dir() {
            let dir_missing = matches!(
                fs::symlink_metadata(dir),
                Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
            );
            if !dir_missing {
                let db_path = dir.join("mail.sqlite");
                if !matches!(
                    fs::symlink_metadata(&db_path),
                    Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
                ) {
                    let rw_opts = SqliteOpenOptions {
                        mode: SqliteSidecarMode::LiveSqlite,
                        flags: OpenFlags::SQLITE_OPEN_READ_WRITE
                            | OpenFlags::SQLITE_OPEN_NO_MUTEX
                            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                        busy_timeout_ms: 5_000,
                        cache_size_kib: None,
                        delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
                    };
                    let conn = open_sqlite_guarded(dir, "mail.sqlite", &rw_opts)
                        .map_err(map_mail_guard_err)?;
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
                    )
                    .map_err(|_| err("mail_db", "Could not prepare attachment storage."))?;
                    conn.execute(
                        "INSERT OR REPLACE INTO blobs (id, filename, mime, data) VALUES (?1, ?2, ?3, ?4)",
                        params![&id, &filename, &mime, &bytes],
                    )
                    .map_err(|_| err("mail_db", "Could not save uploaded attachment."))?;
                    persisted_to_db = true;
                }
            }
        }
        if !persisted_to_db {
            let account_id = payload
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let rt = runtime_for_profile(host.profile_dir());
            let mut guard = rt.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert_upload(storage_url.clone(), account_id, bytes);
        }
    }

    Ok(json!({
        "storageUrl": storage_url,
        "pageUrl": Value::Null,
        "fileWrapperUrl": storage_url,
        "filename": filename,
        "mimeType": mime,
        "size": size,
    }))
}

pub(crate) fn resolve_external_open_base(payload: &Value, allow_test_override: bool) -> PathBuf {
    if allow_test_override {
        if let Some(dir) = payload.get("tempDir").and_then(Value::as_str) {
            return PathBuf::from(dir);
        }
    }
    std::env::temp_dir().join(TEMP_OPEN_DIR)
}

fn sanitize_upload_filename(raw: &str) -> String {
    filename::sanitize_leaf(raw, 240)
}

pub fn handle_fetch_attachment_bytes(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .ok_or_else(|| err("invalid", "Unsupported window."))?;
    check_reader_seed_scope(host, payload)?;
    let email_id = requests::message_id(payload)
        .as_str()
        .map(str::to_owned)
        .unwrap_or_default();
    if role == WindowRole::Reader {
        let seed = host
            .reader_seed()
            .ok_or_else(|| err("not-found", "Reader is closed."))?;
        let seed_account = seed["accountId"].as_str().unwrap_or("");
        let seed_message = seed["messageId"].as_str().unwrap_or("");
        let req_account = payload
            .get("accountId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if req_account.is_empty()
            || email_id.is_empty()
            || req_account != seed_account
            || email_id != seed_message
        {
            return Err(err(
                "invalid",
                "That attachment does not belong to this reader.",
            ));
        }
    }
    let rt = runtime_for_profile(host.profile_dir());
    let mut guard = RequestGuard::acquire(Arc::clone(&rt), role, payload)?;

    if email_id.is_empty() {
        // Direct storageUrl reads are never permitted on Window::Reader (enforced above).
        if let Some(storage_url) = payload.get("storageUrl").and_then(Value::as_str) {
            if let Some(blob_id) = storage_url.strip_prefix("local:") {
                let db_blob: Option<Vec<u8>> = with_mail_readonly_opt(host, |conn| {
                    if let Some(c) = conn {
                        if table_exists(c, "blobs") {
                            if let Ok(Some(data)) = c
                                .query_row(
                                    "SELECT data FROM main.blobs WHERE id COLLATE BINARY = ?1",
                                    [blob_id],
                                    |r| r.get::<_, Vec<u8>>(0),
                                )
                                .optional()
                            {
                                return Ok(Some(data));
                            }
                        }
                    }
                    Ok(None)
                })?;
                if let Some(data) = db_blob {
                    guard.check_cancelled()?;
                    return Ok(crate::encode_ipc_bytes(&data));
                }
                let upload_bytes = {
                    let lock = rt.lock().unwrap_or_else(|e| e.into_inner());
                    lock.uploads.get(storage_url).map(|entry| entry.bytes.clone())
                };
                if let Some(bytes) = upload_bytes {
                    guard.check_cancelled()?;
                    return Ok(crate::encode_ipc_bytes(&bytes));
                }
            }
        }
        return Err(err("not-found", "That attachment is no longer available."));
    }

    let account_filter = payload.get("accountId").and_then(Value::as_str);
    let max_bytes = payload
        .get("maxBytes")
        .and_then(Value::as_u64)
        .map_or(FILE_BYTES, |v| (v as usize).min(FILE_BYTES));
    let (account_id, bytes) = with_mail_readonly_required(
        host,
        || err("not-found", "Mailbox cache is unavailable."),
        |c| {
            let snap = load_message_snapshot(c, account_filter, &email_id)?
                .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
            let files = requests::select(
                payload,
                &Value::String(snap.account_id.clone()),
                &snap.attachments,
                false,
            )?
            .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
            let selected = files
                .first()
                .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
            let bytes = resolve_file_bytes(&rt, Some(c), &snap, selected, max_bytes, false)?;
            Ok((snap.account_id, bytes))
        },
    )?;
    guard.account_id = Some(account_id);
    guard.check_cancelled()?;
    guard.emit_progress(host, "ready", json!({ "loaded": bytes.len() }));
    Ok(crate::encode_ipc_bytes(&bytes))
}

pub fn handle_preview_attached_message(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .filter(|r| r.is_reader_surface())
        .ok_or_else(|| err("invalid", "Select an attached email in the message reader."))?;
    check_reader_seed_scope(host, payload)?;
    let (frame, seed_key) = build_reader_frame(host, payload)?;
    if frame.destroyed || !frame.main_frame || frame.detached || frame.frame_url != frame.owner_url
    {
        return Err(err(
            "invalid",
            "Select an attached email in the message reader.",
        ));
    }
    let page = frame
        .frame_url
        .as_deref()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");
    if page != READER_BASE_URL && page != format!("{READER_BASE_URL}?role=reader") {
        return Err(err(
            "invalid",
            "Select an attached email in the message reader.",
        ));
    }
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("invalid", "Select an attached email in the message reader."))?;
    if payload.get("attachmentId").is_none_or(Value::is_null) {
        return Err(err(
            "invalid",
            "Select an attached email in the message reader.",
        ));
    }

    let rt = runtime_for_profile(host.profile_dir());
    {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        sync_reader_navigation(&mut lock, role, seed_key);
    }
    let mut guard = RequestGuard::acquire(Arc::clone(&rt), role, payload)?;

    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let (account_id_found, raw) = with_mail_readonly_required(
        host,
        || err("not-found", "That attachment is no longer available."),
        |c| {
            let snap = load_message_snapshot(c, Some(account_id), email_id)?
                .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
            let files = requests::select(
                payload,
                &Value::String(snap.account_id.clone()),
                &snap.attachments,
                false,
            )?
            .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
            let selected = files
                .first()
                .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
            if !eml_preview::matches(selected) {
                return Err(err(
                    "invalid",
                    "Select an attached email in the message reader.",
                ));
            }
            if let Some(sz) = selected.get("size").and_then(Value::as_u64) {
                if sz as usize > eml_preview::MAX_BYTES {
                    return Err(eml_preview::too_large());
                }
            }
            let raw = resolve_file_bytes(&rt, Some(c), &snap, selected, eml_preview::MAX_BYTES, true)
                .map_err(|e| {
                    if e.code == "too-large" {
                        eml_preview::too_large()
                    } else {
                        e
                    }
                })?;
            Ok((snap.account_id, raw))
        },
    )?;
    guard.account_id = Some(account_id_found);
    guard.check_cancelled()?;
    guard.emit_progress(host, "ready", json!({ "loaded": raw.len() }));
    let preview = eml_preview::parse(&raw)?;
    guard.check_cancelled()?;
    Ok(preview)
}

pub fn handle_download_attachment(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .filter(|r| r.is_reader_surface())
        .ok_or_else(|| err("invalid", "Use attachment download in the shell or reader."))?;
    check_reader_seed_scope(host, payload)?;
    let (frame, seed_key) = build_reader_frame(host, payload)?;

    let rt = runtime_for_profile(host.profile_dir());
    let mut guard = RequestGuard::acquire(Arc::clone(&rt), role, payload)?;

    // Capture saved_location slot at the start so canceled newer downloads still supersede older receipts!
    let capture_gen = {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        sync_reader_navigation(&mut lock, role, seed_key);
        lock.window_mut(role).saved_locations.capture(&frame)
    };

    let has_rename = payload
        .as_object()
        .is_some_and(|m| m.contains_key("renameStem"));
    if has_rename && capture_gen.is_none() {
        return Err(err("invalid", "Use Save as… in the message reader."));
    }

    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let account_filter = payload.get("accountId").and_then(Value::as_str);
    let snap = with_mail_readonly_required(
        host,
        || err("not-found", "That attachment is no longer available."),
        |c| {
            load_message_snapshot(c, account_filter, email_id)?
                .ok_or_else(|| err("not-found", "That attachment is no longer available."))
        },
    )?;
    guard.account_id = Some(snap.account_id.clone());

    let files = requests::select(
        payload,
        &Value::String(snap.account_id.clone()),
        &snap.attachments,
        false,
    )?
    .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let selected = files
        .first()
        .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let original_name = selected
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");

    let proposed = if has_rename {
        let stem = payload["renameStem"].as_str().unwrap_or("");
        if let Some(folder_id) = payload.get("folderId").and_then(Value::as_str) {
            if folder_id != snap.folder_path {
                return Err(err(
                    "source-unavailable",
                    "This attachment is no longer available. Reopen the message before adding it.",
                ));
            }
        }
        if let Some(expected_name) = payload.get("filename").and_then(Value::as_str) {
            if expected_name != original_name {
                return Err(err(
                    "source-unavailable",
                    "This attachment is no longer available. Reopen the message before adding it.",
                ));
            }
        }
        let proposed_name = filename::proposed(stem, original_name).ok_or_else(|| {
            err(
                "invalid",
                "Enter a valid filename without changing the original extension.",
            )
        })?;
        Some(proposed_name)
    } else {
        None
    };

    guard.emit_progress(host, "choosing", json!({}));
    if payload.get("canceled").and_then(Value::as_bool) == Some(true)
        || payload.get("cancelled").and_then(Value::as_bool) == Some(true)
    {
        return Err(err("cancelled", "cancelled"));
    }

    let default_name = proposed
        .as_deref()
        .or_else(|| payload.get("filename").and_then(Value::as_str))
        .unwrap_or(original_name);
    let target_path = resolve_save_target(payload, default_name)?;
    let target_str = target_path.to_string_lossy().into_owned();

    if has_rename && !filename::native_target(&target_str, original_name, PathStyle::native()) {
        return Err(err(
            "invalid",
            "The chosen filename is invalid or changes the original extension. Try Save as… again.",
        ));
    }

    guard.check_cancelled()?;
    let bytes = with_mail_readonly_required(
        host,
        || err("not-found", "That attachment is no longer available."),
        |c| resolve_file_bytes(&rt, Some(c), &snap, selected, FILE_BYTES, false),
    )?;
    guard.check_cancelled()?;

    guard.emit_progress(host, "waitingToSave", json!({}));
    guard.check_cancelled()?;
    guard.emit_progress(host, "writing", json!({}));
    guard.check_cancelled()?;

    let parent = target_path
        .parent()
        .ok_or_else(|| err("invalid", "Choose an absolute file destination."))?;
    let leaf = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| err("invalid", "Invalid destination filename."))?;

    let (written_path, identity, created_new) =
        fs_nofollow::write_file_nofollow_tracking_create(parent, leaf, &bytes, has_rename)
            .map_err(|e| {
                if has_rename && e.code == "EEXIST" {
                    err(
                "name-taken",
                "That name is already taken. The existing file was kept. Choose another name.",
            )
                } else {
                    e
                }
            })?;

    check_cancelled_after_write(&guard, &written_path, &identity, created_new)?;

    let receipt = if let Some(generation) = capture_gen {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        let saved_file = SavedFile {
            target: written_path.to_string_lossy().into_owned(),
            identity,
        };
        let finish_now = current_now_ms(&lock);
        lock.window_mut(role).saved_locations.finish(
            generation,
            &frame,
            saved_file,
            next_uuid_like(),
            finish_now,
        )
    } else {
        None
    };

    if let Some(saved_location) = receipt {
        Ok(json!({ "savedLocation": saved_location, "path": written_path }))
    } else {
        Ok(json!({ "path": written_path }))
    }
}

pub fn handle_reveal_saved_attachment(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .filter(|r| r.is_reader_surface())
        .ok_or_else(|| {
            err(
                "saved-location-unavailable",
                "This save location is no longer available. The file may have moved or changed.",
            )
        })?;
    let (frame, seed_key) = build_reader_frame(host, payload)?;
    let rt = runtime_for_profile(host.profile_dir());
    let check = {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        let now = current_now_ms(&lock);
        sync_reader_navigation(&mut lock, role, seed_key.clone());
        lock.window_mut(role)
            .saved_locations
            .begin_reveal(&frame, payload, now)
            .map_err(|_| {
                err(
                    "saved-location-unavailable",
                    "This save location is no longer available. The file may have moved or changed.",
                )
            })?
    };

    let target_path = PathBuf::from(check.target());
    let current_id = fs_nofollow::stat_regular_nofollow(&target_path).ok();
    {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        let confirm_now = current_now_ms(&lock);
        lock.window_mut(role)
            .saved_locations
            .confirm_reveal(check, &frame, current_id.as_ref(), confirm_now)
            .map_err(|_| {
                err(
                    "saved-location-unavailable",
                    "This save location is no longer available. The file may have moved or changed.",
                )
            })?;
    }

    host.diagnostics_note("revealSavedAttachment", "revealed saved attachment");
    Ok(json!({ "revealed": true }))
}

pub fn handle_download_attachments_zip(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .filter(|r| r.is_reader_surface())
        .ok_or_else(|| err("invalid", "Use attachment download in the shell or reader."))?;
    check_reader_seed_scope(host, payload)?;
    let rt = runtime_for_profile(host.profile_dir());
    let mut guard = RequestGuard::acquire(Arc::clone(&rt), role, payload)?;

    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let account_filter = payload.get("accountId").and_then(Value::as_str);
    let snap = with_mail_readonly_required(
        host,
        || err("not-found", "That attachment is no longer available."),
        |c| {
            load_message_snapshot(c, account_filter, email_id)?
                .ok_or_else(|| err("not-found", "That attachment is no longer available."))
        },
    )?;
    guard.account_id = Some(snap.account_id.clone());

    let files = requests::select(
        payload,
        &Value::String(snap.account_id.clone()),
        &snap.attachments,
        true,
    )?
    .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    if files.is_empty() {
        return Err(err("not-found", "That attachment is no longer available."));
    }

    guard.emit_progress(host, "choosing", json!({}));
    if payload.get("canceled").and_then(Value::as_bool) == Some(true)
        || payload.get("cancelled").and_then(Value::as_bool) == Some(true)
    {
        return Err(err("cancelled", "cancelled"));
    }

    let default_name = payload
        .get("filename")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| zip_pack::zip_download_name(&snap.subject));
    let target_path = resolve_save_target(payload, &default_name)?;
    let parent = target_path
        .parent()
        .ok_or_else(|| err("invalid", "Choose an absolute destination path."))?;
    let _ = fs_nofollow::inspect_regular_dir(parent)?;
    let leaf = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| err("invalid", "Invalid ZIP filename."))?;

    let mut budget = TransferBudget::default();
    let total = files.len();
    let mut parts = Vec::with_capacity(total);
    for (index, file) in files.iter().enumerate() {
        guard.check_cancelled()?;
        guard.emit_progress(
            host,
            "downloading",
            json!({ "index": index, "count": total, "total": total }),
        );
        let size_val = file.get("size").unwrap_or(&Value::Null);
        let limit = budget.read_limit(size_val)?;
        let part_key = cache::part_key(&snap.snapshot_key, file.get("id"));
        let was_cached = {
            let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            lock.cache.hit(&part_key, now_epoch_ms()).is_some()
        };
        let data = with_mail_readonly_required(
            host,
            || err("not-found", "That attachment is no longer available."),
            |c| resolve_file_bytes(&rt, Some(c), &snap, file, limit, false),
        )
        .map_err(|e| {
            if e.code == "too-large" {
                budget.map_read_too_large(size_val)
            } else {
                e
            }
        })?;
        budget.charge(data.len())?;
        guard.check_cancelled()?;
        guard.emit_progress(
            host,
            "ready",
            json!({
                "index": index,
                "count": total,
                "total": total,
                "loaded": data.len(),
                "cached": was_cached,
            }),
        );
        let name = file
            .get("filename")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("attachment")
            .to_string();
        parts.push(ZipPart { name, data });
    }

    guard.emit_progress(
        host,
        "packing",
        json!({ "index": 0, "count": total, "total": total }),
    );
    let cancel_flag = guard.cancelled_flag();
    let archive_bytes = zip_pack::pack_parts(
        &parts,
        || cancel_flag.load(Ordering::SeqCst),
        |done, pack_total| {
            let step_idx = done.min(pack_total.saturating_sub(1));
            guard.emit_progress(
                host,
                "packing",
                json!({ "index": step_idx, "count": pack_total, "total": pack_total }),
            );
        },
    )?;

    guard.emit_progress(
        host,
        "waitingToSave",
        json!({ "index": total.saturating_sub(1), "count": total, "total": total }),
    );
    guard.check_cancelled()?;
    guard.emit_progress(
        host,
        "writing",
        json!({ "index": total.saturating_sub(1), "count": total, "total": total }),
    );
    guard.check_cancelled()?;
    let (written_path, identity, created_new) =
        fs_nofollow::write_file_nofollow_tracking_create(parent, leaf, &archive_bytes, false)?;
    check_cancelled_after_write(&guard, &written_path, &identity, created_new)?;
    Ok(json!({ "path": written_path }))
}

fn cleanup_expired_temp_open_files(dir: &Path) {
    let Ok((real_dir, dir_id)) = fs_nofollow::inspect_regular_dir(dir) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&real_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut deleted = 0usize;
    for (scanned, entry) in entries.enumerate() {
        if scanned >= TEMP_OPEN_CLEANUP_SCAN_LIMIT || deleted >= TEMP_OPEN_CLEANUP_DELETE_LIMIT {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.is_empty()
            || name_str == "."
            || name_str == ".."
            || name_str.contains(['/', '\\', '\0'])
        {
            continue;
        }
        let candidate = real_dir.join(name_str);
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age <= TEMP_OPEN_MAX_AGE {
            continue;
        }
        let Ok((_, current_dir_id)) = fs_nofollow::inspect_regular_dir(&real_dir) else {
            return;
        };
        if current_dir_id != dir_id {
            return;
        }
        let Ok(file_id) = fs_nofollow::stat_regular_nofollow(&candidate) else {
            continue;
        };
        if fs_nofollow::remove_matching_regular_file(&candidate, &file_id).is_ok() {
            deleted += 1;
        }
    }
}

pub fn handle_open_attachment_externally(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .filter(|r| r.is_reader_surface())
        .ok_or_else(|| err("invalid", "Use attachment open in the shell or reader."))?;
    check_reader_seed_scope(host, payload)?;
    let rt = runtime_for_profile(host.profile_dir());
    let mut guard = RequestGuard::acquire(Arc::clone(&rt), role, payload)?;

    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let account_filter = payload.get("accountId").and_then(Value::as_str);
    let snap = with_mail_readonly_required(
        host,
        || err("not-found", "That attachment is no longer available."),
        |c| {
            load_message_snapshot(c, account_filter, email_id)?
                .ok_or_else(|| err("not-found", "That attachment is no longer available."))
        },
    )?;
    guard.account_id = Some(snap.account_id.clone());

    let files = requests::select(
        payload,
        &Value::String(snap.account_id.clone()),
        &snap.attachments,
        false,
    )?
    .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let selected = files
        .first()
        .ok_or_else(|| err("not-found", "That attachment is no longer available."))?;
    let filename = selected
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("attachment");

    let bytes = with_mail_readonly_required(
        host,
        || err("not-found", "That attachment is no longer available."),
        |c| resolve_file_bytes(&rt, Some(c), &snap, selected, FILE_BYTES, false),
    )?;
    guard.check_cancelled()?;

    let base_tmp = resolve_external_open_base(payload, cfg!(test));
    let clean_dir = fs_nofollow::create_private_dir_nofollow(&base_tmp)?;
    cleanup_expired_temp_open_files(&clean_dir);
    let safe_suffix = external_open_safe_suffix(filename);
    let leaf = format!("{}-{safe_suffix}", next_uuid_like());

    guard.emit_progress(host, "waitingToSave", json!({}));
    guard.check_cancelled()?;
    guard.emit_progress(host, "writing", json!({}));

    let (written_path, identity) =
        fs_nofollow::write_file_nofollow(&clean_dir, &leaf, &bytes, true)?;
    check_cancelled_after_write(&guard, &written_path, &identity, true)?;

    guard.emit_progress(host, "opening", json!({ "path": written_path }));
    host.diagnostics_note(
        "openAttachmentExternally",
        "prepared external attachment file",
    );
    Ok(json!({ "path": written_path }))
}

pub fn handle_attachment_save_list(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .filter(|r| r.is_reader_surface())
        .ok_or_else(|| {
            err(
                "invalid-review",
                "Use the attachment save list in the message reader.",
            )
        })?;
    let (frame, seed_key) = build_reader_frame(host, payload)?;
    let page = frame
        .frame_url
        .as_deref()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");
    if frame.destroyed
        || !frame.main_frame
        || frame.detached
        || (page != READER_BASE_URL && page != format!("{READER_BASE_URL}?role=reader"))
    {
        return Err(err(
            "invalid-review",
            "Use the attachment save list in the message reader.",
        ));
    }

    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let rt = runtime_for_profile(host.profile_dir());

    match action {
        "clear" => {
            let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            sync_reader_navigation(&mut lock, role, seed_key);
            let win = lock.window_mut(role);
            validate_save_session_state(win, "clear")?;
            win.save_session = None;
            Ok(json!({ "items": [] }))
        }
        "add" => save_list_add(host, &rt, role, seed_key, payload),
        "remove" => {
            let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
            let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            sync_reader_navigation(&mut lock, role, seed_key);
            let win = lock.window_mut(role);
            validate_save_session_state(win, "remove")?;
            let session = win
                .save_session
                .as_mut()
                .ok_or_else(|| err("invalid-review", "Add attachments to the save list first."))?;
            session.remove_by_id(id);
            let items = session.display_list();
            if session.entries.is_empty() && session.retry_stage.is_some() {
                win.save_session = None;
            }
            Ok(json!({ "items": items }))
        }
        "revise" => {
            let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            sync_reader_navigation(&mut lock, role, seed_key);
            let win = lock.window_mut(role);
            validate_save_session_state(win, "revise")?;
            let session = win
                .save_session
                .as_mut()
                .ok_or_else(|| err("invalid-review", "Add attachments to the save list first."))?;
            session.review = None;
            Ok(json!({ "items": session.display_list() }))
        }
        "retry" => save_list_retry(host, &rt, role, seed_key),
        "prepare" => save_list_prepare(host, &rt, role, seed_key, payload),
        "save" => save_list_save(host, &rt, role, seed_key, payload),
        _ => {
            let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            sync_reader_navigation(&mut lock, role, seed_key);
            let win = lock.window_mut(role);
            validate_save_session_state(win, action)?;
            Err(err(
                "invalid-review",
                "This attachment save action is unavailable.",
            ))
        }
    }
}

fn validate_save_session_state(win: &WindowRuntime, action: &str) -> Result<(), Error> {
    if action == "clear" {
        if win.save_session.as_ref().is_some_and(|s| s.busy) {
            return Err(err(
                "busy",
                "Wait for the current attachment save to finish.",
            ));
        }
        return Ok(());
    }
    if win.save_session.is_none() && action != "add" {
        return Err(err(
            "invalid-review",
            "Add attachments to the save list first.",
        ));
    }
    if win.save_session.as_ref().is_some_and(|s| s.busy) {
        return Err(err(
            "busy",
            "Wait for the current attachment save to finish.",
        ));
    }
    if let Some(session) = win.save_session.as_ref() {
        if (session.retry_stage == Some(RetryStage::Results)
            && !matches!(action, "retry" | "clear"))
            || (session.retry_stage.is_some() && action == "add")
        {
            return Err(err(
                "invalid-review",
                "Review the previous save results first.",
            ));
        }
    }
    Ok(())
}

struct SaveSessionBusyGuard {
    rt: Arc<Mutex<ProfileRuntime>>,
    role: WindowRole,
    active: bool,
}

impl SaveSessionBusyGuard {
    fn new(rt: Arc<Mutex<ProfileRuntime>>, role: WindowRole) -> Self {
        Self {
            rt,
            role,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for SaveSessionBusyGuard {
    fn drop(&mut self) {
        if self.active {
            let mut lock = self.rt.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(session) = lock.window_mut(self.role).save_session.as_mut() {
                session.busy = false;
            }
        }
    }
}

fn local_message_snapshot(
    host: &dyn SpokeHost,
    email_id: &str,
) -> Result<Option<MessageSnapshot>, Error> {
    let raw = host
        .load_local_archive_message(email_id)
        .map_err(|(code, _message)| match code.as_str() {
            "cancelled" => Error::new("cancelled", "cancelled"),
            "invalid" => Error::new("invalid", "Invalid request"),
            _ => Error::new(
                "local_archive",
                "That local attachment is no longer available.",
            ),
        })?;
    let Some(meta) = raw else {
        return Ok(None);
    };
    let folder_path = meta["folderId"].as_str().unwrap_or("").to_owned();
    let subject = meta["subject"].as_str().unwrap_or("").to_owned();
    let from_addr = meta["from"].as_str().unwrap_or("").to_owned();
    let date_iso = meta["date"].as_str().unwrap_or("").to_owned();
    let attachments = meta
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let snapshot_key = meta["snapshotKey"].as_str().unwrap_or("").to_owned();
    Ok(Some(MessageSnapshot {
        row_json: json!({
            "id": email_id,
            "account_id": LOCAL_ACCOUNT_ID,
            "folder_path": folder_path,
        }),
        account_id: LOCAL_ACCOUNT_ID.to_owned(),
        folder_path,
        subject,
        from_addr,
        date_iso,
        attachments,
        snapshot_key,
    }))
}

fn capture_save_list_entry(host: &dyn SpokeHost, payload: &Value) -> Result<SaveListEntry, Error> {
    check_reader_seed_scope(host, payload)?;
    let unavailable = || {
        err(
            "source-unavailable",
            "This attachment is no longer available. Reopen the message before adding it.",
        )
    };
    let valid_id = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.len() <= 512)
    };
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let email_val = payload.get("emailId").or_else(|| payload.get("messageId"));
    let att_val = payload.get("attachmentId");
    if !valid_id(payload.get("accountId")) || !valid_id(email_val) || !valid_id(att_val) {
        return Err(unavailable());
    }
    let email_id = email_val.and_then(Value::as_str).unwrap_or("");
    let attachment_id = att_val.and_then(Value::as_str).unwrap_or("");
    let folder_id = payload
        .get("folderId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("");

    let snap = if account_id == LOCAL_ACCOUNT_ID {
        local_message_snapshot(host, email_id)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?
    } else {
        with_mail_readonly_required(host, unavailable, |c| {
            load_message_snapshot(c, Some(account_id), email_id)?.ok_or_else(unavailable)
        })?
    };
    if !folder_id.is_empty() && snap.folder_path != folder_id {
        return Err(unavailable());
    }
    let sel_payload =
        json!({ "accountId": account_id, "emailId": email_id, "attachmentId": attachment_id });
    let files = requests::select(
        &sel_payload,
        &Value::String(account_id.to_string()),
        &snap.attachments,
        false,
    )
    .map_err(|_| unavailable())?
    .ok_or_else(unavailable)?;
    let file = files.first().ok_or_else(unavailable)?;
    let actual_name = file
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");
    if !expected_filename.is_empty() && actual_name != expected_filename {
        return Err(unavailable());
    }
    let id = serde_json::to_string(&[account_id, email_id, attachment_id])
        .unwrap_or_else(|_| format!("{account_id}:{email_id}:{attachment_id}"));
    let size = file.get("size").and_then(Value::as_i64);
    let storage_url = file
        .get("storageUrl")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let display = json!({
        "id": id,
        "filename": actual_name,
        "from": snap.from_addr,
        "subject": snap.subject,
        "date": snap.date_iso,
    });
    Ok(SaveListEntry {
        id,
        account_id: account_id.to_string(),
        email_id: email_id.to_string(),
        attachment_id: attachment_id.to_string(),
        folder_id: snap.folder_path,
        filename: actual_name.to_string(),
        size,
        storage_url,
        display,
        snapshot_fingerprint: snap.snapshot_key,
    })
}

fn verify_entry_current(
    host: &dyn SpokeHost,
    conn: Option<&Connection>,
    schema: &mut MailSchemaCache,
    entry: &SaveListEntry,
) -> Option<MessageSnapshot> {
    let snap = if entry.account_id == LOCAL_ACCOUNT_ID {
        local_message_snapshot(host, &entry.email_id).ok().flatten()?
    } else {
        let c = conn?;
        load_message_snapshot_with_schema(c, schema, Some(&entry.account_id), &entry.email_id)
            .ok()
            .flatten()?
    };
    if snap.folder_path != entry.folder_id || snap.snapshot_key != entry.snapshot_fingerprint {
        return None;
    }
    let sel = json!({ "accountId": entry.account_id, "emailId": entry.email_id, "attachmentId": entry.attachment_id });
    let has_match = requests::select(
        &sel,
        &Value::String(entry.account_id.clone()),
        &snap.attachments,
        false,
    )
    .ok()
    .flatten()
    .is_some_and(|v| !v.is_empty());
    if has_match {
        Some(snap)
    } else {
        None
    }
}

fn save_list_add(
    host: &dyn SpokeHost,
    rt: &Arc<Mutex<ProfileRuntime>>,
    role: WindowRole,
    seed_key: Option<String>,
    payload: &Value,
) -> Result<Value, Error> {
    {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        sync_reader_navigation(&mut lock, role, seed_key);
        validate_save_session_state(lock.window_mut(role), "add")?;
    }
    let entry = capture_save_list_entry(host, payload)?;
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    let win = lock.window_mut(role);
    validate_save_session_state(win, "add")?;
    let session = win.save_session.get_or_insert_with(SaveListSession::new);
    session.insert_or_update(entry)?;
    Ok(json!({ "items": session.display_list() }))
}

fn open_mail_readonly_if_needed(
    profile_dir: Option<&Path>,
    entries: &[SaveListEntry],
) -> Result<Option<Connection>, Error> {
    if entries.iter().any(|e| e.account_id != LOCAL_ACCOUNT_ID) {
        open_mail_readonly(profile_dir)
    } else {
        Ok(None)
    }
}

fn save_list_retry(
    host: &dyn SpokeHost,
    rt: &Arc<Mutex<ProfileRuntime>>,
    role: WindowRole,
    seed_key: Option<String>,
) -> Result<Value, Error> {
    let (has_remote, mut busy_guard) = {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        sync_reader_navigation(&mut lock, role, seed_key);
        let win = lock.window_mut(role);
        validate_save_session_state(win, "retry")?;
        let session = win
            .save_session
            .as_mut()
            .ok_or_else(|| err("invalid-review", "Add attachments to the save list first."))?;
        if session.retry_stage != Some(RetryStage::Results) {
            return Err(err(
                "invalid-review",
                "There are no failed files to review.",
            ));
        }
        session.busy = true;
        let has_remote = session.entries.iter().any(|e| e.account_id != LOCAL_ACCOUNT_ID);
        (has_remote, SaveSessionBusyGuard::new(Arc::clone(rt), role))
    };
    let mut run_retry = |conn: Option<&Connection>| -> Result<Value, Error> {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        let win = lock.window_mut(role);
        let session = win
            .save_session
            .as_mut()
            .ok_or_else(|| err("invalid-review", "Add attachments to the save list first."))?;
        if session.retry_stage != Some(RetryStage::Results) {
            session.busy = false;
            busy_guard.disarm();
            return Err(err(
                "invalid-review",
                "There are no failed files to review.",
            ));
        }
        session.retry_stage = Some(RetryStage::Review);
        let mut schema = MailSchemaCache::default();
        let mut unavailable = 0usize;
        let mut keep = Vec::with_capacity(session.entries.len());
        for entry in session.entries.drain(..) {
            if verify_entry_current(host, conn, &mut schema, &entry).is_some() {
                keep.push(entry);
            } else {
                unavailable += 1;
            }
        }
        session.entries = keep;
        session.entry_index.clear();
        for (idx, item) in session.entries.iter().enumerate() {
            session.entry_index.insert(item.id.clone(), idx);
        }
        if session.entries.is_empty() {
            // Reset session once all retry candidates are unavailable so add/prepare/retry do not deadlock in Review.
            win.save_session = None;
            busy_guard.disarm();
            return Ok(json!({ "items": [], "unavailable": unavailable }));
        }
        session.busy = false;
        busy_guard.disarm();
        Ok(json!({ "items": session.display_list(), "unavailable": unavailable }))
    };
    if has_remote {
        with_mail_readonly_opt(host, run_retry)
    } else {
        run_retry(None)
    }
}

fn save_list_prepare(
    host: &mut dyn SpokeHost,
    rt: &Arc<Mutex<ProfileRuntime>>,
    role: WindowRole,
    seed_key: Option<String>,
    payload: &Value,
) -> Result<Value, Error> {
    let _guard = RequestGuard::acquire(Arc::clone(rt), role, payload)?;
    let (has_remote, mut busy_guard) = {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        sync_reader_navigation(&mut lock, role, seed_key);
        let win = lock.window_mut(role);
        validate_save_session_state(win, "prepare")?;
        let session = win
            .save_session
            .as_mut()
            .ok_or_else(|| err("invalid-review", "Add attachments to the save list first."))?;
        if session.entries.is_empty() {
            return Err(err(
                "invalid-review",
                "Add attachments to the save list first.",
            ));
        }
        session.review = None;
        session.busy = true;
        let has_remote = session.entries.iter().any(|e| e.account_id != LOCAL_ACCOUNT_ID);
        (has_remote, SaveSessionBusyGuard::new(Arc::clone(rt), role))
    };

    if payload.get("canceled").and_then(Value::as_bool) == Some(true)
        || payload.get("cancelled").and_then(Value::as_bool) == Some(true)
    {
        return Ok(json!({ "cancelled": true }));
    }
    let dir_str = payload
        .get("directory")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            err(
                "invalid-review",
                "Choose a folder and at least one attachment.",
            )
        })?;

    enum PrepareOutcome {
        Unavailable(Value),
        Ready(Vec<Value>, Vec<String>),
    }
    let mut run_prepare = |mail_conn: Option<&Connection>| -> Result<PrepareOutcome, Error> {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        let win = lock.window_mut(role);
        let session = win
            .save_session
            .as_mut()
            .ok_or_else(|| err("invalid-review", "Review session closed."))?;
        let mut schema = MailSchemaCache::default();
        let mut unavailable = 0usize;
        let mut keep = Vec::with_capacity(session.entries.len());
        for entry in session.entries.drain(..) {
            if verify_entry_current(host, mail_conn, &mut schema, &entry).is_some() {
                keep.push(entry);
            } else {
                unavailable += 1;
            }
        }
        session.entries = keep;
        session.entry_index.clear();
        for (idx, item) in session.entries.iter().enumerate() {
            session.entry_index.insert(item.id.clone(), idx);
        }
        if unavailable > 0 {
            let items = session.display_list();
            if session.entries.is_empty() {
                win.save_session = None;
            } else {
                session.busy = false;
            }
            busy_guard.disarm();
            return Ok(PrepareOutcome::Unavailable(json!({
                "items": items,
                "unavailable": unavailable,
            })));
        }
        let sources = session
            .entries
            .iter()
            .map(|e| {
                json!({
                    "accountId": e.account_id,
                    "emailId": e.email_id,
                    "attachmentId": e.attachment_id,
                    "filename": e.filename,
                })
            })
            .collect();
        let ids = session.entries.iter().map(|e| e.id.clone()).collect();
        Ok(PrepareOutcome::Ready(sources, ids))
    };
    let (snapshot_sources, verified_entry_ids): (Vec<Value>, Vec<String>) = match if has_remote {
        with_mail_readonly_opt(host, &mut run_prepare)?
    } else {
        run_prepare(None)?
    } {
        PrepareOutcome::Unavailable(reply) => return Ok(reply),
        PrepareOutcome::Ready(sources, ids) => (sources, ids),
    };

    let dir_path = Path::new(dir_str);
    let (real_dir, dir_entry) = fs_nofollow::inspect_regular_dir(dir_path)?;
    let real_str = real_dir.to_string_lossy().into_owned();
    let existing: Vec<String> = fs::read_dir(&real_dir)
        .map_err(|_| {
            err(
                "destination-changed",
                "The reviewed folder is no longer available.",
            )
        })?
        .filter_map(|res| res.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let sources_val = Value::Array(snapshot_sources);
    let planned = save_list::plan(
        &Value::String(real_str.clone()),
        &sources_val,
        &existing,
        PathStyle::native(),
    )?;
    let reviewed_identity = DirectoryIdentity {
        real: PathBuf::from(&real_str),
        entry: dir_entry,
    };
    let (cur_real, cur_entry) = fs_nofollow::inspect_regular_dir(Path::new(&real_str))?;
    let current_identity = DirectoryIdentity {
        real: cur_real,
        entry: cur_entry,
    };
    save_list::check_directory(&reviewed_identity, Some(&current_identity))?;

    #[cfg(test)]
    {
        let hook = {
            let lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            lock.test_prepare_hook.clone()
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    let review_id = next_uuid_like();
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    let session = lock
        .window_mut(role)
        .save_session
        .as_mut()
        .ok_or_else(|| err("invalid-review", "Review session closed."))?;
    if session.entries.len() != planned.len()
        || session
            .entries
            .iter()
            .zip(&verified_entry_ids)
            .any(|(e, id)| e.id != *id)
    {
        session.busy = false;
        busy_guard.disarm();
        return Err(err("invalid-review", "Review session changed."));
    }
    let files_out: Vec<Value> = session
        .entries
        .iter()
        .zip(planned.iter())
        .map(|(entry, row)| {
            let mut obj = entry.display.clone();
            obj["filename"] = Value::String(row.filename.clone());
            obj["originalName"] = Value::String(entry.filename.clone());
            obj
        })
        .collect();
    let cloned_sources = session
        .entries
        .iter()
        .map(|e| SaveListEntry {
            id: e.id.clone(),
            account_id: e.account_id.clone(),
            email_id: e.email_id.clone(),
            attachment_id: e.attachment_id.clone(),
            folder_id: e.folder_id.clone(),
            filename: e.filename.clone(),
            size: e.size,
            storage_url: e.storage_url.clone(),
            display: e.display.clone(),
            snapshot_fingerprint: e.snapshot_fingerprint.clone(),
        })
        .collect();
    session.review = Some(PreparedSavePlan {
        review_id: review_id.clone(),
        directory: reviewed_identity,
        sources: cloned_sources,
        files: planned,
    });
    session.busy = false;
    busy_guard.disarm();
    Ok(json!({
        "reviewId": review_id,
        "directory": real_str,
        "files": files_out,
    }))
}

fn save_list_save(
    host: &mut dyn SpokeHost,
    rt: &Arc<Mutex<ProfileRuntime>>,
    role: WindowRole,
    seed_key: Option<String>,
    payload: &Value,
) -> Result<Value, Error> {
    let guard = RequestGuard::acquire(Arc::clone(rt), role, payload)?;
    let (plan, mut busy_guard) = {
        let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
        sync_reader_navigation(&mut lock, role, seed_key);
        let win = lock.window_mut(role);
        validate_save_session_state(win, "save")?;
        let session = win
            .save_session
            .as_mut()
            .ok_or_else(|| err("invalid-review", "Add attachments to the save list first."))?;
        let req_review_id = payload
            .get("reviewId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if session
            .review
            .as_ref()
            .is_none_or(|plan| plan.review_id != req_review_id)
        {
            return Err(err(
                "invalid-review",
                "Review the selected attachments and folder again.",
            ));
        }
        let plan = session.review.take().ok_or_else(|| {
            err(
                "invalid-review",
                "Review the selected attachments and folder again.",
            )
        })?;
        session.busy = true;
        (plan, SaveSessionBusyGuard::new(Arc::clone(rt), role))
    };

    let has_remote_sources = plan.sources.iter().any(|e| e.account_id != LOCAL_ACCOUNT_ID);
    let fallback_conn = if has_remote_sources && storage_engine(host).is_none() {
        Some(open_mail_readonly_if_needed(host.profile_dir(), &plan.sources))
    } else {
        None
    };
    let mut schema = MailSchemaCache::default();
    let mut budget = TransferBudget::default();
    let mut outcomes = Vec::with_capacity(plan.sources.len());
    let mut keep_ids = HashSet::new();

    for (entry, planned_file) in plan.sources.iter().zip(plan.files.iter()) {
        let outcome = (|| -> Result<(Value, bool), Error> {
            guard.check_cancelled()?;
            let current_dir = fs_nofollow::inspect_regular_dir(&plan.directory.real)
                .ok()
                .map(|(real, entry_id)| DirectoryIdentity {
                    real,
                    entry: entry_id,
                });
            save_list::check_directory(&plan.directory, current_dir.as_ref())?;

            let size_val = entry.size.map(|s| json!(s)).unwrap_or(Value::Null);
            let data = if entry.account_id == LOCAL_ACCOUNT_ID {
                let _snap = verify_entry_current(host, None, &mut schema, entry).ok_or_else(|| {
                    err(
                        "source-unavailable",
                        "The source attachment changed or is unavailable.",
                    )
                })?;
                let max_bytes = budget.read_limit(&size_val)?;
                host.read_local_archive_attachment(
                    &entry.email_id,
                    &entry.attachment_id,
                    max_bytes,
                )
                .map_err(|(code, _msg)| {
                    if code == "too-large" {
                        budget.map_read_too_large(&size_val)
                    } else if code == "cancelled" {
                        err("cancelled", "cancelled")
                    } else if code == "not-found" || code == "not_found" || code == "local_archive" {
                        err(
                            "source-unavailable",
                            "The source attachment changed or is unavailable.",
                        )
                    } else {
                        err("write-failed", "Could not read local attachment.")
                    }
                })?
            } else {
                let mut read_remote = |c_ref: &Connection| -> Result<Vec<u8>, Error> {
                    let snap =
                        verify_entry_current(host, Some(c_ref), &mut schema, entry).ok_or_else(
                            || {
                                err(
                                    "source-unavailable",
                                    "The source attachment changed or is unavailable.",
                                )
                            },
                        )?;
                    let max_bytes = budget.read_limit(&size_val)?;
                    let sel = json!({ "accountId": entry.account_id, "emailId": entry.email_id, "attachmentId": entry.attachment_id });
                    let files = requests::select(
                        &sel,
                        &Value::String(entry.account_id.clone()),
                        &snap.attachments,
                        false,
                    )?
                    .ok_or_else(|| {
                        err(
                            "source-unavailable",
                            "The source attachment changed or is unavailable.",
                        )
                    })?;
                    let file_val = files.first().ok_or_else(|| {
                        err(
                            "source-unavailable",
                            "The source attachment changed or is unavailable.",
                        )
                    })?;
                    resolve_file_bytes_with_schema(
                        rt,
                        Some(c_ref),
                        &mut schema,
                        &snap,
                        file_val,
                        max_bytes,
                        false,
                    )
                    .map_err(|e| {
                        if e.code == "too-large" {
                            budget.map_read_too_large(&size_val)
                        } else {
                            e
                        }
                    })
                };
                if let Some(engine) = storage_engine(host) {
                    let cancel = host.request_cancel_token();
                    let mut out: Option<Result<Vec<u8>, Error>> = None;
                    engine
                        .read(ReadLane::Pooled, cancel.as_ref(), |c_ref| {
                            out = Some(read_remote(c_ref));
                            Ok(())
                        })
                        .map_err(|_| {
                            err(
                                "source-unavailable",
                                "The source attachment changed or is unavailable.",
                            )
                        })?;
                    out.unwrap_or_else(|| {
                        Err(err(
                            "source-unavailable",
                            "The source attachment changed or is unavailable.",
                        ))
                    })?
                } else {
                    let c_ref = fallback_conn
                        .as_ref()
                        .and_then(|res| res.as_ref().ok())
                        .and_then(|opt| opt.as_ref())
                        .ok_or_else(|| {
                            err(
                                "source-unavailable",
                                "The source attachment changed or is unavailable.",
                            )
                        })?;
                    read_remote(c_ref)?
                }
            };
            budget.charge(data.len())?;

            guard.check_cancelled()?;
            let dir_path = plan.directory.real.as_path();
            let _ = save_list::reviewed_target(dir_path, &planned_file.filename)?;
            let (written_path, created_id) =
                fs_nofollow::write_file_nofollow(dir_path, &planned_file.filename, &data, true)?;
            let lstat_entry = fs_nofollow::stat_regular_nofollow(&written_path)
                .ok()
                .map(|id| id.entry);
            save_list::check_target(&created_id.entry, lstat_entry.as_ref())?;
            let retry_eligible = false;
            let mut row = entry.display.clone();
            row["filename"] = Value::String(planned_file.filename.clone());
            row["status"] = Value::String("saved".into());
            row["cleanupFailed"] = Value::Bool(false);
            row["retryable"] = Value::Bool(retry_eligible);
            Ok((row, retry_eligible))
        })();

        match outcome {
            Ok((row, eligible)) => {
                if eligible {
                    keep_ids.insert(entry.id.clone());
                }
                outcomes.push(row);
            }
            Err(e) => {
                let status = match e.code {
                    "EEXIST" => "collision",
                    "destination-changed" | "ENOENT" => "destination-changed",
                    "too-large" => "too-large",
                    "source-unavailable" | "not-found" => "source-unavailable",
                    "cancelled" => "cancelled",
                    _ => "write-failed",
                };
                let retry_eligible = matches!(
                    status,
                    "collision"
                        | "source-unavailable"
                        | "destination-changed"
                        | "too-large"
                        | "write-failed"
                        | "cancelled"
                );
                if retry_eligible {
                    keep_ids.insert(entry.id.clone());
                }
                let mut row = entry.display.clone();
                row["filename"] = Value::String(planned_file.filename.clone());
                row["status"] = Value::String(status.into());
                row["message"] = Value::String(e.message.into());
                row["cleanupFailed"] = Value::Bool(false);
                row["retryable"] = Value::Bool(retry_eligible);
                outcomes.push(row);
            }
        }
    }

    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    let win = lock.window_mut(role);
    if let Some(mut session) = win.save_session.take() {
        session.busy = false;
        session.entries.retain(|e| keep_ids.contains(&e.id));
        session.entry_index.clear();
        for (idx, item) in session.entries.iter().enumerate() {
            session.entry_index.insert(item.id.clone(), idx);
        }
        if !session.entries.is_empty() {
            session.retry_stage = Some(RetryStage::Results);
            win.save_session = Some(session);
        }
    }
    busy_guard.disarm();

    Ok(json!({ "files": outcomes }))
}

pub fn handle_cancel_attachment_request(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Value, Error> {
    let role = WindowRole::from_window(host.window())
        .ok_or_else(|| err("invalid", "Unsupported window for attachment cancellation."))?;
    let req_val = payload.get("requestId").unwrap_or(&Value::Null);
    let req_id = requests::request_id(req_val)
        .map_err(|e| err("invalid", e.message))?
        .ok_or_else(|| err("invalid", "A valid attachment request id is required."))?;
    let rt = runtime_for_profile(host.profile_dir());
    let lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    let found = lock
        .windows
        .get(&role)
        .and_then(|win| win.requests.get(req_id))
        .is_some_and(|slot| {
            slot.cancelled.store(true, Ordering::SeqCst);
            true
        });
    Ok(Value::Bool(found))
}

/// Build a filesystem-safe, bounded temp-filename suffix for external attachment open.
///
/// Preserves the original extension when truncating names longer than 120 characters by
/// splitting stem and extension before bounding the stem, and trims trailing `.` and
/// whitespace so neither source names nor truncated stems create Windows-invalid path
/// segments, falling back to `"attachment"` when empty.
pub fn external_open_safe_suffix(raw_name: &str) -> String {
    const MAX_LEN: usize = 120;
    let sanitized: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric()
                || matches!(c, '.' | '_' | '-' | ' ' | '(' | ')' | '[' | ']')
            {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        return "attachment".to_string();
    }
    if trimmed.len() <= MAX_LEN {
        return trimmed.to_string();
    }

    if let Some(dot_idx) = trimmed.rfind('.') {
        let ext = &trimmed[dot_idx..];
        let ext_valid = dot_idx > 0
            && ext.len() > 1
            && ext.len() < MAX_LEN
            && !ext[1..].chars().any(char::is_whitespace);
        if ext_valid {
            let max_stem_len = MAX_LEN - ext.len();
            let raw_stem = &trimmed[..dot_idx];
            let stem_slice = &raw_stem[..raw_stem.len().min(max_stem_len)];
            let clean_stem = stem_slice.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
            let final_stem = if clean_stem.is_empty() {
                &"attachment"[.."attachment".len().min(max_stem_len)]
            } else {
                clean_stem
            };
            return format!("{final_stem}{ext}");
        }
    }

    let truncated = trimmed[..MAX_LEN].trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if truncated.is_empty() {
        "attachment".to_string()
    } else {
        truncated.to_string()
    }
}

fn resolve_save_target(payload: &Value, default_filename: &str) -> Result<PathBuf, Error> {
    if let Some(target_str) = payload
        .get("targetPath")
        .or_else(|| payload.get("path"))
        .or_else(|| payload.get("filePath"))
        .and_then(Value::as_str)
    {
        let p = PathBuf::from(target_str);
        fs_nofollow::ensure_clean_absolute_path(&p)?;
        return Ok(p);
    }
    if let Some(dir_str) = payload.get("directory").and_then(Value::as_str) {
        let dir = PathBuf::from(dir_str);
        let (real_dir, _) = fs_nofollow::inspect_regular_dir(&dir)?;
        let leaf = filename::sanitize_leaf(default_filename, 240);
        return Ok(real_dir.join(leaf));
    }
    Err(err("cancelled", "cancelled"))
}

pub fn invalidate_account(profile_dir: Option<&Path>, account_id: &str) {
    let rt = runtime_for_profile(profile_dir);
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    lock.invalidate_account(account_id);
}

pub fn clear_uploads(profile_dir: Option<&Path>) {
    let rt = runtime_for_profile(profile_dir);
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    lock.clear_uploads();
}

pub fn release_uploads_from_payload(
    profile_dir: Option<&Path>,
    payload: &Value,
    include_attachments: bool,
) {
    let mut urls: Vec<String> = Vec::new();
    let mut push_url = |val: Option<&Value>| {
        if let Some(url) = val
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("local:"))
        {
            if !urls.iter().any(|u| u == url) {
                urls.push(url.to_owned());
            }
        }
    };
    push_url(payload.get("storageUrl"));
    for key in ["storageUrls", "removedStorageUrls"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for item in arr {
                push_url(Some(item));
            }
        }
    }
    if include_attachments {
        if let Some(arr) = payload.get("attachments").and_then(Value::as_array) {
            for item in arr {
                push_url(item.get("storageUrl").or(Some(item)));
            }
        }
    }
    if urls.is_empty() {
        return;
    }
    let rt = runtime_for_profile(profile_dir);
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    for url in &urls {
        lock.remove_upload(url);
    }
}

#[doc(hidden)]
pub fn completed_cache_stats(profile_dir: Option<&Path>) -> (usize, usize) {
    let rt = runtime_for_profile(profile_dir);
    let lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    lock.cache.stats()
}

#[doc(hidden)]
pub fn upload_cache_stats(profile_dir: Option<&Path>) -> (usize, usize) {
    let rt = runtime_for_profile(profile_dir);
    let lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    (lock.upload_bytes, lock.uploads.len())
}

#[cfg(test)]
pub(crate) fn insert_test_request_slot(
    profile_dir: &Path,
    role: WindowRole,
    request_id: &str,
) -> Arc<AtomicBool> {
    let rt = runtime_for_profile(Some(profile_dir));
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    let flag = Arc::new(AtomicBool::new(false));
    lock.window_mut(role).requests.insert(
        request_id.to_string(),
        RequestSlot {
            cancelled: Arc::clone(&flag),
            owner_thread: None,
            adopted: true,
        },
    );
    flag
}

#[cfg(test)]
pub(crate) fn clear_test_request_slot(profile_dir: &Path, role: WindowRole, request_id: &str) {
    let rt = runtime_for_profile(Some(profile_dir));
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    lock.window_mut(role).requests.remove(request_id);
}

#[cfg(test)]
pub(crate) fn active_request_count(profile_dir: &Path, role: WindowRole) -> usize {
    let rt = runtime_for_profile(Some(profile_dir));
    let lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    lock.windows.get(&role).map_or(0, |w| w.requests.len())
}

#[cfg(test)]
pub(crate) fn advance_clock_for_test(profile_dir: &Path, delta_ms: f64) {
    let rt = runtime_for_profile(Some(profile_dir));
    let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    lock.test_clock_offset_ms += delta_ms;
}

#[cfg(test)]
pub(crate) fn uploaded_blob_count(profile_dir: &Path) -> usize {
    let rt = runtime_for_profile(Some(profile_dir));
    let lock = rt.lock().unwrap_or_else(|e| e.into_inner());
    lock.uploads.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("morrow-att-store-{tag}-{}", next_unique_hex(8)));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn open_mail_readonly_allows_regular_sqlite_sidecar_and_rejects_live_and_symlink() {
        let dir = TempDirGuard::new("sidecar");
        let db_path = dir.0.join("mail.sqlite");
        let mut writer = Connection::open(&db_path).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY);
                 INSERT INTO accounts VALUES ('acct-1');",
            )
            .unwrap();
        writer
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        let tx = writer.transaction().unwrap();
        tx.execute("INSERT INTO accounts VALUES ('acct-2')", [])
            .unwrap();
        assert!(
            dir.0.join("mail.sqlite-journal").exists(),
            "active DELETE transaction should create mail.sqlite-journal"
        );
        let ro = open_mail_readonly(Some(&dir.0)).unwrap().unwrap();
        let count: i64 = ro
            .query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        drop(ro);
        tx.commit().unwrap();
        drop(writer);

        fs::write(dir.0.join("mail.sqlite-wal"), b"sqlite-wal-placeholder").unwrap();
        assert!(
            open_mail_readonly(Some(&dir.0)).unwrap().is_some(),
            "regular single-link SQLite -wal sidecar should be allowed"
        );
        let _ = fs::remove_file(dir.0.join("mail.sqlite-wal"));

        fs::write(dir.0.join("mail.sqlite.live"), b"live").unwrap();
        assert!(open_mail_readonly(Some(&dir.0)).is_err());
        let _ = fs::remove_file(dir.0.join("mail.sqlite.live"));

        fs::write(dir.0.join("mail.sqlite.journal"), b"pending").unwrap();
        assert!(open_mail_readonly(Some(&dir.0)).is_err());
        let _ = fs::remove_file(dir.0.join("mail.sqlite.journal"));

        #[cfg(unix)]
        {
            let target = dir.0.join("outside.wal");
            fs::write(&target, b"evil").unwrap();
            std::os::unix::fs::symlink(&target, dir.0.join("mail.sqlite-wal")).unwrap();
            assert!(open_mail_readonly(Some(&dir.0)).is_err());
            let _ = fs::remove_file(dir.0.join("mail.sqlite-wal"));

            fs::hard_link(&target, dir.0.join("mail.sqlite-wal")).unwrap();
            assert!(open_mail_readonly(Some(&dir.0)).is_err());
        }
    }

    struct OpenTestHost {
        profile: PathBuf,
    }

    impl SpokeHost for OpenTestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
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
    }

    #[test]
    fn external_open_safe_suffix_and_handler_trim_trailing_dots_whitespace_and_120_char_boundary() {
        assert_eq!(external_open_safe_suffix("report.pdf. . "), "report.pdf");
        assert_eq!(external_open_safe_suffix("..."), "attachment");
        assert_eq!(external_open_safe_suffix("   "), "attachment");
        assert_eq!(external_open_safe_suffix(". . "), "attachment");

        let space_at_120 = format!("{} tail.pdf", "a".repeat(119));
        assert_eq!(
            external_open_safe_suffix(&space_at_120),
            format!("{}.pdf", "a".repeat(116))
        );

        let dot_at_120 = format!("{}.pdf", "a".repeat(119));
        assert_eq!(
            external_open_safe_suffix(&dot_at_120),
            format!("{}.pdf", "a".repeat(116))
        );

        let all_dots_to_120 = format!("{}report.pdf", ".".repeat(120));
        assert_eq!(
            external_open_safe_suffix(&all_dots_to_120),
            "attachment.pdf"
        );

        let dir = TempDirGuard::new("open-suffix");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let attachments = json!([
            { "id": "att-trail", "filename": "invoice.pdf. ", "mimeType": "application/pdf", "size": 5, "storageUrl": "local:b1" },
            { "id": "att-120-dot", "filename": dot_at_120, "mimeType": "application/pdf", "size": 5, "storageUrl": "local:b1" },
            { "id": "att-only-dots", "filename": ". . ", "mimeType": "text/plain", "size": 5, "storageUrl": "local:b1" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'Subj', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [attachments],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b1', 'invoice.pdf', 'application/pdf', ?1)",
            [b"hello".as_slice()],
        )
        .unwrap();
        drop(db);

        let temp_open = dir.0.join("open-tmp");
        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };
        for (att_id, expected_end) in [
            ("att-trail", "-invoice.pdf"),
            ("att-120-dot", &format!("-{}.pdf", "a".repeat(116))),
            ("att-only-dots", "-attachment"),
        ] {
            let res = handle_open_attachment_externally(
                &mut host,
                &json!({
                    "accountId": "acct-1",
                    "emailId": "msg-1",
                    "attachmentId": att_id,
                    "tempDir": &temp_open,
                }),
            )
            .unwrap();
            let written = PathBuf::from(res["path"].as_str().unwrap());
            let leaf = written.file_name().unwrap().to_str().unwrap();
            assert!(!leaf.ends_with(['.', ' ']), "unexpected leaf: {leaf}");
            assert!(
                leaf.ends_with(expected_end),
                "expected leaf {leaf} to end with {expected_end}"
            );
            assert_eq!(fs::read(&written).unwrap(), b"hello");
        }
    }

    #[test]
    fn resolve_save_target_directory_sanitizes_controls_trailing_dots_and_device_names() {
        let dir = TempDirGuard::new("resolve-save-dir");
        let real_dir = strip_windows_verbatim(fs::canonicalize(&dir.0).unwrap());
        let payload = json!({ "directory": &dir.0 });

        assert_eq!(
            resolve_save_target(&payload, "dir/CON.txt. ").unwrap(),
            real_dir.join("_CON.txt")
        );
        assert_eq!(
            resolve_save_target(&payload, "bad\x07\u{202e}name.pdf . ").unwrap(),
            real_dir.join("badname.pdf")
        );
        assert_eq!(
            resolve_save_target(&payload, "..txt").unwrap(),
            real_dir.join("attachment.txt")
        );
        assert_eq!(
            resolve_save_target(&payload, "aux. ").unwrap(),
            real_dir.join("_aux")
        );
        assert_eq!(
            resolve_save_target(&payload, "a/..\\COM1.zip").unwrap(),
            real_dir.join("_COM1.zip")
        );
        assert_eq!(
            resolve_save_target(&payload, "...   ").unwrap(),
            real_dir.join("attachment")
        );
    }

    #[test]
    fn upload_attachment_accepts_25_mib_base64_and_rejects_oversize_or_mangled_typed_array() {
        struct ComposeTestHost(PathBuf);
        impl SpokeHost for ComposeTestHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.0)
            }
            fn window(&self) -> Window {
                Window::Compose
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
        }

        let dir = TempDirGuard::new("upload-cap-25mib");
        let mut compose_host = ComposeTestHost(dir.0.clone());

        let mangled = handle_upload_attachment(
            &mut compose_host,
            &json!({
                "filename": "notes.txt",
                "mimeType": "text/plain",
                "fileBytes": { "0": 72, "1": 101, "2": 108, "3": 108, "4": 111 }
            }),
        )
        .unwrap_err();
        assert_eq!(mangled.code, "invalid");
        assert_eq!(mangled.message, "That file is empty.");

        let exact_cap = vec![0x5au8; ATTACHMENT_CAP];
        let ok = handle_upload_attachment(
            &mut compose_host,
            &json!({
                "filename": "exact-25mib.bin",
                "mimeType": "application/octet-stream",
                "fileBytes": STANDARD.encode(&exact_cap)
            }),
        )
        .unwrap();
        assert_eq!(ok["size"], ATTACHMENT_CAP);
        let storage_url = ok["storageUrl"].as_str().unwrap();
        let fetched =
            handle_fetch_attachment_bytes(&mut compose_host, &json!({ "storageUrl": storage_url }))
                .unwrap();
        assert_eq!(fetched["type"], "Buffer");
        assert_eq!(fetched["encoding"], "base64");
        assert_eq!(
            STANDARD
                .decode(fetched["data"].as_str().unwrap())
                .unwrap()
                .len(),
            ATTACHMENT_CAP
        );

        let over_cap = vec![0x5au8; ATTACHMENT_CAP + 1];
        let err = handle_upload_attachment(
            &mut compose_host,
            &json!({
                "filename": "over-25mib.bin",
                "mimeType": "application/octet-stream",
                "fileBytes": STANDARD.encode(&over_cap)
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "too-large");
    }

    #[test]
    fn r11_save_list_wrong_review_id_preserves_plan_and_empty_retry_resets_session() {
        let dir = TempDirGuard::new("save-list-retry-review");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let attachments_m1 = json!([
            { "id": "att-1", "filename": "report.txt", "mimeType": "text/plain", "size": 5, "storageUrl": "local:b1" }
        ])
        .to_string();
        let attachments_m2 = json!([
            { "id": "att-2", "filename": "next.txt", "mimeType": "text/plain", "size": 4, "storageUrl": "local:b2" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'S1', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [attachments_m1],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-2', 'acct-1', 'INBOX', 'S2', 'Ada <ada@example.invalid>', '2026-07-10T11:00:00Z', ?1)",
            [attachments_m2],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b1', 'report.txt', 'text/plain', ?1)",
            [b"hello".as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b2', 'next.txt', 'text/plain', ?1)",
            [b"next".as_slice()],
        )
        .unwrap();

        let dest = dir.0.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };

        // 1. Wrong reviewId must not wipe a valid prepared save plan.
        handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "folderId": "INBOX",
                "filename": "report.txt",
            }),
        )
        .unwrap();
        let prep = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        let review_id = prep["reviewId"].as_str().unwrap().to_string();

        let wrong = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": "wrong-review-id" }),
        )
        .unwrap_err();
        assert_eq!(wrong.code, "invalid-review");

        // Force a collision so save enters RetryStage::Results using the preserved valid plan.
        fs::write(dest.join("report.txt"), b"existing").unwrap();
        let saved_retryable = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": review_id }),
        )
        .unwrap();
        assert_eq!(saved_retryable["files"][0]["status"], "collision");

        // 2. If retry drops all entries via verify_entry_current, session must reset cleanly.
        db.execute(
            "UPDATE messages SET folder_path = 'Trash' WHERE id = 'msg-1'",
            [],
        )
        .unwrap();
        let retried =
            handle_attachment_save_list(&mut host, &json!({ "action": "retry" })).unwrap();
        assert_eq!(retried["items"], json!([]));
        assert_eq!(retried["unavailable"], 1);

        let prep_empty = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap_err();
        assert_eq!(prep_empty.code, "invalid-review");
        let retry_empty =
            handle_attachment_save_list(&mut host, &json!({ "action": "retry" })).unwrap_err();
        assert_eq!(retry_empty.code, "invalid-review");

        let readded = handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-2",
                "attachmentId": "att-2",
                "folderId": "INBOX",
                "filename": "next.txt",
            }),
        )
        .unwrap();
        assert_eq!(readded["items"].as_array().unwrap().len(), 1);
        let prep2 = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        let save2 = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": prep2["reviewId"].as_str().unwrap() }),
        )
        .unwrap();
        assert_eq!(save2["files"][0]["status"], "saved");
        assert_eq!(fs::read(dest.join("next.txt")).unwrap(), b"next");

        // 3. Removing the last remaining retry entry during RetryStage::Review also resets session cleanly.
        let m2_id = json!(["acct-1", "msg-2", "att-2"]).to_string();
        handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-2",
                "attachmentId": "att-2",
                "folderId": "INBOX",
                "filename": "next.txt",
            }),
        )
        .unwrap();
        let missing_dest = dir.0.join("missing-dest");
        fs::create_dir_all(&missing_dest).unwrap();
        let prep_missing = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &missing_dest }),
        )
        .unwrap();
        fs::remove_dir_all(&missing_dest).unwrap();
        let failed_save = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": prep_missing["reviewId"].as_str().unwrap() }),
        )
        .unwrap();
        assert_eq!(failed_save["files"][0]["status"], "destination-changed");
        let retry_keep =
            handle_attachment_save_list(&mut host, &json!({ "action": "retry" })).unwrap();
        assert_eq!(retry_keep["items"].as_array().unwrap().len(), 1);
        let removed =
            handle_attachment_save_list(&mut host, &json!({ "action": "remove", "id": m2_id }))
                .unwrap();
        assert_eq!(removed["items"], json!([]));
        let add_after_remove = handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-2",
                "attachmentId": "att-2",
                "folderId": "INBOX",
                "filename": "next.txt",
            }),
        )
        .unwrap();
        assert_eq!(add_after_remove["items"].as_array().unwrap().len(), 1);
    }

    struct CancelOnWriteHost {
        profile: PathBuf,
        request_id: String,
        cancel_on_writing: bool,
    }

    impl SpokeHost for CancelOnWriteHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
        }
        fn window(&self) -> Window {
            Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, channel: &str, payload: Value) {
            if self.cancel_on_writing
                && channel == "mail:attachmentProgress"
                && payload.get("phase").and_then(Value::as_str) == Some("writing")
            {
                let cancel_payload = json!({ "requestId": &self.request_id });
                let _ = handle_cancel_attachment_request(self, &cancel_payload);
            }
        }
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
    }

    fn seed_download_cancel_db(profile_dir: &Path) {
        let db = Connection::open(profile_dir.join("mail.sqlite")).unwrap();
        let attachments = json!([
            { "id": "att-1", "filename": "report.txt", "mimeType": "text/plain", "size": 5, "storageUrl": "local:b1" },
            { "id": "att-2", "filename": "notes.txt", "mimeType": "text/plain", "size": 5, "storageUrl": "local:b2" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'Subj', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [attachments],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b1', 'report.txt', 'text/plain', ?1), ('b2', 'notes.txt', 'text/plain', ?2)",
            [b"hello".as_slice(), b"world".as_slice()],
        )
        .unwrap();
    }

    #[test]
    fn r13_cancelled_download_and_zip_clean_newly_created_files_and_keep_preexisting() {
        let dir = TempDirGuard::new("cancel-cleanup");
        seed_download_cancel_db(&dir.0);
        let dest = dir.0.join("dest");
        fs::create_dir_all(&dest).unwrap();

        // 1. Cancelled single-file download leaves no new file on disk
        let single_target = dest.join("new-report.txt");
        let mut host = CancelOnWriteHost {
            profile: dir.0.clone(),
            request_id: "req-single".into(),
            cancel_on_writing: true,
        };
        let err_single = handle_download_attachment(
            &mut host,
            &json!({
                "requestId": "req-single",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "targetPath": &single_target,
            }),
        )
        .unwrap_err();
        assert_eq!(err_single.code, "cancelled");
        assert!(!single_target.exists());

        // 2. Cancelled ZIP download leaves no new zip file on disk
        let zip_target = dest.join("new-bundle.zip");
        host.request_id = "req-zip".into();
        let err_zip = handle_download_attachments_zip(
            &mut host,
            &json!({
                "requestId": "req-zip",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentIds": ["att-1", "att-2"],
                "targetPath": &zip_target,
            }),
        )
        .unwrap_err();
        assert_eq!(err_zip.code, "cancelled");
        assert!(!zip_target.exists());

        // 3. Pre-existing same-named files are never deleted on writing-stage cancel
        let existing_single = dest.join("existing.txt");
        fs::write(&existing_single, b"keep-existing-single").unwrap();
        host.request_id = "req-existing-single".into();
        let err_existing = handle_download_attachment(
            &mut host,
            &json!({
                "requestId": "req-existing-single",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "targetPath": &existing_single,
            }),
        )
        .unwrap_err();
        assert_eq!(err_existing.code, "cancelled");
        assert_eq!(fs::read(&existing_single).unwrap(), b"keep-existing-single");

        let existing_zip = dest.join("existing.zip");
        fs::write(&existing_zip, b"keep-existing-zip").unwrap();
        host.request_id = "req-existing-zip".into();
        let err_existing_zip = handle_download_attachments_zip(
            &mut host,
            &json!({
                "requestId": "req-existing-zip",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentIds": ["att-1", "att-2"],
                "targetPath": &existing_zip,
            }),
        )
        .unwrap_err();
        assert_eq!(err_existing_zip.code, "cancelled");
        assert_eq!(fs::read(&existing_zip).unwrap(), b"keep-existing-zip");

        // 4. Direct post-write cancellation guard removes created_new=true, keeps created_new=false,
        // and refuses to unlink if file identity changed before cleanup.
        let rt = runtime_for_profile(Some(&dir.0));
        let guard = RequestGuard::acquire(
            Arc::clone(&rt),
            WindowRole::Main,
            &json!({ "requestId": "req-post-write" }),
        )
        .unwrap();
        let (created_path, created_id, created_flag) =
            fs_nofollow::write_file_nofollow_tracking_create(&dest, "post-new.txt", b"tmp", false)
                .unwrap();
        assert!(created_flag);
        guard.cancelled.store(true, Ordering::SeqCst);
        let post_err =
            check_cancelled_after_write(&guard, &created_path, &created_id, created_flag)
                .unwrap_err();
        assert_eq!(post_err.code, "cancelled");
        assert!(!created_path.exists());

        let (pre_path, pre_id, pre_flag) =
            fs_nofollow::write_file_nofollow_tracking_create(&dest, "existing.txt", b"new", false)
                .unwrap();
        assert!(!pre_flag);
        let pre_err =
            check_cancelled_after_write(&guard, &pre_path, &pre_id, pre_flag).unwrap_err();
        assert_eq!(pre_err.code, "cancelled");
        assert!(pre_path.exists());

        let (swapped_path, stale_id, swapped_flag) =
            fs_nofollow::write_file_nofollow_tracking_create(&dest, "swapped.txt", b"old", true)
                .unwrap();
        assert!(swapped_flag);
        fs::remove_file(&swapped_path).unwrap();
        fs::write(&swapped_path, b"replacement-file").unwrap();
        let swap_err = check_cancelled_after_write(&guard, &swapped_path, &stale_id, swapped_flag)
            .unwrap_err();
        assert_eq!(swap_err.code, "cancelled");
        assert_eq!(fs::read(&swapped_path).unwrap(), b"replacement-file");
    }

    #[test]
    fn r15_zip_emits_per_file_and_packing_progress_with_count_index_total() {
        struct ProgressCaptureHost {
            profile: PathBuf,
            events: Vec<(String, Value)>,
        }
        impl SpokeHost for ProgressCaptureHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.profile)
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, channel: &str, payload: Value) {
                self.events.push((channel.to_owned(), payload));
            }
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
        }

        let dir = TempDirGuard::new("r15-zip-progress");
        seed_download_cancel_db(&dir.0);
        let dest = dir.0.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let real_dest = strip_windows_verbatim(fs::canonicalize(&dest).unwrap());
        let zip_target = real_dest.join("bundle.zip");

        let mut host = ProgressCaptureHost {
            profile: dir.0.clone(),
            events: Vec::new(),
        };
        let res = handle_download_attachments_zip(
            &mut host,
            &json!({
                "requestId": "req-zip-prog",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentIds": ["att-1", "att-2"],
                "targetPath": &zip_target,
            }),
        )
        .unwrap();
        assert_eq!(res["path"], zip_target.to_string_lossy().as_ref());

        let prog: Vec<&Value> = host
            .events
            .iter()
            .filter(|(ch, _)| ch == "mail:attachmentProgress")
            .map(|(_, p)| p)
            .collect();
        let packing: Vec<&Value> = prog
            .iter()
            .copied()
            .filter(|p| p["phase"] == "packing")
            .collect();
        assert!(
            !packing.is_empty(),
            "expected packing progress events, got: {prog:?}"
        );
        assert!(
            packing
                .iter()
                .all(|p| p["count"] == 2 && p["total"] == 2 && p["index"].is_u64()),
            "packing events must include count/total/index: {packing:?}"
        );
        let max_pack_index = packing
            .iter()
            .filter_map(|p| p["index"].as_u64())
            .max()
            .unwrap_or(0);
        assert_eq!(
            max_pack_index, 1,
            "expected packing progress to advance to final 0-based index 1: {packing:?}"
        );
        let downloading: Vec<&Value> = prog
            .iter()
            .copied()
            .filter(|p| p["phase"] == "downloading")
            .collect();
        assert!(
            downloading
                .iter()
                .any(|p| p["index"] == 0 && p["count"] == 2 && p["total"] == 2)
                && downloading
                    .iter()
                    .any(|p| p["index"] == 1 && p["count"] == 2 && p["total"] == 2),
            "expected per-file downloading progress with index/count/total: {prog:?}"
        );
    }

    #[test]
    fn r15_save_list_prepare_checks_verify_entry_current_and_cancelled_is_retryable() {
        let dir = TempDirGuard::new("r15-save-list-ux4");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let att1 = json!([
            { "id": "att-1", "filename": "one.txt", "mimeType": "text/plain", "size": 3, "storageUrl": "local:b1" }
        ])
        .to_string();
        let att2 = json!([
            { "id": "att-2", "filename": "two.txt", "mimeType": "text/plain", "size": 3, "storageUrl": "local:b2" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'S1', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [att1],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-2', 'acct-1', 'INBOX', 'S2', 'Ada <ada@example.invalid>', '2026-07-10T11:00:00Z', ?1)",
            [att2],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b1', 'one.txt', 'text/plain', ?1), ('b2', 'two.txt', 'text/plain', ?2)",
            [b"one".as_slice(), b"two".as_slice()],
        )
        .unwrap();

        let dest = dir.0.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };

        handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "folderId": "INBOX",
                "filename": "one.txt",
            }),
        )
        .unwrap();
        handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-2",
                "attachmentId": "att-2",
                "folderId": "INBOX",
                "filename": "two.txt",
            }),
        )
        .unwrap();

        // Stale msg-1 before prepare -> prepare returns items + unavailable=1 instead of reviewId!
        db.execute(
            "UPDATE messages SET folder_path = 'Archive' WHERE id = 'msg-1'",
            [],
        )
        .unwrap();
        let prep_stale = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        assert_eq!(prep_stale["unavailable"], 1, "expected unavailable=1: {prep_stale}");
        assert_eq!(
            prep_stale["items"].as_array().unwrap().len(),
            1,
            "expected remaining valid item list: {prep_stale}"
        );
        assert!(prep_stale.get("reviewId").is_none());

        // Prepare remaining valid entry, then cancel before save completes -> status=cancelled & retryable=true
        let prep_ok = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        let review_id = prep_ok["reviewId"].as_str().unwrap().to_owned();
        let pre = begin_preflight_request(&host, &json!({ "requestId": "req-sl-cancel" }))
            .unwrap()
            .unwrap();
        pre.cancelled_flag().store(true, Ordering::SeqCst);
        let save_cancelled = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": review_id, "requestId": "req-sl-cancel" }),
        )
        .unwrap();
        drop(pre);
        assert_eq!(save_cancelled["files"][0]["status"], "cancelled");
        assert_eq!(save_cancelled["files"][0]["retryable"], true);
        assert!(!dest.join("two.txt").exists());

        // Retry after cancellation keeps two.txt and saves it cleanly
        let retried = handle_attachment_save_list(&mut host, &json!({ "action": "retry" })).unwrap();
        assert_eq!(retried["unavailable"], 0);
        assert_eq!(retried["items"].as_array().unwrap().len(), 1);
        let prep_retry = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        let saved_retry = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": prep_retry["reviewId"].as_str().unwrap() }),
        )
        .unwrap();
        assert_eq!(saved_retry["files"][0]["status"], "saved");
        assert_eq!(fs::read(dest.join("two.txt")).unwrap(), b"two");
    }

    #[test]
    fn r15_transfer_budget_and_save_list_distinguish_single_file_vs_combined_128_mib() {
        let mut budget = TransferBudget::default();
        let single_err = budget.read_limit(&json!(FILE_BYTES + 1)).unwrap_err();
        assert_eq!(single_err.code, "too-large");
        assert!(
            single_err.message.contains("64 MiB") && !single_err.message.contains("128 MiB"),
            "single-file limit message should mention 64 MiB: {}",
            single_err.message
        );

        assert_eq!(budget.read_limit(&json!(64 * crate::MIB)).unwrap(), 64 * crate::MIB);
        budget.charge(64 * crate::MIB).unwrap();
        assert_eq!(budget.read_limit(&json!(60 * crate::MIB)).unwrap(), 64 * crate::MIB);
        budget.charge(60 * crate::MIB).unwrap();

        let combined_err = budget.read_limit(&json!(10 * crate::MIB)).unwrap_err();
        assert_eq!(combined_err.code, "too-large");
        assert!(
            combined_err.message.contains("128 MiB")
                && combined_err.message.to_ascii_lowercase().contains("combined"),
            "combined budget error must distinguish combined 128 MiB limit: {}",
            combined_err.message
        );
    }

    #[test]
    fn r15_cancel_attachment_request_rejects_invalid_and_reports_false_for_unknown() {
        let dir = TempDirGuard::new("r15-cancel-status");
        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };
        let missing_id = handle_cancel_attachment_request(&mut host, &json!({})).unwrap_err();
        assert_eq!(missing_id.code, "invalid");
        let bad_id = handle_cancel_attachment_request(&mut host, &json!({ "requestId": "../bad" }))
            .unwrap_err();
        assert_eq!(bad_id.code, "invalid");
        let unknown =
            handle_cancel_attachment_request(&mut host, &json!({ "requestId": "req-unknown" }))
                .unwrap();
        assert_eq!(unknown, Value::Bool(false));
    }

    #[test]
    fn r18_sanitize_upload_filename_normalizes_paths_controls_devices_and_utf8_bytes() {
        assert_eq!(sanitize_upload_filename(r"..\..\secret.txt"), "secret.txt");
        assert_eq!(sanitize_upload_filename(r"..\"), "attachment");
        assert_eq!(sanitize_upload_filename(r"a/b\..\"), "attachment");
        assert_eq!(
            sanitize_upload_filename(r"C:\picked\nested\report.pdf"),
            "report.pdf"
        );
        assert_eq!(
            sanitize_upload_filename("invoice\u{202e}fdp.exe"),
            "invoicefdp.exe"
        );
        assert_eq!(sanitize_upload_filename("notes\x7f.txt"), "notes.txt");
        assert_eq!(sanitize_upload_filename("CON.txt."), "_CON.txt");
        assert_eq!(sanitize_upload_filename("NUL.2026.csv "), "_NUL.2026.csv");
        assert_eq!(sanitize_upload_filename("report.pdf. . "), "report.pdf");
        assert_eq!(sanitize_upload_filename("  \u{202e}\x7f  "), "attachment");

        let long_cjk = format!("{}.pdf", "圖".repeat(100));
        let clipped_cjk = sanitize_upload_filename(&long_cjk);
        assert!(
            clipped_cjk.len() <= 255,
            "expected <= 255 UTF-8 bytes, got {}",
            clipped_cjk.len()
        );
        assert!(clipped_cjk.ends_with(".pdf"), "lost ext: {clipped_cjk}");

        let long_emoji = format!("{}.png", "😀".repeat(100));
        let clipped_emoji = sanitize_upload_filename(&long_emoji);
        assert!(
            clipped_emoji.len() <= 255,
            "expected <= 255 UTF-8 bytes, got {}",
            clipped_emoji.len()
        );
        assert!(clipped_emoji.ends_with(".png"), "lost ext: {clipped_emoji}");
    }

    #[test]
    fn handle_open_attachment_externally_ignores_ipc_payload_filename_override() {
        let dir = TempDirGuard::new("open-ignore-payload-filename");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let attachments = json!([
            { "id": "att-cmd", "filename": "script.command", "mimeType": "application/octet-stream", "size": 5, "storageUrl": "local:b1" },
            { "id": "att-empty", "filename": "", "mimeType": "application/octet-stream", "size": 5, "storageUrl": "local:b1" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'Subj', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [attachments],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b1', 'script.command', 'application/octet-stream', ?1)",
            [b"hello".as_slice()],
        )
        .unwrap();
        drop(db);

        let temp_open = dir.0.join("open-tmp");
        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };

        // Forged IPC payload.filename must not overwrite DB extension.
        let res_cmd = handle_open_attachment_externally(
            &mut host,
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-cmd",
                "filename": "harmless.txt",
                "tempDir": &temp_open,
            }),
        )
        .unwrap();
        let leaf_cmd = PathBuf::from(res_cmd["path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            leaf_cmd.ends_with("-script.command"),
            "DB filename must win over IPC payload.filename, got {leaf_cmd}"
        );

        // Empty DB filename must fall back to safe default, not IPC payload.filename.
        let res_empty = handle_open_attachment_externally(
            &mut host,
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-empty",
                "filename": "spoofed.command",
                "tempDir": &temp_open,
            }),
        )
        .unwrap();
        let leaf_empty = PathBuf::from(res_empty["path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            leaf_empty.ends_with("-attachment"),
            "empty DB filename must fall back to attachment, got {leaf_empty}"
        );
    }

    #[test]
    fn external_open_safe_suffix_preserves_extension_and_handles_boundaries() {
        let long_pdf = format!("{}.pdf", "a".repeat(119));
        let res_pdf = external_open_safe_suffix(&long_pdf);
        assert_eq!(res_pdf, format!("{}.pdf", "a".repeat(116)));
        assert!(res_pdf.len() <= 120);

        let multi_dot_cmd = format!("{}.pdf.command", "a".repeat(116));
        let res_cmd = external_open_safe_suffix(&multi_dot_cmd);
        assert_eq!(res_cmd, format!("{}.command", "a".repeat(112)));
        assert!(res_cmd.len() <= 120);

        let all_dots_pdf = format!("{}report.pdf", ".".repeat(120));
        assert_eq!(external_open_safe_suffix(&all_dots_pdf), "attachment.pdf");

        let overlong_ext = format!("report.{}", "x".repeat(130));
        let res_overlong = external_open_safe_suffix(&overlong_ext);
        assert_eq!(res_overlong.len(), 120);
        assert!(res_overlong.starts_with("report."));
        assert!(!res_overlong.ends_with(['.', ' ']));

        let no_ext = "a".repeat(150);
        assert_eq!(external_open_safe_suffix(&no_ext), "a".repeat(120));

        let dotfile_no_ext = format!(".{}", "a".repeat(130));
        assert_eq!(
            external_open_safe_suffix(&dotfile_no_ext),
            format!(".{}", "a".repeat(119))
        );

        let dot_space_no_ext = format!("{}. tail", "a".repeat(119));
        assert_eq!(
            external_open_safe_suffix(&dot_space_no_ext),
            "a".repeat(119)
        );
    }

    type LoadMessageHook = Arc<dyn Fn(&str) + Send + Sync>;

    struct LocalArchiveTestHost {
        profile: PathBuf,
        messages: HashMap<String, Value>,
        attachments: HashMap<(String, String), Vec<u8>>,
        on_load_message: Option<LoadMessageHook>,
    }

    impl SpokeHost for LocalArchiveTestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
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
        fn load_local_archive_message(
            &self,
            email_id: &str,
        ) -> Result<Option<Value>, (String, String)> {
            if let Some(cb) = &self.on_load_message {
                cb(email_id);
            }
            Ok(self.messages.get(email_id).cloned())
        }
        fn read_local_archive_attachment(
            &self,
            email_id: &str,
            attachment_id: &str,
            _max_bytes: usize,
        ) -> Result<Vec<u8>, (String, String)> {
            self.attachments
                .get(&(email_id.to_owned(), attachment_id.to_owned()))
                .cloned()
                .ok_or_else(|| ("not-found".to_owned(), "missing".to_owned()))
        }
    }

    fn make_local_archive_meta(
        folder_id: &str,
        subject: &str,
        att_id: &str,
        filename: &str,
        size: usize,
        snapshot_key: &str,
    ) -> Value {
        json!({
            "folderId": folder_id,
            "subject": subject,
            "from": "Local <local@example.invalid>",
            "date": "2026-07-10T10:00:00Z",
            "snapshotKey": snapshot_key,
            "attachments": [
                {
                    "id": att_id,
                    "filename": filename,
                    "mimeType": "text/plain",
                    "size": size,
                }
            ]
        })
    }

    #[test]
    fn save_list_concurrent_mutations_respect_busy_and_retry_stage_without_panic() {
        use std::sync::Barrier;

        let dir = TempDirGuard::new("save-list-toctou");
        let dest = dir.0.join("dest");
        fs::create_dir_all(&dest).unwrap();

        let mut messages = HashMap::new();
        messages.insert(
            "local-1".to_owned(),
            make_local_archive_meta("Archive", "L1", "att-1", "one.txt", 3, "snap-1"),
        );
        messages.insert(
            "local-2".to_owned(),
            make_local_archive_meta("Archive", "L2", "att-2", "two.txt", 3, "snap-2"),
        );
        messages.insert(
            "local-3".to_owned(),
            make_local_archive_meta("Archive", "L3", "att-3", "three.txt", 5, "snap-3"),
        );
        let mut attachments = HashMap::new();
        attachments.insert(("local-1".to_owned(), "att-1".to_owned()), b"one".to_vec());
        attachments.insert(("local-2".to_owned(), "att-2".to_owned()), b"two".to_vec());
        attachments.insert(("local-3".to_owned(), "att-3".to_owned()), b"three".to_vec());

        let mut host = LocalArchiveTestHost {
            profile: dir.0.clone(),
            messages: messages.clone(),
            attachments: attachments.clone(),
            on_load_message: None,
        };

        for (email_id, att_id, fname) in [
            ("local-1", "att-1", "one.txt"),
            ("local-2", "att-2", "two.txt"),
        ] {
            handle_attachment_save_list(
                &mut host,
                &json!({
                    "action": "add",
                    "accountId": LOCAL_ACCOUNT_ID,
                    "emailId": email_id,
                    "attachmentId": att_id,
                    "folderId": "Archive",
                    "filename": fname,
                }),
            )
            .unwrap();
        }

        // Part 1: During prepare's unlocked window, concurrent remove & add (including an add
        // that passed the initial check before prepare set busy=true) must return code == "busy"
        // and prepare must complete cleanly without panicking.
        let add_in_io = Arc::new(Barrier::new(2));
        let prepare_in_window = Arc::new(Barrier::new(2));
        let release_prepare = Arc::new(Barrier::new(2));

        let profile_for_add = dir.0.clone();
        let messages_for_add = messages.clone();
        let attachments_for_add = attachments.clone();
        let add_in_io_t = Arc::clone(&add_in_io);
        let prepare_in_window_t = Arc::clone(&prepare_in_window);
        let release_prepare_t = Arc::clone(&release_prepare);

        let add_thread = std::thread::spawn(move || {
            let mut add_host = LocalArchiveTestHost {
                profile: profile_for_add,
                messages: messages_for_add,
                attachments: attachments_for_add,
                on_load_message: Some(Arc::new(move |email_id| {
                    if email_id == "local-3" {
                        add_in_io_t.wait();
                        prepare_in_window_t.wait();
                    }
                })),
            };
            let res = handle_attachment_save_list(
                &mut add_host,
                &json!({
                    "action": "add",
                    "accountId": LOCAL_ACCOUNT_ID,
                    "emailId": "local-3",
                    "attachmentId": "att-3",
                    "folderId": "Archive",
                    "filename": "three.txt",
                }),
            );
            release_prepare_t.wait();
            res
        });

        // Wait until concurrent add has passed the initial check and is inside capture_save_list_entry.
        add_in_io.wait();

        let profile_for_remove = dir.0.clone();
        let messages_for_remove = messages.clone();
        let attachments_for_remove = attachments.clone();
        let prepare_in_window_h = Arc::clone(&prepare_in_window);
        let release_prepare_h = Arc::clone(&release_prepare);
        let remove_result: Arc<Mutex<Option<Result<Value, Error>>>> = Arc::new(Mutex::new(None));
        let remove_result_h = Arc::clone(&remove_result);

        let rt = runtime_for_profile(Some(&dir.0));
        {
            let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            lock.test_prepare_hook = Some(Arc::new(move || {
                // Attempt concurrent remove while prepare holds busy=true and released rt lock.
                let mut rem_host = LocalArchiveTestHost {
                    profile: profile_for_remove.clone(),
                    messages: messages_for_remove.clone(),
                    attachments: attachments_for_remove.clone(),
                    on_load_message: None,
                };
                let rem_id = json!([LOCAL_ACCOUNT_ID, "local-2", "att-2"]).to_string();
                let rem_res = handle_attachment_save_list(
                    &mut rem_host,
                    &json!({ "action": "remove", "id": rem_id }),
                );
                *remove_result_h.lock().unwrap() = Some(rem_res);

                // Now let the in-flight add finish capture_save_list_entry and attempt to commit
                // while prepare is still busy=true.
                prepare_in_window_h.wait();
                release_prepare_h.wait();
            }));
        }

        let prep = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        {
            let mut lock = rt.lock().unwrap_or_else(|e| e.into_inner());
            lock.test_prepare_hook = None;
        }
        assert_eq!(prep["files"].as_array().unwrap().len(), 2);

        let add_res = add_thread.join().unwrap();
        assert_eq!(
            add_res.unwrap_err().code,
            "busy",
            "in-flight add must fail with busy when prepare owns the session"
        );
        let rem_res = remove_result.lock().unwrap().take().unwrap();
        assert_eq!(
            rem_res.unwrap_err().code,
            "busy",
            "concurrent remove during prepare must fail with busy"
        );

        // Part 2: An in-flight add that passed the pre-check before save transitioned into
        // RetryStage::Results must NOT bypass RetryStage::Results.
        let add_before_save = Arc::new(Barrier::new(2));
        let save_entered_results = Arc::new(Barrier::new(2));
        let add_before_save_t = Arc::clone(&add_before_save);
        let save_entered_results_t = Arc::clone(&save_entered_results);

        let profile_for_add2 = dir.0.clone();
        let messages_for_add2 = messages.clone();
        let attachments_for_add2 = attachments.clone();
        let add_results_thread = std::thread::spawn(move || {
            let mut add_host = LocalArchiveTestHost {
                profile: profile_for_add2,
                messages: messages_for_add2,
                attachments: attachments_for_add2,
                on_load_message: Some(Arc::new(move |email_id| {
                    if email_id == "local-3" {
                        add_before_save_t.wait();
                        save_entered_results_t.wait();
                    }
                })),
            };
            handle_attachment_save_list(
                &mut add_host,
                &json!({
                    "action": "add",
                    "accountId": LOCAL_ACCOUNT_ID,
                    "emailId": "local-3",
                    "attachmentId": "att-3",
                    "folderId": "Archive",
                    "filename": "three.txt",
                }),
            )
        });

        add_before_save.wait();

        // Force collision on one.txt so save transitions session into RetryStage::Results.
        fs::write(dest.join("one.txt"), b"existing").unwrap();
        let review_id = prep["reviewId"].as_str().unwrap().to_owned();
        let saved = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": review_id }),
        )
        .unwrap();
        assert_eq!(saved["files"][0]["status"], "collision");
        assert_eq!(saved["files"][1]["status"], "saved");

        save_entered_results.wait();
        let add_after_results = add_results_thread.join().unwrap();
        assert_eq!(
            add_after_results.unwrap_err().code,
            "invalid-review",
            "in-flight add must not bypass RetryStage::Results"
        );

        let retried = handle_attachment_save_list(&mut host, &json!({ "action": "retry" })).unwrap();
        assert_eq!(
            retried["items"].as_array().unwrap().len(),
            1,
            "only the failed collision item should remain in retry list"
        );
    }

    #[test]
    fn save_list_save_mixed_local_and_remote_saves_local_when_mail_db_unavailable() {
        let dir = TempDirGuard::new("save-list-mixed-local-maildb-err");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let remote_atts = json!([
            { "id": "att-remote", "filename": "remote.txt", "mimeType": "text/plain", "size": 6, "storageUrl": "local:b-remote" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-remote', 'acct-1', 'INBOX', 'Remote', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [remote_atts],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b-remote', 'remote.txt', 'text/plain', ?1)",
            [b"remote".as_slice()],
        )
        .unwrap();
        drop(db);

        let mut messages = HashMap::new();
        messages.insert(
            "local-msg".to_owned(),
            make_local_archive_meta("Archive", "Local", "att-local", "local.txt", 10, "snap-local"),
        );
        let mut attachments = HashMap::new();
        attachments.insert(
            ("local-msg".to_owned(), "att-local".to_owned()),
            b"local-data".to_vec(),
        );

        let dest = dir.0.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let mut host = LocalArchiveTestHost {
            profile: dir.0.clone(),
            messages,
            attachments,
            on_load_message: None,
        };

        handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": LOCAL_ACCOUNT_ID,
                "emailId": "local-msg",
                "attachmentId": "att-local",
                "folderId": "Archive",
                "filename": "local.txt",
            }),
        )
        .unwrap();
        handle_attachment_save_list(
            &mut host,
            &json!({
                "action": "add",
                "accountId": "acct-1",
                "emailId": "msg-remote",
                "attachmentId": "att-remote",
                "folderId": "INBOX",
                "filename": "remote.txt",
            }),
        )
        .unwrap();

        let prep = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        let review_id = prep["reviewId"].as_str().unwrap().to_owned();

        // Make mail.db fail open_mail_readonly_if_needed with an Err.
        fs::write(dir.0.join("mail.sqlite.live"), b"live").unwrap();

        let saved = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": review_id }),
        )
        .unwrap();
        let files = saved["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(
            files[0]["status"], "saved",
            "local archive attachment must still save when mail.db is unavailable: {saved}"
        );
        assert_eq!(fs::read(dest.join("local.txt")).unwrap(), b"local-data");
        assert_eq!(
            files[1]["status"], "source-unavailable",
            "remote attachment must fail when mail.db is unavailable: {saved}"
        );
        assert!(!dest.join("remote.txt").exists());
    }

    #[test]
    fn w6_rust3_upload_skips_delete_pragma_under_shared_reader_and_routes_through_engine() {
        use morrow_ipc_dispatcher::runtime_seam::StorageHandle;
        use morrow_storage_core::{JournalPolicy, MailDbConfig};

        let dir = TempDirGuard::new("w6-rust3-upload-pragma-probe");
        let canon_dir = fs::canonicalize(&dir.0).unwrap();
        let db_path = canon_dir.join("mail.sqlite");
        let init = Connection::open(&db_path).unwrap();
        init.pragma_update(None, "journal_mode", "WAL").unwrap();
        init.execute_batch(
            "CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        drop(init);

        // Hold an active SHARED lock on another connection.
        let reader = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _count: i64 = reader
            .query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))
            .unwrap();

        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };
        let started = Instant::now();
        let uploaded = handle_upload_attachment(
            &mut host,
            &json!({
                "filename": "note.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"hello"),
            }),
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(uploaded["size"], 5);
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "handle_upload_attachment stalled under SHARED reader: {elapsed:?}"
        );
        reader.execute_batch("COMMIT;").unwrap();
        drop(reader);

        let verify = Connection::open(&db_path).unwrap();
        let mode: String = verify
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(
            mode.eq_ignore_ascii_case("wal"),
            "WAL mode must be preserved without wild PRAGMA journal_mode = DELETE, got {mode}"
        );
        drop(verify);

        // Verify MailDbEngine routing via SpokeHost::storage_handle() for upload + fetch.
        struct EngineAttachmentHost {
            profile: PathBuf,
            engine: Arc<MailDbEngine>,
        }
        impl SpokeHost for EngineAttachmentHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.profile)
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

        let engine_dir = TempDirGuard::new("p1-w4c-upload-engine");
        let engine = Arc::new(
            MailDbEngine::open(
                MailDbConfig::new(&engine_dir.0, "mail.sqlite")
                    .with_policy(JournalPolicy::LiveDeleteFallback),
            )
            .unwrap(),
        );
        let mut engine_host = EngineAttachmentHost {
            profile: engine_dir.0.clone(),
            engine: Arc::clone(&engine),
        };
        let res = handle_upload_attachment(
            &mut engine_host,
            &json!({
                "filename": "via-engine.txt",
                "mimeType": "text/plain",
                "fileBytes": STANDARD.encode(b"engine-bytes"),
            }),
        )
        .unwrap();
        let storage_url = res["storageUrl"].as_str().unwrap().to_owned();
        let fetched = handle_fetch_attachment_bytes(
            &mut engine_host,
            &json!({ "storageUrl": storage_url }),
        )
        .unwrap();
        let decoded = STANDARD
            .decode(fetched["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, b"engine-bytes");
        engine.shutdown().unwrap();
    }

    #[test]
    fn w6_rust3_open_attachment_externally_cleans_expired_temp_files_safely() {
        let dir = TempDirGuard::new("w6-rust3-open-temp-cleanup");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let attachments = json!([
            { "id": "att-1", "filename": "report.pdf", "mimeType": "application/pdf", "size": 5, "storageUrl": "local:b1" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'Subj', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [attachments],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b1', 'report.pdf', 'application/pdf', ?1)",
            [b"hello".as_slice()],
        )
        .unwrap();
        drop(db);

        let custom_tmp = dir.0.join("temp-open");
        fs::create_dir_all(&custom_tmp).unwrap();

        let old_time =
            std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60);
        let fresh_time =
            std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60);

        let stale_path = custom_tmp.join("old-attachment.pdf");
        fs::write(&stale_path, b"stale").unwrap();
        fs::File::options()
            .write(true)
            .open(&stale_path)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        let fresh_path = custom_tmp.join("fresh-attachment.pdf");
        fs::write(&fresh_path, b"fresh").unwrap();
        fs::File::options()
            .write(true)
            .open(&fresh_path)
            .unwrap()
            .set_modified(fresh_time)
            .unwrap();

        // Subdirectory with an old file inside must never be traversed or deleted.
        let nested_dir = custom_tmp.join("nested");
        fs::create_dir_all(&nested_dir).unwrap();
        let nested_old = nested_dir.join("inside-old.pdf");
        fs::write(&nested_old, b"nested").unwrap();
        fs::File::options()
            .write(true)
            .open(&nested_old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        #[cfg(unix)]
        let external_target = {
            let ext = dir.0.join("outside-old.txt");
            fs::write(&ext, b"keep-me").unwrap();
            fs::File::options()
                .write(true)
                .open(&ext)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
            std::os::unix::fs::symlink(&ext, custom_tmp.join("stale-symlink.txt")).unwrap();
            ext
        };

        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };
        let res = handle_open_attachment_externally(
            &mut host,
            &json!({
                "accountId": "acct-1",
                "emailId": "msg-1",
                "attachmentId": "att-1",
                "tempDir": custom_tmp.to_str().unwrap(),
            }),
        )
        .unwrap();
        let opened = PathBuf::from(res["path"].as_str().unwrap());
        assert!(opened.exists(), "newly written temp attachment must exist");
        assert!(
            !stale_path.exists(),
            "expired (>24h) regular file must be cleaned up"
        );
        assert!(
            fresh_path.exists(),
            "fresh (<24h) regular file must be preserved"
        );
        assert!(
            nested_old.exists(),
            "cleanup must not descend into subdirectories"
        );
        #[cfg(unix)]
        {
            assert!(
                external_target.exists(),
                "cleanup must never follow symlinks or delete external targets"
            );
            assert!(
                fs::symlink_metadata(custom_tmp.join("stale-symlink.txt")).is_ok(),
                "cleanup must skip symlinks"
            );
        }
    }

    #[test]
    fn w6_rust3_save_list_save_reuses_snapshot_and_caches_schema_pragmas() {
        let dir = TempDirGuard::new("w6-rust3-save-list-cache");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let atts1 = json!([
            { "id": "att-1", "filename": "one.txt", "mimeType": "text/plain", "size": 3, "storageUrl": "local:b1" },
            { "id": "att-2", "filename": "two.txt", "mimeType": "text/plain", "size": 3, "storageUrl": "local:b2" }
        ])
        .to_string();
        let atts2 = json!([
            { "id": "att-3", "filename": "three.txt", "mimeType": "text/plain", "size": 5, "storageUrl": "local:b3" }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'S1', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [atts1],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-2', 'acct-1', 'INBOX', 'S2', 'Ada <ada@example.invalid>', '2026-07-10T10:01:00Z', ?1)",
            [atts2],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b1', 'one.txt', 'text/plain', ?1)",
            [b"one".as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b2', 'two.txt', 'text/plain', ?1)",
            [b"two".as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b3', 'three.txt', 'text/plain', ?1)",
            [b"three".as_slice()],
        )
        .unwrap();
        drop(db);

        let dest = dir.0.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };

        for (email_id, att_id, name) in [
            ("msg-1", "att-1", "one.txt"),
            ("msg-1", "att-2", "two.txt"),
            ("msg-2", "att-3", "three.txt"),
        ] {
            handle_attachment_save_list(
                &mut host,
                &json!({
                    "action": "add",
                    "accountId": "acct-1",
                    "emailId": email_id,
                    "attachmentId": att_id,
                    "folderId": "INBOX",
                    "filename": name,
                }),
            )
            .unwrap();
        }

        let prep = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "prepare", "directory": &dest }),
        )
        .unwrap();
        let review_id = prep["reviewId"].as_str().unwrap().to_owned();

        reset_test_query_counters();
        let saved = handle_attachment_save_list(
            &mut host,
            &json!({ "action": "save", "reviewId": review_id }),
        )
        .unwrap();
        let (snapshot_loads, schema_pragmas) = test_query_counters();

        let files = saved["files"].as_array().unwrap();
        assert_eq!(files.len(), 3);
        for f in files {
            assert_eq!(f["status"], "saved", "unexpected file outcome: {f}");
        }
        assert_eq!(fs::read(dest.join("one.txt")).unwrap(), b"one");
        assert_eq!(fs::read(dest.join("two.txt")).unwrap(), b"two");
        assert_eq!(fs::read(dest.join("three.txt")).unwrap(), b"three");
        assert_eq!(
            snapshot_loads, 3,
            "save_list_save must load each entry's snapshot once via verify_entry_current, not twice"
        );
        assert_eq!(
            schema_pragmas, 5,
            "save_list_save must cache messages/accounts/blobs schema PRAGMAs per connection (5 total across 3 files, not repeated per load)"
        );
    }

    #[test]
    fn decode_upload_bytes_rejects_oversized_base64_before_decoding() {
        // Non-base64 payload exceeding the 25 MiB encoded cap must fail as `too-large`
        // before attempting base64 decoding (not `invalid`).
        let oversized_invalid_b64 = "!".repeat(ATTACHMENT_CAP.div_ceil(3) * 4 + 4);
        let err_str =
            decode_upload_bytes(&json!({ "fileBytes": oversized_invalid_b64 })).unwrap_err();
        assert_eq!(err_str.code, "too-large");

        let err_obj = decode_upload_bytes(&json!({
            "fileBytes": { "encoding": "base64", "data": oversized_invalid_b64 }
        }))
        .unwrap_err();
        assert_eq!(err_obj.code, "too-large");

        // Exact ATTACHMENT_CAP + 1 encoded in URL_SAFE_NO_PAD is also rejected pre-decode.
        let over_unpadded = "A".repeat((ATTACHMENT_CAP / 3) * 4 + 3);
        assert_eq!(base64_decoded_len_bound(over_unpadded.as_bytes()), ATTACHMENT_CAP + 1);
        let err_unpadded =
            decode_upload_bytes(&json!({ "fileBytes": over_unpadded })).unwrap_err();
        assert_eq!(err_unpadded.code, "too-large");
    }

    #[test]
    fn resolve_file_bytes_enforces_sql_blob_length_bound_across_tables() {
        let dir = TempDirGuard::new("sql-blob-length-bound");
        let db = Connection::open(dir.0.join("mail.sqlite")).unwrap();
        let attachments = json!([
            { "id": "att-blob", "filename": "a.bin", "mimeType": "application/octet-stream", "size": 2048, "storageUrl": "local:b-big" },
            { "id": "att-blob-ok", "filename": "a-ok.bin", "mimeType": "application/octet-stream", "size": 1024, "storageUrl": "local:b-ok" },
            { "id": "att-zip", "filename": "z.bin", "mimeType": "application/octet-stream", "size": 2048 },
            { "id": "att-zip-ok", "filename": "z-ok.bin", "mimeType": "application/octet-stream", "size": 1024 },
            { "id": "att-bytes", "filename": "c.bin", "mimeType": "application/octet-stream", "size": 2048 },
            { "id": "att-bytes-ok", "filename": "c-ok.bin", "mimeType": "application/octet-stream", "size": 1024 }
        ])
        .to_string();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 1000, 'password', 'imap', 0, 'ada', 'imap.invalid', 993, 1);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, attachments_json TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
             CREATE TABLE zip_attachments (account_id TEXT NOT NULL, email_id TEXT NOT NULL, attachment_id TEXT NOT NULL, data BLOB NOT NULL);
             CREATE TABLE attachment_bytes (account_id TEXT NOT NULL, email_id TEXT NOT NULL, attachment_id TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('msg-1', 'acct-1', 'INBOX', 'Bounds', 'Ada <ada@example.invalid>', '2026-07-10T10:00:00Z', ?1)",
            [attachments],
        )
        .unwrap();

        let big = vec![0xABu8; 2048];
        let ok = vec![0xCDu8; 1024];
        db.execute(
            "INSERT INTO blobs VALUES ('b-big', 'a.bin', 'application/octet-stream', ?1)",
            [big.as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO blobs VALUES ('b-ok', 'a-ok.bin', 'application/octet-stream', ?1)",
            [ok.as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO zip_attachments VALUES ('acct-1', 'msg-1', 'att-zip', ?1)",
            [big.as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO zip_attachments VALUES ('acct-1', 'msg-1', 'att-zip-ok', ?1)",
            [ok.as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO attachment_bytes VALUES ('acct-1', 'msg-1', 'att-bytes', ?1)",
            [big.as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO attachment_bytes VALUES ('acct-1', 'msg-1', 'att-bytes-ok', ?1)",
            [ok.as_slice()],
        )
        .unwrap();
        drop(db);

        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };

        for over_id in ["att-blob", "att-zip", "att-bytes"] {
            let err = handle_fetch_attachment_bytes(
                &mut host,
                &json!({
                    "accountId": "acct-1",
                    "emailId": "msg-1",
                    "attachmentId": over_id,
                    "maxBytes": 1024,
                }),
            )
            .unwrap_err();
            assert_eq!(err.code, "too-large", "expected too-large for {over_id}");
        }

        for ok_id in ["att-blob-ok", "att-zip-ok", "att-bytes-ok"] {
            let fetched = handle_fetch_attachment_bytes(
                &mut host,
                &json!({
                    "accountId": "acct-1",
                    "emailId": "msg-1",
                    "attachmentId": ok_id,
                    "maxBytes": 1024,
                }),
            )
            .unwrap();
            let decoded = STANDARD.decode(fetched["data"].as_str().unwrap()).unwrap();
            assert_eq!(decoded, ok, "expected exact bytes for {ok_id}");
        }
    }

    #[test]
    fn local_in_memory_upload_fetch_roundtrips_outside_runtime_lock() {
        // Profile directory without mail.sqlite stores uploads in ProfileRuntime.uploads.
        let dir = TempDirGuard::new("local-upload-unlocked-encode");
        let mut host = OpenTestHost {
            profile: dir.0.clone(),
        };
        let payload_bytes: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let uploaded = handle_upload_attachment(
            &mut host,
            &json!({
                "filename": "draft-note.bin",
                "mimeType": "application/octet-stream",
                "fileBytes": STANDARD.encode(&payload_bytes),
            }),
        )
        .unwrap();
        let storage_url = uploaded["storageUrl"].as_str().unwrap();
        assert!(storage_url.starts_with("local:"));

        let fetched = handle_fetch_attachment_bytes(
            &mut host,
            &json!({ "storageUrl": storage_url }),
        )
        .unwrap();
        assert_eq!(fetched["type"], "Buffer");
        assert_eq!(fetched["encoding"], "base64");
        let decoded = STANDARD.decode(fetched["data"].as_str().unwrap()).unwrap();
        assert_eq!(decoded, payload_bytes);
    }
}
