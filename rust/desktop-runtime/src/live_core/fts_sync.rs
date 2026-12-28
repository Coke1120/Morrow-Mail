use std::{
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use morrow_sqlite_fts::index_terms_with_cjk_substrings;
use morrow_storage_core::WritePriority;
use morrow_updater_policy::quiescence;
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;

use super::{db, LiveCore, PlatformEffects};

pub const CATCH_UP_BATCH_LIMIT: usize = 64;
pub const CATCH_UP_SLICE_BUDGET: Duration = Duration::from_millis(8);
pub const MAX_FTS_BODY_CHARS: usize = 200_000;
const MAX_FTS_HEADER_CHARS: usize = 16_384;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CatchUpReport {
    pub indexed: usize,
    pub pruned: usize,
    pub remaining: bool,
}

pub(crate) fn should_sync_after_spoke(channel: &str) -> bool {
    matches!(
        channel,
        "mail:listFromNetwork"
            | "mail:upsertDraft"
            | "mail:dsnRedraft"
            | "mail:send"
            | "mail:editScheduled"
            | "mail:removeAccount"
            | "mail:archive"
            | "mail:archiveBatch"
            | "mail:threadArchive"
            | "mail:delete"
            | "mail:deleteBatch"
            | "mail:threadTrash"
            | "mail:modifyMessageLabels"
            | "mail:moveToFolder"
            | "mail:moveProviderMessage"
            | "mail:crossMailboxMove"
            | "mail:crossMailboxCopy"
            | "mail:folderManagement"
            | "mail:deleteProviderFolder"
            | "mail:undoRemoval"
            | "mail:transferToLocal"
    )
}

pub(crate) fn spoke_may_mutate_fts_content(channel: &str, payload: &Value) -> bool {
    if !should_sync_after_spoke(channel) {
        return false;
    }
    if matches!(
        channel,
        "mail:archive" | "mail:archiveBatch" | "mail:threadArchive" | "mail:moveToFolder"
    ) {
        return false;
    }
    if matches!(
        channel,
        "mail:folderManagement" | "mail:crossMailboxMove" | "mail:crossMailboxCopy"
    ) && matches!(payload["action"].as_str(), Some("review" | "cancelReview"))
    {
        return false;
    }
    true
}

pub(super) fn content_ids_for_spoke(channel: &str, payload: &Value, reply: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    match channel {
        "mail:listFromNetwork" => {
            if let Some(emails) = reply["value"]["data"]["emails"].as_array() {
                for item in emails {
                    if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) {
                        if !ids.iter().any(|existing| existing == id) {
                            ids.push(id.to_owned());
                        }
                    }
                }
            }
        }
        "mail:upsertDraft" => {
            for candidate in [
                reply["value"]["data"]["emailId"].as_str(),
                reply["value"]["data"]["draftId"].as_str(),
                payload["emailId"].as_str(),
            ] {
                if let Some(id) = candidate.filter(|s| !s.is_empty()) {
                    if !ids.iter().any(|existing| existing == id) {
                        ids.push(id.to_owned());
                    }
                }
            }
        }
        "mail:dsnRedraft" => {
            if let Some(id) = reply["value"]["data"]["draftId"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                ids.push(id.to_owned());
            }
        }
        "mail:send" => {
            for candidate in [
                reply["value"]["data"]["emailId"].as_str(),
                payload["draftId"].as_str(),
                payload["emailId"].as_str(),
            ] {
                if let Some(id) = candidate.filter(|s| !s.is_empty()) {
                    if !ids.iter().any(|existing| existing == id) {
                        ids.push(id.to_owned());
                    }
                }
            }
        }
        _ => {}
    }
    ids
}

fn mark_catch_up_pending<E: PlatformEffects>(core: &LiveCore<E>) {
    core.fts_resync_needed.store(true, Ordering::SeqCst);
    core.fts_catch_up_clean.store(false, Ordering::SeqCst);
    core.notify_bg_sync_wake();
}

pub(crate) fn drain_resync_flag<E: PlatformEffects>(
    core: &LiveCore<E>,
    conn: &mut Connection,
) -> bool {
    let mut remaining = false;
    while core.fts_resync_needed.swap(false, Ordering::SeqCst) || !core.fts_dirty_ids_empty() {
        let dirty_ids = core.take_fts_dirty_ids();
        if !dirty_ids.is_empty() && sync_dirty_ids_on_conn(conn, &dirty_ids).is_err() {
            core.mark_fts_dirty_ids(&dirty_ids);
            return true;
        }
        match catch_up_slice_on_conn(conn, CATCH_UP_BATCH_LIMIT, CATCH_UP_SLICE_BUDGET) {
            Ok(report) => {
                remaining = report.remaining;
                let clean = !report.remaining && core.fts_dirty_ids_empty();
                core.fts_catch_up_clean.store(clean, Ordering::SeqCst);
            }
            Err(_) => {
                core.fts_catch_up_clean.store(false, Ordering::SeqCst);
                return true;
            }
        }
    }
    remaining
}

fn apply_catch_up_slice_status<E: PlatformEffects>(
    core: &LiveCore<E>,
    conn: &mut Connection,
) -> bool {
    match catch_up_slice_on_conn(conn, CATCH_UP_BATCH_LIMIT, CATCH_UP_SLICE_BUDGET) {
        Ok(report) => {
            let clean = !report.remaining && core.fts_dirty_ids_empty();
            core.fts_catch_up_clean.store(clean, Ordering::SeqCst);
            report.remaining
        }
        Err(_) => {
            core.fts_catch_up_clean.store(false, Ordering::SeqCst);
            true
        }
    }
}

pub(crate) fn sync_after_write<E: PlatformEffects>(
    core: &LiveCore<E>,
    channel: &str,
    payload: &Value,
    reply: &Value,
) {
    if !should_sync_after_spoke(channel) {
        return;
    }
    if reply["value"]["success"] != true {
        if channel == "mail:listFromNetwork"
            && core.with_state(|state| quiescence::admit(state.updater.gate_closed(), false).is_ok())
        {
            mark_catch_up_pending(core);
        }
        return;
    }
    if channel == "mail:transferToLocal" && reply["value"]["data"]["status"] != "moved" {
        return;
    }
    if matches!(
        channel,
        "mail:folderManagement" | "mail:crossMailboxMove" | "mail:crossMailboxCopy"
    ) && matches!(payload["action"].as_str(), Some("review" | "cancelReview"))
    {
        return;
    }
    if core.with_state(|state| quiescence::admit(state.updater.gate_closed(), false).is_err()) {
        return;
    }
    match channel {
        "mail:delete" | "mail:deleteBatch" | "mail:threadTrash" => {
            if is_permanent_delete(channel, payload, reply) {
                let mut ids = Vec::new();
                collect_payload_ids(payload, &mut ids);
                collect_reply_message_ids(reply, &mut ids);
                if !ids.is_empty() {
                    core.mark_fts_dirty_ids(&ids);
                } else {
                    mark_catch_up_pending(core);
                }
            }
            return;
        }
        "mail:undoRemoval" => {
            let mut ids = Vec::new();
            collect_payload_ids(payload, &mut ids);
            collect_reply_message_ids(reply, &mut ids);
            if !ids.is_empty() {
                core.mark_fts_dirty_ids(&ids);
            } else {
                mark_catch_up_pending(core);
            }
            return;
        }
        "mail:archive" | "mail:archiveBatch" | "mail:threadArchive" | "mail:moveToFolder" => {
            // In-place folder_path moves keep the messages row intact and FTS does
            // not index folder_path. Skip synchronous FTS DB open / fsync; preserve
            // synthetic-mode contention signal when the FTS gate is held.
            if !core.live_sqlite && core.fts_sync_gate.try_lock().is_err() {
                mark_catch_up_pending(core);
            }
            return;
        }
        "mail:upsertDraft" if core.live_sqlite => {
            // Defer draft FTS indexing off the autosave critical path in live_sqlite
            // mode to avoid a second RW connection open and second fsync per save;
            // searchLocal merges/flushes dirty_fts_ids on demand.
            let content_ids = content_ids_for_spoke(channel, payload, reply);
            if !content_ids.is_empty() {
                core.mark_fts_dirty_ids(&content_ids);
            } else {
                mark_catch_up_pending(core);
            }
            return;
        }
        _ => {}
    }
    let content_ids = content_ids_for_spoke(channel, payload, reply);
    let mark_deferred = || {
        if !content_ids.is_empty() {
            core.mark_fts_dirty_ids(&content_ids);
        } else {
            mark_catch_up_pending(core);
        }
    };
fn sync_after_write_on_conn<E: PlatformEffects>(
    core: &LiveCore<E>,
    conn: &mut Connection,
    channel: &str,
    payload: &Value,
    content_ids: &[String],
) -> Option<bool> {
    if !has_fts_tables(conn) {
        return None;
    }

    let mut slice_remaining = false;
    match channel {
        "mail:listFromNetwork" => {
            if !content_ids.is_empty() && index_message_ids(conn, content_ids).is_err() {
                core.mark_fts_dirty_ids(content_ids);
            }
            slice_remaining = apply_catch_up_slice_status(core, conn);
        }
        "mail:upsertDraft" | "mail:dsnRedraft" => {
            if !content_ids.is_empty() && index_message_ids(conn, content_ids).is_err() {
                core.mark_fts_dirty_ids(content_ids);
            }
        }
        "mail:send" => {
            let mut deleted_candidates = Vec::new();
            for key in ["draftId", "emailId"] {
                if let Some(id) = payload[key].as_str().filter(|s| !s.is_empty()) {
                    deleted_candidates.push(id.to_owned());
                }
            }
            if !deleted_candidates.is_empty()
                && prune_missing_ids(conn, &deleted_candidates).is_err()
            {
                core.mark_fts_dirty_ids(&deleted_candidates);
                slice_remaining = true;
                core.fts_catch_up_clean.store(false, Ordering::SeqCst);
            }
            if !content_ids.is_empty() && index_message_ids(conn, content_ids).is_err() {
                core.mark_fts_dirty_ids(content_ids);
            }
        }
        "mail:removeAccount" => {
            let removed_account = payload["accountId"]
                .as_str()
                .or_else(|| payload["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if prune_all_orphan_fts_rows(conn, removed_account).is_err() {
                slice_remaining = true;
                core.fts_catch_up_clean.store(false, Ordering::SeqCst);
            }
            slice_remaining |= apply_catch_up_slice_status(core, conn);
        }
        "mail:archive"
        | "mail:archiveBatch"
        | "mail:threadArchive"
        | "mail:delete"
        | "mail:deleteBatch"
        | "mail:threadTrash"
        | "mail:modifyMessageLabels"
        | "mail:moveToFolder"
        | "mail:moveProviderMessage"
        | "mail:crossMailboxMove"
        | "mail:crossMailboxCopy"
        | "mail:folderManagement"
        | "mail:deleteProviderFolder"
        | "mail:editScheduled"
        | "mail:undoRemoval"
        | "mail:transferToLocal" => {
            let mut ids = Vec::new();
            collect_payload_ids(payload, &mut ids);
            if !ids.is_empty() {
                let _ = prune_missing_ids(conn, &ids);
            }
            slice_remaining = apply_catch_up_slice_status(core, conn);
        }
        _ => {}
    }

    if core.has_pending_fts_resync() {
        slice_remaining = drain_resync_flag(core, conn);
    }
    Some(slice_remaining)
}

    let Ok(gate) = core.fts_sync_gate.try_lock() else {
        mark_deferred();
        return;
    };
    let mut slice_remaining = if let Some(engine) = core.mail_db_engine() {
        let core_bg = core.clone_without_scheduler();
        let channel_owned = channel.to_owned();
        let payload_owned = payload.clone();
        let content_ids_owned = content_ids.clone();
        match engine.write_raw(WritePriority::Background, move |conn| {
            Ok(sync_after_write_on_conn(
                &core_bg,
                conn,
                &channel_owned,
                &payload_owned,
                &content_ids_owned,
            ))
        }) {
            Ok(Some(rem)) => rem,
            Ok(None) => return,
            Err(_) => {
                mark_deferred();
                return;
            }
        }
    } else if core.live_sqlite {
        mark_deferred();
        return;
    } else {
        let mut conn = match open_mail_db_rw_for_fts_core(core, true) {
            Ok(Some(conn)) => conn,
            Ok(None) | Err(_) => {
                mark_deferred();
                return;
            }
        };
        let Some(rem) = sync_after_write_on_conn(core, &mut conn, channel, payload, &content_ids)
        else {
            return;
        };
        drop(conn);
        rem
    };
    drop(gate);
    if core.has_pending_fts_resync() {
        if let Ok(_gate2) = core.fts_sync_gate.try_lock() {
            if core.has_pending_fts_resync() {
                if let Some(engine) = core.mail_db_engine() {
                    let core_bg = core.clone_without_scheduler();
                    match engine.write_raw(WritePriority::Background, move |conn2| {
                        if has_fts_tables(conn2) {
                            Ok(Some(drain_resync_flag(&core_bg, conn2)))
                        } else {
                            Ok(None)
                        }
                    }) {
                        Ok(Some(rem)) => slice_remaining = rem,
                        Ok(None) => {}
                        Err(_) => slice_remaining = true,
                    }
                } else if core.live_sqlite {
                    slice_remaining = true;
                } else {
                    match open_mail_db_rw_for_fts_core(core, true) {
                        Ok(Some(mut conn2)) if has_fts_tables(&conn2) => {
                            slice_remaining = drain_resync_flag(core, &mut conn2);
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => {
                            slice_remaining = true;
                        }
                    }
                }
            }
        }
    }
    if slice_remaining {
        mark_catch_up_pending(core);
    } else if core.has_pending_fts_resync() {
        core.notify_bg_sync_wake();
    }
}

pub(crate) fn catch_up_slice_on_core<E: PlatformEffects>(
    core: &LiveCore<E>,
    max_messages: usize,
    budget: Duration,
    dirty_ids: &[String],
) -> Result<(CatchUpReport, bool), Value> {
    if let Some(engine) = core.mail_db_engine() {
        let dirty_owned = dirty_ids.to_vec();
        return engine
            .write_raw(WritePriority::Background, move |conn| {
                if !has_fts_tables(conn) {
                    return Ok((CatchUpReport::default(), true));
                }
                let (dirty_indexed, dirty_pruned) = if dirty_owned.is_empty() {
                    (0, 0)
                } else {
                    sync_dirty_ids_on_conn(conn, &dirty_owned)?
                };
                let mut report = catch_up_slice_on_conn(conn, max_messages, budget)?;
                report.indexed = report.indexed.saturating_add(dirty_indexed);
                report.pruned = report.pruned.saturating_add(dirty_pruned);
                Ok((report, true))
            })
            .map_err(|_| super::error_envelope("mail_db", "Cooperative FTS catch-up failed."));
    }
    if core.live_sqlite {
        let db_exists = core.directory.join(super::MAIL_DB).exists();
        return Ok((
            CatchUpReport {
                indexed: 0,
                pruned: 0,
                remaining: db_exists,
            },
            false,
        ));
    }
    core.with_effects(|effects| {
        catch_up_slice_for_core(
            effects,
            &core.directory,
            max_messages,
            budget,
            core.sidecar_mode,
            dirty_ids,
        )
    })
}

pub(crate) fn catch_up_slice_for_core(
    effects: &dyn PlatformEffects,
    directory: &Path,
    max_messages: usize,
    budget: Duration,
    mode: db::SidecarMode,
    dirty_ids: &[String],
) -> Result<(CatchUpReport, bool), Value> {
    let Some(mut conn) = open_mail_db_rw_for_fts(effects, directory, mode, false)? else {
        let db_exists = directory.join(super::MAIL_DB).exists();
        return Ok((
            CatchUpReport {
                indexed: 0,
                pruned: 0,
                remaining: db_exists,
            },
            false,
        ));
    };
    if !has_fts_tables(&conn) {
        return Ok((CatchUpReport::default(), true));
    }
    let (dirty_indexed, dirty_pruned) = if dirty_ids.is_empty() {
        (0, 0)
    } else {
        sync_dirty_ids_on_conn(&mut conn, dirty_ids)
            .map_err(|_| super::error_envelope("mail_db", "Cooperative FTS catch-up failed."))?
    };
    let mut report = catch_up_slice_on_conn(&mut conn, max_messages, budget)
        .map_err(|_| super::error_envelope("mail_db", "Cooperative FTS catch-up failed."))?;
    report.indexed = report.indexed.saturating_add(dirty_indexed);
    report.pruned = report.pruned.saturating_add(dirty_pruned);
    Ok((report, true))
}

pub fn catch_up_slice_with_dirty_mode(
    effects: &dyn PlatformEffects,
    directory: &Path,
    max_messages: usize,
    budget: Duration,
    mode: db::SidecarMode,
    dirty_ids: &[String],
) -> Result<CatchUpReport, Value> {
    Ok(catch_up_slice_for_core(effects, directory, max_messages, budget, mode, dirty_ids)?.0)
}

#[allow(dead_code)]
pub fn catch_up_slice(
    effects: &dyn PlatformEffects,
    directory: &Path,
    max_messages: usize,
    budget: Duration,
) -> Result<CatchUpReport, Value> {
    catch_up_slice_with_dirty_mode(
        effects,
        directory,
        max_messages,
        budget,
        db::SidecarMode::StrictSynthetic,
        &[],
    )
}

#[allow(dead_code)]
pub fn catch_up_slice_with_mode(
    effects: &dyn PlatformEffects,
    directory: &Path,
    max_messages: usize,
    budget: Duration,
    mode: db::SidecarMode,
) -> Result<CatchUpReport, Value> {
    catch_up_slice_with_dirty_mode(effects, directory, max_messages, budget, mode, &[])
}

fn is_permanent_delete(channel: &str, payload: &Value, reply: &Value) -> bool {
    if payload.get("permanent").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if channel == "mail:deleteBatch"
        && payload.get("moveToTrashOnly").and_then(Value::as_bool) != Some(true)
        && payload
            .get("folderWellKnownName")
            .and_then(Value::as_str)
            .is_some_and(|w| matches!(w.to_ascii_lowercase().as_str(), "deleteditems" | "trash"))
    {
        return true;
    }
    for key in ["pending", "outcomes"] {
        if let Some(arr) = reply["value"]["data"][key].as_array() {
            if arr.iter().any(|item| {
                item.get("permanent").and_then(Value::as_bool) == Some(true)
                    || item
                        .get("intent")
                        .and_then(|intent| intent.get("permanent"))
                        .and_then(Value::as_bool)
                        == Some(true)
            }) {
                return true;
            }
        }
    }
    false
}

fn push_unique_id(out: &mut Vec<String>, id: &str) {
    if !id.is_empty() && !out.iter().any(|existing| existing == id) {
        out.push(id.to_owned());
    }
}

fn collect_payload_ids(payload: &Value, out: &mut Vec<String>) {
    if let Some(id) = payload["emailId"].as_str() {
        push_unique_id(out, id);
    }
    for key in ["emailIds", "ids"] {
        if let Some(arr) = payload[key].as_array() {
            for item in arr {
                if let Some(id) = item.as_str() {
                    push_unique_id(out, id);
                }
            }
        }
    }
    if let Some(arr) = payload["items"].as_array() {
        for item in arr {
            if let Some(id) = item["emailId"].as_str() {
                push_unique_id(out, id);
            }
        }
    }
}

fn collect_reply_message_ids(reply: &Value, out: &mut Vec<String>) {
    for key in ["pending", "outcomes"] {
        if let Some(arr) = reply["value"]["data"][key].as_array() {
            for item in arr {
                for field in ["id", "emailId", "messageId"] {
                    if let Some(id) = item[field].as_str() {
                        push_unique_id(out, id);
                    }
                }
            }
        }
    }
}

fn open_mail_db_rw_for_fts(
    effects: &dyn PlatformEffects,
    directory: &Path,
    mode: db::SidecarMode,
    active_writer: bool,
) -> Result<Option<Connection>, Value> {
    db::open_mail_db_rw_with_mode(effects, directory, mode, active_writer, true)
}

fn open_mail_db_rw_for_fts_core<E: PlatformEffects>(
    core: &LiveCore<E>,
    active_writer: bool,
) -> Result<Option<Connection>, Value> {
    let open_file = |dir: &Path, name: &str| {
        core.with_effects(|effects| effects.open_regular_profile_file(dir, name))
    };
    db::open_mail_db_rw_with_mode_and_opener(
        &open_file,
        &core.directory,
        core.sidecar_mode,
        active_writer,
        true,
    )
}

const FTS_PENDING_TRIGGER_INSERT: &str = "fts_pending_messages_insert";
const FTS_PENDING_TRIGGER_UPDATE: &str = "fts_pending_messages_update";
const FTS_PENDING_TRIGGER_DELETE: &str = "fts_pending_messages_delete";

fn has_fts_tables(conn: &Connection) -> bool {
    let has_table = |name: &str| -> bool {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list(?1) WHERE schema = 'main' AND type = 'table')",
            [name],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    };
    has_table("message_fts") && has_table("message_fts_doc")
}

fn has_fts_pending_queue_table(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list('fts_pending_queue') WHERE schema = 'main' AND type = 'table')",
        [],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

#[allow(dead_code)]
pub(crate) fn reset_fts_pending_state(conn: &Connection) -> rusqlite::Result<()> {
    let has_state: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('fts_pending_state') WHERE schema = 'main' AND type = 'table')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if has_state {
        conn.execute(
            "INSERT OR REPLACE INTO main.fts_pending_state (id, seeded) VALUES (1, 0)",
            [],
        )?;
    }
    Ok(())
}

struct MessageSourceColumns {
    has_id: bool,
    has_subject: bool,
    has_from_addr: bool,
    has_from_address: bool,
    has_from_display_name: bool,
    has_snippet: bool,
    has_text_body: bool,
    has_html_body: bool,
}

impl MessageSourceColumns {
    fn detect(conn: &Connection) -> Self {
        let mut cols = Self {
            has_id: false,
            has_subject: false,
            has_from_addr: false,
            has_from_address: false,
            has_from_display_name: false,
            has_snippet: false,
            has_text_body: false,
            has_html_body: false,
        };
        let Ok(mut stmt) = conn.prepare_cached("PRAGMA table_info(messages)") else {
            return cols;
        };
        let Ok(mut rows) = stmt.query([]) else {
            return cols;
        };
        while let Ok(Some(row)) = rows.next() {
            if let Ok(name) = row.get_ref(1).and_then(|v| Ok(v.as_str()?)) {
                match name {
                    "id" => cols.has_id = true,
                    "subject" => cols.has_subject = true,
                    "from_addr" => cols.has_from_addr = true,
                    "from_address" => cols.has_from_address = true,
                    "from_display_name" => cols.has_from_display_name = true,
                    "snippet" => cols.has_snippet = true,
                    "text_body" => cols.has_text_body = true,
                    "html_body" => cols.has_html_body = true,
                    _ => {}
                }
            }
        }
        cols
    }

    fn update_of_clause(&self) -> Option<String> {
        if !self.has_id {
            return None;
        }
        let mut cols = Vec::with_capacity(8);
        cols.push("id");
        if self.has_subject {
            cols.push("subject");
        }
        if self.has_from_addr {
            cols.push("from_addr");
        }
        if self.has_from_address {
            cols.push("from_address");
        }
        if self.has_from_display_name {
            cols.push("from_display_name");
        }
        if self.has_snippet {
            cols.push("snippet");
        }
        if self.has_text_body {
            cols.push("text_body");
        }
        if self.has_html_body {
            cols.push("html_body");
        }
        Some(format!("AFTER UPDATE OF {} ON messages", cols.join(", ")))
    }

    fn select_sql(&self) -> String {
        let subject = if self.has_subject {
            "subject"
        } else {
            "NULL AS subject"
        };
        let from_addr = if self.has_from_addr {
            "from_addr"
        } else {
            "NULL AS from_addr"
        };
        let from_address = if self.has_from_address {
            "from_address"
        } else {
            "NULL AS from_address"
        };
        let from_display_name = if self.has_from_display_name {
            "from_display_name"
        } else {
            "NULL AS from_display_name"
        };
        let snippet = if self.has_snippet {
            "snippet"
        } else {
            "NULL AS snippet"
        };
        let text_body = if self.has_text_body {
            "text_body"
        } else {
            "NULL AS text_body"
        };
        let html_body = if self.has_html_body {
            "html_body"
        } else {
            "NULL AS html_body"
        };
        format!(
            "SELECT {subject}, {from_addr}, {from_address}, {from_display_name}, {snippet}, {text_body}, {html_body}
             FROM main.messages WHERE id COLLATE BINARY = ?1"
        )
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => text[..byte_idx].to_owned(),
        None => text.to_owned(),
    }
}

pub(crate) fn strip_html_to_text(html: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(html.len().min(4096));
    let mut in_tag = false;
    let mut tag_name = String::new();
    let mut collecting_tag_name = false;
    let mut skip_depth: usize = 0;
    let mut last_space = true;
    let mut char_count: usize = 0;

    let push_space = |out: &mut String, last_space: &mut bool, char_count: &mut usize| {
        if !*last_space && *char_count < max_chars {
            out.push(' ');
            *char_count += 1;
            *last_space = true;
        }
    };

    let mut i = 0;
    while let Some(ch) = html[i..].chars().next() {
        let step = ch.len_utf8();
        if in_tag {
            if ch == '>' {
                let lower = tag_name.to_ascii_lowercase();
                if lower == "script" || lower == "style" || lower == "head" {
                    skip_depth = skip_depth.saturating_add(1);
                } else if lower == "/script" || lower == "/style" || lower == "/head" {
                    skip_depth = skip_depth.saturating_sub(1);
                }
                in_tag = false;
                collecting_tag_name = false;
                tag_name.clear();
                push_space(&mut out, &mut last_space, &mut char_count);
                if char_count >= max_chars {
                    break;
                }
            } else if collecting_tag_name {
                if ch.is_ascii_whitespace() {
                    collecting_tag_name = false;
                } else if tag_name.len() < 16 {
                    tag_name.push(ch);
                }
            }
            i += step;
            continue;
        }
        if ch == '<' {
            in_tag = true;
            collecting_tag_name = true;
            tag_name.clear();
            i += step;
            continue;
        }
        if skip_depth > 0 {
            i += step;
            continue;
        }
        if ch == '&' {
            if let Some((entity_bytes, decoded)) = decode_common_entity(&html[i..]) {
                if decoded == ' ' {
                    push_space(&mut out, &mut last_space, &mut char_count);
                } else {
                    if char_count >= max_chars {
                        break;
                    }
                    out.push(decoded);
                    char_count += 1;
                    last_space = false;
                }
                i += entity_bytes;
                if char_count >= max_chars {
                    break;
                }
                continue;
            }
        }
        if ch.is_whitespace() {
            push_space(&mut out, &mut last_space, &mut char_count);
            if char_count >= max_chars {
                break;
            }
        } else {
            if char_count >= max_chars {
                break;
            }
            out.push(ch);
            char_count += 1;
            last_space = false;
            if char_count >= max_chars {
                break;
            }
        }
        i += step;
    }
    out.trim().to_owned()
}

fn decode_common_entity(rest: &str) -> Option<(usize, char)> {
    for (pat, ch) in [
        ("&nbsp;", ' '),
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&#39;", '\''),
        ("&apos;", '\''),
    ] {
        if rest.starts_with(pat) {
            return Some((pat.len(), ch));
        }
    }
    None
}

fn build_fts_fields(
    subject: String,
    from_addr: String,
    from_address: Option<String>,
    from_display_name: Option<String>,
    snippet: Option<String>,
    text_body: Option<String>,
    html_body: Option<String>,
) -> (String, String, String) {
    let subj = truncate_chars(&subject, MAX_FTS_HEADER_CHARS);
    let preview = db::sender_preview(from_addr.clone(), from_address, from_display_name);
    let sender = if !from_addr.is_empty() && !preview.contains(&from_addr) {
        truncate_chars(&format!("{preview} {from_addr}"), MAX_FTS_HEADER_CHARS)
    } else {
        truncate_chars(&preview, MAX_FTS_HEADER_CHARS)
    };
    let body = if let Some(text) = text_body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        truncate_chars(text, MAX_FTS_BODY_CHARS)
    } else if let Some(html) = html_body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        strip_html_to_text(html, MAX_FTS_BODY_CHARS)
    } else if let Some(snip) = snippet.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        truncate_chars(snip, MAX_FTS_BODY_CHARS)
    } else {
        String::new()
    };
    (subj, sender, body)
}

struct FtsMessageSource {
    subject: String,
    from_addr: String,
    from_address: Option<String>,
    from_display_name: Option<String>,
    snippet: Option<String>,
    text_body: Option<String>,
    html_body: Option<String>,
}

fn upsert_one_message_fts(
    tx: &rusqlite::Transaction<'_>,
    select_sql: &str,
    message_id: &str,
    has_pending_queue: bool,
) -> rusqlite::Result<bool> {
    let row = {
        let mut stmt = tx.prepare_cached(select_sql)?;
        let mut rows = stmt.query([message_id])?;
        if let Some(r) = rows.next()? {
            Some(FtsMessageSource {
                subject: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                from_addr: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                from_address: r.get(2)?,
                from_display_name: r.get(3)?,
                snippet: r.get(4)?,
                text_body: r.get(5)?,
                html_body: r.get(6)?,
            })
        } else {
            None
        }
    };
    let Some(src) = row else {
        return Ok(false);
    };

    let (subj, sender, body) = build_fts_fields(
        src.subject,
        src.from_addr,
        src.from_address,
        src.from_display_name,
        src.snippet,
        src.text_body,
        src.html_body,
    );

    tx.prepare_cached("DELETE FROM main.message_fts WHERE message_id = ?1")?
        .execute([message_id])?;
    tx.prepare_cached(
        "INSERT OR REPLACE INTO main.message_fts_doc (message_id, subject, sender, body)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![message_id, subj, sender, body])?;

    let mut ins = tx.prepare_cached(
        "INSERT OR IGNORE INTO main.message_fts (term, message_id, field) VALUES (?1, ?2, ?3)",
    )?;
    for (field, content) in [("subject", &subj), ("sender", &sender), ("body", &body)] {
        if content.is_empty() {
            continue;
        }
        for term in index_terms_with_cjk_substrings(content) {
            ins.execute(params![term, message_id, field])?;
        }
    }
    if has_pending_queue {
        tx.prepare_cached("DELETE FROM main.fts_pending_queue WHERE message_id = ?1")?
            .execute([message_id])?;
    }
    Ok(true)
}

pub(crate) fn index_restored_messages<E: PlatformEffects>(core: &LiveCore<E>, ids: &[String]) {
    if ids.is_empty()
        || core.with_state(|state| quiescence::admit(state.updater.gate_closed(), false).is_err())
    {
        return;
    }
    let Ok(_gate) = core.fts_sync_gate.try_lock() else {
        core.mark_fts_dirty_ids(ids);
        return;
    };
    if let Some(engine) = core.mail_db_engine() {
        let core_bg = core.clone_without_scheduler();
        let ids_owned = ids.to_vec();
        let res = engine.write_raw(WritePriority::Background, move |conn| {
            if !has_fts_tables(conn) {
                return Ok((true, false));
            }
            let indexed_ok = index_message_ids(conn, &ids_owned).is_ok();
            let pending = drain_resync_flag(&core_bg, conn);
            Ok((indexed_ok, pending))
        });
        match res {
            Ok((indexed_ok, pending)) => {
                if !indexed_ok {
                    core.mark_fts_dirty_ids(ids);
                }
                if pending {
                    mark_catch_up_pending(core);
                }
            }
            Err(_) => {
                core.mark_fts_dirty_ids(ids);
            }
        }
        return;
    }
    if core.live_sqlite {
        core.mark_fts_dirty_ids(ids);
        return;
    }
    match open_mail_db_rw_for_fts_core(core, true) {
        Ok(Some(mut conn)) => {
            if has_fts_tables(&conn) {
                if index_message_ids(&mut conn, ids).is_err() {
                    core.mark_fts_dirty_ids(ids);
                }
                if drain_resync_flag(core, &mut conn) {
                    mark_catch_up_pending(core);
                }
            }
        }
        Ok(None) | Err(_) => {
            core.mark_fts_dirty_ids(ids);
        }
    }
}

fn prune_all_orphan_fts_rows(
    conn: &mut Connection,
    removed_account: Option<&str>,
) -> rusqlite::Result<usize> {
    let orphan_ids: Vec<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT d.message_id FROM main.message_fts_doc d
             LEFT JOIN main.messages m ON m.id = d.message_id
             WHERE m.id IS NULL",
        )?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_pending_queue = has_fts_pending_queue_table(&tx);
    let mut pruned = 0usize;
    if !orphan_ids.is_empty() {
        let mut del_fts = tx.prepare_cached("DELETE FROM main.message_fts WHERE message_id = ?1")?;
        let mut del_doc =
            tx.prepare_cached("DELETE FROM main.message_fts_doc WHERE message_id = ?1")?;
        let mut del_pending = if has_pending_queue {
            Some(tx.prepare_cached(
                "DELETE FROM main.fts_pending_queue
                 WHERE message_id = ?1
                   AND NOT EXISTS (SELECT 1 FROM main.messages m WHERE m.id = ?1)",
            )?)
        } else {
            None
        };
        for id in &orphan_ids {
            del_fts.execute([id])?;
            if del_doc.execute([id])? > 0 {
                pruned += 1;
            }
            if let Some(stmt) = del_pending.as_mut() {
                stmt.execute([id])?;
            }
        }
    }
    if let Some(acct) = removed_account {
        let prefix = format!("{acct}:");
        let upper = format!("{acct};");
        tx.prepare_cached(
            "DELETE FROM main.message_fts
             WHERE message_id >= ?1 AND message_id < ?2
               AND NOT EXISTS (SELECT 1 FROM main.messages m WHERE m.id = main.message_fts.message_id)",
        )?
        .execute(params![prefix, upper])?;
        if has_pending_queue {
            tx.prepare_cached(
                "DELETE FROM main.fts_pending_queue
                 WHERE message_id >= ?1 AND message_id < ?2
                   AND NOT EXISTS (SELECT 1 FROM main.messages m WHERE m.id = main.fts_pending_queue.message_id)",
            )?
            .execute(params![prefix, upper])?;
        }
    }
    tx.commit()?;
    Ok(pruned)
}

fn sync_dirty_ids_on_conn(
    conn: &mut Connection,
    dirty_ids: &[String],
) -> rusqlite::Result<(usize, usize)> {
    if dirty_ids.is_empty() {
        return Ok((0, 0));
    }
    let indexed = index_message_ids(conn, dirty_ids)?;
    let pruned = prune_missing_ids(conn, dirty_ids)?;
    Ok((indexed, pruned))
}

pub(crate) fn index_message_ids(conn: &mut Connection, ids: &[String]) -> rusqlite::Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let select_sql = MessageSourceColumns::detect(conn).select_sql();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_pending_queue = has_fts_pending_queue_table(&tx);
    let mut indexed = 0usize;
    for id in ids {
        if upsert_one_message_fts(&tx, &select_sql, id, has_pending_queue)? {
            indexed += 1;
        }
    }
    tx.commit()?;
    Ok(indexed)
}

pub(crate) fn prune_missing_ids(conn: &mut Connection, ids: &[String]) -> rusqlite::Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_pending_queue = has_fts_pending_queue_table(&tx);
    let mut pruned = 0usize;
    for id in ids {
        let still_exists: bool = tx
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.messages WHERE id COLLATE BINARY = ?1)",
            )?
            .query_row([id], |row| row.get(0))?;
        if !still_exists {
            tx.prepare_cached("DELETE FROM main.message_fts WHERE message_id = ?1")?
                .execute([id])?;
            let deleted = tx
                .prepare_cached("DELETE FROM main.message_fts_doc WHERE message_id = ?1")?
                .execute([id])?;
            if deleted > 0 {
                pruned += 1;
            }
            if has_pending_queue {
                tx.prepare_cached("DELETE FROM main.fts_pending_queue WHERE message_id = ?1")?
                    .execute([id])?;
            }
        }
    }
    tx.commit()?;
    Ok(pruned)
}

fn fts_doc_counts_equal(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM main.messages) = (SELECT COUNT(*) FROM main.message_fts_doc)",
        [],
        |row| row.get(0),
    )
}

fn fts_pending_fast_clean_hit(conn: &Connection) -> bool {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT
            COALESCE((SELECT seeded FROM main.fts_pending_state WHERE id = 1), 0) = 1
            AND (
                SELECT COUNT(*) FROM main.sqlite_master
                WHERE (type = 'table' AND name = 'fts_pending_queue')
                   OR (type = 'trigger' AND tbl_name = 'messages' AND name IN (?1, ?2, ?3))
            ) = 4
            AND NOT EXISTS (SELECT 1 FROM main.fts_pending_queue LIMIT 1)
            AND (EXISTS (SELECT 1 FROM main.messages LIMIT 1))
              = (EXISTS (SELECT 1 FROM main.message_fts_doc LIMIT 1))",
    ) else {
        return false;
    };
    stmt.query_row(
        params![
            FTS_PENDING_TRIGGER_INSERT,
            FTS_PENDING_TRIGGER_UPDATE,
            FTS_PENDING_TRIGGER_DELETE,
        ],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn fts_pending_is_seeded_and_ready(conn: &Connection, update_of_clause: &str) -> bool {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT
            COALESCE((SELECT seeded FROM main.fts_pending_state WHERE id = 1), 0) = 1
            AND (
                SELECT COUNT(*) FROM main.sqlite_master
                WHERE (type = 'table' AND name = 'fts_pending_queue')
                   OR (type = 'trigger' AND tbl_name = 'messages' AND name = ?1)
                   OR (type = 'trigger' AND tbl_name = 'messages' AND name = ?2 AND instr(sql, ?3) > 0)
                   OR (type = 'trigger' AND tbl_name = 'messages' AND name = ?4)
            ) = 4",
    ) else {
        return false;
    };
    stmt.query_row(
        params![
            FTS_PENDING_TRIGGER_INSERT,
            FTS_PENDING_TRIGGER_UPDATE,
            update_of_clause,
            FTS_PENDING_TRIGGER_DELETE,
        ],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn read_pending_queue_batch(conn: &Connection, limit: i64) -> rusqlite::Result<Vec<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT message_id FROM main.fts_pending_queue LIMIT ?1")?;
    let rows = stmt
        .query_map([limit], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn try_seed_fts_pending_queue(conn: &mut Connection) -> rusqlite::Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let locked_cols = MessageSourceColumns::detect(&tx);
    let Some(update_of_clause) = locked_cols.update_of_clause() else {
        return Ok(true);
    };

    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS main.fts_pending_queue (
            message_id TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS main.fts_pending_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            seeded INTEGER NOT NULL
        );
        DROP TRIGGER IF EXISTS main.{FTS_PENDING_TRIGGER_INSERT};
        DROP TRIGGER IF EXISTS main.{FTS_PENDING_TRIGGER_UPDATE};
        DROP TRIGGER IF EXISTS main.{FTS_PENDING_TRIGGER_DELETE};
        CREATE TRIGGER main.{FTS_PENDING_TRIGGER_INSERT}
        AFTER INSERT ON messages
        BEGIN
            INSERT OR IGNORE INTO fts_pending_queue(message_id) VALUES (NEW.id);
        END;
        CREATE TRIGGER main.{FTS_PENDING_TRIGGER_UPDATE}
        {update_of_clause}
        BEGIN
            INSERT OR IGNORE INTO fts_pending_queue(message_id) VALUES (OLD.id);
            INSERT OR IGNORE INTO fts_pending_queue(message_id) VALUES (NEW.id);
        END;
        CREATE TRIGGER main.{FTS_PENDING_TRIGGER_DELETE}
        AFTER DELETE ON messages
        BEGIN
            INSERT OR IGNORE INTO fts_pending_queue(message_id) VALUES (OLD.id);
        END;
        DELETE FROM main.fts_pending_queue;"
    ))?;

    let has_missing: bool = tx.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM main.messages m
            LEFT JOIN main.message_fts_doc d ON d.message_id = m.id
            WHERE d.message_id IS NULL
            LIMIT 1
        )",
        [],
        |row| row.get(0),
    )?;
    let has_orphan = if has_missing {
        true
    } else if fts_doc_counts_equal(&tx).unwrap_or(false) {
        false
    } else {
        tx.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM main.message_fts_doc d
                LEFT JOIN main.messages m ON m.id = d.message_id
                WHERE m.id IS NULL
                LIMIT 1
            )",
            [],
            |row| row.get(0),
        )?
    };

    let seeded = if has_missing || has_orphan { 0i64 } else { 1i64 };
    tx.execute(
        "INSERT OR REPLACE INTO main.fts_pending_state (id, seeded) VALUES (1, ?1)",
        [seeded],
    )?;
    tx.commit()?;
    Ok(seeded == 1)
}

fn try_catch_up_via_pending_queue(
    conn: &mut Connection,
    cols: &MessageSourceColumns,
    limit: i64,
    budget: Duration,
    started: Instant,
) -> rusqlite::Result<Option<CatchUpReport>> {
    let Some(update_of_clause) = cols.update_of_clause() else {
        return Ok(None);
    };
    if !fts_pending_is_seeded_and_ready(conn, &update_of_clause) {
        return Ok(None);
    }

    let pending_ids = match read_pending_queue_batch(conn, limit) {
        Ok(ids) => ids,
        Err(_) => {
            let _ = reset_fts_pending_state(conn);
            return Ok(None);
        }
    };

    if pending_ids.is_empty() {
        // O(1) sanity check: catch external full wipe/recreate of message_fts_doc
        // or messages without scanning either table.
        let empty_parity_ok: bool = conn
            .prepare_cached(
                "SELECT (EXISTS (SELECT 1 FROM main.messages LIMIT 1))
                      = (EXISTS (SELECT 1 FROM main.message_fts_doc LIMIT 1))",
            )?
            .query_row([], |row| row.get(0))?;
        if !empty_parity_ok {
            let _ = reset_fts_pending_state(conn);
            return Ok(None);
        }
        return Ok(Some(CatchUpReport {
            indexed: 0,
            pruned: 0,
            remaining: false,
        }));
    }

    let select_sql = cols.select_sql();
    let mut indexed = 0usize;
    let mut pruned = 0usize;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for id in &pending_ids {
        if upsert_one_message_fts(&tx, &select_sql, id, true)? {
            indexed += 1;
        } else {
            tx.prepare_cached("DELETE FROM main.message_fts WHERE message_id = ?1")?
                .execute([id])?;
            let removed = tx
                .prepare_cached("DELETE FROM main.message_fts_doc WHERE message_id = ?1")?
                .execute([id])?;
            if removed > 0 {
                pruned += 1;
            }
            tx.prepare_cached("DELETE FROM main.fts_pending_queue WHERE message_id = ?1")?
                .execute([id])?;
        }
        if started.elapsed() >= budget {
            break;
        }
    }
    tx.commit()?;

    let remaining: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM main.fts_pending_queue LIMIT 1)")?
        .query_row([], |row| row.get(0))?;

    Ok(Some(CatchUpReport {
        indexed,
        pruned,
        remaining,
    }))
}

pub(crate) fn catch_up_slice_on_conn(
    conn: &mut Connection,
    max_messages: usize,
    budget: Duration,
) -> rusqlite::Result<CatchUpReport> {
    if fts_pending_fast_clean_hit(conn) {
        return Ok(CatchUpReport::default());
    }

    let limit = max_messages.clamp(1, CATCH_UP_BATCH_LIMIT) as i64;
    let started = Instant::now();
    let cols = MessageSourceColumns::detect(conn);

    if let Some(report) = try_catch_up_via_pending_queue(conn, &cols, limit, budget, started)? {
        return Ok(report);
    }

    let missing_ids: Vec<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT m.id FROM main.messages m
             LEFT JOIN main.message_fts_doc d ON d.message_id = m.id
             WHERE d.message_id IS NULL
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let select_sql = cols.select_sql();
    let mut indexed = 0usize;
    let mut budget_hit = false;

    if !missing_ids.is_empty() {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let has_pending_queue = has_fts_pending_queue_table(&tx);
        for id in &missing_ids {
            if upsert_one_message_fts(&tx, &select_sql, id, has_pending_queue)? {
                indexed += 1;
            }
            if started.elapsed() >= budget {
                budget_hit = true;
                break;
            }
        }
        tx.commit()?;
    }

    let mut pruned = 0usize;
    // When missing_ids is empty (indexed == 0), every messages.id exists in
    // message_fts_doc (both PRIMARY KEY unique). Equal row counts then prove
    // zero orphans without scanning message_fts_doc via LEFT JOIN.
    let skip_orphan_scan =
        missing_ids.is_empty() && fts_doc_counts_equal(conn).unwrap_or(false);
    if !budget_hit && indexed < max_messages && !skip_orphan_scan {
        let orphan_limit = (max_messages - indexed).clamp(1, CATCH_UP_BATCH_LIMIT) as i64;
        let orphan_ids: Vec<String> = {
            let mut stmt = conn.prepare_cached(
                "SELECT d.message_id FROM main.message_fts_doc d
                 LEFT JOIN main.messages m ON m.id = d.message_id
                 WHERE m.id IS NULL
                 LIMIT ?1",
            )?;
            let rows = stmt
                .query_map([orphan_limit], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        if !orphan_ids.is_empty() {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let has_pending_queue = has_fts_pending_queue_table(&tx);
            for id in &orphan_ids {
                tx.prepare_cached("DELETE FROM main.message_fts WHERE message_id = ?1")?
                    .execute([id])?;
                let removed = tx
                    .prepare_cached("DELETE FROM main.message_fts_doc WHERE message_id = ?1")?
                    .execute([id])?;
                if removed > 0 {
                    pruned += 1;
                }
                if has_pending_queue {
                    tx.prepare_cached("DELETE FROM main.fts_pending_queue WHERE message_id = ?1")?
                        .execute([id])?;
                }
                if started.elapsed() >= budget {
                    budget_hit = true;
                    break;
                }
            }
            tx.commit()?;
        }
    }

    let mut remaining = if budget_hit || indexed >= max_messages || pruned >= max_messages {
        match fts_doc_counts_equal(conn) {
            Ok(false) => true,
            Ok(true) => conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.messages m LEFT JOIN main.message_fts_doc d ON d.message_id = m.id WHERE d.message_id IS NULL LIMIT 1)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false),
            Err(_) => conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.messages m LEFT JOIN main.message_fts_doc d ON d.message_id = m.id WHERE d.message_id IS NULL LIMIT 1)
                         OR EXISTS (SELECT 1 FROM main.message_fts_doc d LEFT JOIN main.messages m ON m.id = d.message_id WHERE m.id IS NULL LIMIT 1)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false),
        }
    } else {
        false
    };

    if !remaining {
        match try_seed_fts_pending_queue(conn) {
            Ok(true) => {}
            Ok(false) => {
                // Concurrent mutation introduced a missing/orphan delta before
                // the Immediate seeding transaction acquired the write lock.
                remaining = true;
            }
            Err(_) => {
                // Best-effort seeding: leave unseeded so a later slice retries
                // without breaking restricted/read-only callers.
            }
        }
    }

    Ok(CatchUpReport {
        indexed,
        pruned,
        remaining,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File, OpenOptions},
        io,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    use rusqlite::Connection;
    use serde_json::json;

    use super::*;
    use crate::live_core::{
        is_allowed_readable_file, mail_schema, updater, ClipboardOutput, ExternalUrlOutput,
        MemorySandboxSecrets, PlatformEffects, MAIL_DB,
    };

    struct CountingMailOpenEffects {
        secrets: MemorySandboxSecrets,
        mail_db_opens: Arc<AtomicUsize>,
    }

    impl PlatformEffects for CountingMailOpenEffects {
        fn platform_tag(&self) -> &'static str {
            "macos-test"
        }
        fn update_nonce_prefix(&self) -> &'static str {
            "test"
        }
        fn manual_update_message(&self) -> &'static str {
            "manual"
        }
        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Ok(ClipboardOutput::InMemory)
        }
        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }
        fn open_external_url(&mut self, _url: &str) -> Result<ExternalUrlOutput, String> {
            Ok(ExternalUrlOutput::Recorded)
        }
        fn smoke_external_urls(&self) -> &[String] {
            &[]
        }
        fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
            Ok(directory.to_path_buf())
        }
        fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
            if filename == MAIL_DB {
                self.mail_db_opens.fetch_add(1, Ordering::SeqCst);
            }
            if !is_allowed_readable_file(filename) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid profile file",
                ));
            }
            let path = directory.join(filename);
            let meta = fs::symlink_metadata(&path)?;
            if !meta.file_type().is_file() || updater::is_reparse_or_symlink_meta(&meta) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Profile file must be a regular file",
                ));
            }
            morrow_attachment_store::fs_nofollow::stat_regular_nofollow(&path)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.message))?;
            OpenOptions::new().read(true).open(path)
        }
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            self.secrets.get_raw(account)
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets.set_raw(account, secret_json)
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            self.secrets.delete_raw(account)
        }
        fn secrets_service(&self) -> &str {
            "test"
        }
        fn secrets_status(&self) -> Value {
            json!({ "backend": "test" })
        }
    }

    #[test]
    fn rt1_delete_move_to_trash_skips_sync_fts_and_permanent_delete_marks_dirty_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mail_db_opens = Arc::new(AtomicUsize::new(0));
        let effects = CountingMailOpenEffects {
            secrets: MemorySandboxSecrets::default(),
            mail_db_opens: Arc::clone(&mail_db_opens),
        };
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        {
            let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
            conn.execute(
                "INSERT INTO accounts (id, email, label, profile) VALUES ('a1', 'a1@example.invalid', 'A1', 'custom')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
                 VALUES
                   ('m-soft', 'a1', 'INBOX', 'Soft Delete', 's@example.invalid', '2026-12-23T00:00:00Z', 1000, 'soft body'),
                   ('m-perm', 'a1', 'Trash', 'Perm Delete', 's@example.invalid', '2026-12-23T00:01:00Z', 2000, 'perm body'),
                   ('m-undo', 'a1', 'INBOX', 'Undo Restore', 's@example.invalid', '2026-12-23T00:02:00Z', 3000, 'undo body')",
                [],
            )
            .unwrap();
        }

        let raw_core = LiveCore::new_with_options(dir.path().to_owned(), effects, false, true).unwrap();
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);
        let mut initial_indexed = 0usize;
        let mut initial_remaining = true;
        for _ in 0..32 {
            let report = core.run_fts_catch_up_slice().unwrap();
            initial_indexed += report.indexed;
            initial_remaining = report.remaining;
            if !initial_remaining {
                break;
            }
        }
        assert!(
            !initial_remaining,
            "initial FTS catch-up should drain within bounded slices"
        );
        assert_eq!(initial_indexed, 3);
        mail_db_opens.store(0, Ordering::SeqCst);

        // 1. Move to Trash (permanent == false) must skip FTS completely: 0 DB opens, 0 dirty IDs.
        sync_after_write(
            &core,
            "mail:delete",
            &json!({ "emailId": "m-soft" }),
            &json!({ "value": { "success": true, "data": { "pending": [{ "id": "m-soft" }] } } }),
        );
        assert_eq!(mail_db_opens.load(Ordering::SeqCst), 0);
        assert!(core.snapshot_fts_dirty_ids().is_empty());
        assert!(!core.has_pending_fts_resync());

        // 2. Permanent delete must not open DB synchronously, and must enqueue dirty IDs for async pruning.
        {
            let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
            conn.execute("DELETE FROM messages WHERE id = 'm-perm'", [])
                .unwrap();
        }
        sync_after_write(
            &core,
            "mail:deleteBatch",
            &json!({ "ids": ["m-perm"], "folderWellKnownName": "trash" }),
            &json!({ "value": { "success": true, "data": {} } }),
        );
        assert_eq!(mail_db_opens.load(Ordering::SeqCst), 0);
        assert_eq!(core.snapshot_fts_dirty_ids(), vec!["m-perm".to_owned()]);
        assert!(core.has_pending_fts_resync());

        // Background catch-up prunes the permanently deleted message from FTS.
        let mut total_pruned = 0usize;
        let mut prune_remaining = true;
        for _ in 0..32 {
            let report = core.run_fts_catch_up_slice().unwrap();
            total_pruned += report.pruned;
            prune_remaining = report.remaining;
            if !prune_remaining {
                break;
            }
        }
        assert!(
            !prune_remaining,
            "dirty FTS prune should drain within bounded slices"
        );
        assert_eq!(total_pruned, 1);
        assert!(core.snapshot_fts_dirty_ids().is_empty());
        {
            let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
            let remaining_doc: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM message_fts_doc WHERE message_id = 'm-perm'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(remaining_doc, 0);
        }

        // 3. mail:undoRemoval must enqueue dirty IDs from reply outcomes with 0 synchronous DB opens.
        mail_db_opens.store(0, Ordering::SeqCst);
        sync_after_write(
            &core,
            "mail:undoRemoval",
            &json!({ "opIds": ["op-1"] }),
            &json!({ "value": { "success": true, "data": { "outcomes": [{ "id": "m-undo", "status": "completed" }] } } }),
        );
        assert_eq!(mail_db_opens.load(Ordering::SeqCst), 0);
        assert_eq!(core.snapshot_fts_dirty_ids(), vec!["m-undo".to_owned()]);
        assert!(core.has_pending_fts_resync());
    }

    #[test]
    fn w3_catch_up_slice_fast_count_check_handles_clean_and_swap_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingMailOpenEffects {
            secrets: MemorySandboxSecrets::default(),
            mail_db_opens: Arc::new(AtomicUsize::new(0)),
        };
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        let mut conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-1', 'a@ex.test', 'A', 'custom')",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
             VALUES
                ('m-1', 'acct-1', 'INBOX', 'Alpha', 'a@ex.test', '2026-12-23T00:00:00Z', 1000, 'alpha body'),
                ('m-2', 'acct-1', 'INBOX', 'Beta', 'b@ex.test', '2026-12-23T00:01:00Z', 2000, 'beta body');",
        )
        .unwrap();

        // Batch of 1 leaves 1 missing -> count mismatch quickly flags remaining = true.
        let r1 = catch_up_slice_on_conn(&mut conn, 1, Duration::from_secs(5)).unwrap();
        assert_eq!(r1.indexed, 1);
        assert_eq!(r1.pruned, 0);
        assert!(r1.remaining);

        // Finish indexing the remaining message -> clean.
        let r2 = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r2.indexed, 1);
        assert_eq!(r2.pruned, 0);
        assert!(!r2.remaining);

        // Clean state: missing_ids is empty and row counts match -> skips orphan scan and stays clean.
        let r_clean = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_clean.indexed, 0);
        assert_eq!(r_clean.pruned, 0);
        assert!(!r_clean.remaining);

        // Equal-count swap edge case: delete m-2 (creating 1 orphan) and insert m-3 (creating 1 missing).
        conn.execute("DELETE FROM messages WHERE id = 'm-2'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
             VALUES ('m-3', 'acct-1', 'INBOX', 'Gamma', 'c@ex.test', '2026-12-23T00:02:00Z', 3000, 'gamma body')",
            [],
        )
        .unwrap();
        let r_swap = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_swap.indexed, 1);
        assert_eq!(r_swap.pruned, 1);
        assert!(!r_swap.remaining);

        let orphan_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM message_fts_doc WHERE message_id = 'm-2')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let new_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM message_fts_doc WHERE message_id = 'm-3')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!orphan_exists);
        assert!(new_exists);
    }

    #[test]
    fn w3_fts_spoke_pre_clear_rules_and_list_from_network_failure_marks_pending() {
        assert!(should_sync_after_spoke("mail:editScheduled"));
        assert!(should_sync_after_spoke("mail:crossMailboxCopy"));
        assert!(should_sync_after_spoke("mail:deleteProviderFolder"));

        for mutating in [
            "mail:listFromNetwork",
            "mail:upsertDraft",
            "mail:send",
            "mail:editScheduled",
            "mail:crossMailboxCopy",
            "mail:deleteProviderFolder",
        ] {
            assert!(
                spoke_may_mutate_fts_content(mutating, &json!({})),
                "{mutating} must clear fts_catch_up_clean pre-spoke"
            );
        }
        for fast_path in [
            "mail:markRead",
            "mail:toggleStar",
            "mail:archive",
            "mail:archiveBatch",
            "mail:threadArchive",
            "mail:moveToFolder",
            "mail:snoozeThread",
        ] {
            assert!(
                !spoke_may_mutate_fts_content(fast_path, &json!({})),
                "{fast_path} must preserve fts_catch_up_clean fast path"
            );
        }
        assert!(!spoke_may_mutate_fts_content(
            "mail:crossMailboxCopy",
            &json!({ "action": "review" })
        ));

        let dir = tempfile::tempdir().unwrap();
        let effects = CountingMailOpenEffects {
            secrets: MemorySandboxSecrets::default(),
            mail_db_opens: Arc::new(AtomicUsize::new(0)),
        };
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        let raw_core =
            LiveCore::new_with_options(dir.path().to_owned(), effects, false, true).unwrap();
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);

        core.fts_catch_up_clean.store(true, Ordering::SeqCst);
        core.fts_resync_needed.store(false, Ordering::SeqCst);
        sync_after_write(
            &core,
            "mail:listFromNetwork",
            &json!({ "accountId": "acct-1", "folderId": "INBOX" }),
            &json!({ "value": { "success": false, "error": "network timeout" } }),
        );
        assert!(
            !core.fts_catch_up_clean.load(Ordering::SeqCst),
            "failed mail:listFromNetwork must clear fts_catch_up_clean"
        );
        assert!(
            core.has_pending_fts_resync(),
            "failed mail:listFromNetwork must mark FTS catch-up pending"
        );
    }

    #[test]
    fn w4_rs1_live_upsert_draft_defers_fts_without_second_rw_open() {
        let dir = tempfile::tempdir().unwrap();
        let mail_db_opens = Arc::new(AtomicUsize::new(0));
        let effects = CountingMailOpenEffects {
            secrets: MemorySandboxSecrets::default(),
            mail_db_opens: Arc::clone(&mail_db_opens),
        };
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        let raw_core =
            LiveCore::new_with_options(dir.path().to_owned(), effects, false, true).unwrap();
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);

        mail_db_opens.store(0, Ordering::SeqCst);
        core.fts_catch_up_clean.store(true, Ordering::SeqCst);
        core.fts_resync_needed.store(false, Ordering::SeqCst);

        sync_after_write(
            &core,
            "mail:upsertDraft",
            &json!({ "accountId": "acct-1", "emailId": "draft-1" }),
            &json!({ "value": { "success": true, "data": { "emailId": "draft-1" } } }),
        );

        assert_eq!(
            mail_db_opens.load(Ordering::SeqCst),
            0,
            "live_sqlite mail:upsertDraft must not open a second RW connection for FTS"
        );
        assert_eq!(
            core.snapshot_fts_dirty_ids(),
            vec!["draft-1".to_owned()],
            "live_sqlite mail:upsertDraft must queue draft id in fts_dirty_ids"
        );
        assert!(core.has_pending_fts_resync());
        assert!(!core.fts_catch_up_clean.load(Ordering::SeqCst));
    }

    #[test]
    fn c4a_seeded_pending_queue_handles_swap_updates_and_fallbacks_under_untrusted_schema() {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingMailOpenEffects {
            secrets: MemorySandboxSecrets::default(),
            mail_db_opens: Arc::new(AtomicUsize::new(0)),
        };
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        let mut conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute_batch("PRAGMA trusted_schema = OFF;").unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-1', 'a@ex.test', 'A', 'custom')",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
             VALUES
                ('m-1', 'acct-1', 'INBOX', 'Alpha', 'a@ex.test', '2026-12-23T00:00:00Z', 1000, 'alpha body'),
                ('m-2', 'acct-1', 'INBOX', 'Beta', 'b@ex.test', '2026-12-23T00:01:00Z', 2000, 'beta body');",
        )
        .unwrap();

        // First slice reaches clean state and atomically seeds fts_pending_state = 1 + 3 triggers.
        let r0 = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r0, CatchUpReport { indexed: 2, pruned: 0, remaining: false });
        let seeded: i64 = conn
            .query_row("SELECT seeded FROM main.fts_pending_state WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, 1);

        // Equal-count swap while seeded == 1: delete m-2 + insert m-3 (|M| == |D| == 2, M != D).
        conn.execute("DELETE FROM messages WHERE id = 'm-2'", []).unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
             VALUES ('m-3', 'acct-1', 'INBOX', 'Gamma', 'c@ex.test', '2026-12-23T00:02:00Z', 3000, 'gamma body')",
            [],
        )
        .unwrap();
        let queued: i64 = conn
            .query_row("SELECT COUNT(*) FROM main.fts_pending_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(queued, 2);

        let r_swap = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_swap, CatchUpReport { indexed: 1, pruned: 1, remaining: false });
        let queued_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM main.fts_pending_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(queued_after, 0);

        let m2_exists: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM message_fts_doc WHERE message_id = 'm-2')", [], |r| r.get(0))
            .unwrap();
        let m3_exists: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM message_fts_doc WHERE message_id = 'm-3')", [], |r| r.get(0))
            .unwrap();
        assert!(!m2_exists);
        assert!(m3_exists);

        // In-place content update enqueues and re-indexes the updated subject.
        conn.execute("UPDATE messages SET subject = 'Gamma Revised' WHERE id = 'm-3'", [])
            .unwrap();
        let r_upd = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_upd, CatchUpReport { indexed: 1, pruned: 0, remaining: false });
        let updated_subj: String = conn
            .query_row("SELECT subject FROM message_fts_doc WHERE message_id = 'm-3'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(updated_subj, "Gamma Revised");

        // Primary-key rename enqueues both OLD.id and NEW.id.
        conn.execute("UPDATE messages SET id = 'm-3-renamed' WHERE id = 'm-3'", [])
            .unwrap();
        let r_ren = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_ren, CatchUpReport { indexed: 1, pruned: 1, remaining: false });

        // Fallback 1: external trigger drop falls back to LEFT JOIN and re-installs trigger.
        conn.execute("DROP TRIGGER main.fts_pending_messages_delete", []).unwrap();
        conn.execute("DELETE FROM messages WHERE id = 'm-3-renamed'", []).unwrap();
        let r_drop = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_drop, CatchUpReport { indexed: 0, pruned: 1, remaining: false });
        let cols = MessageSourceColumns::detect(&conn);
        assert!(fts_pending_is_seeded_and_ready(&conn, &cols.update_of_clause().unwrap()));

        // Fallback 2: external FTS table wipe (DELETE FROM message_fts_doc) detected in O(1) and rebuilt.
        conn.execute_batch("DELETE FROM message_fts; DELETE FROM message_fts_doc;")
            .unwrap();
        let r_wipe = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_wipe, CatchUpReport { indexed: 1, pruned: 0, remaining: false });

        // Fallback 3: explicit reset_fts_pending_state clears seeded flag and re-seeds cleanly.
        reset_fts_pending_state(&conn).unwrap();
        let seeded_reset: i64 = conn
            .query_row("SELECT seeded FROM main.fts_pending_state WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded_reset, 0);
        let r_reseed = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_reseed, CatchUpReport { indexed: 0, pruned: 0, remaining: false });
        let seeded_again: i64 = conn
            .query_row("SELECT seeded FROM main.fts_pending_state WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded_again, 1);

        // Minimal synthetic schema (no optional from_address / from_display_name / text_body / html_body)
        // must build dynamic AFTER UPDATE OF columns cleanly and re-seed after ALTER TABLE ADD COLUMN.
        let mut min_conn = Connection::open_in_memory().unwrap();
        min_conn
            .execute_batch(
                "PRAGMA trusted_schema = OFF;
                 CREATE TABLE messages (id TEXT PRIMARY KEY, subject TEXT, from_addr TEXT, unread INTEGER DEFAULT 1);
                 CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT, sender TEXT, body TEXT);
                 CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
                 INSERT INTO messages (id, subject, from_addr) VALUES ('s-1', 'Minimal', 'min@ex.test');",
            )
            .unwrap();
        let r_min = catch_up_slice_on_conn(&mut min_conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(r_min, CatchUpReport { indexed: 1, pruned: 0, remaining: false });
        // Minimal synthetic schema must not include non-existent columns in UPDATE trigger.
        let min_trigger_sql: String = min_conn
            .query_row(
                "SELECT sql FROM main.sqlite_master WHERE type = 'trigger' AND name = ?1",
                [FTS_PENDING_TRIGGER_UPDATE],
                |r| r.get(0),
            )
            .unwrap();
        assert!(min_trigger_sql.contains("AFTER UPDATE OF id, subject, from_addr ON messages"));
        assert!(!min_trigger_sql.contains("text_body"));
        // After schema migration + reset, re-seeding refreshes the UPDATE trigger columns.
        min_conn
            .execute("ALTER TABLE messages ADD COLUMN text_body TEXT", [])
            .unwrap();
        reset_fts_pending_state(&min_conn).unwrap();
        let _ = catch_up_slice_on_conn(&mut min_conn, 10, Duration::from_secs(5)).unwrap();
        let min_cols = MessageSourceColumns::detect(&min_conn);
        assert!(fts_pending_is_seeded_and_ready(
            &min_conn,
            &min_cols.update_of_clause().unwrap()
        ));
    }

    #[test]
    fn c4a_flag_and_folder_updates_do_not_enqueue_fts_pending_queue() {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingMailOpenEffects {
            secrets: MemorySandboxSecrets::default(),
            mail_db_opens: Arc::new(AtomicUsize::new(0)),
        };
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        let mut conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute_batch("PRAGMA trusted_schema = OFF;").unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-1', 'a@ex.test', 'A', 'custom')",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body, unread, starred)
             VALUES
                ('m-1', 'acct-1', 'INBOX', 'Flag Test 1', 'a@ex.test', '2026-12-23T00:00:00Z', 1000, 'body one', 1, 0),
                ('m-2', 'acct-1', 'INBOX', 'Flag Test 2', 'b@ex.test', '2026-12-23T00:01:00Z', 2000, 'body two', 1, 0),
                ('m-3', 'acct-1', 'INBOX', 'Flag Test 3', 'c@ex.test', '2026-12-23T00:02:00Z', 3000, 'body three', 1, 0);",
        )
        .unwrap();

        let seed = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(seed, CatchUpReport { indexed: 3, pruned: 0, remaining: false });

        // Flag-only and folder-only updates must NOT fire fts_pending_messages_update.
        conn.execute("UPDATE messages SET unread = 0 WHERE id = 'm-1'", []).unwrap();
        conn.execute("UPDATE messages SET starred = 1 WHERE id = 'm-1'", []).unwrap();
        conn.execute("UPDATE messages SET folder_path = 'Archive' WHERE id = 'm-1'", [])
            .unwrap();
        conn.execute(
            "UPDATE messages SET unread = 0, starred = 1, folder_path = 'Trash' WHERE id = 'm-2'",
            [],
        )
        .unwrap();

        let pending_after_flags: i64 = conn
            .query_row("SELECT COUNT(*) FROM main.fts_pending_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            pending_after_flags, 0,
            "unread/starred/folder_path updates must not enqueue rows into fts_pending_queue"
        );
        let clean = catch_up_slice_on_conn(&mut conn, 10, Duration::from_secs(5)).unwrap();
        assert_eq!(clean, CatchUpReport { indexed: 0, pruned: 0, remaining: false });

        // Content update DOES enqueue, and direct index_message_ids clears it from fts_pending_queue.
        conn.execute("UPDATE messages SET subject = 'Edited Subject' WHERE id = 'm-1'", [])
            .unwrap();
        let pending_after_edit: i64 = conn
            .query_row("SELECT COUNT(*) FROM main.fts_pending_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_after_edit, 1);
        assert_eq!(index_message_ids(&mut conn, &["m-1".to_owned()]).unwrap(), 1);
        let pending_after_direct_index: i64 = conn
            .query_row("SELECT COUNT(*) FROM main.fts_pending_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_after_direct_index, 0);

        // Delete enqueues, and direct prune_missing_ids / prune_all_orphan_fts_rows clear it.
        conn.execute("DELETE FROM messages WHERE id = 'm-2'", []).unwrap();
        assert_eq!(prune_missing_ids(&mut conn, &["m-2".to_owned()]).unwrap(), 1);
        let pending_after_prune: i64 = conn
            .query_row("SELECT COUNT(*) FROM main.fts_pending_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_after_prune, 0);

        conn.execute("DELETE FROM messages WHERE id = 'm-3'", []).unwrap();
        assert_eq!(prune_all_orphan_fts_rows(&mut conn, Some("acct-1")).unwrap(), 1);
        let pending_after_orphan_prune: i64 = conn
            .query_row("SELECT COUNT(*) FROM main.fts_pending_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pending_after_orphan_prune, 0);
    }

    fn seed_clean_benchmark_db(row_count: usize) -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingMailOpenEffects {
            secrets: MemorySandboxSecrets::default(),
            mail_db_opens: Arc::new(AtomicUsize::new(0)),
        };
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        let mut conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA synchronous = OFF;")
            .unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-1', 'a@ex.test', 'A', 'custom')",
            [],
        )
        .unwrap();
        {
            let tx = conn.transaction().unwrap();
            {
                let mut ins_msg = tx
                    .prepare(
                        "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
                         VALUES (?1, 'acct-1', 'INBOX', ?2, 'a@ex.test', '2026-12-23T00:00:00Z', ?3, 'benchmark body')",
                    )
                    .unwrap();
                let mut ins_doc = tx
                    .prepare(
                        "INSERT INTO message_fts_doc (message_id, subject, sender, body)
                         VALUES (?1, ?2, 'a@ex.test', 'benchmark body')",
                    )
                    .unwrap();
                for i in 0..row_count {
                    let id = format!("acct-1:INBOX:{i:06}");
                    let subj = format!("Subject {i}");
                    ins_msg.execute(params![id, subj, i as i64]).unwrap();
                    ins_doc.execute(params![id, subj]).unwrap();
                }
            }
            tx.commit().unwrap();
        }
        (dir, conn)
    }

    #[test]
    fn c4a_clean_10k_fast_path_eliminates_left_join_scan() {
        let (_dir, mut conn) = seed_clean_benchmark_db(10_000);

        // Legacy LEFT JOIN scan baseline (pre-seed exact check).
        let legacy_start = Instant::now();
        let legacy_missing: Vec<String> = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT m.id FROM main.messages m
                     LEFT JOIN main.message_fts_doc d ON d.message_id = m.id
                     WHERE d.message_id IS NULL
                     LIMIT 64",
                )
                .unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let _counts_eq = fts_doc_counts_equal(&conn).unwrap();
        let legacy_us = legacy_start.elapsed().as_micros();
        assert!(legacy_missing.is_empty());

        // One-time baseline seeding pass.
        let seed_report =
            catch_up_slice_on_conn(&mut conn, CATCH_UP_BATCH_LIMIT, Duration::from_secs(5))
                .unwrap();
        assert_eq!(seed_report, CatchUpReport::default());

        // Warm steady-state fast path over 50 iterations.
        let iters = 50usize;
        let fast_start = Instant::now();
        for _ in 0..iters {
            let r = catch_up_slice_on_conn(&mut conn, CATCH_UP_BATCH_LIMIT, Duration::from_secs(5))
                .unwrap();
            assert_eq!(r, CatchUpReport::default());
        }
        let fast_avg_us = fast_start.elapsed().as_micros() as f64 / iters as f64;
        eprintln!(
            "[C-#4A 10k clean] legacy_left_join={:.3}ms fast_path_avg={:.4}ms speedup={:.1}x",
            legacy_us as f64 / 1000.0,
            fast_avg_us / 1000.0,
            (legacy_us as f64) / fast_avg_us.max(0.1),
        );
        assert!(
            fast_avg_us < legacy_us as f64,
            "seeded fast path ({fast_avg_us:.2}us) must be faster than legacy LEFT JOIN ({legacy_us}us)"
        );
    }

    #[test]
    #[ignore = "100k clean-DB latency benchmark (run with --release -- --ignored --nocapture)"]
    fn c4a_bench_clean_100k_fast_path_vs_left_join() {
        for &rows in &[10_000usize, 100_000usize] {
            let (_dir, mut conn) = seed_clean_benchmark_db(rows);
            // Warm cache + measure legacy LEFT JOIN + count check (5 runs).
            let legacy_iters = 5usize;
            let legacy_start = Instant::now();
            for _ in 0..legacy_iters {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT m.id FROM main.messages m
                         LEFT JOIN main.message_fts_doc d ON d.message_id = m.id
                         WHERE d.message_id IS NULL
                         LIMIT 64",
                    )
                    .unwrap();
                let missing: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                assert!(missing.is_empty());
                assert!(fts_doc_counts_equal(&conn).unwrap());
            }
            let legacy_avg_ms =
                legacy_start.elapsed().as_secs_f64() * 1000.0 / legacy_iters as f64;

            let seed_report =
                catch_up_slice_on_conn(&mut conn, CATCH_UP_BATCH_LIMIT, Duration::from_secs(5))
                    .unwrap();
            assert_eq!(seed_report, CatchUpReport::default());

            let fast_iters = 500usize;
            let fast_start = Instant::now();
            for _ in 0..fast_iters {
                let r = catch_up_slice_on_conn(
                    &mut conn,
                    CATCH_UP_BATCH_LIMIT,
                    Duration::from_secs(5),
                )
                .unwrap();
                assert_eq!(r, CatchUpReport::default());
            }
            let fast_avg_ms = fast_start.elapsed().as_secs_f64() * 1000.0 / fast_iters as f64;
            eprintln!(
                "[C-#4A {rows} clean] legacy_left_join_avg={legacy_avg_ms:.3}ms fast_path_avg={fast_avg_ms:.5}ms speedup={:.1}x",
                legacy_avg_ms / fast_avg_ms.max(0.00001),
            );
            assert!(
                fast_avg_ms < 0.1,
                "{rows}-row clean fast path should stay sub-0.1ms (got {fast_avg_ms:.5}ms)"
            );
        }
    }
}
