//! Track A (`P3-W2A-1`): 60ms `UiDeltaCoalescer` and post-commit delta push over the
//! existing `"mail:emailsUpdated"` EventBus channel (0 new IPC channels, strictly
//! post-commit and outside SQLite write locks).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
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
            pending: HashMap::new(),
        }
    }

    pub fn window(&self) -> Duration {
        self.window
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
        let entry = self
            .pending
            .entry(account_id.to_owned())
            .or_insert_with(|| PendingAccountDelta::new(now));
        match mutation {
            DomainMutation::MessagesUpserted { message_ids, .. } => {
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
            }
            DomainMutation::MessagesDeleted { message_ids, .. } => {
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
                entry.mark_invalidate();
            }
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
                out.push(FlushedAccountDelta {
                    account_id: acct,
                    seq,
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

struct MessageCols {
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

fn inspect_message_cols(conn: &Connection) -> rusqlite::Result<MessageCols> {
    let mut cols: HashSet<String> = HashSet::new();
    let mut stmt = conn.prepare("PRAGMA main.table_info(messages)")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for row in rows {
        cols.insert(row?);
    }
    let table_exists = |name: &str| -> rusqlite::Result<bool> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
                [name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    Ok(MessageCols {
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

fn load_folder_counts(conn: &Connection, account_id: &str) -> rusqlite::Result<Value> {
    let tx = conn.unchecked_transaction()?;
    let mut totals: HashMap<String, i64> = HashMap::new();
    {
        // Covering index scan on idx_messages_account_folder_sort(account_id, folder_path, ...).
        let mut stmt = tx.prepare_cached(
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
    let mut unreads: HashMap<String, i64> = HashMap::new();
    {
        // Covering index scan on partial index messages_unread_counts(account_id, folder_path, ...) WHERE unread = 1.
        let mut stmt = tx.prepare_cached(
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
    drop(tx);
    let mut counts = Map::new();
    for (folder_id, total) in totals {
        let unread = unreads.remove(&folder_id).unwrap_or(0);
        counts.insert(
            folder_id,
            json!({ "total": total.max(unread), "unread": unread }),
        );
    }
    for (folder_id, unread) in unreads {
        counts.insert(folder_id, json!({ "total": unread, "unread": unread }));
    }
    Ok(Value::Object(counts))
}

/// Hydrates a flushed delta strictly from record-head columns (`col < 20` + flags;
/// never reading `text_body`, `html_body`, `raw_headers`, or `attachments_json`).
/// Returns `Ok(None)` if the account has been deleted (preventing stale broadcasts
/// for removed accounts). Propagates SQLite errors as `Err` so callers fall back
/// to a safe `kind: "invalidate"` delta instead of fabricating `removedIds`.
pub(crate) fn hydrate_delta_payload_on_conn(
    conn: &Connection,
    batch: &FlushedAccountDelta,
) -> rusqlite::Result<Option<Value>> {
    let cols = inspect_message_cols(conn)?;
    if cols.has_accounts {
        let exists = conn
            .query_row(
                "SELECT 1 FROM main.accounts WHERE id = ?1 LIMIT 1",
                [batch.account_id.as_str()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Ok(None);
        }
    }

    let folder_counts = load_folder_counts(conn, &batch.account_id)?;
    if batch.invalidate
        || batch.upserted_ids.len() > DELTA_MAX_UPSERTED
        || batch.flag_ids.len() > DELTA_MAX_FLAGS
        || batch.removed_ids.len() > DELTA_MAX_REMOVED
    {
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
    let action_gens = load_action_gens(conn, cols.has_mail_actions, &all_ids)?;
    let max_action_gen = action_gens.values().copied().max().unwrap_or(0);

    let mut upserted_rows: Vec<Value> = Vec::new();
    let mut removed_ids: Vec<String> = batch.removed_ids.clone();
    if !batch.upserted_ids.is_empty() {
        let placeholders = (2..=(batch.upserted_ids.len() + 1))
            .map(|idx| format!("?{idx}"))
            .collect::<Vec<_>>()
            .join(", ");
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
        let mut found_upserts: HashSet<String> = HashSet::new();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |row| {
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
        })?;
        for row in rows {
            let (id, item) = row?;
            found_upserts.insert(id);
            upserted_rows.push(item);
        }
        // If an upserted ID was deleted before hydration, surface it in removedIds.
        for id in &batch.upserted_ids {
            if !found_upserts.contains(id) && !removed_ids.contains(id) {
                removed_ids.push(id.clone());
            }
        }
    }

    let mut flag_rows: Vec<Value> = Vec::new();
    if !batch.flag_ids.is_empty() {
        let placeholders = (2..=(batch.flag_ids.len() + 1))
            .map(|idx| format!("?{idx}"))
            .collect::<Vec<_>>()
            .join(", ");
        let starred_expr = if cols.has_starred { "starred" } else { "0" };
        let replied_expr = if cols.has_replied { "replied" } else { "0" };
        let forwarded_expr = if cols.has_forwarded { "forwarded" } else { "0" };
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
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |row| {
            let id: String = row.get(0)?;
            let acct: String = row.get(1)?;
            let folder_id: String = row.get(2)?;
            let unread = row.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0;
            let is_starred = row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0;
            let replied = row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0;
            let forwarded = row.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0;
            let action_gen = action_gens.get(&id).copied().unwrap_or(0);
            Ok(json!({
                "id": id,
                "accountId": acct,
                "folderId": folder_id,
                "unread": unread,
                "isRead": !unread,
                "isStarred": is_starred,
                "replied": replied,
                "forwarded": forwarded,
                "actionGen": action_gen,
            }))
        })?;
        for row in rows {
            flag_rows.push(row?);
        }
    }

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
        let batch_clone = batch.clone();
        match engine.read(ReadLane::Pooled, None, move |conn| {
            Ok(hydrate_delta_payload_on_conn(conn, &batch_clone)?)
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
