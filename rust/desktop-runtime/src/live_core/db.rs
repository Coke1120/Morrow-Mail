use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs, io,
    panic::AssertUnwindSafe,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use morrow_attachment_store::{
    body_progress::Identity as BodyIdentity,
    preview::{self as att_preview, Preview as AttPreview},
};
use morrow_ipc_dispatcher::{
    cancel::CancelToken,
    domain::{self, BotAccountEntry},
};
use morrow_mail_engine::transport::TestLoopbackEndpoints;
use morrow_mail_protocol_parse::list::project_action as project_unsubscribe_action;
use morrow_receipt_pdf::document;
use morrow_sqlite_fts::{
    build_query_cancellable, inspect_terms, Search, SearchExecutionError, SortField,
};
use morrow_storage_core::{MailDbEngine, ReadLane};
use rusqlite::{
    functions::FunctionFlags, params, params_from_iter, Connection, OpenFlags, OptionalExtension,
    Row,
};
use serde::{
    de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::{is_nfc_quick, IsNormalized, UnicodeNormalization};

use crate::zip_directory;

use super::{
    error_envelope, fts_sync,
    local_archive_read::{build_search_excerpt, fold_nfc_lower},
    now_epoch_ms,
    recipient_index::{self, DbIdentity, RecipientIndex},
    PlatformEffects, LOCAL_FOLDERS_DB, MAIL_DB, TEMPLATES_DB,
};

const READONLY_BUSY_TIMEOUT_MS: u64 = 5_000;
const TRANSIENT_SIDECAR_MAX_WAIT: Duration = Duration::from_millis(5_000);
pub(crate) const FAST_READONLY_CACHE_SIZE_KIB: i64 = -65_536;
pub(crate) const SLOW_READONLY_CACHE_SIZE_KIB: i64 = -16_384;
const STATEMENT_CACHE_CAPACITY: usize = 64;
const LIST_COUNT_CACHE_CAPACITY: usize = 16;
const VIRTUAL_FOLDER_TOTALS_CACHE_CAPACITY: usize = 64;
const ATTACHMENT_META_CACHE_MAX_ENTRIES: usize = 65_536;
const ATTACHMENT_META_MAX_NAMES_PER_MSG: usize = 64;
const ATTACHMENT_META_MAX_NAME_BYTES: usize = 1_024;
const FOLD_SCRATCH_MAX_CAP: usize = 65_536;
const FOLD_SCRATCH_SHRINK_CAP: usize = 4_096;
const SENDER_FTS_PROBE_LIMIT: i64 = 16_384;
const ATT_KIND_ALL: u8 = 1 << 0;
const ATT_KIND_PDF: u8 = 1 << 1;
const ATT_KIND_SPREADSHEETS: u8 = 1 << 2;
const ATT_KIND_IMAGES: u8 = 1 << 3;
const ATT_KIND_ZIP: u8 = 1 << 4;
const ATT_KIND_DOCUMENTS: u8 = 1 << 5;
pub(crate) const QUERY_INTERRUPTED_CODE: &str = "__query_interrupted__";
pub(crate) const READ_CACHED_BODY_BATCH_MAX_ITEMS: usize = 4;
pub(crate) const READ_CACHED_BODY_MAX_BYTES_PER_ITEM: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidecarMode {
    #[default]
    StrictSynthetic,
    LiveSqlite,
}

pub(crate) fn is_query_interrupted_envelope(value: &Value) -> bool {
    value["error"]["code"].as_str() == Some(QUERY_INTERRUPTED_CODE)
}

fn map_db_err(err: rusqlite::Error, code: &str, message: &str) -> Value {
    if recipient_index::is_interrupted(&err) {
        error_envelope(QUERY_INTERRUPTED_CODE, "Query interrupted")
    } else {
        error_envelope(code, message)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SummaryColumns {
    pub(crate) has_from_address: bool,
    pub(crate) has_from_display_name: bool,
    pub(crate) has_text_body: bool,
    pub(crate) has_html_body: bool,
    pub(crate) has_has_body: bool,
    pub(crate) has_body_complete: bool,
    pub(crate) has_body_warning: bool,
    pub(crate) has_to_json: bool,
    pub(crate) has_cc_json: bool,
    pub(crate) has_bcc_json: bool,
    pub(crate) has_starred: bool,
    pub(crate) has_is_draft: bool,
    pub(crate) has_has_attachments: bool,
    pub(crate) has_attachments_json: bool,
    pub(crate) has_disposition_json: bool,
    pub(crate) has_gmail_id: bool,
    has_rfc_message_id: bool,
    has_date_source: bool,
    has_draft_pending: bool,
    pub(crate) has_thread_id: bool,
    pub(crate) has_recipient_headers_json: bool,
    pub(crate) has_dsn_redraft_json: bool,
    pub(crate) has_list_unsubscribe_json: bool,
}

#[cfg(test)]
std::thread_local! {
    static TEST_SCHEMA_PROBE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_OPEN_SCHEMA_PROBE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_MAILBOX_FILTER_PROBE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_schema_probe_counter() {
    TEST_SCHEMA_PROBE_CALLS.with(|c| c.set(0));
    TEST_OPEN_SCHEMA_PROBE_CALLS.with(|c| c.set(0));
    TEST_MAILBOX_FILTER_PROBE_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn schema_probe_counter() -> usize {
    TEST_SCHEMA_PROBE_CALLS.with(|c| c.get())
}

#[cfg(test)]
pub(crate) fn open_schema_probe_counter() -> usize {
    TEST_OPEN_SCHEMA_PROBE_CALLS.with(|c| c.get())
}

#[cfg(test)]
pub(crate) fn mailbox_filter_probe_counter() -> usize {
    TEST_MAILBOX_FILTER_PROBE_CALLS.with(|c| c.get())
}

impl SummaryColumns {
    pub(crate) fn detect(db: &Connection) -> Self {
        #[cfg(test)]
        TEST_SCHEMA_PROBE_CALLS.with(|c| c.set(c.get() + 1));
        let mut cols = Self::default();
        let Ok(mut stmt) = db.prepare_cached("PRAGMA table_info(messages)") else {
            return cols;
        };
        let Ok(mut rows) = stmt.query([]) else {
            return cols;
        };
        while let Ok(Some(row)) = rows.next() {
            let Ok(name) = row.get::<_, String>(1) else {
                continue;
            };
            match name.as_str() {
                "from_address" => cols.has_from_address = true,
                "from_display_name" => cols.has_from_display_name = true,
                "text_body" => cols.has_text_body = true,
                "html_body" => cols.has_html_body = true,
                "has_body" => cols.has_has_body = true,
                "body_complete" => cols.has_body_complete = true,
                "body_warning" => cols.has_body_warning = true,
                "to_json" => cols.has_to_json = true,
                "cc_json" => cols.has_cc_json = true,
                "bcc_json" => cols.has_bcc_json = true,
                "starred" => cols.has_starred = true,
                "is_draft" => cols.has_is_draft = true,
                "has_attachments" => cols.has_has_attachments = true,
                "attachments_json" => cols.has_attachments_json = true,
                "disposition_json" => cols.has_disposition_json = true,
                "gmail_id" => cols.has_gmail_id = true,
                "rfc_message_id" => cols.has_rfc_message_id = true,
                "date_source" => cols.has_date_source = true,
                "draft_pending" => cols.has_draft_pending = true,
                "thread_id" => cols.has_thread_id = true,
                "recipient_headers_json" => cols.has_recipient_headers_json = true,
                "dsn_redraft_json" => cols.has_dsn_redraft_json = true,
                "list_unsubscribe_json" => cols.has_list_unsubscribe_json = true,
                _ => {}
            }
        }
        cols
    }

    fn select_exprs(&self) -> String {
        self.select_exprs_aliased(None)
    }

    fn select_exprs_aliased(&self, alias: Option<&str>) -> String {
        let col = |name: &str| match alias {
            Some(prefix) => format!("{prefix}.{name}"),
            None => name.to_owned(),
        };
        let id = col("id");
        let account_id = col("account_id");
        let folder_path = col("folder_path");
        let subject = col("subject");
        let from_addr = col("from_addr");
        let from_address = if self.has_from_address {
            col("from_address")
        } else {
            "NULL AS from_address".to_owned()
        };
        let from_display_name = if self.has_from_display_name {
            col("from_display_name")
        } else {
            "NULL AS from_display_name".to_owned()
        };
        let date_iso = col("date_iso");
        let unread = col("unread");
        let has_body = if self.has_has_body {
            col("has_body")
        } else {
            "0 AS has_body".to_owned()
        };
        let thread_id = col("thread_id");
        let snippet = col("snippet");
        let list_sort_ts = col("list_sort_ts");
        let to_json = if self.has_to_json {
            col("to_json")
        } else {
            "'[]' AS to_json".to_owned()
        };
        let cc_json = if self.has_cc_json {
            col("cc_json")
        } else {
            "'[]' AS cc_json".to_owned()
        };
        let bcc_json = if self.has_bcc_json {
            col("bcc_json")
        } else {
            "'[]' AS bcc_json".to_owned()
        };
        let starred = if self.has_starred {
            col("starred")
        } else {
            "0 AS starred".to_owned()
        };
        let is_draft = if self.has_is_draft {
            col("is_draft")
        } else {
            "0 AS is_draft".to_owned()
        };
        let has_attachments = if self.has_has_attachments {
            col("has_attachments")
        } else {
            "0 AS has_attachments".to_owned()
        };
        format!(
            "{id}, {account_id}, {folder_path}, {subject}, {from_addr}, {from_address}, {from_display_name},
             {date_iso}, {unread}, {has_body}, {thread_id}, {snippet}, {list_sort_ts},
             {to_json}, {cc_json}, {bcc_json}, {starred}, {is_draft}, {has_attachments}"
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified_ns: Option<u128>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    nlink: u64,
    #[cfg(windows)]
    creation_time: u64,
    #[cfg(windows)]
    path: std::path::PathBuf,
}

impl FileFingerprint {
    fn empty() -> Self {
        Self {
            len: 0,
            modified_ns: None,
            #[cfg(unix)]
            dev: 0,
            #[cfg(unix)]
            ino: 0,
            #[cfg(unix)]
            nlink: 1,
            #[cfg(windows)]
            creation_time: 0,
            #[cfg(windows)]
            path: std::path::PathBuf::new(),
        }
    }

    fn matches_for_mode(&self, other: &Self, mode: SidecarMode) -> bool {
        match mode {
            SidecarMode::StrictSynthetic => self == other,
            SidecarMode::LiveSqlite => {
                #[cfg(unix)]
                {
                    self.dev == other.dev && self.ino == other.ino && self.nlink == other.nlink
                }
                #[cfg(windows)]
                {
                    self.creation_time == other.creation_time && self.path == other.path
                }
                #[cfg(not(any(unix, windows)))]
                {
                    self == other
                }
            }
        }
    }
}

fn file_fingerprint(path: &Path) -> io::Result<FileFingerprint> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Database path must be a regular file without symlinks",
        ));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Database path must not have extra hard links",
        ));
    }
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Ok(FileFingerprint {
        len: meta.len(),
        modified_ns,
        #[cfg(unix)]
        dev: std::os::unix::fs::MetadataExt::dev(&meta),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(unix)]
        nlink: std::os::unix::fs::MetadataExt::nlink(&meta),
        #[cfg(windows)]
        creation_time: std::os::windows::fs::MetadataExt::creation_time(&meta),
        #[cfg(windows)]
        path: path.to_path_buf(),
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ListCountScope {
    Primary {
        boxes_json: String,
        filter_key: String,
    },
    Folder {
        account_id: String,
        folder_id: String,
        filter_key: String,
    },
    Aggregate {
        view: String,
        filter_key: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedCount {
    total: i64,
    /// When `Some(until_iso)`, valid only while `until_iso > now_iso` (matching
    /// `active_snooze_sql`) and the earliest active snooze has not changed.
    valid_until_iso: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedVirtualFolderTotals {
    totals: (i64, i64, i64, i64),
    /// Earliest active snooze `until_iso` for this account when `snooze` exists.
    /// Valid while `None` (no active snooze) or `until_iso > now_iso`, and cleared
    /// whenever `PRAGMA data_version` advances.
    valid_until_iso: Option<String>,
}

#[derive(Default)]
struct VirtualFolderTotalsCache {
    entries: HashMap<String, CachedVirtualFolderTotals>,
}

impl VirtualFolderTotalsCache {
    fn peek_valid_until(&self, account_id: &str) -> Option<Option<&str>> {
        self.entries
            .get(account_id)
            .map(|entry| entry.valid_until_iso.as_deref())
    }

    fn get(&mut self, account_id: &str, now_iso: Option<&str>) -> Option<(i64, i64, i64, i64)> {
        let valid = match self.entries.get(account_id) {
            Some(entry) => match entry.valid_until_iso.as_deref() {
                None => true,
                Some(until) => now_iso.is_some_and(|now| until > now),
            },
            None => return None,
        };
        if valid {
            self.entries.get(account_id).map(|e| e.totals)
        } else {
            self.entries.remove(account_id);
            None
        }
    }

    fn insert(
        &mut self,
        account_id: &str,
        totals: (i64, i64, i64, i64),
        valid_until_iso: Option<String>,
    ) {
        if !self.entries.contains_key(account_id)
            && self.entries.len() >= VIRTUAL_FOLDER_TOTALS_CACHE_CAPACITY
        {
            self.entries.clear();
        }
        self.entries.insert(
            account_id.to_owned(),
            CachedVirtualFolderTotals {
                totals,
                valid_until_iso,
            },
        );
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct MailOpenSchemaCaps {
    has_accounts: bool,
    has_messages: bool,
    has_mail_actions: bool,
    has_folders_well_known: bool,
    has_messages_uid: bool,
    has_accounts_mail_transport: bool,
    has_accounts_imap_host: bool,
}

impl MailOpenSchemaCaps {
    fn detect(db: &Connection) -> Self {
        #[cfg(test)]
        TEST_OPEN_SCHEMA_PROBE_CALLS.with(|c| c.set(c.get() + 1));
        let has_accounts = has_table(db, "accounts");
        let has_messages = has_table(db, "messages");
        Self {
            has_accounts,
            has_messages,
            has_mail_actions: has_table(db, "mail_actions"),
            has_folders_well_known: has_table(db, "folders")
                && has_column(db, "folders", "well_known"),
            has_messages_uid: has_messages && has_column(db, "messages", "uid"),
            has_accounts_mail_transport: has_accounts
                && has_column(db, "accounts", "mail_transport"),
            has_accounts_imap_host: has_accounts && has_column(db, "accounts", "imap_host"),
        }
    }
}

#[derive(Clone, Copy)]
struct ActiveCachedSchema {
    conn_ptr: usize,
    summary_cols: SummaryColumns,
    mailbox_filter_caps: Option<MailboxFilterCaps>,
    open_schema_caps: Option<MailOpenSchemaCaps>,
}

thread_local! {
    static ACTIVE_VIRTUAL_TOTALS_CACHE: RefCell<Option<(usize, Arc<Mutex<VirtualFolderTotalsCache>>)>> =
        const { RefCell::new(None) };
    static ACTIVE_CACHED_SCHEMA: RefCell<Option<ActiveCachedSchema>> =
        const { RefCell::new(None) };
}

struct ActiveVirtualTotalsCacheGuard {
    prev: Option<(usize, Arc<Mutex<VirtualFolderTotalsCache>>)>,
    prev_schema: Option<ActiveCachedSchema>,
}

impl ActiveVirtualTotalsCacheGuard {
    fn enter(cached: &CachedDb) -> Self {
        let conn_ptr = std::ptr::from_ref(&cached.conn) as usize;
        let cache = Arc::clone(&cached.virtual_folder_totals_cache);
        let prev = ACTIVE_VIRTUAL_TOTALS_CACHE.with(|slot| slot.replace(Some((conn_ptr, cache))));
        let schema = ActiveCachedSchema {
            conn_ptr,
            summary_cols: cached.summary_cols,
            mailbox_filter_caps: cached.mailbox_filter_caps,
            open_schema_caps: cached.open_schema_caps,
        };
        let prev_schema = ACTIVE_CACHED_SCHEMA.with(|slot| slot.replace(Some(schema)));
        Self { prev, prev_schema }
    }
}

impl Drop for ActiveVirtualTotalsCacheGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACTIVE_VIRTUAL_TOTALS_CACHE.with(|slot| {
            *slot.borrow_mut() = prev;
        });
        let prev_schema = self.prev_schema.take();
        ACTIVE_CACHED_SCHEMA.with(|slot| {
            *slot.borrow_mut() = prev_schema;
        });
    }
}

const ENGINE_SCHEMA_CACHE_MAX_ENTRIES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EngineFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    creation_time: u64,
}

fn engine_file_identity(path: &str) -> Option<EngineFileIdentity> {
    if path.is_empty() {
        return None;
    }
    let meta = fs::symlink_metadata(Path::new(path)).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(EngineFileIdentity {
        #[cfg(unix)]
        dev: std::os::unix::fs::MetadataExt::dev(&meta),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(windows)]
        creation_time: std::os::windows::fs::MetadataExt::creation_time(&meta),
    })
}

/// Cross-checkout cache key for `MailDbEngine::read` schema metadata.
///
/// Verified against `rust/storage-core/src/reader.rs`: `ReadPool::execute` moves the
/// checked-out `rusqlite::Connection` into a stack-local `CheckedOutReader`, so
/// `std::ptr::from_ref(conn) as usize` is stable for the lifetime of a single closure
/// (used in `ACTIVE_CACHED_SCHEMA.conn_ptr`), while `std::ptr::from_ref(engine) as usize`
/// is heap-stable across Fast + Pooled checkouts and worker threads for a mounted
/// `Arc<MailDbEngine>`. Pairing it with `conn.path()`, `EngineFileIdentity` (`dev`/`ino`
/// on Unix, `creation_time` on Windows), and `PRAGMA main.schema_version` preserves
/// `#![forbid(unsafe_code)]` while automatically invalidating on 60s idle-TTL reopen,
/// remount/file replacement, and online DDL.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EngineSchemaCacheKey {
    engine_ptr: usize,
    conn_path: String,
    file_identity: EngineFileIdentity,
    schema_version: i64,
}

#[derive(Clone, Copy)]
struct CachedEngineSchema {
    summary_cols: SummaryColumns,
    mailbox_filter_caps: MailboxFilterCaps,
    open_schema_caps: MailOpenSchemaCaps,
}

struct EngineSchemaCacheEntry {
    key: EngineSchemaCacheKey,
    schema: CachedEngineSchema,
}

static ENGINE_SCHEMA_CACHE: OnceLock<Mutex<Vec<EngineSchemaCacheEntry>>> = OnceLock::new();

fn engine_schema_cache() -> &'static Mutex<Vec<EngineSchemaCacheEntry>> {
    ENGINE_SCHEMA_CACHE
        .get_or_init(|| Mutex::new(Vec::with_capacity(ENGINE_SCHEMA_CACHE_MAX_ENTRIES)))
}

fn lookup_engine_schema(key: &EngineSchemaCacheKey) -> Option<CachedEngineSchema> {
    let mut entries = engine_schema_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let pos = entries.iter().position(|entry| entry.key == *key)?;
    let entry = entries.remove(pos);
    let schema = entry.schema;
    entries.push(entry);
    Some(schema)
}

fn store_engine_schema(key: EngineSchemaCacheKey, schema: CachedEngineSchema) {
    let mut entries = engine_schema_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = entries.iter().position(|entry| {
        entry.key.engine_ptr == key.engine_ptr && entry.key.conn_path == key.conn_path
    }) {
        entries.remove(pos);
    } else if entries.len() >= ENGINE_SCHEMA_CACHE_MAX_ENTRIES {
        entries.remove(0);
    }
    entries.push(EngineSchemaCacheEntry { key, schema });
}

#[cfg(test)]
fn engine_schema_cache_len() -> usize {
    engine_schema_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len()
}

struct ActiveEngineSchemaGuard {
    prev_schema: Option<ActiveCachedSchema>,
}

impl ActiveEngineSchemaGuard {
    fn enter(
        engine: &MailDbEngine,
        conn: &Connection,
        cancel_token: Option<&CancelToken>,
    ) -> Result<Self, Value> {
        if cancel_token.is_some_and(CancelToken::is_cancelled) {
            return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
        }
        let schema_version: Option<i64> =
            match conn.pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0)) {
                Ok(sv) => Some(sv),
                Err(err) if recipient_index::is_interrupted(&err) => {
                    return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
                }
                Err(_) => None,
            };
        let cache_key = schema_version.and_then(|sv| {
            let conn_path = conn.path()?;
            let file_identity = engine_file_identity(conn_path)?;
            Some(EngineSchemaCacheKey {
                engine_ptr: std::ptr::from_ref(engine) as usize,
                conn_path: conn_path.to_owned(),
                file_identity,
                schema_version: sv,
            })
        });

        let schema = if let Some(cached) = cache_key.as_ref().and_then(lookup_engine_schema) {
            cached
        } else {
            let open_schema_caps = MailOpenSchemaCaps::detect(conn);
            let summary_cols = if open_schema_caps.has_messages {
                SummaryColumns::detect(conn)
            } else {
                SummaryColumns::default()
            };
            let mailbox_filter_caps = MailboxFilterCaps::detect(conn, summary_cols);
            if cancel_token.is_some_and(CancelToken::is_cancelled) {
                return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
            }
            let detected = CachedEngineSchema {
                summary_cols,
                mailbox_filter_caps,
                open_schema_caps,
            };
            if let Some(key) = cache_key {
                store_engine_schema(key, detected);
            }
            detected
        };

        let active = ActiveCachedSchema {
            conn_ptr: std::ptr::from_ref(conn) as usize,
            summary_cols: schema.summary_cols,
            mailbox_filter_caps: Some(schema.mailbox_filter_caps),
            open_schema_caps: Some(schema.open_schema_caps),
        };
        let prev_schema = ACTIVE_CACHED_SCHEMA.with(|slot| slot.replace(Some(active)));
        Ok(Self { prev_schema })
    }
}

impl Drop for ActiveEngineSchemaGuard {
    fn drop(&mut self) {
        let prev_schema = self.prev_schema.take();
        ACTIVE_CACHED_SCHEMA.with(|slot| {
            *slot.borrow_mut() = prev_schema;
        });
    }
}

fn active_virtual_totals_cache_for_conn(
    db: &Connection,
) -> Option<Arc<Mutex<VirtualFolderTotalsCache>>> {
    let conn_ptr = std::ptr::from_ref(db) as usize;
    ACTIVE_VIRTUAL_TOTALS_CACHE.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|(ptr, _)| *ptr == conn_ptr)
            .map(|(_, cache)| Arc::clone(cache))
    })
}

fn summary_cols_for_conn(db: &Connection) -> SummaryColumns {
    let conn_ptr = std::ptr::from_ref(db) as usize;
    ACTIVE_CACHED_SCHEMA
        .with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.conn_ptr == conn_ptr)
                .map(|s| s.summary_cols)
        })
        .unwrap_or_else(|| SummaryColumns::detect(db))
}

fn mailbox_filter_caps_for_conn(db: &Connection) -> MailboxFilterCaps {
    let conn_ptr = std::ptr::from_ref(db) as usize;
    if let Some(caps) = ACTIVE_CACHED_SCHEMA.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|s| s.conn_ptr == conn_ptr)
            .and_then(|s| s.mailbox_filter_caps)
    }) {
        return caps;
    }
    let has_messages = has_table(db, "messages");
    MailboxFilterCaps::detect(
        db,
        if has_messages {
            summary_cols_for_conn(db)
        } else {
            SummaryColumns::default()
        },
    )
}

fn open_schema_caps_for_conn(db: &Connection) -> MailOpenSchemaCaps {
    let conn_ptr = std::ptr::from_ref(db) as usize;
    ACTIVE_CACHED_SCHEMA
        .with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.conn_ptr == conn_ptr)
                .and_then(|s| s.open_schema_caps)
        })
        .unwrap_or_else(|| MailOpenSchemaCaps::detect(db))
}

const ATTACHMENT_META_MAX_UNCACHEABLE: usize = 256;

struct AttachmentMetaEntry {
    folded_names: Box<[Box<str>]>,
    kind_mask: u8,
    not_only_inline: bool,
    volatile: bool,
    account_idx: u16,
    folder_idx: u16,
    list_sort_ts: i64,
    date_unknown: bool,
    gen: u64,
}

impl AttachmentMetaEntry {
    fn matches_terms(&self, folded_terms: &[String], folded_query: &str) -> bool {
        self.folded_names.iter().any(|name| {
            (!folded_query.is_empty() && name.contains(folded_query))
                || (!folded_terms.is_empty()
                    && folded_terms
                        .iter()
                        .all(|t| !t.is_empty() && name.contains(t.as_str())))
        })
    }
}

#[derive(Default)]
pub(crate) struct AttachmentMetaCache {
    entries: HashMap<Box<str>, AttachmentMetaEntry>,
    accounts: Vec<Box<str>>,
    folders: Vec<Box<str>>,
    warm_data_version: Option<i64>,
    overflowed: bool,
    uncacheable_ids: Vec<Box<str>>,
    gen: u64,
}

impl AttachmentMetaCache {
    fn get(&self, id: &str) -> Option<&AttachmentMetaEntry> {
        self.entries.get(id)
    }

    fn insert(&mut self, id: &str, entry: AttachmentMetaEntry) {
        if !self.entries.contains_key(id) && self.entries.len() >= ATTACHMENT_META_CACHE_MAX_ENTRIES
        {
            self.entries.clear();
        }
        self.warm_data_version = None;
        self.entries.insert(id.into(), entry);
    }

    fn invalidate_volatile(&mut self) {
        self.entries.retain(|_, entry| !entry.volatile);
        self.warm_data_version = None;
        self.overflowed = false;
        self.uncacheable_ids.clear();
    }

    fn intern_account(&mut self, account_id: &str) -> Option<u16> {
        if let Some(pos) = self.accounts.iter().position(|s| s.as_ref() == account_id) {
            return u16::try_from(pos).ok();
        }
        let idx = u16::try_from(self.accounts.len()).ok()?;
        self.accounts.push(account_id.into());
        Some(idx)
    }

    fn find_account(&self, account_id: &str) -> Option<u16> {
        self.accounts
            .iter()
            .position(|s| s.as_ref() == account_id)
            .and_then(|pos| u16::try_from(pos).ok())
    }

    fn intern_folder(&mut self, folder_path: &str) -> Option<u16> {
        if let Some(pos) = self.folders.iter().position(|s| s.as_ref() == folder_path) {
            return u16::try_from(pos).ok();
        }
        let idx = u16::try_from(self.folders.len()).ok()?;
        self.folders.push(folder_path.into());
        Some(idx)
    }

    fn find_folder(&self, folder_path: &str) -> Option<u16> {
        self.folders
            .iter()
            .position(|s| s.as_ref() == folder_path)
            .and_then(|pos| u16::try_from(pos).ok())
    }
}

pub(crate) struct CachedDb {
    pub(crate) conn: Connection,
    fingerprint: FileFingerprint,
    pub(crate) data_version: i64,
    schema_version: i64,
    opened_epoch: u64,
    count_cache: Vec<(ListCountScope, CachedCount)>,
    virtual_folder_totals_cache: Arc<Mutex<VirtualFolderTotalsCache>>,
    attachment_meta_cache: Option<Arc<Mutex<AttachmentMetaCache>>>,
    pub(crate) summary_cols: SummaryColumns,
    mailbox_filter_caps: Option<MailboxFilterCaps>,
    open_schema_caps: Option<MailOpenSchemaCaps>,
    pub(crate) db_identity: Option<DbIdentity>,
    pub(crate) has_fts: bool,
    pub(crate) has_fts_doc: bool,
    pub(crate) has_fts_meta: bool,
    pub(crate) fts_doc_complete: Option<bool>,
    pub(crate) fts_cjk_substrings_ready: Option<bool>,
}

impl CachedDb {
    fn lookup_count(
        &mut self,
        scope: &ListCountScope,
        now_iso: Option<&str>,
        expected_valid_until: Option<&str>,
    ) -> Option<i64> {
        let pos = self.count_cache.iter().position(|(k, _)| k == scope)?;
        let entry = &self.count_cache[pos].1;
        let valid = entry.valid_until_iso.as_deref() == expected_valid_until
            && entry
                .valid_until_iso
                .as_deref()
                .is_none_or(|until| now_iso.is_some_and(|now| until > now));
        if valid {
            Some(entry.total)
        } else {
            self.count_cache.remove(pos);
            None
        }
    }

    fn insert_count(&mut self, scope: ListCountScope, total: i64, valid_until_iso: Option<String>) {
        let entry = CachedCount {
            total,
            valid_until_iso,
        };
        if let Some((_, existing)) = self.count_cache.iter_mut().find(|(k, _)| k == &scope) {
            *existing = entry;
            return;
        }
        if self.count_cache.len() >= LIST_COUNT_CACHE_CAPACITY {
            self.count_cache.remove(0);
        }
        self.count_cache.push((scope, entry));
    }

    fn refresh_data_version(&mut self) -> Result<(), ()> {
        let dv: i64 = self
            .conn
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .map_err(|_| ())?;
        if dv != self.data_version {
            self.count_cache.clear();
            if let Ok(mut guard) = self.virtual_folder_totals_cache.lock() {
                guard.clear();
            }
            if let Some(att_cache) = &self.attachment_meta_cache {
                if let Ok(mut guard) = att_cache.lock() {
                    guard.invalidate_volatile();
                }
            }
            self.fts_doc_complete = None;
            self.fts_cjk_substrings_ready = None;
            self.data_version = dv;
            let sv: i64 = self
                .conn
                .pragma_query_value(None, "schema_version", |row| row.get(0))
                .map_err(|_| ())?;
            if sv != self.schema_version {
                return Err(());
            }
        }
        Ok(())
    }

    pub(crate) fn check_fts_doc_complete(&mut self) -> bool {
        if !self.has_fts_doc {
            return false;
        }
        if let Some(complete) = self.fts_doc_complete {
            return complete;
        }
        let complete = !has_missing_fts_doc(&self.conn);
        self.fts_doc_complete = Some(complete);
        complete
    }

    #[cfg(test)]
    pub(crate) fn attachment_meta_cache_state(&self) -> Option<(Option<i64>, usize)> {
        self.attachment_meta_cache.as_ref().and_then(|arc| {
            arc.lock()
                .ok()
                .map(|guard| (guard.warm_data_version, guard.entries.len()))
        })
    }

    #[cfg(test)]
    pub(crate) fn virtual_folder_totals_cache_len(&self) -> usize {
        self.virtual_folder_totals_cache
            .lock()
            .map(|guard| guard.entries.len())
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn virtual_folder_totals_cache_entry(
        &self,
        account_id: &str,
    ) -> Option<((i64, i64, i64, i64), Option<String>)> {
        self.virtual_folder_totals_cache
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .entries
                    .get(account_id)
                    .map(|e| (e.totals, e.valid_until_iso.clone()))
            })
    }
}

pub struct DbCache {
    mail: Option<CachedDb>,
    templates: Option<CachedDb>,
    sidecar_mode: SidecarMode,
    cache_size_kib: i64,
}

impl Default for DbCache {
    fn default() -> Self {
        Self::with_cache_size_kib(SidecarMode::default(), FAST_READONLY_CACHE_SIZE_KIB)
    }
}

impl DbCache {
    pub(crate) fn with_cache_size_kib(sidecar_mode: SidecarMode, cache_size_kib: i64) -> Self {
        Self {
            mail: None,
            templates: None,
            sidecar_mode,
            cache_size_kib,
        }
    }

    pub fn set_sidecar_mode(&mut self, mode: SidecarMode) {
        self.sidecar_mode = mode;
    }

    pub fn close_all(&mut self) {
        self.mail = None;
        self.templates = None;
    }

    #[cfg(test)]
    pub(crate) fn has_cached_mail(&self) -> bool {
        self.mail.is_some()
    }

    #[cfg(test)]
    pub(crate) fn cached_mail_data_version(&self) -> Option<i64> {
        self.mail.as_ref().map(|cached| cached.data_version)
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_slot_once<'a>(
        slot: &'a mut Option<CachedDb>,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        directory: &Path,
        filename: &str,
        register_functions: bool,
        mode: SidecarMode,
        cache_size_kib: i64,
        current_epoch: u64,
    ) -> Result<&'a mut CachedDb, (Value, bool)> {
        if let Err((err, transient)) =
            check_db_sidecars_with_mode_and_opener(open_file, directory, filename, mode)
        {
            *slot = None;
            return Err((err, transient));
        }
        let Ok(fp) = file_fingerprint(&directory.join(filename)) else {
            *slot = None;
            let db = open_readonly_db_after_sidecar_check_with_opener(
                open_file,
                directory,
                filename,
                mode,
                cache_size_kib,
            )?;
            drop(db);
            return Err((
                error_envelope("mail_db", "Synthetic database is unavailable."),
                false,
            ));
        };
        let hit = match slot.as_mut() {
            Some(cached)
                if cached.opened_epoch == current_epoch
                    && cached.fingerprint.matches_for_mode(&fp, mode) =>
            {
                cached.refresh_data_version().is_ok()
            }
            _ => false,
        };
        if !hit {
            *slot = None;
            let db = open_readonly_db_after_sidecar_check_with_opener(
                open_file,
                directory,
                filename,
                mode,
                cache_size_kib,
            )?;
            let attachment_meta_cache = if register_functions {
                let att_cache = if filename == MAIL_DB {
                    Some(Arc::new(Mutex::new(AttachmentMetaCache::default())))
                } else {
                    None
                };
                register_sqlite_functions_with_cache(&db, att_cache.clone()).map_err(|_| {
                    (
                        error_envelope("mail_db", "Synthetic mailbox functions failed."),
                        false,
                    )
                })?;
                att_cache
            } else {
                None
            };
            let dv = db
                .pragma_query_value(None, "data_version", |row| row.get(0))
                .unwrap_or(0);
            let sv = db
                .pragma_query_value(None, "schema_version", |row| row.get(0))
                .unwrap_or(0);
            let (
                summary_cols,
                mailbox_filter_caps,
                open_schema_caps,
                db_identity,
                has_fts,
                has_fts_doc,
                has_fts_meta,
            ) = if filename == MAIL_DB {
                let open_caps = MailOpenSchemaCaps::detect(&db);
                let cols = if open_caps.has_messages {
                    SummaryColumns::detect(&db)
                } else {
                    SummaryColumns::default()
                };
                let filter_caps = MailboxFilterCaps::detect(&db, cols);
                (
                    cols,
                    Some(filter_caps),
                    Some(open_caps),
                    recipient_index::read_db_identity(&db, &directory.join(filename)),
                    has_table(&db, "message_fts"),
                    has_table(&db, "message_fts_doc"),
                    has_table(&db, "message_fts_meta"),
                )
            } else {
                (
                    SummaryColumns::default(),
                    None,
                    None,
                    None,
                    false,
                    false,
                    false,
                )
            };
            *slot = Some(CachedDb {
                conn: db,
                fingerprint: fp,
                data_version: dv,
                schema_version: sv,
                opened_epoch: current_epoch,
                count_cache: Vec::new(),
                virtual_folder_totals_cache: Arc::new(Mutex::new(
                    VirtualFolderTotalsCache::default(),
                )),
                attachment_meta_cache,
                summary_cols,
                mailbox_filter_caps,
                open_schema_caps,
                db_identity,
                has_fts,
                has_fts_doc,
                has_fts_meta,
                fts_doc_complete: None,
                fts_cjk_substrings_ready: None,
            });
        }
        Ok(slot.as_mut().expect("cached database slot populated"))
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_slot_with_opener<'a>(
        slot: &'a mut Option<CachedDb>,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: Option<&AtomicUsize>,
        directory: &Path,
        filename: &str,
        register_functions: bool,
        mode: SidecarMode,
        cache_size_kib: i64,
        current_epoch: u64,
    ) -> Result<&'a mut CachedDb, Value> {
        let is_active = || active_spokes.is_some_and(|c| c.load(Ordering::SeqCst) > 0);
        let mut saw_active = is_active();
        let start = std::time::Instant::now();
        let mut delay = Duration::from_millis(10);
        loop {
            match Self::ensure_slot_once(
                slot,
                open_file,
                directory,
                filename,
                register_functions,
                mode,
                cache_size_kib,
                current_epoch,
            ) {
                Ok(_) => return Ok(slot.as_mut().expect("cached database slot populated")),
                Err((err, true)) => {
                    let active_now = is_active();
                    let can_retry = active_now || mode == SidecarMode::LiveSqlite;
                    if can_retry && start.elapsed() < TRANSIENT_SIDECAR_MAX_WAIT {
                        if active_now {
                            saw_active = true;
                        }
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_millis(50));
                    } else if saw_active && !active_now {
                        saw_active = false;
                    } else {
                        return Err(err);
                    }
                }
                Err((err, false)) => return Err(err),
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn with_mail_db<T>(
        &mut self,
        effects: &dyn PlatformEffects,
        directory: &Path,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
        let mode = self.sidecar_mode;
        let cache_size_kib = self.cache_size_kib;
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            &open_file,
            None,
            directory,
            MAIL_DB,
            true,
            mode,
            cache_size_kib,
            0,
        )?;
        let _vft_guard = ActiveVirtualTotalsCacheGuard::enter(cached);
        f(cached)
    }

    #[cfg(test)]
    pub(crate) fn with_mail_db_shared<T>(
        &mut self,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: &AtomicUsize,
        directory: &Path,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        self.with_mail_db_shared_at_epoch(open_file, active_spokes, directory, 0, f)
    }

    pub(crate) fn with_mail_db_shared_at_epoch<T>(
        &mut self,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: &AtomicUsize,
        directory: &Path,
        current_epoch: u64,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let mode = self.sidecar_mode;
        let cache_size_kib = self.cache_size_kib;
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            open_file,
            Some(active_spokes),
            directory,
            MAIL_DB,
            true,
            mode,
            cache_size_kib,
            current_epoch,
        )?;
        let _vft_guard = ActiveVirtualTotalsCacheGuard::enter(cached);
        f(cached)
    }

    #[allow(dead_code)]
    pub(crate) fn with_optional_mail_db<T>(
        &mut self,
        effects: &dyn PlatformEffects,
        directory: &Path,
        f: impl FnOnce(Option<&mut CachedDb>) -> T,
    ) -> T {
        let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
        let mode = self.sidecar_mode;
        let cache_size_kib = self.cache_size_kib;
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            &open_file,
            None,
            directory,
            MAIL_DB,
            true,
            mode,
            cache_size_kib,
            0,
        )
        .ok();
        let _vft_guard = cached.as_deref().map(ActiveVirtualTotalsCacheGuard::enter);
        f(cached)
    }

    pub(crate) fn with_optional_mail_db_shared_at_epoch<T>(
        &mut self,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: &AtomicUsize,
        directory: &Path,
        current_epoch: u64,
        f: impl FnOnce(Option<&mut CachedDb>) -> T,
    ) -> T {
        let mode = self.sidecar_mode;
        let cache_size_kib = self.cache_size_kib;
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            open_file,
            Some(active_spokes),
            directory,
            MAIL_DB,
            true,
            mode,
            cache_size_kib,
            current_epoch,
        )
        .ok();
        let _vft_guard = cached.as_deref().map(ActiveVirtualTotalsCacheGuard::enter);
        f(cached)
    }

    #[allow(dead_code)]
    pub(crate) fn with_templates_db<T>(
        &mut self,
        effects: &dyn PlatformEffects,
        directory: &Path,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
        let mode = self.sidecar_mode;
        let cache_size_kib = self.cache_size_kib;
        let cached = Self::ensure_slot_with_opener(
            &mut self.templates,
            &open_file,
            None,
            directory,
            TEMPLATES_DB,
            false,
            mode,
            cache_size_kib,
            0,
        )?;
        f(cached)
    }

    pub(crate) fn with_templates_db_shared_at_epoch<T>(
        &mut self,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: &AtomicUsize,
        directory: &Path,
        current_epoch: u64,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let mode = self.sidecar_mode;
        let cache_size_kib = self.cache_size_kib;
        let cached = Self::ensure_slot_with_opener(
            &mut self.templates,
            open_file,
            Some(active_spokes),
            directory,
            TEMPLATES_DB,
            false,
            mode,
            cache_size_kib,
            current_epoch,
        )?;
        f(cached)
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

fn is_transient_windows_sidecar_open_err(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        // On Windows, unlinking a SQLite rollback journal leaves the path in
        // NTFS DELETE_PENDING briefly, where File::open returns
        // ERROR_ACCESS_DENIED (PermissionDenied) in addition to ERROR_SHARING_VIOLATION.
        is_sharing_violation(err) || err.kind() == io::ErrorKind::PermissionDenied
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

pub(crate) fn is_reparse_or_symlink_meta(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & 0x0400) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

pub(crate) fn is_single_link_regular_meta(meta: &fs::Metadata) -> bool {
    if is_reparse_or_symlink_meta(meta) || !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return false;
        }
    }
    true
}

fn is_single_link_open_handle_meta(meta: &fs::Metadata) -> bool {
    if is_reparse_or_symlink_meta(meta) || !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // nlink == 0 occurs when an active writer unlinks a transient rollback journal while open.
        if meta.nlink() > 1 {
            return false;
        }
    }
    true
}

fn verify_path_regular_single_link(path: &Path) -> Result<(), bool> {
    match fs::symlink_metadata(path) {
        // nlink == 0 occurs when an active writer unlinks a transient sidecar concurrently.
        Ok(meta) if is_single_link_open_handle_meta(&meta) => Ok(()),
        Ok(_) => Err(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        #[cfg(windows)]
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Err(true),
        Err(_) => Err(false),
    }
}

fn check_db_sidecars_with_mode_and_opener(
    open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
    directory: &Path,
    db_name: &str,
    mode: SidecarMode,
) -> Result<(), (Value, bool)> {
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
        match open_file(directory, &sidecar_name) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                let transient = !journal
                    && is_transient_windows_sidecar_open_err(&err)
                    && (suffix == "-journal"
                        || (mode == SidecarMode::LiveSqlite && matches!(suffix, "-wal" | "-shm")));
                return Err((
                    error_envelope(
                        "mail_sidecar",
                        "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                    ),
                    transient,
                ));
            }
            Ok(file) => {
                let path = directory.join(&sidecar_name);
                let handle_ok = file
                    .metadata()
                    .is_ok_and(|meta| is_single_link_open_handle_meta(&meta));
                if !handle_ok {
                    return Err((
                        error_envelope(
                            "mail_sidecar",
                            "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                        ),
                        false,
                    ));
                }
                if let Err(delete_pending) = verify_path_regular_single_link(&path) {
                    let transient = delete_pending
                        && !journal
                        && (suffix == "-journal"
                            || (mode == SidecarMode::LiveSqlite
                                && matches!(suffix, "-wal" | "-shm")));
                    return Err((
                        error_envelope(
                            "mail_sidecar",
                            "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                        ),
                        transient,
                    ));
                }
                if journal {
                    if file.metadata().is_ok_and(|m| m.len() == 0) {
                        continue;
                    }
                    return Err((
                        error_envelope(
                            "mail_journal",
                            "The mail journal needs replay before the mailbox can be read.",
                        ),
                        false,
                    ));
                }
                if matches!(suffix, ".live" | ".tmp") {
                    return Err((
                        error_envelope(
                            "mail_sidecar",
                            "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                        ),
                        false,
                    ));
                }
                if mode == SidecarMode::LiveSqlite {
                    continue;
                }
                let transient = suffix == "-journal";
                return Err((
                    error_envelope(
                        "mail_sidecar",
                        "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                    ),
                    transient,
                ));
            }
        }
    }
    Ok(())
}

pub fn check_db_sidecars_with_mode(
    effects: &dyn PlatformEffects,
    directory: &Path,
    db_name: &str,
    mode: SidecarMode,
) -> Result<(), (Value, bool)> {
    let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
    check_db_sidecars_with_mode_and_opener(&open_file, directory, db_name, mode)
}

pub fn check_db_sidecars(
    effects: &dyn PlatformEffects,
    directory: &Path,
    db_name: &str,
) -> Result<(), Value> {
    check_db_sidecars_with_mode(effects, directory, db_name, SidecarMode::StrictSynthetic)
        .map_err(|(err, _)| err)
}

fn open_readonly_db_after_sidecar_check_with_opener(
    open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
    directory: &Path,
    filename: &str,
    mode: SidecarMode,
    cache_size_kib: i64,
) -> Result<Connection, (Value, bool)> {
    let db_path = directory.join(filename);
    let file = open_file(directory, filename).map_err(|err| {
        let transient = is_sharing_violation(&err);
        let code = if filename == TEMPLATES_DB && err.kind() == io::ErrorKind::NotFound {
            "mail_not_ready"
        } else {
            "mail_db"
        };
        let message = if code == "mail_not_ready" {
            "Local mail is still opening. Try again when the mailbox is ready."
        } else {
            "Synthetic database is unavailable."
        };
        (error_envelope(code, message), transient)
    })?;
    drop(file);
    let _ = &db_path;
    let canon_dir =
        super::updater::strip_windows_verbatim(fs::canonicalize(directory).map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database is unavailable."),
                false,
            )
        })?);
    let canon_db_path = canon_dir.join(filename);
    let db = Connection::open_with_flags(
        &canon_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|err| {
        let transient = mode == SidecarMode::LiveSqlite
            && matches!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::CannotOpen)
            );
        (
            error_envelope("mail_db", "Synthetic database could not be opened."),
            transient,
        )
    })?;
    db.busy_timeout(Duration::from_millis(READONLY_BUSY_TIMEOUT_MS))
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.pragma_update(None, "temp_store", "MEMORY")
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.pragma_update(None, "trusted_schema", false)
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.pragma_update(None, "cache_size", cache_size_kib)
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    Ok(db)
}

fn open_readonly_db_after_sidecar_check(
    effects: &dyn PlatformEffects,
    directory: &Path,
    filename: &str,
) -> Result<Connection, Value> {
    let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
    open_readonly_db_after_sidecar_check_with_opener(
        &open_file,
        directory,
        filename,
        SidecarMode::StrictSynthetic,
        FAST_READONLY_CACHE_SIZE_KIB,
    )
    .map_err(|(err, _)| err)
}

pub(crate) fn ensure_live_mail_indexes(conn: &Connection) -> usize {
    let has_account_id = has_column(conn, "messages", "account_id");
    let has_folder_path = has_column(conn, "messages", "folder_path");
    let has_list_sort_ts = has_column(conn, "messages", "list_sort_ts");
    let has_id = has_column(conn, "messages", "id");
    let has_unread = has_column(conn, "messages", "unread");
    let has_gmail_id = has_column(conn, "messages", "gmail_id");
    let has_uid = has_column(conn, "messages", "uid");
    let has_uid_validity = has_column(conn, "messages", "uid_validity");

    let mut ddl = String::new();
    let mut count = 0usize;
    if has_account_id && has_folder_path && has_list_sort_ts && has_id {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS idx_messages_account_folder_sort \
             ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);\n\
             CREATE INDEX IF NOT EXISTS idx_messages_folder_nocase_sort \
             ON messages(account_id, folder_path COLLATE NOCASE, list_sort_ts DESC, id DESC);\n",
        );
        count += 2;
    }
    if has_list_sort_ts && has_id {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS idx_messages_global_sort \
             ON messages(list_sort_ts DESC, id DESC);\n",
        );
        count += 1;
    }
    if has_account_id && has_unread && has_list_sort_ts && has_id {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS idx_messages_account_unread_sort \
             ON messages(account_id, unread, list_sort_ts DESC, id DESC);\n",
        );
        count += 1;
    }
    if has_account_id && has_gmail_id {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS idx_messages_account_gmail \
             ON messages(account_id, gmail_id);\n",
        );
        count += 1;
    }
    if has_account_id && has_folder_path && has_uid && has_uid_validity {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS idx_messages_account_folder_uid \
             ON messages(account_id, folder_path, uid, uid_validity);\n",
        );
        count += 1;
    }
    if ddl.is_empty() || conn.execute_batch(&ddl).is_err() {
        return 0;
    }
    count
}

fn ensure_message_fts_covering_index(conn: &Connection) -> Result<usize, String> {
    if !has_table(conn, "message_fts")
        || !has_column(conn, "message_fts", "message_id")
        || !has_column(conn, "message_fts", "term")
        || !has_column(conn, "message_fts", "field")
    {
        return Ok(0);
    }
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM main.sqlite_master
                 WHERE type = 'index' AND name = 'message_fts_message'
             )",
            [],
            |row| row.get(0),
        )
        .map_err(|err| format!("Failed to inspect message_fts_message index: {err}"))?;
    if exists {
        let mut stmt = conn
            .prepare("PRAGMA main.index_info('message_fts_message')")
            .map_err(|err| format!("Failed to inspect message_fts_message columns: {err}"))?;
        let mut cols: Vec<(i64, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(2)?.to_ascii_lowercase(),
                ))
            })
            .map_err(|err| format!("Failed to read message_fts_message columns: {err}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| format!("Failed to collect message_fts_message columns: {err}"))?;
        cols.sort_by_key(|(seq, _)| *seq);
        let col_names: Vec<&str> = cols.iter().map(|(_, name)| name.as_str()).collect();
        if col_names == ["message_id", "term", "field"] {
            return Ok(1);
        }
        conn.execute_batch("DROP INDEX IF EXISTS main.message_fts_message;")
            .map_err(|err| format!("Failed to drop legacy message_fts_message index: {err}"))?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS main.message_fts_message \
         ON message_fts(message_id, term, field);",
    )
    .map_err(|err| format!("Failed to create covering message_fts_message index: {err}"))?;
    Ok(1)
}

pub(crate) fn ensure_deferred_mail_indexes(conn: &Connection) -> Result<usize, String> {
    let has_account_id = has_column(conn, "messages", "account_id");
    let has_folder_path = has_column(conn, "messages", "folder_path");
    let has_id = has_column(conn, "messages", "id");
    let has_list_sort_ts = has_column(conn, "messages", "list_sort_ts");
    let has_unread = has_column(conn, "messages", "unread");
    let has_starred = has_column(conn, "messages", "starred");
    let has_is_draft = has_column(conn, "messages", "is_draft");
    let has_gmail_id = has_column(conn, "messages", "gmail_id");
    let has_thread_id = has_column(conn, "messages", "thread_id");
    let has_has_body = has_column(conn, "messages", "has_body");

    let mut ddl = String::new();
    let mut count = 0usize;
    if has_account_id
        && has_folder_path
        && has_is_draft
        && has_gmail_id
        && has_thread_id
        && has_id
        && has_unread
    {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS messages_unread_counts \
             ON messages(account_id, folder_path, is_draft, gmail_id, thread_id, id) \
             WHERE unread = 1;\n",
        );
        count += 1;
    }
    if has_account_id && has_starred {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS messages_starred_counts \
             ON messages(account_id) WHERE starred = 1;\n",
        );
        count += 1;
    }
    if has_id && has_has_body {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS messages_body_metadata_pending \
             ON messages(id) WHERE has_body IS NULL;\n",
        );
        count += 1;
    }
    if has_account_id && has_thread_id && has_list_sort_ts && has_id {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS messages_account_thread \
             ON messages(account_id, thread_id, list_sort_ts ASC, id ASC);\n",
        );
        count += 1;
    }
    if has_is_draft && has_list_sort_ts && has_id {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS messages_drafts_sort \
             ON messages(is_draft, list_sort_ts DESC, id DESC) WHERE is_draft = 1;\n",
        );
        count += 1;
    }
    if has_table(conn, "mail_actions")
        && has_column(conn, "mail_actions", "message_id")
        && has_column(conn, "mail_actions", "generation")
        && has_column(conn, "mail_actions", "phase")
    {
        ddl.push_str(
            "CREATE INDEX IF NOT EXISTS idx_mail_actions_message_generation \
             ON mail_actions(message_id, generation DESC);\n\
             CREATE INDEX IF NOT EXISTS idx_mail_actions_message_open_phase \
             ON mail_actions(message_id, phase) WHERE phase <> 'closed';\n",
        );
        count += 2;
        if has_column(conn, "mail_actions", "account_id")
            && has_column(conn, "mail_actions", "created_at")
        {
            ddl.push_str(
                "CREATE INDEX IF NOT EXISTS idx_mail_actions_open_phase_account \
                 ON mail_actions(phase, account_id, created_at ASC, generation ASC) \
                 WHERE phase <> 'closed';\n",
            );
            count += 1;
        }
    }
    if !ddl.is_empty() {
        conn.execute_batch(&ddl)
            .map_err(|err| format!("Failed to ensure deferred mail indexes: {err}"))?;
    }
    count += ensure_message_fts_covering_index(conn)?;
    Ok(count)
}

pub(crate) fn ensure_mail_actions_maintenance(conn: &Connection) -> Result<usize, String> {
    if !has_table(conn, "mail_actions") {
        return Ok(0);
    }
    let mut work = 0usize;
    if has_column(conn, "mail_actions", "phase")
        && has_column(conn, "mail_actions", "account_id")
        && has_column(conn, "mail_actions", "created_at")
        && has_column(conn, "mail_actions", "generation")
    {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_mail_actions_open_phase_account \
             ON mail_actions(phase, account_id, created_at ASC, generation ASC) \
             WHERE phase <> 'closed';",
        )
        .map_err(|err| format!("Failed to ensure mail_actions open-phase account index: {err}"))?;
        work += 1;
    }
    if has_column(conn, "mail_actions", "phase")
        && has_column(conn, "mail_actions", "prior_row_json")
    {
        let cleared = conn
            .execute(
                "UPDATE mail_actions SET prior_row_json = NULL \
                 WHERE phase = 'closed' AND prior_row_json IS NOT NULL",
                [],
            )
            .map_err(|err| format!("Failed to prune closed mail_actions prior_row_json: {err}"))?;
        work += cleared;
    }
    Ok(work)
}

pub(crate) fn ensure_body_fill_mail_index(conn: &Connection) -> Result<usize, String> {
    if !has_column(conn, "messages", "account_id")
        || !has_column(conn, "messages", "list_sort_ts")
        || !has_column(conn, "messages", "id")
        || !has_column(conn, "messages", "body_complete")
        || !has_column(conn, "messages", "is_draft")
        || !has_column(conn, "messages", "draft_pending")
        || !has_column(conn, "messages", "body_retry_blocked")
    {
        return Ok(0);
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS messages_incomplete_body_sort \
         ON messages(account_id, list_sort_ts DESC, id DESC) \
         WHERE body_complete = 0 AND is_draft = 0 AND draft_pending = 0 AND body_retry_blocked = 0;",
    )
    .map_err(|err| format!("Failed to ensure body-fill mail index: {err}"))?;
    Ok(1)
}

pub(crate) fn ensure_attachments_meta_mail_index(conn: &Connection) -> Result<usize, String> {
    if !has_column(conn, "messages", "account_id")
        || !has_column(conn, "messages", "folder_path")
        || !has_column(conn, "messages", "list_sort_ts")
        || !has_column(conn, "messages", "id")
        || !has_column(conn, "messages", "date_source")
        || !has_column(conn, "messages", "is_draft")
        || !has_column(conn, "messages", "has_attachments")
    {
        return Ok(0);
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS messages_attachments_meta \
         ON messages(account_id, folder_path, list_sort_ts DESC, id, date_source, is_draft) \
         WHERE has_attachments = 1;",
    )
    .map_err(|err| format!("Failed to ensure attachments-meta mail index: {err}"))?;
    Ok(1)
}

pub(crate) fn ensure_delete_journal_mode(
    conn: &Connection,
    directory: &Path,
    db_name: &str,
) -> rusqlite::Result<bool> {
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    let has_wal = directory.join(format!("{db_name}-wal")).exists();
    if mode.eq_ignore_ascii_case("delete") && !has_wal {
        return Ok(false);
    }
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    conn.pragma_update(None, "journal_mode", "DELETE")?;
    Ok(true)
}

pub fn normalize_live_sqlite_dbs(effects: &dyn PlatformEffects, directory: &Path) -> Vec<String> {
    normalize_live_sqlite_dbs_with_options(effects, directory, false)
}

pub(crate) fn normalize_live_sqlite_dbs_with_options(
    effects: &dyn PlatformEffects,
    directory: &Path,
    force_heal: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    match super::mail_schema::ensure_live_mail_db_with_options(effects, directory, force_heal) {
        Ok(mail_notes) => notes.extend(mail_notes),
        Err(err) => notes.push(err),
    }
    let Ok(canon_dir) = fs::canonicalize(directory) else {
        return notes;
    };
    let canon_dir = super::updater::strip_windows_verbatim(canon_dir);
    for db_name in [TEMPLATES_DB, LOCAL_FOLDERS_DB] {
        let db_path = directory.join(db_name);
        match fs::symlink_metadata(&db_path) {
            Ok(meta) if is_single_link_regular_meta(&meta) => {}
            Ok(_) | Err(_) => continue,
        }
        let Ok(file) = effects.open_regular_profile_file(directory, db_name) else {
            continue;
        };
        drop(file);
        if check_db_sidecars_with_mode(effects, directory, db_name, SidecarMode::LiveSqlite)
            .is_err()
        {
            continue;
        }
        let opts = morrow_fs_guard::sqlite::SqliteOpenOptions {
            mode: morrow_fs_guard::sqlite::SqliteSidecarMode::LiveSqlite,
            flags: OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            busy_timeout_ms: READONLY_BUSY_TIMEOUT_MS,
            cache_size_kib: None,
            delete_pending_retry_budget: TRANSIENT_SIDECAR_MAX_WAIT,
        };
        let Ok(conn) = morrow_fs_guard::sqlite::open_sqlite_guarded(&canon_dir, db_name, &opts)
        else {
            continue;
        };
        if matches!(
            ensure_delete_journal_mode(&conn, directory, db_name),
            Ok(true)
        ) {
            notes.push(format!("normalized {db_name} to DELETE"));
        }
    }
    notes
}

pub fn open_readonly_db(
    effects: &dyn PlatformEffects,
    directory: &Path,
    filename: &str,
) -> Result<Connection, Value> {
    check_db_sidecars(effects, directory, filename)?;
    open_readonly_db_after_sidecar_check(effects, directory, filename)
}

pub fn open_mail_db(effects: &dyn PlatformEffects, directory: &Path) -> Result<Connection, Value> {
    open_mail_db_with_mode(effects, directory, SidecarMode::StrictSynthetic)
}

pub(crate) fn open_mail_db_with_mode(
    effects: &dyn PlatformEffects,
    directory: &Path,
    mode: SidecarMode,
) -> Result<Connection, Value> {
    check_db_sidecars_with_mode(effects, directory, MAIL_DB, mode).map_err(|(err, _)| err)?;
    let db = open_readonly_db_after_sidecar_check(effects, directory, MAIL_DB)?;
    register_sqlite_functions(&db)
        .map_err(|_| error_envelope("mail_db", "Synthetic mailbox functions failed."))?;
    Ok(db)
}

pub(crate) fn has_table(db: &Connection, name: &str) -> bool {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list(?1) WHERE schema = 'main' AND type = 'table')",
        [name],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

pub(crate) fn open_mail_db_rw_with_mode(
    effects: &dyn PlatformEffects,
    directory: &Path,
    mode: SidecarMode,
    active_writer: bool,
    synchronous_full: bool,
) -> Result<Option<Connection>, Value> {
    let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
    open_mail_db_rw_with_mode_and_opener(
        &open_file,
        directory,
        mode,
        active_writer,
        synchronous_full,
    )
}

pub(crate) fn open_mail_db_rw_with_mode_and_opener(
    open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
    directory: &Path,
    mode: SidecarMode,
    active_writer: bool,
    synchronous_full: bool,
) -> Result<Option<Connection>, Value> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(10);
    loop {
        match check_db_sidecars_with_mode_and_opener(open_file, directory, MAIL_DB, mode) {
            Ok(()) => break,
            Err((_, true))
                if (active_writer || mode == SidecarMode::LiveSqlite)
                    && start.elapsed() < Duration::from_millis(READONLY_BUSY_TIMEOUT_MS) =>
            {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            Err(_) => return Ok(None),
        }
    }
    let db_path = directory.join(MAIL_DB);
    let meta = match fs::symlink_metadata(&db_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(error_envelope("mail_db", "Mailbox database unavailable.")),
    };
    if !is_single_link_regular_meta(&meta) {
        return Err(error_envelope(
            "mail_db",
            "Database path must be a regular single-link file without symlinks.",
        ));
    }
    let Ok(file) = open_file(directory, MAIL_DB) else {
        return Ok(None);
    };
    drop(file);
    let canon_dir = super::updater::strip_windows_verbatim(
        fs::canonicalize(directory)
            .map_err(|_| error_envelope("mail_db", "Mailbox directory unavailable."))?,
    );
    let canon_db = canon_dir.join(MAIL_DB);
    let conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| error_envelope("mail_db", "Mailbox database could not be opened."))?;
    conn.busy_timeout(Duration::from_millis(READONLY_BUSY_TIMEOUT_MS))
        .map_err(|_| error_envelope("mail_db", "Mailbox busy policy failed."))?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|_| error_envelope("mail_db", "Mailbox security policy failed."))?;
    ensure_delete_journal_mode(&conn, directory, MAIL_DB)
        .map_err(|_| error_envelope("mail_db", "Mailbox journal policy failed."))?;
    if synchronous_full {
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|_| error_envelope("mail_db", "Mailbox sync policy failed."))?;
    }
    Ok(Some(conn))
}

pub(crate) fn has_column(db: &Connection, table: &str, column: &str) -> bool {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1, 'main') WHERE name = ?2 COLLATE NOCASE)",
        params![table, column],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

thread_local! {
    static FOLD_NFC_SCRATCH: RefCell<String> = const { RefCell::new(String::new()) };
    static FOLD_LOWER_SCRATCH: RefCell<String> = const { RefCell::new(String::new()) };
}

#[inline]
fn trim_fold_scratch(buf: &mut String) {
    if buf.capacity() > FOLD_SCRATCH_MAX_CAP {
        buf.clear();
        buf.shrink_to(FOLD_SCRATCH_SHRINK_CAP);
    }
}

fn contains_folded_nfc(nfc_ref: &str, folded_needle: &str) -> bool {
    let mut has_ascii_upper = false;
    let mut has_non_ascii_case_change = false;
    for ch in nfc_ref.chars() {
        if ch.is_ascii() {
            if ch.is_ascii_uppercase() {
                has_ascii_upper = true;
            }
        } else {
            let mut lower = ch.to_lowercase();
            if lower.next() != Some(ch) || lower.next().is_some() {
                has_non_ascii_case_change = true;
                break;
            }
        }
    }
    if has_non_ascii_case_change {
        return nfc_ref.to_lowercase().contains(folded_needle);
    }
    if !has_ascii_upper {
        return nfc_ref.contains(folded_needle);
    }
    FOLD_LOWER_SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        buf.push_str(nfc_ref);
        buf.make_ascii_lowercase();
        let hit = buf.contains(folded_needle);
        trim_fold_scratch(&mut buf);
        hit
    })
}

pub(crate) fn literal_contains_folded(haystack: &str, folded_needle: &str) -> bool {
    if folded_needle.is_empty() {
        return true;
    }
    if haystack.is_empty() {
        return false;
    }
    if haystack.is_ascii() && folded_needle.is_ascii() {
        let needle_bytes = folded_needle.as_bytes();
        return haystack
            .as_bytes()
            .windows(needle_bytes.len())
            .any(|w| w.eq_ignore_ascii_case(needle_bytes));
    }
    if is_nfc_quick(haystack.chars()) == IsNormalized::Yes {
        return contains_folded_nfc(haystack, folded_needle);
    }
    FOLD_NFC_SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        buf.extend(haystack.nfc());
        let hit = contains_folded_nfc(&buf, folded_needle);
        trim_fold_scratch(&mut buf);
        hit
    })
}

pub fn register_sqlite_functions(db: &Connection) -> rusqlite::Result<()> {
    register_sqlite_functions_with_cache(db, None)
}

fn register_sqlite_functions_with_cache(
    db: &Connection,
    att_cache: Option<Arc<Mutex<AttachmentMetaCache>>>,
) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "morrow_to_me",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let to_json: Option<String> = ctx.get(0)?;
            let account_email: Option<String> = ctx.get(1)?;
            let owner = account_email
                .as_deref()
                .map(bare_address)
                .filter(|s| !s.is_empty());
            let Some(owner) = owner else {
                return Ok(0_i64);
            };
            let Some(to_json) = to_json.as_deref() else {
                return Ok(0_i64);
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(to_json) else {
                return Ok(0_i64);
            };
            let matched = items.iter().any(|item| {
                let raw = match item {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => obj
                        .get("address")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("email").and_then(Value::as_str)),
                    _ => None,
                };
                raw.is_some_and(|r| bare_address(r) == owner)
            });
            Ok(i64::from(matched))
        },
    )?;
    db.create_scalar_function(
        "morrow_first_draft_to",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let to_json: Option<String> = ctx.get(0)?;
            let Some(to_json) = to_json.as_deref() else {
                return Ok(String::new());
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(to_json) else {
                return Ok(String::new());
            };
            let first = items
                .into_iter()
                .find_map(|item| match item {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                    Value::Object(obj) => {
                        let addr = obj
                            .get("address")
                            .or_else(|| obj.get("email"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let name = obj
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default();
                        if name.is_empty() {
                            Some(addr.to_owned())
                        } else {
                            Some(format!("{name} <{addr}>"))
                        }
                    }
                    _ => None,
                })
                .unwrap_or_default();
            Ok(first)
        },
    )?;
    db.create_scalar_function(
        "morrow_has_recipient",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(list_json) = ctx.get_raw(0).as_str_or_null()? else {
                return Ok(0_i64);
            };
            let Some(target) = ctx.get_raw(1).as_str_or_null()?.filter(|s| !s.is_empty()) else {
                return Ok(0_i64);
            };
            if !literal_contains_folded(list_json, target) {
                return Ok(0_i64);
            }
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(list_json) else {
                return Ok(0_i64);
            };
            let matched = items.iter().any(|item| {
                let raw = match item {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => obj
                        .get("address")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("email").and_then(Value::as_str)),
                    _ => None,
                };
                raw.is_some_and(|r| bare_address(r) == target)
            });
            Ok(i64::from(matched))
        },
    )?;
    db.create_scalar_function(
        "morrow_has_sender",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(target) = ctx.get_raw(2).as_str_or_null()?.filter(|s| !s.is_empty()) else {
                return Ok(0_i64);
            };
            let from_addr = ctx.get_raw(0).as_str_or_null()?;
            let from_address = ctx.get_raw(1).as_str_or_null()?;
            let matches = |raw: Option<&str>| -> bool {
                raw.is_some_and(|s| literal_contains_folded(s, target) && bare_address(s) == target)
            };
            Ok(i64::from(matches(from_address) || matches(from_addr)))
        },
    )?;
    db.create_scalar_function(
        "morrow_list_contains",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(needle) = ctx.get_raw(1).as_str_or_null()?.filter(|s| !s.is_empty()) else {
                return Ok(1_i64);
            };
            let Some(haystack) = ctx.get_raw(0).as_str_or_null()? else {
                return Ok(0_i64);
            };
            Ok(i64::from(literal_contains_folded(haystack, needle)))
        },
    )?;
    db.create_scalar_function(
        "morrow_list_matches",
        4,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(needle) = ctx.get_raw(3).as_str_or_null()?.filter(|s| !s.is_empty()) else {
                return Ok(1_i64);
            };
            for idx in 0..3 {
                if let Some(haystack) = ctx.get_raw(idx).as_str_or_null()? {
                    if literal_contains_folded(haystack, needle) {
                        return Ok(1_i64);
                    }
                }
            }
            Ok(0_i64)
        },
    )?;
    db.create_scalar_function(
        "morrow_list_recipient_contains",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(needle) = ctx.get_raw(1).as_str_or_null()?.filter(|s| !s.is_empty()) else {
                return Ok(1_i64);
            };
            let Some(list_json) = ctx.get_raw(0).as_str_or_null()? else {
                return Ok(0_i64);
            };
            if !literal_contains_folded(list_json, needle) {
                return Ok(0_i64);
            }
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(list_json) else {
                return Ok(0_i64);
            };
            let matched = items.iter().any(|item| match item {
                Value::String(s) => literal_contains_folded(s, needle),
                Value::Object(obj) => {
                    obj.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|s| literal_contains_folded(s, needle))
                        || obj
                            .get("address")
                            .or_else(|| obj.get("email"))
                            .and_then(Value::as_str)
                            .is_some_and(|s| literal_contains_folded(s, needle))
                }
                _ => false,
            });
            Ok(i64::from(matched))
        },
    )?;
    db.create_scalar_function(
        "morrow_not_only_inline_attachments",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(raw) = ctx.get_raw(0).as_str_or_null()? else {
                return Ok(1_i64);
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed == "[]" {
                return Ok(1_i64);
            }
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) else {
                return Ok(1_i64);
            };
            Ok(i64::from(!attachments_slice_is_only_inline(&items)))
        },
    )?;
    db.create_scalar_function(
        "morrow_has_attachment_kind",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(raw) = ctx.get_raw(0).as_str_or_null()? else {
                return Ok(0_i64);
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed == "[]" {
                return Ok(0_i64);
            }
            let Some(kind_str) = ctx.get_raw(1).as_str_or_null()? else {
                return Ok(0_i64);
            };
            let Ok(Some(kind)) = parse_attachment_kind(Some(kind_str)) else {
                return Ok(0_i64);
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) else {
                return Ok(0_i64);
            };
            Ok(i64::from(attachments_slice_matches_kind(&items, kind)))
        },
    )?;
    db.create_scalar_function(
        "morrow_attachment_name_matches",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(needle) = ctx.get_raw(1).as_str_or_null()?.filter(|s| !s.is_empty()) else {
                return Ok(0_i64);
            };
            let Some(raw) = ctx.get_raw(0).as_str_or_null()? else {
                return Ok(0_i64);
            };
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed == "[]"
                || !raw_json_filename_value_may_match(trimmed, needle)
            {
                return Ok(0_i64);
            }
            let Ok(items) = serde_json::from_str::<Vec<BorrowedAttachmentEntry<'_>>>(trimmed)
            else {
                return Ok(0_i64);
            };
            let matched = borrowed_attachments_match_single(&items, needle);
            Ok(i64::from(matched))
        },
    )?;
    db.create_scalar_function(
        "morrow_attachment_name_matches_terms",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let Some(raw) = ctx.get_raw(0).as_str_or_null()? else {
                return Ok(0_i64);
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed == "[]" {
                return Ok(0_i64);
            }
            let Some(terms_json) = ctx.get_raw(1).as_str_or_null()? else {
                return Ok(0_i64);
            };
            let full_query = ctx.get_raw(2).as_str_or_null()?.unwrap_or_default();
            let Ok(terms) = serde_json::from_str::<Vec<String>>(terms_json) else {
                return Ok(0_i64);
            };
            if terms.is_empty() && full_query.is_empty() {
                return Ok(0_i64);
            }
            if !raw_json_filename_value_may_match_terms(trimmed, &terms, full_query) {
                return Ok(0_i64);
            }
            let Ok(items) = serde_json::from_str::<Vec<BorrowedAttachmentEntry<'_>>>(trimmed)
            else {
                return Ok(0_i64);
            };
            let matched = borrowed_attachments_match_terms(&items, &terms, full_query);
            Ok(i64::from(matched))
        },
    )?;
    {
        let cache_match = AssertUnwindSafe(att_cache.clone());
        db.create_scalar_function(
            "morrow_att_cache_match",
            2,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let Some(needle) = ctx.get_raw(1).as_str_or_null()?.filter(|s| !s.is_empty())
                else {
                    return Ok(0_i64);
                };
                let Some(id) = ctx.get_raw(0).as_str_or_null()? else {
                    return Ok(-1_i64);
                };
                let Some(cache) = cache_match.0.as_ref() else {
                    return Ok(-1_i64);
                };
                let Ok(guard) = cache.lock() else {
                    return Ok(-1_i64);
                };
                match guard.get(id) {
                    Some(entry) => Ok(i64::from(
                        entry.folded_names.iter().any(|n| n.contains(needle)),
                    )),
                    None => Ok(-1_i64),
                }
            },
        )?;
    }
    {
        let cache_pop = AssertUnwindSafe(att_cache.clone());
        db.create_scalar_function(
            "morrow_att_populate_and_match",
            4,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let Some(needle) = ctx.get_raw(3).as_str_or_null()?.filter(|s| !s.is_empty())
                else {
                    return Ok(0_i64);
                };
                let id = ctx.get_raw(0).as_str_or_null()?;
                let is_draft = ctx.get_raw(1).as_i64().unwrap_or(0) != 0;
                let raw = ctx.get_raw(2).as_str_or_null()?;
                if let (Some(id), Some(cache)) = (id, cache_pop.0.as_ref()) {
                    let (entry, cacheable) = parse_attachment_meta(raw, is_draft);
                    let matched = entry.folded_names.iter().any(|n| n.contains(needle));
                    if cacheable {
                        if let Ok(mut guard) = cache.lock() {
                            guard.insert(id, entry);
                        }
                    }
                    return Ok(i64::from(matched));
                }
                let Some(raw) = raw else {
                    return Ok(0_i64);
                };
                let trimmed = raw.trim();
                if trimmed.is_empty()
                    || trimmed == "[]"
                    || !raw_json_filename_value_may_match(trimmed, needle)
                {
                    return Ok(0_i64);
                }
                let Ok(items) = serde_json::from_str::<Vec<BorrowedAttachmentEntry<'_>>>(trimmed)
                else {
                    return Ok(0_i64);
                };
                Ok(i64::from(borrowed_attachments_match_single(&items, needle)))
            },
        )?;
    }
    {
        let cache_inline = AssertUnwindSafe(att_cache.clone());
        db.create_scalar_function(
            "morrow_att_cache_not_only_inline",
            1,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let Some(id) = ctx.get_raw(0).as_str_or_null()? else {
                    return Ok(-1_i64);
                };
                let Some(cache) = cache_inline.0.as_ref() else {
                    return Ok(-1_i64);
                };
                let Ok(guard) = cache.lock() else {
                    return Ok(-1_i64);
                };
                match guard.get(id) {
                    Some(entry) => Ok(i64::from(entry.not_only_inline)),
                    None => Ok(-1_i64),
                }
            },
        )?;
    }
    {
        let cache_pop_inline = AssertUnwindSafe(att_cache.clone());
        db.create_scalar_function(
            "morrow_att_populate_not_only_inline",
            3,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let id = ctx.get_raw(0).as_str_or_null()?;
                let is_draft = ctx.get_raw(1).as_i64().unwrap_or(0) != 0;
                let raw = ctx.get_raw(2).as_str_or_null()?;
                let (entry, cacheable) = parse_attachment_meta(raw, is_draft);
                let result = entry.not_only_inline;
                if cacheable {
                    if let (Some(id), Some(cache)) = (id, cache_pop_inline.0.as_ref()) {
                        if let Ok(mut guard) = cache.lock() {
                            guard.insert(id, entry);
                        }
                    }
                }
                Ok(i64::from(result))
            },
        )?;
    }
    {
        let cache_kind = AssertUnwindSafe(att_cache.clone());
        db.create_scalar_function(
            "morrow_att_cache_has_kind",
            2,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let Some(kind_str) = ctx.get_raw(1).as_str_or_null()? else {
                    return Ok(0_i64);
                };
                let Ok(Some(kind)) = parse_attachment_kind(Some(kind_str)) else {
                    return Ok(0_i64);
                };
                let Some(id) = ctx.get_raw(0).as_str_or_null()? else {
                    return Ok(-1_i64);
                };
                let Some(cache) = cache_kind.0.as_ref() else {
                    return Ok(-1_i64);
                };
                let Ok(guard) = cache.lock() else {
                    return Ok(-1_i64);
                };
                match guard.get(id) {
                    Some(entry) => Ok(i64::from((entry.kind_mask & kind.bit()) != 0)),
                    None => Ok(-1_i64),
                }
            },
        )?;
    }
    {
        let cache_pop_kind = AssertUnwindSafe(att_cache.clone());
        db.create_scalar_function(
            "morrow_att_populate_has_kind",
            4,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let Some(kind_str) = ctx.get_raw(3).as_str_or_null()? else {
                    return Ok(0_i64);
                };
                let Ok(Some(kind)) = parse_attachment_kind(Some(kind_str)) else {
                    return Ok(0_i64);
                };
                let id = ctx.get_raw(0).as_str_or_null()?;
                let is_draft = ctx.get_raw(1).as_i64().unwrap_or(0) != 0;
                let raw = ctx.get_raw(2).as_str_or_null()?;
                let (entry, cacheable) = parse_attachment_meta(raw, is_draft);
                let result = (entry.kind_mask & kind.bit()) != 0;
                if cacheable {
                    if let (Some(id), Some(cache)) = (id, cache_pop_kind.0.as_ref()) {
                        if let Ok(mut guard) = cache.lock() {
                            guard.insert(id, entry);
                        }
                    }
                }
                Ok(i64::from(result))
            },
        )?;
    }
    {
        let cache_terms = AssertUnwindSafe(att_cache.clone());
        db.create_scalar_function(
            "morrow_att_cache_match_terms",
            3,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let Some(terms_json) = ctx.get_raw(1).as_str_or_null()? else {
                    return Ok(0_i64);
                };
                let full_query = ctx.get_raw(2).as_str_or_null()?.unwrap_or_default();
                let Ok(terms) = serde_json::from_str::<Vec<String>>(terms_json) else {
                    return Ok(0_i64);
                };
                if terms.is_empty() && full_query.is_empty() {
                    return Ok(0_i64);
                }
                let Some(id) = ctx.get_raw(0).as_str_or_null()? else {
                    return Ok(-1_i64);
                };
                let Some(cache) = cache_terms.0.as_ref() else {
                    return Ok(-1_i64);
                };
                let Ok(guard) = cache.lock() else {
                    return Ok(-1_i64);
                };
                match guard.get(id) {
                    Some(entry) => Ok(i64::from(entry.matches_terms(&terms, full_query))),
                    None => Ok(-1_i64),
                }
            },
        )?;
    }
    {
        let cache_pop_terms = AssertUnwindSafe(att_cache);
        db.create_scalar_function(
            "morrow_att_populate_and_match_terms",
            5,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let Some(terms_json) = ctx.get_raw(3).as_str_or_null()? else {
                    return Ok(0_i64);
                };
                let full_query = ctx.get_raw(4).as_str_or_null()?.unwrap_or_default();
                let Ok(terms) = serde_json::from_str::<Vec<String>>(terms_json) else {
                    return Ok(0_i64);
                };
                if terms.is_empty() && full_query.is_empty() {
                    return Ok(0_i64);
                }
                let id = ctx.get_raw(0).as_str_or_null()?;
                let is_draft = ctx.get_raw(1).as_i64().unwrap_or(0) != 0;
                let raw = ctx.get_raw(2).as_str_or_null()?;
                if let (Some(id), Some(cache)) = (id, cache_pop_terms.0.as_ref()) {
                    let (entry, cacheable) = parse_attachment_meta(raw, is_draft);
                    let matched = entry.matches_terms(&terms, full_query);
                    if cacheable {
                        if let Ok(mut guard) = cache.lock() {
                            guard.insert(id, entry);
                        }
                    }
                    return Ok(i64::from(matched));
                }
                let Some(raw) = raw else {
                    return Ok(0_i64);
                };
                let trimmed = raw.trim();
                if trimmed.is_empty()
                    || trimmed == "[]"
                    || !raw_json_filename_value_may_match_terms(trimmed, &terms, full_query)
                {
                    return Ok(0_i64);
                }
                let Ok(items) = serde_json::from_str::<Vec<BorrowedAttachmentEntry<'_>>>(trimmed)
                else {
                    return Ok(0_i64);
                };
                Ok(i64::from(borrowed_attachments_match_terms(
                    &items, &terms, full_query,
                )))
            },
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttachmentKindFilter {
    All,
    Pdf,
    Spreadsheets,
    Images,
    Zip,
    Documents,
}

impl AttachmentKindFilter {
    pub(crate) fn as_key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Pdf => "pdf",
            Self::Spreadsheets => "spreadsheets",
            Self::Images => "images",
            Self::Zip => "zip",
            Self::Documents => "documents",
        }
    }

    fn bit(self) -> u8 {
        match self {
            Self::All => ATT_KIND_ALL,
            Self::Pdf => ATT_KIND_PDF,
            Self::Spreadsheets => ATT_KIND_SPREADSHEETS,
            Self::Images => ATT_KIND_IMAGES,
            Self::Zip => ATT_KIND_ZIP,
            Self::Documents => ATT_KIND_DOCUMENTS,
        }
    }
}

fn scan_json_string_end(bytes: &[u8], quote_pos: usize) -> Option<(usize, bool)> {
    let mut i = quote_pos + 1;
    let mut has_escape = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                has_escape = true;
                i += 2;
            }
            b'"' => return Some((i, has_escape)),
            _ => i += 1,
        }
    }
    None
}

fn for_each_raw_json_filename_value(raw: &str, mut pred: impl FnMut(&str) -> bool) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let Some((key_end, key_escaped)) = scan_json_string_end(bytes, i) else {
            break;
        };
        let is_name_key = if !key_escaped {
            let key_slice = &bytes[i + 1..key_end];
            key_slice == b"filename" || key_slice == b"name"
        } else if key_end - i <= 64 {
            serde_json::from_str::<String>(&raw[i..=key_end])
                .is_ok_and(|k| k == "filename" || k == "name")
        } else {
            false
        };
        i = key_end + 1;
        if !is_name_key {
            continue;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            continue;
        }
        let Some((val_end, val_escaped)) = scan_json_string_end(bytes, i) else {
            break;
        };
        let matched = if !val_escaped {
            pred(&raw[i + 1..val_end])
        } else if let Ok(decoded) = serde_json::from_str::<String>(&raw[i..=val_end]) {
            pred(&decoded)
        } else {
            false
        };
        if matched {
            return true;
        }
        i = val_end + 1;
    }
    false
}

fn raw_json_filename_value_may_match(raw: &str, folded_needle: &str) -> bool {
    for_each_raw_json_filename_value(raw, |val| literal_contains_folded(val, folded_needle))
}

fn raw_json_filename_value_may_match_terms(raw: &str, terms: &[String], full_query: &str) -> bool {
    for_each_raw_json_filename_value(raw, |val| {
        (!full_query.is_empty() && literal_contains_folded(val, full_query))
            || (!terms.is_empty()
                && terms
                    .iter()
                    .all(|t| !t.is_empty() && literal_contains_folded(val, t)))
    })
}

fn de_opt_cow_str<'de, D>(deserializer: D) -> Result<Option<Cow<'de, str>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptCowStrVisitor;
    impl<'de> Visitor<'de> for OptCowStrVisitor {
        type Value = Option<Cow<'de, str>>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }
        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v)))
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(OptCowStrVisitor)
}

fn de_opt_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptBoolVisitor;
    impl<'de> Visitor<'de> for OptBoolVisitor {
        type Value = Option<bool>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(OptBoolVisitor)
}

#[derive(Deserialize)]
struct BorrowedAttachment<'a> {
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    filename: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    name: Option<Cow<'a, str>>,
    #[serde(
        default,
        borrow,
        rename = "mimeType",
        deserialize_with = "de_opt_cow_str"
    )]
    mime_type_camel: Option<Cow<'a, str>>,
    #[serde(
        default,
        borrow,
        rename = "contentType",
        deserialize_with = "de_opt_cow_str"
    )]
    content_type_camel: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    mime_type: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    content_type: Option<Cow<'a, str>>,
    #[serde(
        default,
        borrow,
        rename = "contentId",
        deserialize_with = "de_opt_cow_str"
    )]
    content_id_camel: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    content_id: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    cid: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    disposition: Option<Cow<'a, str>>,
    #[serde(
        default,
        borrow,
        rename = "contentDisposition",
        deserialize_with = "de_opt_cow_str"
    )]
    content_disposition_camel: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_cow_str")]
    content_disposition: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    inline: Option<bool>,
    #[serde(default, rename = "isInline", deserialize_with = "de_opt_bool")]
    is_inline_camel: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    is_inline: Option<bool>,
}

enum BorrowedAttachmentEntry<'a> {
    Object(BorrowedAttachment<'a>),
    Ignored,
}

impl<'de: 'a, 'a> Deserialize<'de> for BorrowedAttachmentEntry<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EntryVisitor<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for EntryVisitor<'a> {
            type Value = BorrowedAttachmentEntry<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an attachment object or ignored JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                BorrowedAttachment::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(BorrowedAttachmentEntry::Object)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(BorrowedAttachmentEntry::Ignored)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(BorrowedAttachmentEntry::Ignored)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(BorrowedAttachmentEntry::Ignored)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(BorrowedAttachmentEntry::Ignored)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(BorrowedAttachmentEntry::Ignored)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(BorrowedAttachmentEntry::Ignored)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(BorrowedAttachmentEntry::Ignored)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(BorrowedAttachmentEntry::Ignored)
            }
        }
        deserializer.deserialize_any(EntryVisitor(std::marker::PhantomData))
    }
}

impl<'a> BorrowedAttachment<'a> {
    fn filename(&self) -> Option<&str> {
        self.filename
            .as_deref()
            .or(self.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn mime(&self) -> String {
        self.mime_type_camel
            .as_deref()
            .or(self.content_type_camel.as_deref())
            .or(self.mime_type.as_deref())
            .or(self.content_type.as_deref())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
            .unwrap_or_default()
    }

    fn is_inline_cid_or_signature_image(&self) -> bool {
        let has_content_id = self
            .content_id_camel
            .as_deref()
            .or(self.content_id.as_deref())
            .or(self.cid.as_deref())
            .is_some_and(|s| !s.trim().is_empty());
        let disp_raw = self
            .disposition
            .as_deref()
            .or(self.content_disposition_camel.as_deref())
            .or(self.content_disposition.as_deref())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
            .unwrap_or_default();
        let is_explicit_inline = disp_raw == "inline"
            || self.inline == Some(true)
            || self.is_inline_camel == Some(true)
            || self.is_inline == Some(true);
        let is_explicit_attachment = disp_raw == "attachment";
        let is_image = is_image_attachment(self.filename(), &self.mime());
        if has_content_id && (is_image || !is_explicit_attachment) {
            return true;
        }
        is_explicit_inline && is_image
    }

    fn kind_mask(&self) -> u8 {
        if self.is_inline_cid_or_signature_image() {
            return 0;
        }
        let filename = self.filename();
        let mime = self.mime();
        let ext = filename.and_then(attachment_extension);
        let ext_ref = ext.as_deref();
        let mut mask = ATT_KIND_ALL;
        if ext_ref == Some("pdf") || mime == "application/pdf" || mime == "application/x-pdf" {
            mask |= ATT_KIND_PDF;
        }
        if matches!(
            ext_ref,
            Some("xls" | "xlsx" | "xlsm" | "xlsb" | "csv" | "tsv" | "ods" | "numbers")
        ) || matches!(
            mime.as_str(),
            "text/csv"
                | "text/tab-separated-values"
                | "application/vnd.ms-excel"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.ms-excel.sheet.macroenabled.12"
                | "application/vnd.ms-excel.sheet.binary.macroenabled.12"
                | "application/vnd.oasis.opendocument.spreadsheet"
                | "application/vnd.apple.numbers"
        ) || mime.contains("spreadsheet")
            || mime.contains("excel")
        {
            mask |= ATT_KIND_SPREADSHEETS;
        }
        if is_image_attachment(filename, &mime) {
            mask |= ATT_KIND_IMAGES;
        }
        if matches!(
            ext_ref,
            Some("zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst")
        ) || matches!(
            mime.as_str(),
            "application/zip"
                | "application/x-zip-compressed"
                | "application/x-7z-compressed"
                | "application/vnd.rar"
                | "application/x-rar-compressed"
                | "application/x-tar"
                | "application/gzip"
                | "application/x-gzip"
                | "application/x-bzip2"
                | "application/x-xz"
                | "application/zstd"
        ) {
            mask |= ATT_KIND_ZIP;
        }
        if matches!(
            ext_ref,
            Some(
                "doc"
                    | "docx"
                    | "docm"
                    | "odt"
                    | "rtf"
                    | "txt"
                    | "md"
                    | "pages"
                    | "ppt"
                    | "pptx"
                    | "odp"
                    | "key"
                    | "epub"
            )
        ) || matches!(
            mime.as_str(),
            "application/msword"
                | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                | "application/vnd.oasis.opendocument.text"
                | "application/rtf"
                | "text/rtf"
                | "text/plain"
                | "text/markdown"
                | "application/vnd.ms-powerpoint"
                | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                | "application/vnd.oasis.opendocument.presentation"
                | "application/vnd.apple.pages"
                | "application/vnd.apple.keynote"
                | "application/epub+zip"
        ) || mime.contains("wordprocessingml")
            || mime.contains("presentationml")
            || mime.contains("opendocument.text")
            || mime.contains("opendocument.presentation")
        {
            mask |= ATT_KIND_DOCUMENTS;
        }
        mask
    }
}

fn borrowed_attachments_match_single(
    items: &[BorrowedAttachmentEntry<'_>],
    folded_needle: &str,
) -> bool {
    items.iter().any(|entry| {
        let BorrowedAttachmentEntry::Object(att) = entry else {
            return false;
        };
        if att.is_inline_cid_or_signature_image() {
            return false;
        }
        att.filename()
            .is_some_and(|name| literal_contains_folded(name, folded_needle))
    })
}

fn borrowed_attachments_match_terms(
    items: &[BorrowedAttachmentEntry<'_>],
    terms: &[String],
    full_query_folded: &str,
) -> bool {
    items.iter().any(|entry| {
        let BorrowedAttachmentEntry::Object(att) = entry else {
            return false;
        };
        if att.is_inline_cid_or_signature_image() {
            return false;
        }
        let Some(name) = att.filename() else {
            return false;
        };
        (!full_query_folded.is_empty() && literal_contains_folded(name, full_query_folded))
            || (!terms.is_empty()
                && terms
                    .iter()
                    .all(|t| !t.is_empty() && literal_contains_folded(name, t)))
    })
}

fn parse_attachment_meta(raw: Option<&str>, is_draft: bool) -> (AttachmentMetaEntry, bool) {
    let empty_entry = |volatile: bool| AttachmentMetaEntry {
        folded_names: Box::new([]),
        kind_mask: 0,
        not_only_inline: true,
        volatile,
        account_idx: 0,
        folder_idx: 0,
        list_sort_ts: 0,
        date_unknown: false,
        gen: 0,
    };
    let Some(raw) = raw else {
        return (empty_entry(true), true);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return (empty_entry(true), true);
    }
    let Ok(items) = serde_json::from_str::<Vec<BorrowedAttachmentEntry<'_>>>(trimmed) else {
        return (empty_entry(true), false);
    };
    let mut all_inline = !items.is_empty();
    let mut kind_mask = 0_u8;
    let mut names: Vec<Box<str>> = Vec::new();
    let mut cacheable = true;
    for entry in &items {
        match entry {
            BorrowedAttachmentEntry::Ignored => {
                all_inline = false;
            }
            BorrowedAttachmentEntry::Object(att) => {
                if att.is_inline_cid_or_signature_image() {
                    continue;
                }
                all_inline = false;
                kind_mask |= att.kind_mask();
                if let Some(name) = att.filename() {
                    let folded = fold_nfc_lower(name);
                    if folded.len() > ATTACHMENT_META_MAX_NAME_BYTES
                        || names.len() >= ATTACHMENT_META_MAX_NAMES_PER_MSG
                    {
                        cacheable = false;
                    }
                    names.push(folded.into_boxed_str());
                }
            }
        }
    }
    (
        AttachmentMetaEntry {
            folded_names: names.into_boxed_slice(),
            kind_mask,
            not_only_inline: !all_inline,
            volatile: is_draft,
            account_idx: 0,
            folder_idx: 0,
            list_sort_ts: 0,
            date_unknown: false,
            gen: 0,
        },
        cacheable,
    )
}

pub(crate) fn parse_attachment_kind(
    raw: Option<&str>,
) -> Result<Option<AttachmentKindFilter>, &'static str> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match s.to_ascii_lowercase().as_str() {
        "all" | "any" => Ok(Some(AttachmentKindFilter::All)),
        "pdf" => Ok(Some(AttachmentKindFilter::Pdf)),
        "spreadsheets" | "spreadsheet" => Ok(Some(AttachmentKindFilter::Spreadsheets)),
        "images" | "image" => Ok(Some(AttachmentKindFilter::Images)),
        "zip" | "archive" | "archives" => Ok(Some(AttachmentKindFilter::Zip)),
        "documents" | "document" | "docs" => Ok(Some(AttachmentKindFilter::Documents)),
        _ => Err("Invalid attachment kind filter."),
    }
}

fn attachment_filename(obj: &serde_json::Map<String, Value>) -> Option<&str> {
    obj.get("filename")
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn attachment_mime(obj: &serde_json::Map<String, Value>) -> String {
    obj.get("mimeType")
        .or_else(|| obj.get("contentType"))
        .or_else(|| obj.get("mime_type"))
        .or_else(|| obj.get("content_type"))
        .and_then(Value::as_str)
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn attachment_extension(filename: &str) -> Option<String> {
    let base = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(filename)
        .trim_end_matches([' ', '.']);
    let dot = base.rfind('.')?;
    let ext = &base[dot + 1..];
    if ext.is_empty() || ext.len() > 16 || !ext.is_ascii() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn is_image_attachment(filename: Option<&str>, mime: &str) -> bool {
    if mime.starts_with("image/") {
        return true;
    }
    filename.and_then(attachment_extension).is_some_and(|ext| {
        matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "svg"
                | "tif"
                | "tiff"
                | "ico"
                | "heic"
                | "heif"
                | "avif"
        )
    })
}

pub(crate) fn is_inline_cid_or_signature_image(obj: &serde_json::Map<String, Value>) -> bool {
    let has_content_id = obj
        .get("contentId")
        .or_else(|| obj.get("content_id"))
        .or_else(|| obj.get("cid"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let disp_raw = obj
        .get("disposition")
        .or_else(|| obj.get("contentDisposition"))
        .or_else(|| obj.get("content_disposition"))
        .and_then(Value::as_str)
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
        .unwrap_or_default();
    let is_explicit_inline = disp_raw == "inline"
        || obj.get("inline").and_then(Value::as_bool) == Some(true)
        || obj.get("isInline").and_then(Value::as_bool) == Some(true)
        || obj.get("is_inline").and_then(Value::as_bool) == Some(true);
    let is_explicit_attachment = disp_raw == "attachment";
    let is_image = is_image_attachment(attachment_filename(obj), &attachment_mime(obj));
    if has_content_id && (is_image || !is_explicit_attachment) {
        return true;
    }
    is_explicit_inline && is_image
}

pub(crate) fn attachment_matches_kind(
    obj: &serde_json::Map<String, Value>,
    kind: AttachmentKindFilter,
) -> bool {
    if is_inline_cid_or_signature_image(obj) {
        return false;
    }
    let filename = attachment_filename(obj);
    let mime = attachment_mime(obj);
    let ext = filename.and_then(attachment_extension);
    let ext_ref = ext.as_deref();
    match kind {
        AttachmentKindFilter::All => true,
        AttachmentKindFilter::Pdf => {
            ext_ref == Some("pdf") || mime == "application/pdf" || mime == "application/x-pdf"
        }
        AttachmentKindFilter::Spreadsheets => {
            matches!(
                ext_ref,
                Some("xls" | "xlsx" | "xlsm" | "xlsb" | "csv" | "tsv" | "ods" | "numbers")
            ) || matches!(
                mime.as_str(),
                "text/csv"
                    | "text/tab-separated-values"
                    | "application/vnd.ms-excel"
                    | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                    | "application/vnd.ms-excel.sheet.macroenabled.12"
                    | "application/vnd.ms-excel.sheet.binary.macroenabled.12"
                    | "application/vnd.oasis.opendocument.spreadsheet"
                    | "application/vnd.apple.numbers"
            ) || mime.contains("spreadsheet")
                || mime.contains("excel")
        }
        AttachmentKindFilter::Images => is_image_attachment(filename, &mime),
        AttachmentKindFilter::Zip => {
            matches!(
                ext_ref,
                Some("zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst")
            ) || matches!(
                mime.as_str(),
                "application/zip"
                    | "application/x-zip-compressed"
                    | "application/x-7z-compressed"
                    | "application/vnd.rar"
                    | "application/x-rar-compressed"
                    | "application/x-tar"
                    | "application/gzip"
                    | "application/x-gzip"
                    | "application/x-bzip2"
                    | "application/x-xz"
                    | "application/zstd"
            )
        }
        AttachmentKindFilter::Documents => {
            matches!(
                ext_ref,
                Some(
                    "doc"
                        | "docx"
                        | "docm"
                        | "odt"
                        | "rtf"
                        | "txt"
                        | "md"
                        | "pages"
                        | "ppt"
                        | "pptx"
                        | "odp"
                        | "key"
                        | "epub"
                )
            ) || matches!(
                mime.as_str(),
                "application/msword"
                    | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                    | "application/vnd.oasis.opendocument.text"
                    | "application/rtf"
                    | "text/rtf"
                    | "text/plain"
                    | "text/markdown"
                    | "application/vnd.ms-powerpoint"
                    | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                    | "application/vnd.oasis.opendocument.presentation"
                    | "application/vnd.apple.pages"
                    | "application/vnd.apple.keynote"
                    | "application/epub+zip"
            ) || mime.contains("wordprocessingml")
                || mime.contains("presentationml")
                || mime.contains("opendocument.text")
                || mime.contains("opendocument.presentation")
        }
    }
}

pub(crate) fn attachments_slice_is_only_inline(items: &[Value]) -> bool {
    !items.is_empty()
        && items
            .iter()
            .all(|v| v.as_object().is_some_and(is_inline_cid_or_signature_image))
}

pub(crate) fn attachments_slice_matches_kind(items: &[Value], kind: AttachmentKindFilter) -> bool {
    items.iter().any(|v| {
        v.as_object()
            .is_some_and(|o| attachment_matches_kind(o, kind))
    })
}

fn non_inline_attachment_names(items: &[Value]) -> Vec<&str> {
    let mut names = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if is_inline_cid_or_signature_image(obj) {
            continue;
        }
        if let Some(name) = attachment_filename(obj) {
            names.push(name);
        }
    }
    names
}

pub(crate) fn matched_attachment_filenames_strict(
    items: &[Value],
    needles: &[&str],
    full_query_folded: &str,
) -> Vec<String> {
    let names = non_inline_attachment_names(items);
    if names.is_empty() || (needles.is_empty() && full_query_folded.is_empty()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for name in &names {
        let matches = (!full_query_folded.is_empty()
            && literal_contains_folded(name, full_query_folded))
            || (!needles.is_empty()
                && needles
                    .iter()
                    .all(|n| !n.is_empty() && literal_contains_folded(name, n)));
        if matches && !out.iter().any(|existing| existing == name) {
            out.push((*name).to_owned());
            if out.len() >= 5 {
                break;
            }
        }
    }
    out
}

pub(crate) fn matched_attachment_filenames(
    items: &[Value],
    needles: &[&str],
    full_query_folded: &str,
) -> Vec<String> {
    let strict = matched_attachment_filenames_strict(items, needles, full_query_folded);
    if !strict.is_empty() || needles.len() <= 1 {
        return strict;
    }
    let mut out = Vec::new();
    for name in non_inline_attachment_names(items) {
        if needles
            .iter()
            .any(|n| !n.is_empty() && literal_contains_folded(name, n))
            && !out.iter().any(|existing| existing == name)
        {
            out.push(name.to_owned());
            if out.len() >= 5 {
                break;
            }
        }
    }
    out
}

pub(crate) fn truncate_attachment_preview(names: &[String], max_chars: usize) -> String {
    let joined = names.join(", ");
    if joined.chars().count() <= max_chars {
        return joined;
    }
    let mut out = String::new();
    for ch in joined.chars().take(max_chars.saturating_sub(1)) {
        out.push(ch);
    }
    out.push('…');
    out
}

pub fn bare_address(raw: &str) -> String {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_suffix('>')
        .and_then(|head| head.rsplit_once('<'))
        .map_or(trimmed, |(_, addr)| addr.trim());
    if let Some((local, domain)) = candidate.split_once('@') {
        if !local.is_empty() && domain.contains('.') && !candidate.contains(char::is_whitespace) {
            return candidate.to_lowercase();
        }
    }
    String::new()
}

pub fn sender_preview(raw: String, address: Option<String>, name: Option<String>) -> String {
    let addr = address
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&raw)
        .trim();
    if let Some(name) = name.filter(|s| !s.is_empty()) {
        let bare = bare_address(addr);
        if !bare.is_empty() {
            return format!("{name} <{bare}>");
        }
    }
    raw
}

fn parse_json_array(raw: Option<String>) -> Value {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]))
}

fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    let from = sender_preview(row.get(4)?, row.get(5)?, row.get(6)?);
    let to = parse_json_array(row.get::<_, Option<String>>(13)?);
    let cc = parse_json_array(row.get::<_, Option<String>>(14)?);
    let bcc = parse_json_array(row.get::<_, Option<String>>(15)?);
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "accountId": row.get::<_, String>(1)?,
        "folderId": row.get::<_, String>(2)?,
        "subject": row.get::<_, String>(3)?,
        "from": from,
        "date": row.get::<_, String>(7)?,
        "unread": row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
        "hasBody": row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
        "threadId": row.get::<_, Option<String>>(10)?,
        "snippet": row.get::<_, Option<String>>(11)?.unwrap_or_default(),
        "listSortTs": row.get::<_, i64>(12)?,
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "isStarred": row.get::<_, Option<i64>>(16)?.unwrap_or(0) != 0,
        "isDraft": row.get::<_, Option<i64>>(17)?.unwrap_or(0) != 0,
        "hasAttachments": row.get::<_, Option<i64>>(18)?.unwrap_or(0) != 0,
        "actionGeneration": 0,
    }))
}

fn load_action_generations(db: &Connection, ids: &[String]) -> Result<HashMap<String, i64>, Value> {
    let mut gens = HashMap::new();
    if ids.is_empty() || !open_schema_caps_for_conn(db).has_mail_actions {
        return Ok(gens);
    }
    for chunk in ids.chunks(500) {
        let placeholders = (1..=chunk.len())
            .map(|idx| format!("?{idx}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT message_id, COALESCE(MAX(generation), 0)
             FROM main.mail_actions
             WHERE message_id COLLATE BINARY IN ({placeholders})
             GROUP BY message_id"
        );
        let mut stmt = db
            .prepare(&sql)
            .map_err(|err| map_db_err(err, "mail_db", "Action generation lookup failed."))?;
        let mut rows = stmt
            .query(params_from_iter(chunk.iter()))
            .map_err(|err| map_db_err(err, "mail_db", "Action generation lookup failed."))?;
        while let Some(row) = rows
            .next()
            .map_err(|err| map_db_err(err, "mail_db", "Action generation lookup failed."))?
        {
            let id: String = row.get(0).unwrap_or_default();
            let gen: i64 = row.get(1).unwrap_or(0);
            if !id.is_empty() && gen > 0 {
                gens.entry(id)
                    .and_modify(|cur: &mut i64| *cur = (*cur).max(gen))
                    .or_insert(gen);
            }
        }
    }
    Ok(gens)
}

fn attach_action_generations(db: &Connection, items: &mut [Value]) -> Result<(), Value> {
    if items.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = items
        .iter()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    let gens = load_action_generations(db, &ids)?;
    if !gens.is_empty() {
        for item in items.iter_mut() {
            if let Some(id) = item["id"].as_str() {
                if let Some(&gen) = gens.get(id) {
                    item["actionGeneration"] = json!(gen);
                }
            }
        }
    }
    Ok(())
}

fn full_email_select_columns(cols: SummaryColumns) -> String {
    let starred_expr = if cols.has_starred {
        "starred"
    } else {
        "0 AS starred"
    };
    let disposition_expr = if cols.has_disposition_json {
        "disposition_json"
    } else {
        "NULL AS disposition_json"
    };
    let recipient_headers_expr = if cols.has_recipient_headers_json {
        "recipient_headers_json"
    } else {
        "NULL AS recipient_headers_json"
    };
    let dsn_redraft_expr = if cols.has_dsn_redraft_json {
        "dsn_redraft_json"
    } else {
        "NULL AS dsn_redraft_json"
    };
    let list_unsubscribe_expr = if cols.has_list_unsubscribe_json {
        "list_unsubscribe_json"
    } else {
        "NULL AS list_unsubscribe_json"
    };
    format!(
        "id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
         date_iso, unread, has_body, body_complete, body_warning, thread_id, snippet,
         list_sort_ts, text_body, html_body, to_json, cc_json, bcc_json,
         attachments_json, is_draft, draft_pending, rfc_message_id, in_reply_to,
         {starred_expr}, {disposition_expr},
         {recipient_headers_expr}, {dsn_redraft_expr}, {list_unsubscribe_expr}"
    )
}

fn row_to_full_email_value(row: &Row<'_>) -> (String, Value) {
    let row_id: String = row.get(0).unwrap_or_default();
    let row_account_id: String = row.get(1).unwrap_or_default();
    let row_folder_path: String = row.get(2).unwrap_or_default();
    let subject: String = row.get(3).unwrap_or_default();
    let from_raw: String = row.get(4).unwrap_or_default();
    let from_addr: Option<String> = row.get(5).unwrap_or(None);
    let from_name: Option<String> = row.get(6).unwrap_or(None);
    let date_iso: String = row.get(7).unwrap_or_default();
    let thread_id: Option<String> = row.get(12).unwrap_or(None);
    let text_body: Option<String> = row.get(15).unwrap_or(None);
    let html_body: Option<String> = row.get(16).unwrap_or(None);
    let to_json_raw = row
        .get::<_, Option<String>>(17)
        .unwrap_or(None)
        .unwrap_or_else(|| "[]".into());
    let cc_json_raw = row
        .get::<_, Option<String>>(18)
        .unwrap_or(None)
        .unwrap_or_else(|| "[]".into());
    let bcc_json_raw = row
        .get::<_, Option<String>>(19)
        .unwrap_or(None)
        .unwrap_or_else(|| "[]".into());
    let attachments_json: String = row
        .get::<_, Option<String>>(20)
        .unwrap_or(None)
        .unwrap_or_else(|| "[]".into());
    let attachments: Value = serde_json::from_str(&attachments_json).unwrap_or_else(|_| json!([]));
    let to = parse_json_array(Some(to_json_raw.clone()));
    let cc = parse_json_array(Some(cc_json_raw.clone()));
    let bcc = parse_json_array(Some(bcc_json_raw.clone()));
    let is_draft = row.get::<_, i64>(21).unwrap_or(0) != 0;
    let draft_pending = row.get::<_, i64>(22).unwrap_or(0) != 0;
    let rfc_message_id: Option<String> = row.get(23).unwrap_or(None);
    let in_reply_to: Option<String> = row.get(24).unwrap_or(None);
    let is_starred = row.get::<_, Option<i64>>(25).unwrap_or(None).unwrap_or(0) != 0;
    let disposition_json: Option<String> = row.get(26).unwrap_or(None);
    let recipient_headers_json: Option<String> = row.get(27).unwrap_or(None);
    let dsn_redraft_json: Option<String> = row.get(28).unwrap_or(None);
    let list_unsubscribe_json: Option<String> = row.get(29).unwrap_or(None);
    let recipient_headers_parsed = recipient_headers_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object);
    let reply_to = recipient_headers_parsed
        .as_ref()
        .and_then(|v| v.get("replyTo"))
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let references = recipient_headers_parsed
        .as_ref()
        .and_then(|v| v.get("references"))
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let recipient_headers = recipient_headers_parsed.unwrap_or_else(|| json!({ "replyTo": [] }));
    let dsn_redraft_available = !is_draft
        && dsn_redraft_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .is_some_and(|v| v.get("kind").and_then(Value::as_str) == Some("report"));
    let unsubscribe_checked = !is_draft && list_unsubscribe_json.is_some();
    let unsubscribe = if is_draft {
        Value::Null
    } else if let Some(parsed) = list_unsubscribe_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    {
        let urls: Vec<String> = parsed
            .get("urls")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let one_click = parsed.get("oneClick").and_then(Value::as_bool) == Some(true);
        let allow_loopback = TestLoopbackEndpoints::from_env().dkim_verify_port.is_some();
        project_unsubscribe_action(&urls, one_click, allow_loopback).map_or(
            Value::Null,
            |(kind, destination)| {
                json!({
                    "kind": kind,
                    "destination": destination,
                })
            },
        )
    } else {
        Value::Null
    };
    let revision = if is_draft {
        let draft_row = morrow_compose_reply::storage::MessageRow {
            id: row_id.clone(),
            account_id: row_account_id.clone(),
            folder_path: row_folder_path.clone(),
            uid: 0,
            uid_validity: 0,
            thread_id: thread_id.clone().unwrap_or_default(),
            rfc_message_id: rfc_message_id.clone(),
            in_reply_to: in_reply_to.clone(),
            subject: subject.clone(),
            from_addr: from_raw.clone(),
            from_address: from_addr
                .clone()
                .unwrap_or_else(|| morrow_compose_reply::address(&from_raw)),
            from_display_name: from_name.clone().unwrap_or_default(),
            to_json: to_json_raw,
            cc_json: cc_json_raw,
            bcc_json: bcc_json_raw,
            date_iso: date_iso.clone(),
            date_source: None,
            is_draft: 1,
            has_attachments: 0,
            html_body: html_body.clone(),
            text_body: text_body.clone(),
            attachments_json,
            body_complete: 1,
            body_warning: None,
            recipient_headers_json: None,
            dsn_redraft_json: None,
            disposition_json,
            gmail_id: None,
            list_sort_ts: 0,
            forwarded: 0,
            draft_pending: 0,
            list_unsubscribe_json: None,
            snippet: String::new(),
        };
        morrow_compose_reply::storage::draft_revision(&draft_row)
    } else {
        String::new()
    };
    let value = json!({
        "id": row_id,
        "accountId": row_account_id,
        "folderId": row_folder_path,
        "subject": subject,
        "from": sender_preview(from_raw, from_addr.clone(), from_name.clone()),
        "fromAddress": from_addr,
        "fromDisplayName": from_name,
        "date": date_iso,
        "unread": row.get::<_, i64>(8).unwrap_or(0) != 0,
        "isStarred": is_starred,
        "hasBody": row.get::<_, i64>(9).unwrap_or(0) != 0,
        "bodyComplete": row.get::<_, i64>(10).unwrap_or(0) != 0,
        "bodyWarning": row.get::<_, Option<String>>(11).unwrap_or(None).unwrap_or_default(),
        "threadId": thread_id,
        "snippet": row.get::<_, Option<String>>(13).unwrap_or(None).unwrap_or_default(),
        "listSortTs": row.get::<_, i64>(14).unwrap_or(0),
        "textBody": text_body,
        "htmlBody": html_body,
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "attachments": attachments,
        "hasAttachments": attachments.as_array().is_some_and(|a| !a.is_empty()),
        "isDraft": is_draft,
        "draftPending": draft_pending,
        "draftRevision": revision,
        "messageId": rfc_message_id,
        "inReplyTo": in_reply_to,
        "recipientHeaders": recipient_headers,
        "replyTo": reply_to,
        "references": references,
        "dsnRedraftAvailable": dsn_redraft_available,
        "unsubscribeChecked": unsubscribe_checked,
        "unsubscribe": unsubscribe,
        "bodyEpoch": 0,
        "actionGeneration": 0,
    });
    (row_id, value)
}

pub fn read_full_email(
    db: &Connection,
    account_id: Option<&str>,
    email_id: &str,
) -> Result<Option<Value>, Value> {
    let cols = summary_cols_for_conn(db);
    let select_cols = full_email_select_columns(cols);
    let full_sql = format!(
        "SELECT {select_cols}
         FROM main.messages
         WHERE id COLLATE BINARY = ?1 AND (?2 IS NULL OR account_id COLLATE BINARY = ?2)"
    );
    let mut stmt = db
        .prepare_cached(&full_sql)
        .map_err(|err| map_db_err(err, "mail_db", "Message query failed."))?;
    let mut rows = stmt
        .query(params![email_id, account_id])
        .map_err(|err| map_db_err(err, "mail_db", "Message query failed."))?;
    let Some(row) = rows
        .next()
        .map_err(|err| map_db_err(err, "mail_db", "Message query failed."))?
    else {
        return Ok(None);
    };
    let (row_id, mut email) = row_to_full_email_value(row);
    let action_generation = load_action_generations(db, std::slice::from_ref(&row_id))?
        .get(&row_id)
        .copied()
        .unwrap_or(0);
    if action_generation > 0 {
        email["actionGeneration"] = json!(action_generation);
    }
    Ok(Some(email))
}

fn read_full_emails_batch(
    db: &Connection,
    account_id: &str,
    email_ids: &[&str],
) -> Result<HashMap<String, Value>, Value> {
    let mut by_id = HashMap::with_capacity(email_ids.len());
    if email_ids.is_empty() {
        return Ok(by_id);
    }
    if email_ids.len() == 1 {
        if let Some(email) = read_full_email(db, Some(account_id), email_ids[0])? {
            if let Some(id) = email["id"].as_str() {
                by_id.insert(id.to_owned(), email);
            }
        }
        return Ok(by_id);
    }
    let cols = summary_cols_for_conn(db);
    let select_cols = full_email_select_columns(cols);
    let placeholders = (0..email_ids.len())
        .map(|idx| format!("?{}", idx + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let full_sql = format!(
        "SELECT {select_cols}
         FROM main.messages
         WHERE account_id COLLATE BINARY = ?1
           AND id COLLATE BINARY IN ({placeholders})"
    );
    let mut stmt = db
        .prepare_cached(&full_sql)
        .map_err(|err| map_db_err(err, "mail_db", "Message query failed."))?;
    let mut rows = stmt
        .query(params_from_iter(
            std::iter::once(account_id).chain(email_ids.iter().copied()),
        ))
        .map_err(|err| map_db_err(err, "mail_db", "Message query failed."))?;
    let mut emails: Vec<Value> = Vec::with_capacity(email_ids.len());
    while let Some(row) = rows
        .next()
        .map_err(|err| map_db_err(err, "mail_db", "Message query failed."))?
    {
        let (_, email) = row_to_full_email_value(row);
        emails.push(email);
    }
    attach_action_generations(db, &mut emails)?;
    for email in emails {
        if let Some(id) = email["id"].as_str().map(str::to_owned) {
            by_id.insert(id, email);
        }
    }
    Ok(by_id)
}

pub fn read_thread(
    db: &Connection,
    account_id: &str,
    thread_id: &str,
) -> Result<Vec<Value>, Value> {
    let columns = summary_cols_for_conn(db);
    let select_cols = columns.select_exprs_aliased(Some("m"));
    let (folder_role, folder_join) = if open_schema_caps_for_conn(db).has_folders_well_known {
            (
                "f.well_known",
                "LEFT JOIN main.folders f ON f.account_id COLLATE BINARY = m.account_id
                 AND f.path COLLATE BINARY = m.folder_path",
            )
        } else {
            ("NULL", "")
        };
    let thread_sql =
        format!(
        "SELECT {select_cols}, {date_source}, {gmail_id}, {rfc_id}, {draft_pending}, {folder_role}
         FROM main.messages m {folder_join}
         WHERE m.account_id COLLATE BINARY = ?1 AND m.thread_id COLLATE BINARY = ?2
         ORDER BY m.list_sort_ts ASC, m.id COLLATE BINARY ASC",
        date_source = if columns.has_date_source {
            "m.date_source"
        } else {
            "NULL"
        },
        gmail_id = if columns.has_gmail_id { "m.gmail_id" } else { "NULL" },
        rfc_id = if columns.has_rfc_message_id {
            "m.rfc_message_id"
        } else {
            "NULL"
        },
        draft_pending = if columns.has_draft_pending {
            "m.draft_pending"
        } else {
            "0"
        },
    );
    let mut stmt = db
        .prepare_cached(&thread_sql)
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?;
    let mut rows = stmt
        .query_map(params![account_id, thread_id], |row| {
            let mut summary = map_summary_row(row)?;
            summary["fromAddress"] = json!(row.get::<_, Option<String>>(5)?);
            summary["dateSource"] = json!(row.get::<_, Option<String>>(19)?);
            summary["gmailId"] = json!(row.get::<_, Option<String>>(20)?);
            summary["messageId"] = json!(row.get::<_, Option<String>>(21)?);
            summary["draftPending"] = json!(row.get::<_, Option<i64>>(22)?.unwrap_or(0) != 0);
            summary["folderWellKnown"] = json!(row.get::<_, Option<String>>(23)?);
            summary["bodyEpoch"] = json!(0);
            Ok(summary)
        })
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?;
    attach_action_generations(db, &mut rows)?;
    Ok(rows)
}

pub fn read_receipt_email(
    db: &Connection,
    account_id: &str,
    email_id: &str,
) -> Result<document::Email, Value> {
    let email = read_full_email(db, Some(account_id), email_id)?.ok_or_else(|| {
        error_envelope("email-gone", "That message is no longer in this mailbox.")
    })?;
    Ok(document::Email {
        subject: email["subject"].as_str().map(str::to_owned),
        from_address: email["fromAddress"]
            .as_str()
            .or_else(|| email["from"].as_str())
            .map(str::to_owned),
        date: email["date"].as_str().map(str::to_owned),
        html_body: email["htmlBody"].as_str().map(str::to_owned),
        text_body: email["textBody"].as_str().map(str::to_owned),
        has_body: email["hasBody"] == true,
        body_complete: email["bodyComplete"] == true,
        body_warning: email["bodyWarning"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        encoding_warning: None,
    })
}

pub fn parse_date_bounds(
    date_from: Option<&str>,
    date_through: Option<&str>,
) -> Result<(Option<String>, Option<String>), Value> {
    fn days_in_month(year: i32, month: u32) -> u32 {
        match month {
            4 | 6 | 9 | 11 => 30,
            2 => {
                let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
                if leap {
                    29
                } else {
                    28
                }
            }
            _ => 31,
        }
    }

    fn parse_ymd(value: &str) -> Result<(i32, u32, u32), Value> {
        let parts: Vec<&str> = value.split('-').collect();
        if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
            return Err(error_envelope("search_date", "Enter a valid search date."));
        }
        let year = parts[0]
            .parse::<i32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        let month = parts[1]
            .parse::<u32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        let day = parts[2]
            .parse::<u32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        if !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || day > days_in_month(year, month)
        {
            return Err(error_envelope("search_date", "Enter a valid search date."));
        }
        Ok((year, month, day))
    }

    let from = match date_from.filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_ymd(raw)?),
        None => None,
    };
    let through = match date_through.filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_ymd(raw)?),
        None => None,
    };
    if let (Some(f), Some(t)) = (from, through) {
        if f > t {
            return Err(error_envelope(
                "search_date",
                "Start date must be on or before end date.",
            ));
        }
    }
    let from_iso = from.map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}T00:00:00.000Z"));
    let before_iso = through.map(|(y, m, d)| {
        let max_day = days_in_month(y, m);
        let (ny, nm, nd) = if d < max_day {
            (y, m, d + 1)
        } else if m < 12 {
            (y, m + 1, 1)
        } else {
            (y + 1, 1, 1)
        };
        format!("{ny:04}-{nm:02}-{nd:02}T00:00:00.000Z")
    });
    Ok((from_iso, before_iso))
}

pub fn derive_db_local_link_proof(
    db: &Connection,
    account_id: &str,
    message_id: &str,
    body_epoch: Option<i64>,
) -> Option<String> {
    if account_id.is_empty() || message_id.is_empty() || body_epoch.is_some_and(|epoch| epoch != 0)
    {
        return None;
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT m.folder_path, m.is_draft, m.draft_pending, m.body_complete, m.body_warning,
                    m.rfc_message_id, m.subject, m.text_body, m.html_body, f.well_known
             FROM main.messages m
             LEFT JOIN main.folders f
               ON f.account_id COLLATE BINARY = m.account_id
              AND f.path COLLATE BINARY = m.folder_path
             WHERE m.account_id COLLATE BINARY = ?1 AND m.id COLLATE BINARY = ?2",
        )
        .ok()?;
    let row = stmt
        .query_row(params![account_id, message_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })
        .ok()?;
    let (
        folder_path,
        is_draft,
        draft_pending,
        body_complete,
        body_warning,
        rfc_message_id,
        subject,
        text_body,
        html_body,
        well_known,
    ) = row;
    let normalized_folder: String = well_known
        .unwrap_or_default()
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace() && *ch != '_' && *ch != '-')
        .collect();
    if is_draft != 0
        || draft_pending != 0
        || body_complete == 0
        || body_warning.as_deref().is_some_and(|w| !w.is_empty())
        || matches!(
            normalized_folder.as_str(),
            "trash" | "deleteditems" | "junk" | "junkemail" | "spam"
        )
    {
        return None;
    }
    let identity = json!([
        account_id,
        message_id,
        folder_path,
        rfc_message_id,
        subject,
        text_body,
        html_body,
    ]);
    let mut proof_hex = String::with_capacity(64);
    for byte in Sha256::digest(identity.to_string().as_bytes()) {
        let _ = write!(proof_hex, "{byte:02x}");
    }
    Some(proof_hex)
}

pub fn handle_bot_get_access(effects: &dyn PlatformEffects, directory: &Path) -> Value {
    let db = open_mail_db(effects, directory).ok();
    handle_bot_get_access_with_db(db.as_ref())
}

pub(crate) fn handle_bot_get_access_with_db(db: Option<&Connection>) -> Value {
    let accounts = match db {
        Some(db) => db
            .prepare_cached("SELECT id, email, label FROM main.accounts ORDER BY id")
            .and_then(|mut stmt| {
                stmt.query_map([], |row| {
                    Ok(BotAccountEntry {
                        account_id: row.get::<_, String>(0)?,
                        email: row.get::<_, String>(1)?,
                        display_name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default(),
        None => Vec::new(),
    };
    json!({ "value": { "success": true, "data": domain::bot_get_access_snapshot(accounts) } })
}

pub fn handle_list_templates(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_readonly_db(effects, directory, TEMPLATES_DB)?;
    handle_list_templates_with_db(&db, payload)
}

pub(crate) fn handle_list_templates_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let req = domain::parse_list_templates_request(payload).map_err(|err| json!(err))?;
    let account = req.account_id;
    let known: bool = db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)")
        .map_err(|_| error_envelope("mail_db", "Templates account query failed."))?
        .query_row([account], |row| row.get(0))
        .map_err(|_| error_envelope("mail_db", "Templates account query failed."))?;
    if !known {
        return Err(error_envelope(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ));
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT id, name, subject, html_body FROM main.mail_templates
             WHERE account_id COLLATE BINARY = ?1 ORDER BY name COLLATE NOCASE, id",
        )
        .map_err(|_| error_envelope("mail_db", "Templates query failed."))?;
    let rows = stmt
        .query_map([account], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "subject": row.get::<_, String>(2)?,
                "htmlBody": row.get::<_, String>(3)?,
            }))
        })
        .map_err(|_| error_envelope("mail_db", "Templates query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Templates query failed."))?;
    Ok(json!(rows))
}

pub fn handle_preview_attachment_data(
    effects: &dyn PlatformEffects,
    directory: &Path,
    seed: Option<&Value>,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_preview_attachment_data_with_db(&db, seed, payload)
}

const ICS_TOO_LARGE: &str = "This calendar file exceeds the 256 KiB preview limit.";

fn preview_too_large_message(kind: Option<att_preview::Kind>) -> &'static str {
    match kind {
        Some(att_preview::Kind::Zip) | None => zip_directory::TOO_LARGE,
        Some(att_preview::Kind::Ics) => ICS_TOO_LARGE,
        Some(att_preview::Kind::Csv | att_preview::Kind::Tsv) => {
            "This file exceeds the 1 MiB preview limit."
        }
    }
}

pub(crate) fn preview_attachment_bytes(
    filename: &str,
    mime: Option<&str>,
    bytes: &[u8],
    allow_extensionless_zip: bool,
) -> Result<Value, Value> {
    let meta = json!({
        "filename": filename,
        "mimeType": mime.unwrap_or(""),
    });
    let kind = att_preview::kind(&meta);
    let too_large_msg = preview_too_large_message(kind);
    let Some(kind) = kind else {
        if allow_extensionless_zip {
            if bytes.len() > zip_directory::MAX_BYTES as usize {
                return Err(error_envelope("too-large", zip_directory::TOO_LARGE));
            }
            return zip_directory::read(bytes)
                .map_err(|msg| error_envelope("invalid-data-preview", msg));
        }
        return Err(error_envelope(
            "invalid-data-preview",
            "Select a supported CSV or ZIP attachment.",
        ));
    };
    let parsed = att_preview::parse(bytes, kind).map_err(|err| {
        let msg = if err.code == "too-large" {
            too_large_msg
        } else {
            err.message
        };
        error_envelope(err.code, msg)
    })?;
    match parsed {
        AttPreview::Zip(val) => Ok(val),
        AttPreview::Table(tbl) => serde_json::to_value(tbl)
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid table preview.")),
    }
}

pub(crate) fn handle_preview_attachment_data_with_db(
    db: &Connection,
    seed: Option<&Value>,
    payload: &Value,
) -> Result<Value, Value> {
    let query =
        domain::parse_preview_attachment_request(seed, payload).map_err(|err| json!(err))?;

    struct AttachmentPreviewMeta {
        filename: Option<String>,
        mime: Option<String>,
        storage: Option<String>,
    }

    let (msg_exists, att_meta): (bool, Option<AttachmentPreviewMeta>) = if has_table(db, "messages")
    {
        let att_col = if has_column(db, "messages", "attachments_json") {
            "attachments_json"
        } else {
            "'[]'"
        };
        let msg_sql = format!(
            "SELECT {att_col} FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
                 LIMIT 1"
        );
        let raw_att: Option<Option<String>> = db
            .prepare_cached(&msg_sql)
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?
            .query_row(params![query.account_id, query.email_id], |row| row.get(0))
            .optional()
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?;
        match raw_att {
            None => (false, None),
            Some(raw_json) => {
                let found = raw_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| {
                        v.as_array().and_then(|arr| {
                            arr.iter().find_map(|item| {
                                let id_match = item.get("id").and_then(Value::as_str)
                                    == Some(query.attachment_id)
                                    || item.get("attachmentId").and_then(Value::as_str)
                                        == Some(query.attachment_id);
                                id_match.then(|| {
                                    let name = item
                                        .get("filename")
                                        .or_else(|| item.get("name"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned);
                                    let mime = item
                                        .get("mimeType")
                                        .or_else(|| item.get("contentType"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned);
                                    let storage = item
                                        .get("storageUrl")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned);
                                    AttachmentPreviewMeta {
                                        filename: name,
                                        mime,
                                        storage,
                                    }
                                })
                            })
                        })
                    });
                (true, found)
            }
        }
    } else {
        (false, None)
    };

    if let Some(meta) = att_meta.as_ref() {
        if let Some(meta_name) = meta.filename.as_deref() {
            if let Some(req_name) = query.filename {
                if req_name != meta_name {
                    return Err(error_envelope(
                        "not-found",
                        "That attachment is no longer available.",
                    ));
                }
            }
        }
    }

    let meta_filename = att_meta.as_ref().and_then(|m| m.filename.as_deref());
    let meta_mime = att_meta.as_ref().and_then(|m| m.mime.as_deref());
    let storage_url = att_meta.as_ref().and_then(|m| m.storage.as_deref());
    let effective_filename = query.filename.or(meta_filename).unwrap_or("");
    let preview_kind = att_preview::kind(&json!({
        "filename": effective_filename,
        "mimeType": meta_mime.unwrap_or(""),
    }));
    let max_bytes = att_preview::max_bytes(preview_kind) as i64;
    let too_large_msg = preview_too_large_message(preview_kind);

    if has_table(db, "zip_attachments") {
        let mut stmt = db
            .prepare_cached(
                "SELECT filename, CASE WHEN length(data) <= ?5 THEN data END FROM main.zip_attachments
                 WHERE account_id COLLATE BINARY = ?1 AND email_id COLLATE BINARY = ?2
                   AND attachment_id COLLATE BINARY = ?3
                   AND EXISTS (
                       SELECT 1 FROM main.messages
                       WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
                         AND has_body = 1 AND text_body IS NOT NULL
                   )
                 GROUP BY attachment_id COLLATE BINARY
                 HAVING count(*) = 1 AND typeof(data) = 'blob' AND filename <> ''
                   AND (?4 IS NULL OR filename COLLATE BINARY = ?4)",
            )
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?;
        if let Some((zip_name, opt_bytes)) = stmt
            .query_row(
                params![
                    query.account_id,
                    query.email_id,
                    query.attachment_id,
                    query.filename,
                    zip_directory::MAX_BYTES
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
            )
            .optional()
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?
        {
            let bytes =
                opt_bytes.ok_or_else(|| error_envelope("too-large", zip_directory::TOO_LARGE))?;
            return preview_attachment_bytes(
                query.filename.unwrap_or(&zip_name),
                meta_mime,
                &bytes,
                true,
            );
        }
    }

    if msg_exists && has_table(db, "attachment_bytes") {
        let mut stmt = db
            .prepare_cached(
                "SELECT CASE WHEN length(data) <= ?4 THEN data END
                 FROM main.attachment_bytes
                 WHERE account_id COLLATE BINARY = ?1
                   AND email_id COLLATE BINARY = ?2
                   AND attachment_id COLLATE BINARY = ?3
                 LIMIT 1",
            )
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?;
        if let Some(opt_bytes) = stmt
            .query_row(
                params![
                    query.account_id,
                    query.email_id,
                    query.attachment_id,
                    max_bytes
                ],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?
        {
            let bytes = opt_bytes.ok_or_else(|| error_envelope("too-large", too_large_msg))?;
            return preview_attachment_bytes(effective_filename, meta_mime, &bytes, false);
        }
    }

    if msg_exists && att_meta.is_some() && has_table(db, "blobs") {
        let blob_id = storage_url
            .and_then(|s| s.strip_prefix("local:"))
            .unwrap_or(query.attachment_id);
        if !blob_id.is_empty() {
            let mut stmt = db
                .prepare_cached(
                    "SELECT CASE WHEN length(data) <= ?2 THEN data END
                     FROM main.blobs WHERE id COLLATE BINARY = ?1 LIMIT 1",
                )
                .map_err(|_| {
                    error_envelope("invalid-data-preview", "Invalid cached mail snapshot")
                })?;
            if let Some(opt_bytes) = stmt
                .query_row(params![blob_id, max_bytes], |row| {
                    row.get::<_, Option<Vec<u8>>>(0)
                })
                .optional()
                .map_err(|_| {
                    error_envelope("invalid-data-preview", "Invalid cached mail snapshot")
                })?
            {
                let bytes = opt_bytes.ok_or_else(|| error_envelope("too-large", too_large_msg))?;
                return preview_attachment_bytes(effective_filename, meta_mime, &bytes, false);
            }
        }
    }

    Err(error_envelope(
        "not-found",
        "That attachment is no longer available.",
    ))
}

fn normalize_folder_entry(folder: &mut Value, is_gmail: bool) {
    let Some(obj) = folder.as_object_mut() else {
        return;
    };
    let well = obj
        .get("wellKnownName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let provider_id = obj
        .get("providerId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    let is_gmail_all = is_gmail
        && (well.as_deref() == Some("all")
            || matches!(id, "[Gmail]/All Mail" | "[Google Mail]/All Mail"));
    let final_well = if is_gmail_all {
        Some("all".to_owned())
    } else {
        well
    };
    obj.insert(
        "wellKnownName".into(),
        final_well.as_deref().map_or(Value::Null, |w| json!(w)),
    );
    obj.insert(
        "providerId".into(),
        provider_id.as_deref().map_or(Value::Null, |p| json!(p)),
    );
    obj.insert(
        "type".into(),
        json!(if final_well.is_some() {
            "system"
        } else {
            "user"
        }),
    );
    if is_gmail_all {
        let cur_name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        if cur_name.is_empty() || matches!(cur_name, "[Gmail]/All Mail" | "[Google Mail]/All Mail")
        {
            obj.insert("name".into(), json!("All Mail"));
        }
    }
}

fn active_snooze_sql(msg_alias: &str, has_thread_id: bool) -> String {
    let thread_expr = if has_thread_id {
        format!("COALESCE(NULLIF({msg_alias}.thread_id, ''), {msg_alias}.id)")
    } else {
        format!("{msg_alias}.id")
    };
    format!(
        "EXISTS (
             SELECT 1 FROM main.snooze s
             WHERE s.account_id COLLATE BINARY = {msg_alias}.account_id
               AND s.thread_id COLLATE BINARY = {thread_expr}
               AND s.until_iso COLLATE BINARY > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         )"
    )
}

#[derive(Clone, Copy)]
struct MailboxFilterCaps {
    cols: SummaryColumns,
    has_snooze: bool,
    has_gmail_messages: bool,
    has_folder_well_known: bool,
    has_folder_provider_id: bool,
}

impl MailboxFilterCaps {
    fn detect(db: &Connection, cols: SummaryColumns) -> Self {
        #[cfg(test)]
        TEST_MAILBOX_FILTER_PROBE_CALLS.with(|c| c.set(c.get() + 1));
        let has_gmail_messages = cols.has_gmail_id && has_table(db, "gmail_messages");
        Self {
            cols,
            has_snooze: has_table(db, "snooze"),
            has_gmail_messages,
            has_folder_well_known: has_table(db, "folders")
                && has_column(db, "folders", "well_known"),
            has_folder_provider_id: has_gmail_messages
                && has_table(db, "folders")
                && has_column(db, "folders", "provider_id"),
        }
    }

    fn push_common_non_junk(
        &self,
        msg_alias: &str,
        exclude_sent_drafts: bool,
        out: &mut Vec<String>,
    ) {
        out.push(format!(
            "{msg_alias}.folder_path COLLATE BINARY != '__search__'"
        ));
        if self.cols.has_is_draft {
            out.push(format!("COALESCE({msg_alias}.is_draft, 0) = 0"));
        }
        if self.has_folder_well_known {
            let well_list = if exclude_sent_drafts {
                "('sent', 'sentitems', 'drafts', 'trash', 'deleteditems', 'spam', 'junk', 'junkemail')"
            } else {
                "('trash', 'deleteditems', 'spam', 'junk', 'junkemail')"
            };
            out.push(format!(
                "NOT EXISTS (
                     SELECT 1 FROM main.folders f
                     WHERE f.account_id COLLATE BINARY = {msg_alias}.account_id
                       AND f.path COLLATE BINARY = {msg_alias}.folder_path
                       AND lower(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', '')) IN {well_list}
                 )"
            ));
        }
        if self.has_gmail_messages {
            let has_trash_or_spam = gmail_has_trash_or_spam_sql();
            out.push(gmail_short_circuit_filter_for(
                msg_alias,
                &format!(
                    "SELECT 1 FROM main.gmail_messages gm
                     WHERE gm.account_id COLLATE BINARY = {msg_alias}.account_id
                       AND gm.provider_id COLLATE BINARY = {msg_alias}.gmail_id
                       AND json_valid(gm.labels_json)
                       AND json_type(gm.labels_json) = 'array'
                       AND {has_trash_or_spam}"
                ),
            ));
        }
    }

    fn unread_exclusions_sql_with_snooze(&self, msg_alias: &str, include_snooze: bool) -> String {
        let mut parts = Vec::new();
        self.push_common_non_junk(msg_alias, true, &mut parts);
        if include_snooze && self.has_snooze {
            parts.push(format!(
                "NOT {}",
                active_snooze_sql(msg_alias, self.cols.has_thread_id)
            ));
        }
        parts.join(" AND ")
    }

    fn unread_exclusions_sql(&self, msg_alias: &str) -> String {
        self.unread_exclusions_sql_with_snooze(msg_alias, true)
    }

    fn snoozed_inclusion_sql(&self, msg_alias: &str) -> String {
        if !self.has_snooze {
            return "0 = 1".to_owned();
        }
        let mut parts = Vec::new();
        self.push_common_non_junk(msg_alias, true, &mut parts);
        parts.push(active_snooze_sql(msg_alias, self.cols.has_thread_id));
        parts.join(" AND ")
    }
}

fn query_sqlite_now_iso(db: &Connection) -> Result<String, Value> {
    db.prepare_cached("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')")
        .map_err(|err| map_db_err(err, "mail_db", "Clock query failed."))?
        .query_row([], |row| row.get(0))
        .map_err(|err| map_db_err(err, "mail_db", "Clock query failed."))
}

fn count_virtual_folder_totals(
    db: &Connection,
    account_id: &str,
    caps: MailboxFilterCaps,
    has_messages: bool,
    shared_now_iso: &mut Option<String>,
) -> Result<((i64, i64, i64, i64), Option<String>), Value> {
    if !has_messages {
        return Ok(((0, 0, 0, 0), None));
    }

    let (now_iso, next_snooze_until): (Option<String>, Option<String>) = if caps.has_snooze {
        let now = match shared_now_iso.as_deref() {
            Some(existing) => existing.to_owned(),
            None => {
                let fetched = query_sqlite_now_iso(db)?;
                *shared_now_iso = Some(fetched.clone());
                fetched
            }
        };
        let next_until: Option<String> = db
            .prepare_cached(
                "SELECT MIN(s.until_iso)
                 FROM main.snooze s
                 WHERE s.account_id COLLATE BINARY = ?1
                   AND s.until_iso COLLATE BINARY > ?2",
            )
            .map_err(|err| map_db_err(err, "mail_db", "Snooze query failed."))?
            .query_row(params![account_id, &now], |row| row.get(0))
            .map_err(|err| map_db_err(err, "mail_db", "Snooze query failed."))?;
        let active_now = next_until.as_ref().map(|_| now);
        (active_now, next_until)
    } else {
        (None, None)
    };

    let unread_cond = caps.unread_exclusions_sql_with_snooze("messages", now_iso.is_some());
    let unread_sql = format!(
        "SELECT COUNT(*)
         FROM main.messages
         WHERE account_id COLLATE BINARY = ?1
           AND unread = 1
           AND {unread_cond}"
    );
    let mut unread_stmt = db
        .prepare_cached(&unread_sql)
        .map_err(|err| map_db_err(err, "mail_db", "Messages query failed."))?;
    let unread_total: i64 = unread_stmt
        .query_row([account_id], |row| row.get(0))
        .map_err(|err| map_db_err(err, "mail_db", "Messages query failed."))?;

    let starred_total: i64 = if caps.cols.has_starred {
        let mut starred_stmt = db
            .prepare_cached(
                "SELECT COUNT(*)
                 FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1
                   AND starred = 1",
            )
            .map_err(|err| map_db_err(err, "mail_db", "Messages query failed."))?;
        starred_stmt
            .query_row([account_id], |row| row.get(0))
            .map_err(|err| map_db_err(err, "mail_db", "Messages query failed."))?
    } else {
        0
    };

    let (snoozed_total, snoozed_inbox_unread_total) = if let Some(ref now) = now_iso {
        let mut snooze_parts = Vec::new();
        caps.push_common_non_junk("m", true, &mut snooze_parts);
        let non_junk_cond = snooze_parts.join(" AND ");
        let inbox_folder_match = if caps.has_folder_well_known {
            "(lower(m.folder_path) = 'inbox' OR EXISTS (SELECT 1 FROM main.folders f WHERE f.account_id COLLATE BINARY = m.account_id AND f.path COLLATE BINARY = m.folder_path AND lower(COALESCE(f.well_known, '')) = 'inbox'))"
        } else {
            "lower(m.folder_path) = 'inbox'"
        };
        let draft_guard = if caps.cols.has_is_draft {
            " AND COALESCE(m.is_draft, 0) = 0"
        } else {
            ""
        };
        let candidate_cte = if caps.cols.has_thread_id {
            "WITH active_snoozes(tid) AS (
                 SELECT DISTINCT thread_id
                 FROM main.snooze
                 WHERE account_id COLLATE BINARY = ?1
                   AND until_iso COLLATE BINARY > ?2
             ),
             snoozed_candidates(id) AS (
                 SELECT id FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1
                   AND thread_id IN (SELECT tid FROM active_snoozes)
                   AND COALESCE(thread_id, '') != ''
                 UNION
                 SELECT id FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1
                   AND id IN (SELECT tid FROM active_snoozes)
                   AND COALESCE(thread_id, '') = ''
             )"
        } else {
            "WITH active_snoozes(tid) AS (
                 SELECT DISTINCT thread_id
                 FROM main.snooze
                 WHERE account_id COLLATE BINARY = ?1
                   AND until_iso COLLATE BINARY > ?2
             ),
             snoozed_candidates(id) AS (
                 SELECT id FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1
                   AND id IN (SELECT tid FROM active_snoozes)
             )"
        };
        let snooze_sql = format!(
            "{candidate_cte}
             SELECT
                 COALESCE(SUM(CASE WHEN {non_junk_cond} THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN m.unread = 1{draft_guard} AND {inbox_folder_match} THEN 1 ELSE 0 END), 0)
             FROM snoozed_candidates c
             JOIN main.messages m ON m.id = c.id AND m.account_id COLLATE BINARY = ?1"
        );
        let mut snooze_stmt = db
            .prepare_cached(&snooze_sql)
            .map_err(|err| map_db_err(err, "mail_db", "Messages query failed."))?;
        snooze_stmt
            .query_row(params![account_id, now], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(|err| map_db_err(err, "mail_db", "Messages query failed."))?
    } else {
        (0, 0)
    };

    Ok((
        (
            unread_total,
            starred_total,
            snoozed_total,
            snoozed_inbox_unread_total,
        ),
        next_snooze_until,
    ))
}

fn virtual_folder_view(
    id: &str,
    name: &str,
    well_known: &str,
    filter_key: &str,
    total_count: i64,
    copy: &str,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "wellKnownName": well_known,
        "type": "virtual",
        "view": { filter_key: true },
        "totalCount": total_count,
        "unreadCount": 0,
        "chip": true,
        "dropCopy": copy,
        "filterCopy": copy,
        "children": [],
    })
}

pub fn handle_list_accounts(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_list_accounts_with_db(&db)
}

pub(crate) fn handle_list_accounts_with_db(db: &Connection) -> Result<Value, Value> {
    let open_caps = open_schema_caps_for_conn(db);
    if !open_caps.has_accounts {
        return Err(error_envelope("mail_db", "Accounts query failed."));
    }
    let has_messages = open_caps.has_messages;
    let caps = mailbox_filter_caps_for_conn(db);
    let mut views = morrow_mail_engine::storage::account_views(db);
    let active_vft_cache = active_virtual_totals_cache_for_conn(db);
    let mut shared_now_iso: Option<String> = None;

    for view in &mut views {
        let Some(obj) = view.as_object_mut() else {
            continue;
        };
        let account_id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let profile = obj
            .get("imapSmtpProfile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("custom")
            .to_owned();
        obj.insert("imapSmtpProfile".into(), json!(profile));
        obj.insert("profile".into(), json!(profile));
        if obj.get("needsReauth").and_then(Value::as_bool) != Some(true) {
            obj.insert("reauthReason".into(), Value::Null);
            obj.insert("reauthDetectedAt".into(), Value::Null);
        }

        let is_gmail = matches!(profile.to_ascii_lowercase().as_str(), "gmail" | "google")
            || obj.get("mailTransport").and_then(Value::as_str) == Some("gmail_api");

        let mut primary = obj
            .get("folders")
            .and_then(|f| f.get("primary"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut more = obj
            .get("folders")
            .and_then(|f| f.get("more"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        for folder in &mut primary {
            normalize_folder_entry(folder, is_gmail);
        }
        for folder in &mut more {
            normalize_folder_entry(folder, is_gmail);
        }

        // Promote Gmail All Mail (wellKnownName == "all") ahead of Inbox in primary.
        let mut all_mail_folders = Vec::new();
        primary.retain_mut(|folder| {
            if folder.get("wellKnownName").and_then(Value::as_str) == Some("all") {
                all_mail_folders.push(folder.clone());
                false
            } else {
                true
            }
        });
        more.retain_mut(|folder| {
            if folder.get("wellKnownName").and_then(Value::as_str) == Some("all") {
                all_mail_folders.push(folder.clone());
                false
            } else {
                true
            }
        });
        if !all_mail_folders.is_empty() {
            all_mail_folders.extend(primary);
            primary = all_mail_folders;
        }

        for folder in &mut primary {
            if let Some(folder_obj) = folder.as_object_mut() {
                folder_obj.insert("chip".into(), json!(true));
            }
        }

        if obj.get("unreadCount").and_then(Value::as_i64).unwrap_or(0) == 0 {
            if let Some(inbox_unread) = primary.iter().chain(more.iter()).find_map(|f| {
                let is_inbox = f.get("wellKnownName").and_then(Value::as_str) == Some("inbox")
                    || f.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.eq_ignore_ascii_case("INBOX"));
                is_inbox
                    .then(|| f.get("unreadCount").and_then(Value::as_i64).unwrap_or(0))
                    .filter(|&count| count > 0)
            }) {
                obj.insert("unreadCount".into(), json!(inbox_unread));
                obj.insert("cachedPrimaryUnreadCount".into(), json!(inbox_unread));
            }
        }

        let (unread_total, starred_total, snoozed_total, snoozed_inbox_unread) = {
            let cached_hit = if let Some(ref cache_arc) = active_vft_cache {
                let needs_now = cache_arc
                    .lock()
                    .ok()
                    .and_then(|guard| {
                        guard
                            .peek_valid_until(&account_id)
                            .map(|until| until.is_some())
                    })
                    .unwrap_or(false);
                if needs_now && shared_now_iso.is_none() {
                    shared_now_iso = Some(query_sqlite_now_iso(db)?);
                }
                cache_arc
                    .lock()
                    .ok()
                    .and_then(|mut guard| guard.get(&account_id, shared_now_iso.as_deref()))
            } else {
                None
            };
            if let Some(totals) = cached_hit {
                totals
            } else {
                let (totals, next_snooze_until) = count_virtual_folder_totals(
                    db,
                    &account_id,
                    caps,
                    has_messages,
                    &mut shared_now_iso,
                )?;
                if let Some(ref cache_arc) = active_vft_cache {
                    if let Ok(mut guard) = cache_arc.lock() {
                        guard.insert(&account_id, totals, next_snooze_until);
                    }
                }
                totals
            }
        };
        if snoozed_inbox_unread > 0 {
            for folder in primary.iter_mut().chain(more.iter_mut()) {
                let is_inbox = folder.get("wellKnownName").and_then(Value::as_str) == Some("inbox")
                    || folder
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.eq_ignore_ascii_case("INBOX"));
                if is_inbox {
                    if let Some(folder_obj) = folder.as_object_mut() {
                        let cur = folder_obj
                            .get("unreadCount")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        folder_obj.insert(
                            "unreadCount".into(),
                            json!((cur - snoozed_inbox_unread).max(0)),
                        );
                    }
                }
            }
            let cur_unread = obj.get("unreadCount").and_then(Value::as_i64).unwrap_or(0);
            let adjusted_unread = (cur_unread - snoozed_inbox_unread).max(0);
            obj.insert("unreadCount".into(), json!(adjusted_unread));
            obj.insert("cachedPrimaryUnreadCount".into(), json!(adjusted_unread));
        }
        let has_starred_folder = primary
            .iter()
            .chain(more.iter())
            .any(|f| f.get("id").and_then(Value::as_str) == Some("__morrow_starred__"));
        let has_unread_folder = primary
            .iter()
            .chain(more.iter())
            .any(|f| f.get("id").and_then(Value::as_str) == Some("__morrow_unread__"));
        let has_snoozed_folder = primary
            .iter()
            .chain(more.iter())
            .any(|f| f.get("id").and_then(Value::as_str) == Some("__morrow_snoozed__"));
        if !has_starred_folder {
            primary.push(virtual_folder_view(
                "__morrow_starred__",
                "Starred",
                "starred",
                "flagged",
                starred_total,
                "Starred is a filter. Use the star control to flag a message.",
            ));
        }
        if !has_unread_folder {
            primary.push(virtual_folder_view(
                "__morrow_unread__",
                "Unread",
                "unread",
                "unread",
                unread_total,
                "Unread is a filter. Mark a message unread instead.",
            ));
        }
        if !has_snoozed_folder {
            primary.push(virtual_folder_view(
                "__morrow_snoozed__",
                "Snoozed",
                "snoozed",
                "snoozed",
                snoozed_total,
                "Snoozed is a filter. Snooze a message or thread from its actions.",
            ));
        }

        obj.insert(
            "folders".into(),
            json!({
                "primary": primary,
                "more": more,
            }),
        );
    }

    Ok(Value::Array(views))
}

fn sqlite_ref_to_json(val: rusqlite::types::ValueRef<'_>) -> Value {
    use rusqlite::types::ValueRef;
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::Array(bytes.iter().map(|b| json!(b)).collect()),
    }
}

/// Read sanitized account rows from `main.accounts` for Spoke crates, supporting both
/// minimal 4-column test fixtures and full 18-column production schemas.
pub fn list_spoke_accounts_with_db(db: &Connection) -> Result<Value, String> {
    let mut stmt = db
        .prepare("SELECT * FROM main.accounts")
        .map_err(|_| "mail_db: Accounts query failed.".to_owned())?;
    let columns: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
    let mut rows = stmt
        .query([])
        .map_err(|_| "mail_db: Accounts query failed.".to_owned())?;
    let mut records: Vec<(i64, String, Value)> = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|_| "mail_db: Accounts query failed.".to_owned())?
    {
        let mut map = serde_json::Map::new();
        for (idx, col) in columns.iter().enumerate() {
            let value = sqlite_ref_to_json(
                row.get_ref(idx)
                    .map_err(|_| "mail_db: Accounts query failed.".to_owned())?,
            );
            map.insert(col.clone(), value);
        }
        let get_or_null = |key: &str| map.get(key).cloned().unwrap_or(Value::Null);
        let non_empty_str_or = |key: &str, default: &str| -> Value {
            match map.get(key).and_then(Value::as_str) {
                Some(s) if !s.is_empty() => Value::String(s.to_owned()),
                _ => Value::String(default.to_owned()),
            }
        };
        let created_at = map.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let id_val = get_or_null("id");
        let sort_id = id_val.as_str().unwrap_or_default().to_owned();
        let entry = json!({
            "id": id_val,
            "email": get_or_null("email"),
            "username": get_or_null("username"),
            "profile": get_or_null("profile"),
            "label": get_or_null("label"),
            "display_name": get_or_null("display_name"),
            "auth_kind": non_empty_str_or("auth_kind", "password"),
            "mail_transport": non_empty_str_or("mail_transport", "imap"),
            "gmail_generation": get_or_null("gmail_generation"),
            "imap_host": get_or_null("imap_host"),
            "imap_port": get_or_null("imap_port"),
            "imap_tls": get_or_null("imap_tls"),
            "smtp_host": get_or_null("smtp_host"),
            "smtp_port": get_or_null("smtp_port"),
            "smtp_tls": get_or_null("smtp_tls"),
            "delimiter": non_empty_str_or("delimiter", "/"),
            "auth_error": get_or_null("auth_error"),
            "created_at": created_at,
        });
        records.push((created_at, sort_id, entry));
    }
    records.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(Value::Array(
        records.into_iter().map(|(_, _, entry)| entry).collect(),
    ))
}

#[allow(dead_code)]
pub fn list_spoke_accounts(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Value, String> {
    let db = open_mail_db(effects, directory).map_err(|envelope| {
        let code = envelope["error"]["code"].as_str().unwrap_or("mail_db");
        let message = envelope["error"]["message"]
            .as_str()
            .unwrap_or("Synthetic database is unavailable.");
        format!("{code}: {message}")
    })?;
    list_spoke_accounts_with_db(&db)
}

pub(crate) fn read_sync_scope_labels_and_synced_at(
    db: &Connection,
    account_id: &str,
    folder_id: &str,
) -> Option<(String, String, Option<i64>)> {
    if !has_table(db, "accounts") {
        return None;
    }
    let has_email = has_column(db, "accounts", "email");
    let has_label = has_column(db, "accounts", "label");
    let has_display = has_column(db, "accounts", "display_name");
    let email_expr = if has_email { "email" } else { "NULL" };
    let label_expr = if has_label { "label" } else { "NULL" };
    let display_expr = if has_display { "display_name" } else { "NULL" };
    let sql = format!(
        "SELECT {email_expr}, {label_expr}, {display_expr} FROM main.accounts WHERE id COLLATE BINARY = ?1 LIMIT 1"
    );
    let (email, label, display): (Option<String>, Option<String>, Option<String>) = db
        .query_row(&sql, [account_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .ok()?;
    let account_label = [label, display, email]
        .into_iter()
        .flatten()
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| account_id.to_owned());

    let mut folder_label = if folder_id.eq_ignore_ascii_case("INBOX") {
        "Inbox".to_owned()
    } else {
        folder_id.to_owned()
    };
    let mut synced_at = None;
    if has_table(db, "folders") {
        let has_name = has_column(db, "folders", "name");
        let has_synced = has_column(db, "folders", "synced_at");
        let has_well = has_column(db, "folders", "well_known");
        let name_expr = if has_name { "name" } else { "NULL" };
        let synced_expr = if has_synced { "synced_at" } else { "NULL" };
        let folder_sql = if has_well && folder_id.eq_ignore_ascii_case("INBOX") {
            format!(
                "SELECT {name_expr}, {synced_expr} FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND (path COLLATE BINARY = ?2 OR well_known = 'inbox') ORDER BY CASE WHEN path COLLATE BINARY = ?2 THEN 0 ELSE 1 END LIMIT 1"
            )
        } else {
            format!(
                "SELECT {name_expr}, {synced_expr} FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2 LIMIT 1"
            )
        };
        if let Ok((fname, f_synced)) =
            db.query_row(&folder_sql, params![account_id, folder_id], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                ))
            })
        {
            if let Some(clean_name) = fname.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
                folder_label = clean_name;
            }
            synced_at = f_synced.filter(|&ts| ts > 0);
        }
    }
    Some((account_label, folder_label, synced_at))
}

pub(crate) fn read_sync_boot_fallback(db: &Connection) -> Option<Value> {
    if !has_table(db, "accounts") {
        return None;
    }
    let has_created = has_column(db, "accounts", "created_at");
    let order = if has_created {
        "ORDER BY created_at ASC, id ASC"
    } else {
        "ORDER BY id ASC"
    };
    let sql = format!("SELECT id FROM main.accounts {order} LIMIT 1");
    let account_id: String = db.query_row(&sql, [], |row| row.get(0)).ok()?;
    let (account_label, folder_label, synced_at) =
        read_sync_scope_labels_and_synced_at(db, &account_id, "INBOX")?;
    let now = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
    Some(json!({
        "accountId": account_id,
        "accountLabel": account_label,
        "folderId": "INBOX",
        "folderLabel": folder_label,
        "state": "done",
        "lastSuccessAt": synced_at,
        "updatedAt": synced_at.unwrap_or(now),
    }))
}

pub(crate) fn read_body_progress_accounts(db: &Connection) -> Vec<(String, bool)> {
    if !has_table(db, "accounts") {
        return Vec::new();
    }
    let has_created = has_column(db, "accounts", "created_at");
    let has_auth_error = has_column(db, "accounts", "auth_error");
    let auth_expr = if has_auth_error { "auth_error" } else { "NULL" };
    let order = if has_created {
        "ORDER BY created_at ASC, id ASC"
    } else {
        "ORDER BY id ASC"
    };
    let sql = format!("SELECT id, {auth_expr} FROM main.accounts {order}");
    let Ok(mut stmt) = db.prepare_cached(&sql) else {
        return Vec::new();
    };
    stmt.query_map([], |row| {
        let id: String = row.get(0)?;
        let auth_err: Option<String> = row.get(1)?;
        let needs_conn = auth_err.as_deref().is_some_and(|s| !s.trim().is_empty());
        Ok((id, needs_conn))
    })
    .ok()
    .into_iter()
    .flatten()
    .filter_map(Result::ok)
    .collect()
}

pub(crate) struct BackgroundBodyCandidateSelection {
    pub(crate) candidates: Vec<String>,
    pub(crate) has_more_eligible: bool,
    pub(crate) earliest_cooldown_until_ms: Option<u64>,
}

fn normalize_well_known_key(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace() && *ch != '-' && *ch != '_')
        .collect()
}

fn is_excluded_body_fill_folder_name(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "trash"
            | "deleted items"
            | "deleted messages"
            | "spam"
            | "junk"
            | "junk email"
            | "junk e-mail"
            | "draft"
            | "drafts"
    )
}

fn is_excluded_body_fill_folder(
    folder_path: &str,
    well_known: Option<&str>,
    provider_id: Option<&str>,
) -> bool {
    let trimmed = folder_path.trim();
    if trimmed.starts_with("__morrow_") || trimmed == "__search__" {
        return true;
    }
    if let Some(wk) = well_known {
        if matches!(
            normalize_well_known_key(wk).as_str(),
            "trash" | "deleteditems" | "junk" | "junkemail" | "spam" | "draft" | "drafts"
        ) {
            return true;
        }
    }
    if let Some(pid) = provider_id {
        if is_excluded_body_fill_folder_name(pid) {
            return true;
        }
        let pid_last = pid.rsplit(['/', '.', '\\']).next().unwrap_or(pid);
        if is_excluded_body_fill_folder_name(pid_last) {
            return true;
        }
    }
    let last_seg = trimmed.rsplit(['/', '.', '\\']).next().unwrap_or(trimmed);
    is_excluded_body_fill_folder_name(last_seg)
}

fn sql_exclude_folder_segments(col_expr: &str) -> String {
    const NAMES: &[&str] = &[
        "trash",
        "deleted items",
        "deleted messages",
        "spam",
        "junk",
        "junk email",
        "junk e-mail",
        "draft",
        "drafts",
    ];
    let mut parts = Vec::with_capacity(NAMES.len());
    for name in NAMES {
        parts.push(format!(
            "(lower(trim({col_expr})) != '{name}' \
              AND lower(trim({col_expr})) NOT LIKE '%/{name}' \
              AND lower(trim({col_expr})) NOT LIKE '%.{name}' \
              AND lower(trim({col_expr})) NOT LIKE '%\\{name}')"
        ));
    }
    parts.join(" AND ")
}

struct BodyFillSqlParts {
    join_sql: String,
    where_sql: String,
    folder_path_expr: &'static str,
    well_known_expr: &'static str,
    provider_id_expr: &'static str,
    has_list_sort_ts: bool,
    has_folders: bool,
    order_inbox_expr: &'static str,
}

impl BodyFillSqlParts {
    fn build(conn: &Connection, include_horizon: bool) -> Option<Self> {
        if !has_table(conn, "messages") || !has_column(conn, "messages", "body_complete") {
            return None;
        }
        let has_folder_path = has_column(conn, "messages", "folder_path");
        let has_is_draft = has_column(conn, "messages", "is_draft");
        let has_draft_pending = has_column(conn, "messages", "draft_pending");
        let has_retry_blocked = has_column(conn, "messages", "body_retry_blocked");
        let has_uid = has_column(conn, "messages", "uid");
        let has_uid_validity = has_column(conn, "messages", "uid_validity");
        let has_gmail_id = has_column(conn, "messages", "gmail_id");
        let has_list_sort_ts = has_column(conn, "messages", "list_sort_ts");

        let has_folders = has_folder_path && has_table(conn, "folders");
        let has_folder_well_known = has_folders && has_column(conn, "folders", "well_known");
        let has_folder_provider_id = has_folders && has_column(conn, "folders", "provider_id");
        let has_gmail_messages = has_gmail_id && has_table(conn, "gmail_messages");

        let mut conds = vec![
            "m.account_id = ?1".to_owned(),
            "m.body_complete = 0".to_owned(),
        ];
        if has_is_draft {
            conds.push("m.is_draft = 0".to_owned());
        }
        if has_draft_pending {
            conds.push("m.draft_pending = 0".to_owned());
        }
        if has_retry_blocked {
            conds.push("m.body_retry_blocked = 0".to_owned());
        }
        match (has_uid, has_gmail_id) {
            (true, true) => conds.push(
                "(COALESCE(m.uid, 0) > 0 OR COALESCE(trim(m.gmail_id), '') != '')".to_owned(),
            ),
            (true, false) => conds.push("COALESCE(m.uid, 0) > 0".to_owned()),
            (false, true) => conds.push("COALESCE(trim(m.gmail_id), '') != ''".to_owned()),
            (false, false) => return None,
        }
        if !has_uid_validity && !has_gmail_id && !has_uid {
            return None;
        }
        if include_horizon && has_list_sort_ts {
            conds.push("m.list_sort_ts >= ?2".to_owned());
        }
        if has_folder_path {
            conds.push("m.folder_path NOT LIKE '__morrow_%'".to_owned());
            conds.push("m.folder_path COLLATE BINARY != '__search__'".to_owned());
            conds.push(sql_exclude_folder_segments("m.folder_path"));
        }
        if has_folder_well_known {
            conds.push(
                "lower(replace(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', ''), ' ', '')) \
                 NOT IN ('trash', 'deleteditems', 'junk', 'junkemail', 'spam', 'draft', 'drafts')"
                    .to_owned(),
            );
        }
        if has_folder_provider_id {
            conds.push(sql_exclude_folder_segments("COALESCE(f.provider_id, '')"));
        }
        if has_gmail_messages {
            let has_trash_or_spam = gmail_has_trash_or_spam_sql();
            conds.push(gmail_short_circuit_filter_for(
                "m",
                &format!(
                    "SELECT 1 FROM main.gmail_messages gm
                     WHERE gm.account_id COLLATE BINARY = m.account_id
                       AND gm.provider_id COLLATE BINARY = m.gmail_id
                       AND json_valid(gm.labels_json)
                       AND json_type(gm.labels_json) = 'array'
                       AND {has_trash_or_spam}"
                ),
            ));
        }

        let join_sql = if has_folders {
            "LEFT JOIN main.folders f ON f.account_id COLLATE BINARY = m.account_id AND f.path COLLATE BINARY = m.folder_path".to_owned()
        } else {
            String::new()
        };
        let order_inbox_expr = match (has_folder_path, has_folder_well_known) {
            (true, true) => {
                "lower(m.folder_path) = 'inbox' OR lower(COALESCE(f.well_known, '')) = 'inbox'"
            }
            (true, false) => "lower(m.folder_path) = 'inbox'",
            (false, true) => "lower(COALESCE(f.well_known, '')) = 'inbox'",
            (false, false) => "0",
        };
        Some(Self {
            join_sql,
            where_sql: conds.join(" AND "),
            folder_path_expr: if has_folder_path {
                "COALESCE(m.folder_path, '')"
            } else {
                "''"
            },
            well_known_expr: if has_folder_well_known {
                "f.well_known"
            } else {
                "NULL"
            },
            provider_id_expr: if has_folder_provider_id {
                "f.provider_id"
            } else {
                "NULL"
            },
            has_list_sort_ts,
            has_folders,
            order_inbox_expr,
        })
    }
}

pub(crate) struct BackgroundBodyCandidateQuery<'a> {
    pub account_id: &'a str,
    pub open_folder: Option<&'a str>,
    pub horizon_days: u64,
    pub horizon_now_ms: i64,
    pub cooldown_now_ms: u64,
    pub cooldown_map: &'a HashMap<String, u64>,
    pub max_batch: usize,
}

pub(crate) fn select_background_body_candidates(
    conn: &Connection,
    query: &BackgroundBodyCandidateQuery<'_>,
) -> BackgroundBodyCandidateSelection {
    let BackgroundBodyCandidateQuery {
        account_id,
        open_folder,
        horizon_days,
        horizon_now_ms,
        cooldown_now_ms,
        cooldown_map,
        max_batch,
    } = *query;
    let empty = BackgroundBodyCandidateSelection {
        candidates: Vec::new(),
        has_more_eligible: false,
        earliest_cooldown_until_ms: None,
    };
    if account_id.is_empty() || max_batch == 0 {
        return empty;
    }
    let use_horizon = horizon_days > 0;
    let Some(parts) = BodyFillSqlParts::build(conn, use_horizon) else {
        return empty;
    };
    let cutoff_ms = if use_horizon && parts.has_list_sort_ts {
        Some(
            horizon_now_ms.saturating_sub(
                i64::try_from(horizon_days)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(86_400_000),
            ),
        )
    } else {
        None
    };

    let open_folder_norm = open_folder
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let open_param_idx = if cutoff_ms.is_some() { 3 } else { 2 };
    let limit_param_idx = open_param_idx + 1;
    let offset_param_idx = open_param_idx + 2;
    let sort_cols = if parts.has_list_sort_ts {
        "m.list_sort_ts DESC, m.id DESC"
    } else {
        "m.id DESC"
    };
    let open_match = if parts.folder_path_expr != "''" {
        format!("(?{open_param_idx} != '' AND m.folder_path COLLATE BINARY = ?{open_param_idx})")
    } else {
        "0".to_owned()
    };
    let sql = format!(
        "SELECT m.id, {fp}, {wk}, {pid}
         FROM main.messages m
         {join}
         WHERE {where_sql}
         ORDER BY
           CASE
             WHEN {open_match} THEN 0
             WHEN {inbox_match} THEN 1
             ELSE 2
           END ASC,
           {sort_cols}
         LIMIT ?{limit_param_idx} OFFSET ?{offset_param_idx}",
        fp = parts.folder_path_expr,
        wk = parts.well_known_expr,
        pid = parts.provider_id_expr,
        join = parts.join_sql,
        where_sql = parts.where_sql,
        inbox_match = parts.order_inbox_expr,
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return empty;
    };

    const PAGE_SIZE: usize = 200;
    const MAX_PAGES: usize = 2;
    let mut candidates = Vec::with_capacity(max_batch);
    let mut has_more_eligible = false;
    let mut earliest_cooldown_until_ms: Option<u64> = None;

    for page in 0..MAX_PAGES {
        let offset = (page * PAGE_SIZE) as i64;
        let mut vals: Vec<rusqlite::types::Value> = vec![account_id.to_owned().into()];
        if let Some(cutoff) = cutoff_ms {
            vals.push(cutoff.into());
        }
        vals.push(open_folder_norm.to_owned().into());
        vals.push((PAGE_SIZE as i64).into());
        vals.push(offset.into());

        let Ok(mapped) = stmt.query_map(params_from_iter(vals), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        }) else {
            break;
        };
        let rows: Vec<(String, String, Option<String>, Option<String>)> =
            mapped.filter_map(Result::ok).collect();
        if rows.is_empty() {
            break;
        }
        let page_full = rows.len() == PAGE_SIZE;
        let mut saw_extra = false;
        for (id, folder_path, well_known, provider_id) in rows {
            if is_excluded_body_fill_folder(
                &folder_path,
                well_known.as_deref(),
                provider_id.as_deref(),
            ) {
                continue;
            }
            if let Some(&until) = cooldown_map.get(&id) {
                if until > cooldown_now_ms {
                    earliest_cooldown_until_ms =
                        Some(earliest_cooldown_until_ms.map_or(until, |cur| cur.min(until)));
                    continue;
                }
            }
            if candidates.len() < max_batch {
                candidates.push(id);
            } else {
                has_more_eligible = true;
                saw_extra = true;
                break;
            }
        }
        if saw_extra || !page_full {
            if page == MAX_PAGES - 1 && page_full && candidates.len() == max_batch {
                has_more_eligible = true;
            }
            break;
        }
        if page == MAX_PAGES - 1 && candidates.len() == max_batch {
            has_more_eligible = true;
        }
    }

    BackgroundBodyCandidateSelection {
        candidates,
        has_more_eligible,
        earliest_cooldown_until_ms,
    }
}

pub(crate) fn has_recent_incomplete_in_folder(
    conn: &Connection,
    account_id: &str,
    folder_id: &str,
    limit: usize,
) -> bool {
    let folder_norm = folder_id.trim();
    if account_id.is_empty()
        || folder_norm.is_empty()
        || limit == 0
        || !has_column(conn, "messages", "folder_path")
    {
        return false;
    }
    let Some(parts) = BodyFillSqlParts::build(conn, false) else {
        return false;
    };
    let sort_cols = if parts.has_list_sort_ts {
        "list_sort_ts DESC, id DESC"
    } else {
        "id DESC"
    };
    let sql = format!(
        "SELECT {fp}, {wk}, {pid}
         FROM (
           SELECT *
           FROM main.messages
           WHERE account_id = ?1
             AND folder_path COLLATE BINARY = ?2
           ORDER BY {sort_cols}
           LIMIT ?3
         ) m
         {join}
         WHERE {where_sql}",
        fp = parts.folder_path_expr,
        wk = parts.well_known_expr,
        pid = parts.provider_id_expr,
        join = parts.join_sql,
        where_sql = parts.where_sql,
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let Ok(mapped) = stmt.query_map(params![account_id, folder_norm, limit_i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return false;
    };
    for (folder_path, well_known, provider_id) in mapped.flatten() {
        if !is_excluded_body_fill_folder(
            &folder_path,
            well_known.as_deref(),
            provider_id.as_deref(),
        ) {
            return true;
        }
    }
    false
}

pub(crate) fn validate_incomplete_body_identity(
    conn: &Connection,
    account_id: &str,
    identity: &BodyIdentity,
) -> bool {
    if account_id.is_empty()
        || identity.id.is_empty()
        || !has_table(conn, "messages")
        || !has_column(conn, "messages", "body_complete")
    {
        return false;
    }
    let has_folder_path = has_column(conn, "messages", "folder_path");
    let has_is_draft = has_column(conn, "messages", "is_draft");
    let has_draft_pending = has_column(conn, "messages", "draft_pending");
    let has_uid = has_column(conn, "messages", "uid");
    let has_uid_validity = has_column(conn, "messages", "uid_validity");
    let has_gmail_id = has_column(conn, "messages", "gmail_id");
    let has_folders = has_folder_path && has_table(conn, "folders");
    let has_wk = has_folders && has_column(conn, "folders", "well_known");
    let has_pid = has_folders && has_column(conn, "folders", "provider_id");

    let join_sql = if has_folders {
        "LEFT JOIN main.folders f ON f.account_id COLLATE BINARY = m.account_id AND f.path COLLATE BINARY = m.folder_path"
    } else {
        ""
    };
    let sql = format!(
        "SELECT COALESCE(m.body_complete, 0), {draft_expr}, {pending_expr}, {fp_expr}, {uid_expr}, {uv_expr}, {gid_expr}, {wk_expr}, {pid_expr}
         FROM main.messages m
         {join_sql}
         WHERE m.id COLLATE BINARY = ?1 AND m.account_id COLLATE BINARY = ?2
         LIMIT 1",
        draft_expr = if has_is_draft { "COALESCE(m.is_draft, 0)" } else { "0" },
        pending_expr = if has_draft_pending { "COALESCE(m.draft_pending, 0)" } else { "0" },
        fp_expr = if has_folder_path { "COALESCE(m.folder_path, '')" } else { "''" },
        uid_expr = if has_uid { "COALESCE(m.uid, 0)" } else { "0" },
        uv_expr = if has_uid_validity { "COALESCE(m.uid_validity, 0)" } else { "0" },
        gid_expr = if has_gmail_id { "m.gmail_id" } else { "NULL" },
        wk_expr = if has_wk { "f.well_known" } else { "NULL" },
        pid_expr = if has_pid { "f.provider_id" } else { "NULL" },
    );
    let Ok(Some(row)) = conn
        .query_row(&sql, params![&identity.id, account_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })
        .optional()
    else {
        return false;
    };
    let (body_complete, is_draft, draft_pending, folder_path, uid, uid_validity, gmail_id, wk, pid) =
        row;
    if body_complete != 0 || is_draft != 0 || draft_pending != 0 {
        return false;
    }
    if has_folder_path
        && (folder_path != identity.folder_path
            || is_excluded_body_fill_folder(&folder_path, wk.as_deref(), pid.as_deref()))
    {
        return false;
    }
    if identity.gmail_id.is_some() && has_gmail_id {
        return gmail_id.as_deref() == identity.gmail_id.as_deref();
    }
    if has_uid && has_uid_validity {
        return uid == identity.uid && uid_validity == identity.uid_validity;
    }
    true
}

pub(crate) fn newest_incomplete_body_target(
    conn: &Connection,
    account_id: &str,
    horizon_days: u64,
    horizon_now_ms: i64,
) -> Option<String> {
    if account_id.is_empty() || !has_table(conn, "accounts") {
        return None;
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1 LIMIT 1",
            [account_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    exists?;

    let use_horizon = horizon_days > 0;
    let parts = BodyFillSqlParts::build(conn, use_horizon)?;
    let cutoff_ms = if use_horizon && parts.has_list_sort_ts {
        Some(
            horizon_now_ms.saturating_sub(
                i64::try_from(horizon_days)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(86_400_000),
            ),
        )
    } else {
        None
    };
    let sort_cols = if parts.has_list_sort_ts {
        "m.list_sort_ts DESC, m.id DESC"
    } else {
        "m.id DESC"
    };
    let sql = format!(
        "SELECT m.id, {fp}, {wk}, {pid}
         FROM main.messages m
         {join}
         WHERE {where_sql}
         ORDER BY {sort_cols}
         LIMIT 50",
        fp = parts.folder_path_expr,
        wk = parts.well_known_expr,
        pid = parts.provider_id_expr,
        join = parts.join_sql,
        where_sql = parts.where_sql,
    );
    let mut vals: Vec<rusqlite::types::Value> = vec![account_id.to_owned().into()];
    if let Some(cutoff) = cutoff_ms {
        vals.push(cutoff.into());
    }
    let mut stmt = conn.prepare(&sql).ok()?;
    let mapped = stmt
        .query_map(params_from_iter(vals), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .ok()?;
    for row in mapped.flatten() {
        let (id, folder_path, well_known, provider_id) = row;
        if !parts.has_folders && is_excluded_body_fill_folder(&folder_path, None, None) {
            continue;
        }
        if is_excluded_body_fill_folder(&folder_path, well_known.as_deref(), provider_id.as_deref())
        {
            continue;
        }
        return Some(id);
    }
    None
}

pub fn handle_list_from_cache(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    let summary_cols = SummaryColumns::detect(&db);
    let has_fts = has_table(&db, "message_fts");
    let has_fts_doc = has_table(&db, "message_fts_doc");
    let has_fts_meta = has_table(&db, "message_fts_meta");
    let mut cache = CachedDb {
        conn: db,
        fingerprint: FileFingerprint::empty(),
        data_version: 0,
        schema_version: 0,
        opened_epoch: 0,
        count_cache: Vec::new(),
        virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
        attachment_meta_cache: None,
        summary_cols,
        mailbox_filter_caps: None,
        open_schema_caps: None,
        db_identity: None,
        has_fts,
        has_fts_doc,
        has_fts_meta,
        fts_doc_complete: None,
        fts_cjk_substrings_ready: None,
    };
    handle_list_from_cache_with_db(&mut cache, payload)
}

fn prefix_upper(term: &str) -> String {
    for (index, ch) in term.char_indices().rev() {
        if (ch as u32) < 0x10fffd {
            let mut upper = term[..index].to_owned();
            upper.push(char::from_u32(ch as u32 + 1).unwrap_or(char::REPLACEMENT_CHARACTER));
            return upper;
        }
    }
    format!("{term}\u{10fffd}")
}

fn gmail_lacks_label_sql(label_expr: &str) -> String {
    format!(
        "((instr(gm.labels_json, char(92)) > 0 \
          OR instr(gm.labels_json, '{{') > 0 \
          OR instr(substr(gm.labels_json, 2), '[') > 0 \
          OR instr(gm.labels_json, '\"' || {label_expr} || '\"') = 0) \
         AND NOT EXISTS (SELECT 1 FROM json_each(gm.labels_json) jl WHERE jl.value = {label_expr}))"
    )
}

fn gmail_has_trash_or_spam_sql() -> &'static str {
    "((instr(gm.labels_json, 'TRASH') > 0 \
       OR instr(gm.labels_json, 'SPAM') > 0 \
       OR instr(gm.labels_json, char(92)) > 0) \
      AND EXISTS (SELECT 1 FROM json_each(gm.labels_json) jl WHERE jl.value IN ('TRASH', 'SPAM')))"
}

fn gmail_short_circuit_filter_for(msg_alias: &str, subquery_body: &str) -> String {
    format!(
        "(CASE WHEN {msg_alias}.gmail_id IS NOT NULL AND {msg_alias}.gmail_id != '' THEN NOT EXISTS ({subquery_body}) ELSE 1 END)"
    )
}

fn gmail_short_circuit_filter_sql(subquery_body: &str) -> String {
    gmail_short_circuit_filter_for("messages", subquery_body)
}

pub(crate) fn handle_list_from_cache_with_db(
    cached: &mut CachedDb,
    payload: &Value,
) -> Result<Value, Value> {
    handle_list_from_cache_with_db_and_dirty(cached, payload, &[])
}

fn resolve_extra_sender_filter_ids(
    cached: &CachedDb,
    cols: &SummaryColumns,
    raw_filter: &str,
    folded_needle: &str,
    dirty_fts_ids: &[String],
) -> Result<Vec<String>, Value> {
    if !cols.has_from_display_name && !cols.has_from_address {
        return Ok(Vec::new());
    }
    let mut candidate_set: HashSet<String> = HashSet::new();
    let mut candidate_ids: Vec<String> = Vec::new();
    let mut push_candidate = |id: String| {
        if candidate_set.insert(id.clone()) {
            candidate_ids.push(id);
        }
    };

    let mut probed_fts = false;
    if cached.has_fts {
        let tokens = inspect_terms(raw_filter).tokens;
        if !tokens.is_empty() {
            let mut best: Option<(i64, String, String)> = None;
            let probe_sql = "SELECT COUNT(*) FROM (
                SELECT 1 FROM main.message_fts
                WHERE term >= ?1 AND term < ?2
                LIMIT 16385
            )";
            for tok in tokens.iter().take(8) {
                let hi = prefix_upper(tok);
                let cnt: i64 = cached
                    .conn
                    .prepare_cached(probe_sql)
                    .map_err(|err| map_db_err(err, "mail_db", "Sender FTS probe failed."))?
                    .query_row(params![tok, hi], |row| row.get(0))
                    .map_err(|err| map_db_err(err, "mail_db", "Sender FTS probe failed."))?;
                if best.as_ref().is_none_or(|(min_c, _, _)| cnt < *min_c) {
                    best = Some((cnt, tok.clone(), hi));
                }
                if cnt == 0 {
                    break;
                }
            }
            if let Some((min_count, best_tok, best_hi)) = best {
                if min_count == 0 {
                    probed_fts = true;
                } else if min_count <= SENDER_FTS_PROBE_LIMIT {
                    let mut stmt = cached
                        .conn
                        .prepare_cached(
                            "SELECT DISTINCT message_id FROM main.message_fts
                             WHERE field = 'sender' AND term >= ?1 AND term < ?2",
                        )
                        .map_err(|err| map_db_err(err, "mail_db", "Sender FTS lookup failed."))?;
                    let mut rows = stmt
                        .query(params![best_tok, best_hi])
                        .map_err(|err| map_db_err(err, "mail_db", "Sender FTS lookup failed."))?;
                    while let Some(row) = rows
                        .next()
                        .map_err(|err| map_db_err(err, "mail_db", "Sender FTS lookup failed."))?
                    {
                        let id: String = row.get(0).map_err(|err| {
                            map_db_err(err, "mail_db", "Sender FTS lookup failed.")
                        })?;
                        push_candidate(id);
                    }
                    probed_fts = true;
                }
            }
        }
    }

    if !probed_fts && cols.has_is_draft {
        let mut stmt = cached
            .conn
            .prepare_cached("SELECT id FROM main.messages WHERE is_draft = 1")
            .map_err(|err| map_db_err(err, "mail_db", "Draft sender scan failed."))?;
        let mut rows = stmt
            .query([])
            .map_err(|err| map_db_err(err, "mail_db", "Draft sender scan failed."))?;
        while let Some(row) = rows
            .next()
            .map_err(|err| map_db_err(err, "mail_db", "Draft sender scan failed."))?
        {
            let id: String = row
                .get(0)
                .map_err(|err| map_db_err(err, "mail_db", "Draft sender scan failed."))?;
            push_candidate(id);
        }
    }

    for id in dirty_fts_ids {
        push_candidate(id.clone());
    }

    if candidate_ids.is_empty() {
        return Ok(Vec::new());
    }

    let from_address_expr = if cols.has_from_address {
        "from_address"
    } else {
        "NULL"
    };
    let from_display_name_expr = if cols.has_from_display_name {
        "from_display_name"
    } else {
        "NULL"
    };
    let mut extra_ids: Vec<String> = Vec::new();
    for chunk in candidate_ids.chunks(500) {
        let placeholders = (1..=chunk.len())
            .map(|idx| format!("?{idx}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id, COALESCE(from_addr, ''), {from_address_expr}, {from_display_name_expr}
             FROM main.messages
             WHERE id COLLATE BINARY IN ({placeholders})"
        );
        let mut stmt = cached
            .conn
            .prepare(&sql)
            .map_err(|err| map_db_err(err, "mail_db", "Sender verification failed."))?;
        let mut rows = stmt
            .query(params_from_iter(chunk.iter()))
            .map_err(|err| map_db_err(err, "mail_db", "Sender verification failed."))?;
        while let Some(row) = rows
            .next()
            .map_err(|err| map_db_err(err, "mail_db", "Sender verification failed."))?
        {
            let id: String = row
                .get(0)
                .map_err(|err| map_db_err(err, "mail_db", "Sender verification failed."))?;
            let from_addr: String = row
                .get(1)
                .map_err(|err| map_db_err(err, "mail_db", "Sender verification failed."))?;
            let from_address: Option<String> = row
                .get(2)
                .map_err(|err| map_db_err(err, "mail_db", "Sender verification failed."))?;
            let from_display_name: Option<String> = row
                .get(3)
                .map_err(|err| map_db_err(err, "mail_db", "Sender verification failed."))?;
            let preview = sender_preview(from_addr.clone(), from_address, from_display_name);
            if !literal_contains_folded(&from_addr, folded_needle)
                && literal_contains_folded(&preview, folded_needle)
            {
                extra_ids.push(id);
            }
        }
    }
    Ok(extra_ids)
}

pub(crate) fn build_primary_union_phase1_sql(
    pairs: &[(String, String)],
    extra_where_sql: &str,
    base_bindings: &[rusqlite::types::Value],
    order_col: &str,
    direction: &str,
    limit_offset: Option<(i64, i64)>,
) -> (String, Vec<rusqlite::types::Value>) {
    build_primary_union_phase1_sql_with_unread(
        pairs,
        extra_where_sql,
        base_bindings,
        order_col,
        direction,
        limit_offset,
        false,
    )
}

fn build_primary_union_phase1_sql_with_unread(
    pairs: &[(String, String)],
    extra_where_sql: &str,
    base_bindings: &[rusqlite::types::Value],
    order_col: &str,
    direction: &str,
    limit_offset: Option<(i64, i64)>,
    include_unread: bool,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut union_bindings = Vec::with_capacity(
        base_bindings.len() + pairs.len() * 2 + usize::from(limit_offset.is_some()) * 2,
    );
    union_bindings.extend_from_slice(base_bindings);
    let is_date_sort = order_col == "list_sort_ts";
    let unread_col = if include_unread { ", unread" } else { "" };
    let mut branches = Vec::with_capacity(pairs.len());
    for (acct, path) in pairs {
        union_bindings.push(acct.clone().into());
        let pa = format!("?{}", union_bindings.len());
        union_bindings.push(path.clone().into());
        let pp = format!("?{}", union_bindings.len());
        let branch_where = if extra_where_sql.is_empty() {
            format!("account_id COLLATE BINARY = {pa} AND folder_path COLLATE BINARY = {pp}")
        } else {
            format!(
                "account_id COLLATE BINARY = {pa} AND folder_path COLLATE BINARY = {pp} AND {extra_where_sql}"
            )
        };
        if is_date_sort {
            branches.push(format!(
                "SELECT id{unread_col}, list_sort_ts FROM main.messages WHERE {branch_where}"
            ));
        } else {
            branches.push(format!(
                "SELECT id{unread_col}, {order_col} AS sort_key, list_sort_ts FROM main.messages WHERE {branch_where}"
            ));
        }
    }
    let mut sql = branches.join(" UNION ALL ");
    if is_date_sort {
        let _ = write!(
            sql,
            " ORDER BY list_sort_ts {direction}, id COLLATE BINARY {direction}"
        );
    } else {
        let _ = write!(
            sql,
            " ORDER BY sort_key COLLATE NOCASE {direction}, id COLLATE BINARY {direction}"
        );
    }
    if let Some((limit, offset)) = limit_offset {
        union_bindings.push(limit.into());
        let pl = format!("?{}", union_bindings.len());
        union_bindings.push(offset.into());
        let po = format!("?{}", union_bindings.len());
        let _ = write!(sql, " LIMIT {pl} OFFSET {po}");
    }
    (sql, union_bindings)
}

pub(crate) fn build_primary_union_count_sql(
    pairs: &[(String, String)],
    extra_where_sql: &str,
    base_bindings: &[rusqlite::types::Value],
) -> (String, Vec<rusqlite::types::Value>) {
    let mut union_bindings = Vec::with_capacity(base_bindings.len() + pairs.len() * 2);
    union_bindings.extend_from_slice(base_bindings);
    let mut terms = Vec::with_capacity(pairs.len());
    for (acct, path) in pairs {
        union_bindings.push(acct.clone().into());
        let pa = format!("?{}", union_bindings.len());
        union_bindings.push(path.clone().into());
        let pp = format!("?{}", union_bindings.len());
        let branch_where = if extra_where_sql.is_empty() {
            format!("account_id COLLATE BINARY = {pa} AND folder_path COLLATE BINARY = {pp}")
        } else {
            format!(
                "account_id COLLATE BINARY = {pa} AND folder_path COLLATE BINARY = {pp} AND {extra_where_sql}"
            )
        };
        terms.push(format!(
            "(SELECT COUNT(*) FROM main.messages WHERE {branch_where})"
        ));
    }
    (format!("SELECT {}", terms.join(" + ")), union_bindings)
}

pub(crate) fn handle_list_from_cache_with_db_and_dirty(
    cached: &mut CachedDb,
    payload: &Value,
    dirty_fts_ids: &[String],
) -> Result<Value, Value> {
    if payload.get("inboxAttachmentReview").is_some() || payload.get("strictLocal").is_some() {
        return handle_inbox_attachment_review(&cached.conn, payload);
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MailboxRef {
        account_id: String,
        path: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ExactRecipientQuery {
        address: Option<String>,
        field: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ListQuery {
        account_id: Option<String>,
        folder_id: Option<String>,
        folder_key: Option<String>,
        mailboxes: Option<Vec<MailboxRef>>,
        aggregate_view: Option<String>,
        #[serde(default = "default_list_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
        sort_by: Option<String>,
        sort_direction: Option<String>,
        filter_unread: Option<bool>,
        filter_to_me: Option<bool>,
        filter_attachments: Option<bool>,
        #[serde(default, alias = "attachment_kind")]
        attachment_kind: Option<String>,
        list_filter: Option<String>,
        exact_recipient: Option<ExactRecipientQuery>,
        exact_sender: Option<String>,
        retain_ids: Option<Vec<String>>,
        known_total: Option<i64>,
        reveal_id: Option<String>,
        find_next_unread_after_offset: Option<u32>,
    }
    fn default_list_limit() -> u32 {
        200
    }

    let query = ListQuery::deserialize(payload)
        .map_err(|_| error_envelope("invalid_list", "Invalid cached mail list request."))?;
    if !(1..=2000).contains(&query.limit) {
        return Err(error_envelope(
            "invalid_list",
            "Invalid cached mail page limit.",
        ));
    }

    let cols = cached.summary_cols;
    // Phase 1 MUST ONLY read record-head columns (col < 20) — never from_display_name / body columns.
    let order_col = match query.sort_by.as_deref() {
        Some("sender") => "COALESCE(NULLIF(from_addr, ''), '') COLLATE NOCASE",
        Some("subject") => "COALESCE(subject, '') COLLATE NOCASE",
        Some("recipient") if cols.has_to_json => {
            "COALESCE(morrow_first_draft_to(to_json), '') COLLATE NOCASE"
        }
        Some("recipient") => "''",
        _ => "list_sort_ts",
    };
    let direction = if query.sort_direction.as_deref() == Some("asc") {
        "ASC"
    } else {
        "DESC"
    };

    let retain_id = query
        .retain_ids
        .as_ref()
        .and_then(|ids| ids.first())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.len() <= 200);
    let filter_unread = query.filter_unread == Some(true);
    let filter_to_me = query.filter_to_me == Some(true);
    let filter_attachments = query.filter_attachments == Some(true);
    let attachment_kind = parse_attachment_kind(query.attachment_kind.as_deref())
        .map_err(|msg| error_envelope("invalid_list", msg))?;
    let list_filter_raw = query
        .list_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let exact_sender_raw = query
        .exact_sender
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let reveal_id = query
        .reveal_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let find_next_unread_after = if reveal_id.is_none() {
        query.find_next_unread_after_offset
    } else {
        None
    };

    let mut where_parts: Vec<String> = Vec::new();
    let mut bindings: Vec<rusqlite::types::Value> = Vec::new();
    let push_param =
        |bindings: &mut Vec<rusqlite::types::Value>, val: rusqlite::types::Value| -> String {
            bindings.push(val);
            format!("?{}", bindings.len())
        };

    let mut is_drafts_scope = false;
    let mut folder_initial_sync_done = true;
    let mut primary_union_pairs: Option<Vec<(String, String)>> = None;
    let count_scope: ListCountScope;
    let caps = cached
        .mailbox_filter_caps
        .unwrap_or_else(|| MailboxFilterCaps::detect(&cached.conn, cols));
    let has_gmail_messages = caps.has_gmail_messages;
    let has_folder_provider_id = caps.has_folder_provider_id;
    let mut is_snooze_sensitive_scope = false;

    let filter_key = format!(
        "u={};tm={};att={};ak={};lf={};er={}:{};es={};ret={}",
        u8::from(filter_unread),
        u8::from(filter_to_me),
        u8::from(filter_attachments),
        attachment_kind
            .map(AttachmentKindFilter::as_key)
            .unwrap_or(""),
        list_filter_raw.as_deref().unwrap_or(""),
        query
            .exact_recipient
            .as_ref()
            .and_then(|e| e.field.as_deref())
            .unwrap_or(""),
        query
            .exact_recipient
            .as_ref()
            .and_then(|e| e.address.as_deref())
            .unwrap_or(""),
        exact_sender_raw.as_deref().unwrap_or(""),
        retain_id.as_deref().unwrap_or(""),
    );

    if let Some(view) = query.aggregate_view.as_deref().filter(|s| !s.is_empty()) {
        match view {
            "starred" => {
                if cols.has_starred {
                    where_parts.push(
                        "starred = 1 AND EXISTS (SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = messages.account_id)"
                            .to_owned(),
                    );
                } else {
                    where_parts.push("0 = 1".to_owned());
                }
            }
            "unread" => {
                is_snooze_sensitive_scope = true;
                let unread_exclusions = caps.unread_exclusions_sql("messages");
                if let Some(ref rid) = retain_id {
                    let p = push_param(&mut bindings, rid.clone().into());
                    where_parts.push(format!(
                        "(unread = 1 OR id COLLATE BINARY = {p}) AND EXISTS (SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = messages.account_id) AND {unread_exclusions}"
                    ));
                } else {
                    where_parts.push(format!(
                        "unread = 1 AND EXISTS (SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = messages.account_id) AND {unread_exclusions}"
                    ));
                }
            }
            "snoozed" => {
                is_snooze_sensitive_scope = true;
                let snoozed_inc = caps.snoozed_inclusion_sql("messages");
                where_parts.push(format!(
                    "{snoozed_inc} AND EXISTS (SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = messages.account_id)"
                ));
            }
            "sent" => {
                where_parts.push(
                    "EXISTS (SELECT 1 FROM main.folders f WHERE f.account_id COLLATE BINARY = messages.account_id AND f.path COLLATE BINARY = messages.folder_path AND lower(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', '')) IN ('sentitems', 'sent'))"
                        .to_owned(),
                );
            }
            "drafts" => {
                is_drafts_scope = true;
                let draft_folders: Vec<(String, String)> = if caps.has_folder_well_known {
                    cached
                        .conn
                        .prepare_cached(
                            "SELECT account_id, path
                             FROM main.folders
                             WHERE lower(replace(replace(COALESCE(well_known, ''), '-', ''), '_', '')) = 'drafts'",
                        )
                        .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                        .query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })
                        .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                } else {
                    Vec::new()
                };
                if draft_folders.len() <= 32 {
                    let mut branches = Vec::with_capacity(draft_folders.len() + 1);
                    if cols.has_is_draft {
                        branches.push("is_draft = 1".to_owned());
                    }
                    for (acct, path) in &draft_folders {
                        let pa = push_param(&mut bindings, acct.clone().into());
                        let pp = push_param(&mut bindings, path.clone().into());
                        branches.push(format!(
                            "(account_id COLLATE BINARY = {pa} AND folder_path COLLATE BINARY = {pp})"
                        ));
                    }
                    if branches.is_empty() {
                        where_parts.push("0 = 1".to_owned());
                    } else if cols.has_is_draft {
                        where_parts.push(format!(
                            "({}) AND EXISTS (SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = messages.account_id)",
                            branches.join(" OR ")
                        ));
                    } else {
                        where_parts.push(format!("({})", branches.join(" OR ")));
                    }
                } else if cols.has_is_draft {
                    where_parts.push(
                        "(is_draft = 1 OR EXISTS (SELECT 1 FROM main.folders f WHERE f.account_id COLLATE BINARY = messages.account_id AND f.path COLLATE BINARY = messages.folder_path AND lower(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', '')) = 'drafts')) AND EXISTS (SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = messages.account_id)"
                            .to_owned(),
                    );
                } else {
                    where_parts.push(
                        "EXISTS (SELECT 1 FROM main.folders f WHERE f.account_id COLLATE BINARY = messages.account_id AND f.path COLLATE BINARY = messages.folder_path AND lower(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', '')) = 'drafts')"
                            .to_owned(),
                    );
                }
            }
            _ => {
                return Err(error_envelope(
                    "invalid_list",
                    "Invalid cached mail aggregate view.",
                ));
            }
        }
        count_scope = ListCountScope::Aggregate {
            view: view.to_owned(),
            filter_key,
        };
    } else if query.folder_key.as_deref() == Some("primary") {
        let raw_pairs: Vec<(String, String)> = match query.mailboxes {
            Some(boxes) => boxes
                .into_iter()
                .filter(|b| !b.account_id.is_empty() && !b.path.is_empty())
                .map(|b| (b.account_id, b.path))
                .collect(),
            None => cached
                .conn
                .prepare_cached(
                    "SELECT account_id, path FROM main.folders WHERE well_known = 'inbox'",
                )
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?,
        };
        let mut seen_pairs: HashSet<(String, String)> = HashSet::with_capacity(raw_pairs.len());
        let mut pairs: Vec<(String, String)> = Vec::with_capacity(raw_pairs.len());
        for pair in raw_pairs {
            if seen_pairs.insert(pair.clone()) {
                pairs.push(pair);
            }
        }
        if pairs.is_empty() {
            return Ok(
                json!({ "emails": [], "total": 0, "initialSyncDone": true, "hasMoreInCache": false }),
            );
        }
        folder_initial_sync_done = pairs.iter().all(|(a, p)| {
            morrow_mail_engine::storage::is_folder_initial_sync_done(&cached.conn, a, p)
        });
        let boxes_json = json!(pairs
            .iter()
            .map(|(a, p)| json!({ "a": a, "p": p }))
            .collect::<Vec<_>>())
        .to_string();
        if pairs.len() == 1 {
            let (acct, path) = &pairs[0];
            let pa = push_param(&mut bindings, acct.clone().into());
            let pp = push_param(&mut bindings, path.clone().into());
            where_parts.push(format!(
                "account_id COLLATE BINARY = {pa} AND folder_path COLLATE BINARY = {pp}"
            ));
        } else if pairs.len() <= 32 {
            primary_union_pairs = Some(pairs);
        } else {
            let pj = push_param(&mut bindings, boxes_json.clone().into());
            where_parts.push(format!(
                "EXISTS (SELECT 1 FROM json_each({pj}) j WHERE json_extract(j.value, '$.a') = account_id COLLATE BINARY AND json_extract(j.value, '$.p') = folder_path COLLATE BINARY)"
            ));
        }
        if filter_unread {
            if let Some(ref rid) = retain_id {
                let pr = push_param(&mut bindings, rid.clone().into());
                where_parts.push(format!("(unread = 1 OR id COLLATE BINARY = {pr})"));
            } else {
                where_parts.push("unread = 1".to_owned());
            }
        }
        if has_gmail_messages && has_folder_provider_id {
            let lacks_inbox = gmail_lacks_label_sql("'INBOX'");
            let has_trash_or_spam = gmail_has_trash_or_spam_sql();
            where_parts.push(gmail_short_circuit_filter_sql(&format!(
                "SELECT 1 FROM main.folders f
                 JOIN main.gmail_messages gm
                   ON gm.account_id COLLATE BINARY = messages.account_id
                  AND gm.provider_id COLLATE BINARY = messages.gmail_id
                 WHERE f.account_id COLLATE BINARY = messages.account_id
                   AND f.path COLLATE BINARY = messages.folder_path
                   AND f.provider_id COLLATE BINARY = 'INBOX'
                   AND json_valid(gm.labels_json)
                   AND json_type(gm.labels_json) = 'array'
                   AND ({lacks_inbox} OR {has_trash_or_spam})"
            )));
        }
        is_snooze_sensitive_scope = true;
        if caps.has_snooze {
            where_parts.push(format!(
                "NOT {}",
                active_snooze_sql("messages", cols.has_thread_id)
            ));
        }
        count_scope = ListCountScope::Primary {
            boxes_json,
            filter_key,
        };
    } else {
        let account_id = query
            .account_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error_envelope("unknown_folder", "Unknown synthetic mailbox"))?;
        let folder_id = query
            .folder_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error_envelope("unknown_folder", "Unknown synthetic folder"))?;

        if folder_id == "__morrow_unread__"
            || folder_id == "__morrow_starred__"
            || folder_id == "__morrow_snoozed__"
        {
            let acct_exists: bool = cached
                .conn
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)",
                )
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                .query_row([account_id], |row| row.get(0))
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?;
            if !acct_exists {
                return Err(error_envelope("unknown_folder", "Unknown synthetic folder"));
            }
            let pa = push_param(&mut bindings, account_id.to_owned().into());
            where_parts.push(format!("account_id COLLATE BINARY = {pa}"));
            if folder_id == "__morrow_unread__" {
                is_snooze_sensitive_scope = true;
                where_parts.push(caps.unread_exclusions_sql("messages"));
                if let Some(ref rid) = retain_id {
                    let pr = push_param(&mut bindings, rid.clone().into());
                    where_parts.push(format!("(unread = 1 OR id COLLATE BINARY = {pr})"));
                } else {
                    where_parts.push("unread = 1".to_owned());
                }
            } else if folder_id == "__morrow_snoozed__" {
                is_snooze_sensitive_scope = true;
                where_parts.push(caps.snoozed_inclusion_sql("messages"));
                if filter_unread {
                    where_parts.push("unread = 1".to_owned());
                }
            } else if cols.has_starred {
                where_parts.push("starred = 1".to_owned());
            } else {
                where_parts.push("0 = 1".to_owned());
            }
        } else {
            let folder_sql = if has_folder_provider_id {
                "SELECT well_known, provider_id FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2 LIMIT 1"
            } else {
                "SELECT well_known, NULL AS provider_id FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2 LIMIT 1"
            };
            let folder_meta: Option<(Option<String>, Option<String>)> = cached
                .conn
                .prepare_cached(folder_sql)
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                .query_row(params![account_id, folder_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?;
            let Some((well_known, provider_id)) = folder_meta else {
                return Err(error_envelope("unknown_folder", "Unknown synthetic folder"));
            };
            is_drafts_scope = well_known
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case("drafts"));
            let is_inbox_folder = well_known
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case("inbox"))
                || folder_id.eq_ignore_ascii_case("INBOX");
            if is_inbox_folder {
                is_snooze_sensitive_scope = true;
                if caps.has_snooze {
                    where_parts.push(format!(
                        "NOT {}",
                        active_snooze_sql("messages", cols.has_thread_id)
                    ));
                }
            }
            folder_initial_sync_done = morrow_mail_engine::storage::is_folder_initial_sync_done(
                &cached.conn,
                account_id,
                folder_id,
            );
            let pa = push_param(&mut bindings, account_id.to_owned().into());
            let pf = push_param(&mut bindings, folder_id.to_owned().into());
            where_parts.push(format!(
                "account_id COLLATE BINARY = {pa} AND folder_path COLLATE BINARY = {pf}"
            ));
            if has_gmail_messages {
                if let Some(pid) = provider_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let is_all_mail =
                        well_known.as_deref() == Some("all") || pid == "__gmail_all__";
                    if is_all_mail {
                        let has_trash_or_spam = gmail_has_trash_or_spam_sql();
                        where_parts.push(gmail_short_circuit_filter_sql(&format!(
                            "SELECT 1 FROM main.gmail_messages gm
                             WHERE gm.account_id COLLATE BINARY = messages.account_id
                               AND gm.provider_id COLLATE BINARY = messages.gmail_id
                               AND json_valid(gm.labels_json)
                               AND json_type(gm.labels_json) = 'array'
                               AND {has_trash_or_spam}"
                        )));
                    } else if pid == "TRASH" || pid == "SPAM" {
                        let plid = push_param(&mut bindings, pid.to_owned().into());
                        let lacks_label = gmail_lacks_label_sql(&plid);
                        where_parts.push(gmail_short_circuit_filter_sql(&format!(
                            "SELECT 1 FROM main.gmail_messages gm
                             WHERE gm.account_id COLLATE BINARY = messages.account_id
                               AND gm.provider_id COLLATE BINARY = messages.gmail_id
                               AND json_valid(gm.labels_json)
                               AND json_type(gm.labels_json) = 'array'
                               AND {lacks_label}"
                        )));
                    } else {
                        let plid = push_param(&mut bindings, pid.to_owned().into());
                        let lacks_label = gmail_lacks_label_sql(&plid);
                        let has_trash_or_spam = gmail_has_trash_or_spam_sql();
                        where_parts.push(gmail_short_circuit_filter_sql(&format!(
                            "SELECT 1 FROM main.gmail_messages gm
                             WHERE gm.account_id COLLATE BINARY = messages.account_id
                               AND gm.provider_id COLLATE BINARY = messages.gmail_id
                               AND json_valid(gm.labels_json)
                               AND json_type(gm.labels_json) = 'array'
                               AND ({lacks_label} OR {has_trash_or_spam})"
                        )));
                    }
                }
            }
            if filter_unread {
                if let Some(ref rid) = retain_id {
                    let pr = push_param(&mut bindings, rid.clone().into());
                    where_parts.push(format!("(unread = 1 OR id COLLATE BINARY = {pr})"));
                } else {
                    where_parts.push("unread = 1".to_owned());
                }
            }
        }
        count_scope = ListCountScope::Folder {
            account_id: account_id.to_owned(),
            folder_id: folder_id.to_owned(),
            filter_key,
        };
    }

    let is_draft_expr = if cols.has_is_draft { "is_draft" } else { "0" };

    if let Some(kind) = attachment_kind {
        if cols.has_attachments_json {
            let pk = push_param(&mut bindings, kind.as_key().to_owned().into());
            let kind_case = format!(
                "CASE morrow_att_cache_has_kind(id, {pk}) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_has_kind(id, {is_draft_expr}, attachments_json, {pk}) END = 1"
            );
            if cols.has_has_attachments {
                if kind == AttachmentKindFilter::All {
                    let inline_case = format!(
                        "CASE morrow_att_cache_not_only_inline(id) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_not_only_inline(id, {is_draft_expr}, attachments_json) END = 1"
                    );
                    where_parts.push(format!(
                        "has_attachments = 1 AND ({inline_case} OR {kind_case})"
                    ));
                } else {
                    where_parts.push(format!("has_attachments = 1 AND {kind_case}"));
                }
            } else {
                where_parts.push(kind_case);
            }
        } else {
            where_parts.push("0 = 1".to_owned());
        }
    } else if filter_attachments {
        if cols.has_has_attachments {
            if cols.has_attachments_json {
                where_parts.push(format!(
                    "has_attachments = 1 AND CASE morrow_att_cache_not_only_inline(id) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_not_only_inline(id, {is_draft_expr}, attachments_json) END = 1"
                ));
            } else {
                where_parts.push("has_attachments = 1".to_owned());
            }
        } else {
            where_parts.push("0 = 1".to_owned());
        }
    }

    if filter_to_me {
        if cols.has_to_json {
            where_parts.push(
                "EXISTS (SELECT 1 FROM main.accounts own WHERE own.id COLLATE BINARY = messages.account_id AND morrow_to_me(to_json, own.email) = 1)"
                    .to_owned(),
            );
        } else {
            where_parts.push("0 = 1".to_owned());
        }
    }

    if let Some(exact) = query.exact_recipient.as_ref() {
        let raw_addr = exact.address.as_deref().unwrap_or_default().trim();
        if !raw_addr.is_empty() {
            let target = bare_address(raw_addr);
            if target.is_empty() {
                where_parts.push("0 = 1".to_owned());
            } else {
                match exact.field.as_deref().unwrap_or("either") {
                    "to" => {
                        if cols.has_to_json {
                            let pt = push_param(&mut bindings, target.into());
                            where_parts.push(format!("morrow_has_recipient(to_json, {pt}) = 1"));
                        } else {
                            where_parts.push("0 = 1".to_owned());
                        }
                    }
                    "cc" => {
                        if cols.has_cc_json {
                            let pc = push_param(&mut bindings, target.into());
                            where_parts.push(format!("morrow_has_recipient(cc_json, {pc}) = 1"));
                        } else {
                            where_parts.push("0 = 1".to_owned());
                        }
                    }
                    "either" => match (cols.has_to_json, cols.has_cc_json) {
                        (true, true) => {
                            let pt = push_param(&mut bindings, target.clone().into());
                            let pc = push_param(&mut bindings, target.into());
                            where_parts.push(format!(
                                "(morrow_has_recipient(to_json, {pt}) = 1 OR morrow_has_recipient(cc_json, {pc}) = 1)"
                            ));
                        }
                        (true, false) => {
                            let pt = push_param(&mut bindings, target.into());
                            where_parts.push(format!("morrow_has_recipient(to_json, {pt}) = 1"));
                        }
                        (false, true) => {
                            let pc = push_param(&mut bindings, target.into());
                            where_parts.push(format!("morrow_has_recipient(cc_json, {pc}) = 1"));
                        }
                        (false, false) => {
                            where_parts.push("0 = 1".to_owned());
                        }
                    },
                    _ => {
                        return Err(error_envelope(
                            "invalid_list",
                            "Invalid recipient filter field.",
                        ));
                    }
                }
            }
        }
    }

    if let Some(raw_sender) = exact_sender_raw.as_deref() {
        let target = bare_address(raw_sender);
        if target.is_empty() {
            where_parts.push("0 = 1".to_owned());
        } else {
            if cached.has_fts && cached.check_fts_doc_complete() {
                let tokens = inspect_terms(&target).tokens;
                if tokens.len() == 1 {
                    let pt = push_param(&mut bindings, tokens[0].clone().into());
                    where_parts.push(format!(
                        "id IN (SELECT message_id FROM main.message_fts WHERE field = 'sender' AND term = {pt})"
                    ));
                } else if !tokens.is_empty() {
                    let mut fts_sub = String::new();
                    for (idx, tok) in tokens.iter().take(8).enumerate() {
                        let pt = push_param(&mut bindings, tok.clone().into());
                        if idx > 0 {
                            fts_sub.push_str(" INTERSECT ");
                        }
                        let _ = write!(
                            fts_sub,
                            "SELECT message_id FROM main.message_fts WHERE field = 'sender' AND term = {pt}"
                        );
                    }
                    where_parts.push(format!("id IN ({fts_sub})"));
                }
            }
            let from_address_expr = if cols.has_from_address {
                "from_address"
            } else {
                "NULL"
            };
            let pt = push_param(&mut bindings, target.into());
            where_parts.push(format!(
                "morrow_has_sender(from_addr, {from_address_expr}, {pt}) = 1"
            ));
        }
    }

    if let Some(raw_filter) = list_filter_raw.as_deref() {
        let folded = fold_nfc_lower(raw_filter);
        let extra_sender_ids =
            resolve_extra_sender_filter_ids(cached, &cols, raw_filter, &folded, dirty_fts_ids)?;
        let pn = push_param(&mut bindings, folded.into());
        let mut or_terms = vec![format!(
            "morrow_list_matches(subject, from_addr, snippet, {pn}) = 1"
        )];
        if cols.has_attachments_json {
            let att_case = format!(
                "CASE morrow_att_cache_match(id, {pn}) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_and_match(id, {is_draft_expr}, attachments_json, {pn}) END = 1"
            );
            if cols.has_has_attachments {
                or_terms.push(format!("(has_attachments = 1 AND {att_case})"));
            } else {
                or_terms.push(att_case);
            }
        }
        if cols.has_to_json {
            if is_drafts_scope {
                or_terms.push(format!("morrow_list_recipient_contains(to_json, {pn}) = 1"));
            } else if cols.has_is_draft {
                or_terms.push(format!(
                    "(is_draft = 1 AND morrow_list_recipient_contains(to_json, {pn}) = 1)"
                ));
            }
        }
        if !extra_sender_ids.is_empty() {
            let mut id_placeholders = Vec::with_capacity(extra_sender_ids.len());
            for id in extra_sender_ids {
                id_placeholders.push(push_param(&mut bindings, id.into()));
            }
            or_terms.push(format!(
                "id COLLATE BINARY IN ({})",
                id_placeholders.join(", ")
            ));
        }
        where_parts.push(format!("({})", or_terms.join(" OR ")));
    }

    let where_sql = where_parts.join(" AND ");
    let limit_usize = query.limit as usize;
    let has_exact_recipient = query
        .exact_recipient
        .as_ref()
        .and_then(|exact| exact.address.as_deref())
        .is_some_and(|addr| !addr.trim().is_empty());
    let has_expensive_filter = list_filter_raw.is_some()
        || has_exact_recipient
        || exact_sender_raw.is_some()
        || attachment_kind.is_some();
    let (snooze_now_iso, next_snooze_until, has_any_snooze_row, snooze_probe_ok) =
        if caps.has_snooze && is_snooze_sensitive_scope {
            cached
                .conn
                .prepare_cached(
                    "WITH clock(now_iso) AS (SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                     SELECT clock.now_iso,
                            (SELECT MIN(s.until_iso)
                             FROM main.snooze s
                             WHERE s.until_iso COLLATE BINARY > clock.now_iso),
                            EXISTS (SELECT 1 FROM main.snooze)
                     FROM clock",
                )
                .and_then(|mut s| {
                    s.query_row([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, bool>(2)?,
                        ))
                    })
                })
                .map(|(now, next, any)| (Some(now), next, any, true))
                .unwrap_or((None, None, true, false))
        } else {
            (None, None, false, true)
        };
    let allow_known_total = !is_snooze_sensitive_scope || (snooze_probe_ok && !has_any_snooze_row);
    let cached_total = if snooze_probe_ok {
        cached.lookup_count(
            &count_scope,
            snooze_now_iso.as_deref(),
            next_snooze_until.as_deref(),
        )
    } else {
        None
    };
    let can_reuse_total =
        (allow_known_total && query.offset > 0 && query.known_total.is_some_and(|n| n >= 0))
            || cached_total.is_some();

    let mut next_unread_result: Option<Option<String>> = None;
    let (total, effective_offset, page_ids): (i64, usize, Vec<String>) = if let Some(after_u32) =
        find_next_unread_after
    {
        let after_offset = after_u32 as usize;
        let can_use_keyset =
            primary_union_pairs.is_none() && order_col == "list_sort_ts" && !has_expensive_filter;
        let mut keyset_outcome: Option<(i64, usize, Vec<String>, Option<String>)> = None;
        if can_use_keyset {
            let total = if let Some(known) = query
                .known_total
                .filter(|&n| allow_known_total && query.offset > 0 && n >= 0)
            {
                known
            } else if let Some(cached_total) = cached_total {
                cached_total
            } else {
                let count_sql = format!("SELECT COUNT(*) FROM main.messages WHERE {where_sql}");
                let computed: i64 = cached
                    .conn
                    .prepare_cached(&count_sql)
                    .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?
                    .query_row(params_from_iter(&bindings), |row| row.get(0))
                    .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?;
                if snooze_probe_ok {
                    cached.insert_count(count_scope.clone(), computed, next_snooze_until.clone());
                }
                computed
            };

            if (after_offset as i64) >= total {
                keyset_outcome = Some((total, query.offset as usize, Vec::new(), None));
            } else {
                let cmp_after = if direction == "ASC" { ">" } else { "<" };
                let cmp_before = if direction == "ASC" { "<" } else { ">" };
                let bound_row: Option<(Option<i64>, String)> = if after_offset == 0 {
                    None
                } else {
                    let mut bound_bindings = bindings.clone();
                    let po = push_param(&mut bound_bindings, ((after_offset - 1) as i64).into());
                    let bound_sql = format!(
                        "SELECT list_sort_ts, id FROM main.messages WHERE {where_sql}
                         ORDER BY list_sort_ts {direction}, id COLLATE BINARY {direction}
                         LIMIT 1 OFFSET {po}"
                    );
                    cached
                        .conn
                        .prepare_cached(&bound_sql)
                        .map_err(|err| map_db_err(err, "mail_db", "Next unread boundary query failed."))?
                        .query_row(params_from_iter(&bound_bindings), |row| {
                            Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, String>(1)?))
                        })
                        .optional()
                        .map_err(|err| map_db_err(err, "mail_db", "Next unread boundary query failed."))?
                };
                if after_offset > 0 && bound_row.is_none() {
                    keyset_outcome = Some((total, query.offset as usize, Vec::new(), None));
                } else if after_offset == 0 || bound_row.as_ref().is_some_and(|(ts, _)| ts.is_some())
                {
                    let unread_row: Option<(Option<i64>, String)> = if let Some((
                        Some(bound_ts),
                        bound_id,
                    )) = bound_row
                    {
                        let mut unread_bindings = bindings.clone();
                        let pts = push_param(&mut unread_bindings, bound_ts.into());
                        let pid = push_param(&mut unread_bindings, bound_id.into());
                        let unread_sql = format!(
                            "SELECT list_sort_ts, id FROM main.messages
                             WHERE ({where_sql})
                               AND unread = 1
                               AND (list_sort_ts {cmp_after} {pts}
                                    OR (list_sort_ts = {pts} AND id COLLATE BINARY {cmp_after} {pid}))
                             ORDER BY list_sort_ts {direction}, id COLLATE BINARY {direction}
                             LIMIT 1"
                        );
                        cached
                            .conn
                            .prepare_cached(&unread_sql)
                            .map_err(|err| map_db_err(err, "mail_db", "Next unread query failed."))?
                            .query_row(params_from_iter(&unread_bindings), |row| {
                                Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, String>(1)?))
                            })
                            .optional()
                            .map_err(|err| map_db_err(err, "mail_db", "Next unread query failed."))?
                    } else {
                        let unread_sql = format!(
                            "SELECT list_sort_ts, id FROM main.messages
                             WHERE ({where_sql}) AND unread = 1
                             ORDER BY list_sort_ts {direction}, id COLLATE BINARY {direction}
                             LIMIT 1"
                        );
                        cached
                            .conn
                            .prepare_cached(&unread_sql)
                            .map_err(|err| map_db_err(err, "mail_db", "Next unread query failed."))?
                            .query_row(params_from_iter(&bindings), |row| {
                                Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, String>(1)?))
                            })
                            .optional()
                            .map_err(|err| map_db_err(err, "mail_db", "Next unread query failed."))?
                    };
                    match unread_row {
                        None => {
                            keyset_outcome = Some((total, query.offset as usize, Vec::new(), None));
                        }
                        Some((Some(target_ts), target_id)) => {
                            let mut rank_bindings = bindings.clone();
                            let pts = push_param(&mut rank_bindings, target_ts.into());
                            let pid = push_param(&mut rank_bindings, target_id.clone().into());
                            let rank_sql = format!(
                                "SELECT COUNT(*) FROM main.messages
                                 WHERE ({where_sql})
                                   AND (list_sort_ts {cmp_before} {pts}
                                        OR (list_sort_ts = {pts} AND id COLLATE BINARY {cmp_before} {pid}))"
                            );
                            let idx: i64 = cached
                                .conn
                                .prepare_cached(&rank_sql)
                                .map_err(|err| {
                                    map_db_err(err, "mail_db", "Next unread rank query failed.")
                                })?
                                .query_row(params_from_iter(&rank_bindings), |row| row.get(0))
                                .map_err(|err| {
                                    map_db_err(err, "mail_db", "Next unread rank query failed.")
                                })?;
                            let eff_off = (usize::try_from(idx.max(0)).unwrap_or(0) / limit_usize)
                                * limit_usize;
                            let mut page_bindings = bindings.clone();
                            let pl = push_param(&mut page_bindings, i64::from(query.limit).into());
                            let po = push_param(&mut page_bindings, (eff_off as i64).into());
                            let id_sql = format!(
                                "SELECT id FROM main.messages WHERE {where_sql}
                                 ORDER BY list_sort_ts {direction}, id COLLATE BINARY {direction}
                                 LIMIT {pl} OFFSET {po}"
                            );
                            let ids: Vec<String> = {
                                let mut stmt = cached.conn.prepare_cached(&id_sql).map_err(|err| {
                                    map_db_err(err, "mail_db", "Message list query failed.")
                                })?;
                                let rows = stmt
                                    .query_map(params_from_iter(&page_bindings), |row| {
                                        row.get::<_, String>(0)
                                    })
                                    .map_err(|err| {
                                        map_db_err(err, "mail_db", "Message list query failed.")
                                    })?
                                    .collect::<rusqlite::Result<Vec<_>>>()
                                    .map_err(|err| {
                                        map_db_err(err, "mail_db", "Message list query failed.")
                                    })?;
                                rows
                            };
                            keyset_outcome = Some((total, eff_off, ids, Some(target_id)));
                        }
                        Some((None, _)) => {
                            // NULL list_sort_ts falls through to streaming scan.
                        }
                    }
                }
            }
        }
        if let Some((total, eff_off, ids, found_id)) = keyset_outcome {
            next_unread_result = Some(found_id);
            (total, eff_off, ids)
        } else {
            let (full_id_sql, stream_bindings) = if let Some(ref union_pairs) = primary_union_pairs
            {
                build_primary_union_phase1_sql_with_unread(
                    union_pairs,
                    &where_sql,
                    &bindings,
                    order_col,
                    direction,
                    None,
                    true,
                )
            } else {
                (
                    format!(
                        "SELECT id, unread FROM main.messages WHERE {where_sql}
                         ORDER BY {order_col} {direction}, id COLLATE BINARY {direction}"
                    ),
                    bindings.clone(),
                )
            };
            let mut total_len: usize = 0;
            let mut eff_off = query.offset as usize;
            let mut found_id: Option<String> = None;
            let page_ids: Vec<String> = {
                let mut stmt = cached
                    .conn
                    .prepare_cached(&full_id_sql)
                    .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
                let mut rows = stmt
                    .query(params_from_iter(&stream_bindings))
                    .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
                let cap = limit_usize.min(256);
                let mut current_window: Vec<String> = Vec::with_capacity(cap);
                let mut locked_page: Vec<String> = Vec::new();
                while let Some(row) = rows
                    .next()
                    .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
                {
                    let idx = total_len;
                    total_len += 1;
                    if found_id.is_some() {
                        if locked_page.len() < limit_usize && idx < eff_off + limit_usize {
                            let id = row.get::<_, String>(0).map_err(|err| {
                                map_db_err(err, "mail_db", "Message list query failed.")
                            })?;
                            locked_page.push(id);
                        }
                        continue;
                    }
                    let id_str = row
                        .get_ref(0)
                        .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
                        .as_str()
                        .map_err(|err| {
                            map_db_err(err.into(), "mail_db", "Message list query failed.")
                        })?;
                    let is_unread = row.get::<_, i64>(1).unwrap_or(0) != 0;
                    if idx.is_multiple_of(limit_usize) {
                        current_window.clear();
                    }
                    let id_owned = id_str.to_owned();
                    current_window.push(id_owned.clone());
                    if idx >= after_offset && is_unread {
                        found_id = Some(id_owned);
                        eff_off = (idx / limit_usize) * limit_usize;
                        locked_page = std::mem::take(&mut current_window);
                    }
                }
                locked_page
            };
            let total_len_i64 = total_len as i64;
            if snooze_probe_ok {
                cached.insert_count(count_scope, total_len_i64, next_snooze_until);
            }
            next_unread_result = Some(found_id);
            (total_len_i64, eff_off, page_ids)
        }
    } else if reveal_id.is_some()
        || (has_expensive_filter && !can_reuse_total)
    {
        // Single-pass Phase 1 streaming count + O(limit) page slice / revealId rolling window.
        let (full_id_sql, stream_bindings) = if let Some(ref union_pairs) = primary_union_pairs {
            build_primary_union_phase1_sql(
                union_pairs,
                &where_sql,
                &bindings,
                order_col,
                direction,
                None,
            )
        } else {
            (
                format!(
                    "SELECT id FROM main.messages WHERE {where_sql}
                         ORDER BY {order_col} {direction}, id COLLATE BINARY {direction}"
                ),
                bindings.clone(),
            )
        };
        let mut total_len: usize = 0;
        let mut eff_off = query.offset as usize;
        let page_ids: Vec<String> = {
            let mut stmt = cached
                .conn
                .prepare_cached(&full_id_sql)
                .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
            let mut rows = stmt
                .query(params_from_iter(&stream_bindings))
                .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
            let req_offset = query.offset as usize;
            let cap = limit_usize.min(256);
            if let Some(target_id) = reveal_id.as_deref() {
                let mut found_target = false;
                let mut fallback_page: Vec<String> = Vec::with_capacity(cap);
                let mut current_window: Vec<String> = Vec::with_capacity(cap);
                let mut locked_page: Vec<String> = Vec::new();
                while let Some(row) = rows
                    .next()
                    .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
                {
                    let idx = total_len;
                    total_len += 1;
                    if found_target {
                        if locked_page.len() < limit_usize && idx < eff_off + limit_usize {
                            let id = row.get::<_, String>(0).map_err(|err| {
                                map_db_err(err, "mail_db", "Message list query failed.")
                            })?;
                            locked_page.push(id);
                        }
                        continue;
                    }
                    let id_str = row
                        .get_ref(0)
                        .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
                        .as_str()
                        .map_err(|err| {
                            map_db_err(err.into(), "mail_db", "Message list query failed.")
                        })?;
                    if idx.is_multiple_of(limit_usize) {
                        current_window.clear();
                    }
                    let id_owned = id_str.to_owned();
                    if idx >= req_offset && fallback_page.len() < limit_usize {
                        fallback_page.push(id_owned.clone());
                    }
                    let is_match = id_owned == target_id;
                    current_window.push(id_owned);
                    if is_match {
                        found_target = true;
                        eff_off = (idx / limit_usize) * limit_usize;
                        locked_page = std::mem::take(&mut current_window);
                    }
                }
                if found_target {
                    locked_page
                } else {
                    fallback_page
                }
            } else {
                let mut slice: Vec<String> = Vec::with_capacity(cap);
                while let Some(row) = rows
                    .next()
                    .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
                {
                    let idx = total_len;
                    total_len += 1;
                    if idx >= req_offset && slice.len() < limit_usize {
                        let id = row.get::<_, String>(0).map_err(|err| {
                            map_db_err(err, "mail_db", "Message list query failed.")
                        })?;
                        slice.push(id);
                    }
                }
                slice
            }
        };
        let total_len_i64 = total_len as i64;
        if reveal_id.is_none() && snooze_probe_ok {
            cached.insert_count(count_scope, total_len_i64, next_snooze_until);
        }
        (total_len_i64, eff_off, page_ids)
    } else {
        let total = if let Some(known) = query
            .known_total
            .filter(|&n| allow_known_total && query.offset > 0 && n >= 0)
        {
            known
        } else if let Some(cached_total) = cached_total {
            cached_total
        } else {
            let (count_sql, count_bindings) = if let Some(ref union_pairs) = primary_union_pairs {
                build_primary_union_count_sql(union_pairs, &where_sql, &bindings)
            } else {
                (
                    format!("SELECT COUNT(*) FROM main.messages WHERE {where_sql}"),
                    bindings.clone(),
                )
            };
            let computed: i64 = cached
                .conn
                .prepare_cached(&count_sql)
                .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?
                .query_row(params_from_iter(&count_bindings), |row| row.get(0))
                .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?;
            if snooze_probe_ok {
                cached.insert_count(count_scope, computed, next_snooze_until);
            }
            computed
        };

        let (id_sql, page_bindings) = if let Some(ref union_pairs) = primary_union_pairs {
            build_primary_union_phase1_sql(
                union_pairs,
                &where_sql,
                &bindings,
                order_col,
                direction,
                Some((i64::from(query.limit), i64::from(query.offset))),
            )
        } else {
            let mut page_bindings = bindings.clone();
            let pl = push_param(&mut page_bindings, i64::from(query.limit).into());
            let po = push_param(&mut page_bindings, i64::from(query.offset).into());
            let id_sql = format!(
                "SELECT id FROM main.messages WHERE {where_sql}
                     ORDER BY {order_col} {direction}, id COLLATE BINARY {direction}
                     LIMIT {pl} OFFSET {po}"
            );
            (id_sql, page_bindings)
        };
        let ids: Vec<String> = {
            let mut stmt = cached
                .conn
                .prepare_cached(&id_sql)
                .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
            let rows = stmt
                .query_map(params_from_iter(&page_bindings), |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
            rows
        };
        (total, query.offset as usize, ids)
    };

    // Phase 2: Batch primary-key projection for <= limit matching rows (single query per chunk).
    let select_cols = cols.select_exprs_aliased(Some("m"));
    let (labels_select, gmail_join) = if has_gmail_messages {
        (
            "gm.labels_json",
            "LEFT JOIN main.gmail_messages gm
               ON m.gmail_id IS NOT NULL
              AND m.gmail_id != ''
              AND gm.account_id COLLATE BINARY = m.account_id
              AND gm.provider_id COLLATE BINARY = m.gmail_id",
        )
    } else {
        ("NULL AS labels_json", "")
    };
    let list_filter_folded = list_filter_raw.as_deref().map(fold_nfc_lower);
    let attach_col_select = if list_filter_folded.is_some() && cols.has_attachments_json {
        "m.attachments_json"
    } else {
        "NULL AS attachments_json"
    };
    let emails = if page_ids.is_empty() {
        Vec::new()
    } else {
        let mut rows_by_id: HashMap<String, Value> = HashMap::with_capacity(page_ids.len());
        for chunk in page_ids.chunks(500) {
            let placeholders = (1..=chunk.len())
                .map(|idx| format!("?{idx}"))
                .collect::<Vec<_>>()
                .join(", ");
            let batch_sql = format!(
                "SELECT {select_cols}, {labels_select}, {attach_col_select}
                 FROM main.messages m
                 {gmail_join}
                 WHERE m.id COLLATE BINARY IN ({placeholders})"
            );
            let mut stmt = cached
                .conn
                .prepare(&batch_sql)
                .map_err(|err| map_db_err(err, "mail_db", "Message list projection failed."))?;
            let mut rows = stmt
                .query(params_from_iter(chunk.iter()))
                .map_err(|err| map_db_err(err, "mail_db", "Message list projection failed."))?;
            loop {
                match rows.next() {
                    Ok(Some(row)) => {
                        let mut item = map_summary_row(row).map_err(|err| {
                            map_db_err(err, "mail_db", "Message list projection failed.")
                        })?;
                        if has_gmail_messages {
                            if let Ok(Some(raw_str)) = row.get::<_, Option<String>>(19) {
                                if let Ok(Value::Array(arr)) =
                                    serde_json::from_str::<Value>(&raw_str)
                                {
                                    item["labelIds"] = Value::Array(arr);
                                }
                            }
                        }
                        if let Some(folded) = list_filter_folded.as_deref() {
                            if let Ok(Some(raw_att)) = row.get::<_, Option<String>>(20) {
                                if let Ok(Value::Array(arr)) =
                                    serde_json::from_str::<Value>(&raw_att)
                                {
                                    let matched =
                                        matched_attachment_filenames(&arr, &[folded], folded);
                                    if !matched.is_empty() {
                                        item["matchedAttachments"] = json!(matched);
                                    }
                                }
                            }
                        }
                        if let Some(id) = item["id"].as_str().map(str::to_owned) {
                            rows_by_id.entry(id).or_insert(item);
                        }
                    }
                    Ok(None) => break,
                    Err(err) if recipient_index::is_interrupted(&err) => {
                        return Err(map_db_err(
                            err,
                            "mail_db",
                            "Message list projection failed.",
                        ));
                    }
                    Err(err) => {
                        return Err(map_db_err(
                            err,
                            "mail_db",
                            "Message list projection failed.",
                        ));
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(page_ids.len());
        for id in page_ids {
            if let Some(item) = rows_by_id.remove(&id) {
                out.push(item);
            }
        }
        attach_action_generations(&cached.conn, &mut out)?;
        out
    };

    let has_more = (effective_offset as i64) + (emails.len() as i64) < total;
    let mut resp = json!({
        "emails": emails,
        "total": total,
        "initialSyncDone": folder_initial_sync_done,
        "hasMoreInCache": has_more,
    });
    if reveal_id.is_some() || next_unread_result.is_some() {
        resp["offset"] = json!(effective_offset);
    }
    if let Some(found_id) = next_unread_result {
        resp["nextUnreadFound"] = json!(found_id.is_some());
        resp["nextUnreadId"] = match found_id {
            Some(id) => json!(id),
            None => Value::Null,
        };
    }
    Ok(resp)
}

pub fn handle_search(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_search_with_db(&db, payload)
}

pub(crate) fn handle_search_with_db(db: &Connection, payload: &Value) -> Result<Value, Value> {
    let cols = SummaryColumns::detect(db);
    let has_fts = has_table(db, "message_fts");
    let has_fts_doc = has_table(db, "message_fts_doc");
    let has_fts_meta = has_table(db, "message_fts_meta");
    let fts_complete = has_fts && has_fts_doc && !has_missing_fts_doc(db);
    let mut fts_cjk_substrings_ready = None;
    handle_search_inner(
        db,
        cols,
        has_fts,
        has_fts_doc,
        has_fts_meta,
        fts_complete,
        &mut fts_cjk_substrings_ready,
        None,
        None,
        false,
        &[],
        payload,
    )
}

#[allow(dead_code)]
pub(crate) fn handle_search_with_cache(
    cached: &mut CachedDb,
    payload: &Value,
) -> Result<Value, Value> {
    handle_search_with_cache_and_dirty(cached, false, &[], payload)
}

pub(crate) fn handle_search_with_cache_and_dirty(
    cached: &mut CachedDb,
    pending_fts_resync: bool,
    dirty_ids: &[String],
    payload: &Value,
) -> Result<Value, Value> {
    let fts_complete = !pending_fts_resync
        && dirty_ids.is_empty()
        && cached.has_fts
        && cached.check_fts_doc_complete();
    let att_cache = cached.attachment_meta_cache.as_ref();
    let data_version = Some(cached.data_version);
    handle_search_inner(
        &cached.conn,
        cached.summary_cols,
        cached.has_fts,
        cached.has_fts_doc,
        cached.has_fts_meta,
        fts_complete,
        &mut cached.fts_cjk_substrings_ready,
        att_cache,
        data_version,
        pending_fts_resync,
        dirty_ids,
        payload,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_search_inner(
    db: &Connection,
    cols: SummaryColumns,
    has_fts: bool,
    has_fts_doc: bool,
    has_fts_meta: bool,
    fts_complete: bool,
    fts_cjk_substrings_ready: &mut Option<bool>,
    att_cache: Option<&Arc<Mutex<AttachmentMetaCache>>>,
    data_version: Option<i64>,
    pending_fts_resync: bool,
    dirty_ids: &[String],
    payload: &Value,
) -> Result<Value, Value> {
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct SearchPayload {
        query: String,
        tokens: Option<Vec<String>>,
        account_id: Option<String>,
        account_required: bool,
        folder_id: Option<String>,
        date_from: Option<String>,
        date_through: Option<String>,
        filter_to_me: bool,
        filter_attachments: bool,
        #[serde(alias = "attachment_kind")]
        attachment_kind: Option<String>,
        sort_by: Option<String>,
        sort_direction: Option<String>,
        include_draft_to: bool,
        include_search_preview: bool,
        timeline: bool,
        limit: Option<f64>,
    }

    let req = SearchPayload::deserialize(payload)
        .map_err(|_| error_envelope("search_invalid", "Invalid search request."))?;
    let attachment_kind = parse_attachment_kind(req.attachment_kind.as_deref())
        .map_err(|msg| error_envelope("search_invalid", msg))?;
    if let Some(account_id) = req.account_id.as_deref().filter(|s| !s.is_empty()) {
        let exists: bool = db
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)",
            )
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?
            .query_row([account_id], |row| row.get(0))
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?;
        if !exists {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        }
    }
    if let Some(folder_id) = req.folder_id.as_deref().filter(|s| !s.is_empty()) {
        let Some(account_id) = req.account_id.as_deref().filter(|s| !s.is_empty()) else {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        };
        let exists: bool = db
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2)",
            )
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?
            .query_row(params![account_id, folder_id], |row| row.get(0))
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?;
        if !exists {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        }
    }

    let (date_from_iso, date_before_iso) =
        parse_date_bounds(req.date_from.as_deref(), req.date_through.as_deref())?;

    let sort = req
        .sort_by
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|field| match field {
            "sender" => SortField::Sender,
            "recipient" => SortField::Recipient,
            "subject" => SortField::Subject,
            _ => SortField::Date,
        });
    let options = Search {
        query: &req.query,
        tokens: req.tokens.as_deref(),
        account: req.account_id.as_deref(),
        account_required: req.account_required,
        folder: req.folder_id.as_deref(),
        date_from: date_from_iso.as_deref(),
        date_before: date_before_iso.as_deref(),
        filter_to_me: req.filter_to_me,
        sort,
        ascending: req.sort_direction.as_deref() == Some("asc"),
        include_draft_to: req.include_draft_to,
        timeline: req.timeline,
        limit: req.limit,
    };
    let select_cols = cols.select_exprs();
    let body_complete_col = if cols.has_body_complete {
        "body_complete"
    } else {
        "1 AS body_complete"
    };
    let body_warning_col = if cols.has_body_warning {
        "body_warning"
    } else {
        "'' AS body_warning"
    };
    let attachments_json_col = if cols.has_attachments_json {
        "attachments_json"
    } else {
        "'[]' AS attachments_json"
    };
    let tx = db
        .unchecked_transaction()
        .map_err(|err| map_db_err(err, "mail_db", "Search snapshot failed."))?;
    if options.account_required && options.account.filter(|v| !v.is_empty()).is_none() {
        return Ok(json!([]));
    }
    let extracted_terms;
    let raw_terms: &[String] = match options.tokens {
        Some(tokens) => tokens,
        None => {
            extracted_terms = inspect_terms(options.query).tokens;
            &extracted_terms
        }
    };
    let search_terms: Vec<&str> = raw_terms
        .iter()
        .map(String::as_str)
        .filter(|term| !term.is_empty() && term.encode_utf16().count() <= 80)
        .take(16)
        .collect();
    if search_terms.is_empty() {
        return Ok(json!([]));
    }
    let limit = if options.timeline {
        1001
    } else {
        options
            .limit
            .filter(|n| n.is_finite())
            .unwrap_or(100.0)
            .clamp(1.0, 100.0) as usize
    };
    let mut ids = if has_fts {
        let count = |sql: &str, bindings: &[morrow_sqlite_fts::Value]| {
            tx.query_row(sql, params_from_iter(bindings), |row| {
                row.get::<_, i64>(0).map(|n| n as u64)
            })
        };
        let active_cancel = active_request_cancel_token();
        let planned_opt = match build_query_cancellable(
            &options,
            || {
                active_cancel
                    .as_ref()
                    .is_some_and(CancelToken::is_cancelled)
            },
            count,
        ) {
            Ok(planned) => planned,
            Err(SearchExecutionError::Cancelled) => {
                return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Search cancelled."));
            }
            Err(SearchExecutionError::Backend(err)) => {
                return Err(map_db_err(
                    err,
                    "search_index",
                    "Search index query failed.",
                ));
            }
        };
        if let Some(mut planned) = planned_opt {
            let fts_att_filtered = inject_attachment_filter_into_fts_query(
                &mut planned,
                cols,
                req.filter_attachments,
                attachment_kind,
            );
            let mut id_stmt = tx
                .prepare_cached(&planned.sql)
                .map_err(|err| map_db_err(err, "search_index", "Search query failed."))?;
            let mut collected = id_stmt
                .query_map(params_from_iter(&planned.bindings), |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|err| map_db_err(err, "search_index", "Search query failed."))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|err| map_db_err(err, "search_index", "Search query failed."))?;
            if !fts_att_filtered && (req.filter_attachments || attachment_kind.is_some()) {
                filter_search_ids_by_attachments(
                    &tx,
                    cols,
                    &mut collected,
                    req.filter_attachments,
                    attachment_kind,
                )?;
            }
            collected
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let dirty_set: HashSet<&str> = dirty_ids
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if !dirty_set.is_empty() {
        ids.retain(|id| !dirty_set.contains(id.as_str()));
    }
    let mut ran_full_like_fallback = false;
    if !fts_complete {
        let exclude_indexed = !pending_fts_resync || !dirty_ids.is_empty();
        if !exclude_indexed || dirty_ids.len() > 500 || !has_fts {
            ran_full_like_fallback = true;
        }
        let fallback_ids = like_fallback_ids(
            &tx,
            cols,
            has_fts,
            has_fts_doc,
            &options,
            &search_terms,
            exclude_indexed,
            dirty_ids,
            req.filter_attachments,
            attachment_kind,
            limit as i64,
        )?;
        merge_fallback_search_ids(
            &tx,
            cols,
            has_fts,
            &dirty_set,
            &mut ids,
            fallback_ids,
            &options,
            &search_terms,
            limit,
        )?;
    }
    if query_has_cjk(options.query, &search_terms) && ids.len() < limit && !ran_full_like_fallback {
        let query_covered = cjk_query_fully_fts_covered(&options, &search_terms);
        let fts_cjk_ready = if query_covered {
            match *fts_cjk_substrings_ready {
                Some(ready) => ready,
                None => {
                    let ready = has_fts && !has_fts_meta && has_cjk_substring_fts_coverage(&tx)?;
                    *fts_cjk_substrings_ready = Some(ready);
                    ready
                }
            }
        } else {
            false
        };
        if !fts_cjk_ready {
            let cjk_ids = like_fallback_ids(
                &tx,
                cols,
                has_fts,
                has_fts_doc,
                &options,
                &search_terms,
                false,
                &[],
                req.filter_attachments,
                attachment_kind,
                limit as i64,
            )?;
            merge_fallback_search_ids(
                &tx,
                cols,
                has_fts,
                &dirty_set,
                &mut ids,
                cjk_ids,
                &options,
                &search_terms,
                limit,
            )?;
        }
    }
    if cols.has_attachments_json {
        let att_ids = attachment_filename_search_ids(
            &tx,
            cols,
            att_cache,
            data_version,
            &options,
            &search_terms,
            req.filter_attachments,
            attachment_kind,
            limit as i64,
        )?;
        merge_fallback_search_ids(
            &tx,
            cols,
            has_fts,
            &dirty_set,
            &mut ids,
            att_ids,
            &options,
            &search_terms,
            limit,
        )?;
    }
    if ids.is_empty() {
        return Ok(json!([]));
    }

    let folded_query = fold_nfc_lower(req.query.trim());
    let match_needles: Vec<String> = {
        let mut list: Vec<String> = req
            .tokens
            .as_deref()
            .map(|toks| toks.iter().map(|t| fold_nfc_lower(t)).collect())
            .unwrap_or_else(|| inspect_terms(&req.query).tokens);
        if list.is_empty() && !folded_query.is_empty() {
            list.push(folded_query.clone());
        }
        list
    };
    let needle_refs: Vec<&str> = match_needles.iter().map(String::as_str).collect();

    let search_row_sql = format!(
        "SELECT {select_cols}, {body_complete_col}, {body_warning_col}, {attachments_json_col}
         FROM main.messages WHERE id COLLATE BINARY = ?1"
    );
    let rows = {
        let mut row_stmt = tx
            .prepare_cached(&search_row_sql)
            .map_err(|err| map_db_err(err, "mail_db", "Search projection failed."))?;
        let mut doc_stmt = if req.include_search_preview && has_fts_doc {
            Some(
                tx.prepare_cached(
                    "SELECT subject, sender, body FROM main.message_fts_doc WHERE message_id = ?1",
                )
                .map_err(|err| map_db_err(err, "mail_db", "Search preview query failed."))?,
            )
        } else {
            None
        };
        let mut raw_doc_stmt = if req.include_search_preview && !fts_complete {
            let from_address = if cols.has_from_address {
                "from_address"
            } else {
                "NULL AS from_address"
            };
            let from_display_name = if cols.has_from_display_name {
                "from_display_name"
            } else {
                "NULL AS from_display_name"
            };
            let text_body = if cols.has_text_body {
                "text_body"
            } else {
                "NULL AS text_body"
            };
            let html_body = if cols.has_html_body {
                "html_body"
            } else {
                "NULL AS html_body"
            };
            let sql = format!(
                "SELECT subject, from_addr, {from_address}, {from_display_name}, snippet, {text_body}, {html_body}
                 FROM main.messages WHERE id COLLATE BINARY = ?1"
            );
            Some(
                tx.prepare_cached(&sql)
                    .map_err(|err| map_db_err(err, "mail_db", "Search preview query failed."))?,
            )
        } else {
            None
        };
        let mut out = Vec::with_capacity(ids.len());
        for (idx, id) in ids.iter().enumerate() {
            let item_res = row_stmt.query_row([id], |row| {
                let mut item = map_summary_row(row)?;
                let body_complete = row.get::<_, Option<i64>>(19)?.unwrap_or(1) != 0;
                let body_warning = row.get::<_, Option<String>>(20)?.unwrap_or_default();
                let raw_attachments = row.get::<_, Option<String>>(21)?.unwrap_or_default();
                item["bodyComplete"] = json!(body_complete);
                item["bodyWarning"] = json!(body_warning);
                Ok((item, raw_attachments))
            });
            match item_res {
                Ok((mut item, raw_attachments)) => {
                    let matched_atts = if cols.has_attachments_json
                        && !raw_attachments.is_empty()
                        && raw_attachments.trim() != "[]"
                    {
                        serde_json::from_str::<Value>(&raw_attachments)
                            .ok()
                            .and_then(|v| v.as_array().cloned())
                            .map(|arr| {
                                matched_attachment_filenames(&arr, &needle_refs, &folded_query)
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if !matched_atts.is_empty() {
                        item["matchedAttachments"] = json!(matched_atts);
                    }
                    if idx < 100 && req.include_search_preview {
                        let fts_doc = if dirty_set.contains(id.as_str()) {
                            None
                        } else {
                            doc_stmt.as_mut().and_then(|dstmt| {
                                dstmt
                                    .query_row([id], |r| {
                                        Ok((
                                            r.get::<_, String>(0)?,
                                            r.get::<_, String>(1)?,
                                            r.get::<_, String>(2)?,
                                        ))
                                    })
                                    .optional()
                                    .ok()
                                    .flatten()
                            })
                        };
                        let preview_doc = fts_doc.or_else(|| {
                            raw_doc_stmt.as_mut().and_then(|rstmt| {
                                rstmt
                                    .query_row([id], |r| {
                                        let subj =
                                            r.get::<_, Option<String>>(0)?.unwrap_or_default();
                                        let from_addr =
                                            r.get::<_, Option<String>>(1)?.unwrap_or_default();
                                        let from_address = r.get::<_, Option<String>>(2)?;
                                        let from_display_name = r.get::<_, Option<String>>(3)?;
                                        let snippet =
                                            r.get::<_, Option<String>>(4)?.unwrap_or_default();
                                        let text_body = r.get::<_, Option<String>>(5)?;
                                        let html_body = r.get::<_, Option<String>>(6)?;
                                        let sender = sender_preview(
                                            from_addr,
                                            from_address,
                                            from_display_name,
                                        );
                                        let body = if let Some(tb) = text_body
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            tb.to_owned()
                                        } else if let Some(hb) = html_body
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            fts_sync::strip_html_to_text(
                                                hb,
                                                fts_sync::MAX_FTS_BODY_CHARS,
                                            )
                                        } else {
                                            snippet
                                        };
                                        Ok((subj, sender, body))
                                    })
                                    .optional()
                                    .ok()
                                    .flatten()
                            })
                        });
                        if let Some((subj, sender, body)) = preview_doc {
                            if let Some(preview) =
                                build_fts_doc_preview(&subj, &sender, &body, &needle_refs)
                            {
                                item["searchPreview"] = preview;
                            }
                        }
                        if item.get("searchPreview").is_none() && !matched_atts.is_empty() {
                            item["searchPreview"] = json!({
                                "field": "attachment",
                                "text": truncate_attachment_preview(&matched_atts, 240),
                            });
                        }
                    }
                    out.push(item);
                }
                Err(err) if recipient_index::is_interrupted(&err) => {
                    return Err(map_db_err(err, "mail_db", "Search projection failed."));
                }
                Err(_) => {}
            }
        }
        attach_action_generations(&tx, &mut out)?;
        out
    };
    drop(tx);
    Ok(json!(rows))
}

fn escape_like_pattern(term: &str) -> String {
    let mut out = String::with_capacity(term.len() + 2);
    out.push('%');
    for ch in term.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('%');
    out
}

fn contains_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2FA1F}'
    )
}

fn query_has_cjk(query: &str, terms: &[&str]) -> bool {
    query.chars().any(contains_cjk_char)
        || terms.iter().any(|term| term.chars().any(contains_cjk_char))
}

const FTS_TERM_UTF16_LIMIT: usize = 80;
const FTS_FIELD_INDEX_CAP: i64 = 4000;
const CJK_COVERAGE_SAMPLES_PER_DIR: usize = 8;
const CJK_COVERAGE_STEPS_PER_DIR: usize = 24;
const CJK_BLOCKS: &[(char, char, &str, &str)] = &[
    ('\u{3040}', '\u{30FF}', "\u{3040}", "\u{3100}"),
    ('\u{3400}', '\u{4DBF}', "\u{3400}", "\u{4DC0}"),
    ('\u{4E00}', '\u{9FFF}', "\u{4E00}", "\u{A000}"),
    ('\u{F900}', '\u{FAFF}', "\u{F900}", "\u{FB00}"),
    ('\u{20000}', '\u{2FA1F}', "\u{20000}", "\u{2FA20}"),
];

fn cjk_query_fully_fts_covered(options: &Search<'_>, search_terms: &[&str]) -> bool {
    if search_terms.is_empty() {
        return false;
    }
    if options.tokens.is_some()
        && !search_terms.iter().all(|term| {
            let inspected = inspect_terms(term);
            inspected.overlong == 0 && inspected.tokens.len() == 1 && inspected.tokens[0] == *term
        })
    {
        return false;
    }
    // `morrow_sqlite_fts::index_terms_with_cjk_substrings` emits a suffix token at every CJK
    // character (`is_cjk_char(ch) == true`), so any folded query term starting with a CJK char
    // (<= 80 UTF-16 units) matches at every position via `term >= q AND term < prefix_upper(q)`.
    // Glued terms containing CJK that begin with a non-CJK letter or digit (e.g. "26年" inside
    // "2026年" or "english中文" inside "longenglish中文") may appear mid-alnum without a suffix
    // boundary, so retain the CJK LIKE fallback for them to guarantee zero recall regression.
    search_terms.iter().all(|term| {
        !term.chars().any(contains_cjk_char) || term.chars().next().is_some_and(contains_cjk_char)
    })
}

fn next_char_after(ch: char) -> Option<char> {
    match ch {
        '\u{D7FF}' => Some('\u{E000}'),
        char::MAX => None,
        _ => char::from_u32(ch as u32 + 1),
    }
}

fn prefix_upper_str(term: &str) -> String {
    for (index, ch) in term.char_indices().rev() {
        if let Some(next) = next_char_after(ch) {
            let mut upper = term[..index].to_owned();
            upper.push(next);
            return upper;
        }
    }
    format!("{term}\u{10FFFF}")
}

fn next_cjk_block_start(ch: char) -> Option<&'static str> {
    CJK_BLOCKS
        .iter()
        .find(|&&(lo, _, _, _)| lo > ch)
        .map(|&(_, _, lo_str, _)| lo_str)
}

fn prev_cjk_block_upper(ch: char) -> Option<&'static str> {
    CJK_BLOCKS
        .iter()
        .rev()
        .find(|&&(_, hi, _, _)| hi < ch)
        .map(|&(_, _, _, hi_excl)| hi_excl)
}

fn verify_cjk_term_has_suffix(
    tx: &rusqlite::Transaction<'_>,
    term: &str,
    message_id: &str,
    field: &str,
) -> Result<bool, Value> {
    let Some(c0) = term.chars().next() else {
        return Ok(true);
    };
    let suffix = &term[c0.len_utf8()..];
    if suffix.is_empty() {
        return Ok(true);
    }
    let has_suffix: bool = if term.encode_utf16().count() < FTS_TERM_UTF16_LIMIT {
        tx.prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM main.message_fts
                 WHERE term = ?1 AND message_id = ?2 AND field = ?3
             )",
        )
        .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?
        .query_row(params![suffix, message_id, field], |row| row.get(0))
        .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?
    } else {
        let upper = prefix_upper_str(suffix);
        tx.prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM main.message_fts
                 WHERE message_id = ?1 AND term >= ?2 AND term < ?3 AND field = ?4
             )",
        )
        .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?
        .query_row(params![message_id, suffix, upper, field], |row| row.get(0))
        .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?
    };
    if has_suffix {
        return Ok(true);
    }
    // A single field that reached INDEX_CAP (4000) can legitimately truncate trailing suffixes;
    // any non-capped (message_id, field) missing its immediate CJK suffix proves a legacy index.
    let field_count: i64 = tx
        .prepare_cached(
            "SELECT COUNT(*) FROM (
                 SELECT 1 FROM main.message_fts
                 WHERE message_id = ?1 AND field = ?2
                 LIMIT ?3
             )",
        )
        .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?
        .query_row(params![message_id, field, FTS_FIELD_INDEX_CAP], |row| {
            row.get(0)
        })
        .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?;
    Ok(field_count >= FTS_FIELD_INDEX_CAP)
}

fn has_cjk_substring_fts_coverage(tx: &rusqlite::Transaction<'_>) -> Result<bool, Value> {
    let min_cjk = CJK_BLOCKS[0].2;
    let max_cjk_excl = CJK_BLOCKS[CJK_BLOCKS.len() - 1].3;

    // Bounded ascending B-tree probe across distinct leading CJK characters.
    let mut lower = min_cjk.to_owned();
    let mut strict = false;
    let mut verified = 0usize;
    for _ in 0..CJK_COVERAGE_STEPS_PER_DIR {
        if verified >= CJK_COVERAGE_SAMPLES_PER_DIR {
            break;
        }
        let sql = if strict {
            "SELECT term, message_id, field FROM main.message_fts
             WHERE term > ?1 AND term < ?2 ORDER BY term ASC LIMIT 1"
        } else {
            "SELECT term, message_id, field FROM main.message_fts
             WHERE term >= ?1 AND term < ?2 ORDER BY term ASC LIMIT 1"
        };
        let row: Option<(String, String, String)> = tx
            .prepare_cached(sql)
            .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?
            .query_row(params![&lower, max_cjk_excl], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()
            .map_err(|err| {
                map_db_err(err, "search_index", "Search index coverage check failed.")
            })?;
        let Some((term, message_id, field)) = row else {
            break;
        };
        let Some(c0) = term.chars().next() else {
            break;
        };
        if !contains_cjk_char(c0) {
            let Some(next_start) = next_cjk_block_start(c0) else {
                break;
            };
            lower = next_start.to_owned();
            strict = false;
            continue;
        }
        if term.len() == c0.len_utf8() {
            lower = term;
            strict = true;
            continue;
        }
        if !verify_cjk_term_has_suffix(tx, &term, &message_id, &field)? {
            return Ok(false);
        }
        verified += 1;
        let Some(next_ch) = next_char_after(c0) else {
            break;
        };
        lower = next_ch.to_string();
        strict = false;
    }

    // Bounded descending B-tree probe from the upper CJK end.
    let mut upper = max_cjk_excl.to_owned();
    let mut verified_desc = 0usize;
    for _ in 0..CJK_COVERAGE_STEPS_PER_DIR {
        if verified_desc >= CJK_COVERAGE_SAMPLES_PER_DIR {
            break;
        }
        let row: Option<(String, String, String)> = tx
            .prepare_cached(
                "SELECT term, message_id, field FROM main.message_fts
                 WHERE term >= ?1 AND term < ?2 ORDER BY term DESC LIMIT 1",
            )
            .map_err(|err| map_db_err(err, "search_index", "Search index coverage check failed."))?
            .query_row(params![min_cjk, &upper], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()
            .map_err(|err| {
                map_db_err(err, "search_index", "Search index coverage check failed.")
            })?;
        let Some((term, message_id, field)) = row else {
            break;
        };
        let Some(c0) = term.chars().next() else {
            break;
        };
        if !contains_cjk_char(c0) {
            let Some(prev_upper) = prev_cjk_block_upper(c0) else {
                break;
            };
            upper = prev_upper.to_owned();
            continue;
        }
        if term.len() == c0.len_utf8() {
            upper = term;
            continue;
        }
        if !verify_cjk_term_has_suffix(tx, &term, &message_id, &field)? {
            return Ok(false);
        }
        verified_desc += 1;
        upper = c0.to_string();
    }

    Ok(true)
}

#[cfg(test)]
std::thread_local! {
    static TEST_LIKE_FALLBACK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_LIKE_FALLBACK_FULL_SCAN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_like_fallback_counters() {
    TEST_LIKE_FALLBACK_CALLS.with(|c| c.set(0));
    TEST_LIKE_FALLBACK_FULL_SCAN_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn like_fallback_counters() -> (usize, usize) {
    (
        TEST_LIKE_FALLBACK_CALLS.with(|c| c.get()),
        TEST_LIKE_FALLBACK_FULL_SCAN_CALLS.with(|c| c.get()),
    )
}

fn cmp_ascii_nocase(a: &str, b: &str) -> std::cmp::Ordering {
    for (ab, bb) in a.bytes().zip(b.bytes()) {
        match ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase()) {
            std::cmp::Ordering::Equal => {}
            non_eq => return non_eq,
        }
    }
    a.len().cmp(&b.len())
}

fn sort_key_sql(cols: SummaryColumns, options: &Search<'_>) -> (&'static str, &'static str) {
    match options.sort.unwrap_or(SortField::Date) {
        SortField::Date => ("m.list_sort_ts", ""),
        SortField::Sender if cols.has_from_display_name => (
            "COALESCE(NULLIF(m.from_display_name, ''), m.from_addr, '')",
            " COLLATE NOCASE",
        ),
        SortField::Sender => ("COALESCE(NULLIF(m.from_addr, ''), '')", " COLLATE NOCASE"),
        SortField::Subject => ("COALESCE(m.subject, '')", " COLLATE NOCASE"),
        SortField::Recipient if options.include_draft_to && cols.has_to_json => (
            "COALESCE(morrow_first_draft_to(m.to_json), '')",
            " COLLATE NOCASE",
        ),
        SortField::Recipient if cols.has_to_json => (
            "COALESCE(json_extract(m.to_json, '$[0]'), '')",
            " COLLATE NOCASE",
        ),
        SortField::Recipient => ("''", " COLLATE NOCASE"),
    }
}

fn term_matches_field(field: &str, term: &str, folded_term: &str) -> bool {
    if field.is_empty() {
        return false;
    }
    fold_nfc_lower(field).contains(folded_term)
        || inspect_terms(field)
            .tokens
            .iter()
            .any(|tok| tok.contains(term) || tok.contains(folded_term))
}

#[allow(clippy::too_many_arguments)]
fn merge_fallback_search_ids(
    tx: &rusqlite::Transaction<'_>,
    cols: SummaryColumns,
    has_fts: bool,
    dirty_set: &HashSet<&str>,
    ids: &mut Vec<String>,
    fallback_ids: Vec<String>,
    options: &Search<'_>,
    search_terms: &[&str],
    limit: usize,
) -> Result<(), Value> {
    if fallback_ids.is_empty() {
        return Ok(());
    }
    if ids.is_empty() {
        *ids = fallback_ids;
        ids.truncate(limit);
        return Ok(());
    }
    let mut seen: HashSet<String> = ids.iter().cloned().collect();
    let mut added = false;
    for fid in fallback_ids {
        if seen.insert(fid.clone()) {
            ids.push(fid);
            added = true;
        }
    }
    if !added {
        ids.truncate(limit);
        return Ok(());
    }

    let (sort_expr, _) = sort_key_sql(cols, options);
    let need_relevance = options.sort.is_none();
    let is_text_sort = matches!(
        options.sort,
        Some(SortField::Sender | SortField::Subject | SortField::Recipient)
    );
    let sort_text_expr = if is_text_sort { sort_expr } else { "''" };
    let from_addr_col = if cols.has_from_address {
        "COALESCE(m.from_address, '')"
    } else {
        "''"
    };
    let from_disp_col = if cols.has_from_display_name {
        "COALESCE(m.from_display_name, '')"
    } else {
        "''"
    };
    let row_sql = if need_relevance {
        format!(
            "SELECT m.list_sort_ts, {sort_text_expr}, COALESCE(m.subject, ''), COALESCE(m.from_addr, ''), {from_addr_col}, {from_disp_col}
             FROM main.messages m WHERE m.id COLLATE BINARY = ?1"
        )
    } else {
        format!(
            "SELECT m.list_sort_ts, {sort_text_expr}
             FROM main.messages m WHERE m.id COLLATE BINARY = ?1"
        )
    };
    let mut row_stmt = tx
        .prepare_cached(&row_sql)
        .map_err(|err| map_db_err(err, "mail_db", "Search sort failed."))?;
    let mut fts_weight_stmt = if need_relevance && has_fts {
        Some(
            tx.prepare_cached(
                "SELECT MAX(CASE field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END)
                 FROM main.message_fts
                 WHERE message_id = ?1 AND term >= ?2 AND term < ?3",
            )
            .map_err(|err| map_db_err(err, "search_index", "Search relevance failed."))?,
        )
    } else {
        None
    };

    let term_bounds: Vec<(&str, String, String)> = if need_relevance {
        search_terms
            .iter()
            .take(16)
            .map(|&term| (term, prefix_upper(term), fold_nfc_lower(term)))
            .collect()
    } else {
        Vec::new()
    };

    struct SortEntry {
        id: String,
        relevance: i64,
        ts: i64,
        sort_text: String,
    }

    let mut entries: Vec<SortEntry> = Vec::with_capacity(ids.len());
    for id in ids.drain(..) {
        if need_relevance {
            let (ts, sort_text, subject, from_addr, from_address, from_display_name) = row_stmt
                .query_row([&id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                })
                .unwrap_or_default();
            let can_use_fts = !dirty_set.contains(id.as_str());
            let mut relevance = 0i64;
            for (term, upper, folded_term) in &term_bounds {
                let fts_w = if can_use_fts {
                    fts_weight_stmt
                        .as_mut()
                        .and_then(|stmt| {
                            stmt.query_row(params![&id, term, upper], |r| {
                                r.get::<_, Option<i64>>(0)
                            })
                            .ok()
                            .flatten()
                        })
                        .unwrap_or(0)
                } else {
                    0
                };
                if fts_w > 0 {
                    relevance += fts_w;
                } else if term_matches_field(&subject, term, folded_term) {
                    relevance += 6;
                } else if term_matches_field(&from_addr, term, folded_term)
                    || term_matches_field(&from_address, term, folded_term)
                    || term_matches_field(&from_display_name, term, folded_term)
                {
                    relevance += 4;
                } else {
                    relevance += 1;
                }
            }
            entries.push(SortEntry {
                id,
                relevance,
                ts,
                sort_text,
            });
        } else {
            let (ts, sort_text) = row_stmt
                .query_row([&id], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap_or_default();
            entries.push(SortEntry {
                id,
                relevance: 0,
                ts,
                sort_text,
            });
        }
    }

    let asc = options.sort.is_some() && options.ascending;
    entries.sort_by(|a, b| {
        if need_relevance {
            let rel = b.relevance.cmp(&a.relevance);
            if rel != std::cmp::Ordering::Equal {
                return rel;
            }
        }
        let key_ord = if is_text_sort {
            cmp_ascii_nocase(&a.sort_text, &b.sort_text)
        } else {
            a.ts.cmp(&b.ts)
        }
        .then_with(|| a.id.cmp(&b.id));
        if asc {
            key_ord
        } else {
            key_ord.reverse()
        }
    });
    entries.truncate(limit);
    *ids = entries.into_iter().map(|e| e.id).collect();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn like_fallback_ids(
    tx: &rusqlite::Transaction<'_>,
    cols: SummaryColumns,
    has_fts: bool,
    has_fts_doc: bool,
    options: &Search<'_>,
    terms: &[&str],
    exclude_indexed: bool,
    dirty_ids: &[String],
    filter_attachments: bool,
    attachment_kind: Option<AttachmentKindFilter>,
    limit: i64,
) -> Result<Vec<String>, Value> {
    #[cfg(test)]
    {
        TEST_LIKE_FALLBACK_CALLS.with(|c| c.set(c.get().saturating_add(1)));
        if !(exclude_indexed && dirty_ids.len() <= 500 && has_fts) {
            TEST_LIKE_FALLBACK_FULL_SCAN_CALLS.with(|c| c.set(c.get().saturating_add(1)));
        }
    }
    let mut bindings: Vec<morrow_sqlite_fts::Value> = Vec::new();
    let push_param =
        |bindings: &mut Vec<morrow_sqlite_fts::Value>, val: morrow_sqlite_fts::Value| -> String {
            bindings.push(val);
            format!("?{}", bindings.len())
        };
    let mut filters: Vec<String> = Vec::new();

    if exclude_indexed && dirty_ids.len() <= 500 {
        let dirty_clause = if dirty_ids.is_empty() {
            None
        } else {
            let phs: Vec<String> = dirty_ids
                .iter()
                .filter(|s| !s.is_empty())
                .map(|id| push_param(&mut bindings, id.to_owned().into()))
                .collect();
            (!phs.is_empty()).then(|| format!("m.id COLLATE BINARY IN ({})", phs.join(", ")))
        };
        if has_fts && has_fts_doc {
            let unindexed =
                "NOT EXISTS (SELECT 1 FROM main.message_fts_doc d WHERE d.message_id = m.id)";
            filters.push(match dirty_clause {
                Some(dc) => format!("({unindexed} OR {dc})"),
                None => unindexed.to_owned(),
            });
        } else if has_fts {
            let unindexed =
                "NOT EXISTS (SELECT 1 FROM main.message_fts f WHERE f.message_id = m.id)";
            filters.push(match dirty_clause {
                Some(dc) => format!("({unindexed} OR {dc})"),
                None => unindexed.to_owned(),
            });
        }
    }

    if let Some(account) = options.account.filter(|v| !v.is_empty()) {
        let p = push_param(&mut bindings, account.to_owned().into());
        filters.push(format!("m.account_id = {p}"));
    }
    if let Some(folder) = options.folder.filter(|v| !v.is_empty()) {
        let p = push_param(&mut bindings, folder.to_owned().into());
        filters.push(format!("m.folder_path = {p}"));
    }
    if options.date_from.is_some() || options.date_before.is_some() {
        filters.push("m.date_source IS NOT 'unknown'".to_owned());
        if let Some(date_from) = options.date_from {
            let p = push_param(&mut bindings, date_from.to_owned().into());
            filters.push(format!("julianday(m.date_iso) >= julianday({p})"));
        }
        if let Some(date_before) = options.date_before {
            let p = push_param(&mut bindings, date_before.to_owned().into());
            filters.push(format!("julianday(m.date_iso) < julianday({p})"));
        }
    }
    if options.filter_to_me {
        filters.push(
            "EXISTS (SELECT 1 FROM main.accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)"
                .to_owned(),
        );
    }
    if filter_attachments || attachment_kind.is_some() {
        push_attachment_filter_clause(
            &mut filters,
            &mut bindings,
            cols,
            filter_attachments,
            attachment_kind,
            "m.",
        );
    }

    let raw_words: Vec<&str> = if options.tokens.is_none() {
        options
            .query
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    let use_raw_words = raw_words.len() == terms.len();

    let mut term_pats: Vec<(String, Option<String>)> = Vec::with_capacity(terms.len());
    for (idx, term) in terms.iter().enumerate() {
        let pat = escape_like_pattern(term);
        let alt_pat = if use_raw_words {
            raw_words
                .get(idx)
                .copied()
                .filter(|raw| !raw.is_ascii() && *raw != *term)
                .map(escape_like_pattern)
        } else {
            None
        };
        term_pats.push((pat, alt_pat));
    }

    let build_field_like = |col_expr: &str, p_pat: &str, p_alt: Option<&str>| -> String {
        if let Some(pa) = p_alt {
            format!("({col_expr} LIKE {p_pat} ESCAPE '\\' OR {col_expr} LIKE {pa} ESCAPE '\\')")
        } else {
            format!("{col_expr} LIKE {p_pat} ESCAPE '\\'")
        }
    };

    let mut relevance_parts = Vec::with_capacity(term_pats.len());
    for (term_idx, (pat, alt_pat)) in term_pats.into_iter().enumerate() {
        let p_pat = push_param(&mut bindings, pat.into());
        let p_alt = alt_pat.map(|a| push_param(&mut bindings, a.into()));
        let p_alt_ref = p_alt.as_deref();

        let subj_cond = build_field_like("COALESCE(m.subject, '')", &p_pat, p_alt_ref);
        let mut sender_branches = vec![build_field_like(
            "COALESCE(m.from_addr, '')",
            &p_pat,
            p_alt_ref,
        )];
        if cols.has_from_address {
            sender_branches.push(build_field_like(
                "COALESCE(m.from_address, '')",
                &p_pat,
                p_alt_ref,
            ));
        }
        if cols.has_from_display_name {
            sender_branches.push(build_field_like(
                "COALESCE(m.from_display_name, '')",
                &p_pat,
                p_alt_ref,
            ));
        }
        let sender_cond = sender_branches.join(" OR ");

        let mut all_branches = vec![
            subj_cond.clone(),
            sender_cond.clone(),
            build_field_like("COALESCE(m.snippet, '')", &p_pat, p_alt_ref),
        ];
        if cols.has_text_body {
            all_branches.push(build_field_like(
                "COALESCE(m.text_body, '')",
                &p_pat,
                p_alt_ref,
            ));
        }
        if cols.has_html_body {
            all_branches.push(build_field_like(
                "COALESCE(m.html_body, '')",
                &p_pat,
                p_alt_ref,
            ));
        }
        if cols.has_attachments_json {
            let p_att = push_param(&mut bindings, fold_nfc_lower(terms[term_idx]).into());
            if cols.has_has_attachments {
                all_branches.push(format!(
                    "(m.has_attachments = 1 AND morrow_attachment_name_matches(COALESCE(m.attachments_json, '[]'), {p_att}) = 1)"
                ));
            } else {
                all_branches.push(format!(
                    "morrow_attachment_name_matches(COALESCE(m.attachments_json, '[]'), {p_att}) = 1"
                ));
            }
        }
        filters.push(format!("({})", all_branches.join(" OR ")));
        if options.sort.is_none() {
            relevance_parts.push(format!(
                "(CASE WHEN {subj_cond} THEN 6 WHEN ({sender_cond}) THEN 4 ELSE 1 END)"
            ));
        }
    }

    let (sort_key, collation) = sort_key_sql(cols, options);
    let direction = if options.sort.is_some() && options.ascending {
        "ASC"
    } else {
        "DESC"
    };
    let order = if options.sort.is_none() {
        let rel_expr = relevance_parts.join(" + ");
        format!(
            "({rel_expr}) DESC, {sort_key}{collation} {direction}, m.id COLLATE BINARY {direction}"
        )
    } else {
        format!("{sort_key}{collation} {direction}, m.id COLLATE BINARY {direction}")
    };
    let p_limit = push_param(&mut bindings, limit.into());
    let where_clause = filters.join(" AND ");
    let sql = format!(
        "SELECT m.id
         FROM main.messages m
         CROSS JOIN main.accounts connected ON connected.id = m.account_id
         WHERE {where_clause}
         ORDER BY {order}
         LIMIT {p_limit}"
    );
    let mut stmt = tx
        .prepare_cached(&sql)
        .map_err(|err| map_db_err(err, "search_index", "Search fallback query failed."))?;
    let rows = stmt
        .query_map(params_from_iter(&bindings), |row| row.get::<_, String>(0))
        .map_err(|err| map_db_err(err, "search_index", "Search fallback query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| map_db_err(err, "search_index", "Search fallback query failed."))?;
    Ok(rows)
}

fn push_attachment_filter_clause(
    filters: &mut Vec<String>,
    bindings: &mut Vec<morrow_sqlite_fts::Value>,
    cols: SummaryColumns,
    filter_attachments: bool,
    attachment_kind: Option<AttachmentKindFilter>,
    table_prefix: &str,
) {
    let push_param =
        |bindings: &mut Vec<morrow_sqlite_fts::Value>, val: morrow_sqlite_fts::Value| -> String {
            bindings.push(val);
            format!("?{}", bindings.len())
        };
    let is_draft_expr = if cols.has_is_draft {
        format!("COALESCE({table_prefix}is_draft, 0)")
    } else {
        "0".to_owned()
    };
    if let Some(kind) = attachment_kind {
        if cols.has_attachments_json {
            let pk = push_param(bindings, kind.as_key().to_owned().into());
            let kind_expr = format!(
                "CASE morrow_att_cache_has_kind({table_prefix}id, {pk}) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_has_kind({table_prefix}id, {is_draft_expr}, {table_prefix}attachments_json, {pk}) END = 1"
            );
            if cols.has_has_attachments {
                if kind == AttachmentKindFilter::All {
                    let not_inline_expr = format!(
                        "CASE morrow_att_cache_not_only_inline({table_prefix}id) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_not_only_inline({table_prefix}id, {is_draft_expr}, {table_prefix}attachments_json) END = 1"
                    );
                    filters.push(format!(
                        "{table_prefix}has_attachments = 1 AND ({not_inline_expr} OR {kind_expr})"
                    ));
                } else {
                    filters.push(format!("{table_prefix}has_attachments = 1 AND {kind_expr}"));
                }
            } else {
                filters.push(kind_expr);
            }
        } else {
            filters.push("0 = 1".to_owned());
        }
    } else if filter_attachments {
        if cols.has_has_attachments {
            if cols.has_attachments_json {
                filters.push(format!(
                    "{table_prefix}has_attachments = 1 AND CASE morrow_att_cache_not_only_inline({table_prefix}id) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_not_only_inline({table_prefix}id, {is_draft_expr}, {table_prefix}attachments_json) END = 1"
                ));
            } else {
                filters.push(format!("{table_prefix}has_attachments = 1"));
            }
        } else {
            filters.push("0 = 1".to_owned());
        }
    }
}

fn count_sql_placeholders(sql: &str) -> usize {
    let mut count = 0;
    let mut in_single = false;
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                if in_single && bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = !in_single;
            }
            b'?' if !in_single => count += 1,
            _ => {}
        }
        i += 1;
    }
    count
}

/// Injects an attachment filter clause directly into every materialized `messages m` CTE
/// generated by `morrow_sqlite_fts::build_query` so `LIMIT ?` is applied AFTER filtering.
/// Returns `true` if no attachment filter was needed or injection succeeded.
fn inject_attachment_filter_into_fts_query(
    planned: &mut morrow_sqlite_fts::Query,
    cols: SummaryColumns,
    filter_attachments: bool,
    attachment_kind: Option<AttachmentKindFilter>,
) -> bool {
    if !filter_attachments && attachment_kind.is_none() {
        return true;
    }
    const ANCHOR: &str = "CROSS JOIN accounts connected ON connected.id = m.account_id";
    let anchor_positions: Vec<usize> = planned
        .sql
        .match_indices(ANCHOR)
        .map(|(pos, _)| pos)
        .collect();
    if anchor_positions.is_empty() {
        return false;
    }

    let is_draft_expr = if cols.has_is_draft {
        "COALESCE(m.is_draft, 0)"
    } else {
        "0"
    };
    let (clause, extra_template): (String, Vec<morrow_sqlite_fts::Value>) =
        if let Some(kind) = attachment_kind {
            if cols.has_attachments_json {
                let kind_val: morrow_sqlite_fts::Value = kind.as_key().to_owned().into();
                let kind_expr = format!(
                    "CASE morrow_att_cache_has_kind(m.id, ?) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_has_kind(m.id, {is_draft_expr}, m.attachments_json, ?) END = 1"
                );
                if cols.has_has_attachments {
                    if kind == AttachmentKindFilter::All {
                        let not_inline_expr = format!(
                            "CASE morrow_att_cache_not_only_inline(m.id) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_not_only_inline(m.id, {is_draft_expr}, m.attachments_json) END = 1"
                        );
                        (
                            format!("m.has_attachments = 1 AND ({not_inline_expr} OR {kind_expr})"),
                            vec![kind_val.clone(), kind_val],
                        )
                    } else {
                        (
                            format!("m.has_attachments = 1 AND {kind_expr}"),
                            vec![kind_val.clone(), kind_val],
                        )
                    }
                } else {
                    (kind_expr, vec![kind_val.clone(), kind_val])
                }
            } else {
                ("0 = 1".to_owned(), Vec::new())
            }
        } else if cols.has_has_attachments {
            if cols.has_attachments_json {
                (
                    format!(
                        "m.has_attachments = 1 AND CASE morrow_att_cache_not_only_inline(m.id) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_not_only_inline(m.id, {is_draft_expr}, m.attachments_json) END = 1"
                    ),
                    Vec::new(),
                )
            } else {
                ("m.has_attachments = 1".to_owned(), Vec::new())
            }
        } else {
            ("0 = 1".to_owned(), Vec::new())
        };

    // Validate all insertion points before mutating SQL/bindings.
    let mut insertions: Vec<(usize, bool)> = Vec::with_capacity(anchor_positions.len());
    for anchor_pos in anchor_positions {
        let after_anchor = anchor_pos + ANCHOR.len();
        let Some(rel_order_pos) = planned.sql[after_anchor..].find("ORDER BY ") else {
            return false;
        };
        let order_pos = after_anchor + rel_order_pos;
        let has_where = planned.sql[after_anchor..order_pos].contains(" WHERE ");
        insertions.push((order_pos, has_where));
    }

    // Splice right-to-left so earlier byte offsets and placeholder counts remain valid.
    for (order_pos, has_where) in insertions.into_iter().rev() {
        let bind_idx = count_sql_placeholders(&planned.sql[..order_pos]);
        if bind_idx > planned.bindings.len() {
            return false;
        }
        let snippet = if has_where {
            format!(" AND ({clause}) ")
        } else {
            format!(" WHERE ({clause}) ")
        };
        planned.sql.insert_str(order_pos, &snippet);
        if !extra_template.is_empty() {
            planned
                .bindings
                .splice(bind_idx..bind_idx, extra_template.iter().cloned());
        }
    }
    true
}

fn parse_iso_utc_ms_for_search(iso: &str) -> Option<i64> {
    let s = iso.trim();
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix('z'))?;
    let (date_part, time_part) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, frac) = match time_part.split_once('.') {
        Some((h, f)) => (h, Some(f)),
        None => (time_part, None),
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let second: i64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let ms: i64 = match frac {
        None => 0,
        Some(f) if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) => return None,
        Some(f) => {
            let mut val: i64 = 0;
            let bytes = f.as_bytes();
            for i in 0..3 {
                val = val * 10 + i64::from(bytes.get(i).copied().unwrap_or(b'0') - b'0');
            }
            val
        }
    };
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    secs.checked_mul(1_000)?.checked_add(ms)
}

fn resolve_epoch_ms_date_bounds(
    tx: &rusqlite::Transaction<'_>,
    cols: SummaryColumns,
    options: &Search<'_>,
) -> (Option<i64>, Option<i64>) {
    if options.date_from.is_none() && options.date_before.is_none() {
        return (None, None);
    }
    let from_ms = options.date_from.and_then(parse_iso_utc_ms_for_search);
    let before_ms = options.date_before.and_then(parse_iso_utc_ms_for_search);
    if (options.date_from.is_some() && from_ms.is_none())
        || (options.date_before.is_some() && before_ms.is_none())
    {
        return (None, None);
    }
    let date_source_pred = if cols.has_date_source {
        "date_source IS NOT 'unknown' AND "
    } else {
        ""
    };
    let check_sql = format!(
        "SELECT EXISTS (SELECT 1 FROM main.messages WHERE {date_source_pred}list_sort_ts < 100000000000 AND date_iso >= '1974-01-01' LIMIT 1)"
    );
    let non_epoch: i64 = tx
        .prepare_cached(&check_sql)
        .and_then(|mut stmt| stmt.query_row([], |r| r.get(0)))
        .unwrap_or(1);
    if non_epoch == 0 {
        (from_ms, before_ms)
    } else {
        (None, None)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_WARM_ATTACHMENT_AFTER_FETCH_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

fn warm_attachment_meta_cache(
    tx: &rusqlite::Transaction<'_>,
    cols: SummaryColumns,
    cache_arc: &Arc<Mutex<AttachmentMetaCache>>,
    data_version: i64,
) -> Result<bool, Value> {
    if !cols.has_has_attachments || !cols.has_attachments_json {
        return Ok(false);
    }
    {
        let Ok(guard) = cache_arc.lock() else {
            return Ok(false);
        };
        if guard.warm_data_version == Some(data_version) {
            return Ok(!guard.overflowed);
        }
    }

    let date_unknown_expr = if cols.has_date_source {
        "CASE WHEN m.date_source IS 'unknown' THEN 1 ELSE 0 END"
    } else {
        "0"
    };
    let is_draft_expr = if cols.has_is_draft {
        "COALESCE(m.is_draft, 0)"
    } else {
        "0"
    };
    let meta_sql = format!(
        "SELECT m.id, m.account_id, m.folder_path, m.list_sort_ts, {date_unknown_expr}, {is_draft_expr}
         FROM main.messages m
         CROSS JOIN main.accounts connected ON connected.id = m.account_id
         WHERE m.has_attachments = 1"
    );

    let mut missing: Vec<(String, u16, u16, i64, bool, bool)> = Vec::new();
    let cur_gen: u64;
    {
        let Ok(mut guard) = cache_arc.lock() else {
            return Ok(false);
        };
        if guard.warm_data_version == Some(data_version) {
            return Ok(!guard.overflowed);
        }
        guard.gen = guard.gen.wrapping_add(1).max(1);
        cur_gen = guard.gen;
        guard.warm_data_version = None;
        guard.uncacheable_ids.clear();
        guard.overflowed = false;

        let mut stmt = tx
            .prepare_cached(&meta_sql)
            .map_err(|err| map_db_err(err, "search_index", "Attachment metadata warm failed."))?;
        let mut rows = stmt
            .query([])
            .map_err(|err| map_db_err(err, "search_index", "Attachment metadata warm failed."))?;
        let mut count = 0_usize;
        while let Some(row) = rows
            .next()
            .map_err(|err| map_db_err(err, "search_index", "Attachment metadata warm failed."))?
        {
            count += 1;
            if count > ATTACHMENT_META_CACHE_MAX_ENTRIES {
                guard.overflowed = true;
                guard.entries.clear();
                guard.uncacheable_ids.clear();
                guard.warm_data_version = Some(data_version);
                return Ok(false);
            }
            let id: String = row.get(0).unwrap_or_default();
            let account_id: String = row.get(1).unwrap_or_default();
            let folder_path: String = row.get(2).unwrap_or_default();
            let list_sort_ts: i64 = row.get(3).unwrap_or(0);
            let date_unknown = row.get::<_, i64>(4).unwrap_or(0) != 0;
            let is_draft = row.get::<_, i64>(5).unwrap_or(0) != 0;

            let (Some(account_idx), Some(folder_idx)) = (
                guard.intern_account(&account_id),
                guard.intern_folder(&folder_path),
            ) else {
                guard.overflowed = true;
                guard.entries.clear();
                guard.uncacheable_ids.clear();
                guard.warm_data_version = Some(data_version);
                return Ok(false);
            };

            if let Some(entry) = guard.entries.get_mut(id.as_str()) {
                if !entry.volatile && !is_draft {
                    entry.account_idx = account_idx;
                    entry.folder_idx = folder_idx;
                    entry.list_sort_ts = list_sort_ts;
                    entry.date_unknown = date_unknown;
                    entry.gen = cur_gen;
                    continue;
                }
            }
            missing.push((id, account_idx, folder_idx, list_sort_ts, date_unknown, is_draft));
        }
    }

    // Fetch attachments_json only for newly discovered or volatile (draft) attachment rows.
    let mut parsed_new: Vec<(String, AttachmentMetaEntry, bool)> = Vec::with_capacity(missing.len());
    if !missing.is_empty() {
        let mut att_stmt = tx
            .prepare_cached("SELECT attachments_json FROM main.messages WHERE id COLLATE BINARY = ?1")
            .map_err(|err| map_db_err(err, "search_index", "Attachment metadata fetch failed."))?;
        for (id, account_idx, folder_idx, list_sort_ts, date_unknown, is_draft) in missing {
            let raw: Option<String> = att_stmt
                .query_row([&id], |r| r.get(0))
                .optional()
                .map_err(|err| map_db_err(err, "search_index", "Attachment metadata fetch failed."))?
                .flatten();
            let (mut entry, cacheable) = parse_attachment_meta(raw.as_deref(), is_draft);
            entry.account_idx = account_idx;
            entry.folder_idx = folder_idx;
            entry.list_sort_ts = list_sort_ts;
            entry.date_unknown = date_unknown;
            entry.gen = cur_gen;
            parsed_new.push((id, entry, cacheable));
        }
    }

    #[cfg(test)]
    TEST_WARM_ATTACHMENT_AFTER_FETCH_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });

    let Ok(mut guard) = cache_arc.lock() else {
        return Ok(false);
    };
    if guard.gen != cur_gen {
        return Ok(!guard.overflowed && guard.warm_data_version == Some(data_version));
    }
    for (id, entry, cacheable) in parsed_new {
        if cacheable {
            guard.entries.insert(id.into_boxed_str(), entry);
        } else {
            guard.entries.remove(id.as_str());
            guard.uncacheable_ids.push(id.into_boxed_str());
            if guard.uncacheable_ids.len() > ATTACHMENT_META_MAX_UNCACHEABLE {
                guard.overflowed = true;
                guard.entries.clear();
                guard.uncacheable_ids.clear();
                guard.warm_data_version = Some(data_version);
                return Ok(false);
            }
        }
    }
    guard.entries.retain(|_, entry| entry.gen == cur_gen);
    guard.warm_data_version = Some(data_version);
    Ok(!guard.overflowed)
}

#[allow(clippy::too_many_arguments)]
fn attachment_filename_search_ids(
    tx: &rusqlite::Transaction<'_>,
    cols: SummaryColumns,
    att_cache: Option<&Arc<Mutex<AttachmentMetaCache>>>,
    data_version: Option<i64>,
    options: &Search<'_>,
    terms: &[&str],
    filter_attachments: bool,
    attachment_kind: Option<AttachmentKindFilter>,
    limit: i64,
) -> Result<Vec<String>, Value> {
    if !cols.has_attachments_json {
        return Ok(Vec::new());
    }
    let folded_query = fold_nfc_lower(options.query.trim());
    let folded_terms: Vec<String> = terms.iter().map(|t| fold_nfc_lower(t)).collect();
    if folded_terms.is_empty() && folded_query.is_empty() {
        return Ok(Vec::new());
    }
    let (date_from_ms, date_before_ms) = resolve_epoch_ms_date_bounds(tx, cols, options);
    let can_filter_dates_in_mem = (options.date_from.is_none() || date_from_ms.is_some())
        && (options.date_before.is_none() || date_before_ms.is_some());

    // Fast path: warm bounded AttachmentMetaCache in Rust memory (< 0.2 ms, 0 SQLite full scan).
    if can_filter_dates_in_mem {
        if let (Some(cache_arc), Some(dv)) = (att_cache, data_version) {
            if warm_attachment_meta_cache(tx, cols, cache_arc, dv)? {
                let (mut matched_mem, uncacheable_ids): (Vec<(i64, String)>, Vec<String>) = {
                    let Ok(guard) = cache_arc.lock() else {
                        return Ok(Vec::new());
                    };
                    let mut mem_possible = true;
                    let want_account = match options.account.filter(|v| !v.is_empty()) {
                        Some(acct) => match guard.find_account(acct) {
                            Some(idx) => Some(idx),
                            None => {
                                if guard.uncacheable_ids.is_empty() {
                                    return Ok(Vec::new());
                                }
                                mem_possible = false;
                                None
                            }
                        },
                        None => None,
                    };
                    let want_folder = match options.folder.filter(|v| !v.is_empty()) {
                        Some(folder) => match guard.find_folder(folder) {
                            Some(idx) => Some(idx),
                            None => {
                                if guard.uncacheable_ids.is_empty() {
                                    return Ok(Vec::new());
                                }
                                mem_possible = false;
                                None
                            }
                        },
                        None => None,
                    };
                    let has_date_filter = date_from_ms.is_some() || date_before_ms.is_some();
                    let mut hits: Vec<(i64, String)> = Vec::new();
                    if mem_possible {
                        for (id, entry) in &guard.entries {
                            if entry.gen != guard.gen || guard.gen == 0 {
                                continue;
                            }
                            if let Some(acct_idx) = want_account {
                                if entry.account_idx != acct_idx {
                                    continue;
                                }
                            }
                            if let Some(folder_idx) = want_folder {
                                if entry.folder_idx != folder_idx {
                                    continue;
                                }
                            }
                            if has_date_filter {
                                if entry.date_unknown {
                                    continue;
                                }
                                if let Some(from) = date_from_ms {
                                    if entry.list_sort_ts < from {
                                        continue;
                                    }
                                }
                                if let Some(before) = date_before_ms {
                                    if entry.list_sort_ts >= before {
                                        continue;
                                    }
                                }
                            }
                            if let Some(kind) = attachment_kind {
                                let ok = if kind == AttachmentKindFilter::All {
                                    entry.not_only_inline || (entry.kind_mask & ATT_KIND_ALL) != 0
                                } else {
                                    (entry.kind_mask & kind.bit()) != 0
                                };
                                if !ok {
                                    continue;
                                }
                            } else if filter_attachments && !entry.not_only_inline {
                                continue;
                            }
                            if entry.matches_terms(&folded_terms, &folded_query) {
                                hits.push((entry.list_sort_ts, id.to_string()));
                            }
                        }
                    }
                    let uncacheable: Vec<String> =
                        guard.uncacheable_ids.iter().map(|s| s.to_string()).collect();
                    (hits, uncacheable)
                };

                if !uncacheable_ids.is_empty() {
                    let terms_json =
                        serde_json::to_string(&folded_terms).unwrap_or_else(|_| "[]".to_owned());
                    for id in uncacheable_ids {
                        let mut bindings: Vec<morrow_sqlite_fts::Value> = vec![id.clone().into()];
                        let mut filters = vec!["m.id COLLATE BINARY = ?1".to_owned()];
                        let push_param = |b: &mut Vec<morrow_sqlite_fts::Value>,
                                          v: morrow_sqlite_fts::Value|
                         -> String {
                            b.push(v);
                            format!("?{}", b.len())
                        };
                        if let Some(account) = options.account.filter(|v| !v.is_empty()) {
                            let p = push_param(&mut bindings, account.to_owned().into());
                            filters.push(format!("m.account_id = {p}"));
                        }
                        if let Some(folder) = options.folder.filter(|v| !v.is_empty()) {
                            let p = push_param(&mut bindings, folder.to_owned().into());
                            filters.push(format!("m.folder_path = {p}"));
                        }
                        if date_from_ms.is_some() || date_before_ms.is_some() {
                            if cols.has_date_source {
                                filters.push("m.date_source IS NOT 'unknown'".to_owned());
                            }
                            if let Some(ms) = date_from_ms {
                                let p = push_param(&mut bindings, ms.into());
                                filters.push(format!("m.list_sort_ts >= {p}"));
                            }
                            if let Some(ms) = date_before_ms {
                                let p = push_param(&mut bindings, ms.into());
                                filters.push(format!("m.list_sort_ts < {p}"));
                            }
                        }
                        if filter_attachments || attachment_kind.is_some() {
                            push_attachment_filter_clause(
                                &mut filters,
                                &mut bindings,
                                cols,
                                filter_attachments,
                                attachment_kind,
                                "m.",
                            );
                        }
                        let p_terms = push_param(&mut bindings, terms_json.clone().into());
                        let p_query = push_param(&mut bindings, folded_query.clone().into());
                        filters.push(format!(
                            "morrow_attachment_name_matches_terms(m.attachments_json, {p_terms}, {p_query}) = 1"
                        ));
                        let sql = format!(
                            "SELECT m.list_sort_ts FROM main.messages m WHERE {}",
                            filters.join(" AND ")
                        );
                        if let Ok(Some(ts)) = tx
                            .prepare(&sql)
                            .and_then(|mut s| s.query_row(params_from_iter(&bindings), |r| r.get::<_, i64>(0)).optional())
                        {
                            matched_mem.push((ts, id));
                        }
                    }
                }

                if matched_mem.is_empty() {
                    return Ok(Vec::new());
                }

                let ascending = options.sort.is_some() && options.ascending;
                let limit_usize = limit.max(0) as usize;
                if !options.filter_to_me && matches!(options.sort, None | Some(SortField::Date)) {
                    matched_mem.sort_by(|a, b| {
                        let cmp = a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1));
                        if ascending { cmp } else { cmp.reverse() }
                    });
                    matched_mem.truncate(limit_usize);
                    return Ok(matched_mem.into_iter().map(|(_, id)| id).collect());
                }

                // Needs filter_to_me or non-date sort: query SQLite ONLY for matched IDs
                // in <= 400-ID chunks with per-chunk LIMIT and merge-sort in Rust so
                // large match sets never exceed SQLite's SQL variable limit.
                if limit_usize == 0 {
                    return Ok(Vec::new());
                }
                let (sort_key, collation) = sort_key_sql(cols, options);
                let direction = if ascending { "ASC" } else { "DESC" };
                let is_date_sort = matches!(options.sort, None | Some(SortField::Date));
                if is_date_sort {
                    let mut surviving: Vec<(i64, String)> = Vec::new();
                    for chunk in matched_mem.chunks(400) {
                        let mut bindings: Vec<morrow_sqlite_fts::Value> =
                            Vec::with_capacity(chunk.len() + 1);
                        let mut phs = Vec::with_capacity(chunk.len());
                        for (_, id) in chunk {
                            bindings.push(id.clone().into());
                            phs.push(format!("?{}", bindings.len()));
                        }
                        let mut filters =
                            vec![format!("m.id COLLATE BINARY IN ({})", phs.join(", "))];
                        if options.filter_to_me {
                            filters.push(
                                "EXISTS (SELECT 1 FROM main.accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)"
                                    .to_owned(),
                            );
                        }
                        bindings.push(limit.into());
                        let p_limit = format!("?{}", bindings.len());
                        let sql = format!(
                            "SELECT m.id, {sort_key} FROM main.messages m WHERE {} ORDER BY {sort_key}{collation} {direction}, m.id COLLATE BINARY {direction} LIMIT {p_limit}",
                            filters.join(" AND ")
                        );
                        let mut stmt = tx.prepare(&sql).map_err(|err| {
                            map_db_err(err, "search_index", "Attachment filename search failed.")
                        })?;
                        let rows = stmt
                            .query_map(params_from_iter(&bindings), |row| {
                                Ok((row.get::<_, i64>(1)?, row.get::<_, String>(0)?))
                            })
                            .map_err(|err| {
                                map_db_err(
                                    err,
                                    "search_index",
                                    "Attachment filename search failed.",
                                )
                            })?;
                        for row in rows {
                            surviving.push(row.map_err(|err| {
                                map_db_err(
                                    err,
                                    "search_index",
                                    "Attachment filename search failed.",
                                )
                            })?);
                        }
                    }
                    surviving.sort_by(|a, b| {
                        let cmp = a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1));
                        if ascending { cmp } else { cmp.reverse() }
                    });
                    surviving.truncate(limit_usize);
                    return Ok(surviving.into_iter().map(|(_, id)| id).collect());
                }

                let mut surviving: Vec<(String, String)> = Vec::new();
                for chunk in matched_mem.chunks(400) {
                    let mut bindings: Vec<morrow_sqlite_fts::Value> =
                        Vec::with_capacity(chunk.len() + 1);
                    let mut phs = Vec::with_capacity(chunk.len());
                    for (_, id) in chunk {
                        bindings.push(id.clone().into());
                        phs.push(format!("?{}", bindings.len()));
                    }
                    let mut filters = vec![format!("m.id COLLATE BINARY IN ({})", phs.join(", "))];
                    if options.filter_to_me {
                        filters.push(
                            "EXISTS (SELECT 1 FROM main.accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)"
                                .to_owned(),
                        );
                    }
                    bindings.push(limit.into());
                    let p_limit = format!("?{}", bindings.len());
                    let sql = format!(
                        "SELECT m.id, {sort_key} FROM main.messages m WHERE {} ORDER BY {sort_key}{collation} {direction}, m.id COLLATE BINARY {direction} LIMIT {p_limit}",
                        filters.join(" AND ")
                    );
                    let mut stmt = tx.prepare(&sql).map_err(|err| {
                        map_db_err(err, "search_index", "Attachment filename search failed.")
                    })?;
                    let rows = stmt
                        .query_map(params_from_iter(&bindings), |row| {
                            let id = row.get::<_, String>(0)?;
                            let key = row
                                .get::<_, Option<String>>(1)?
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            Ok((key, id))
                        })
                        .map_err(|err| {
                            map_db_err(err, "search_index", "Attachment filename search failed.")
                        })?;
                    for row in rows {
                        surviving.push(row.map_err(|err| {
                            map_db_err(err, "search_index", "Attachment filename search failed.")
                        })?);
                    }
                }
                surviving.sort_by(|a, b| {
                    let cmp = a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1));
                    if ascending { cmp } else { cmp.reverse() }
                });
                surviving.truncate(limit_usize);
                return Ok(surviving.into_iter().map(|(_, id)| id).collect());
            }
        }
    }

    // Cold / overflow / uncached fallback: CASE morrow_att_cache_match_terms short-circuits
    // before touching col-22 attachments_json overflow pages.
    let terms_json = serde_json::to_string(&folded_terms).unwrap_or_else(|_| "[]".to_owned());
    let mut bindings: Vec<morrow_sqlite_fts::Value> = Vec::new();
    let push_param =
        |bindings: &mut Vec<morrow_sqlite_fts::Value>, val: morrow_sqlite_fts::Value| -> String {
            bindings.push(val);
            format!("?{}", bindings.len())
        };
    let mut filters: Vec<String> = Vec::new();
    if cols.has_has_attachments {
        filters.push("m.has_attachments = 1".to_owned());
    } else {
        filters.push("m.attachments_json IS NOT NULL".to_owned());
        filters.push("m.attachments_json != ''".to_owned());
        filters.push("m.attachments_json != '[]'".to_owned());
    }

    if let Some(account) = options.account.filter(|v| !v.is_empty()) {
        let p = push_param(&mut bindings, account.to_owned().into());
        filters.push(format!("m.account_id = {p}"));
    }
    if let Some(folder) = options.folder.filter(|v| !v.is_empty()) {
        let p = push_param(&mut bindings, folder.to_owned().into());
        filters.push(format!("m.folder_path = {p}"));
    }
    if options.date_from.is_some() || options.date_before.is_some() {
        filters.push("m.date_source IS NOT 'unknown'".to_owned());
        if let Some(ms) = date_from_ms {
            let p = push_param(&mut bindings, ms.into());
            filters.push(format!("m.list_sort_ts >= {p}"));
        } else if let Some(date_from) = options.date_from {
            let p = push_param(&mut bindings, date_from.to_owned().into());
            filters.push(format!("julianday(m.date_iso) >= julianday({p})"));
        }
        if let Some(ms) = date_before_ms {
            let p = push_param(&mut bindings, ms.into());
            filters.push(format!("m.list_sort_ts < {p}"));
        } else if let Some(date_before) = options.date_before {
            let p = push_param(&mut bindings, date_before.to_owned().into());
            filters.push(format!("julianday(m.date_iso) < julianday({p})"));
        }
    }
    if options.filter_to_me {
        filters.push(
            "EXISTS (SELECT 1 FROM main.accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)"
                .to_owned(),
        );
    }
    if filter_attachments || attachment_kind.is_some() {
        push_attachment_filter_clause(
            &mut filters,
            &mut bindings,
            cols,
            filter_attachments,
            attachment_kind,
            "m.",
        );
    }
    let is_draft_expr = if cols.has_is_draft {
        "COALESCE(m.is_draft, 0)"
    } else {
        "0"
    };
    let p_terms = push_param(&mut bindings, terms_json.into());
    let p_query = push_param(&mut bindings, folded_query.into());
    filters.push(format!(
        "CASE morrow_att_cache_match_terms(m.id, {p_terms}, {p_query}) WHEN 1 THEN 1 WHEN 0 THEN 0 ELSE morrow_att_populate_and_match_terms(m.id, {is_draft_expr}, m.attachments_json, {p_terms}, {p_query}) END = 1"
    ));

    let (sort_key, collation) = sort_key_sql(cols, options);
    let direction = if options.sort.is_some() && options.ascending {
        "ASC"
    } else {
        "DESC"
    };
    let p_limit = push_param(&mut bindings, limit.into());
    let where_clause = filters.join(" AND ");
    let sql = format!(
        "SELECT m.id
         FROM main.messages m
         CROSS JOIN main.accounts connected ON connected.id = m.account_id
         WHERE {where_clause}
         ORDER BY {sort_key}{collation} {direction}, m.id COLLATE BINARY {direction}
         LIMIT {p_limit}"
    );
    let mut stmt = tx
        .prepare_cached(&sql)
        .map_err(|err| map_db_err(err, "search_index", "Attachment filename search failed."))?;
    let rows = stmt
        .query_map(params_from_iter(&bindings), |row| row.get::<_, String>(0))
        .map_err(|err| map_db_err(err, "search_index", "Attachment filename search failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| map_db_err(err, "search_index", "Attachment filename search failed."))?;
    Ok(rows)
}

fn filter_search_ids_by_attachments(
    tx: &rusqlite::Transaction<'_>,
    cols: SummaryColumns,
    ids: &mut Vec<String>,
    filter_attachments: bool,
    attachment_kind: Option<AttachmentKindFilter>,
) -> Result<(), Value> {
    if ids.is_empty() || (!filter_attachments && attachment_kind.is_none()) {
        return Ok(());
    }
    let mut allowed: HashSet<String> = HashSet::new();
    for chunk in ids.chunks(400) {
        let mut bindings: Vec<morrow_sqlite_fts::Value> = Vec::with_capacity(chunk.len() + 2);
        let mut phs = Vec::with_capacity(chunk.len());
        for id in chunk {
            bindings.push(id.clone().into());
            phs.push(format!("?{}", bindings.len()));
        }
        let mut filters = vec![format!("id COLLATE BINARY IN ({})", phs.join(", "))];
        push_attachment_filter_clause(
            &mut filters,
            &mut bindings,
            cols,
            filter_attachments,
            attachment_kind,
            "",
        );
        let sql = format!(
            "SELECT id FROM main.messages WHERE {}",
            filters.join(" AND ")
        );
        let mut stmt = tx
            .prepare(&sql)
            .map_err(|err| map_db_err(err, "search_index", "Attachment filter query failed."))?;
        let rows = stmt
            .query_map(params_from_iter(&bindings), |row| row.get::<_, String>(0))
            .map_err(|err| map_db_err(err, "search_index", "Attachment filter query failed."))?;
        for row in rows {
            let id = row.map_err(|err| {
                map_db_err(err, "search_index", "Attachment filter query failed.")
            })?;
            allowed.insert(id);
        }
    }
    ids.retain(|id| allowed.contains(id));
    Ok(())
}

fn has_missing_fts_doc(db: &Connection) -> bool {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.messages m LEFT JOIN main.message_fts_doc d ON d.message_id = m.id WHERE d.message_id IS NULL LIMIT 1)",
        [],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn find_folded_match_byte_offset(text: &str, needles: &[&str]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for &needle in needles {
        if needle.is_empty() {
            continue;
        }
        let found = if needle.is_ascii() {
            let nb = needle.as_bytes();
            text.as_bytes()
                .windows(nb.len())
                .position(|w| w.eq_ignore_ascii_case(nb))
        } else {
            // Bounded-chunk scan for non-ASCII needles without allocating a full folded copy.
            let chunk_size = 4096_usize;
            let overlap = needle.len().max(256);
            let mut offset = 0_usize;
            let mut hit = None;
            while offset < text.len() {
                let raw_end = (offset + chunk_size).min(text.len());
                let mut end = raw_end;
                while end < text.len() && !text.is_char_boundary(end) {
                    end += 1;
                }
                let slice = &text[offset..end];
                if literal_contains_folded(slice, needle) {
                    // Narrow to the approximate byte position inside this small <= 4 KiB chunk.
                    let folded = fold_nfc_lower(slice);
                    if let Some(pos) = folded.find(needle) {
                        hit = Some(offset + pos.min(slice.len()));
                    } else {
                        hit = Some(offset);
                    }
                    break;
                }
                if end >= text.len() {
                    break;
                }
                let mut next = end.saturating_sub(overlap);
                while next < end && !text.is_char_boundary(next) {
                    next += 1;
                }
                if next <= offset {
                    next = end;
                }
                offset = next;
            }
            hit
        };
        if let Some(pos) = found {
            best = Some(best.map_or(pos, |cur| cur.min(pos)));
        }
    }
    best
}

fn build_search_excerpt_windowed(text: &str, needles: &[&str], max_chars: usize) -> String {
    if text.len() <= 2048 {
        return build_search_excerpt(text, needles, max_chars);
    }
    let anchor = find_folded_match_byte_offset(text, needles).unwrap_or(0);
    let before_bytes = (max_chars * 2).max(512);
    let after_bytes = (max_chars * 8).max(1536);

    let mut win_start = anchor.saturating_sub(before_bytes);
    while win_start > 0 && !text.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = anchor.saturating_add(after_bytes).min(text.len());
    while win_end < text.len() && !text.is_char_boundary(win_end) {
        win_end += 1;
    }

    let has_leading = text[..win_start].chars().any(|c| !c.is_whitespace());
    let has_trailing = text[win_end..].chars().any(|c| !c.is_whitespace());
    let mut excerpt = build_search_excerpt(&text[win_start..win_end], needles, max_chars);
    if excerpt.is_empty() {
        return excerpt;
    }
    if has_leading && !excerpt.starts_with('…') {
        excerpt.insert(0, '…');
    }
    if has_trailing && !excerpt.ends_with('…') {
        excerpt.push('…');
    }
    if excerpt.chars().count() > max_chars {
        let keep = max_chars.saturating_sub(1);
        let cut = excerpt
            .char_indices()
            .nth(keep)
            .map_or(excerpt.len(), |(idx, _)| idx);
        let mut trimmed = excerpt[..cut].to_owned();
        trimmed.push('…');
        return trimmed;
    }
    excerpt
}

fn build_fts_doc_preview(
    subject: &str,
    sender: &str,
    body: &str,
    needles: &[&str],
) -> Option<Value> {
    if needles.is_empty() {
        return None;
    }
    let matches_any = |text: &str| -> bool {
        if text.trim().is_empty() {
            return false;
        }
        needles
            .iter()
            .any(|n| !n.is_empty() && literal_contains_folded(text, n))
    };

    let (field, source) = if matches_any(subject) {
        ("subject", subject)
    } else if matches_any(sender) {
        ("sender", sender)
    } else if matches_any(body) {
        ("body", body)
    } else {
        return None;
    };

    let excerpt = build_search_excerpt_windowed(source, needles, 240);
    if excerpt.is_empty() {
        return None;
    }
    Some(json!({
        "field": field,
        "text": excerpt,
    }))
}

pub fn handle_open_email(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
    allow_thread: bool,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_open_email_with_db(&db, payload, allow_thread)
}

pub(crate) fn handle_open_email_with_db(
    db: &Connection,
    payload: &Value,
    allow_thread: bool,
) -> Result<Value, Value> {
    let email_id = payload["emailId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("email-gone", "That message is no longer in the mailbox."))?;
    let account_id = payload["accountId"].as_str().filter(|s| !s.is_empty());
    let mut email = read_full_email(db, account_id, email_id)?.ok_or_else(|| {
        error_envelope("email-gone", "That message is no longer in this mailbox.")
    })?;
    if payload["cacheOnly"] == true
        && email["bodyComplete"] == false
        && email["bodyWarning"].as_str().unwrap_or_default().is_empty()
    {
        email["bodyWarning"] =
            json!("Only downloaded content is shown. Use Retry download for the complete message.");
    }
    let mut members = Vec::new();
    if allow_thread && payload["includeThread"] != false {
        if let Some(thread_id) = email["threadId"].as_str().filter(|s| !s.is_empty()) {
            let acct = email["accountId"].as_str().unwrap_or_default();
            members = read_thread(db, acct, thread_id)?;
        }
    }
    Ok(json!({
        "email": email,
        "isThread": allow_thread && members.len() > 1,
        "threadMessages": members,
    }))
}

pub(crate) fn email_has_reply_headers(db: &Connection, account_id: &str, email_id: &str) -> bool {
    let open_caps = open_schema_caps_for_conn(db);
    if account_id.is_empty()
        || email_id.is_empty()
        || !open_caps.has_messages
        || !summary_cols_for_conn(db).has_recipient_headers_json
    {
        return false;
    }
    let raw: Option<Option<String>> = db
        .query_row(
            "SELECT recipient_headers_json
             FROM main.messages
             WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2
             LIMIT 1",
            params![email_id, account_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(Some(json_str)) = raw else {
        return false;
    };
    serde_json::from_str::<Value>(&json_str)
        .ok()
        .and_then(|v| v.get("replyTo").and_then(Value::as_array).map(|_| ()))
        .is_some()
}

pub(crate) fn email_remote_fetch_target(
    db: &Connection,
    account_id: &str,
    email_id: &str,
) -> Option<(String, bool)> {
    let open_caps = open_schema_caps_for_conn(db);
    if account_id.is_empty()
        || email_id.is_empty()
        || !open_caps.has_accounts
        || !open_caps.has_messages
    {
        return None;
    }
    let cols = summary_cols_for_conn(db);
    let gid_col = if cols.has_gmail_id {
        "m.gmail_id"
    } else {
        "NULL"
    };
    let uid_col = if open_caps.has_messages_uid {
        "COALESCE(m.uid, 0)"
    } else {
        "0"
    };
    let pending_col = if cols.has_draft_pending {
        "COALESCE(m.draft_pending, 0)"
    } else {
        "0"
    };
    let transport_col = if open_caps.has_accounts_mail_transport {
        "COALESCE(a.mail_transport, 'imap')"
    } else {
        "'imap'"
    };
    let imap_host_col = if open_caps.has_accounts_imap_host {
        "COALESCE(a.imap_host, '')"
    } else {
        "''"
    };
    let sql = format!(
        "SELECT {pending_col}, {uid_col}, {gid_col}, {transport_col}, {imap_host_col}
         FROM main.messages m
         JOIN main.accounts a ON a.id COLLATE BINARY = m.account_id
         WHERE m.id COLLATE BINARY = ?1 AND m.account_id COLLATE BINARY = ?2
         LIMIT 1"
    );
    let row = db
        .query_row(&sql, params![email_id, account_id], |r| {
            Ok((
                r.get::<_, i64>(0)? != 0,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .optional()
        .ok()??;
    if row.0 {
        return None;
    }
    if row.3 == "gmail_api" {
        let gid_ok = row.2.as_deref().is_some_and(|s| !s.trim().is_empty());
        return gid_ok.then(|| (account_id.to_owned(), true));
    }
    let has_imap_target =
        !row.4.trim().is_empty() || std::env::var_os("MORROW_TEST_IMAP_PORT").is_some();
    (row.1 > 0 && has_imap_target).then(|| (account_id.to_owned(), false))
}

pub(crate) fn is_batch_read_cached_body_payload(payload: &Value) -> bool {
    let has_single_id = payload["emailId"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty());
    !has_single_id
        && payload
            .get("emailIds")
            .and_then(Value::as_array)
            .is_some()
}

fn measure_cached_body_bytes(
    db: &Connection,
    account_id: &str,
    email_id: &str,
) -> Result<Option<usize>, Value> {
    let total_bytes: Option<i64> = db
        .prepare_cached(
            "SELECT COALESCE(octet_length(html_body), 0)
                  + COALESCE(octet_length(text_body), 0)
             FROM main.messages
             WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2",
        )
        .map_err(|err| map_db_err(err, "mail_db", "Cached body size lookup failed."))?
        .query_row(params![email_id, account_id], |row| row.get(0))
        .optional()
        .map_err(|err| map_db_err(err, "mail_db", "Cached body size lookup failed."))?;
    Ok(total_bytes.map(|n| usize::try_from(n.max(0)).unwrap_or(usize::MAX)))
}

fn measure_cached_body_bytes_batch(
    db: &Connection,
    account_id: &str,
    email_ids: &[&str],
) -> Result<HashMap<String, usize>, Value> {
    let mut sizes = HashMap::with_capacity(email_ids.len());
    if email_ids.is_empty() {
        return Ok(sizes);
    }
    if email_ids.len() == 1 {
        if let Some(bytes) = measure_cached_body_bytes(db, account_id, email_ids[0])? {
            sizes.insert(email_ids[0].to_owned(), bytes);
        }
        return Ok(sizes);
    }
    let placeholders = (0..email_ids.len())
        .map(|idx| format!("?{}", idx + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT id,
                COALESCE(octet_length(html_body), 0)
              + COALESCE(octet_length(text_body), 0)
         FROM main.messages
         WHERE account_id COLLATE BINARY = ?1
           AND id COLLATE BINARY IN ({placeholders})"
    );
    let mut stmt = db
        .prepare_cached(&sql)
        .map_err(|err| map_db_err(err, "mail_db", "Cached body size lookup failed."))?;
    let mut rows = stmt
        .query(params_from_iter(
            std::iter::once(account_id).chain(email_ids.iter().copied()),
        ))
        .map_err(|err| map_db_err(err, "mail_db", "Cached body size lookup failed."))?;
    while let Some(row) = rows
        .next()
        .map_err(|err| map_db_err(err, "mail_db", "Cached body size lookup failed."))?
    {
        let id: String = row.get(0).unwrap_or_default();
        let n: i64 = row.get(1).unwrap_or(0);
        if !id.is_empty() {
            sizes.insert(id, usize::try_from(n.max(0)).unwrap_or(usize::MAX));
        }
    }
    Ok(sizes)
}

fn warm_oversize_body_page_cache(
    db: &Connection,
    account_id: &str,
    email_id: &str,
) -> Result<(), Value> {
    // Touch the tail character of each body column so SQLite traverses overflow pages into the
    // page cache without allocating multi-megabyte strings in Rust or JS.
    let _tail: Option<(String, String)> = db
        .prepare_cached(
            "SELECT substr(COALESCE(html_body, ''), -1, 1),
                    substr(COALESCE(text_body, ''), -1, 1)
             FROM main.messages
             WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2",
        )
        .map_err(|err| map_db_err(err, "mail_db", "Oversize body page-cache warm failed."))?
        .query_row(params![email_id, account_id], |row| {
            Ok((
                row.get::<_, String>(0).unwrap_or_default(),
                row.get::<_, String>(1).unwrap_or_default(),
            ))
        })
        .optional()
        .map_err(|err| map_db_err(err, "mail_db", "Oversize body page-cache warm failed."))?;
    Ok(())
}

fn active_request_cancel_token() -> Option<CancelToken> {
    super::ACTIVE_REQUEST_CANCEL_TOKEN.with(|cell| cell.borrow().clone())
}

fn read_cached_body_batch_with_db(
    db: &Connection,
    payload: &Value,
    cancel_token: Option<&CancelToken>,
) -> Result<Value, Value> {
    if cancel_token.is_some_and(CancelToken::is_cancelled) {
        return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
    }
    if let Some(epoch_val) = payload.get("bodyEpoch").filter(|v| !v.is_null()) {
        if epoch_val.as_i64() != Some(0) {
            return Err(error_envelope(
                "message_changed",
                "The mailbox connection changed. Reopen the message.",
            ));
        }
    }
    let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
        return Err(error_envelope(
            "email-gone",
            "That message is no longer in this mailbox.",
        ));
    };
    let raw_ids = payload
        .get("emailIds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut seen: HashSet<&str> = HashSet::new();
    let mut selected_ids: Vec<&str> = Vec::with_capacity(READ_CACHED_BODY_BATCH_MAX_ITEMS);
    let mut truncated = false;
    for raw in raw_ids {
        let Some(id) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(id) {
            continue;
        }
        if selected_ids.len() >= READ_CACHED_BODY_BATCH_MAX_ITEMS {
            truncated = true;
            break;
        }
        selected_ids.push(id);
    }

    let mut bodies: Vec<Value> = Vec::with_capacity(selected_ids.len());
    if !selected_ids.is_empty() {
        let measured = measure_cached_body_bytes_batch(db, account_id, &selected_ids)?;
        if cancel_token.is_some_and(CancelToken::is_cancelled) {
            return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
        }
        let normal_ids: Vec<&str> = selected_ids
            .iter()
            .copied()
            .filter(|id| {
                measured
                    .get(*id)
                    .is_some_and(|&total_bytes| total_bytes <= READ_CACHED_BODY_MAX_BYTES_PER_ITEM)
            })
            .collect();
        let mut fetched_by_id = if normal_ids.is_empty() {
            HashMap::new()
        } else {
            read_full_emails_batch(db, account_id, &normal_ids)?
        };
        for email_id in selected_ids {
            if cancel_token.is_some_and(CancelToken::is_cancelled) {
                return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
            }
            let Some(&total_bytes) = measured.get(email_id) else {
                continue;
            };
            if total_bytes > READ_CACHED_BODY_MAX_BYTES_PER_ITEM {
                warm_oversize_body_page_cache(db, account_id, email_id)?;
                bodies.push(json!({
                    "id": email_id,
                    "accountId": account_id,
                    "oversizeSkipped": true,
                    "byteLength": total_bytes,
                    "pageCacheWarmed": true,
                }));
                continue;
            }
            let Some(mut email) = fetched_by_id.remove(email_id) else {
                continue;
            };
            if let Some(obj) = email.as_object_mut() {
                obj.insert("byteLength".to_owned(), json!(total_bytes));
                obj.insert("oversizeSkipped".to_owned(), json!(false));
            }
            bodies.push(email);
        }
    }

    Ok(json!({
        "accountId": account_id,
        "bodies": bodies,
        "batchLimit": READ_CACHED_BODY_BATCH_MAX_ITEMS,
        "maxBytesPerItem": READ_CACHED_BODY_MAX_BYTES_PER_ITEM,
        "truncated": truncated,
    }))
}

pub fn handle_read_cached_body(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    if payload.get("contextOwners").is_some() {
        return Err(error_envelope(
            "invalid_context",
            "This reviewed message action is invalid. Close it and review the messages again.",
        ));
    }
    let db = open_mail_db(effects, directory)?;
    handle_read_cached_body_with_db(&db, payload)
}

pub(crate) fn handle_read_cached_body_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let cancel_token = active_request_cancel_token();
    handle_read_cached_body_with_db_cancellable(db, payload, cancel_token.as_ref())
}

pub(crate) fn handle_read_cached_body_with_db_cancellable(
    db: &Connection,
    payload: &Value,
    cancel_token: Option<&CancelToken>,
) -> Result<Value, Value> {
    if payload.get("contextOwners").is_some() {
        return Err(error_envelope(
            "invalid_context",
            "This reviewed message action is invalid. Close it and review the messages again.",
        ));
    }
    if is_batch_read_cached_body_payload(payload) {
        return read_cached_body_batch_with_db(db, payload, cancel_token);
    }
    if cancel_token.is_some_and(CancelToken::is_cancelled) {
        return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
    }
    let account_id = payload["accountId"].as_str().filter(|s| !s.is_empty());
    let email_id = payload["emailId"].as_str().filter(|s| !s.is_empty());
    let (Some(account_id), Some(email_id)) = (account_id, email_id) else {
        return Err(error_envelope(
            "email-gone",
            "That message is no longer in this mailbox.",
        ));
    };
    let Some(email) = read_full_email(db, Some(account_id), email_id)? else {
        return Err(error_envelope(
            "email-gone",
            "That message is no longer in this mailbox.",
        ));
    };
    if payload["bodyEpoch"].as_i64() != Some(0) {
        return Err(error_envelope(
            "message_changed",
            "The mailbox connection changed. Reopen the message.",
        ));
    }
    Ok(json!({ "email": email }))
}

/// Executes `mail:readCachedBody` against [`MailDbEngine`], routing optional `emailIds`
/// neighbor prefetch batches exclusively to [`ReadLane::Pooled`] with cooperative cancellation
/// so prefetching never contends with [`ReadLane::Fast`].
pub(crate) fn handle_read_cached_body_with_engine(
    engine: &MailDbEngine,
    cancel_token: Option<&CancelToken>,
    payload: &Value,
) -> Result<Value, Value> {
    let lane = if is_batch_read_cached_body_payload(payload) {
        ReadLane::Pooled
    } else {
        ReadLane::Fast
    };
    handle_read_cached_body_with_engine_lane(engine, lane, cancel_token, payload)
}

/// Executes `mail:readCachedBody` against [`MailDbEngine`] on an explicit [`ReadLane`]
/// (e.g. [`ReadLane::Pooled`] for `Window::Compose` slow-lane isolation), installing
/// [`ActiveEngineSchemaGuard`] inside the checkout closure and preserving `SELECT 1`
/// `sqlite3_interrupt` draining on cancelled checkouts.
pub(crate) fn handle_read_cached_body_with_engine_lane(
    engine: &MailDbEngine,
    lane: ReadLane,
    cancel_token: Option<&CancelToken>,
    payload: &Value,
) -> Result<Value, Value> {
    if payload.get("contextOwners").is_some() {
        return Err(error_envelope(
            "invalid_context",
            "This reviewed message action is invalid. Close it and review the messages again.",
        ));
    }
    let scoped_cancel = active_request_cancel_token();
    let effective_cancel = cancel_token.or(scoped_cancel.as_ref());
    if effective_cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."));
    }
    let engine_res = engine.read(lane, effective_cancel, |conn| {
        let out = match ActiveEngineSchemaGuard::enter(engine, conn, effective_cancel) {
            Ok(_schema_guard) => {
                handle_read_cached_body_with_db_cancellable(conn, payload, effective_cancel)
            }
            Err(err) => Err(err),
        };
        if effective_cancel.is_some_and(CancelToken::is_cancelled) {
            // Drain any latched sqlite3_interrupt flag before returning the pooled connection.
            let _ = conn.query_row("SELECT 1", [], |_| Ok(()));
            return Ok(Err(error_envelope(
                QUERY_INTERRUPTED_CODE,
                "Read cancelled.",
            )));
        }
        Ok(out)
    });
    match engine_res {
        Ok(inner) => inner,
        Err(err) if err.code == "mail_cancelled" => {
            Err(error_envelope(QUERY_INTERRUPTED_CODE, "Read cancelled."))
        }
        Err(err) => Err(error_envelope(err.code, &err.message)),
    }
}

pub fn handle_list_thread_messages(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let account_id = payload["accountId"].as_str().unwrap_or_default();
    let thread_id = payload["threadId"].as_str().unwrap_or_default();
    if account_id.is_empty() || thread_id.is_empty() {
        return Ok(json!([]));
    }
    let db = open_mail_db(effects, directory)?;
    handle_list_thread_messages_with_db(&db, payload)
}

pub(crate) fn handle_list_thread_messages_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let account_id = payload["accountId"].as_str().unwrap_or_default();
    let thread_id = payload["threadId"].as_str().unwrap_or_default();
    if account_id.is_empty() || thread_id.is_empty() {
        return Ok(json!([]));
    }
    let members = read_thread(db, account_id, thread_id)?;
    Ok(json!(members))
}

fn normalize_rfc_id(value: &str) -> String {
    let mut s = value.trim();
    if s.starts_with('<') && s.ends_with('>') && s.len() >= 2 {
        s = s[1..s.len() - 1].trim();
    }
    s.to_ascii_lowercase()
}

pub fn handle_search_sender(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_search_sender_with_db(&db, payload)
}

pub(crate) fn handle_search_sender_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let cols = SummaryColumns::detect(db);
    let has_fts = has_table(db, "message_fts");
    let has_fts_doc = has_table(db, "message_fts_doc");
    let fts_complete = has_fts && has_fts_doc && !has_missing_fts_doc(db);
    handle_search_sender_inner(db, cols, has_fts, fts_complete, payload)
}

#[allow(dead_code)]
pub(crate) fn handle_search_sender_with_cache(
    cached: &mut CachedDb,
    payload: &Value,
) -> Result<Value, Value> {
    handle_search_sender_with_cache_and_dirty(cached, false, payload)
}

pub(crate) fn handle_search_sender_with_cache_and_dirty(
    cached: &mut CachedDb,
    pending_fts_resync: bool,
    payload: &Value,
) -> Result<Value, Value> {
    let fts_complete = !pending_fts_resync && cached.has_fts && cached.check_fts_doc_complete();
    handle_search_sender_inner(
        &cached.conn,
        cached.summary_cols,
        cached.has_fts,
        fts_complete,
        payload,
    )
}

struct AccountFolderRoles {
    sent_paths: Vec<String>,
    sent_set: HashSet<String>,
    excluded_paths: HashSet<String>,
    explicit_paths: HashSet<String>,
}

impl AccountFolderRoles {
    fn folder_last_segment(raw: &str) -> &str {
        let trimmed = raw.trim();
        trimmed.rsplit(['/', '.', '\\']).next().unwrap_or(trimmed)
    }

    fn is_sent_role_key(key: &str) -> bool {
        matches!(key, "sent" | "sentitems" | "sentmail" | "sentmessages")
    }

    fn is_excluded_role_key(key: &str) -> bool {
        matches!(
            key,
            "draft"
                | "drafts"
                | "trash"
                | "deleteditems"
                | "deletedmessages"
                | "bin"
                | "outbox"
                | "scheduled"
                | "spam"
                | "junk"
                | "junkemail"
        )
    }

    fn load(tx: &Connection, account_id: &str) -> Result<Self, Value> {
        let mut roles = Self {
            sent_paths: Vec::new(),
            sent_set: HashSet::new(),
            excluded_paths: HashSet::new(),
            explicit_paths: HashSet::new(),
        };
        if !has_table(tx, "folders") {
            return Ok(roles);
        }
        let has_wk = has_column(tx, "folders", "well_known");
        let has_pid = has_column(tx, "folders", "provider_id");
        let wk_expr = if has_wk { "well_known" } else { "NULL" };
        let pid_expr = if has_pid { "provider_id" } else { "NULL" };
        let sql = format!(
            "SELECT path, {wk_expr}, {pid_expr}
             FROM main.folders
             WHERE account_id COLLATE BINARY = ?1
             ORDER BY path COLLATE BINARY ASC"
        );
        let mut stmt = tx
            .prepare_cached(&sql)
            .map_err(|err| map_db_err(err, "mail_db", "Sender history folder lookup failed."))?;
        let mut rows = stmt
            .query([account_id])
            .map_err(|err| map_db_err(err, "mail_db", "Sender history folder lookup failed."))?;
        while let Some(row) = rows
            .next()
            .map_err(|err| map_db_err(err, "mail_db", "Sender history folder lookup failed."))?
        {
            let path: String = row.get(0).unwrap_or_default();
            if path.is_empty() {
                continue;
            }
            let wk: Option<String> = row.get(1).unwrap_or(None);
            let pid: Option<String> = row.get(2).unwrap_or(None);
            if let Some(wk_val) = wk.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                roles.explicit_paths.insert(path.clone());
                let key = normalize_well_known_key(wk_val);
                if Self::is_sent_role_key(&key) {
                    if roles.sent_set.insert(path.clone()) {
                        roles.sent_paths.push(path);
                    }
                } else if Self::is_excluded_role_key(&key) {
                    roles.excluded_paths.insert(path);
                }
                continue;
            }
            let pid_key = pid
                .as_deref()
                .map(Self::folder_last_segment)
                .map(normalize_well_known_key)
                .filter(|k| !k.is_empty());
            let path_key = normalize_well_known_key(Self::folder_last_segment(&path));
            let key = pid_key.as_deref().unwrap_or(path_key.as_str());
            if Self::is_sent_role_key(key) || Self::is_sent_role_key(&path_key) {
                if roles.sent_set.insert(path.clone()) {
                    roles.sent_paths.push(path);
                }
            } else if Self::is_excluded_role_key(key) || Self::is_excluded_role_key(&path_key) {
                roles.excluded_paths.insert(path);
            }
        }
        Ok(roles)
    }

    fn is_sent_path(&self, path: &str) -> bool {
        if self.sent_set.contains(path) {
            return true;
        }
        if self.explicit_paths.contains(path) {
            return false;
        }
        let key = normalize_well_known_key(Self::folder_last_segment(path));
        Self::is_sent_role_key(&key)
    }

    fn is_excluded_path(&self, path: &str) -> bool {
        let trimmed = path.trim();
        if trimmed == "__search__" || trimmed.starts_with("__morrow_") {
            return true;
        }
        if self.excluded_paths.contains(path) {
            return true;
        }
        if self.explicit_paths.contains(path) {
            return false;
        }
        let key = normalize_well_known_key(Self::folder_last_segment(trimmed));
        Self::is_excluded_role_key(&key)
    }
}

#[derive(Clone, Copy, Default)]
struct GmailLabelFlags {
    is_sent: bool,
    is_excluded: bool,
}

fn lookup_gmail_label_flags(
    tx: &Connection,
    has_gmail_messages: bool,
    account_id: &str,
    gmail_id: Option<&str>,
) -> Result<GmailLabelFlags, Value> {
    if !has_gmail_messages {
        return Ok(GmailLabelFlags::default());
    }
    let Some(gid) = gmail_id.filter(|s| !s.is_empty()) else {
        return Ok(GmailLabelFlags::default());
    };
    let mut stmt = tx
        .prepare_cached(
            "SELECT labels_json FROM main.gmail_messages WHERE account_id COLLATE BINARY = ?1 AND provider_id COLLATE BINARY = ?2 LIMIT 1",
        )
        .map_err(|err| map_db_err(err, "mail_db", "Sender history label lookup failed."))?;
    let raw: Option<String> = stmt
        .query_row(params![account_id, gid], |row| row.get(0))
        .optional()
        .map_err(|err| map_db_err(err, "mail_db", "Sender history label lookup failed."))?
        .flatten();
    let Some(labels_json) = raw else {
        return Ok(GmailLabelFlags::default());
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&labels_json) else {
        return Ok(GmailLabelFlags::default());
    };
    let mut flags = GmailLabelFlags::default();
    for item in items {
        if let Some(label) = item.as_str() {
            match label {
                "SENT" => flags.is_sent = true,
                "DRAFT" | "TRASH" | "SPAM" => flags.is_excluded = true,
                _ => {}
            }
        }
    }
    Ok(flags)
}

struct MailboxLatestCandidate {
    id: String,
    sort_ts: i64,
    rfc: Option<String>,
}

fn update_newer_candidate(best: &mut Option<MailboxLatestCandidate>, cand: MailboxLatestCandidate) {
    let replace = match best {
        None => true,
        Some(cur) => (cand.sort_ts, cand.id.as_str()) > (cur.sort_ts, cur.id.as_str()),
    };
    if replace {
        *best = Some(cand);
    }
}

#[allow(clippy::too_many_arguments)]
fn find_latest_incoming_for_account(
    tx: &Connection,
    cols: SummaryColumns,
    has_gmail_messages: bool,
    account_id: &str,
    target_bare: &str,
    roles: &AccountFolderRoles,
    use_fts: bool,
    fts_zero_hits: bool,
    probed: &[(u64, String)],
) -> Result<Option<MailboxLatestCandidate>, Value> {
    if target_bare.is_empty() {
        return Ok(None);
    }
    let is_draft_guard = if cols.has_is_draft {
        " AND COALESCE(m.is_draft, 0) = 0"
    } else {
        ""
    };
    let draft_pending_guard = if cols.has_draft_pending {
        " AND COALESCE(m.draft_pending, 0) = 0"
    } else {
        ""
    };
    let rfc_col = if cols.has_rfc_message_id {
        "m.rfc_message_id"
    } else {
        "NULL"
    };
    let gmail_col = if has_gmail_messages {
        "m.gmail_id"
    } else {
        "NULL"
    };

    if use_fts {
        if fts_zero_hits || probed.is_empty() {
            return Ok(None);
        }
        let mut bindings: Vec<morrow_sqlite_fts::Value> = Vec::with_capacity(probed.len() + 1);
        let mut sql =
            "WITH s0 AS MATERIALIZED (SELECT message_id FROM main.message_fts WHERE term = ?1 AND field = 'sender')"
                .to_string();
        bindings.push(probed[0].1.clone().into());
        for (idx, (_, tok)) in probed.iter().enumerate().skip(1) {
            let p = idx + 1;
            let prev = idx - 1;
            let _ = write!(
                sql,
                ", s{idx} AS MATERIALIZED (SELECT f.message_id FROM s{prev} p CROSS JOIN main.message_fts f ON f.message_id = p.message_id AND f.term = ?{p} AND f.field = 'sender')"
            );
            bindings.push(tok.clone().into());
        }
        let last_cte = probed.len() - 1;
        let p_acct = bindings.len() + 1;
        bindings.push(account_id.to_owned().into());
        let _ = write!(
            sql,
            " SELECT m.id, m.folder_path, m.from_addr, m.list_sort_ts, {rfc_col}, {gmail_col}
              FROM s{last_cte} t
              CROSS JOIN main.messages m ON m.id COLLATE BINARY = t.message_id
              WHERE m.account_id COLLATE BINARY = ?{p_acct}{is_draft_guard}{draft_pending_guard}
              ORDER BY m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
        );
        let mut stmt = tx
            .prepare_cached(&sql)
            .map_err(|err| map_db_err(err, "mail_db", "Sender history incoming lookup failed."))?;
        let mut rows = stmt
            .query(params_from_iter(&bindings))
            .map_err(|err| map_db_err(err, "mail_db", "Sender history incoming lookup failed."))?;
        while let Some(r) = rows
            .next()
            .map_err(|err| map_db_err(err, "mail_db", "Sender history incoming lookup failed."))?
        {
            let id: String = r.get(0).unwrap_or_default();
            let folder_path: String = r
                .get::<_, Option<String>>(1)
                .unwrap_or(None)
                .unwrap_or_default();
            if roles.is_sent_path(&folder_path) || roles.is_excluded_path(&folder_path) {
                continue;
            }
            let from_addr: String = r
                .get::<_, Option<String>>(2)
                .unwrap_or(None)
                .unwrap_or_default();
            let parsed = bare_address(&from_addr);
            let addr_ok = if !parsed.is_empty() {
                parsed == target_bare
            } else if cols.has_from_address {
                tx.prepare_cached(
                    "SELECT from_address FROM main.messages WHERE id COLLATE BINARY = ?1",
                )
                .ok()
                .and_then(|mut s| {
                    s.query_row([&id], |row| row.get::<_, Option<String>>(0))
                        .ok()
                        .flatten()
                })
                .is_some_and(|fa| bare_address(&fa) == target_bare)
            } else {
                false
            };
            if !addr_ok {
                continue;
            }
            let gmail_id: Option<String> = r.get(5).unwrap_or(None);
            let flags =
                lookup_gmail_label_flags(tx, has_gmail_messages, account_id, gmail_id.as_deref())?;
            if flags.is_sent || flags.is_excluded {
                continue;
            }
            let sort_ts: i64 = r.get(3).unwrap_or(0);
            let rfc: Option<String> = r.get(4).unwrap_or(None);
            return Ok(Some(MailboxLatestCandidate { id, sort_ts, rfc }));
        }
        return Ok(None);
    }

    let sender_match_clause = if cols.has_from_address {
        "CASE WHEN instr(COALESCE(m.from_addr, ''), '@') > 0 THEN morrow_has_sender(m.from_addr, NULL, ?2) ELSE morrow_has_sender('', m.from_address, ?2) END = 1"
    } else {
        "morrow_has_sender(m.from_addr, NULL, ?2) = 1"
    };
    let sql = format!(
        "SELECT m.id, m.folder_path, m.list_sort_ts, {rfc_col}, {gmail_col}
         FROM main.messages m
         WHERE m.account_id COLLATE BINARY = ?1{is_draft_guard}{draft_pending_guard}
           AND {sender_match_clause}
         ORDER BY m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
    );
    let mut stmt = tx
        .prepare_cached(&sql)
        .map_err(|err| map_db_err(err, "mail_db", "Sender history incoming lookup failed."))?;
    let mut rows = stmt
        .query(params![account_id, target_bare])
        .map_err(|err| map_db_err(err, "mail_db", "Sender history incoming lookup failed."))?;
    while let Some(r) = rows
        .next()
        .map_err(|err| map_db_err(err, "mail_db", "Sender history incoming lookup failed."))?
    {
        let folder_path: String = r
            .get::<_, Option<String>>(1)
            .unwrap_or(None)
            .unwrap_or_default();
        if roles.is_sent_path(&folder_path) || roles.is_excluded_path(&folder_path) {
            continue;
        }
        let gmail_id: Option<String> = r.get(4).unwrap_or(None);
        let flags =
            lookup_gmail_label_flags(tx, has_gmail_messages, account_id, gmail_id.as_deref())?;
        if flags.is_sent || flags.is_excluded {
            continue;
        }
        let id: String = r.get(0).unwrap_or_default();
        let sort_ts: i64 = r.get(2).unwrap_or(0);
        let rfc: Option<String> = r.get(3).unwrap_or(None);
        return Ok(Some(MailboxLatestCandidate { id, sort_ts, rfc }));
    }
    Ok(None)
}

fn build_recipient_match_clause(
    cols: SummaryColumns,
    alias: &str,
    target_param: &str,
) -> Option<String> {
    let mut preds = Vec::with_capacity(3);
    if cols.has_to_json {
        preds.push(format!(
            "morrow_has_recipient({alias}to_json, {target_param}) = 1"
        ));
    }
    if cols.has_cc_json {
        preds.push(format!(
            "morrow_has_recipient({alias}cc_json, {target_param}) = 1"
        ));
    }
    if cols.has_bcc_json {
        preds.push(format!(
            "morrow_has_recipient({alias}bcc_json, {target_param}) = 1"
        ));
    }
    if preds.is_empty() {
        None
    } else {
        Some(format!("({})", preds.join(" OR ")))
    }
}

fn find_latest_sent_for_account(
    tx: &Connection,
    cols: SummaryColumns,
    has_gmail_messages: bool,
    account_id: &str,
    target_bare: &str,
    roles: &AccountFolderRoles,
) -> Result<Option<MailboxLatestCandidate>, Value> {
    if target_bare.is_empty() {
        return Ok(None);
    }
    let Some(recip_p3) = build_recipient_match_clause(cols, "m.", "?3") else {
        return Ok(None);
    };
    let Some(recip_p2) = build_recipient_match_clause(cols, "m.", "?2") else {
        return Ok(None);
    };
    let is_draft_guard = if cols.has_is_draft {
        " AND COALESCE(m.is_draft, 0) = 0"
    } else {
        ""
    };
    let draft_pending_guard = if cols.has_draft_pending {
        " AND COALESCE(m.draft_pending, 0) = 0"
    } else {
        ""
    };
    let rfc_col = if cols.has_rfc_message_id {
        "m.rfc_message_id"
    } else {
        "NULL"
    };
    let gmail_col = if has_gmail_messages {
        "m.gmail_id"
    } else {
        "NULL"
    };

    let mut best: Option<MailboxLatestCandidate> = None;

    if !roles.sent_paths.is_empty() {
        let sql = format!(
            "SELECT m.id, m.list_sort_ts, {rfc_col}, {gmail_col}
             FROM main.messages m
             WHERE m.account_id COLLATE BINARY = ?1
               AND m.folder_path COLLATE BINARY = ?2{is_draft_guard}{draft_pending_guard}
               AND {recip_p3}
             ORDER BY m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
        );
        let mut stmt = tx
            .prepare_cached(&sql)
            .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?;
        for sent_path in &roles.sent_paths {
            let mut rows = stmt
                .query(params![account_id, sent_path, target_bare])
                .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?;
            while let Some(r) = rows
                .next()
                .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?
            {
                let gmail_id: Option<String> = r.get(3).unwrap_or(None);
                let flags = lookup_gmail_label_flags(
                    tx,
                    has_gmail_messages,
                    account_id,
                    gmail_id.as_deref(),
                )?;
                if flags.is_excluded {
                    continue;
                }
                let id: String = r.get(0).unwrap_or_default();
                let sort_ts: i64 = r.get(1).unwrap_or(0);
                let rfc: Option<String> = r.get(2).unwrap_or(None);
                update_newer_candidate(&mut best, MailboxLatestCandidate { id, sort_ts, rfc });
                break;
            }
        }
    } else {
        let sql = format!(
            "SELECT m.id, m.folder_path, m.list_sort_ts, {rfc_col}, {gmail_col}
             FROM main.messages m
             WHERE m.account_id COLLATE BINARY = ?1
               AND lower(m.folder_path) IN ('sent', 'sent items', 'sent mail', 'sent messages'){is_draft_guard}{draft_pending_guard}
               AND {recip_p2}
             ORDER BY m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
        );
        let mut stmt = tx
            .prepare_cached(&sql)
            .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?;
        let mut rows = stmt
            .query(params![account_id, target_bare])
            .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?;
        while let Some(r) = rows
            .next()
            .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?
        {
            let folder_path: String = r
                .get::<_, Option<String>>(1)
                .unwrap_or(None)
                .unwrap_or_default();
            if !roles.is_sent_path(&folder_path) || roles.is_excluded_path(&folder_path) {
                continue;
            }
            let gmail_id: Option<String> = r.get(4).unwrap_or(None);
            let flags =
                lookup_gmail_label_flags(tx, has_gmail_messages, account_id, gmail_id.as_deref())?;
            if flags.is_excluded {
                continue;
            }
            let id: String = r.get(0).unwrap_or_default();
            let sort_ts: i64 = r.get(2).unwrap_or(0);
            let rfc: Option<String> = r.get(3).unwrap_or(None);
            update_newer_candidate(&mut best, MailboxLatestCandidate { id, sort_ts, rfc });
            break;
        }
    }

    if has_gmail_messages {
        let has_acct_gmail: bool = tx
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.gmail_messages WHERE account_id COLLATE BINARY = ?1)",
            )
            .and_then(|mut s| s.query_row([account_id], |row| row.get(0)))
            .unwrap_or(false);
        if has_acct_gmail {
            let sql = format!(
                "SELECT m.id, m.folder_path, m.list_sort_ts, {rfc_col}
                 FROM main.gmail_messages gm
                 JOIN main.messages m
                   ON m.account_id COLLATE BINARY = gm.account_id
                  AND m.gmail_id COLLATE BINARY = gm.provider_id
                 WHERE gm.account_id COLLATE BINARY = ?1
                   AND instr(gm.labels_json, 'SENT') > 0
                   AND json_valid(gm.labels_json)
                   AND json_type(gm.labels_json) = 'array'
                   AND EXISTS (SELECT 1 FROM json_each(gm.labels_json) jl WHERE jl.value = 'SENT')
                   AND NOT EXISTS (SELECT 1 FROM json_each(gm.labels_json) jl WHERE jl.value IN ('DRAFT', 'TRASH', 'SPAM'))
                   AND m.folder_path COLLATE BINARY != '__search__'
                   AND m.folder_path NOT LIKE '__morrow_%'{is_draft_guard}{draft_pending_guard}
                   AND {recip_p2}
                 ORDER BY m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
            );
            let mut stmt = tx
                .prepare_cached(&sql)
                .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?;
            let mut rows = stmt
                .query(params![account_id, target_bare])
                .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?;
            while let Some(r) = rows
                .next()
                .map_err(|err| map_db_err(err, "mail_db", "Sender history sent lookup failed."))?
            {
                let folder_path: String = r
                    .get::<_, Option<String>>(1)
                    .unwrap_or(None)
                    .unwrap_or_default();
                if roles.is_excluded_path(&folder_path) {
                    continue;
                }
                let id: String = r.get(0).unwrap_or_default();
                let sort_ts: i64 = r.get(2).unwrap_or(0);
                let rfc: Option<String> = r.get(3).unwrap_or(None);
                update_newer_candidate(&mut best, MailboxLatestCandidate { id, sort_ts, rfc });
                break;
            }
        }
    }

    Ok(best)
}

fn project_mailbox_latest_row(
    tx: &Connection,
    row_sql: &str,
    cand: Option<MailboxLatestCandidate>,
    current_id: &str,
    current_rfc: &str,
) -> Result<Option<Value>, Value> {
    let Some(cand) = cand else {
        return Ok(None);
    };
    let mut row_stmt = tx
        .prepare_cached(row_sql)
        .map_err(|err| map_db_err(err, "mail_db", "Sender history projection failed."))?;
    match row_stmt.query_row([&cand.id], map_summary_row) {
        Ok(mut item) => {
            let msg_id = cand.rfc.unwrap_or_default();
            let is_current = (!current_id.is_empty() && cand.id == current_id)
                || (!current_rfc.is_empty() && normalize_rfc_id(&msg_id) == current_rfc);
            item["messageId"] = json!(msg_id);
            item["current"] = json!(is_current);
            let mut batch = vec![item];
            attach_action_generations(tx, &mut batch)?;
            Ok(batch.into_iter().next())
        }
        Err(err) if recipient_index::is_interrupted(&err) => Err(map_db_err(
            err,
            "mail_db",
            "Sender history projection failed.",
        )),
        Err(_) => Ok(None),
    }
}

fn handle_search_sender_inner(
    db: &Connection,
    cols: SummaryColumns,
    has_fts: bool,
    fts_complete: bool,
    payload: &Value,
) -> Result<Value, Value> {
    let raw_address = payload["address"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("invalid_sender", "Choose a sender address."))?;
    let target_bare = bare_address(raw_address);
    let address_needle = if target_bare.is_empty() {
        fold_nfc_lower(raw_address)
    } else {
        target_bare.clone()
    };
    let limit = payload["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
    let resume_cursor = payload.get("resume").and_then(|r| {
        let ts = r.get("lastSortTs").and_then(Value::as_i64)?;
        let id = r.get("lastId").and_then(Value::as_str)?.to_owned();
        Some((ts, id))
    });
    let current_id = payload["currentId"].as_str().unwrap_or_default();
    let current_rfc = normalize_rfc_id(payload["currentMessageId"].as_str().unwrap_or_default());
    let selected_account_id = payload
        .get("selectedAccountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            payload
                .get("preferAccountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

    let tx = db
        .unchecked_transaction()
        .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;

    let fts_tokens = inspect_terms(&address_needle).tokens;
    let use_fts = has_fts && fts_complete && !fts_tokens.is_empty();

    struct Candidate {
        id: String,
        sort_ts: i64,
        rfc: Option<String>,
    }

    let mut matched: Vec<Candidate> = Vec::new();
    let fetch_limit = (limit + 1) as i64;
    let mut probed: Vec<(u64, String)> = Vec::new();
    let mut fts_zero_hits = false;

    if use_fts {
        probed.reserve(fts_tokens.len());
        let mut probe_stmt = tx
            .prepare_cached(
                "SELECT COUNT(*) FROM (SELECT 1 FROM main.message_fts WHERE term = ?1 AND field = 'sender' LIMIT 2049)",
            )
            .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
        for tok in fts_tokens.into_iter().take(16) {
            let cnt: u64 = probe_stmt
                .query_row([&tok], |row| row.get::<_, i64>(0).map(|n| n as u64))
                .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
            if cnt == 0 {
                fts_zero_hits = true;
                break;
            }
            probed.push((cnt, tok));
        }

        if !fts_zero_hits && !probed.is_empty() {
            probed.sort_by_key(|(cnt, _)| *cnt);
            let mut bindings: Vec<morrow_sqlite_fts::Value> = Vec::new();
            let mut sql =
                "WITH s0 AS MATERIALIZED (SELECT message_id FROM main.message_fts WHERE term = ?1 AND field = 'sender')"
                    .to_string();
            bindings.push(probed[0].1.clone().into());
            for (idx, (_, tok)) in probed.iter().enumerate().skip(1) {
                let p = idx + 1;
                let prev = idx - 1;
                let _ = write!(
                    sql,
                    ", s{idx} AS MATERIALIZED (SELECT f.message_id FROM s{prev} p CROSS JOIN main.message_fts f ON f.message_id = p.message_id AND f.term = ?{p} AND f.field = 'sender')"
                );
                bindings.push(tok.clone().into());
            }
            let last_cte = probed.len() - 1;
            let cursor_clause = if let Some((ts, ref lid)) = resume_cursor {
                let p1 = bindings.len() + 1;
                let p2 = bindings.len() + 2;
                bindings.push(ts.into());
                bindings.push(lid.clone().into());
                format!(
                    " WHERE (m.list_sort_ts < ?{p1} OR (m.list_sort_ts = ?{p1} AND m.id COLLATE BINARY < ?{p2}))"
                )
            } else {
                String::new()
            };
            let _ = write!(
                sql,
                " SELECT m.id, m.from_addr, m.list_sort_ts, m.rfc_message_id
                  FROM s{last_cte} t
                  CROSS JOIN main.messages m ON m.id COLLATE BINARY = t.message_id{cursor_clause}
                  ORDER BY m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
            );

            let mut stmt = tx
                .prepare_cached(&sql)
                .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
            let mut rows = stmt
                .query(params_from_iter(&bindings))
                .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
            while let Some(r) = rows
                .next()
                .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?
            {
                let id: String = r.get(0).unwrap_or_default();
                let from_addr: String = r
                    .get::<_, Option<String>>(1)
                    .unwrap_or(None)
                    .unwrap_or_default();
                let sort_ts: i64 = r.get(2).unwrap_or(0);
                let rfc: Option<String> = r.get(3).unwrap_or(None);

                let addr_ok = if target_bare.is_empty() {
                    literal_contains_folded(&from_addr, &address_needle)
                } else {
                    let parsed = bare_address(&from_addr);
                    if !parsed.is_empty() {
                        parsed == target_bare
                    } else if cols.has_from_address {
                        // Rare legacy row where from_addr had no email; verify from_address on candidate only.
                        tx.prepare_cached(
                            "SELECT from_address FROM main.messages WHERE id COLLATE BINARY = ?1",
                        )
                        .ok()
                        .and_then(|mut s| {
                            s.query_row([&id], |row| row.get::<_, Option<String>>(0))
                                .ok()
                                .flatten()
                        })
                        .is_some_and(|fa| bare_address(&fa) == target_bare)
                    } else {
                        false
                    }
                };
                if addr_ok {
                    matched.push(Candidate { id, sort_ts, rfc });
                    if matched.len() >= fetch_limit as usize {
                        break;
                    }
                }
            }
        }
    } else {
        // Head-only fallback (col < 20 ONLY) when message_fts_doc is unavailable or incomplete.
        let mut bindings: Vec<morrow_sqlite_fts::Value> = vec![address_needle.clone().into()];
        let cursor_clause = if let Some((ts, ref lid)) = resume_cursor {
            bindings.push(ts.into());
            bindings.push(lid.clone().into());
            " AND (list_sort_ts < ?2 OR (list_sort_ts = ?2 AND id COLLATE BINARY < ?3))"
        } else {
            ""
        };
        let fallback_sql = format!(
            "SELECT id, from_addr, list_sort_ts, rfc_message_id
             FROM main.messages
             WHERE morrow_list_contains(from_addr, ?1) = 1{cursor_clause}
             ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC"
        );
        let mut stmt = tx
            .prepare_cached(&fallback_sql)
            .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
        let mut rows = stmt
            .query(params_from_iter(&bindings))
            .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
        while let Some(r) = rows
            .next()
            .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?
        {
            let id: String = r.get(0).unwrap_or_default();
            let from_addr: String = r
                .get::<_, Option<String>>(1)
                .unwrap_or(None)
                .unwrap_or_default();
            let sort_ts: i64 = r.get(2).unwrap_or(0);
            let rfc: Option<String> = r.get(3).unwrap_or(None);
            let addr_ok = if target_bare.is_empty() {
                true
            } else {
                let parsed = bare_address(&from_addr);
                parsed.is_empty() || parsed == target_bare
            };
            if addr_ok {
                matched.push(Candidate { id, sort_ts, rfc });
                if matched.len() >= fetch_limit as usize {
                    break;
                }
            }
        }
    }

    let has_more = matched.len() > limit;
    if has_more {
        matched.truncate(limit);
    }
    let next_resume = if has_more {
        matched.last().map(|c| {
            json!({
                "lastSortTs": c.sort_ts,
                "lastId": c.id,
            })
        })
    } else {
        None
    };

    let select_cols = cols.select_exprs();
    let row_sql = format!("SELECT {select_cols} FROM main.messages WHERE id COLLATE BINARY = ?1");
    let rows = if matched.is_empty() {
        Vec::new()
    } else {
        let mut row_stmt = tx
            .prepare_cached(&row_sql)
            .map_err(|err| map_db_err(err, "mail_db", "Sender history projection failed."))?;
        let mut out = Vec::with_capacity(matched.len());
        for cand in matched {
            match row_stmt.query_row([&cand.id], map_summary_row) {
                Ok(mut item) => {
                    let msg_id = cand.rfc.unwrap_or_default();
                    let is_current = (!current_id.is_empty() && cand.id == current_id)
                        || (!current_rfc.is_empty() && normalize_rfc_id(&msg_id) == current_rfc);
                    item["messageId"] = json!(msg_id);
                    item["current"] = json!(is_current);
                    out.push(item);
                }
                Err(err) if recipient_index::is_interrupted(&err) => {
                    return Err(map_db_err(
                        err,
                        "mail_db",
                        "Sender history projection failed.",
                    ));
                }
                Err(_) => {}
            }
        }
        attach_action_generations(&tx, &mut out)?;
        out
    };

    let has_display_name: bool = tx
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('accounts') WHERE name = 'display_name')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    let name_col = if has_display_name {
        "COALESCE(display_name, '')"
    } else {
        "''"
    };
    let accounts_sql =
        format!("SELECT id, email, COALESCE(label, ''), {name_col} FROM main.accounts ORDER BY id");
    let accounts = tx
        .prepare_cached(&accounts_sql)
        .and_then(|mut s| {
            s.query_map([], |row| {
                Ok(json!({
                    "accountId": row.get::<_, String>(0)?,
                    "email": row.get::<_, String>(1)?,
                    "label": row.get::<_, String>(2)?,
                    "name": row.get::<_, String>(3)?,
                    "status": "ok",
                    "message": "",
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();

    let mailbox_latest = if let Some(acct_id) = selected_account_id.filter(|id| {
        accounts
            .iter()
            .any(|acct| acct["accountId"].as_str() == Some(*id))
    }) {
        if target_bare.is_empty() {
            Some(json!({
                "accountId": acct_id,
                "scope": "downloaded",
                "incoming": Value::Null,
                "sent": Value::Null,
            }))
        } else {
            let has_gmail_messages = cols.has_gmail_id && has_table(&tx, "gmail_messages");
            let roles = AccountFolderRoles::load(&tx, acct_id)?;
            let incoming_cand = find_latest_incoming_for_account(
                &tx,
                cols,
                has_gmail_messages,
                acct_id,
                &target_bare,
                &roles,
                use_fts,
                fts_zero_hits,
                &probed,
            )?;
            let sent_cand = find_latest_sent_for_account(
                &tx,
                cols,
                has_gmail_messages,
                acct_id,
                &target_bare,
                &roles,
            )?;
            let incoming_row =
                project_mailbox_latest_row(&tx, &row_sql, incoming_cand, current_id, &current_rfc)?;
            let sent_row =
                project_mailbox_latest_row(&tx, &row_sql, sent_cand, current_id, &current_rfc)?;
            Some(json!({
                "accountId": acct_id,
                "scope": "downloaded",
                "incoming": incoming_row.unwrap_or(Value::Null),
                "sent": sent_row.unwrap_or(Value::Null),
            }))
        }
    } else {
        None
    };

    drop(tx);
    Ok(json!({
        "rows": rows,
        "accounts": accounts,
        "resume": next_resume.unwrap_or(Value::Null),
        "exhausted": !has_more,
        "mailboxLatest": mailbox_latest.unwrap_or(Value::Null),
    }))
}

pub fn handle_suggest_recipients(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_suggest_recipients_with_db(&db, payload)
}

pub(crate) fn handle_suggest_recipients_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let mut index = RecipientIndex::default();
    let dv = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .unwrap_or(0);
    handle_suggest_recipients_with_index(db, None, dv, &mut index, payload)
}

pub(crate) fn handle_suggest_recipients_with_index(
    db: &Connection,
    db_identity: Option<DbIdentity>,
    data_version: i64,
    index: &mut RecipientIndex,
    payload: &Value,
) -> Result<Value, Value> {
    index
        .sync(db, db_identity, data_version)
        .map_err(|err| map_db_err(err, "mail_db", "Recipient suggestion query failed."))?;
    let raw_query = payload["query"].as_str().unwrap_or_default();
    let suggestions = index.query(raw_query);
    Ok(json!({ "suggestions": suggestions }))
}

pub fn handle_list_snoozed(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    if payload["accountId"].as_str().is_none_or(str::is_empty) {
        return Ok(json!({ "records": [] }));
    }
    let db = open_mail_db(effects, directory)?;
    handle_list_snoozed_with_db(&db, payload)
}

pub(crate) fn handle_list_snoozed_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(json!({ "records": [] }));
    };
    let has_snooze: bool = db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('snooze') WHERE schema = 'main' AND type = 'table')",
        )
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?
        .query_row([], |row| row.get(0))
        .unwrap_or(false);
    if !has_snooze {
        return Ok(json!({ "records": [] }));
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT thread_id, until_iso FROM main.snooze
             WHERE account_id COLLATE BINARY = ?1
               AND until_iso COLLATE BINARY > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             ORDER BY until_iso COLLATE BINARY ASC",
        )
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?;
    let records = stmt
        .query_map([account_id], |row| {
            Ok(json!({
                "threadId": row.get::<_, String>(0)?,
                "accountId": account_id,
                "state": "snoozed",
                "snoozedUntil": row.get::<_, String>(1)?,
            }))
        })
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?;
    Ok(json!({ "records": records }))
}

const DRAFT_INBOX_PAGE_MESSAGES: usize = 20;
const DRAFT_INBOX_PAGE_FILES: usize = 40;

fn is_inbox_review_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 200
}

fn is_lower_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(idx, &b)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                matches!(b, b'0'..=b'9' | b'a'..=b'f')
            }
        })
}

fn valid_local_storage_blob_id(storage_url: &str) -> Option<&str> {
    let blob_id = storage_url.strip_prefix("local:")?;
    if !(1..=200).contains(&blob_id.len())
        || !blob_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(blob_id)
}

struct InboxReviewInput {
    id: String,
    draft_id: String,
    account_id: String,
    body_epoch: i64,
    draft_revision: String,
    recipients: [String; 3],
}

fn parse_inbox_review(payload: &Value) -> Result<InboxReviewInput, Value> {
    let invalid = || {
        error_envelope(
            "inbox_attachment",
            "The Inbox attachment review is invalid. Open it again from the draft.",
        )
    };
    if payload.get("strictLocal").and_then(Value::as_bool) != Some(true) {
        return Err(invalid());
    }
    let Some(review) = payload
        .get("inboxAttachmentReview")
        .and_then(Value::as_object)
    else {
        return Err(invalid());
    };
    let id = review.get("id").and_then(Value::as_str).unwrap_or("");
    let draft_id = review.get("draftId").and_then(Value::as_str).unwrap_or("");
    let account_id = review
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let draft_revision = review
        .get("draftRevision")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(body_epoch) = review.get("bodyEpoch").and_then(Value::as_i64) else {
        return Err(invalid());
    };
    if !is_lower_uuid(id)
        || !is_inbox_review_id(draft_id)
        || !is_inbox_review_id(account_id)
        || !is_inbox_review_id(draft_revision)
        || body_epoch < 0
    {
        return Err(invalid());
    }
    let Some(recips) = review.get("recipients").and_then(Value::as_array) else {
        return Err(invalid());
    };
    if recips.len() != 3 {
        return Err(invalid());
    }
    let mut recip_arr = [String::new(), String::new(), String::new()];
    for (idx, val) in recips.iter().enumerate() {
        let Some(s) = val.as_str() else {
            return Err(invalid());
        };
        if s.len() > 32_768 {
            return Err(invalid());
        }
        recip_arr[idx] = s.to_owned();
    }
    Ok(InboxReviewInput {
        id: id.to_owned(),
        draft_id: draft_id.to_owned(),
        account_id: account_id.to_owned(),
        body_epoch,
        draft_revision: draft_revision.to_owned(),
        recipients: recip_arr,
    })
}

struct InboxAccountMeta {
    id: String,
    created_at: i64,
    auth_kind: String,
    mail_transport: String,
    gmail_generation: Option<i64>,
    username: String,
    imap_host: String,
    imap_port: i64,
    imap_tls: i64,
}

struct InboxFolderMeta {
    path: String,
    uid_validity: Option<i64>,
}

fn load_inbox_review_target(
    db: &Connection,
    review: &InboxReviewInput,
) -> Result<(InboxAccountMeta, Option<InboxFolderMeta>), Value> {
    if review.body_epoch != 0 {
        return Err(error_envelope(
            "account_removed",
            "This account is no longer connected.",
        ));
    }
    let acct_sql = format!(
        "SELECT {created_at}, {auth_kind}, {mail_transport}, {gmail_gen}, {username}, {imap_host}, {imap_port}, {imap_tls}
         FROM main.accounts WHERE id COLLATE BINARY = ?1 LIMIT 1",
        created_at = if has_column(db, "accounts", "created_at") {
            "COALESCE(created_at, 0)"
        } else {
            "0"
        },
        auth_kind = if has_column(db, "accounts", "auth_kind") {
            "COALESCE(auth_kind, 'password')"
        } else {
            "'password'"
        },
        mail_transport = if has_column(db, "accounts", "mail_transport") {
            "COALESCE(mail_transport, 'imap')"
        } else {
            "'imap'"
        },
        gmail_gen = if has_column(db, "accounts", "gmail_generation") {
            "gmail_generation"
        } else {
            "NULL"
        },
        username = if has_column(db, "accounts", "username") {
            "COALESCE(username, '')"
        } else {
            "''"
        },
        imap_host = if has_column(db, "accounts", "imap_host") {
            "COALESCE(imap_host, '')"
        } else {
            "''"
        },
        imap_port = if has_column(db, "accounts", "imap_port") {
            "COALESCE(imap_port, 0)"
        } else {
            "0"
        },
        imap_tls = if has_column(db, "accounts", "imap_tls") {
            "COALESCE(imap_tls, 0)"
        } else {
            "0"
        },
    );
    let account: Option<InboxAccountMeta> = db
        .prepare_cached(&acct_sql)
        .map_err(|_| error_envelope("mail_db", "Account lookup failed."))?
        .query_row([&review.account_id], |row| {
            Ok(InboxAccountMeta {
                id: review.account_id.clone(),
                created_at: row.get(0)?,
                auth_kind: row.get(1)?,
                mail_transport: row.get(2)?,
                gmail_generation: row.get(3)?,
                username: row.get(4)?,
                imap_host: row.get(5)?,
                imap_port: row.get(6)?,
                imap_tls: row.get(7)?,
            })
        })
        .optional()
        .map_err(|_| error_envelope("mail_db", "Account lookup failed."))?;
    let Some(account) = account else {
        return Err(error_envelope(
            "account_removed",
            "This account is no longer connected.",
        ));
    };

    let draft_conflict = || {
        error_envelope(
            "draft_conflict",
            "This saved draft changed or was removed. Reopen it before attaching Inbox files.",
        )
    };
    let draft_row = load_draft_row_for_revision(db, &review.draft_id)?;
    let Some((draft, _draft_pending)) = draft_row else {
        return Err(draft_conflict());
    };
    if draft.is_draft == 0 || draft.account_id != account.id {
        return Err(draft_conflict());
    }
    let in_drafts: bool = db
        .prepare_cached(
            "SELECT EXISTS (
                SELECT 1 FROM main.folders f
                WHERE f.account_id COLLATE BINARY = ?1
                  AND f.path COLLATE BINARY = ?2
                  AND lower(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', '')) = 'drafts'
            )",
        )
        .map_err(|_| error_envelope("mail_db", "Folder lookup failed."))?
        .query_row(params![account.id, draft.folder_path], |row| row.get(0))
        .unwrap_or(false);
    if !in_drafts {
        return Err(draft_conflict());
    }
    if has_table(db, "mail_actions") {
        let held: bool = db
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.mail_actions WHERE message_id COLLATE BINARY = ?1 AND phase <> 'closed')",
            )
            .map_err(|_| error_envelope("mail_db", "Action state lookup failed."))?
            .query_row([&draft.id], |row| row.get(0))
            .unwrap_or(false);
        if held {
            return Err(draft_conflict());
        }
    }
    if morrow_compose_reply::storage::draft_revision(&draft) != review.draft_revision {
        return Err(draft_conflict());
    }

    let has_provider_id = has_column(db, "folders", "provider_id");
    let has_uid_validity = has_column(db, "folders", "uid_validity");
    let inbox_sql = format!(
        "SELECT path, {pid}, {uv} FROM main.folders
         WHERE account_id COLLATE BINARY = ?1
           AND lower(replace(replace(COALESCE(well_known, ''), '-', ''), '_', '')) = 'inbox'
         LIMIT 1",
        pid = if has_provider_id {
            "provider_id"
        } else {
            "NULL"
        },
        uv = if has_uid_validity {
            "uid_validity"
        } else {
            "NULL"
        },
    );
    let inbox_row: Option<(String, Option<String>, Option<i64>)> = db
        .prepare_cached(&inbox_sql)
        .map_err(|_| error_envelope("mail_db", "Inbox folder lookup failed."))?
        .query_row([&account.id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()
        .map_err(|_| error_envelope("mail_db", "Inbox folder lookup failed."))?;
    let inbox = inbox_row.and_then(|(path, provider_id, uid_validity)| {
        let is_all_mail = provider_id.as_deref() == Some("__gmail_all__");
        let gmail_ok = !has_provider_id
            || account.mail_transport != "gmail_api"
            || provider_id.as_deref() == Some("INBOX");
        if path.is_empty() || is_all_mail || !gmail_ok {
            None
        } else {
            Some(InboxFolderMeta { path, uid_validity })
        }
    });
    Ok((account, inbox))
}

fn load_draft_row_for_revision(
    db: &Connection,
    draft_id: &str,
) -> Result<Option<(morrow_compose_reply::storage::MessageRow, i64)>, Value> {
    let msg_col = |name: &str, fallback: &str| -> String {
        if has_column(db, "messages", name) {
            name.to_owned()
        } else {
            fallback.to_owned()
        }
    };
    let sql = format!(
        "SELECT id, account_id, folder_path, {uid}, {uid_val}, {thread_id}, {rfc_id}, {in_reply_to},
                subject, from_addr, {from_address}, {from_display_name},
                {to_json}, {cc_json}, {bcc_json}, date_iso, {is_draft},
                {html_body}, {text_body}, {attachments_json}, {disposition_json}, {draft_pending}
         FROM main.messages WHERE id COLLATE BINARY = ?1 LIMIT 1",
        uid = msg_col("uid", "0"),
        uid_val = msg_col("uid_validity", "0"),
        thread_id = msg_col("thread_id", "id"),
        rfc_id = msg_col("rfc_message_id", "NULL"),
        in_reply_to = msg_col("in_reply_to", "NULL"),
        from_address = msg_col("from_address", "NULL"),
        from_display_name = msg_col("from_display_name", "NULL"),
        to_json = msg_col("to_json", "'[]'"),
        cc_json = msg_col("cc_json", "'[]'"),
        bcc_json = msg_col("bcc_json", "'[]'"),
        is_draft = msg_col("is_draft", "0"),
        html_body = msg_col("html_body", "NULL"),
        text_body = msg_col("text_body", "NULL"),
        attachments_json = msg_col("attachments_json", "'[]'"),
        disposition_json = msg_col("disposition_json", "NULL"),
        draft_pending = msg_col("draft_pending", "0"),
    );
    let mut stmt = db
        .prepare_cached(&sql)
        .map_err(|_| error_envelope("mail_db", "Draft lookup failed."))?;
    stmt.query_row([draft_id], |row| {
        let from_addr: String = row.get::<_, Option<String>>(9)?.unwrap_or_default();
        let from_address_opt: Option<String> = row.get(10)?;
        let from_address =
            from_address_opt.unwrap_or_else(|| morrow_compose_reply::address(&from_addr));
        let draft_row = morrow_compose_reply::storage::MessageRow {
            id: row.get(0)?,
            account_id: row.get(1)?,
            folder_path: row.get(2)?,
            uid: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            uid_validity: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            thread_id: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            rfc_message_id: row.get(6)?,
            in_reply_to: row.get(7)?,
            subject: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
            from_address,
            from_addr,
            from_display_name: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
            to_json: row
                .get::<_, Option<String>>(12)?
                .unwrap_or_else(|| "[]".to_owned()),
            cc_json: row
                .get::<_, Option<String>>(13)?
                .unwrap_or_else(|| "[]".to_owned()),
            bcc_json: row
                .get::<_, Option<String>>(14)?
                .unwrap_or_else(|| "[]".to_owned()),
            date_iso: row.get::<_, Option<String>>(15)?.unwrap_or_default(),
            date_source: None,
            is_draft: row.get::<_, Option<i64>>(16)?.unwrap_or(0),
            has_attachments: 0,
            html_body: row.get(17)?,
            text_body: row.get(18)?,
            attachments_json: row
                .get::<_, Option<String>>(19)?
                .unwrap_or_else(|| "[]".to_owned()),
            body_complete: 1,
            body_warning: None,
            recipient_headers_json: None,
            dsn_redraft_json: None,
            disposition_json: row.get(20)?,
            gmail_id: None,
            list_sort_ts: 0,
            forwarded: 0,
            draft_pending: row.get::<_, Option<i64>>(21)?.unwrap_or_default(),
            list_unsubscribe_json: None,
            snippet: String::new(),
        };
        let draft_pending = row.get::<_, Option<i64>>(21)?.unwrap_or(0);
        Ok((draft_row, draft_pending))
    })
    .optional()
    .map_err(|_| error_envelope("mail_db", "Draft lookup failed."))
}

struct InboxReviewCursor {
    before: Option<(i64, String)>,
    resume_id: Option<String>,
    resume_index: usize,
}

fn parse_inbox_review_cursor(cursor: Option<&Value>) -> Result<InboxReviewCursor, Value> {
    let invalid = || {
        error_envelope(
            "inbox_attachment",
            "This Inbox page is invalid. Reopen the attachment picker.",
        )
    };
    let Some(val) = cursor.filter(|v| !v.is_null()) else {
        return Ok(InboxReviewCursor {
            before: None,
            resume_id: None,
            resume_index: 0,
        });
    };
    let Some(obj) = val.as_object() else {
        return Err(invalid());
    };
    let before = match obj.get("before") {
        None | Some(Value::Null) => None,
        Some(Value::Object(b)) => {
            let Some(ts) = b.get("ts").and_then(Value::as_i64) else {
                return Err(invalid());
            };
            let Some(id) = b.get("id").and_then(Value::as_str) else {
                return Err(invalid());
            };
            if !is_inbox_review_id(id) {
                return Err(invalid());
            }
            Some((ts, id.to_owned()))
        }
        Some(_) => return Err(invalid()),
    };
    let (resume_id, resume_index) = match (obj.get("resumeId"), obj.get("resumeIndex")) {
        (None | Some(Value::Null), None | Some(Value::Null)) => (None, 0),
        (Some(Value::String(rid)), Some(idx_val)) => {
            let Some(idx) = idx_val.as_u64() else {
                return Err(invalid());
            };
            let Ok(idx_usize) = usize::try_from(idx) else {
                return Err(invalid());
            };
            if !is_inbox_review_id(rid) || idx_usize == 0 {
                return Err(invalid());
            }
            (Some(rid.clone()), idx_usize)
        }
        _ => return Err(invalid()),
    };
    Ok(InboxReviewCursor {
        before,
        resume_id,
        resume_index,
    })
}

struct InboxBlobPartMeta<'a> {
    part_id: &'a str,
    storage_url: &'a str,
    blob_rowid: i64,
    blob_size: u64,
    blob_filename: &'a str,
    blob_mime: &'a str,
}

fn compute_inbox_attachment_proof(
    review: &InboxReviewInput,
    account: &InboxAccountMeta,
    msg: &InboxSourceRow,
    part: &InboxBlobPartMeta<'_>,
) -> String {
    let proof_input = json!([
        "morrow-inbox-attachment-proof-v1",
        [
            review.id,
            review.draft_id,
            review.account_id,
            review.body_epoch,
            review.draft_revision,
            review.recipients,
        ],
        [
            account.created_at,
            account.auth_kind,
            account.mail_transport,
            account.gmail_generation,
            account.username,
            account.imap_host,
            account.imap_port,
            account.imap_tls,
        ],
        [
            msg.id,
            msg.folder_path,
            msg.uid,
            msg.uid_validity,
            msg.gmail_id,
            msg.rfc_message_id,
            msg.from_addr,
            msg.from_display_name,
            msg.subject,
            msg.date_iso,
            msg.attachments_json,
        ],
        [
            part.part_id,
            part.storage_url,
            part.blob_rowid,
            part.blob_size,
            part.blob_filename,
            part.blob_mime,
        ]
    ]);
    let bytes = serde_json::to_vec(&proof_input).unwrap_or_default();
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(&bytes) {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

struct InboxSourceRow {
    id: String,
    folder_path: String,
    uid: i64,
    uid_validity: i64,
    gmail_id: Option<String>,
    rfc_message_id: Option<String>,
    from_addr: String,
    from_address: Option<String>,
    from_display_name: String,
    subject: String,
    date_iso: String,
    list_sort_ts: i64,
    attachments_json: String,
    is_draft: i64,
    draft_pending: i64,
}

fn extract_part_id(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if is_inbox_review_id(s) => Some(s.clone()),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                let s = i.to_string();
                is_inbox_review_id(&s).then_some(s)
            } else if let Some(u) = n.as_u64() {
                let s = u.to_string();
                is_inbox_review_id(&s).then_some(s)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn collect_local_inbox_files(
    db: &Connection,
    has_blobs: bool,
    has_gmail_messages: bool,
    review: &InboxReviewInput,
    account: &InboxAccountMeta,
    inbox: &InboxFolderMeta,
    msg: &InboxSourceRow,
) -> Vec<Value> {
    if !has_blobs || msg.is_draft != 0 || msg.draft_pending != 0 {
        return Vec::new();
    }
    if account.mail_transport == "gmail_api" {
        let Some(gid) = msg.gmail_id.as_deref().filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        if has_gmail_messages {
            let labels_raw: Option<String> = db
                .prepare_cached(
                    "SELECT labels_json FROM main.gmail_messages WHERE account_id COLLATE BINARY = ?1 AND provider_id COLLATE BINARY = ?2 LIMIT 1",
                )
                .ok()
                .and_then(|mut s| s.query_row(params![account.id, gid], |r| r.get(0)).optional().ok().flatten());
            let labels: Vec<String> = labels_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .unwrap_or_default();
            let in_inbox = labels.iter().any(|l| l == "INBOX")
                && !labels.iter().any(|l| l == "TRASH" || l == "SPAM");
            if !in_inbox {
                return Vec::new();
            }
        }
    }
    let expected_validity = if account.mail_transport == "gmail_api" {
        account.gmail_generation.unwrap_or(0)
    } else {
        inbox.uid_validity.unwrap_or(0)
    };
    if msg.uid > 0 && expected_validity > 0 && msg.uid_validity != expected_validity {
        return Vec::new();
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&msg.attachments_json) else {
        return Vec::new();
    };
    if items.is_empty() {
        return Vec::new();
    }
    let mut id_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for item in &items {
        if let Some(pid) = extract_part_id(item.get("id")) {
            *id_counts.entry(pid).or_insert(0) += 1;
        }
    }
    let mut blob_stmt = match db.prepare_cached(
        "SELECT rowid, length(data), filename, mime FROM main.blobs WHERE id COLLATE BINARY = ?1",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in &items {
        let Some(part_id) = extract_part_id(item.get("id")) else {
            continue;
        };
        if id_counts.get(&part_id).copied() != Some(1) {
            continue;
        }
        let Some(storage_url) = item.get("storageUrl").and_then(Value::as_str) else {
            continue;
        };
        let Some(blob_id) = valid_local_storage_blob_id(storage_url) else {
            continue;
        };
        let blob_meta: Option<(i64, i64, String, String)> = blob_stmt
            .query_row([blob_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()
            .ok()
            .flatten();
        let Some((blob_rowid, blob_len_i64, blob_filename, blob_mime)) = blob_meta else {
            continue;
        };
        let Ok(blob_size) = u64::try_from(blob_len_i64) else {
            continue;
        };
        if blob_size == 0 || blob_size > morrow_compose_reply::storage::ATTACHMENT_CAP {
            continue;
        }
        if let Some(stated) = item.get("size").filter(|v| !v.is_null()) {
            if stated.as_u64() != Some(blob_size) {
                continue;
            }
        }
        let filename = item
            .get("filename")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let trimmed = blob_filename.trim();
                if trimmed.is_empty() {
                    "attachment"
                } else {
                    trimmed
                }
            });
        let proof = compute_inbox_attachment_proof(
            review,
            account,
            msg,
            &InboxBlobPartMeta {
                part_id: &part_id,
                storage_url,
                blob_rowid,
                blob_size,
                blob_filename: &blob_filename,
                blob_mime: &blob_mime,
            },
        );
        out.push(json!({
            "id": part_id,
            "filename": filename,
            "size": blob_size,
            "proof": proof,
        }));
    }
    out
}

fn handle_inbox_attachment_review(db: &Connection, payload: &Value) -> Result<Value, Value> {
    let review = parse_inbox_review(payload)?;
    let (account, inbox_opt) = load_inbox_review_target(db, &review)?;
    if let Some(check_val) = payload.get("checkDraft") {
        if check_val == &Value::Bool(true) {
            return Ok(json!({ "current": true }));
        }
        if !check_val.is_null() && check_val != &Value::Bool(false) {
            return Err(error_envelope(
                "inbox_attachment",
                "The Inbox attachment review is invalid. Open it again from the draft.",
            ));
        }
    }
    let cursor = parse_inbox_review_cursor(payload.get("cursor"))?;
    let Some(inbox) = inbox_opt else {
        return Ok(json!({ "sources": [], "nextCursor": Value::Null }));
    };

    let msg_col = |name: &str, fallback: &str| -> String {
        if has_column(db, "messages", name) {
            name.to_owned()
        } else {
            fallback.to_owned()
        }
    };
    let mut bindings: Vec<rusqlite::types::Value> =
        vec![account.id.clone().into(), inbox.path.clone().into()];
    let before_clause = if let Some((ts, ref bid)) = cursor.before {
        bindings.push(ts.into());
        bindings.push(bid.clone().into());
        " AND (list_sort_ts < ?3 OR (list_sort_ts = ?3 AND id COLLATE BINARY < ?4))"
    } else {
        ""
    };
    let limit_param = bindings.len() + 1;
    bindings.push(
        i64::try_from(DRAFT_INBOX_PAGE_MESSAGES + 1)
            .unwrap_or(21)
            .into(),
    );
    let sql = format!(
        "SELECT id, folder_path, {uid}, {uid_val}, {gmail_id}, {rfc_id}, from_addr, {from_address},
                {from_display_name}, subject, date_iso, list_sort_ts, {attachments_json}, {is_draft}, {draft_pending}
         FROM main.messages
         WHERE account_id COLLATE BINARY = ?1
           AND folder_path COLLATE BINARY = ?2{before_clause}
         ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC
         LIMIT ?{limit_param}",
        uid = msg_col("uid", "0"),
        uid_val = msg_col("uid_validity", "0"),
        gmail_id = msg_col("gmail_id", "NULL"),
        rfc_id = msg_col("rfc_message_id", "NULL"),
        from_address = msg_col("from_address", "NULL"),
        from_display_name = msg_col("from_display_name", "NULL"),
        attachments_json = msg_col("attachments_json", "'[]'"),
        is_draft = msg_col("is_draft", "0"),
        draft_pending = msg_col("draft_pending", "0"),
    );
    let rows: Vec<InboxSourceRow> = {
        let mut stmt = db
            .prepare_cached(&sql)
            .map_err(|err| map_db_err(err, "mail_db", "Inbox attachment query failed."))?;
        let mapped = stmt
            .query_map(params_from_iter(&bindings), |row| {
                Ok(InboxSourceRow {
                    id: row.get(0)?,
                    folder_path: row.get(1)?,
                    uid: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    uid_validity: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    gmail_id: row.get(4)?,
                    rfc_message_id: row.get(5)?,
                    from_addr: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    from_address: row.get(7)?,
                    from_display_name: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
                    subject: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    date_iso: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
                    list_sort_ts: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
                    attachments_json: row
                        .get::<_, Option<String>>(12)?
                        .unwrap_or_else(|| "[]".to_owned()),
                    is_draft: row.get::<_, Option<i64>>(13)?.unwrap_or(0),
                    draft_pending: row.get::<_, Option<i64>>(14)?.unwrap_or(0),
                })
            })
            .map_err(|err| map_db_err(err, "mail_db", "Inbox attachment query failed."))?;
        mapped
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| map_db_err(err, "mail_db", "Inbox attachment query failed."))?
    };

    let has_blobs = has_table(db, "blobs");
    let has_gmail_messages =
        has_column(db, "messages", "gmail_id") && has_table(db, "gmail_messages");
    let mut sources = Vec::new();
    let mut remaining = DRAFT_INBOX_PAGE_FILES;
    let mut before = cursor.before;
    let before_json = |b: &Option<(i64, String)>| -> Value {
        match b {
            Some((ts, id)) => json!({ "ts": ts, "id": id }),
            None => Value::Null,
        }
    };

    for (index, row) in rows.iter().take(DRAFT_INBOX_PAGE_MESSAGES).enumerate() {
        let parts = collect_local_inbox_files(
            db,
            has_blobs,
            has_gmail_messages,
            &review,
            &account,
            &inbox,
            row,
        );
        let start = if cursor.resume_id.as_deref() == Some(row.id.as_str()) {
            cursor.resume_index
        } else {
            0
        };
        if start < parts.len() {
            let take = (parts.len() - start).min(remaining);
            let files = parts[start..start + take].to_vec();
            let from_display = if row.from_addr.is_empty() && row.from_display_name.is_empty() {
                row.from_address.clone().unwrap_or_default()
            } else {
                let name_opt = if row.from_display_name.is_empty() {
                    None
                } else {
                    Some(row.from_display_name.clone())
                };
                sender_preview(row.from_addr.clone(), row.from_address.clone(), name_opt)
            };
            if !files.is_empty() {
                sources.push(json!({
                    "id": row.id,
                    "from": from_display,
                    "subject": row.subject,
                    "date": row.date_iso,
                    "files": files,
                }));
            }
            if parts.len() > start + take {
                return Ok(json!({
                    "sources": sources,
                    "nextCursor": {
                        "before": before_json(&before),
                        "resumeId": row.id,
                        "resumeIndex": start + take,
                    },
                }));
            }
            remaining -= take;
        }
        before = Some((row.list_sort_ts, row.id.clone()));
        if remaining == 0 || index == DRAFT_INBOX_PAGE_MESSAGES - 1 {
            let next_cursor = if rows.len() > index + 1 {
                json!({ "before": before_json(&before) })
            } else {
                Value::Null
            };
            return Ok(json!({
                "sources": sources,
                "nextCursor": next_cursor,
            }));
        }
    }

    Ok(json!({
        "sources": sources,
        "nextCursor": Value::Null,
    }))
}

#[cfg(test)]
mod thread_summary_tests {
    use super::*;

    #[test]
    fn thread_headers_include_optional_metadata_and_keep_scope_and_order() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL COLLATE NOCASE, folder_path TEXT NOT NULL,
                thread_id TEXT NOT NULL COLLATE NOCASE, subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                date_iso TEXT NOT NULL DEFAULT '', list_sort_ts INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO messages (id, account_id, folder_path, thread_id, list_sort_ts) VALUES
                ('z', 'a', 'Missing', 't', 200), ('a', 'a', 'Sent', 't', 200),
                ('source', 'a', 'INBOX', 't', 100), ('other', 'A', 'Sent', 't', 300),
                ('other-thread', 'a', 'INBOX', 'T', 400);",
        )
        .unwrap();
        let payload = json!({
            "accountId": "a", "threadId": "t", "emailId": "source", "headersOnly": true
        });
        let legacy = handle_list_thread_messages_with_db(&conn, &payload).unwrap();
        assert_eq!(legacy.as_array().unwrap().len(), 3);
        assert_eq!(legacy[0]["id"], "source");
        for key in [
            "fromAddress",
            "dateSource",
            "gmailId",
            "messageId",
            "folderWellKnown",
        ] {
            assert_eq!(legacy[0][key], Value::Null);
        }
        assert_eq!(legacy[0]["draftPending"], false);
        assert_eq!(legacy[0]["bodyEpoch"], 0);

        conn.execute_batch(
            "ALTER TABLE messages ADD COLUMN from_address TEXT;
             ALTER TABLE messages ADD COLUMN date_source TEXT;
             ALTER TABLE messages ADD COLUMN gmail_id TEXT;
             ALTER TABLE messages ADD COLUMN rfc_message_id TEXT;
             ALTER TABLE messages ADD COLUMN draft_pending INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, well_known TEXT,
                PRIMARY KEY (account_id, path)
             );
             INSERT INTO folders VALUES ('a', 'Sent', 'sentitems'), ('A', 'Sent', 'junkemail'),
                ('a', 'sent', 'deleteditems');
             UPDATE messages SET from_address = 'owner@example.invalid', date_source = 'unknown',
                gmail_id = 'gmail-1', rfc_message_id = '<one@example.invalid>', draft_pending = 1
                WHERE id = 'a';",
        )
        .unwrap();
        let rows = read_thread(&conn, "a", "t").unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["source", "a", "z"]);
        assert_eq!(rows[1]["fromAddress"], "owner@example.invalid");
        assert_eq!(rows[1]["dateSource"], "unknown");
        assert_eq!(rows[1]["gmailId"], "gmail-1");
        assert_eq!(rows[1]["messageId"], "<one@example.invalid>");
        assert_eq!(rows[1]["draftPending"], true);
        assert_eq!(rows[1]["folderWellKnown"], "sentitems");
        assert_eq!(rows[2]["folderWellKnown"], Value::Null);
    }
}

#[cfg(test)]
mod inbox_attachment_review_tests {
    use super::*;

    fn seed_inbox_review_db(conn: &Connection) -> String {
        conn.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL,
                imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL,
                smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL,
                delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL,
                display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap',
                auth_kind TEXT NOT NULL DEFAULT 'password', gmail_generation INTEGER
             );
             CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT,
                uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                synced_at INTEGER, provider_id TEXT, PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT,
                attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1,
                body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT,
                disposition_json TEXT, gmail_id TEXT
             );
             CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, mail_transport)
             VALUES ('acct-1', 'owner@example.invalid', 'owner@example.invalid', 'custom', 'imap.example.invalid', 993, 1, 'smtp.example.invalid', 587, 1, 1000, 'imap')",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
                ('acct-1', 'INBOX', 'Inbox', 'inbox', 7),
                ('acct-1', 'Drafts', 'Drafts', 'drafts', 1),
                ('acct-1', 'Archive', 'Archive', 'archive', 2);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, is_draft, html_body, text_body, attachments_json)
             VALUES ('draft-1', 'acct-1', 'Drafts', 0, 0, 'draft-1', '<d@example.invalid>', 'Draft', 'owner@example.invalid', 'owner@example.invalid', '[\"to@example.invalid\"]', '2026-12-09T00:00:00.000Z', 5000, 1, '<p>Hi</p>', 'Hi', '[]')",
            [],
        )
        .unwrap();
        let (draft_row, _) = load_draft_row_for_revision(conn, "draft-1")
            .unwrap()
            .unwrap();
        morrow_compose_reply::storage::draft_revision(&draft_row)
    }

    fn setup_inbox_review_db() -> (Connection, String) {
        let conn = Connection::open_in_memory().unwrap();
        let rev = seed_inbox_review_db(&conn);
        (conn, rev)
    }

    #[test]
    fn inbox_attachment_review_paginates_filters_and_checks_draft() {
        let (conn, rev) = setup_inbox_review_db();
        conn.execute(
            "INSERT INTO blobs (id, filename, mime, data) VALUES
                ('blob-1', 'quote.pdf', 'application/pdf', X'255044462d31'),
                ('blob-2', 'terms.txt', 'text/plain', X'7465726d73'),
                ('blob-other', 'secret.txt', 'text/plain', X'736563726574')",
            [],
        )
        .unwrap();
        // Insert 22 inbox messages: newest 20 have only blob-1 on msg 1, rest empty -> page 1 returns msg 1 + nextCursor, page 2 returns msg 22.
        for i in 1..=22i64 {
            let id = format!("in-{i:02}");
            let ts = 10_000 - i;
            let att = if i == 1 {
                r#"[{"id":"p1","filename":"quote.pdf","size":6,"storageUrl":"local:blob-1"}]"#
            } else if i == 22 {
                r#"[{"id":"p2","filename":"terms.txt","size":5,"storageUrl":"local:blob-2"}]"#
            } else {
                "[]"
            };
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, attachments_json)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 7, ?1, ?3, 'Sender <s@example.invalid>', '2026-12-09T01:00:00Z', ?4, ?5)",
                params![id, i, format!("Subject {i}"), ts, att],
            )
            .unwrap();
        }
        // Non-inbox message must never appear
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, attachments_json)
             VALUES ('arch-1', 'acct-1', 'Archive', 99, 2, 'arch-1', 'Archived', 'x@example.invalid', '2026-12-09T02:00:00Z', 20000, '[{\"id\":\"pa\",\"filename\":\"secret.txt\",\"size\":6,\"storageUrl\":\"local:blob-other\"}]')",
            [],
        )
        .unwrap();

        let review = json!({
            "id": "11111111-2222-4333-8444-555555555555",
            "draftId": "draft-1",
            "accountId": "acct-1",
            "bodyEpoch": 0,
            "draftRevision": rev,
            "recipients": ["to@example.invalid", "", ""],
        });

        let mut cache = CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols: SummaryColumns::default(),
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: false,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };
        cache.summary_cols = SummaryColumns::detect(&cache.conn);

        // strictLocal: false must fail closed
        let bad = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "strictLocal": false, "inboxAttachmentReview": review }),
        );
        assert!(bad.is_err());

        // Page 1
        let page1 = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "strictLocal": true, "inboxAttachmentReview": review, "cursor": null }),
        )
        .unwrap();
        assert_eq!(page1["sources"].as_array().unwrap().len(), 1);
        assert_eq!(page1["sources"][0]["id"], "in-01");
        assert_eq!(page1["sources"][0]["files"][0]["filename"], "quote.pdf");
        assert_eq!(page1["sources"][0]["files"][0]["size"], 6);
        let proof1 = page1["sources"][0]["files"][0]["proof"].as_str().unwrap();
        assert_eq!(proof1.len(), 64);
        assert!(page1["nextCursor"].is_object());

        // Page 2
        let page2 = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "strictLocal": true, "inboxAttachmentReview": review, "cursor": page1["nextCursor"] }),
        )
        .unwrap();
        assert_eq!(page2["sources"].as_array().unwrap().len(), 1);
        assert_eq!(page2["sources"][0]["id"], "in-22");
        assert!(page2["nextCursor"].is_null());

        // checkDraft
        let check = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "strictLocal": true, "inboxAttachmentReview": review, "checkDraft": true }),
        )
        .unwrap();
        assert_eq!(check["current"], true);
    }

    #[test]
    fn inbox_attachment_review_splits_more_than_40_files_via_resume_cursor() {
        let (conn, rev) = setup_inbox_review_db();
        let mut att_arr = Vec::new();
        for idx in 1..=45 {
            let bid = format!("b-{idx:02}");
            conn.execute(
                "INSERT INTO blobs (id, filename, mime, data) VALUES (?1, ?2, 'text/plain', X'6162')",
                params![bid, format!("f-{idx:02}.txt")],
            )
            .unwrap();
            att_arr.push(json!({
                "id": format!("p-{idx:02}"),
                "filename": format!("f-{idx:02}.txt"),
                "size": 2,
                "storageUrl": format!("local:{bid}"),
            }));
        }
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, attachments_json)
             VALUES ('in-big', 'acct-1', 'INBOX', 1, 7, 'in-big', 'Big', 's@example.invalid', '2026-12-09T01:00:00Z', 9000, ?1)",
            [serde_json::to_string(&att_arr).unwrap()],
        )
        .unwrap();

        let review = json!({
            "id": "11111111-2222-4333-8444-555555555555",
            "draftId": "draft-1",
            "accountId": "acct-1",
            "bodyEpoch": 0,
            "draftRevision": rev,
            "recipients": ["", "", ""],
        });
        let mut cache = CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols: SummaryColumns::default(),
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: false,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };
        cache.summary_cols = SummaryColumns::detect(&cache.conn);

        let p1 = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "strictLocal": true, "inboxAttachmentReview": review }),
        )
        .unwrap();
        assert_eq!(p1["sources"][0]["files"].as_array().unwrap().len(), 40);
        assert_eq!(p1["nextCursor"]["resumeId"], "in-big");
        assert_eq!(p1["nextCursor"]["resumeIndex"], 40);

        let p2 = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "strictLocal": true, "inboxAttachmentReview": review, "cursor": p1["nextCursor"] }),
        )
        .unwrap();
        assert_eq!(p2["sources"][0]["files"].as_array().unwrap().len(), 5);
        assert!(p2["nextCursor"].is_null());
    }

    #[test]
    fn inbox_attachment_review_roundtrips_proof_and_pin_selection_with_compose_reply() {
        use morrow_ipc_dispatcher::spoke::SpokeHost;
        use morrow_ipc_dispatcher::Window;

        struct TestSpokeHost {
            dir: std::path::PathBuf,
            window: Window,
        }
        impl SpokeHost for TestSpokeHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir)
            }
            fn window(&self) -> Window {
                self.window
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

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("mail.sqlite");
        let rev = {
            let file_rw = Connection::open(&db_path).unwrap();
            let rev = seed_inbox_review_db(&file_rw);
            file_rw
                .execute(
                    "INSERT INTO blobs (id, filename, mime, data) VALUES ('blob-e2e', 'quote.pdf', 'application/pdf', X'66697874757265')",
                    [],
                )
                .unwrap();
            file_rw
                .execute(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, attachments_json)
                     VALUES ('in-e2e', 'acct-1', 'INBOX', 1, 7, 'in-e2e', 'Source quote', 'Source <source@example.invalid>', '2026-12-09T01:00:00Z', 9000, '[{\"id\":\"2\",\"filename\":\"Inbox quote.pdf\",\"size\":7,\"mimeType\":\"application/pdf\",\"storageUrl\":\"local:blob-e2e\"}]')",
                    [],
                )
                .unwrap();
            rev
        };

        let file_ro = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let mut cache = CachedDb {
            conn: file_ro,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols: SummaryColumns::default(),
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: false,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };
        cache.summary_cols = SummaryColumns::detect(&cache.conn);

        let review = json!({
            "id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "draftId": "draft-1",
            "accountId": "acct-1",
            "bodyEpoch": 0,
            "draftRevision": rev,
            "recipients": ["to@example.invalid", "", ""],
        });
        let list_res = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "strictLocal": true, "inboxAttachmentReview": review, "cursor": null }),
        )
        .unwrap();
        let proof = list_res["sources"][0]["files"][0]["proof"]
            .as_str()
            .unwrap()
            .to_owned();

        let mut compose_host = TestSpokeHost {
            dir: tmp.path().to_path_buf(),
            window: Window::Compose,
        };
        let pin_res = morrow_compose_reply::ipc::dispatch(
            &mut compose_host,
            "mail:prepareDraft",
            &json!({
                "strictLocal": true,
                "pinSelection": true,
                "inboxAttachmentReview": review,
                "requestId": "req-pin-1",
                "existingBytes": 0,
                "parts": [{ "emailId": "in-e2e", "partId": "2", "proof": proof }],
            }),
        )
        .unwrap();
        assert_eq!(pin_res["value"]["success"], true);
        let content_proof = pin_res["value"]["data"]["attachments"][0]["contentProof"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(content_proof.len(), 64);

        // Confirm returns bytes as Buffer JSON object.
        let confirm_res = morrow_compose_reply::ipc::dispatch(
            &mut compose_host,
            "mail:prepareDraft",
            &json!({
                "strictLocal": true,
                "inboxAttachmentReview": review,
                "requestId": "req-confirm-1",
                "existingBytes": 0,
                "parts": [{ "emailId": "in-e2e", "partId": "2", "proof": proof, "contentProof": content_proof }],
            }),
        )
        .unwrap();
        assert_eq!(confirm_res["value"]["success"], true);
        let att = &confirm_res["value"]["data"]["attachments"][0];
        assert_eq!(att["filename"], "Inbox quote.pdf");
        assert_eq!(att["mimeType"], "application/pdf");
        assert_eq!(att["size"], 7);
        assert_eq!(att["bytes"]["type"], "Buffer");
        assert_eq!(att["bytes"]["encoding"], "base64");
        assert_eq!(att["bytes"]["data"], "Zml4dHVyZQ==");

        // Fail-closed checks: tampered proof, tampered contentProof, oversize existingBytes, Window::Reader, and mutated blob bytes.
        let bad_proof = format!("0{}", &proof[1..]);
        let bad_pin = morrow_compose_reply::ipc::dispatch(
            &mut compose_host,
            "mail:prepareDraft",
            &json!({
                "strictLocal": true,
                "pinSelection": true,
                "inboxAttachmentReview": review,
                "requestId": "req-bad-1",
                "existingBytes": 0,
                "parts": [{ "emailId": "in-e2e", "partId": "2", "proof": bad_proof }],
            }),
        )
        .unwrap();
        assert_eq!(bad_pin["value"]["success"], false);

        let bad_cp = format!("0{}", &content_proof[1..]);
        let bad_confirm = morrow_compose_reply::ipc::dispatch(
            &mut compose_host,
            "mail:prepareDraft",
            &json!({
                "strictLocal": true,
                "inboxAttachmentReview": review,
                "requestId": "req-bad-2",
                "existingBytes": 0,
                "parts": [{ "emailId": "in-e2e", "partId": "2", "proof": proof, "contentProof": bad_cp }],
            }),
        )
        .unwrap();
        assert_eq!(bad_confirm["value"]["success"], false);

        let oversize = morrow_compose_reply::ipc::dispatch(
            &mut compose_host,
            "mail:prepareDraft",
            &json!({
                "strictLocal": true,
                "inboxAttachmentReview": review,
                "requestId": "req-bad-3",
                "existingBytes": 25 * 1024 * 1024,
                "parts": [{ "emailId": "in-e2e", "partId": "2", "proof": proof, "contentProof": content_proof }],
            }),
        )
        .unwrap();
        assert_eq!(oversize["value"]["success"], false);

        let mut reader_host = TestSpokeHost {
            dir: tmp.path().to_path_buf(),
            window: Window::Reader,
        };
        assert!(morrow_compose_reply::ipc::dispatch(
            &mut reader_host,
            "mail:prepareDraft",
            &json!({
                "strictLocal": true,
                "pinSelection": true,
                "inboxAttachmentReview": review,
                "requestId": "req-bad-4",
                "existingBytes": 0,
                "parts": [{ "emailId": "in-e2e", "partId": "2", "proof": proof }],
            }),
        )
        .is_none());

        // Mutate blob bytes with same length -> contentProof must reject confirm.
        drop(cache);
        {
            let rw = Connection::open(&db_path).unwrap();
            rw.execute(
                "UPDATE blobs SET data = X'6368616e676564' WHERE id = 'blob-e2e'",
                [],
            )
            .unwrap();
        }
        let changed_confirm = morrow_compose_reply::ipc::dispatch(
            &mut compose_host,
            "mail:prepareDraft",
            &json!({
                "strictLocal": true,
                "inboxAttachmentReview": review,
                "requestId": "req-bad-5",
                "existingBytes": 0,
                "parts": [{ "emailId": "in-e2e", "partId": "2", "proof": proof, "contentProof": content_proof }],
            }),
        )
        .unwrap();
        assert_eq!(changed_confirm["value"]["success"], false);
    }

    #[test]
    fn live_queries_attach_action_generation_from_mail_actions() {
        let (conn, _rev) = setup_inbox_review_db();
        register_sqlite_functions(&conn).unwrap();
        conn.execute_batch(
            "ALTER TABLE messages ADD COLUMN has_body INTEGER DEFAULT 1;
            CREATE TABLE mail_actions (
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
                created_at INTEGER NOT NULL
            );
            INSERT INTO messages (
                id, account_id, folder_path, uid, uid_validity, thread_id, subject,
                from_addr, date_iso, list_sort_ts, unread, starred
            ) VALUES
                ('m-gen', 'acct-1', 'INBOX', 10, 7, 'thr-gen', 'Alpha action', 'Sender <sender@example.invalid>', '2026-12-10T01:00:00Z', 9001, 1, 0),
                ('m-none', 'acct-1', 'INBOX', 11, 7, 'thr-gen', 'Alpha untouched', 'Sender <sender@example.invalid>', '2026-12-10T02:00:00Z', 9002, 1, 0);
            INSERT INTO mail_actions (
                id, batch_id, message_id, account_id, generation, intent_json, prior_json,
                prior_row_json, source_json, phase, receipt, error, undo_op_id, created_at
            ) VALUES
                ('act-1', 'b1', 'm-gen', 'acct-1', 1, '{}', '{}', NULL, '{}', 'closed', 'completed', NULL, NULL, 1),
                ('act-2', 'b2', 'm-gen', 'acct-1', 3, '{}', '{}', NULL, '{}', 'closed', 'failed', 'err', NULL, 2);",
        )
        .unwrap();

        let mut cache = CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols: SummaryColumns::default(),
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: false,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };
        cache.summary_cols = SummaryColumns::detect(&cache.conn);

        let list_res = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "accountId": "acct-1", "folderId": "INBOX", "limit": 10, "offset": 0 }),
        )
        .unwrap();
        let list_emails = list_res["emails"].as_array().unwrap();
        assert_eq!(list_emails[0]["id"], "m-none");
        assert_eq!(list_emails[0]["actionGeneration"], 0);
        assert_eq!(list_emails[1]["id"], "m-gen");
        assert_eq!(list_emails[1]["actionGeneration"], 3);

        let search_res = handle_search_with_cache(
            &mut cache,
            &json!({ "query": "Alpha", "accountId": "acct-1" }),
        )
        .unwrap();
        let search_rows = search_res.as_array().unwrap();
        let gen_search = search_rows.iter().find(|r| r["id"] == "m-gen").unwrap();
        let none_search = search_rows.iter().find(|r| r["id"] == "m-none").unwrap();
        assert_eq!(gen_search["actionGeneration"], 3);
        assert_eq!(none_search["actionGeneration"], 0);

        let sender_res = handle_search_sender_with_cache(
            &mut cache,
            &json!({ "address": "sender@example.invalid" }),
        )
        .unwrap();
        let sender_rows = sender_res["rows"].as_array().unwrap();
        assert_eq!(
            sender_rows.iter().find(|r| r["id"] == "m-gen").unwrap()["actionGeneration"],
            3
        );
        assert_eq!(
            sender_rows.iter().find(|r| r["id"] == "m-none").unwrap()["actionGeneration"],
            0
        );

        let opened = handle_open_email_with_db(
            &cache.conn,
            &json!({ "accountId": "acct-1", "emailId": "m-gen", "includeThread": true }),
            true,
        )
        .unwrap();
        assert_eq!(opened["email"]["actionGeneration"], 3);
        assert_eq!(
            opened["threadMessages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == "m-gen")
                .unwrap()["actionGeneration"],
            3
        );
    }

    #[test]
    fn perf_w1_indexes_eliminate_table_scans_in_explain_query_plan() {
        let conn = Connection::open_in_memory().unwrap();
        register_sqlite_functions(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             CREATE TABLE folders (
                 account_id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 well_known TEXT,
                 PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL DEFAULT 0,
                 uid_validity INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 from_address TEXT,
                 from_display_name TEXT,
                 to_json TEXT NOT NULL DEFAULT '[]',
                 cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]',
                 date_iso TEXT NOT NULL DEFAULT '',
                 list_sort_ts INTEGER NOT NULL DEFAULT 0,
                 unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 has_body INTEGER DEFAULT 1,
                 gmail_id TEXT
             );
             CREATE TABLE snooze (
                 account_id TEXT NOT NULL,
                 thread_id TEXT NOT NULL,
                 until_iso TEXT NOT NULL,
                 PRIMARY KEY (account_id, thread_id)
             );
             CREATE TABLE message_fts (
                 term TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             );
             CREATE INDEX message_fts_message ON message_fts(message_id);
             CREATE TABLE mail_actions (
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
                 created_at INTEGER NOT NULL
             );
             INSERT INTO accounts (id) VALUES ('acct-1');
             INSERT INTO folders (account_id, path, well_known) VALUES
                 ('acct-1', 'INBOX', 'inbox'),
                 ('acct-1', 'Drafts', 'drafts');
             INSERT INTO messages (id, account_id, folder_path, thread_id, list_sort_ts, unread, is_draft) VALUES
                 ('m-in', 'acct-1', 'INBOX', 'thr-1', 100, 1, 0),
                 ('m-draft-flag', 'acct-1', 'INBOX', 'thr-2', 200, 0, 1),
                 ('m-draft-folder', 'acct-1', 'Drafts', 'thr-3', 300, 0, 0),
                 ('m-orphan-draft', 'acct-gone', 'Drafts', 'thr-4', 400, 0, 1);",
        )
        .unwrap();

        ensure_live_mail_indexes(&conn);
        ensure_deferred_mail_indexes(&conn).unwrap();

        let explain = |sql: &str| -> Vec<String> {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };

        // 1. read_thread uses messages_account_thread without full scan or temp sort.
        let thread_plan = explain(
            "SELECT id FROM main.messages
             WHERE account_id COLLATE BINARY = 'acct-1' AND thread_id COLLATE BINARY = 'thr-1'
             ORDER BY list_sort_ts ASC, id COLLATE BINARY ASC",
        );
        assert!(
            thread_plan
                .iter()
                .any(|l| l.contains("messages_account_thread")),
            "expected messages_account_thread: {thread_plan:?}"
        );
        assert!(
            !thread_plan
                .iter()
                .any(|l| l.contains("SCAN main.messages") || l.contains("TEMP B-TREE")),
            "unexpected scan/temp sort in read_thread plan: {thread_plan:?}"
        );

        // 2. count_virtual_folder_totals snoozed_candidates uses messages_account_thread.
        let snooze_plan = explain(
            "WITH active_snoozes(tid) AS (
                 SELECT DISTINCT thread_id FROM main.snooze
                 WHERE account_id COLLATE BINARY = 'acct-1'
                   AND until_iso COLLATE BINARY > '2026-01-01T00:00:00.000Z'
             ),
             snoozed_candidates(id) AS (
                 SELECT id FROM main.messages
                 WHERE account_id COLLATE BINARY = 'acct-1'
                   AND thread_id IN (SELECT tid FROM active_snoozes)
                   AND COALESCE(thread_id, '') != ''
                 UNION
                 SELECT id FROM main.messages
                 WHERE account_id COLLATE BINARY = 'acct-1'
                   AND id IN (SELECT tid FROM active_snoozes)
                   AND COALESCE(thread_id, '') = ''
             )
             SELECT COUNT(*) FROM snoozed_candidates c JOIN main.messages m ON m.id = c.id",
        );
        assert!(
            snooze_plan
                .iter()
                .any(|l| l.contains("messages_account_thread")),
            "expected messages_account_thread in snooze candidates: {snooze_plan:?}"
        );
        assert!(
            !snooze_plan.iter().any(|l| l.contains("SCAN main.messages")),
            "unexpected SCAN main.messages in snooze candidates: {snooze_plan:?}"
        );

        // 3. load_action_generations & open-phase check hit mail_actions indexes.
        let gen_plan = explain(
            "SELECT message_id, COALESCE(MAX(generation), 0)
             FROM main.mail_actions
             WHERE message_id COLLATE BINARY IN ('m-in', 'm-draft-flag')
             GROUP BY message_id",
        );
        assert!(
            gen_plan
                .iter()
                .any(|l| l.contains("idx_mail_actions_message_generation")),
            "expected idx_mail_actions_message_generation: {gen_plan:?}"
        );
        assert!(
            !gen_plan
                .iter()
                .any(|l| l.contains("SCAN main.mail_actions")),
            "unexpected SCAN main.mail_actions: {gen_plan:?}"
        );

        let open_plan = explain(
            "SELECT EXISTS (SELECT 1 FROM main.mail_actions WHERE message_id COLLATE BINARY = 'm-in' AND phase <> 'closed')",
        );
        assert!(
            open_plan
                .iter()
                .any(|l| l.contains("idx_mail_actions_message_open_phase")),
            "expected idx_mail_actions_message_open_phase: {open_plan:?}"
        );
        assert!(
            !open_plan
                .iter()
                .any(|l| l.contains("SCAN main.mail_actions")),
            "unexpected SCAN main.mail_actions: {open_plan:?}"
        );

        // 4. Aggregate Drafts uses partial index messages_drafts_sort (MULTI-INDEX OR with folder index) with zero SCAN main.messages.
        let drafts_plan = explain(
            "SELECT id FROM main.messages
             WHERE (is_draft = 1 OR (account_id COLLATE BINARY = 'acct-1' AND folder_path COLLATE BINARY = 'Drafts'))
               AND EXISTS (SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = messages.account_id)
             ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC LIMIT 50 OFFSET 0",
        );
        assert!(
            drafts_plan
                .iter()
                .any(|l| l.contains("messages_drafts_sort")),
            "expected messages_drafts_sort in aggregate drafts plan: {drafts_plan:?}"
        );
        assert!(
            !drafts_plan.iter().any(|l| l.contains("SCAN main.messages")),
            "unexpected SCAN main.messages in aggregate drafts plan: {drafts_plan:?}"
        );

        // Verify Aggregate Drafts runtime results include both is_draft=1 and Drafts-folder rows, excluding orphaned accounts.
        let mut cache = CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols: SummaryColumns::default(),
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: true,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };
        cache.summary_cols = SummaryColumns::detect(&cache.conn);
        let res = handle_list_from_cache_with_db(
            &mut cache,
            &json!({ "aggregateView": "drafts", "limit": 10, "offset": 0 }),
        )
        .unwrap();
        assert_eq!(res["total"], 2);
        let ids: Vec<&str> = res["emails"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["m-draft-folder", "m-draft-flag"]);
    }

    #[test]
    fn snooze_count_cache_hits_before_expiry_and_invalidates_after_expiry() {
        let (conn, _rev) = setup_inbox_review_db();
        register_sqlite_functions(&conn).unwrap();
        conn.execute_batch(
            "ALTER TABLE messages ADD COLUMN has_body INTEGER DEFAULT 1;
             CREATE TABLE snooze (
                 account_id TEXT NOT NULL,
                 thread_id TEXT NOT NULL,
                 until_iso TEXT NOT NULL,
                 PRIMARY KEY (account_id, thread_id)
             );
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id, subject,
                 from_addr, date_iso, list_sort_ts, unread, starred
             ) VALUES
                 ('m-keep', 'acct-1', 'INBOX', 10, 7, 'thr-keep', 'Keep', 'a@example.invalid', '2026-12-10T01:00:00Z', 9001, 1, 0),
                 ('m-snoozed', 'acct-1', 'INBOX', 11, 7, 'thr-snoozed', 'Snoozed', 'b@example.invalid', '2026-12-10T02:00:00Z', 9002, 1, 0);
             INSERT INTO snooze (account_id, thread_id, until_iso)
             VALUES ('acct-1', 'thr-expired', '2020-01-01T00:00:00.000Z');",
        )
        .unwrap();

        let mut cache = CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols: SummaryColumns::default(),
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: false,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };
        cache.summary_cols = SummaryColumns::detect(&cache.conn);
        let inbox_req =
            json!({ "accountId": "acct-1", "folderId": "INBOX", "limit": 10, "offset": 0 });

        // 1. With only expired snooze rows, count_cache is populated with valid_until_iso=None and hit on subsequent calls.
        let r1 = handle_list_from_cache_with_db(&mut cache, &inbox_req).unwrap();
        assert_eq!(r1["total"], 2);
        assert_eq!(cache.count_cache.len(), 1);
        assert_eq!(cache.count_cache[0].1.valid_until_iso, None);
        cache.count_cache[0].1.total = 777;
        let r1_cached = handle_list_from_cache_with_db(&mut cache, &inbox_req).unwrap();
        assert_eq!(
            r1_cached["total"], 777,
            "expired snooze rows must not bypass count_cache"
        );

        // 2. Insert an active snooze expiring in ~250ms: hits count_cache before expiry, auto-invalidates once expired.
        cache.count_cache.clear();
        cache
            .conn
            .execute(
                "INSERT INTO snooze (account_id, thread_id, until_iso)
                 VALUES ('acct-1', 'thr-snoozed', strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+0.25 seconds'))",
                [],
            )
            .unwrap();

        let r2 = handle_list_from_cache_with_db(&mut cache, &inbox_req).unwrap();
        assert_eq!(r2["total"], 1);
        assert_eq!(cache.count_cache.len(), 1);
        assert!(
            cache.count_cache[0].1.valid_until_iso.is_some(),
            "active snooze must record min(until_iso) on cached count"
        );

        // Mutate sentinel to prove cache hit while still before until_iso.
        cache.count_cache[0].1.total = 888;
        let r2_cached = handle_list_from_cache_with_db(&mut cache, &inbox_req).unwrap();
        assert_eq!(
            r2_cached["total"], 888,
            "unexpired snooze must reuse count_cache before until_iso"
        );

        // Wait past until_iso: cache entry must immediately invalidate and recompute the fresh count (2).
        std::thread::sleep(Duration::from_millis(320));
        let r3 = handle_list_from_cache_with_db(&mut cache, &inbox_req).unwrap();
        assert_eq!(
            r3["total"], 2,
            "expired snooze must invalidate count_cache immediately with zero stale count"
        );
        assert_eq!(cache.count_cache[0].1.valid_until_iso, None);
    }
}

#[cfg(test)]
mod exact_sender_tests {
    use super::*;

    fn seed_exact_sender_db(with_fts: bool) -> CachedDb {
        let conn = Connection::open_in_memory().unwrap();
        register_sqlite_functions(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL,
                imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL,
                smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL,
                delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL,
                display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap',
                auth_kind TEXT NOT NULL DEFAULT 'password', gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT,
                uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                synced_at INTEGER, provider_id TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT,
                attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1,
                body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT,
                disposition_json TEXT, gmail_id TEXT);
             INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
             VALUES ('a1', 'me@example.invalid', 'me@example.invalid', 'custom', 'imap', 993, 1, 'smtp', 587, 1, 1),
                    ('a2', 'other@example.invalid', 'other@example.invalid', 'custom', 'imap', 993, 1, 'smtp', 587, 1, 1);
             INSERT INTO folders (account_id, path, name, well_known, total)
             VALUES ('a1', 'INBOX', 'Inbox', 'inbox', 6),
                    ('a1', 'Archive', 'Archive', 'archive', 1),
                    ('a2', 'INBOX', 'Inbox', 'inbox', 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, from_address, date_iso, list_sort_ts, unread)
             VALUES ('m1', 'a1', 'INBOX', 1, 1, 't1', 'Order 1', 'Receipt', 'Shop <Orders@Shop.Example>', 'orders@shop.example', '2026-12-01T10:00:00Z', 1000, 0),
                    ('m2', 'a1', 'INBOX', 2, 1, 't1', 'Order 2', 'Receipt', 'orders@shop.example', NULL, '2026-12-02T10:00:00Z', 2000, 1),
                    ('m3', 'a1', 'INBOX', 3, 1, 't2', 'Legacy', 'Receipt', 'Shop Support', 'ORDERS@shop.example', '2026-12-03T10:00:00Z', 3000, 0),
                    ('m4', 'a1', 'INBOX', 4, 1, 't3', 'Fwd: orders@shop.example', 'Mentions orders@shop.example in body', 'Bob <bob@other.example>', 'bob@other.example', '2026-12-04T10:00:00Z', 4000, 0),
                    ('m5', 'a1', 'INBOX', 5, 1, 't4', 'VIP offer', 'Superstring sender', 'VIP <vip.orders@shop.example>', 'vip.orders@shop.example', '2026-12-05T10:00:00Z', 5000, 0),
                    ('m6', 'a1', 'Archive', 6, 1, 't5', 'Old order', 'Archived', 'orders@shop.example', 'orders@shop.example', '2026-11-01T10:00:00Z', 500, 0),
                    ('m7', 'a2', 'INBOX', 7, 1, 't6', 'Account 2 order', 'Other account', 'Shop <orders@shop.example>', 'orders@shop.example', '2026-12-06T10:00:00Z', 6000, 0);",
        )
        .unwrap();
        if with_fts {
            conn.execute_batch(
                "CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
                 CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject_folded TEXT NOT NULL DEFAULT '', sender_folded TEXT NOT NULL DEFAULT '', body_folded TEXT NOT NULL DEFAULT '');",
            )
            .unwrap();
            let mut fts_ins = conn
                .prepare("INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?1, ?2, ?3)")
                .unwrap();
            let mut doc_ins = conn
                .prepare("INSERT INTO message_fts_doc (message_id) VALUES (?1)")
                .unwrap();
            let rows = [
                (
                    "m1",
                    "Shop <Orders@Shop.Example> orders@shop.example",
                    "Order 1",
                ),
                ("m2", "orders@shop.example", "Order 2"),
                ("m3", "Shop Support ORDERS@shop.example", "Legacy"),
                ("m4", "Bob <bob@other.example>", "orders@shop.example"),
                ("m5", "VIP <vip.orders@shop.example>", "VIP offer"),
                ("m6", "orders@shop.example", "Old order"),
                ("m7", "Shop <orders@shop.example>", "Account 2 order"),
            ];
            for (id, sender, subj) in rows {
                doc_ins.execute([id]).unwrap();
                for tok in inspect_terms(sender).tokens {
                    fts_ins
                        .execute(rusqlite::params![tok, id, "sender"])
                        .unwrap();
                }
                for tok in inspect_terms(subj).tokens {
                    fts_ins
                        .execute(rusqlite::params![tok, id, "subject"])
                        .unwrap();
                }
            }
        }
        let summary_cols = SummaryColumns::detect(&conn);
        CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols,
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: with_fts,
            has_fts_doc: with_fts,
            has_fts_meta: false,
            fts_doc_complete: if with_fts { Some(true) } else { None },
            fts_cjk_substrings_ready: None,
        }
    }

    fn ids_from(res: &Value) -> Vec<String> {
        res["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn exact_sender_filters_bare_address_with_and_without_fts() {
        for with_fts in [false, true] {
            let mut cache = seed_exact_sender_db(with_fts);
            let before_dv: i64 = cache
                .conn
                .query_row("PRAGMA data_version", [], |r| r.get(0))
                .unwrap();

            // Active folder scope (a1/INBOX): matches m3, m2, m1; rejects body mention (m4), superstring (m5), Archive (m6), other account (m7).
            let inbox = handle_list_from_cache_with_db(
                &mut cache,
                &json!({
                    "accountId": "a1",
                    "folderId": "INBOX",
                    "exactSender": "Orders@Shop.Example",
                    "limit": 50
                }),
            )
            .unwrap();
            assert_eq!(
                ids_from(&inbox),
                vec!["m3", "m2", "m1"],
                "with_fts={with_fts}"
            );
            assert_eq!(inbox["total"], 3, "with_fts={with_fts}");

            // Archive folder scope isolates m6.
            let archive = handle_list_from_cache_with_db(
                &mut cache,
                &json!({
                    "accountId": "a1",
                    "folderId": "Archive",
                    "exactSender": "orders@shop.example",
                    "limit": 50
                }),
            )
            .unwrap();
            assert_eq!(ids_from(&archive), vec!["m6"], "with_fts={with_fts}");

            // All Inboxes spans a1+a2 INBOX (excludes Archive m6, body mention m4, superstring m5).
            let all_inbox = handle_list_from_cache_with_db(
                &mut cache,
                &json!({
                    "folderKey": "primary",
                    "mailboxes": [
                        { "accountId": "a1", "path": "INBOX" },
                        { "accountId": "a2", "path": "INBOX" }
                    ],
                    "exactSender": "orders@shop.example",
                    "limit": 50
                }),
            )
            .unwrap();
            assert_eq!(
                ids_from(&all_inbox),
                vec!["m7", "m3", "m2", "m1"],
                "with_fts={with_fts}"
            );

            // Non-email string returns 0 rows.
            let empty = handle_list_from_cache_with_db(
                &mut cache,
                &json!({
                    "accountId": "a1",
                    "folderId": "INBOX",
                    "exactSender": "not-an-email",
                    "limit": 50
                }),
            )
            .unwrap();
            assert!(ids_from(&empty).is_empty(), "with_fts={with_fts}");

            let after_dv: i64 = cache
                .conn
                .query_row("PRAGMA data_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                before_dv, after_dv,
                "exactSender must perform zero DB writes"
            );
        }
    }
}

#[cfg(test)]
mod sidecar_transient_tests {
    use super::*;

    #[test]
    fn windows_delete_pending_permission_denied_is_transient_only_for_sqlite_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let expected_transient = cfg!(windows);

        let open_journal_denied = |_dir: &Path, name: &str| -> io::Result<fs::File> {
            if name == "mail.sqlite-journal" {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "delete pending",
                ))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            }
        };
        let (err, transient) = check_db_sidecars_with_mode_and_opener(
            &open_journal_denied,
            dir.path(),
            MAIL_DB,
            SidecarMode::StrictSynthetic,
        )
        .unwrap_err();
        assert_eq!(err["error"]["code"], "mail_sidecar");
        assert_eq!(transient, expected_transient);

        let open_live_denied = |_dir: &Path, name: &str| -> io::Result<fs::File> {
            if name == "mail.sqlite.live" {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "access denied",
                ))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            }
        };
        let (live_err, live_transient) = check_db_sidecars_with_mode_and_opener(
            &open_live_denied,
            dir.path(),
            MAIL_DB,
            SidecarMode::LiveSqlite,
        )
        .unwrap_err();
        assert_eq!(live_err["error"]["code"], "mail_sidecar");
        assert!(!live_transient, ".live sidecar must never be transient");
    }
}

#[cfg(test)]
mod w8_rust_3_tests {
    use super::*;

    fn seed_basic_mail_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        register_sqlite_functions(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL,
                imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL,
                smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL,
                delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL,
                display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap',
                auth_kind TEXT NOT NULL DEFAULT 'password', gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT,
                uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                synced_at INTEGER, provider_id TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT,
                attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1,
                body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT,
                disposition_json TEXT, gmail_id TEXT);
             INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
             VALUES ('a1', 'me@example.invalid', 'me@example.invalid', 'custom', 'imap', 993, 1, 'smtp', 587, 1, 1);
             INSERT INTO folders (account_id, path, name, well_known, total)
             VALUES ('a1', 'INBOX', 'Inbox', 'inbox', 0);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn warm_attachment_meta_cache_stale_generation_does_not_wipe_newer_entries() {
        struct HookReset;
        impl Drop for HookReset {
            fn drop(&mut self) {
                TEST_WARM_ATTACHMENT_AFTER_FETCH_HOOK.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        }
        let _reset = HookReset;

        let conn = seed_basic_mail_db();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, has_attachments, attachments_json)
             VALUES ('m1', 'a1', 'INBOX', 1, 1, 't1', 'Doc 1', 'body', 'a@b.invalid', '2026-12-01T10:00:00Z', 1000, 1, '[{\"filename\":\"alpha.pdf\"}]')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, has_attachments, attachments_json)
             VALUES ('m3', 'a1', 'INBOX', 3, 1, 't3', 'Doc 3', 'body', 'a@b.invalid', '2026-12-01T10:02:00Z', 1002, 1, '[{\"filename\":\"gamma.pdf\"}]')",
            [],
        )
        .unwrap();

        let cols = SummaryColumns::detect(&conn);
        let cache_arc = Arc::new(Mutex::new(AttachmentMetaCache::default()));
        let hook_cache = Arc::clone(&cache_arc);

        TEST_WARM_ATTACHMENT_AFTER_FETCH_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut guard = hook_cache.lock().unwrap();
                guard.gen = guard.gen.wrapping_add(1).max(1);
                let newer_gen = guard.gen;
                let acct_idx = guard.intern_account("a1").unwrap();
                let folder_idx = guard.intern_folder("INBOX").unwrap();
                let (mut newer_entry, _) =
                    parse_attachment_meta(Some("[{\"filename\":\"beta.pdf\"}]"), false);
                newer_entry.account_idx = acct_idx;
                newer_entry.folder_idx = folder_idx;
                newer_entry.list_sort_ts = 2000;
                newer_entry.gen = newer_gen;
                guard.entries.insert("m2".into(), newer_entry);
                // Simulate m1 deleted and m3 moved to uncacheable_ids in the newer generation.
                guard.uncacheable_ids.push("m3".into());
                guard.warm_data_version = Some(2);
            }));
        });

        let tx = conn.unchecked_transaction().unwrap();
        let warm_ok = warm_attachment_meta_cache(&tx, cols, &cache_arc, 1).unwrap();
        tx.commit().unwrap();

        let guard = cache_arc.lock().unwrap();
        assert!(
            guard.entries.contains_key("m2"),
            "stale warm generation must not wipe newer generation entries"
        );
        assert_eq!(
            guard.warm_data_version,
            Some(2),
            "stale warm generation must not overwrite newer warm_data_version"
        );
        assert!(
            !guard.entries.contains_key("m1"),
            "stale warm generation must not write back deleted entry into newer generation cache"
        );
        assert!(
            !guard.entries.contains_key("m3"),
            "stale warm generation must not resurrect uncacheable entry into guard.entries"
        );
        assert!(
            guard.uncacheable_ids.iter().any(|id| id.as_ref() == "m3"),
            "newer generation uncacheable_ids must remain intact"
        );
        assert!(
            !warm_ok,
            "stale warm for older data_version should report false when cache is at a different warm_data_version"
        );
    }

    #[test]
    fn warm_attachment_meta_cache_phase1_clears_warm_data_version_for_old_dv() {
        struct HookReset;
        impl Drop for HookReset {
            fn drop(&mut self) {
                TEST_WARM_ATTACHMENT_AFTER_FETCH_HOOK.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        }
        let _reset = HookReset;

        let conn = seed_basic_mail_db();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, has_attachments, attachments_json)
             VALUES ('m1', 'a1', 'INBOX', 1, 1, 't1', 'Doc 1', 'body', 'a@b.invalid', '2026-12-01T10:00:00Z', 1000, 1, '[{\"filename\":\"alpha.pdf\"}]')",
            [],
        )
        .unwrap();

        let cols = SummaryColumns::detect(&conn);
        let cache_arc = Arc::new(Mutex::new(AttachmentMetaCache::default()));

        // First warm succeeds for data_version = 1.
        {
            let tx = conn.unchecked_transaction().unwrap();
            assert!(warm_attachment_meta_cache(&tx, cols, &cache_arc, 1).unwrap());
            tx.commit().unwrap();
        }
        assert_eq!(cache_arc.lock().unwrap().warm_data_version, Some(1));

        // Add a new attachment row so the next warm (data_version = 2) enters Phase 2.
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, has_attachments, attachments_json)
             VALUES ('m2', 'a1', 'INBOX', 2, 1, 't2', 'Doc 2', 'body', 'a@b.invalid', '2026-12-01T10:01:00Z', 1001, 1, '[{\"filename\":\"beta.pdf\"}]')",
            [],
        )
        .unwrap();

        let hook_cache = Arc::clone(&cache_arc);
        let saw_none_dv = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_none_dv_hook = Arc::clone(&saw_none_dv);
        let old_dv_returned_ok_true = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let old_dv_hook = Arc::clone(&old_dv_returned_ok_true);

        TEST_WARM_ATTACHMENT_AFTER_FETCH_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let in_progress_dv = hook_cache.lock().unwrap().warm_data_version;
                if in_progress_dv.is_none() {
                    saw_none_dv_hook.store(true, std::sync::atomic::Ordering::SeqCst);
                }

                // Concurrent caller with old data_version = 1 must not hit the fast path and
                // falsely return Ok(true) while data_version = 2 is warming.
                let thread_cache = Arc::clone(&hook_cache);
                let res = std::thread::spawn(move || {
                    let probe_conn = Connection::open_in_memory().unwrap();
                    let probe_tx = probe_conn.unchecked_transaction().unwrap();
                    warm_attachment_meta_cache(&probe_tx, cols, &thread_cache, 1)
                })
                .join()
                .unwrap();
                old_dv_hook.store(
                    matches!(res, Ok(true)),
                    std::sync::atomic::Ordering::SeqCst,
                );
            }));
        });

        let tx = conn.unchecked_transaction().unwrap();
        let _ = warm_attachment_meta_cache(&tx, cols, &cache_arc, 2).unwrap();
        tx.commit().unwrap();

        assert!(
            saw_none_dv.load(std::sync::atomic::Ordering::SeqCst),
            "Phase 1 must clear warm_data_version to None while a new generation is in progress"
        );
        assert!(
            !old_dv_returned_ok_true.load(std::sync::atomic::Ordering::SeqCst),
            "concurrent call with old data_version must not falsely return Ok(true) during in-progress warm"
        );
    }

    #[test]
    fn timeline_cjk_like_fallback_returns_more_than_100_rows() {
        let conn = seed_basic_mail_db();
        conn.execute_batch(
            "CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject_folded TEXT NOT NULL DEFAULT '', sender_folded TEXT NOT NULL DEFAULT '', body_folded TEXT NOT NULL DEFAULT '');",
        )
        .unwrap();

        let mut ins_msg = conn
            .prepare(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts)
                 VALUES (?1, 'a1', 'INBOX', ?2, 1, ?1, ?3, '', 'sender@example.invalid', '2026-12-01T10:00:00Z', ?4)",
            )
            .unwrap();
        let mut ins_doc = conn
            .prepare("INSERT INTO message_fts_doc (message_id, subject_folded) VALUES (?1, ?2)")
            .unwrap();

        for i in 1..=120_i64 {
            let id = format!("m{i:03}");
            let subject = format!("重要發票通知 #{i}");
            ins_msg.execute(params![&id, i, &subject, 1000 + i]).unwrap();
            ins_doc.execute(params![&id, &subject]).unwrap();
        }
        drop(ins_msg);
        drop(ins_doc);
        // Legacy FTS row without CJK suffix terms triggers the CJK LIKE fallback path.
        conn.execute(
            "INSERT INTO message_fts (term, message_id, field) VALUES ('重要發票通知', 'm001', 'subject')",
            [],
        )
        .unwrap();

        let res = handle_search_with_db(
            &conn,
            &json!({
                "query": "發票",
                "timeline": true
            }),
        )
        .unwrap();
        let rows = res.as_array().unwrap();
        assert_eq!(
            rows.len(),
            120,
            "timeline CJK LIKE fallback must not truncate at 100 rows"
        );
    }

    #[test]
    fn p2_w4a_find_next_unread_after_offset_1rtt_25k_and_50k_rows() {
        let conn = seed_basic_mail_db();
        ensure_live_mail_indexes(&conn);
        let _ = ensure_deferred_mail_indexes(&conn);

        // Seed 25,000 messages in INBOX: newest at index 0 (ts = 25000), oldest at index 24999 (ts = 1).
        // Mark row index 100 (ts = 24900) unread (before offset 200) and row index 19,450 (ts = 5550) unread.
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut ins = tx
                .prepare(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread)
                     VALUES (?1, 'a1', 'INBOX', ?2, 1, ?1, ?3, '', 'sender@example.invalid', '2026-12-01T10:00:00Z', ?4, ?5)",
                )
                .unwrap();
            for idx in 0..25_000i64 {
                let ts = 25_000 - idx;
                let id = format!("m-{idx:05}");
                let unread = if idx == 100 || idx == 19_450 { 1 } else { 0 };
                ins.execute(params![id, idx + 1, format!("Msg #{idx}"), ts, unread])
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        let summary_cols = SummaryColumns::detect(&conn);
        let mut cache = CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 0,
            schema_version: 0,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols,
            mailbox_filter_caps: None,
            open_schema_caps: None,
            db_identity: None,
            has_fts: false,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };

        // 1. Find next unread after offset 200 -> locates row 19,450 on page offset 19,400 in 1 call.
        let started = std::time::Instant::now();
        let res = handle_list_from_cache_with_db(
            &mut cache,
            &json!({
                "accountId": "a1",
                "folderId": "INBOX",
                "limit": 200,
                "offset": 0,
                "findNextUnreadAfterOffset": 200
            }),
        )
        .unwrap();
        let elapsed = started.elapsed();
        eprintln!(
            "[p2-w4a] 25k-row 1-RTT findNextUnreadAfterOffset(200) -> id={} offset={} elapsed_us={}",
            res["nextUnreadId"],
            res["offset"],
            elapsed.as_micros()
        );

        assert_eq!(res["nextUnreadFound"], true, "{res}");
        assert_eq!(res["nextUnreadId"], "m-19450");
        assert_eq!(res["offset"], 19_400);
        assert_eq!(res["total"], 25_000);
        let emails = res["emails"].as_array().unwrap();
        assert_eq!(emails.len(), 200);
        assert_eq!(emails[50]["id"], "m-19450");
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "25k-row 1-RTT unread lookup too slow: {elapsed:?}"
        );

        // 2. Find next unread after offset 19,451 -> none found.
        let none_res = handle_list_from_cache_with_db(
            &mut cache,
            &json!({
                "accountId": "a1",
                "folderId": "INBOX",
                "limit": 200,
                "offset": 19_400,
                "findNextUnreadAfterOffset": 19_451
            }),
        )
        .unwrap();
        assert_eq!(none_res["nextUnreadFound"], false);
        assert!(none_res["nextUnreadId"].is_null());
        assert_eq!(none_res["emails"].as_array().unwrap().len(), 0);
        assert_eq!(none_res["total"], 25_000);

        // 3. Find next unread from offset 0 -> locates row 100 on page offset 0.
        let first_res = handle_list_from_cache_with_db(
            &mut cache,
            &json!({
                "accountId": "a1",
                "folderId": "INBOX",
                "limit": 200,
                "offset": 0,
                "findNextUnreadAfterOffset": 0
            }),
        )
        .unwrap();
        assert_eq!(first_res["nextUnreadFound"], true);
        assert_eq!(first_res["nextUnreadId"], "m-00100");
        assert_eq!(first_res["offset"], 0);

        // 4. Streaming fallback (sortBy: "subject") also locates unread accurately.
        let subj_res = handle_list_from_cache_with_db(
            &mut cache,
            &json!({
                "accountId": "a1",
                "folderId": "INBOX",
                "limit": 200,
                "offset": 0,
                "sortBy": "subject",
                "sortDirection": "asc",
                "findNextUnreadAfterOffset": 0
            }),
        )
        .unwrap();
        assert_eq!(subj_res["nextUnreadFound"], true);
        assert!(
            subj_res["nextUnreadId"] == "m-00100" || subj_res["nextUnreadId"] == "m-19450"
        );
    }
}

#[cfg(test)]
mod p3_w2a_2_pooled_prefetch_tests {
    use super::*;
    use morrow_storage_core::{JournalPolicy, MailDbConfig, MailDbEngine, WritePriority};

    fn open_seeded_engine() -> (tempfile::TempDir, MailDbEngine) {
        let dir = tempfile::tempdir().unwrap();
        let config =
            MailDbConfig::new(dir.path(), "mail.db").with_policy(JournalPolicy::LiveDeleteFallback);
        let engine = MailDbEngine::open(config).unwrap();
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch(
                    "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL,
                        imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL,
                        smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL,
                        delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL,
                        display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap',
                        auth_kind TEXT NOT NULL DEFAULT 'password', gmail_generation INTEGER);
                     CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT,
                        uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                        synced_at INTEGER, provider_id TEXT, PRIMARY KEY (account_id, path));
                     CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                        uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                        rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                        snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                        from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]',
                        cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                        date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL,
                        unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
                        is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
                        has_attachments INTEGER NOT NULL DEFAULT 0, has_body INTEGER NOT NULL DEFAULT 1,
                        html_body TEXT, text_body TEXT,
                        attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1,
                        body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT,
                        disposition_json TEXT, gmail_id TEXT);
                     INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
                     VALUES ('acct-1', 'me@example.invalid', 'me@example.invalid', 'custom', 'imap', 993, 1, 'smtp', 587, 1, 1);
                     INSERT INTO folders (account_id, path, name, well_known, total)
                     VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox', 6);",
                )?;
                for i in 1..=6_i64 {
                    let id = format!("m-{i}");
                    let text = format!("hello neighbor body {i}");
                    conn.execute(
                        "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, html_body)
                         VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?1, ?3, '', 'a@example.invalid', '2026-12-25T05:00:00Z', ?4, ?5, NULL)",
                        params![id, i, format!("Subject {i}"), 1000 + i, text],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        (dir, engine)
    }

    #[test]
    fn p3_w2a_2_batch_read_cached_body_uses_pooled_lane_not_fast_and_caps_at_4() {
        let (_dir, engine) = open_seeded_engine();
        let before = engine.stats().readers;
        assert!(!before.fast_open);

        let res = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1", "", "m-2", "m-2", "m-3", "m-4", "m-5", "m-6"]
            }),
        )
        .unwrap();

        let after = engine.stats().readers;
        assert!(
            !after.fast_open && !after.fast_in_use,
            "batch readCachedBody must never touch ReadLane::Fast: {after:?}"
        );
        assert!(
            after.pooled_idle >= 1 && after.pooled_in_use == 0,
            "batch readCachedBody must run on ReadLane::Pooled and release cleanly: {after:?}"
        );

        assert_eq!(res["accountId"], "acct-1");
        assert_eq!(res["batchLimit"], READ_CACHED_BODY_BATCH_MAX_ITEMS);
        assert_eq!(res["maxBytesPerItem"], READ_CACHED_BODY_MAX_BYTES_PER_ITEM);
        assert_eq!(res["truncated"], true);

        let bodies = res["bodies"].as_array().unwrap();
        assert_eq!(bodies.len(), 4);
        let ids: Vec<&str> = bodies.iter().map(|b| b["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["m-1", "m-2", "m-3", "m-4"]);
        assert_eq!(bodies[0]["textBody"], "hello neighbor body 1");
        assert_eq!(bodies[0]["oversizeSkipped"], false);
        assert_eq!(bodies[0]["byteLength"], "hello neighbor body 1".len());
    }

    #[test]
    fn p3_w2a_2_batch_read_cached_body_oversize_warms_page_cache_without_large_string() {
        let (_dir, engine) = open_seeded_engine();
        let exact_512k = "a".repeat(READ_CACHED_BODY_MAX_BYTES_PER_ITEM);
        let over_512k = "b".repeat(READ_CACHED_BODY_MAX_BYTES_PER_ITEM + 1);
        engine
            .write_raw(WritePriority::Foreground, move |conn| {
                conn.execute(
                    "UPDATE messages SET text_body = ?1, html_body = NULL WHERE id = 'm-1'",
                    params![exact_512k],
                )?;
                conn.execute(
                    "UPDATE messages SET text_body = NULL, html_body = ?1 WHERE id = 'm-2'",
                    params![over_512k],
                )?;
                Ok(())
            })
            .unwrap();

        let res = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1", "m-2", "m-missing"]
            }),
        )
        .unwrap();

        let bodies = res["bodies"].as_array().unwrap();
        assert_eq!(bodies.len(), 2);

        // Exact 512 KiB boundary is returned in full.
        assert_eq!(bodies[0]["id"], "m-1");
        assert_eq!(bodies[0]["oversizeSkipped"], false);
        assert_eq!(bodies[0]["byteLength"], READ_CACHED_BODY_MAX_BYTES_PER_ITEM);
        assert_eq!(
            bodies[0]["textBody"].as_str().unwrap().len(),
            READ_CACHED_BODY_MAX_BYTES_PER_ITEM
        );

        // > 512 KiB warms page cache and returns oversizeSkipped without large htmlBody/textBody.
        assert_eq!(bodies[1]["id"], "m-2");
        assert_eq!(bodies[1]["oversizeSkipped"], true);
        assert_eq!(bodies[1]["pageCacheWarmed"], true);
        assert_eq!(
            bodies[1]["byteLength"],
            READ_CACHED_BODY_MAX_BYTES_PER_ITEM + 1
        );
        assert!(bodies[1].get("htmlBody").is_none());
        assert!(bodies[1].get("textBody").is_none());
    }

    #[test]
    fn p3_w2a_2_batch_read_cached_body_respects_cancel_token_and_releases_pooled_reader() {
        let (_dir, engine) = open_seeded_engine();
        let token = CancelToken::new_root();
        token.cancel();

        let err = handle_read_cached_body_with_engine(
            &engine,
            Some(&token),
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1", "m-2"]
            }),
        )
        .unwrap_err();
        assert_eq!(err["error"]["code"], QUERY_INTERRUPTED_CODE);
        assert_eq!(engine.stats().readers.pooled_in_use, 0);

        // Subsequent uncancelled batch succeeds on Pooled lane.
        let ok = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1"]
            }),
        )
        .unwrap();
        assert_eq!(ok["bodies"].as_array().unwrap().len(), 1);
        assert_eq!(engine.stats().readers.pooled_in_use, 0);
        assert!(!engine.stats().readers.fast_open);
    }

    #[test]
    fn p3_w2a_2_read_cached_body_backward_compat_and_reader_isolation() {
        let (_dir, engine) = open_seeded_engine();

        // 1. Standard single-email payload returns legacy { email } envelope.
        let single = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailId": "m-1",
                "bodyEpoch": 0
            }),
        )
        .unwrap();
        assert_eq!(single["email"]["id"], "m-1");
        assert!(single.get("bodies").is_none());

        // 2. If both emailId and emailIds are supplied (e.g. Reader window seed bypass attempt),
        // single-email mode wins and emailIds is strictly ignored.
        let mixed = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailId": "m-1",
                "emailIds": ["m-2", "m-3"],
                "bodyEpoch": 0
            }),
        )
        .unwrap();
        assert_eq!(mixed["email"]["id"], "m-1");
        assert!(mixed.get("bodies").is_none());

        // 3. Stale or malformed non-null bodyEpoch and contextOwners remain rejected.
        for bad_epoch in [json!(1), json!("1"), json!("0"), json!(true), json!(0.5)] {
            let stale = handle_read_cached_body_with_engine(
                &engine,
                None,
                &json!({
                    "accountId": "acct-1",
                    "emailIds": ["m-1"],
                    "bodyEpoch": bad_epoch
                }),
            )
            .unwrap_err();
            assert_eq!(stale["error"]["code"], "message_changed");
        }
        for ok_epoch in [json!(0), Value::Null] {
            let ok = handle_read_cached_body_with_engine(
                &engine,
                None,
                &json!({
                    "accountId": "acct-1",
                    "emailIds": ["m-1"],
                    "bodyEpoch": ok_epoch
                }),
            )
            .unwrap();
            assert_eq!(ok["bodies"].as_array().unwrap().len(), 1);
        }

        let bad_ctx = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1"],
                "contextOwners": ["x"]
            }),
        )
        .unwrap_err();
        assert_eq!(bad_ctx["error"]["code"], "invalid_context");
    }

    #[test]
    fn p3_w2a_2_active_request_cancel_scope_cancels_search_and_read_cached_body() {
        let (_dir, engine) = open_seeded_engine();
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch(
                    "CREATE TABLE message_fts (
                         term TEXT NOT NULL,
                         message_id TEXT NOT NULL,
                         field TEXT NOT NULL,
                         PRIMARY KEY (term, message_id, field)
                     );
                     INSERT INTO message_fts (term, message_id, field)
                     VALUES ('neighbor', 'm-1', 'body');",
                )?;
                Ok(())
            })
            .unwrap();

        let cancelled = CancelToken::new_root();
        cancelled.cancel();

        engine
            .read(ReadLane::Fast, None, |conn| {
                let _scope = super::super::RequestCancelScope::enter(Some(cancelled.clone()));

                let search_err = handle_search_with_db(
                    conn,
                    &json!({
                        "accountId": "acct-1",
                        "query": "neighbor"
                    }),
                )
                .unwrap_err();
                assert_eq!(search_err["error"]["code"], QUERY_INTERRUPTED_CODE);

                let batch_err = handle_read_cached_body_with_db(
                    conn,
                    &json!({
                        "accountId": "acct-1",
                        "emailIds": ["m-1"]
                    }),
                )
                .unwrap_err();
                assert_eq!(batch_err["error"]["code"], QUERY_INTERRUPTED_CODE);

                let single_err = handle_read_cached_body_with_db(
                    conn,
                    &json!({
                        "accountId": "acct-1",
                        "emailId": "m-1",
                        "bodyEpoch": 0
                    }),
                )
                .unwrap_err();
                assert_eq!(single_err["error"]["code"], QUERY_INTERRUPTED_CODE);

                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn p3_w2a_2_mid_flight_cancel_preserves_query_interrupted_and_drains_pooled_connection() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let (_dir, engine) = open_seeded_engine();
        let token = CancelToken::new_root();
        let fired = Arc::new(AtomicBool::new(false));
        let arm_cancel = Arc::new(AtomicBool::new(false));

        // 1. Prime the single Pooled connection with a one-shot progress handler that cancels
        //    the token mid-query (firing sqlite3_interrupt on this exact pooled connection).
        {
            let token_clone = token.clone();
            let fired_clone = Arc::clone(&fired);
            let arm_clone = Arc::clone(&arm_cancel);
            engine
                .read(ReadLane::Pooled, None, |conn| {
                    conn.progress_handler(
                        1,
                        Some(move || {
                            if arm_clone.load(Ordering::Acquire)
                                && !fired_clone.swap(true, Ordering::AcqRel)
                            {
                                token_clone.cancel();
                                return true;
                            }
                            false
                        }),
                    )
                    .unwrap();
                    Ok(())
                })
                .unwrap();
        }

        arm_cancel.store(true, Ordering::Release);
        let err = handle_read_cached_body_with_engine(
            &engine,
            Some(&token),
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1", "m-2", "m-3"]
            }),
        )
        .unwrap_err();
        assert!(fired.load(Ordering::Acquire), "mid-flight cancel hook must have fired");
        assert_eq!(
            err["error"]["code"], QUERY_INTERRUPTED_CODE,
            "mid-flight SQLITE_INTERRUPT must not be swallowed as mail_db: {err}"
        );
        assert_eq!(engine.stats().readers.pooled_in_use, 0);

        // 2. Immediately reuse the recycled Pooled connection for a fresh query; must succeed cleanly.
        let ok = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1", "m-2"]
            }),
        )
        .unwrap();
        assert_eq!(ok["bodies"].as_array().unwrap().len(), 2);
        assert_eq!(engine.stats().readers.pooled_in_use, 0);
        assert!(!engine.stats().readers.fast_open);

        // 3. Direct read_full_email SQLITE_INTERRUPT preservation check.
        engine
            .read(ReadLane::Pooled, None, |conn| {
                conn.progress_handler(1, Some(|| true)).unwrap();
                let direct_err = read_full_email(conn, Some("acct-1"), "m-1").unwrap_err();
                conn.progress_handler(0, None::<fn() -> bool>).unwrap();
                assert_eq!(direct_err["error"]["code"], QUERY_INTERRUPTED_CODE);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn c3_octet_length_matches_utf8_bytes_and_batch_preserves_order_and_action_generation() {
        let (_dir, engine) = open_seeded_engine();
        let cjk_html = "<p>香港繁體中文測試🚀</p>".to_owned();
        let cjk_text = "多字節 UTF-8 長度驗證".to_owned();
        let expected_cjk_bytes = cjk_html.len() + cjk_text.len();
        let oversize_body = "x".repeat(READ_CACHED_BODY_MAX_BYTES_PER_ITEM + 64);

        engine
            .write_raw(WritePriority::Foreground, move |conn| {
                conn.execute_batch(
                    "CREATE TABLE mail_actions (
                        message_id TEXT NOT NULL,
                        generation INTEGER NOT NULL
                     );
                     INSERT INTO mail_actions (message_id, generation) VALUES ('m-1', 7), ('m-3', 11);",
                )?;
                conn.execute(
                    "UPDATE messages SET html_body = ?1, text_body = ?2 WHERE id = 'm-1'",
                    params![cjk_html, cjk_text],
                )?;
                conn.execute(
                    "UPDATE messages SET html_body = NULL, text_body = NULL WHERE id = 'm-2'",
                    [],
                )?;
                conn.execute(
                    "UPDATE messages SET html_body = ?1, text_body = NULL WHERE id = 'm-4'",
                    params![oversize_body],
                )?;
                Ok(())
            })
            .unwrap();

        let res = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-3", "m-4", "m-1", "m-3", "m-missing", "m-2", "m-5"]
            }),
        )
        .unwrap();
        assert_eq!(res["truncated"], true);
        let bodies = res["bodies"].as_array().unwrap();
        // Selected order after dedup + cap 4: ["m-3", "m-4", "m-1", "m-missing"] (m-missing skipped)
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[0]["id"], "m-3");
        assert_eq!(bodies[0]["oversizeSkipped"], false);
        assert_eq!(bodies[0]["actionGeneration"], 11);

        assert_eq!(bodies[1]["id"], "m-4");
        assert_eq!(bodies[1]["oversizeSkipped"], true);
        assert_eq!(bodies[1]["pageCacheWarmed"], true);
        assert_eq!(
            bodies[1]["byteLength"],
            READ_CACHED_BODY_MAX_BYTES_PER_ITEM + 64
        );

        assert_eq!(bodies[2]["id"], "m-1");
        assert_eq!(bodies[2]["oversizeSkipped"], false);
        assert_eq!(bodies[2]["byteLength"], expected_cjk_bytes);
        assert_eq!(bodies[2]["actionGeneration"], 7);

        // NULL html_body + NULL text_body -> 0 bytes.
        let zero_res = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-2"]
            }),
        )
        .unwrap();
        assert_eq!(zero_res["bodies"][0]["byteLength"], 0);
        assert_eq!(zero_res["bodies"][0]["oversizeSkipped"], false);
    }

    #[test]
    fn c3_engine_schema_cache_eliminates_repeat_detects_and_invalidates_on_ddl_and_remount() {
        let (dir, engine) = open_seeded_engine();
        reset_schema_probe_counter();

        // 1. First read misses cache and runs exactly 1 SummaryColumns + 1 MailOpenSchemaCaps detect.
        let r1 = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1", "m-2", "m-3", "m-4"]
            }),
        )
        .unwrap();
        assert_eq!(r1["bodies"].as_array().unwrap().len(), 4);
        assert_eq!(schema_probe_counter(), 1);
        assert_eq!(open_schema_probe_counter(), 1);

        // 2. Subsequent reads across Pooled + Fast lanes hit ENGINE_SCHEMA_CACHE with 0 extra detects.
        for _ in 0..5 {
            let _ = handle_read_cached_body_with_engine(
                &engine,
                None,
                &json!({
                    "accountId": "acct-1",
                    "emailIds": ["m-1", "m-2", "m-3", "m-4"]
                }),
            )
            .unwrap();
            let _ = handle_read_cached_body_with_engine(
                &engine,
                None,
                &json!({
                    "accountId": "acct-1",
                    "emailId": "m-1",
                    "bodyEpoch": 0
                }),
            )
            .unwrap();
        }
        assert_eq!(
            schema_probe_counter(),
            1,
            "warm ReadPool schema cache must execute 0 extra SummaryColumns::detect probes"
        );
        assert_eq!(
            open_schema_probe_counter(),
            1,
            "warm ReadPool schema cache must execute 0 extra MailOpenSchemaCaps::detect probes"
        );

        // 3. Online DDL bumps PRAGMA main.schema_version -> automatic invalidation + fresh detection.
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch(
                    "CREATE TABLE mail_actions (message_id TEXT NOT NULL, generation INTEGER NOT NULL);
                     INSERT INTO mail_actions (message_id, generation) VALUES ('m-1', 42);",
                )?;
                Ok(())
            })
            .unwrap();
        let after_ddl = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailId": "m-1",
                "bodyEpoch": 0
            }),
        )
        .unwrap();
        assert_eq!(
            after_ddl["email"]["actionGeneration"], 42,
            "online DDL creating mail_actions must invalidate schema cache and expose actionGeneration"
        );
        assert_eq!(schema_probe_counter(), 2);
        assert_eq!(open_schema_probe_counter(), 2);

        // Steady state after DDL hits cache again (0 extra probes).
        let _ = handle_read_cached_body_with_engine(
            &engine,
            None,
            &json!({
                "accountId": "acct-1",
                "emailIds": ["m-1", "m-2"]
            }),
        )
        .unwrap();
        assert_eq!(schema_probe_counter(), 2);
        assert_eq!(open_schema_probe_counter(), 2);

        // 4. Remount with replaced file at the exact same path -> file_identity invalidates cache.
        let db_file = dir.path().join("mail.db");
        drop(engine);
        let _ = std::fs::remove_file(&db_file);
        let config2 = MailDbConfig::new(dir.path(), "mail.db")
            .with_policy(JournalPolicy::LiveDeleteFallback);
        let engine2 = MailDbEngine::open(config2).unwrap();
        engine2
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch(
                    "CREATE TABLE messages (
                        id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                        subject TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                        from_address TEXT, from_display_name TEXT, date_iso TEXT NOT NULL,
                        unread INTEGER NOT NULL DEFAULT 0, has_body INTEGER NOT NULL DEFAULT 1,
                        body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
                        thread_id TEXT, snippet TEXT NOT NULL DEFAULT '',
                        list_sort_ts INTEGER NOT NULL DEFAULT 0, text_body TEXT, html_body TEXT,
                        to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
                        is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
                        rfc_message_id TEXT, in_reply_to TEXT
                     );
                     INSERT INTO messages (id, account_id, folder_path, subject, date_iso, text_body)
                     VALUES ('m-new', 'acct-1', 'INBOX', 'Remounted', '2026-12-28T02:00:00Z', 'fresh');",
                )?;
                Ok(())
            })
            .unwrap();
        let remount_res = handle_read_cached_body_with_engine(
            &engine2,
            None,
            &json!({
                "accountId": "acct-1",
                "emailId": "m-new",
                "bodyEpoch": 0
            }),
        )
        .unwrap();
        assert_eq!(remount_res["email"]["textBody"], "fresh");
        assert_eq!(remount_res["email"]["isStarred"], false);
        assert_eq!(schema_probe_counter(), 3);
        assert_eq!(open_schema_probe_counter(), 3);

        // 5. Bounded cache never exceeds ENGINE_SCHEMA_CACHE_MAX_ENTRIES (16).
        let mut extra_engines = Vec::new();
        for _ in 0..20 {
            let (d, e) = open_seeded_engine();
            let _ = handle_read_cached_body_with_engine(
                &e,
                None,
                &json!({
                    "accountId": "acct-1",
                    "emailIds": ["m-1"]
                }),
            )
            .unwrap();
            extra_engines.push((d, e));
        }
        assert!(
            engine_schema_cache_len() <= ENGINE_SCHEMA_CACHE_MAX_ENTRIES,
            "engine schema cache must remain bounded <= {ENGINE_SCHEMA_CACHE_MAX_ENTRIES}"
        );
    }

    #[test]
    fn c3_list_from_cache_reuses_cached_mailbox_filter_caps() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(MAIL_DB);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
                 CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, provider_id TEXT, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                     subject TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                     from_address TEXT, from_display_name TEXT, date_iso TEXT NOT NULL,
                     list_sort_ts INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1,
                     starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                     has_attachments INTEGER NOT NULL DEFAULT 0, has_body INTEGER NOT NULL DEFAULT 1,
                     body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
                     thread_id TEXT, snippet TEXT NOT NULL DEFAULT '',
                     to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                     bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]'
                 );
                 INSERT INTO accounts (id, email) VALUES ('acct-1', 'a@example.invalid');
                 INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');
                 INSERT INTO messages (id, account_id, folder_path, subject, date_iso, list_sort_ts)
                 VALUES ('m-1', 'acct-1', 'INBOX', 'Hello', '2026-12-28T01:00:00Z', 1000);",
            )
            .unwrap();
        }
        let conn = Connection::open(&db_path).unwrap();
        let cols = SummaryColumns::detect(&conn);
        let filter_caps = MailboxFilterCaps::detect(&conn, cols);
        let mut cached = CachedDb {
            conn,
            fingerprint: FileFingerprint::empty(),
            data_version: 1,
            schema_version: 1,
            opened_epoch: 0,
            count_cache: Vec::new(),
            virtual_folder_totals_cache: Arc::new(Mutex::new(VirtualFolderTotalsCache::default())),
            attachment_meta_cache: None,
            summary_cols: cols,
            mailbox_filter_caps: Some(filter_caps),
            open_schema_caps: Some(MailOpenSchemaCaps::detect(
                &Connection::open(&db_path).unwrap(),
            )),
            db_identity: None,
            has_fts: false,
            has_fts_doc: false,
            has_fts_meta: false,
            fts_doc_complete: None,
            fts_cjk_substrings_ready: None,
        };
        reset_schema_probe_counter();
        let res = handle_list_from_cache_with_db(
            &mut cached,
            &json!({ "accountId": "acct-1", "folderId": "INBOX", "limit": 10, "offset": 0 }),
        )
        .unwrap();
        assert_eq!(res["emails"].as_array().unwrap().len(), 1);
        assert_eq!(
            mailbox_filter_probe_counter(),
            0,
            "handle_list_from_cache_with_db must reuse cached.mailbox_filter_caps without re-probing"
        );
    }

    #[test]
    fn c3_microbenchmark_before_vs_after_octet_length_and_pooled_batch() {
        let (_dir, engine) = open_seeded_engine();
        let big_html = "A".repeat(3_150_000);
        let medium_html = "B".repeat(100_000);
        engine
            .write_raw(WritePriority::Foreground, move |conn| {
                conn.execute_batch(
                    "CREATE TABLE mail_actions (message_id TEXT NOT NULL, generation INTEGER NOT NULL);
                     INSERT INTO mail_actions (message_id, generation) VALUES ('m-1', 1), ('m-2', 2), ('m-3', 3), ('m-4', 4);",
                )?;
                for i in 1..=4_i64 {
                    conn.execute(
                        "UPDATE messages SET html_body = ?1, text_body = 'plain text body' WHERE id = ?2",
                        params![medium_html, format!("m-{i}")],
                    )?;
                }
                for i in 7..=10_i64 {
                    conn.execute(
                        "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, html_body)
                         VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?1, 'Big', '', 'a@example.invalid', '2026-12-25T05:00:00Z', ?3, NULL, ?4)",
                        params![format!("m-big-{i}"), i, 2000 + i, big_html],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let median_us = |samples: &mut [u128]| -> f64 {
            samples.sort_unstable();
            samples[samples.len() / 2] as f64
        };

        // 1. Measure 4 x 3.15 MiB oversize size check: legacy CAST AS BLOB vs new octet_length.
        let big_ids = ["m-big-7", "m-big-8", "m-big-9", "m-big-10"];
        let mut legacy_size_us = Vec::with_capacity(11);
        let mut octet_size_us = Vec::with_capacity(11);
        engine
            .read(ReadLane::Pooled, None, |conn| {
                for _ in 0..11 {
                    let t0 = Instant::now();
                    for id in &big_ids {
                        let _: i64 = conn
                            .prepare_cached(
                                "SELECT COALESCE(LENGTH(CAST(html_body AS BLOB)), 0)
                                      + COALESCE(LENGTH(CAST(text_body AS BLOB)), 0)
                                 FROM main.messages
                                 WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2",
                            )?
                            .query_row(params![id, "acct-1"], |r| r.get(0))?;
                    }
                    legacy_size_us.push(t0.elapsed().as_micros());

                    let t1 = Instant::now();
                    let sizes = measure_cached_body_bytes_batch(conn, "acct-1", &big_ids).unwrap();
                    assert_eq!(sizes.len(), 4);
                    octet_size_us.push(t1.elapsed().as_micros());
                }
                Ok(())
            })
            .unwrap();

        // 2. Measure 4-item normal batch (4 x 100 KiB): legacy 3N uncached vs new engine pooled batch.
        let norm_ids = ["m-1", "m-2", "m-3", "m-4"];
        let mut legacy_batch_us = Vec::with_capacity(11);
        let mut legacy_detects = 0usize;
        for iter in 0..11 {
            if iter == 1 {
                reset_schema_probe_counter();
            }
            let t0 = Instant::now();
            engine
                .read(ReadLane::Pooled, None, |conn| {
                    for id in &norm_ids {
                        let _: i64 = conn
                            .prepare_cached(
                                "SELECT COALESCE(LENGTH(CAST(html_body AS BLOB)), 0)
                                      + COALESCE(LENGTH(CAST(text_body AS BLOB)), 0)
                                 FROM main.messages
                                 WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2",
                            )?
                            .query_row(params![id, "acct-1"], |r| r.get(0))?;
                        let email = read_full_email(conn, Some("acct-1"), id).unwrap();
                        assert!(email.is_some());
                    }
                    Ok(())
                })
                .unwrap();
            legacy_batch_us.push(t0.elapsed().as_micros());
            if iter == 1 {
                legacy_detects = schema_probe_counter() + open_schema_probe_counter();
            }
        }

        // Warm once, then measure 11 iterations of new pooled batch with ActiveEngineSchemaGuard.
        let batch_payload = json!({
            "accountId": "acct-1",
            "emailIds": ["m-1", "m-2", "m-3", "m-4"]
        });
        let _ = handle_read_cached_body_with_engine(&engine, None, &batch_payload).unwrap();
        reset_schema_probe_counter();
        let mut new_batch_us = Vec::with_capacity(11);
        for _ in 0..11 {
            let t0 = Instant::now();
            let res = handle_read_cached_body_with_engine(&engine, None, &batch_payload).unwrap();
            assert_eq!(res["bodies"].as_array().unwrap().len(), 4);
            new_batch_us.push(t0.elapsed().as_micros());
        }
        let new_detects = schema_probe_counter() + open_schema_probe_counter();

        let leg_sz = median_us(&mut legacy_size_us);
        let oct_sz = median_us(&mut octet_size_us);
        let leg_b = median_us(&mut legacy_batch_us);
        let new_b = median_us(&mut new_batch_us);
        eprintln!(
            "[C-#3 microbench] 4x3.15MiB size_check: CAST_AS_BLOB={:.3}ms vs octet_length_batch={:.3}ms ({:.1}x) | 4x100KiB batch: legacy_3N={:.3}ms (detects/call={}) vs pooled_batched_cached={:.3}ms (detects/11calls={})",
            leg_sz / 1000.0,
            oct_sz / 1000.0,
            leg_sz / oct_sz.max(1.0),
            leg_b / 1000.0,
            legacy_detects,
            new_b / 1000.0,
            new_detects,
        );
        assert_eq!(new_detects, 0);
        assert_eq!(legacy_detects, 8, "legacy uncached 4-item read ran 4 SummaryColumns + 4 MailOpenSchemaCaps detects");
        assert!(oct_sz < leg_sz, "octet_length batch must be faster than CAST AS BLOB");
    }
}

#[cfg(test)]
mod attachments_meta_index_tests {
    use super::*;

    const WARM_ATTACHMENT_META_SQL: &str =
        "SELECT m.id, m.account_id, m.folder_path, m.list_sort_ts,                 CASE WHEN m.date_source IS 'unknown' THEN 1 ELSE 0 END,                 COALESCE(m.is_draft, 0)          FROM main.messages m          CROSS JOIN main.accounts connected ON connected.id = m.account_id          WHERE m.has_attachments = 1";

    fn explain_query_plan(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("prepare EXPLAIN QUERY PLAN");
        stmt.query_map([], |row| row.get::<_, String>(3))
            .expect("query EXPLAIN QUERY PLAN")
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn seed_messages_db(total_rows: usize, attachment_every: usize) -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "trusted_schema", false).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL,
                 date_source TEXT,
                 is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 attachments_json TEXT NOT NULL DEFAULT '[]'
             );
             INSERT INTO accounts (id, email) VALUES ('acct-1', 'user@example.invalid');",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO messages
                        (id, account_id, folder_path, list_sort_ts, date_source, is_draft, has_attachments, attachments_json)
                     VALUES (?1, 'acct-1', 'INBOX', ?2, ?3, ?4, ?5, ?6)",
                )
                .unwrap();
            for i in 0..total_rows {
                let has_att = if attachment_every > 0 && i % attachment_every == 0 {
                    1
                } else {
                    0
                };
                let date_src = if i % 7 == 0 { "unknown" } else { "header" };
                let is_draft = if i % 50 == 0 { 1 } else { 0 };
                let att_json = if has_att == 1 {
                    r#"[{"filename":"invoice.pdf","contentType":"application/pdf","size":1024}]"#
                } else {
                    "[]"
                };
                stmt.execute(rusqlite::params![
                    format!("msg-{i}"),
                    (1_700_000_000_000_i64) + (i as i64) * 1000,
                    date_src,
                    is_draft,
                    has_att,
                    att_json
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
        conn
    }

    #[test]
    fn warm_attachment_meta_cache_uses_covering_partial_index() {
        let mut conn = seed_messages_db(200, 10);

        let before_plan = explain_query_plan(&conn, WARM_ATTACHMENT_META_SQL);
        assert!(
            !before_plan.contains("USING COVERING INDEX messages_attachments_meta"),
            "unexpected covering index before DDL: {before_plan}"
        );
        assert!(
            before_plan.contains("SCAN m"),
            "expected full table scan before DDL, got: {before_plan}"
        );

        assert_eq!(ensure_attachments_meta_mail_index(&conn).unwrap(), 1);

        let after_plan = explain_query_plan(&conn, WARM_ATTACHMENT_META_SQL);
        assert!(
            after_plan.contains("USING COVERING INDEX messages_attachments_meta"),
            "expected covering partial index after DDL, got: {after_plan}"
        );

        // Verify warm_attachment_meta_cache executes cleanly against the covering index.
        let cols = SummaryColumns::detect(&conn);
        let cache = Arc::new(Mutex::new(AttachmentMetaCache::default()));
        {
            let tx = conn.transaction().unwrap();
            let warmed = warm_attachment_meta_cache(&tx, cols, &cache, 1).unwrap();
            assert!(warmed, "warm_attachment_meta_cache should succeed");
            tx.commit().unwrap();
        }
        let guard = cache.lock().unwrap();
        assert_eq!(guard.entries.len(), 20);
        assert!(guard.entries.contains_key("msg-0"));
        assert!(!guard.entries.contains_key("msg-1"));
    }

    #[test]
    fn ensure_attachments_meta_mail_index_skips_minimal_schema_missing_any_required_column() {
        let all_cols = [
            ("account_id", "TEXT NOT NULL"),
            ("folder_path", "TEXT NOT NULL"),
            ("list_sort_ts", "INTEGER NOT NULL"),
            ("id", "TEXT PRIMARY KEY"),
            ("date_source", "TEXT"),
            ("is_draft", "INTEGER NOT NULL DEFAULT 0"),
            ("has_attachments", "INTEGER NOT NULL DEFAULT 0"),
        ];

        for omit_idx in 0..all_cols.len() {
            let conn = Connection::open_in_memory().unwrap();
            conn.pragma_update(None, "trusted_schema", false).unwrap();
            let cols_ddl = all_cols
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != omit_idx)
                .map(|(_, (name, ty))| format!("{name} {ty}"))
                .collect::<Vec<_>>()
                .join(", ");
            conn.execute_batch(&format!("CREATE TABLE messages ({cols_ddl});"))
                .unwrap();

            assert_eq!(
                ensure_attachments_meta_mail_index(&conn).unwrap(),
                0,
                "expected Ok(0) when omitting column {}",
                all_cols[omit_idx].0
            );
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'messages_attachments_meta'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                exists, 0,
                "index must not be created when omitting column {}",
                all_cols[omit_idx].0
            );
        }
    }

    #[test]
    #[ignore = "synthetic 10k/50k/100k warm_attachment_meta_cache benchmark; run with --ignored --nocapture"]
    fn bench_warm_attachment_meta_cache_10k_50k_100k() {
        use std::time::Instant;

        let body_pad = "x".repeat(1024);
        for total_rows in [10_000_usize, 50_000_usize, 100_000_usize] {
            let dir = tempfile::tempdir().unwrap();
            let db_file = dir.path().join("bench-mail.sqlite");
            let mut conn = Connection::open(&db_file).unwrap();
            conn.pragma_update(None, "trusted_schema", false).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY,
                     account_id TEXT NOT NULL,
                     folder_path TEXT NOT NULL,
                     list_sort_ts INTEGER NOT NULL,
                     date_source TEXT,
                     is_draft INTEGER NOT NULL DEFAULT 0,
                     has_attachments INTEGER NOT NULL DEFAULT 0,
                     attachments_json TEXT NOT NULL DEFAULT '[]',
                     text_body TEXT
                 );
                 INSERT INTO accounts (id, email) VALUES ('acct-1', 'user@example.invalid');",
            )
            .unwrap();
            {
                let tx = conn.transaction().unwrap();
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO messages
                            (id, account_id, folder_path, list_sort_ts, date_source, is_draft, has_attachments, attachments_json, text_body)
                         VALUES (?1, 'acct-1', 'INBOX', ?2, 'header', 0, ?3, ?4, ?5)",
                    )
                    .unwrap();
                for i in 0..total_rows {
                    let has_att = if i % 20 == 0 { 1 } else { 0 };
                    let att_json = if has_att == 1 {
                        r#"[{"filename":"invoice.pdf","contentType":"application/pdf","size":1024}]"#
                    } else {
                        "[]"
                    };
                    stmt.execute(rusqlite::params![
                        format!("msg-{i}"),
                        (1_700_000_000_000_i64) + (i as i64) * 1000,
                        has_att,
                        att_json,
                        &body_pad
                    ])
                    .unwrap();
                }
                drop(stmt);
                tx.commit().unwrap();
            }

            let cols = SummaryColumns::detect(&conn);
            let before_plan = explain_query_plan(&conn, WARM_ATTACHMENT_META_SQL);

            let measure_warm = |conn: &mut Connection| -> f64 {
                let cache = Arc::new(Mutex::new(AttachmentMetaCache::default()));
                {
                    let tx = conn.transaction().unwrap();
                    let ok = warm_attachment_meta_cache(&tx, cols, &cache, 1).unwrap();
                    assert!(ok);
                    tx.commit().unwrap();
                }
                let mut samples_ms = Vec::with_capacity(7);
                for run in 2..=8_i64 {
                    let tx = conn.transaction().unwrap();
                    let t0 = Instant::now();
                    let ok = warm_attachment_meta_cache(&tx, cols, &cache, run).unwrap();
                    let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    assert!(ok);
                    tx.commit().unwrap();
                    samples_ms.push(dt_ms);
                }
                samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
                samples_ms[samples_ms.len() / 2]
            };

            let before_ms = measure_warm(&mut conn);
            assert_eq!(ensure_attachments_meta_mail_index(&conn).unwrap(), 1);
            let after_plan = explain_query_plan(&conn, WARM_ATTACHMENT_META_SQL);
            assert!(after_plan.contains("USING COVERING INDEX messages_attachments_meta"));
            let after_ms = measure_warm(&mut conn);
            let speedup = before_ms / after_ms.max(0.001);
            println!(
                "BENCH rows={total_rows} att_rows={} before_ms={before_ms:.3} after_ms={after_ms:.3} speedup={speedup:.2}x before_plan=[{before_plan}] after_plan=[{after_plan}]",
                total_rows / 20
            );
        }
    }
}
