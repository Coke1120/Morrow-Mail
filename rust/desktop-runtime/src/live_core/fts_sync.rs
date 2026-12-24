use std::{
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use morrow_sqlite_fts::index_terms_with_cjk_substrings;
use morrow_storage_core::WritePriority;
use morrow_updater_policy::quiescence;
use rusqlite::{params, Connection};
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
    let Ok(gate) = core.fts_sync_gate.try_lock() else {
        mark_deferred();
        return;
    };
    if let Some(engine) = core.mail_db_engine() {
        let ch = channel.to_owned();
        let content_ids_owned = content_ids.clone();
        let mut deleted_candidates = Vec::new();
        if channel == "mail:send" {
            for key in ["draftId", "emailId"] {
                if let Some(id) = payload[key].as_str().filter(|s| !s.is_empty()) {
                    deleted_candidates.push(id.to_owned());
                }
            }
        }
        let removed_account = if channel == "mail:removeAccount" {
            payload["accountId"]
                .as_str()
                .or_else(|| payload["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        let mut payload_ids = Vec::new();
        collect_payload_ids(payload, &mut payload_ids);
        let res = engine.write_raw(WritePriority::Background, move |conn| {
            if !has_fts_tables(conn) {
                return Ok((false, false, false, Vec::<String>::new()));
            }
            let mut ran_catch_up = false;
            let mut slice_remaining = false;
            let mut failed_ids = Vec::new();
            match ch.as_str() {
                "mail:listFromNetwork" => {
                    if !content_ids_owned.is_empty()
                        && index_message_ids(conn, &content_ids_owned).is_err()
                    {
                        failed_ids.extend(content_ids_owned);
                    }
                    ran_catch_up = true;
                    match catch_up_slice_on_conn(conn, CATCH_UP_BATCH_LIMIT, CATCH_UP_SLICE_BUDGET)
                    {
                        Ok(report) => slice_remaining = report.remaining,
                        Err(_) => slice_remaining = true,
                    }
                }
                "mail:upsertDraft" | "mail:dsnRedraft" => {
                    if !content_ids_owned.is_empty()
                        && index_message_ids(conn, &content_ids_owned).is_err()
                    {
                        failed_ids.extend(content_ids_owned);
                    }
                }
                "mail:send" => {
                    if !deleted_candidates.is_empty()
                        && prune_missing_ids(conn, &deleted_candidates).is_err()
                    {
                        failed_ids.extend(deleted_candidates);
                        slice_remaining = true;
                    }
                    if !content_ids_owned.is_empty()
                        && index_message_ids(conn, &content_ids_owned).is_err()
                    {
                        failed_ids.extend(content_ids_owned);
                    }
                }
                "mail:removeAccount" => {
                    if prune_all_orphan_fts_rows(conn, removed_account.as_deref()).is_err() {
                        slice_remaining = true;
                    }
                    ran_catch_up = true;
                    match catch_up_slice_on_conn(conn, CATCH_UP_BATCH_LIMIT, CATCH_UP_SLICE_BUDGET)
                    {
                        Ok(report) => slice_remaining |= report.remaining,
                        Err(_) => slice_remaining = true,
                    }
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
                    if !payload_ids.is_empty() {
                        let _ = prune_missing_ids(conn, &payload_ids);
                    }
                    ran_catch_up = true;
                    match catch_up_slice_on_conn(conn, CATCH_UP_BATCH_LIMIT, CATCH_UP_SLICE_BUDGET)
                    {
                        Ok(report) => slice_remaining = report.remaining,
                        Err(_) => slice_remaining = true,
                    }
                }
                _ => {}
            }
            Ok((true, ran_catch_up, slice_remaining, failed_ids))
        });
        drop(gate);
        match res {
            Ok((false, _, _, _)) => return,
            Ok((true, ran_catch_up, slice_remaining, failed_ids)) => {
                if !failed_ids.is_empty() {
                    core.mark_fts_dirty_ids(&failed_ids);
                }
                if slice_remaining {
                    core.fts_catch_up_clean.store(false, Ordering::SeqCst);
                    mark_catch_up_pending(core);
                } else {
                    if ran_catch_up {
                        let clean =
                            core.fts_dirty_ids_empty() && !core.has_pending_fts_resync();
                        core.fts_catch_up_clean.store(clean, Ordering::SeqCst);
                    }
                    if core.has_pending_fts_resync() {
                        core.notify_bg_sync_wake();
                    }
                }
            }
            Err(_) => {
                mark_deferred();
            }
        }
        return;
    }
    let mut conn = match open_mail_db_rw_for_fts_core(core, true) {
        Ok(Some(conn)) => conn,
        Ok(None) | Err(_) => {
            mark_deferred();
            return;
        }
    };
    if !has_fts_tables(&conn) {
        return;
    }

    let mut slice_remaining = false;
    match channel {
        "mail:listFromNetwork" => {
            if !content_ids.is_empty() && index_message_ids(&mut conn, &content_ids).is_err() {
                core.mark_fts_dirty_ids(&content_ids);
            }
            slice_remaining = apply_catch_up_slice_status(core, &mut conn);
        }
        "mail:upsertDraft" | "mail:dsnRedraft" => {
            if !content_ids.is_empty() && index_message_ids(&mut conn, &content_ids).is_err() {
                core.mark_fts_dirty_ids(&content_ids);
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
                && prune_missing_ids(&mut conn, &deleted_candidates).is_err()
            {
                core.mark_fts_dirty_ids(&deleted_candidates);
                slice_remaining = true;
                core.fts_catch_up_clean.store(false, Ordering::SeqCst);
            }
            if !content_ids.is_empty() && index_message_ids(&mut conn, &content_ids).is_err() {
                core.mark_fts_dirty_ids(&content_ids);
            }
        }
        "mail:removeAccount" => {
            let removed_account = payload["accountId"]
                .as_str()
                .or_else(|| payload["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if prune_all_orphan_fts_rows(&mut conn, removed_account).is_err() {
                slice_remaining = true;
                core.fts_catch_up_clean.store(false, Ordering::SeqCst);
            }
            slice_remaining |= apply_catch_up_slice_status(core, &mut conn);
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
                let _ = prune_missing_ids(&mut conn, &ids);
            }
            slice_remaining = apply_catch_up_slice_status(core, &mut conn);
        }
        _ => {}
    }

    if core.has_pending_fts_resync() {
        slice_remaining = drain_resync_flag(core, &mut conn);
    }
    drop(conn);
    drop(gate);
    if core.has_pending_fts_resync() {
        if let Ok(_gate2) = core.fts_sync_gate.try_lock() {
            if core.has_pending_fts_resync() {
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
    if core.is_update_gate_closed() {
        return Ok((CatchUpReport::default(), false));
    }
    if let Some(engine) = core.mail_db_engine() {
        let owned_dirty = dirty_ids.to_vec();
        let report = engine
            .write_raw(WritePriority::Background, move |conn| {
                if !has_fts_tables(conn) {
                    return Ok(CatchUpReport::default());
                }
                let (dirty_indexed, dirty_pruned) = if owned_dirty.is_empty() {
                    (0, 0)
                } else {
                    sync_dirty_ids_on_conn(conn, &owned_dirty)?
                };
                let mut report = catch_up_slice_on_conn(conn, max_messages, budget)?;
                report.indexed = report.indexed.saturating_add(dirty_indexed);
                report.pruned = report.pruned.saturating_add(dirty_pruned);
                Ok(report)
            })
            .map_err(|_| super::error_envelope("mail_db", "Cooperative FTS catch-up failed."))?;
        return Ok((report, true));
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

struct MessageSourceColumns {
    has_from_address: bool,
    has_from_display_name: bool,
    has_text_body: bool,
    has_html_body: bool,
}

impl MessageSourceColumns {
    fn detect(conn: &Connection) -> Self {
        let mut cols = Self {
            has_from_address: false,
            has_from_display_name: false,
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
            if let Ok(name) = row.get::<_, String>(1) {
                match name.as_str() {
                    "from_address" => cols.has_from_address = true,
                    "from_display_name" => cols.has_from_display_name = true,
                    "text_body" => cols.has_text_body = true,
                    "html_body" => cols.has_html_body = true,
                    _ => {}
                }
            }
        }
        cols
    }

    fn select_sql(&self) -> String {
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
            "SELECT subject, from_addr, {from_address}, {from_display_name}, snippet, {text_body}, {html_body}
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
        let owned_ids = ids.to_vec();
        if engine
            .write_raw(WritePriority::Background, move |conn| {
                if has_fts_tables(conn) {
                    index_message_ids(conn, &owned_ids)?;
                }
                Ok(())
            })
            .is_err()
        {
            core.mark_fts_dirty_ids(ids);
            return;
        }
        if core.has_pending_fts_resync() {
            mark_catch_up_pending(core);
        }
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
    let tx = conn.transaction()?;
    let mut pruned = 0usize;
    if !orphan_ids.is_empty() {
        let mut del_fts = tx.prepare_cached("DELETE FROM main.message_fts WHERE message_id = ?1")?;
        let mut del_doc =
            tx.prepare_cached("DELETE FROM main.message_fts_doc WHERE message_id = ?1")?;
        for id in &orphan_ids {
            del_fts.execute([id])?;
            if del_doc.execute([id])? > 0 {
                pruned += 1;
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
    let tx = conn.transaction()?;
    let mut indexed = 0usize;
    for id in ids {
        if upsert_one_message_fts(&tx, &select_sql, id)? {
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
    let tx = conn.transaction()?;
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

pub(crate) fn catch_up_slice_on_conn(
    conn: &mut Connection,
    max_messages: usize,
    budget: Duration,
) -> rusqlite::Result<CatchUpReport> {
    let limit = max_messages.clamp(1, CATCH_UP_BATCH_LIMIT) as i64;
    let started = Instant::now();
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

    let select_sql = MessageSourceColumns::detect(conn).select_sql();
    let mut indexed = 0usize;
    let mut budget_hit = false;

    if !missing_ids.is_empty() {
        let tx = conn.transaction()?;
        for id in &missing_ids {
            if upsert_one_message_fts(&tx, &select_sql, id)? {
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
            let tx = conn.transaction()?;
            for id in &orphan_ids {
                tx.prepare_cached("DELETE FROM main.message_fts WHERE message_id = ?1")?
                    .execute([id])?;
                let removed = tx
                    .prepare_cached("DELETE FROM main.message_fts_doc WHERE message_id = ?1")?
                    .execute([id])?;
                if removed > 0 {
                    pruned += 1;
                }
                if started.elapsed() >= budget {
                    budget_hit = true;
                    break;
                }
            }
            tx.commit()?;
        }
    }

    let remaining = if budget_hit || indexed >= max_messages || pruned >= max_messages {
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
    fn p1_w5_a_live_mail_send_preserves_fts_catch_up_clean_false() {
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

        assert!(
            core.mail_db_engine().is_some(),
            "live_sqlite=true must mount MailDbEngine"
        );
        core.fts_catch_up_clean.store(false, Ordering::SeqCst);
        core.fts_resync_needed.store(false, Ordering::SeqCst);

        sync_after_write(
            &core,
            "mail:send",
            &json!({ "accountId": "acct-1", "draftId": "draft-1" }),
            &json!({ "value": { "success": true, "data": { "emailId": "sent-1" } } }),
        );

        assert!(
            !core.fts_catch_up_clean.load(Ordering::SeqCst),
            "mail:send via MailDbEngine must not clobber fts_catch_up_clean to true"
        );
    }
}
