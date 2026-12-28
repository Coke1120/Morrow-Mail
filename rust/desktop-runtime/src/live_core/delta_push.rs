//! Track A (`P3-W2A-1`): 60ms `UiDeltaCoalescer` and post-commit delta push over the
//! existing `"mail:emailsUpdated"` EventBus channel (0 new IPC channels, strictly
//! post-commit and outside SQLite write locks).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use morrow_ipc_dispatcher::runtime_seam::DomainMutation;
use morrow_storage_core::ReadLane;
use rusqlite::{params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use super::{db, LiveCore, PlatformEffects};

/// Coalescing window before flushing accumulated mutations per account.
pub const DELTA_COALESCE_WINDOW_MS: u64 = 60;
/// Maximum upserted head-only summaries in a single patch delta before degrading to `invalidate`.
pub const DELTA_MAX_UPSERTED: usize = 64;
/// Maximum flag entries in a single patch delta before degrading to `invalidate`.
pub const DELTA_MAX_FLAGS: usize = 256;
/// Maximum removed message IDs in a single patch delta before degrading to `invalidate`.
pub const DELTA_MAX_REMOVED: usize = 256;

#[derive(Debug, Clone)]
struct PendingAccountDelta {
    first_queued_at: Instant,
    upserted_ids: Vec<String>,
    flag_ids: Vec<String>,
    removed_ids: Vec<String>,
    invalidate: bool,
}

impl PendingAccountDelta {
    fn new(now: Instant) -> Self {
        Self {
            first_queued_at: now,
            upserted_ids: Vec::new(),
            flag_ids: Vec::new(),
            removed_ids: Vec::new(),
            invalidate: false,
        }
    }

    fn mark_invalidate(&mut self) {
        self.invalidate = true;
        self.upserted_ids.clear();
        self.flag_ids.clear();
        self.removed_ids.clear();
    }

    fn push_upsert(&mut self, id: &str) {
        if self.invalidate || id.is_empty() {
            return;
        }
        self.removed_ids.retain(|existing| existing != id);
        self.flag_ids.retain(|existing| existing != id);
        if !self.upserted_ids.iter().any(|existing| existing == id) {
            self.upserted_ids.push(id.to_owned());
            if self.upserted_ids.len() > DELTA_MAX_UPSERTED {
                self.mark_invalidate();
            }
        }
    }

    fn push_flag(&mut self, id: &str) {
        if self.invalidate || id.is_empty() {
            return;
        }
        if self.upserted_ids.iter().any(|existing| existing == id)
            || self.removed_ids.iter().any(|existing| existing == id)
        {
            return;
        }
        if !self.flag_ids.iter().any(|existing| existing == id) {
            self.flag_ids.push(id.to_owned());
            if self.flag_ids.len() > DELTA_MAX_FLAGS {
                self.mark_invalidate();
            }
        }
    }

    fn push_removed(&mut self, id: &str) {
        if self.invalidate || id.is_empty() {
            return;
        }
        self.upserted_ids.retain(|existing| existing != id);
        self.flag_ids.retain(|existing| existing != id);
        if !self.removed_ids.iter().any(|existing| existing == id) {
            self.removed_ids.push(id.to_owned());
            if self.removed_ids.len() > DELTA_MAX_REMOVED {
                self.mark_invalidate();
            }
        }
    }
}

/// Flushed per-account batch ready for out-of-lock hydration and EventBus broadcast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushedAccountDelta {
    pub account_id: String,
    pub seq: u64,
    pub(crate) structural_gen: u64,
    pub invalidate: bool,
    pub upserted_ids: Vec<String>,
    pub flag_ids: Vec<String>,
    pub removed_ids: Vec<String>,
}

/// Per-account 60ms micro-batch coalescer with monotonic `seq` and overflow degradation.
///
/// Strictly in-memory with zero I/O so it is safe to call from `DomainMutationSink`
/// immediately after `tx.commit()` releases SQLite locks.
#[derive(Debug)]
pub struct UiDeltaCoalescer {
    window: Duration,
    seq_by_account: HashMap<String, u64>,
    structural_gen_by_account: HashMap<String, u64>,
    pending: HashMap<String, PendingAccountDelta>,
}

impl Default for UiDeltaCoalescer {
    fn default() -> Self {
        Self::with_window(Duration::from_millis(DELTA_COALESCE_WINDOW_MS))
    }
}

impl UiDeltaCoalescer {
    pub fn with_window(window: Duration) -> Self {
        Self {
            window,
            seq_by_account: HashMap::new(),
            structural_gen_by_account: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    pub(crate) fn structural_gen(&self, account_id: &str) -> u64 {
        self.structural_gen_by_account
            .get(account_id)
            .copied()
            .unwrap_or(0)
    }

    fn bump_structural_gen(&mut self, account_id: &str) {
        let slot = self
            .structural_gen_by_account
            .entry(account_id.to_owned())
            .or_insert(0);
        *slot = slot.saturating_add(1).max(1);
    }

    /// Records a post-commit [`DomainMutation`] into the coalescer at `now`.
    /// Returns `true` if the coalescer now has pending work to flush.
    pub fn push_at(&mut self, mutation: &DomainMutation, now: Instant) -> bool {
        let account_id = match mutation {
            DomainMutation::MessagesUpserted { account_id, .. }
            | DomainMutation::FlagsChanged { account_id, .. }
            | DomainMutation::MessagesDeleted { account_id, .. }
            | DomainMutation::DraftChanged { account_id, .. }
            | DomainMutation::FoldersChanged { account_id } => account_id.trim(),
        };
        if account_id.is_empty() {
            return false;
        }
        let mut structural_bump = false;
        {
            let entry = self
                .pending
                .entry(account_id.to_owned())
                .or_insert_with(|| PendingAccountDelta::new(now));
            let was_invalid = entry.invalidate;
            match mutation {
                DomainMutation::MessagesUpserted { message_ids, .. } => {
                    structural_bump = true;
                    if message_ids.is_empty() || message_ids.len() > DELTA_MAX_UPSERTED {
                        entry.mark_invalidate();
                    } else {
                        for id in message_ids {
                            entry.push_upsert(id.trim());
                        }
                    }
                }
                DomainMutation::FlagsChanged { message_ids, .. } => {
                    if message_ids.is_empty() || message_ids.len() > DELTA_MAX_FLAGS {
                        entry.mark_invalidate();
                    } else {
                        for id in message_ids {
                            entry.push_flag(id.trim());
                        }
                    }
                    if !was_invalid && entry.invalidate {
                        structural_bump = true;
                    }
                }
                DomainMutation::MessagesDeleted { message_ids, .. } => {
                    structural_bump = true;
                    if message_ids.is_empty() || message_ids.len() > DELTA_MAX_REMOVED {
                        entry.mark_invalidate();
                    } else {
                        for id in message_ids {
                            entry.push_removed(id.trim());
                        }
                    }
                }
                DomainMutation::DraftChanged {
                    draft_id, deleted, ..
                } => {
                    structural_bump = true;
                    let id = draft_id.trim();
                    if id.is_empty() {
                        entry.mark_invalidate();
                    } else if *deleted {
                        entry.push_removed(id);
                    } else {
                        entry.push_upsert(id);
                    }
                }
                DomainMutation::FoldersChanged { .. } => {
                    structural_bump = true;
                    entry.mark_invalidate();
                }
            }
        }
        if structural_bump {
            self.bump_structural_gen(account_id);
        }
        true
    }

    pub fn push(&mut self, mutation: &DomainMutation) -> bool {
        self.push_at(mutation, Instant::now())
    }

    /// Returns the next deadline when a pending account batch becomes due.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|p| p.first_queued_at + self.window)
            .min()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Drains all account batches whose coalescing window has elapsed at `now`
    /// (or all pending batches when `force == true`), assigning a strictly monotonic
    /// `seq >= 1` per account.
    pub fn drain_due(&mut self, now: Instant, force: bool) -> Vec<FlushedAccountDelta> {
        let mut ready_accounts: Vec<String> = self
            .pending
            .iter()
            .filter_map(|(acct, batch)| {
                let due = force || now.saturating_duration_since(batch.first_queued_at) >= self.window;
                due.then(|| acct.clone())
            })
            .collect();
        ready_accounts.sort();
        let mut out = Vec::with_capacity(ready_accounts.len());
        for acct in ready_accounts {
            if let Some(batch) = self.pending.remove(&acct) {
                let seq = {
                    let slot = self.seq_by_account.entry(acct.clone()).or_insert(0);
                    *slot = slot.saturating_add(1).max(1);
                    *slot
                };
                let structural_gen = self.structural_gen(&acct);
                out.push(FlushedAccountDelta {
                    account_id: acct,
                    seq,
                    structural_gen,
                    invalidate: batch.invalidate,
                    upserted_ids: batch.upserted_ids,
                    flag_ids: batch.flag_ids,
                    removed_ids: batch.removed_ids,
                });
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn current_seq(&self, account_id: &str) -> u64 {
        self.seq_by_account.get(account_id).copied().unwrap_or(0)
    }
}

const DELTA_MESSAGE_COLS_CACHE_MAX_ENTRIES: usize = 16;
const DELTA_FOLDER_COUNTS_CACHE_MAX_ENTRIES: usize = 32;
const DELTA_MAX_SCOPED_UNREAD_FOLDERS: usize = 4;

#[cfg(test)]
type TestCounterMap = OnceLock<Mutex<HashMap<String, usize>>>;

#[cfg(test)]
static TEST_MESSAGE_COLS_INSPECT_CALLS: TestCounterMap = OnceLock::new();
#[cfg(test)]
static TEST_SCOPED_UNREAD_FAST_PATH_HITS: TestCounterMap = OnceLock::new();
#[cfg(test)]
static TEST_FULL_FOLDER_COUNTS_SCANS: TestCounterMap = OnceLock::new();

#[cfg(test)]
fn bump_test_counter(counter: &TestCounterMap, account_id: &str) {
    let mut guard = counter
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard.entry(account_id.to_owned()).or_insert(0) += 1;
}

#[cfg(test)]
fn read_test_counter(counter: &TestCounterMap, account_id: &str) -> usize {
    let guard = counter
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.get(account_id).copied().unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeltaFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    creation_time: u64,
}

fn delta_file_identity(path: &str) -> Option<DeltaFileIdentity> {
    if path.is_empty() {
        return None;
    }
    let meta = fs::symlink_metadata(Path::new(path)).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(DeltaFileIdentity {
        #[cfg(unix)]
        dev: std::os::unix::fs::MetadataExt::dev(&meta),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(windows)]
        creation_time: std::os::windows::fs::MetadataExt::creation_time(&meta),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeltaDbIdentityKey {
    engine_ptr: usize,
    conn_path: String,
    file_identity: DeltaFileIdentity,
    schema_version: i64,
}

fn query_main_schema_version(conn: &Connection) -> Option<i64> {
    let mut stmt = conn.prepare_cached("PRAGMA main.schema_version").ok()?;
    let sv = stmt.query_row([], |row| row.get::<_, i64>(0)).ok()?;
    (sv > 0).then_some(sv)
}

fn build_delta_db_identity_key(
    engine_ptr: Option<usize>,
    conn: &Connection,
) -> Option<DeltaDbIdentityKey> {
    let engine_ptr = engine_ptr?;
    let conn_path = conn.path()?;
    let file_identity = delta_file_identity(conn_path)?;
    let schema_version = query_main_schema_version(conn)?;
    Some(DeltaDbIdentityKey {
        engine_ptr,
        conn_path: conn_path.to_owned(),
        file_identity,
        schema_version,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MessageCols {
    has_messages: bool,
    has_thread_id: bool,
    has_snippet: bool,
    has_from_address: bool,
    has_from_display_name: bool,
    has_to_json: bool,
    has_cc_json: bool,
    has_bcc_json: bool,
    has_list_sort_ts: bool,
    has_starred: bool,
    has_replied: bool,
    has_forwarded: bool,
    has_is_draft: bool,
    has_has_attachments: bool,
    has_has_body: bool,
    has_mail_actions: bool,
    has_accounts: bool,
}

struct MessageColsCacheEntry {
    key: DeltaDbIdentityKey,
    cols: MessageCols,
}

static DELTA_MESSAGE_COLS_CACHE: OnceLock<Mutex<Vec<MessageColsCacheEntry>>> = OnceLock::new();

fn delta_message_cols_cache() -> &'static Mutex<Vec<MessageColsCacheEntry>> {
    DELTA_MESSAGE_COLS_CACHE
        .get_or_init(|| Mutex::new(Vec::with_capacity(DELTA_MESSAGE_COLS_CACHE_MAX_ENTRIES)))
}

fn lookup_message_cols(key: &DeltaDbIdentityKey) -> Option<MessageCols> {
    let mut entries = delta_message_cols_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let pos = entries.iter().position(|entry| entry.key == *key)?;
    let entry = entries.remove(pos);
    let cols = entry.cols;
    entries.push(entry);
    Some(cols)
}

fn store_message_cols(key: DeltaDbIdentityKey, cols: MessageCols) {
    let mut entries = delta_message_cols_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = entries.iter().position(|entry| {
        entry.key.engine_ptr == key.engine_ptr && entry.key.conn_path == key.conn_path
    }) {
        entries.remove(pos);
    } else if entries.len() >= DELTA_MESSAGE_COLS_CACHE_MAX_ENTRIES {
        entries.remove(0);
    }
    entries.push(MessageColsCacheEntry { key, cols });
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeltaFolderCountsKey {
    db_key: DeltaDbIdentityKey,
    account_id: String,
}

#[derive(Clone, Debug)]
struct CachedAccountFolderCounts {
    key: DeltaFolderCountsKey,
    structural_gen: u64,
    max_rowid: i64,
    totals: BTreeMap<String, i64>,
    unreads: BTreeMap<String, i64>,
}

static DELTA_FOLDER_COUNTS_CACHE: OnceLock<Mutex<Vec<CachedAccountFolderCounts>>> = OnceLock::new();

fn delta_folder_counts_cache() -> &'static Mutex<Vec<CachedAccountFolderCounts>> {
    DELTA_FOLDER_COUNTS_CACHE
        .get_or_init(|| Mutex::new(Vec::with_capacity(DELTA_FOLDER_COUNTS_CACHE_MAX_ENTRIES)))
}

fn lookup_cached_folder_counts(key: &DeltaFolderCountsKey) -> Option<CachedAccountFolderCounts> {
    let mut entries = delta_folder_counts_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let pos = entries.iter().position(|entry| entry.key == *key)?;
    let entry = entries.remove(pos);
    let cloned = entry.clone();
    entries.push(entry);
    Some(cloned)
}

fn store_cached_folder_counts(entry: CachedAccountFolderCounts) {
    let mut entries = delta_folder_counts_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = entries.iter().position(|existing| {
        existing.key.db_key.engine_ptr == entry.key.db_key.engine_ptr
            && existing.key.db_key.conn_path == entry.key.db_key.conn_path
            && existing.key.account_id == entry.key.account_id
    }) {
        if entries[pos].key == entry.key && entries[pos].structural_gen > entry.structural_gen {
            return;
        }
        entries.remove(pos);
    } else if entries.len() >= DELTA_FOLDER_COUNTS_CACHE_MAX_ENTRIES {
        entries.remove(0);
    }
    entries.push(entry);
}

fn inspect_message_cols(
    conn: &Connection,
    #[cfg(test)] account_id: &str,
) -> rusqlite::Result<MessageCols> {
    #[cfg(test)]
    bump_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, account_id);

    let mut cols: HashSet<String> = HashSet::new();
    let mut stmt = conn.prepare("PRAGMA main.table_info(messages)")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for row in rows {
        cols.insert(row?);
    }
    let table_exists = |name: &str| -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(
            "SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        )?;
        Ok(stmt.query_row([name], |_| Ok(())).optional()?.is_some())
    };
    Ok(MessageCols {
        has_messages: !cols.is_empty(),
        has_thread_id: cols.contains("thread_id"),
        has_snippet: cols.contains("snippet"),
        has_from_address: cols.contains("from_address"),
        has_from_display_name: cols.contains("from_display_name"),
        has_to_json: cols.contains("to_json"),
        has_cc_json: cols.contains("cc_json"),
        has_bcc_json: cols.contains("bcc_json"),
        has_list_sort_ts: cols.contains("list_sort_ts"),
        has_starred: cols.contains("starred"),
        has_replied: cols.contains("replied"),
        has_forwarded: cols.contains("forwarded"),
        has_is_draft: cols.contains("is_draft"),
        has_has_attachments: cols.contains("has_attachments"),
        has_has_body: cols.contains("has_body"),
        has_mail_actions: table_exists("mail_actions")?,
        has_accounts: table_exists("accounts")?,
    })
}

fn inspect_message_cols_cached(
    conn: &Connection,
    db_key: Option<&DeltaDbIdentityKey>,
    #[cfg(test)] account_id: &str,
) -> rusqlite::Result<MessageCols> {
    if let Some(key) = db_key {
        if let Some(cached) = lookup_message_cols(key) {
            return Ok(cached);
        }
    }
    let detected = inspect_message_cols(
        conn,
        #[cfg(test)]
        account_id,
    )?;
    if let Some(key) = db_key {
        if key.schema_version > 0 && detected.has_messages {
            store_message_cols(key.clone(), detected);
        }
    }
    Ok(detected)
}

fn parse_json_array(raw: Option<String>) -> Value {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]))
}

fn load_action_gens(
    conn: &Connection,
    has_mail_actions: bool,
    ids: &[String],
) -> rusqlite::Result<HashMap<String, i64>> {
    let mut gens = HashMap::new();
    if !has_mail_actions || ids.is_empty() {
        return Ok(gens);
    }
    if ids.len() == 1 {
        let id = &ids[0];
        if id.is_empty() {
            return Ok(gens);
        }
        let mut stmt = conn.prepare_cached(
            "SELECT COALESCE(MAX(generation), 0)
             FROM main.mail_actions
             WHERE message_id COLLATE BINARY = ?1",
        )?;
        let gen: i64 = stmt.query_row([id.as_str()], |row| row.get(0))?;
        if gen > 0 {
            gens.insert(id.clone(), gen);
        }
        return Ok(gens);
    }
    let placeholders = (1..=ids.len())
        .map(|idx| format!("?{idx}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT message_id, COALESCE(MAX(generation), 0)
         FROM main.mail_actions
         WHERE message_id COLLATE BINARY IN ({placeholders})
         GROUP BY message_id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(ids.iter()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (id, gen) = row?;
        if !id.is_empty() && gen > 0 {
            gens.insert(id, gen);
        }
    }
    Ok(gens)
}

fn query_max_message_rowid(conn: &Connection) -> rusqlite::Result<i64> {
    let mut stmt = conn.prepare_cached("SELECT COALESCE(MAX(rowid), 0) FROM main.messages")?;
    stmt.query_row([], |row| row.get(0))
}

fn load_folder_counts_raw(
    conn: &Connection,
    account_id: &str,
) -> rusqlite::Result<(BTreeMap<String, i64>, BTreeMap<String, i64>)> {
    #[cfg(test)]
    bump_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, account_id);

    let mut totals: BTreeMap<String, i64> = BTreeMap::new();
    {
        // Covering index scan on idx_messages_account_folder_sort(account_id, folder_path, ...).
        let mut stmt = conn.prepare_cached(
            "SELECT folder_path, COUNT(*)
             FROM main.messages
             WHERE account_id = ?1
             GROUP BY folder_path",
        )?;
        let rows = stmt.query_map([account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (folder_id, total) = row?;
            totals.insert(folder_id, total);
        }
    }
    let mut unreads: BTreeMap<String, i64> = BTreeMap::new();
    {
        // Covering index scan on partial index messages_unread_counts(account_id, folder_path, ...) WHERE unread = 1.
        let mut stmt = conn.prepare_cached(
            "SELECT folder_path, COUNT(*)
             FROM main.messages
             WHERE account_id = ?1 AND unread = 1
             GROUP BY folder_path",
        )?;
        let rows = stmt.query_map([account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (folder_id, unread) = row?;
            unreads.insert(folder_id, unread);
        }
    }
    Ok((totals, unreads))
}

fn build_folder_counts_json(
    totals: &BTreeMap<String, i64>,
    unreads: &BTreeMap<String, i64>,
) -> Value {
    let mut counts = Map::new();
    for (folder_id, &total) in totals {
        let unread = unreads.get(folder_id).copied().unwrap_or(0);
        counts.insert(
            folder_id.clone(),
            json!({ "total": total.max(unread), "unread": unread }),
        );
    }
    for (folder_id, &unread) in unreads {
        if !totals.contains_key(folder_id) {
            counts.insert(
                folder_id.clone(),
                json!({ "total": unread, "unread": unread }),
            );
        }
    }
    Value::Object(counts)
}

struct DeltaHydrateContext<'a> {
    engine_ptr: usize,
    live_structural_gen: &'a dyn Fn(&str) -> u64,
}

fn try_scoped_unread_folder_counts(
    conn: &Connection,
    batch: &FlushedAccountDelta,
    db_key: &DeltaDbIdentityKey,
    ctx: &DeltaHydrateContext<'_>,
    flag_row_count: usize,
    dirty_flag_folders: &[String],
) -> rusqlite::Result<Option<Value>> {
    // Guard 2: strict pure FlagsChanged batch.
    if batch.invalidate
        || !batch.upserted_ids.is_empty()
        || !batch.removed_ids.is_empty()
        || batch.flag_ids.is_empty()
        || batch.flag_ids.len() > DELTA_MAX_FLAGS
    {
        return Ok(None);
    }
    // Guard 5 (pre-query): all requested flag rows resolved and dirty folder fanout is bounded.
    if flag_row_count != batch.flag_ids.len()
        || dirty_flag_folders.is_empty()
        || dirty_flag_folders.len() > DELTA_MAX_SCOPED_UNREAD_FOLDERS
    {
        return Ok(None);
    }
    // Guard 1: warm cached entry for (db_key, account_id).
    let cache_key = DeltaFolderCountsKey {
        db_key: db_key.clone(),
        account_id: batch.account_id.clone(),
    };
    let Some(mut cached) = lookup_cached_folder_counts(&cache_key) else {
        return Ok(None);
    };
    // Guard 3: coalescer structural_gen matches both cached and live state.
    if batch.structural_gen != cached.structural_gen
        || (ctx.live_structural_gen)(&batch.account_id) != batch.structural_gen
    {
        return Ok(None);
    }
    // Guard 5 (folder membership): every dirty folder must exist in cached totals.
    if !dirty_flag_folders
        .iter()
        .all(|folder_id| cached.totals.contains_key(folder_id))
    {
        return Ok(None);
    }
    // Guard 4: MAX(rowid) unchanged (catches out-of-band direct SQLite INSERTs).
    let current_max_rowid = query_max_message_rowid(conn)?;
    if current_max_rowid != cached.max_rowid {
        return Ok(None);
    }

    let mut updated_unreads: Vec<(&String, i64)> = Vec::with_capacity(dirty_flag_folders.len());
    {
        // Covering index lookup on partial index messages_unread_counts(account_id, folder_path, ...) WHERE unread = 1.
        let mut stmt = conn.prepare_cached(
            "SELECT COUNT(*)
             FROM main.messages
             WHERE account_id = ?1 AND folder_path = ?2 AND unread = 1",
        )?;
        for folder_id in dirty_flag_folders {
            let folder_total = cached.totals[folder_id];
            let new_unread: i64 =
                stmt.query_row([batch.account_id.as_str(), folder_id.as_str()], |row| {
                    row.get(0)
                })?;
            if new_unread < 0 || new_unread > folder_total {
                return Ok(None);
            }
            updated_unreads.push((folder_id, new_unread));
        }
    }

    // Re-verify live structural_gen before committing updated unread counts back to cache.
    if (ctx.live_structural_gen)(&batch.account_id) != batch.structural_gen {
        return Ok(None);
    }
    for (folder_id, new_unread) in updated_unreads {
        if new_unread == 0 {
            cached.unreads.remove(folder_id);
        } else {
            cached.unreads.insert(folder_id.clone(), new_unread);
        }
    }
    let folder_counts = build_folder_counts_json(&cached.totals, &cached.unreads);
    store_cached_folder_counts(cached);
    #[cfg(test)]
    bump_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, &batch.account_id);
    Ok(Some(folder_counts))
}

fn load_and_cache_full_folder_counts(
    conn: &Connection,
    batch: &FlushedAccountDelta,
    db_key: Option<&DeltaDbIdentityKey>,
    ctx: Option<&DeltaHydrateContext<'_>>,
) -> rusqlite::Result<Value> {
    let (totals, unreads) = load_folder_counts_raw(conn, &batch.account_id)?;
    let folder_counts = build_folder_counts_json(&totals, &unreads);
    if let (Some(db_key), Some(ctx)) = (db_key, ctx) {
        if (ctx.live_structural_gen)(&batch.account_id) == batch.structural_gen {
            let max_rowid = query_max_message_rowid(conn)?;
            if (ctx.live_structural_gen)(&batch.account_id) == batch.structural_gen {
                store_cached_folder_counts(CachedAccountFolderCounts {
                    key: DeltaFolderCountsKey {
                        db_key: db_key.clone(),
                        account_id: batch.account_id.clone(),
                    },
                    structural_gen: batch.structural_gen,
                    max_rowid,
                    totals,
                    unreads,
                });
            }
        }
    }
    Ok(folder_counts)
}

fn map_upsert_row(
    row: &rusqlite::Row<'_>,
    action_gens: &HashMap<String, i64>,
) -> rusqlite::Result<(String, Value)> {
    let id: String = row.get(0)?;
    let acct: String = row.get(1)?;
    let folder_id: String = row.get(2)?;
    let subject: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
    let from = db::sender_preview(
        row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        row.get(5)?,
        row.get(6)?,
    );
    let date: String = row.get::<_, Option<String>>(7)?.unwrap_or_default();
    let unread = row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0;
    let has_body = row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0;
    let thread_id = row.get::<_, Option<String>>(10)?;
    let snippet = row.get::<_, Option<String>>(11)?.unwrap_or_default();
    let list_sort_ts = row.get::<_, Option<i64>>(12)?.unwrap_or(0);
    let to = parse_json_array(row.get(13)?);
    let cc = parse_json_array(row.get(14)?);
    let bcc = parse_json_array(row.get(15)?);
    let is_starred = row.get::<_, Option<i64>>(16)?.unwrap_or(0) != 0;
    let is_draft = row.get::<_, Option<i64>>(17)?.unwrap_or(0) != 0;
    let has_attachments = row.get::<_, Option<i64>>(18)?.unwrap_or(0) != 0;
    let replied = row.get::<_, Option<i64>>(19)?.unwrap_or(0) != 0;
    let forwarded = row.get::<_, Option<i64>>(20)?.unwrap_or(0) != 0;
    let action_gen = action_gens.get(&id).copied().unwrap_or(0);
    Ok((
        id.clone(),
        json!({
            "id": id,
            "accountId": acct,
            "folderId": folder_id,
            "subject": subject,
            "from": from,
            "date": date,
            "unread": unread,
            "isRead": !unread,
            "hasBody": has_body,
            "threadId": thread_id,
            "snippet": snippet,
            "listSortTs": list_sort_ts,
            "to": to,
            "cc": cc,
            "bcc": bcc,
            "isStarred": is_starred,
            "isDraft": is_draft,
            "hasAttachments": has_attachments,
            "replied": replied,
            "forwarded": forwarded,
            "actionGen": action_gen,
            "actionGeneration": action_gen,
        }),
    ))
}

fn map_flag_row(
    row: &rusqlite::Row<'_>,
    action_gens: &HashMap<String, i64>,
) -> rusqlite::Result<(String, Value)> {
    let id: String = row.get(0)?;
    let acct: String = row.get(1)?;
    let folder_id: String = row.get(2)?;
    let unread = row.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0;
    let is_starred = row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0;
    let replied = row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0;
    let forwarded = row.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0;
    let action_gen = action_gens.get(&id).copied().unwrap_or(0);
    Ok((
        folder_id.clone(),
        json!({
            "id": id,
            "accountId": acct,
            "folderId": folder_id,
            "unread": unread,
            "isRead": !unread,
            "isStarred": is_starred,
            "replied": replied,
            "forwarded": forwarded,
            "actionGen": action_gen,
        }),
    ))
}

/// Hydrates a flushed delta strictly from record-head columns (`col < 20` + flags;
/// never reading overflow body or header columns, or `attachments_json`).
/// Returns `Ok(None)` if the account has been deleted (preventing stale broadcasts
/// for removed accounts). Propagates SQLite errors as `Err` so callers fall back
/// to a safe `kind: "invalidate"` delta instead of fabricating `removedIds`.
#[cfg(test)]
pub(crate) fn hydrate_delta_payload_on_conn(
    conn: &Connection,
    batch: &FlushedAccountDelta,
) -> rusqlite::Result<Option<Value>> {
    hydrate_delta_payload_with_context(conn, batch, None)
}

fn hydrate_delta_payload_with_context(
    conn: &Connection,
    batch: &FlushedAccountDelta,
    ctx: Option<&DeltaHydrateContext<'_>>,
) -> rusqlite::Result<Option<Value>> {
    let tx = conn.unchecked_transaction()?;
    let db_key = build_delta_db_identity_key(ctx.map(|c| c.engine_ptr), &tx);
    let cols = inspect_message_cols_cached(
        &tx,
        db_key.as_ref(),
        #[cfg(test)]
        batch.account_id.as_str(),
    )?;
    if cols.has_accounts {
        let exists = {
            let mut stmt = tx.prepare_cached("SELECT 1 FROM main.accounts WHERE id = ?1 LIMIT 1")?;
            stmt.query_row([batch.account_id.as_str()], |_| Ok(()))
                .optional()?
                .is_some()
        };
        if !exists {
            return Ok(None);
        }
    }

    if batch.invalidate
        || batch.upserted_ids.len() > DELTA_MAX_UPSERTED
        || batch.flag_ids.len() > DELTA_MAX_FLAGS
        || batch.removed_ids.len() > DELTA_MAX_REMOVED
    {
        let folder_counts = load_and_cache_full_folder_counts(&tx, batch, db_key.as_ref(), ctx)?;
        return Ok(Some(json!({
            "accountId": batch.account_id,
            "delta": {
                "v": 1,
                "seq": batch.seq,
                "kind": "invalidate",
                "accountId": batch.account_id,
                "folderCounts": folder_counts,
            }
        })));
    }

    let all_ids: Vec<String> = batch
        .upserted_ids
        .iter()
        .chain(batch.flag_ids.iter())
        .chain(batch.removed_ids.iter())
        .cloned()
        .collect();
    let action_gens = load_action_gens(&tx, cols.has_mail_actions, &all_ids)?;
    let max_action_gen = action_gens.values().copied().max().unwrap_or(0);

    let mut upserted_rows: Vec<Value> = Vec::new();
    let mut removed_ids: Vec<String> = batch.removed_ids.clone();
    if !batch.upserted_ids.is_empty() {
        let from_addr_expr = if cols.has_from_address {
            "from_address"
        } else {
            "NULL"
        };
        let from_name_expr = if cols.has_from_display_name {
            "from_display_name"
        } else {
            "NULL"
        };
        let has_body_expr = if cols.has_has_body { "has_body" } else { "0" };
        let thread_expr = if cols.has_thread_id {
            "thread_id"
        } else {
            "''"
        };
        let snippet_expr = if cols.has_snippet { "snippet" } else { "''" };
        let sort_expr = if cols.has_list_sort_ts {
            "list_sort_ts"
        } else {
            "0"
        };
        let to_expr = if cols.has_to_json { "to_json" } else { "'[]'" };
        let cc_expr = if cols.has_cc_json { "cc_json" } else { "'[]'" };
        let bcc_expr = if cols.has_bcc_json { "bcc_json" } else { "'[]'" };
        let starred_expr = if cols.has_starred { "starred" } else { "0" };
        let draft_expr = if cols.has_is_draft { "is_draft" } else { "0" };
        let attach_expr = if cols.has_has_attachments {
            "has_attachments"
        } else {
            "0"
        };
        let replied_expr = if cols.has_replied { "replied" } else { "0" };
        let forwarded_expr = if cols.has_forwarded { "forwarded" } else { "0" };
        let mut found_upserts: HashSet<String> = HashSet::new();
        if batch.upserted_ids.len() == 1 {
            let sql = format!(
                "SELECT id, account_id, folder_path, subject, from_addr, {from_addr_expr}, {from_name_expr},
                        date_iso, unread, {has_body_expr}, {thread_expr}, {snippet_expr}, {sort_expr},
                        {to_expr}, {cc_expr}, {bcc_expr}, {starred_expr}, {draft_expr}, {attach_expr},
                        {replied_expr}, {forwarded_expr}
                 FROM main.messages
                 WHERE account_id = ?1 AND id COLLATE BINARY = ?2"
            );
            let mut stmt = tx.prepare_cached(&sql)?;
            let rows = stmt.query_map(
                [batch.account_id.as_str(), batch.upserted_ids[0].as_str()],
                |row| map_upsert_row(row, &action_gens),
            )?;
            for row in rows {
                let (id, item) = row?;
                found_upserts.insert(id);
                upserted_rows.push(item);
            }
        } else {
            let placeholders = (2..=(batch.upserted_ids.len() + 1))
                .map(|idx| format!("?{idx}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, account_id, folder_path, subject, from_addr, {from_addr_expr}, {from_name_expr},
                        date_iso, unread, {has_body_expr}, {thread_expr}, {snippet_expr}, {sort_expr},
                        {to_expr}, {cc_expr}, {bcc_expr}, {starred_expr}, {draft_expr}, {attach_expr},
                        {replied_expr}, {forwarded_expr}
                 FROM main.messages
                 WHERE account_id = ?1 AND id COLLATE BINARY IN ({placeholders})"
            );
            let mut params: Vec<rusqlite::types::Value> =
                Vec::with_capacity(batch.upserted_ids.len() + 1);
            params.push(batch.account_id.clone().into());
            for id in &batch.upserted_ids {
                params.push(id.clone().into());
            }
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(params), |row| {
                map_upsert_row(row, &action_gens)
            })?;
            for row in rows {
                let (id, item) = row?;
                found_upserts.insert(id);
                upserted_rows.push(item);
            }
        }
        // If an upserted ID was deleted before hydration, surface it in removedIds.
        for id in &batch.upserted_ids {
            if !found_upserts.contains(id) && !removed_ids.contains(id) {
                removed_ids.push(id.clone());
            }
        }
    }

    let mut flag_rows: Vec<Value> = Vec::new();
    let mut dirty_flag_folders: Vec<String> = Vec::new();
    if !batch.flag_ids.is_empty() {
        let starred_expr = if cols.has_starred { "starred" } else { "0" };
        let replied_expr = if cols.has_replied { "replied" } else { "0" };
        let forwarded_expr = if cols.has_forwarded { "forwarded" } else { "0" };
        if batch.flag_ids.len() == 1 {
            let sql = format!(
                "SELECT id, account_id, folder_path, unread, {starred_expr}, {replied_expr}, {forwarded_expr}
                 FROM main.messages
                 WHERE account_id = ?1 AND id COLLATE BINARY = ?2"
            );
            let mut stmt = tx.prepare_cached(&sql)?;
            let rows = stmt.query_map(
                [batch.account_id.as_str(), batch.flag_ids[0].as_str()],
                |row| map_flag_row(row, &action_gens),
            )?;
            for row in rows {
                let (folder_id, item) = row?;
                if dirty_flag_folders.len() <= DELTA_MAX_SCOPED_UNREAD_FOLDERS
                    && !dirty_flag_folders.iter().any(|existing| existing == &folder_id)
                {
                    dirty_flag_folders.push(folder_id);
                }
                flag_rows.push(item);
            }
        } else {
            let placeholders = (2..=(batch.flag_ids.len() + 1))
                .map(|idx| format!("?{idx}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, account_id, folder_path, unread, {starred_expr}, {replied_expr}, {forwarded_expr}
                 FROM main.messages
                 WHERE account_id = ?1 AND id COLLATE BINARY IN ({placeholders})"
            );
            let mut params: Vec<rusqlite::types::Value> =
                Vec::with_capacity(batch.flag_ids.len() + 1);
            params.push(batch.account_id.clone().into());
            for id in &batch.flag_ids {
                params.push(id.clone().into());
            }
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(params), |row| {
                map_flag_row(row, &action_gens)
            })?;
            for row in rows {
                let (folder_id, item) = row?;
                if dirty_flag_folders.len() <= DELTA_MAX_SCOPED_UNREAD_FOLDERS
                    && !dirty_flag_folders.iter().any(|existing| existing == &folder_id)
                {
                    dirty_flag_folders.push(folder_id);
                }
                flag_rows.push(item);
            }
        }
    }

    let scoped_folder_counts = match (db_key.as_ref(), ctx) {
        (Some(key), Some(hydrate_ctx)) if removed_ids.len() <= DELTA_MAX_REMOVED => {
            try_scoped_unread_folder_counts(
                &tx,
                batch,
                key,
                hydrate_ctx,
                flag_rows.len(),
                &dirty_flag_folders,
            )?
        }
        _ => None,
    };
    let folder_counts = match scoped_folder_counts {
        Some(counts) => counts,
        None => load_and_cache_full_folder_counts(&tx, batch, db_key.as_ref(), ctx)?,
    };

    if removed_ids.len() > DELTA_MAX_REMOVED {
        return Ok(Some(json!({
            "accountId": batch.account_id,
            "delta": {
                "v": 1,
                "seq": batch.seq,
                "kind": "invalidate",
                "accountId": batch.account_id,
                "folderCounts": folder_counts,
            }
        })));
    }

    Ok(Some(json!({
        "accountId": batch.account_id,
        "delta": {
            "v": 1,
            "seq": batch.seq,
            "kind": "patch",
            "accountId": batch.account_id,
            "actionGen": max_action_gen,
            "upserted": upserted_rows,
            "flags": flag_rows,
            "removedIds": removed_ids,
            "folderCounts": folder_counts,
        }
    })))
}

/// Hydrates and broadcasts a flushed delta over the existing `"mail:emailsUpdated"`
/// EventBus channel strictly outside SQLite write locks.
pub(crate) fn broadcast_flushed_delta<E: PlatformEffects>(
    core: &LiveCore<E>,
    batch: &FlushedAccountDelta,
) -> bool {
    if core.admit_unless_quiescent().is_err() {
        return false;
    }
    let payload = if let Some(engine) = core.mail_db_engine() {
        let engine_ptr = std::ptr::from_ref(engine.as_ref()) as usize;
        let coalescer = Arc::clone(&core.delta_coalescer);
        let batch_clone = batch.clone();
        match engine.read(ReadLane::Pooled, None, move |conn| {
            let live_gen = |account_id: &str| {
                let guard = match coalescer.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                guard.structural_gen(account_id)
            };
            let ctx = DeltaHydrateContext {
                engine_ptr,
                live_structural_gen: &live_gen,
            };
            Ok(hydrate_delta_payload_with_context(
                conn,
                &batch_clone,
                Some(&ctx),
            )?)
        }) {
            Ok(Some(val)) => val,
            Ok(None) => return false,
            Err(_) => json!({
                "accountId": batch.account_id,
                "delta": {
                    "v": 1,
                    "seq": batch.seq,
                    "kind": "invalidate",
                    "accountId": batch.account_id,
                }
            }),
        }
    } else {
        json!({
            "accountId": batch.account_id,
            "delta": {
                "v": 1,
                "seq": batch.seq,
                "kind": "invalidate",
                "accountId": batch.account_id,
            }
        })
    };

    core.with_session(|session| {
        let _ = session.broadcast("mail:emailsUpdated", payload);
    });
    core.notify_event_wake();
    true
}

/// Background coalescer loop (`morrow-delta-push`) that wakes on post-commit
/// mutations, waits out the 60ms coalescing window, and broadcasts bounded deltas
/// outside SQLite locks.
pub(crate) fn delta_push_loop<E: PlatformEffects>(core: LiveCore<E>) {
    loop {
        let next_deadline = {
            let mut guard = match core.delta_push_wake.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if guard.stop {
                break;
            }
            guard.dirty = false;
            if core.is_bg_db_detached() || core.admit_unless_quiescent().is_err() {
                guard = match core.delta_push_wake.cv.wait(guard) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if guard.stop {
                    break;
                }
                continue;
            }
            let deadline = match core.delta_coalescer.lock() {
                Ok(c) => c.next_deadline(),
                Err(p) => p.into_inner().next_deadline(),
            };
            if let Some(dl) = deadline {
                let now = Instant::now();
                if dl > now {
                    let wait_for = dl.saturating_duration_since(now);
                    let (next_guard, _) = match core.delta_push_wake.cv.wait_timeout(guard, wait_for)
                    {
                        Ok(res) => res,
                        Err(p) => p.into_inner(),
                    };
                    if next_guard.stop {
                        break;
                    }
                    continue;
                }
                Some(dl)
            } else {
                guard = match core.delta_push_wake.cv.wait(guard) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if guard.stop {
                    break;
                }
                continue;
            }
        };

        if next_deadline.is_none() {
            continue;
        }
        let Some(_bg_tick) = core.enter_bg_db_tick() else {
            continue;
        };
        let due = {
            let mut c = match core.delta_coalescer.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            c.drain_due(Instant::now(), false)
        };
        for batch in &due {
            if core
                .delta_push_wake
                .state
                .lock()
                .map(|g| g.stop)
                .unwrap_or(true)
            {
                return;
            }
            let _ = broadcast_flushed_delta(&core, batch);
        }
    }
}

/// Helper to push a mutation into the shared coalescer and wake the background loop.
pub(crate) fn record_mutation_for_delta_push(
    coalescer: &Arc<std::sync::Mutex<UiDeltaCoalescer>>,
    wake: &Arc<super::ScheduledWake>,
    mutation: &DomainMutation,
) {
    let queued = {
        let mut guard = match coalescer.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.push(mutation)
    };
    if queued {
        wake.notify();
    }
}

fn non_local_account(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && *s != "*" && *s != super::local_archive_read::LOCAL_ACCOUNT_ID)
}

fn push_unique_id(map: &mut BTreeMap<String, Vec<String>>, account_id: &str, id: &str) {
    let acct = account_id.trim();
    if acct.is_empty() || acct == "*" || acct == super::local_archive_read::LOCAL_ACCOUNT_ID {
        return;
    }
    let entry = map.entry(acct.to_owned()).or_default();
    let trimmed = id.trim();
    if !trimmed.is_empty() && !entry.iter().any(|existing| existing == trimmed) {
        entry.push(trimmed.to_owned());
    }
}

fn collect_grouped_message_ids(payload: &Value, reply: &Value) -> BTreeMap<String, Vec<String>> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let fallback_account = non_local_account(payload["accountId"].as_str())
        .or_else(|| non_local_account(reply["value"]["data"]["accountId"].as_str()));

    if let Some(outcomes) = reply["value"]["data"]["outcomes"].as_array() {
        for item in outcomes {
            let acct = non_local_account(item["accountId"].as_str()).or(fallback_account);
            if let Some(acct) = acct {
                let id = item["id"]
                    .as_str()
                    .or_else(|| item["messageId"].as_str())
                    .or_else(|| item["emailId"].as_str())
                    .unwrap_or("");
                push_unique_id(&mut grouped, acct, id);
            }
        }
    }
    if let Some(pending) = reply["value"]["data"]["pending"].as_array() {
        for item in pending {
            let acct = non_local_account(item["accountId"].as_str()).or(fallback_account);
            if let Some(acct) = acct {
                let id = item["messageId"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .or_else(|| item["emailId"].as_str())
                    .unwrap_or("");
                push_unique_id(&mut grouped, acct, id);
            }
        }
    }
    if let Some(items) = payload["items"].as_array() {
        for item in items {
            let acct = non_local_account(item["accountId"].as_str()).or(fallback_account);
            if let Some(acct) = acct {
                let id = item["emailId"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .or_else(|| item["messageId"].as_str())
                    .unwrap_or("");
                push_unique_id(&mut grouped, acct, id);
            }
        }
    }
    if let Some(acct) = fallback_account {
        for key in ["emailId", "id", "messageId"] {
            if let Some(id) = payload[key].as_str().filter(|s| !s.trim().is_empty()) {
                push_unique_id(&mut grouped, acct, id);
            }
            if let Some(id) = reply["value"]["data"][key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
            {
                push_unique_id(&mut grouped, acct, id);
            }
        }
        for key in ["emailIds", "ids", "messageIds", "restoredIds"] {
            for arr in [payload[key].as_array(), reply["value"]["data"][key].as_array()]
                .into_iter()
                .flatten()
            {
                for item in arr {
                    if let Some(id) = item.as_str().filter(|s| !s.trim().is_empty()) {
                        push_unique_id(&mut grouped, acct, id);
                    }
                }
            }
        }
        if grouped.is_empty() {
            grouped.entry(acct.to_owned()).or_default();
        }
    }
    grouped
}

/// Maps a successful production spoke write reply to post-commit [`DomainMutation`]s
/// so `UiDeltaCoalescer` and `RecipientIndex` stay synchronized outside SQLite locks.
pub(crate) fn collect_spoke_domain_mutations(
    channel: &str,
    payload: &Value,
    reply: &Value,
) -> Vec<DomainMutation> {
    if reply["value"]["success"] != true {
        return Vec::new();
    }
    let mut mutations = Vec::new();
    match channel {
        "mail:listFromNetwork" => {
            if reply["value"]["data"]["sync"]["state"].as_str() == Some("error") {
                return Vec::new();
            }
            let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let fallback_account = non_local_account(payload["accountId"].as_str())
                .or_else(|| non_local_account(reply["value"]["data"]["accountId"].as_str()));
            if let Some(emails) = reply["value"]["data"]["emails"].as_array() {
                for item in emails {
                    let acct = non_local_account(item["accountId"].as_str()).or(fallback_account);
                    if let Some(acct) = acct {
                        let id = item["id"].as_str().unwrap_or("");
                        push_unique_id(&mut grouped, acct, id);
                    }
                }
            }
            if grouped.is_empty() {
                if let Some(acct) = fallback_account {
                    mutations.push(DomainMutation::FoldersChanged {
                        account_id: acct.to_owned(),
                    });
                }
            } else {
                for (account_id, message_ids) in grouped {
                    mutations.push(DomainMutation::MessagesUpserted {
                        account_id,
                        folder: None,
                        message_ids,
                    });
                }
            }
        }
        "mail:markRead" | "mail:markReadBatch" | "mail:toggleStar" | "mail:toggleStarBatch" => {
            for (account_id, message_ids) in collect_grouped_message_ids(payload, reply) {
                mutations.push(DomainMutation::FlagsChanged {
                    account_id,
                    message_ids,
                });
            }
        }
        "mail:archive"
        | "mail:archiveBatch"
        | "mail:threadArchive"
        | "mail:moveToFolder"
        | "mail:moveProviderMessage"
        | "mail:modifyMessageLabels"
        | "mail:undoRemoval" => {
            for (account_id, message_ids) in collect_grouped_message_ids(payload, reply) {
                mutations.push(DomainMutation::MessagesUpserted {
                    account_id,
                    folder: None,
                    message_ids,
                });
            }
        }
        "mail:delete" | "mail:deleteBatch" | "mail:threadTrash" => {
            let permanent = payload["permanent"] == true
                || reply["value"]["data"]["permanent"] == true
                || reply["value"]["data"]["deleted"] == true;
            for (account_id, message_ids) in collect_grouped_message_ids(payload, reply) {
                if permanent {
                    mutations.push(DomainMutation::MessagesDeleted {
                        account_id,
                        message_ids,
                    });
                } else {
                    mutations.push(DomainMutation::MessagesUpserted {
                        account_id,
                        folder: None,
                        message_ids,
                    });
                }
            }
        }
        "mail:upsertDraft" | "mail:dsnRedraft" => {
            if let Some(acct) = non_local_account(payload["accountId"].as_str())
                .or_else(|| non_local_account(reply["value"]["data"]["accountId"].as_str()))
            {
                let draft_id = reply["value"]["data"]["emailId"]
                    .as_str()
                    .or_else(|| reply["value"]["data"]["draftId"].as_str())
                    .or_else(|| payload["emailId"].as_str())
                    .or_else(|| payload["draftId"].as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                mutations.push(DomainMutation::DraftChanged {
                    account_id: acct.to_owned(),
                    draft_id,
                    deleted: false,
                });
            }
        }
        "mail:send" => {
            if let Some(acct) = non_local_account(payload["accountId"].as_str())
                .or_else(|| non_local_account(reply["value"]["data"]["accountId"].as_str()))
            {
                let draft_id = payload["draftId"]
                    .as_str()
                    .or_else(|| payload["emailId"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(did) = draft_id {
                    mutations.push(DomainMutation::DraftChanged {
                        account_id: acct.to_owned(),
                        draft_id: did.to_owned(),
                        deleted: true,
                    });
                }
                if let Some(sent_id) = reply["value"]["data"]["emailId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    mutations.push(DomainMutation::MessagesUpserted {
                        account_id: acct.to_owned(),
                        folder: None,
                        message_ids: vec![sent_id.to_owned()],
                    });
                } else if draft_id.is_none() {
                    mutations.push(DomainMutation::FoldersChanged {
                        account_id: acct.to_owned(),
                    });
                }
            }
        }
        "mail:createProviderFolder"
        | "mail:renameProviderFolder"
        | "mail:deleteProviderFolder"
        | "mail:moveProviderFolder"
        | "mail:moveFolder"
        | "mail:snoozeThread"
        | "mail:unsnoozeThread" => {
            if let Some(acct) = non_local_account(payload["accountId"].as_str())
                .or_else(|| non_local_account(reply["value"]["data"]["accountId"].as_str()))
            {
                mutations.push(DomainMutation::FoldersChanged {
                    account_id: acct.to_owned(),
                });
            }
        }
        "mail:removeAccount" => {
            if let Some(acct) = non_local_account(payload["accountId"].as_str())
                .or_else(|| non_local_account(payload["id"].as_str()))
            {
                mutations.push(DomainMutation::FoldersChanged {
                    account_id: acct.to_owned(),
                });
            }
        }
        "mail:folderManagement" => {
            if !matches!(
                payload["action"].as_str(),
                Some("review" | "cancelReview" | "operations")
            ) {
                if let Some(acct) = non_local_account(payload["accountId"].as_str())
                    .or_else(|| non_local_account(reply["value"]["data"]["accountId"].as_str()))
                {
                    mutations.push(DomainMutation::FoldersChanged {
                        account_id: acct.to_owned(),
                    });
                }
            }
        }
        "mail:crossMailboxMove" | "mail:crossMailboxCopy" => {
            if !matches!(payload["action"].as_str(), Some("review" | "cancelReview")) {
                let mut seen: Vec<String> = Vec::new();
                for candidate in [
                    payload["sourceAccountId"].as_str(),
                    payload["targetAccountId"].as_str(),
                    payload["destAccountId"].as_str(),
                    payload["accountId"].as_str(),
                ] {
                    if let Some(acct) = non_local_account(candidate) {
                        if !seen.iter().any(|s| s == acct) {
                            seen.push(acct.to_owned());
                            mutations.push(DomainMutation::FoldersChanged {
                                account_id: acct.to_owned(),
                            });
                        }
                    }
                }
            }
        }
        "mail:transferToLocal" => {
            if reply["value"]["data"]["status"] == "moved" {
                for (account_id, message_ids) in collect_grouped_message_ids(payload, reply) {
                    mutations.push(DomainMutation::MessagesDeleted {
                        account_id,
                        message_ids,
                    });
                }
            }
        }
        "mail:scheduleSend" | "mail:cancelScheduled" | "mail:editScheduled"
        | "mail:restoreScheduled" => {
            if let Some(acct) = non_local_account(payload["accountId"].as_str())
                .or_else(|| non_local_account(reply["value"]["data"]["accountId"].as_str()))
            {
                let draft_id = reply["value"]["data"]["draftId"]
                    .as_str()
                    .or_else(|| reply["value"]["data"]["emailId"].as_str())
                    .or_else(|| payload["draftId"].as_str())
                    .or_else(|| payload["emailId"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(did) = draft_id {
                    mutations.push(DomainMutation::DraftChanged {
                        account_id: acct.to_owned(),
                        draft_id: did.to_owned(),
                        deleted: channel == "mail:scheduleSend",
                    });
                } else {
                    mutations.push(DomainMutation::FoldersChanged {
                        account_id: acct.to_owned(),
                    });
                }
            }
        }
        _ => {}
    }
    mutations
}

/// Emits post-commit [`DomainMutation`]s for a completed spoke write strictly
/// outside SQLite write locks.
pub(crate) fn emit_spoke_domain_mutations<E: PlatformEffects>(
    core: &LiveCore<E>,
    channel: &str,
    payload: &Value,
    reply: &Value,
) {
    for mutation in collect_spoke_domain_mutations(channel, payload, reply) {
        core.emit_post_commit_domain_mutation(mutation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_storage_core::{JournalPolicy, MailDbConfig, MailDbEngine, WritePriority};
    use rusqlite::params;

    static TEST_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn lock_delta_tests() -> std::sync::MutexGuard<'static, ()> {
        TEST_SERIAL_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn init_delta_test_schema(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY
            );
            CREATE TABLE mail_actions (
                message_id TEXT NOT NULL,
                generation INTEGER NOT NULL
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                subject TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT,
                from_display_name TEXT,
                date_iso TEXT NOT NULL DEFAULT '2026-12-28T00:00:00Z',
                unread INTEGER NOT NULL DEFAULT 0,
                has_body INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '',
                list_sort_ts INTEGER NOT NULL DEFAULT 0,
                to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]',
                bcc_json TEXT NOT NULL DEFAULT '[]',
                starred INTEGER NOT NULL DEFAULT 0,
                replied INTEGER NOT NULL DEFAULT 0,
                forwarded INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX idx_messages_account_folder_sort
                ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);
            CREATE INDEX messages_unread_counts
                ON messages(account_id, folder_path, list_sort_ts DESC, id DESC)
                WHERE unread = 1;",
        )
    }

    fn open_test_engine() -> (tempfile::TempDir, MailDbEngine) {
        let dir = tempfile::tempdir().expect("create tempdir");
        let cfg =
            MailDbConfig::new(dir.path(), "mail.db").with_policy(JournalPolicy::LiveDeleteFallback);
        let engine = MailDbEngine::open(cfg).expect("open MailDbEngine");
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                init_delta_test_schema(conn)?;
                Ok(())
            })
            .expect("seed schema");
        (dir, engine)
    }

    fn hydrate_via_engine(
        engine: &MailDbEngine,
        coalescer: &UiDeltaCoalescer,
        batch: &FlushedAccountDelta,
    ) -> Result<Option<Value>, morrow_storage_core::StorageError> {
        let engine_ptr = std::ptr::from_ref(engine) as usize;
        let live_gen_snapshot = coalescer.structural_gen(&batch.account_id);
        let batch_clone = batch.clone();
        engine.read(ReadLane::Pooled, None, move |conn| {
            let live_gen = |_account_id: &str| live_gen_snapshot;
            let ctx = DeltaHydrateContext {
                engine_ptr,
                live_structural_gen: &live_gen,
            };
            Ok(hydrate_delta_payload_with_context(
                conn,
                &batch_clone,
                Some(&ctx),
            )?)
        })
    }

    fn full_scan_via_engine(
        engine: &MailDbEngine,
        batch: &FlushedAccountDelta,
    ) -> Result<Option<Value>, morrow_storage_core::StorageError> {
        let batch_clone = batch.clone();
        engine.read(ReadLane::Pooled, None, move |conn| {
            Ok(hydrate_delta_payload_on_conn(conn, &batch_clone)?)
        })
    }

    #[test]
    fn w7_delta_message_cols_cache_hit_and_drop_table_schema_version_invalidation() {
        let _guard = lock_delta_tests();
        let (dir, engine) = open_test_engine();
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute("INSERT INTO accounts (id) VALUES ('w7-delta-acct-cache')", [])?;
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_path, unread, list_sort_ts)
                     VALUES ('m-1', 'w7-delta-acct-cache', 'INBOX', 1, 100)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        #[cfg(unix)]
        {
            let link_path = dir.path().join("mail-link.db");
            std::os::unix::fs::symlink(dir.path().join("mail.db"), &link_path).unwrap();
            assert!(
                delta_file_identity(link_path.to_str().unwrap()).is_none(),
                "symlink paths must bypass delta file-identity cache"
            );
        }

        // :memory: direct hydrate_delta_payload_on_conn must cleanly bypass cache.
        let mem = Connection::open_in_memory().unwrap();
        init_delta_test_schema(&mem).unwrap();
        mem.execute("INSERT INTO accounts (id) VALUES ('w7-delta-acct-mem')", [])
            .unwrap();
        mem.execute(
            "INSERT INTO messages (id, account_id, folder_path, unread, list_sort_ts)
             VALUES ('m-mem', 'w7-delta-acct-mem', 'INBOX', 1, 1)",
            [],
        )
        .unwrap();
        let mut mem_coalescer = UiDeltaCoalescer::default();
        mem_coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-mem".to_owned(),
            message_ids: vec!["m-mem".to_owned()],
        });
        let mem_batch = mem_coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let mem_before = read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-mem");
        let mem_out = hydrate_delta_payload_on_conn(&mem, &mem_batch)
            .unwrap()
            .unwrap();
        assert_eq!(mem_out["delta"]["folderCounts"]["INBOX"]["unread"], 1);
        assert_eq!(
            read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-mem"),
            mem_before + 1
        );

        let mut coalescer = UiDeltaCoalescer::default();
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-cache".to_owned(),
            message_ids: vec!["m-1".to_owned()],
        });
        let b1 = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let before_first = read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache");
        let p1 = hydrate_via_engine(&engine, &coalescer, &b1)
            .unwrap()
            .unwrap();
        assert_eq!(p1["delta"]["kind"], "patch");
        assert_eq!(
            read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache"),
            before_first + 1,
            "first hydration must inspect schema once"
        );

        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-cache".to_owned(),
            message_ids: vec!["m-1".to_owned()],
        });
        let b2 = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let before_second = read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache");
        let p2 = hydrate_via_engine(&engine, &coalescer, &b2)
            .unwrap()
            .unwrap();
        assert_eq!(p2["delta"]["folderCounts"], p1["delta"]["folderCounts"]);
        assert_eq!(
            read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache"),
            before_second,
            "steady schema_version must hit MessageCols cache with zero PRAGMA table_info re-runs"
        );

        // DROP TABLE messages advances PRAGMA main.schema_version, invalidating cache and propagating Err.
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("DROP TABLE messages;")?;
                Ok(())
            })
            .unwrap();
        coalescer.push(&DomainMutation::MessagesUpserted {
            account_id: "w7-delta-acct-cache".to_owned(),
            folder: Some("INBOX".to_owned()),
            message_ids: vec!["m-1".to_owned()],
        });
        let b3 = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let before_drop = read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache");
        let err = hydrate_via_engine(&engine, &coalescer, &b3);
        assert!(
            err.is_err(),
            "DROP TABLE messages must invalidate cache and propagate SQLite error: {err:?}"
        );
        assert_eq!(
            read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache"),
            before_drop + 1,
            "schema_version bump must miss MessageCols cache"
        );
        // Empty schema (has_messages == false) must never be inserted into cache.
        let before_retry = read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache");
        assert!(hydrate_via_engine(&engine, &coalescer, &b3).is_err());
        assert_eq!(
            read_test_counter(&TEST_MESSAGE_COLS_INSPECT_CALLS, "w7-delta-acct-cache"),
            before_retry + 1
        );
        let _ = dir;
    }

    #[test]
    fn w7_delta_pure_flags_changed_scoped_unread_refresh_matches_full_scan() {
        let _guard = lock_delta_tests();
        let (_dir, engine) = open_test_engine();
        let folders = ["INBOX", "Archive", "Work", "Sent", "Projects", "Alerts"];
        engine
            .write_raw(WritePriority::Foreground, move |conn| {
                conn.execute("INSERT INTO accounts (id) VALUES ('w7-delta-acct-flags')", [])?;
                for (fi, folder) in folders.iter().enumerate() {
                    for i in 0..4_i64 {
                        let id = format!("f{fi}-m{i}");
                        let unread = if i < 2 { 1 } else { 0 };
                        conn.execute(
                            "INSERT INTO messages (id, account_id, folder_path, unread, starred, list_sort_ts)
                             VALUES (?1, 'w7-delta-acct-flags', ?2, ?3, 0, ?4)",
                            params![id, folder, unread, (fi as i64) * 100 + i],
                        )?;
                    }
                }
                Ok(())
            })
            .unwrap();

        let mut coalescer = UiDeltaCoalescer::default();

        // Warm folder-counts cache with an initial flush.
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-flags".to_owned(),
            message_ids: vec!["f0-m0".to_owned()],
        });
        let warm = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let warm_payload = hydrate_via_engine(&engine, &coalescer, &warm)
            .unwrap()
            .unwrap();
        let warm_ref = full_scan_via_engine(&engine, &warm).unwrap().unwrap();
        assert_eq!(
            warm_payload["delta"]["folderCounts"],
            warm_ref["delta"]["folderCounts"]
        );

        // 1. Mark one INBOX message read -> scoped fast path must hit with 0 full scans.
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute(
                    "UPDATE messages SET unread = 0 WHERE account_id = 'w7-delta-acct-flags' AND id = 'f0-m0'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-flags".to_owned(),
            message_ids: vec!["f0-m0".to_owned()],
        });
        let b1 = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let hits_before = read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-flags");
        let scans_before = read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-flags");
        let p1 = hydrate_via_engine(&engine, &coalescer, &b1)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-flags"),
            hits_before + 1
        );
        assert_eq!(
            read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-flags"),
            scans_before
        );
        let ref1 = full_scan_via_engine(&engine, &b1).unwrap().unwrap();
        assert_eq!(p1["delta"]["folderCounts"], ref1["delta"]["folderCounts"]);
        assert_eq!(p1["delta"]["folderCounts"]["INBOX"]["unread"], 1);

        // 2. Clear all unread messages in Work (2 -> 0) and mark one Archive message read in a 2-folder batch.
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute(
                    "UPDATE messages SET unread = 0 WHERE account_id = 'w7-delta-acct-flags' AND id IN ('f2-m0', 'f2-m1', 'f1-m0')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-flags".to_owned(),
            message_ids: vec![
                "f2-m0".to_owned(),
                "f2-m1".to_owned(),
                "f1-m0".to_owned(),
            ],
        });
        let b2 = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let hits_before = read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-flags");
        let scans_before = read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-flags");
        let p2 = hydrate_via_engine(&engine, &coalescer, &b2)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-flags"),
            hits_before + 1
        );
        assert_eq!(
            read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-flags"),
            scans_before
        );
        let ref2 = full_scan_via_engine(&engine, &b2).unwrap().unwrap();
        assert_eq!(p2["delta"]["folderCounts"], ref2["delta"]["folderCounts"]);
        assert_eq!(p2["delta"]["folderCounts"]["Work"]["unread"], 0);
        assert_eq!(p2["delta"]["folderCounts"]["Archive"]["unread"], 1);

        // 3. Toggle Work back from 0 -> 1 unread.
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute(
                    "UPDATE messages SET unread = 1 WHERE account_id = 'w7-delta-acct-flags' AND id = 'f2-m0'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-flags".to_owned(),
            message_ids: vec!["f2-m0".to_owned()],
        });
        let b3 = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let p3 = hydrate_via_engine(&engine, &coalescer, &b3)
            .unwrap()
            .unwrap();
        let ref3 = full_scan_via_engine(&engine, &b3).unwrap().unwrap();
        assert_eq!(p3["delta"]["folderCounts"], ref3["delta"]["folderCounts"]);
        assert_eq!(p3["delta"]["folderCounts"]["Work"]["unread"], 1);

        // 4. Touch 5 distinct folders (> DELTA_MAX_SCOPED_UNREAD_FOLDERS) -> falls back to full scan with exact parity.
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-flags".to_owned(),
            message_ids: vec![
                "f0-m1".to_owned(),
                "f1-m1".to_owned(),
                "f2-m1".to_owned(),
                "f3-m0".to_owned(),
                "f4-m0".to_owned(),
            ],
        });
        let b4 = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let hits_before = read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-flags");
        let scans_before = read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-flags");
        let p4 = hydrate_via_engine(&engine, &coalescer, &b4)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-flags"),
            hits_before
        );
        assert_eq!(
            read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-flags"),
            scans_before + 1
        );
        let ref4 = full_scan_via_engine(&engine, &b4).unwrap().unwrap();
        assert_eq!(p4["delta"]["folderCounts"], ref4["delta"]["folderCounts"]);
    }

    #[test]
    fn w7_delta_structural_move_and_oob_insert_invalidate_cache_without_ghost_counts() {
        let _guard = lock_delta_tests();
        let (_dir, engine) = open_test_engine();
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute("INSERT INTO accounts (id) VALUES ('w7-delta-acct-struct')", [])?;
                for (id, folder, unread, ts) in [
                    ("m-1", "INBOX", 1_i64, 10_i64),
                    ("m-2", "INBOX", 1, 20),
                    ("m-3", "INBOX", 0, 30),
                    ("m-4", "Archive", 0, 40),
                    ("m-5", "Archive", 0, 50),
                ] {
                    conn.execute(
                        "INSERT INTO messages (id, account_id, folder_path, unread, list_sort_ts)
                         VALUES (?1, 'w7-delta-acct-struct', ?2, ?3, ?4)",
                        params![id, folder, unread, ts],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let mut coalescer = UiDeltaCoalescer::default();
        assert_eq!(coalescer.structural_gen("w7-delta-acct-struct"), 0);

        // Warm cache + confirm pure FlagsChanged hits fast path.
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-struct".to_owned(),
            message_ids: vec!["m-1".to_owned()],
        });
        let warm = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        let _ = hydrate_via_engine(&engine, &coalescer, &warm)
            .unwrap()
            .unwrap();
        assert_eq!(coalescer.structural_gen("w7-delta-acct-struct"), 0);

        // Case A: Cross-folder move (MessagesUpserted { folder: None }) moves unread m-1 INBOX -> Archive.
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute(
                    "UPDATE messages SET folder_path = 'Archive' WHERE account_id = 'w7-delta-acct-struct' AND id = 'm-1'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        coalescer.push(&DomainMutation::MessagesUpserted {
            account_id: "w7-delta-acct-struct".to_owned(),
            folder: None,
            message_ids: vec!["m-1".to_owned()],
        });
        assert_eq!(coalescer.structural_gen("w7-delta-acct-struct"), 1);
        let move_batch = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        assert_eq!(move_batch.structural_gen, 1);

        let scans_before = read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-struct");
        let move_payload = hydrate_via_engine(&engine, &coalescer, &move_batch)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-struct"),
            scans_before + 1,
            "MessagesUpserted must run full load_folder_counts"
        );
        let move_ref = full_scan_via_engine(&engine, &move_batch).unwrap().unwrap();
        assert_eq!(
            move_payload["delta"]["folderCounts"],
            move_ref["delta"]["folderCounts"]
        );
        // Zero +1 ghost count in source folder INBOX.
        assert_eq!(move_payload["delta"]["folderCounts"]["INBOX"]["total"], 2);
        assert_eq!(move_payload["delta"]["folderCounts"]["INBOX"]["unread"], 1);
        assert_eq!(move_payload["delta"]["folderCounts"]["Archive"]["total"], 3);
        assert_eq!(move_payload["delta"]["folderCounts"]["Archive"]["unread"], 1);

        // Case B: Out-of-band direct SQLite INSERT (without notifying coalescer) advances MAX(rowid).
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_path, unread, list_sort_ts)
                     VALUES ('m-oob', 'w7-delta-acct-struct', 'INBOX', 1, 60)",
                    [],
                )?;
                conn.execute(
                    "UPDATE messages SET starred = 1 WHERE account_id = 'w7-delta-acct-struct' AND id = 'm-2'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-struct".to_owned(),
            message_ids: vec!["m-2".to_owned()],
        });
        let oob_batch = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        assert_eq!(oob_batch.structural_gen, 1);
        let hits_before = read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-struct");
        let scans_before = read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-struct");
        let oob_payload = hydrate_via_engine(&engine, &coalescer, &oob_batch)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-struct"),
            hits_before,
            "MAX(rowid) advance must bypass scoped unread fast path"
        );
        assert_eq!(
            read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-struct"),
            scans_before + 1
        );
        let oob_ref = full_scan_via_engine(&engine, &oob_batch).unwrap().unwrap();
        assert_eq!(
            oob_payload["delta"]["folderCounts"],
            oob_ref["delta"]["folderCounts"]
        );
        assert_eq!(oob_payload["delta"]["folderCounts"]["INBOX"]["total"], 3);
        assert_eq!(oob_payload["delta"]["folderCounts"]["INBOX"]["unread"], 2);

        // Case C: Live structural_gen race guard (structural mutation queued after drain_due).
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-struct".to_owned(),
            message_ids: vec!["m-2".to_owned()],
        });
        let raced_batch = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        assert_eq!(raced_batch.structural_gen, 1);
        coalescer.push(&DomainMutation::MessagesDeleted {
            account_id: "w7-delta-acct-struct".to_owned(),
            message_ids: vec!["m-3".to_owned()],
        });
        assert_eq!(coalescer.structural_gen("w7-delta-acct-struct"), 2);
        let hits_before = read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-struct");
        let scans_before = read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-struct");
        let _ = hydrate_via_engine(&engine, &coalescer, &raced_batch)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_test_counter(&TEST_SCOPED_UNREAD_FAST_PATH_HITS, "w7-delta-acct-struct"),
            hits_before,
            "live structural_gen drift must reject scoped fast path"
        );
        assert_eq!(
            read_test_counter(&TEST_FULL_FOLDER_COUNTS_SCANS, "w7-delta-acct-struct"),
            scans_before + 1
        );

        // Case D: FlagsChanged overflow (> DELTA_MAX_FLAGS) triggers mark_invalidate and bumps structural_gen.
        let _ = coalescer.drain_due(Instant::now(), true);
        let gen_before_overflow = coalescer.structural_gen("w7-delta-acct-struct");
        let overflow_ids: Vec<String> = (0..=DELTA_MAX_FLAGS).map(|i| format!("ov-{i}")).collect();
        coalescer.push(&DomainMutation::FlagsChanged {
            account_id: "w7-delta-acct-struct".to_owned(),
            message_ids: overflow_ids,
        });
        assert_eq!(
            coalescer.structural_gen("w7-delta-acct-struct"),
            gen_before_overflow + 1
        );
        let ov_batch = coalescer.drain_due(Instant::now(), true).pop().unwrap();
        assert!(ov_batch.invalidate);
    }
}
