use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use morrow_bot_server::runtime_bridge::{
    AccountCacheStats, AccountHealthSnapshot, AgentProposalItem, AgentProposalList, BotAccountInfo,
    BotOpError, CachedAttachmentInfo, CachedBody, CachedMessageDetail, CachedMessageList,
    CachedMessageSummary, FolderSyncMeta, HostMailOps, MailActionKind, MailActionOutcome,
    MailActionState, SendMailOutcome, SendMailReq, MAX_BODY_BYTES, MAX_LIMIT, SENDER_BYTES,
    SNIPPET_BYTES, SUBJECT_BYTES, SYNC_WINDOW_DAYS,
};
use morrow_ipc_dispatcher::session::WindowKey;
use morrow_storage_core::ReadLane;
use rusqlite::{params, types::Value as SqlValue, Connection, OpenFlags, OptionalExtension, Row};
use serde_json::{json, Value};

use super::{
    app_package_version, async_ipc::ActiveSpokeGuard, db, fts_sync, handlers::CoreSpokeHost,
    updater::strip_windows_verbatim, LiveCore, PlatformEffects, MAIL_DB,
};

const READONLY_BUSY_MS: u64 = 2_000;
const MAX_AGENT_STORE_BYTES: usize = 1024 * 1024;

/// Host implementation of [`HostMailOps`] bridging `morrow-bot-server` to `LiveCore`.
/// Holds a detached `LiveCore` clone without scheduler or listener ownership to avoid `Arc` cycles.
pub(crate) struct LiveBotMailOps<E: PlatformEffects> {
    core: LiveCore<E>,
}

impl<E: PlatformEffects> LiveBotMailOps<E> {
    pub(crate) fn new(core: &LiveCore<E>) -> Self {
        Self {
            core: core.clone_without_scheduler(),
        }
    }

    fn ensure_not_quiescent(&self) -> Result<(), BotOpError> {
        if self.core.is_update_gate_closed() || self.core.is_bg_db_detached() {
            return Err(BotOpError::host_not_ready());
        }
        Ok(())
    }

    fn with_ro_mail_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, BotOpError>,
    ) -> Result<T, BotOpError> {
        let _bg_tick = self
            .core
            .enter_bg_db_tick()
            .ok_or_else(BotOpError::host_not_ready)?;
        if let Some(engine) = self.core.mail_db_engine() {
            let mut inner_res: Option<Result<T, BotOpError>> = None;
            let read_res = engine.read(ReadLane::Pooled, None, |conn| {
                inner_res = Some(f(conn));
                Ok(())
            });
            return match read_res {
                Ok(()) => inner_res.unwrap_or_else(|| Err(BotOpError::internal())),
                Err(_) => Err(BotOpError::host_not_ready()),
            };
        }
        if self.core.live_sqlite {
            return Err(BotOpError::host_not_ready());
        }
        let conn = self.open_ro_mail_conn()?;
        f(&conn)
    }

    fn open_ro_mail_conn(&self) -> Result<Connection, BotOpError> {
        let open_res = self.core.with_effects(|effects| {
            effects.open_regular_profile_file(&self.core.directory, MAIL_DB)
        });
        match open_res {
            Ok(file) => drop(file),
            Err(_) => return Err(BotOpError::host_not_ready()),
        }

        let sidecar_res = self.core.with_effects(|effects| {
            db::check_db_sidecars_with_mode(
                effects,
                &self.core.directory,
                MAIL_DB,
                self.core.sidecar_mode,
            )
        });
        if sidecar_res.is_err() {
            return Err(BotOpError::host_not_ready());
        }

        let canon_dir = strip_windows_verbatim(
            fs::canonicalize(&self.core.directory).map_err(|_| BotOpError::host_not_ready())?,
        );
        let db_path = canon_dir.join(MAIL_DB);
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| BotOpError::host_not_ready())?;

        conn.busy_timeout(Duration::from_millis(READONLY_BUSY_MS))
            .map_err(|_| BotOpError::host_not_ready())?;
        conn.execute_batch("PRAGMA trusted_schema = OFF;\nPRAGMA query_only = ON;")
            .map_err(|_| BotOpError::host_not_ready())?;
        Ok(conn)
    }
}

pub(crate) fn make_host_mail_ops<E: PlatformEffects>(core: &LiveCore<E>) -> Arc<dyn HostMailOps> {
    Arc::new(LiveBotMailOps::new(core))
}

#[derive(Clone, Copy)]
struct MsgCols {
    has_thread_id: bool,
    has_from_address: bool,
    has_from_display_name: bool,
    has_snippet: bool,
    has_has_body: bool,
    has_body_complete: bool,
    has_has_attachments: bool,
    has_attachments_json: bool,
    has_to_json: bool,
    has_is_draft: bool,
    has_text_body: bool,
    has_html_body: bool,
    has_snooze: bool,
    has_gmail_messages: bool,
    has_gmail_id: bool,
}

impl MsgCols {
    fn detect(conn: &Connection) -> Self {
        let mut cols = HashSet::new();
        if let Ok(mut stmt) = conn.prepare_cached("PRAGMA main.table_info(messages)") {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    if let Ok(name) = row.get::<_, String>(1) {
                        cols.insert(name.to_ascii_lowercase());
                    }
                }
            }
        }
        let has_gmail_id = cols.contains("gmail_id");
        Self {
            has_thread_id: cols.contains("thread_id"),
            has_from_address: cols.contains("from_address"),
            has_from_display_name: cols.contains("from_display_name"),
            has_snippet: cols.contains("snippet"),
            has_has_body: cols.contains("has_body"),
            has_body_complete: cols.contains("body_complete"),
            has_has_attachments: cols.contains("has_attachments"),
            has_attachments_json: cols.contains("attachments_json"),
            has_to_json: cols.contains("to_json"),
            has_is_draft: cols.contains("is_draft"),
            has_text_body: cols.contains("text_body"),
            has_html_body: cols.contains("html_body"),
            has_snooze: db::has_table(conn, "snooze"),
            has_gmail_messages: has_gmail_id && db::has_table(conn, "gmail_messages"),
            has_gmail_id,
        }
    }

    fn summary_select_exprs(&self) -> String {
        let from_addr_expr = if self.has_from_address {
            "from_address"
        } else {
            "NULL AS from_address"
        };
        let from_name_expr = if self.has_from_display_name {
            "from_display_name"
        } else {
            "NULL AS from_display_name"
        };
        let snippet_expr = if self.has_snippet {
            "COALESCE(snippet, '')"
        } else {
            "'' AS snippet"
        };
        let has_body_expr = if self.has_has_body {
            "has_body"
        } else {
            "NULL AS has_body"
        };
        let body_complete_expr = if self.has_body_complete {
            "COALESCE(body_complete, 0)"
        } else {
            "0 AS body_complete"
        };
        let has_att_expr = if self.has_has_attachments {
            "COALESCE(has_attachments, 0)"
        } else {
            "0 AS has_attachments"
        };
        let att_json_expr = if self.has_attachments_json {
            "COALESCE(attachments_json, '[]')"
        } else {
            "'[]' AS attachments_json"
        };
        let snoozed_expr = if self.has_snooze {
            let thread_expr = if self.has_thread_id {
                "COALESCE(NULLIF(m.thread_id, ''), m.id)"
            } else {
                "m.id"
            };
            format!(
                "EXISTS (
                    SELECT 1 FROM main.snooze s
                    WHERE s.account_id COLLATE BINARY = m.account_id
                      AND s.thread_id COLLATE BINARY = {thread_expr}
                      AND s.until_iso COLLATE BINARY > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                ) AS snoozed"
            )
        } else {
            "0 AS snoozed".to_owned()
        };
        let text_present_expr = if self.has_text_body {
            "COALESCE(length(m.text_body), 0) > 0"
        } else {
            "0"
        };
        let html_present_expr = if self.has_html_body {
            "COALESCE(length(m.html_body), 0) > 0"
        } else {
            "0"
        };
        format!(
            "m.id, m.account_id, m.folder_path, COALESCE(m.subject, ''),
             COALESCE(m.from_addr, ''), {from_addr_expr}, {from_name_expr},
             COALESCE(m.date_iso, ''), {snippet_expr}, COALESCE(m.unread, 0),
             {has_body_expr}, {body_complete_expr}, {has_att_expr}, {att_json_expr},
             {snoozed_expr}, ({text_present_expr} OR {html_present_expr}) AS has_text_or_html"
        )
    }
}

fn has_col(conn: &Connection, table: &str, col: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1, 'main') WHERE name = ?2 COLLATE NOCASE)",
        params![table, col],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn trim_utf8(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), true)
}

fn parse_attachments_array(raw: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<(CachedMessageSummary, Vec<Value>)> {
    let message_id: String = row.get(0)?;
    let account_id: String = row.get(1)?;
    let folder_id: String = row.get(2)?;
    let raw_subject: String = row.get(3)?;
    let from_addr: String = row.get(4)?;
    let from_address: Option<String> = row.get(5)?;
    let from_display_name: Option<String> = row.get(6)?;
    let date_iso: String = row.get(7)?;
    let raw_snippet: String = row.get(8)?;
    let unread = row.get::<_, i64>(9).unwrap_or(0) != 0;
    let has_body_flag: Option<i64> = row.get(10)?;
    let body_complete = row.get::<_, i64>(11).unwrap_or(0) != 0;
    let has_att_col = row.get::<_, i64>(12).unwrap_or(0) != 0;
    let att_json: String = row.get(13)?;
    let snoozed = row.get::<_, i64>(14).unwrap_or(0) != 0;
    let has_text_or_html = row.get::<_, i64>(15).unwrap_or(0) != 0;

    let raw_from = db::sender_preview(from_addr, from_address, from_display_name);
    let (subject, subj_cut) = trim_utf8(&raw_subject, SUBJECT_BYTES);
    let (from, from_cut) = trim_utf8(&raw_from, SENDER_BYTES);
    let (snippet, snip_cut) = trim_utf8(&raw_snippet, SNIPPET_BYTES);

    let atts = parse_attachments_array(&att_json);
    let attachment_count = atts.len();
    let has_attachments = has_att_col || attachment_count > 0;
    let body_cached = has_body_flag.is_some_and(|v| v != 0) || body_complete || has_text_or_html;

    let summary = CachedMessageSummary {
        message_id,
        account_id,
        folder_id,
        subject,
        from,
        date: (!date_iso.trim().is_empty()).then_some(date_iso),
        snippet,
        unread,
        body_cached,
        has_attachments,
        attachment_count,
        snoozed,
        field_truncation: subj_cut || from_cut || snip_cut,
    };
    Ok((summary, atts))
}

fn parse_attachment_item(index: usize, item: &Value) -> CachedAttachmentInfo {
    let filename = item
        .get("filename")
        .or_else(|| item.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mime_type = item
        .get("mimeType")
        .or_else(|| item.get("contentType"))
        .or_else(|| item.get("mime"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");
    let size = item
        .get("size")
        .or_else(|| item.get("bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let inline = item
        .get("inline")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            item.get("disposition")
                .and_then(Value::as_str)
                .is_some_and(|d| d.eq_ignore_ascii_case("inline"))
        });

    CachedAttachmentInfo {
        index,
        filename: trim_utf8(filename, SENDER_BYTES).0,
        mime_type: trim_utf8(mime_type, 120).0,
        size,
        inline,
    }
}

fn parse_to_list(to_json_raw: &str) -> Vec<String> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(to_json_raw) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| match item {
            Value::String(s) => (!s.trim().is_empty()).then_some(s),
            Value::Object(obj) => {
                let addr = obj
                    .get("address")
                    .or_else(|| obj.get("email"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if addr.is_empty() {
                    (!name.is_empty()).then(|| name.to_owned())
                } else if name.is_empty() {
                    Some(addr.to_owned())
                } else {
                    Some(format!("{name} <{addr}>"))
                }
            }
            _ => None,
        })
        .collect()
}

fn load_folder_sync_meta(
    conn: &Connection,
    account_id: &str,
) -> Result<Vec<FolderSyncMeta>, BotOpError> {
    if !db::has_table(conn, "folders") {
        return Ok(Vec::new());
    }
    let synced_col = if has_col(conn, "folders", "synced_at") {
        "synced_at"
    } else {
        "NULL AS synced_at"
    };
    let done_col = if has_col(conn, "folders", "initial_sync_done") {
        "COALESCE(initial_sync_done, 1)"
    } else {
        "1 AS initial_sync_done"
    };
    let sql = format!(
        "SELECT {synced_col}, {done_col}
         FROM main.folders
         WHERE account_id COLLATE BINARY = ?1
           AND path COLLATE BINARY NOT LIKE '__%'"
    );
    let mut stmt = conn.prepare(&sql).map_err(|_| BotOpError::internal())?;
    let rows = stmt
        .query_map([account_id], |row| {
            let synced_at_ms = row.get::<_, Option<i64>>(0)?.filter(|t| *t > 0);
            let window_done = row.get::<_, i64>(1).unwrap_or(1) != 0;
            Ok(FolderSyncMeta {
                synced_at_ms,
                window_done,
                sync_horizon_days: SYNC_WINDOW_DAYS as i64,
            })
        })
        .map_err(|_| BotOpError::internal())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| BotOpError::internal())
}

fn load_cache_stats(conn: &Connection, account_id: &str) -> Result<AccountCacheStats, BotOpError> {
    if !db::has_table(conn, "messages") {
        return Ok(AccountCacheStats::default());
    }
    let body_expr = if has_col(conn, "messages", "body_complete") {
        "COALESCE(SUM(CASE WHEN COALESCE(body_complete, 0) != 0 THEN 1 ELSE 0 END), 0)"
    } else {
        "0"
    };
    let draft_filter = if has_col(conn, "messages", "is_draft") {
        "AND COALESCE(is_draft, 0) = 0"
    } else {
        ""
    };
    let sql = format!(
        "SELECT COUNT(*), {body_expr}
         FROM main.messages
         WHERE account_id COLLATE BINARY = ?1
           AND folder_path COLLATE BINARY != '__search__'
           {draft_filter}"
    );
    let (total, complete): (i64, i64) = conn
        .query_row(&sql, [account_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|_| BotOpError::internal())?;
    Ok(AccountCacheStats {
        total_messages: usize::try_from(total.max(0)).unwrap_or(usize::MAX),
        bodies_complete: usize::try_from(complete.max(0)).unwrap_or(usize::MAX),
    })
}

fn account_exists_in_db(conn: &Connection, account_id: &str) -> Result<bool, BotOpError> {
    if !db::has_table(conn, "accounts") {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)",
        [account_id],
        |row| row.get(0),
    )
    .map_err(|_| BotOpError::internal())
}

fn resolve_canonical_folder_paths(
    conn: &Connection,
    account_id: &str,
    bot_folder: &str,
) -> Result<Vec<String>, BotOpError> {
    if !db::has_table(conn, "folders") {
        return Ok(match bot_folder {
            "inbox" => vec!["INBOX".to_owned()],
            _ => Vec::new(),
        });
    }
    let wk_col = if has_col(conn, "folders", "well_known") {
        "COALESCE(well_known, '')"
    } else {
        "''"
    };
    let name_col = if has_col(conn, "folders", "name") {
        "COALESCE(name, '')"
    } else {
        "''"
    };
    let sql = format!(
        "SELECT path, {wk_col}, {name_col}
         FROM main.folders
         WHERE account_id COLLATE BINARY = ?1"
    );
    let mut stmt = conn.prepare(&sql).map_err(|_| BotOpError::internal())?;
    let rows = stmt
        .query_map([account_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| BotOpError::internal())?;

    let mut matched = Vec::new();
    let mut fallback_matched = Vec::new();
    for row in rows {
        let (path, wk_raw, name_raw) = row.map_err(|_| BotOpError::internal())?;
        let wk = wk_raw.trim().to_ascii_lowercase().replace(['-', '_'], "");
        let path_low = path.trim().to_ascii_lowercase();
        let name_low = name_raw.trim().to_ascii_lowercase();

        let wk_hit = match bot_folder {
            "inbox" => wk == "inbox",
            "sent" => matches!(wk.as_str(), "sent" | "sentitems"),
            "drafts" => matches!(wk.as_str(), "drafts" | "draft"),
            "archive" => matches!(wk.as_str(), "archive" | "all" | "allmail"),
            "trash" => matches!(wk.as_str(), "deleteditems" | "trash"),
            "spam" => matches!(wk.as_str(), "junkemail" | "spam" | "junk"),
            _ => false,
        };
        if wk_hit {
            matched.push(path);
            continue;
        }
        let name_hit = match bot_folder {
            "inbox" => path_low == "inbox",
            "sent" => {
                matches!(
                    path_low.as_str(),
                    "sent"
                        | "sent items"
                        | "sent mail"
                        | "[gmail]/sent mail"
                        | "[google mail]/sent mail"
                ) || matches!(name_low.as_str(), "sent" | "sent items" | "sent mail")
            }
            "drafts" => {
                matches!(
                    path_low.as_str(),
                    "drafts" | "draft" | "[gmail]/drafts" | "[google mail]/drafts"
                ) || matches!(name_low.as_str(), "drafts" | "draft")
            }
            "archive" => {
                matches!(
                    path_low.as_str(),
                    "archive" | "all mail" | "[gmail]/all mail" | "[google mail]/all mail"
                ) || matches!(name_low.as_str(), "archive" | "all mail")
            }
            "trash" => {
                matches!(
                    path_low.as_str(),
                    "trash" | "deleted items" | "[gmail]/trash" | "[google mail]/trash"
                ) || matches!(name_low.as_str(), "trash" | "deleted items")
            }
            "spam" => {
                matches!(
                    path_low.as_str(),
                    "spam" | "junk" | "junk email" | "[gmail]/spam" | "[google mail]/spam"
                ) || matches!(name_low.as_str(), "spam" | "junk" | "junk email")
            }
            _ => false,
        };
        if name_hit {
            fallback_matched.push(path);
        }
    }
    if matched.is_empty() {
        matched = fallback_matched;
    }
    Ok(matched)
}

fn format_epoch_ms_rfc3339(ms: u64) -> Option<String> {
    let ms_i64 = i64::try_from(ms).ok().filter(|&v| v > 0)?;
    jiff::Timestamp::from_millisecond(ms_i64)
        .ok()
        .map(|ts| ts.to_string())
}

fn resolve_ai_dir_for_ops<E: PlatformEffects>(core: &LiveCore<E>) -> PathBuf {
    #[cfg(not(test))]
    if let Some(dir) = std::env::var_os("MORROW_AI_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    core.directory.clone()
}

fn read_regular_json_bounded(path: &Path, max_bytes: usize) -> Result<Option<Value>, BotOpError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(BotOpError::new("STORE_UNAVAILABLE")),
    };
    if super::updater::is_reparse_or_symlink_meta(&meta) || !meta.is_file() {
        return Err(BotOpError::new("STORE_UNAVAILABLE"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return Err(BotOpError::new("STORE_UNAVAILABLE"));
        }
    }
    if meta.len() > max_bytes as u64 {
        return Err(BotOpError::new("STORE_UNAVAILABLE"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    super::handlers::apply_nofollow_flags(&mut opts);
    let file = opts
        .open(path)
        .map_err(|_| BotOpError::new("STORE_UNAVAILABLE"))?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| BotOpError::new("STORE_UNAVAILABLE"))?;
    if buf.len() > max_bytes {
        return Err(BotOpError::new("STORE_UNAVAILABLE"));
    }
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|_| BotOpError::new("STORE_UNAVAILABLE"))
}

fn normalize_addr_bare(raw: &str) -> String {
    db::bare_address(raw)
}

fn account_allows_from_address(
    primary_email: &str,
    send_as_json: Option<&str>,
    requested_from: &str,
) -> bool {
    let target = normalize_addr_bare(requested_from);
    if target.is_empty() {
        return false;
    }
    if target == normalize_addr_bare(primary_email) {
        return true;
    }
    let Some(raw_list) = send_as_json else {
        return false;
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw_list) else {
        return false;
    };
    items.iter().any(|entry| {
        entry
            .get("email")
            .or_else(|| entry.get("address"))
            .and_then(Value::as_str)
            .or_else(|| entry.as_str())
            .is_some_and(|candidate| normalize_addr_bare(candidate) == target)
    })
}

fn map_mail_action_receipt(
    receipt: &str,
    error: Option<String>,
    undo_op_id: Option<String>,
    action_id: &str,
    generation: u64,
) -> MailActionOutcome {
    let state = match receipt {
        "completed" => MailActionState::Completed,
        "failed" => MailActionState::Failed,
        "superseded" => MailActionState::Superseded,
        "not_attempted" => MailActionState::NotAttempted,
        _ => MailActionState::Unknown,
    };
    MailActionOutcome {
        state,
        action_id: Some(action_id.to_owned()),
        generation: Some(generation),
        undo_op_id: (state == MailActionState::Completed)
            .then_some(undo_op_id)
            .flatten(),
        error_code: error,
        warning: None,
    }
}

impl<E: PlatformEffects> HostMailOps for LiveBotMailOps<E> {
    fn app_version(&self) -> &str {
        app_package_version()
    }

    fn account_exists(&self, account_id: &str) -> Result<bool, BotOpError> {
        self.with_ro_mail_conn(|conn| account_exists_in_db(conn, account_id))
    }

    fn message_exists(&self, account_id: &str, message_id: &str) -> Result<bool, BotOpError> {
        self.with_ro_mail_conn(|conn| {
            if !db::has_table(conn, "messages") {
                return Ok(false);
            }
            conn.query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM main.messages
                    WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2
                )",
                params![message_id, account_id],
                |row| row.get(0),
            )
            .map_err(|_| BotOpError::internal())
        })
    }

    fn list_accounts(&self) -> Result<Vec<BotAccountInfo>, BotOpError> {
        self.with_ro_mail_conn(|conn| {
        if !db::has_table(conn, "accounts") {
            return Ok(Vec::new());
        }

        let display_col = if has_col(&conn, "accounts", "display_name") {
            "COALESCE(display_name, '')"
        } else {
            "''"
        };
        let label_col = if has_col(&conn, "accounts", "label") {
            "COALESCE(label, '')"
        } else {
            "''"
        };
        let profile_col = if has_col(&conn, "accounts", "profile") {
            "COALESCE(profile, 'custom')"
        } else {
            "'custom'"
        };
        let auth_kind_col = if has_col(&conn, "accounts", "auth_kind") {
            "COALESCE(auth_kind, 'password')"
        } else {
            "'password'"
        };
        let transport_col = if has_col(&conn, "accounts", "mail_transport") {
            "COALESCE(mail_transport, 'imap')"
        } else {
            "'imap'"
        };
        let auth_error_col = if has_col(&conn, "accounts", "auth_error") {
            "COALESCE(auth_error, '')"
        } else {
            "''"
        };
        let order_col = if has_col(&conn, "accounts", "created_at") {
            "ORDER BY created_at ASC, id ASC"
        } else {
            "ORDER BY id ASC"
        };

        let runtime_reauth: HashSet<String> = self.core.with_state(|state| {
            state
                .bg_accounts
                .iter()
                .filter(|(_, bg)| bg.needs_auth)
                .map(|(id, _)| id.clone())
                .collect()
        });

        let sql = format!(
            "SELECT id, COALESCE(email, ''), {display_col}, {label_col}, {profile_col},
                    {auth_kind_col}, {transport_col}, {auth_error_col}
             FROM main.accounts
             {order_col}"
        );
        let mut stmt = conn.prepare(&sql).map_err(|_| BotOpError::internal())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            })
            .map_err(|_| BotOpError::internal())?;

        let mut out = Vec::new();
        for row in rows {
            let (account_id, email, display, label, profile, auth_kind, transport, auth_error) =
                row.map_err(|_| BotOpError::internal())?;
            let display_name = if !display.trim().is_empty() {
                display
            } else if !label.trim().is_empty() {
                label
            } else {
                email.clone()
            };
            let provider = if !profile.trim().is_empty() && profile.trim() != "custom" {
                profile
            } else if !transport.trim().is_empty() {
                transport
            } else {
                "imap".to_owned()
            };
            let needs_reauth =
                !auth_error.trim().is_empty() || runtime_reauth.contains(&account_id);
            out.push(BotAccountInfo {
                account_id,
                email,
                display_name,
                provider,
                auth_kind: if auth_kind.trim().is_empty() {
                    "password".to_owned()
                } else {
                    auth_kind
                },
                reauthentication: if needs_reauth {
                    "needs_reauth".to_owned()
                } else {
                    "not_observed".to_owned()
                },
            });
        }
        Ok(out)
        })
    }

    fn list_cached_messages(
        &self,
        account_id: &str,
        folder: &str,
        limit: usize,
    ) -> Result<CachedMessageList, BotOpError> {
        self.with_ro_mail_conn(|conn| {
        if !account_exists_in_db(conn, account_id)? {
            return Err(BotOpError::not_found());
        }
        let folders = load_folder_sync_meta(&conn, account_id)?;
        let cache_stats = load_cache_stats(&conn, account_id)?;
        if !db::has_table(&conn, "messages") {
            return Ok(CachedMessageList {
                items: Vec::new(),
                more_available: false,
                warnings: Vec::new(),
                folders,
                cache_stats,
            });
        }

        let capped_limit = limit.clamp(1, MAX_LIMIT);
        let folder_paths = resolve_canonical_folder_paths(&conn, account_id, folder)?;
        let cols = MsgCols::detect(&conn);
        if folder_paths.is_empty() && !(folder == "drafts" && cols.has_is_draft) {
            return Ok(CachedMessageList {
                items: Vec::new(),
                more_available: false,
                warnings: Vec::new(),
                folders,
                cache_stats,
            });
        }

        let select_cols = cols.summary_select_exprs();
        let mut bindings: Vec<SqlValue> = Vec::new();
        bindings.push(SqlValue::Text(account_id.to_owned()));

        let mut folder_conds = Vec::new();
        if !folder_paths.is_empty() {
            let mut placeholders = Vec::with_capacity(folder_paths.len());
            for fp in folder_paths {
                bindings.push(SqlValue::Text(fp));
                placeholders.push(format!("?{}", bindings.len()));
            }
            folder_conds.push(format!(
                "m.folder_path COLLATE BINARY IN ({})",
                placeholders.join(", ")
            ));
        }
        let scope_sql = if folder == "drafts" && cols.has_is_draft {
            if folder_conds.is_empty() {
                "COALESCE(m.is_draft, 0) = 1".to_owned()
            } else {
                format!("({} OR COALESCE(m.is_draft, 0) = 1)", folder_conds[0])
            }
        } else {
            let Some(folder_cond) = folder_conds.into_iter().next() else {
                return Ok(CachedMessageList {
                    items: Vec::new(),
                    more_available: false,
                    warnings: Vec::new(),
                    folders,
                    cache_stats,
                });
            };
            let mut parts = vec![folder_cond];
            if cols.has_is_draft {
                parts.push("COALESCE(m.is_draft, 0) = 0".to_owned());
            }
            if folder == "inbox" && cols.has_gmail_messages && cols.has_gmail_id {
                parts.push(
                    "NOT EXISTS (
                        SELECT 1 FROM main.gmail_messages gm
                        WHERE gm.account_id COLLATE BINARY = m.account_id
                          AND gm.provider_id COLLATE BINARY = m.gmail_id
                          AND json_valid(gm.labels_json)
                          AND json_type(gm.labels_json) = 'array'
                          AND EXISTS (
                              SELECT 1 FROM json_each(gm.labels_json) je
                              WHERE je.value IN ('TRASH', 'SPAM')
                          )
                    )"
                    .to_owned(),
                );
            }
            parts.join(" AND ")
        };

        bindings.push(SqlValue::Integer((capped_limit + 1) as i64));
        let limit_idx = bindings.len();

        let sql = format!(
            "SELECT {select_cols}
             FROM main.messages m
             WHERE m.account_id COLLATE BINARY = ?1
               AND m.folder_path COLLATE BINARY != '__search__'
               AND ({scope_sql})
             ORDER BY m.list_sort_ts DESC, m.id COLLATE BINARY ASC
             LIMIT ?{limit_idx}"
        );
        let mut stmt = conn.prepare(&sql).map_err(|_| BotOpError::internal())?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bindings), map_summary_row)
            .map_err(|_| BotOpError::internal())?;

        let mut items = Vec::with_capacity(capped_limit + 1);
        for row in rows {
            let (summary, _) = row.map_err(|_| BotOpError::internal())?;
            items.push(summary);
        }
        let more_available = items.len() > capped_limit;
        items.truncate(capped_limit);

        Ok(CachedMessageList {
            items,
            more_available,
            warnings: Vec::new(),
            folders,
            cache_stats,
        })
        })
    }

    fn search_cached_messages(
        &self,
        account_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<CachedMessageList, BotOpError> {
        self.with_ro_mail_conn(|conn| {
        if !account_exists_in_db(conn, account_id)? {
            return Err(BotOpError::not_found());
        }
        let folders = load_folder_sync_meta(&conn, account_id)?;
        let cache_stats = load_cache_stats(&conn, account_id)?;
        if !db::has_table(&conn, "messages") {
            return Ok(CachedMessageList {
                items: Vec::new(),
                more_available: false,
                warnings: vec!["LOCAL_SEARCH_ONLY".to_owned()],
                folders,
                cache_stats,
            });
        }

        let capped_limit = limit.clamp(1, MAX_LIMIT);
        db::register_sqlite_functions(&conn).map_err(|_| BotOpError::internal())?;
        let search_reply = db::handle_search_with_db(
            &conn,
            &json!({
                "accountId": account_id,
                "query": query,
                "limit": (capped_limit + 1).min(100),
            }),
        )
        .map_err(|err| {
            let code = err["error"]["code"].as_str().unwrap_or("");
            match code {
                "search_scope" => BotOpError::not_found(),
                "search_invalid" => BotOpError::invalid_request(),
                _ => BotOpError::internal(),
            }
        })?;

        let raw_arr = search_reply.as_array().cloned().unwrap_or_default();
        let more_available = raw_arr.len() > capped_limit;
        let ids: Vec<String> = raw_arr
            .into_iter()
            .take(capped_limit)
            .filter_map(|item| {
                item.get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect();

        let cols = MsgCols::detect(&conn);
        let select_cols = cols.summary_select_exprs();
        let detail_sql = format!(
            "SELECT {select_cols}
             FROM main.messages m
             WHERE m.account_id COLLATE BINARY = ?1 AND m.id COLLATE BINARY = ?2
             LIMIT 1"
        );
        let mut stmt = conn
            .prepare(&detail_sql)
            .map_err(|_| BotOpError::internal())?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some((summary, _)) = stmt
                .query_row(params![account_id, id], map_summary_row)
                .optional()
                .map_err(|_| BotOpError::internal())?
            {
                items.push(summary);
            }
        }

        Ok(CachedMessageList {
            items,
            more_available,
            warnings: vec!["LOCAL_SEARCH_ONLY".to_owned()],
            folders,
            cache_stats,
        })
        })
    }

    fn get_cached_message(
        &self,
        account_id: &str,
        message_id: &str,
        max_body_bytes: usize,
        include_attachment_names: bool,
    ) -> Result<CachedMessageDetail, BotOpError> {
        self.with_ro_mail_conn(|conn| {
        if !account_exists_in_db(conn, account_id)? {
            return Err(BotOpError::not_found());
        }
        if !db::has_table(&conn, "messages") {
            return Err(BotOpError::not_found());
        }
        let cols = MsgCols::detect(&conn);
        let select_cols = cols.summary_select_exprs();
        let to_expr = if cols.has_to_json {
            "COALESCE(m.to_json, '[]')"
        } else {
            "'[]' AS to_json"
        };
        let text_expr = if cols.has_text_body {
            "m.text_body"
        } else {
            "NULL AS text_body"
        };
        let html_expr = if cols.has_html_body {
            "m.html_body"
        } else {
            "NULL AS html_body"
        };
        let sql = format!(
            "SELECT {select_cols}, {to_expr}, {text_expr}, {html_expr}, {body_complete_sel}
             FROM main.messages m
             WHERE m.account_id COLLATE BINARY = ?1 AND m.id COLLATE BINARY = ?2
             LIMIT 1",
            body_complete_sel = if cols.has_body_complete {
                "COALESCE(m.body_complete, 0)"
            } else {
                "0"
            }
        );

        let row_opt = conn
            .query_row(&sql, params![account_id, message_id], |row| {
                let (summary, atts) = map_summary_row(row)?;
                let to_raw: String = row.get(16)?;
                let text_body: Option<String> = row.get(17)?;
                let html_body: Option<String> = row.get(18)?;
                let body_complete = row.get::<_, i64>(19).unwrap_or(0) != 0;
                Ok((summary, atts, to_raw, text_body, html_body, body_complete))
            })
            .optional()
            .map_err(|_| BotOpError::internal())?;

        let Some((summary, atts, to_raw, text_body, html_body, body_complete)) = row_opt else {
            return Err(BotOpError::not_found());
        };

        let clamped_body_cap = max_body_bytes.clamp(1, MAX_BODY_BYTES);
        let raw_text = if let Some(tb) = text_body.filter(|s| !s.is_empty()) {
            tb
        } else if let Some(hb) = html_body.filter(|s| !s.is_empty()) {
            fts_sync::strip_html_to_text(&hb, clamped_body_cap.saturating_add(4096))
        } else {
            String::new()
        };
        let (body_text, body_cut) = trim_utf8(&raw_text, clamped_body_cap);
        let returned_bytes = body_text.len();

        let attachments = include_attachment_names.then(|| {
            atts.iter()
                .enumerate()
                .map(|(idx, item)| parse_attachment_item(idx, item))
                .collect()
        });

        let folders = load_folder_sync_meta(&conn, account_id)?;
        let cache_stats = load_cache_stats(&conn, account_id)?;

        Ok(CachedMessageDetail {
            summary,
            to: parse_to_list(&to_raw),
            attachments,
            body: CachedBody {
                kind: "text".to_owned(),
                text: body_text,
                complete: body_complete && !body_cut,
                truncated: body_cut,
                returned_bytes,
            },
            warnings: Vec::new(),
            folders,
            cache_stats,
        })
        })
    }

    fn get_cached_attachment_meta(
        &self,
        account_id: &str,
        message_id: &str,
        index: usize,
    ) -> Result<CachedAttachmentInfo, BotOpError> {
        self.with_ro_mail_conn(|conn| {
        if !account_exists_in_db(conn, account_id)?
            || !db::has_table(&conn, "messages")
            || !has_col(&conn, "messages", "attachments_json")
        {
            return Err(BotOpError::not_found());
        }
        let att_json_opt: Option<String> = conn
            .query_row(
                "SELECT COALESCE(attachments_json, '[]')
                 FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
                 LIMIT 1",
                params![account_id, message_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BotOpError::internal())?;
        let Some(att_json) = att_json_opt else {
            return Err(BotOpError::not_found());
        };
        let atts = parse_attachments_array(&att_json);
        let Some(item) = atts.get(index) else {
            return Err(BotOpError::attachment_not_in_cache());
        };
        Ok(parse_attachment_item(index, item))
        })
    }

    fn get_account_health(&self, account_id: &str) -> Result<AccountHealthSnapshot, BotOpError> {
        let (auth_err, folders, cache_stats) = self.with_ro_mail_conn(|conn| {
            if !db::has_table(conn, "accounts") {
                return Err(BotOpError::not_found());
            }
            let auth_err_col = if has_col(conn, "accounts", "auth_error") {
                "COALESCE(auth_error, '')"
            } else {
                "''"
            };
            let auth_err_opt: Option<String> = conn
                .query_row(
                    &format!(
                        "SELECT {auth_err_col} FROM main.accounts WHERE id COLLATE BINARY = ?1 LIMIT 1"
                    ),
                    [account_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| BotOpError::internal())?;
            let Some(auth_err) = auth_err_opt else {
                return Err(BotOpError::not_found());
            };

            let folders = load_folder_sync_meta(conn, account_id)?;
            let cache_stats = load_cache_stats(conn, account_id)?;
            Ok((auth_err, folders, cache_stats))
        })?;

        let now_ms = super::now_epoch_ms();
        let (bg_needs_auth, paused_ms, last_poll_ms, failures, any_error, any_syncing) =
            self.core.with_state(|state| {
                let bg = state.bg_accounts.get(account_id);
                let mut err = false;
                let mut syncing = false;
                for ((acct, _folder), sync_val) in &state.sync_states {
                    if acct == account_id {
                        match sync_val.get("status").and_then(Value::as_str) {
                            Some("error") => err = true,
                            Some("syncing") => syncing = true,
                            _ => {}
                        }
                    }
                }
                match bg {
                    Some(b) => (
                        b.needs_auth,
                        b.paused_until_ms.max(b.backoff_until_ms),
                        b.last_poll_at_ms,
                        b.consecutive_failures,
                        err,
                        syncing,
                    ),
                    None => (false, 0, 0, 0, err, syncing),
                }
            });

        let needs_reauth = !auth_err.trim().is_empty() || bg_needs_auth;
        let paused_until = (paused_ms > now_ms)
            .then(|| format_epoch_ms_rfc3339(paused_ms))
            .flatten();
        let max_folder_sync_ms = folders
            .iter()
            .filter_map(|f| f.synced_at_ms.filter(|&v| v > 0))
            .max()
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0);
        let last_observed_at = format_epoch_ms_rfc3339(last_poll_ms.max(max_folder_sync_ms));

        let sync_state = if needs_reauth {
            "needs_reauth"
        } else if paused_until.is_some() {
            "paused"
        } else if failures > 0 || any_error {
            "error"
        } else if any_syncing {
            "syncing"
        } else {
            "ok"
        };

        Ok(AccountHealthSnapshot {
            sync_state: sync_state.to_owned(),
            last_observed_at,
            paused_until,
            needs_reauth,
            folders,
            cache_stats,
        })
    }

    fn list_agent_proposals(
        &self,
        account_id: &str,
        limit: usize,
    ) -> Result<AgentProposalList, BotOpError> {
        self.with_ro_mail_conn(|conn| {
            if !account_exists_in_db(conn, account_id)? {
                return Err(BotOpError::not_found());
            }
            Ok(())
        })?;

        let ai_dir = resolve_ai_dir_for_ops(&self.core);
        let agent_path = ai_dir.join("agent.json");
        let Some(agent_val) = read_regular_json_bounded(&agent_path, MAX_AGENT_STORE_BYTES)? else {
            return Ok(AgentProposalList::default());
        };
        let Some(proposals) = agent_val.get("proposals").and_then(Value::as_array) else {
            return Ok(AgentProposalList::default());
        };

        let capped_limit = limit.clamp(1, MAX_LIMIT);
        let mut items = Vec::with_capacity(capped_limit);
        let mut more_available = false;

        for prop in proposals {
            if prop.get("status").and_then(Value::as_str) != Some("pending") {
                continue;
            }
            if prop.get("accountId").and_then(Value::as_str) != Some(account_id) {
                continue;
            }
            let Some(proposal_id) = prop
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(message_id) = prop
                .get("messageId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if items.len() >= capped_limit {
                more_available = true;
                break;
            }
            let created_at = prop
                .get("createdAt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            items.push(AgentProposalItem {
                proposal_id: proposal_id.to_owned(),
                account_id: account_id.to_owned(),
                message_id: message_id.to_owned(),
                created_at,
            });
        }

        Ok(AgentProposalList {
            items,
            more_available,
        })
    }

    fn validate_send_request(&self, account_id: &str, req: &SendMailReq) -> Result<(), BotOpError> {
        self.ensure_not_quiescent()?;
        self.with_ro_mail_conn(|conn| {
        if !db::has_table(conn, "accounts") {
            return Err(BotOpError::not_found());
        }
        let send_as_col = if has_col(&conn, "accounts", "send_as_json") {
            "send_as_json"
        } else {
            "NULL AS send_as_json"
        };
        let row_opt: Option<(String, Option<String>)> = conn
            .query_row(
                &format!("SELECT COALESCE(email, ''), {send_as_col} FROM main.accounts WHERE id COLLATE BINARY = ?1 LIMIT 1"),
                [account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| BotOpError::internal())?;
        let Some((primary_email, send_as_json)) = row_opt else {
            return Err(BotOpError::not_found());
        };
        if req.subject.contains(['\r', '\n']) {
            return Err(BotOpError::invalid_request());
        }
        if let Some(ref requested_from) = req.from_address {
            if !account_allows_from_address(&primary_email, send_as_json.as_deref(), requested_from)
            {
                return Err(BotOpError::send_rejected(None));
            }
        }
        if let Some(ref reply_msg_id) = req.in_reply_to_message_id {
            if !db::has_table(&conn, "messages") {
                return Err(BotOpError::not_found());
            }
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2)",
                    params![account_id, reply_msg_id],
                    |row| row.get(0),
                )
                .map_err(|_| BotOpError::internal())?;
            if !exists {
                return Err(BotOpError::not_found());
            }
        }
        Ok(())
        })
    }

    fn send_mail(&self, account_id: &str, req: SendMailReq) -> Result<SendMailOutcome, BotOpError> {
        self.ensure_not_quiescent()?;

        let (default_from, reply_rfc_id, reply_thread_id, reply_refs) =
            self.with_ro_mail_conn(|conn| {
            let email: Option<String> = if db::has_table(conn, "accounts") {
                conn.query_row(
                    "SELECT COALESCE(email, '') FROM main.accounts WHERE id COLLATE BINARY = ?1 LIMIT 1",
                    [account_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| BotOpError::internal())?
            } else {
                None
            };
            let Some(primary_email) = email else {
                return Err(BotOpError::not_found());
            };
            let reply_meta = if let Some(ref reply_msg_id) = req.in_reply_to_message_id {
                if !db::has_table(&conn, "messages") {
                    return Err(BotOpError::not_found());
                }
                let rfc_col = if has_col(&conn, "messages", "rfc_message_id") {
                    "rfc_message_id"
                } else {
                    "NULL AS rfc_message_id"
                };
                let thread_col = if has_col(&conn, "messages", "thread_id") {
                    "NULLIF(thread_id, '')"
                } else {
                    "NULL AS thread_id"
                };
                let hdr_col = if has_col(&conn, "messages", "recipient_headers_json") {
                    "recipient_headers_json"
                } else {
                    "NULL AS recipient_headers_json"
                };
                let sql = format!(
                    "SELECT {rfc_col}, {thread_col}, {hdr_col}
                     FROM main.messages
                     WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
                     LIMIT 1"
                );
                let found: Option<(Option<String>, Option<String>, Option<String>)> = conn
                    .query_row(&sql, params![account_id, reply_msg_id], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })
                    .optional()
                    .map_err(|_| BotOpError::internal())?;
                let Some((rfc_id, tid, hdr_json)) = found else {
                    return Err(BotOpError::not_found());
                };
                let refs_str = hdr_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.get("references").and_then(Value::as_array).cloned())
                    .map(|arr| {
                        let mut parts: Vec<String> = arr
                            .into_iter()
                            .filter_map(|v| {
                                v.as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                            })
                            .collect();
                        if let Some(ref rfc) =
                            rfc_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                        {
                            if !parts.iter().any(|p| p == rfc) {
                                parts.push((*rfc).to_owned());
                            }
                        }
                        parts.join(" ")
                    })
                    .or_else(|| rfc_id.clone());
                (rfc_id, tid, refs_str)
            } else {
                (None, None, None)
            };
            Ok((primary_email, reply_meta.0, reply_meta.1, reply_meta.2))
        })?;

        let _user_permit = self.core.sync_coordinator.acquire_user(account_id);
        let _bg_tick = self
            .core
            .enter_bg_db_tick()
            .ok_or_else(BotOpError::host_not_ready)?;
        let _active_guard = ActiveSpokeGuard::enter(&self.core.active_spokes);
        self.core.release_cached_db_for_write();

        let from_used = req
            .from_address
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_from);
        let request_id = format!("bot:{}", morrow_mail_engine::storage::random_hex(12));
        let mut payload = json!({
            "accountId": account_id,
            "fromAddress": from_used,
            "to": req.to,
            "cc": req.cc,
            "bcc": req.bcc,
            "subject": req.subject,
            "text": req.body_text,
            "body": "",
            "requestId": request_id,
        });
        if let Some(obj) = payload.as_object_mut() {
            if let Some(rfc) = reply_rfc_id.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("inReplyTo".to_owned(), json!(rfc));
            }
            if let Some(tid) = reply_thread_id.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("threadId".to_owned(), json!(tid));
            }
            if let Some(refs) = reply_refs.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("references".to_owned(), json!(refs));
            }
        }

        let mut host = CoreSpokeHost::new(&self.core, WindowKey::Main);
        let reply = morrow_mail_engine::transport::send_mail(&mut host, &payload);
        self.core.release_cached_db_for_write();

        if reply["value"]["success"] == true {
            fts_sync::sync_after_write(&self.core, "mail:send", &payload, &reply);
            self.core.with_session(|session| {
                let _ = session.broadcast("mail:emailsUpdated", json!({ "accountId": account_id }));
            });
            self.core.notify_event_wake();
            let message_id = reply["value"]["data"]["messageId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let accepted_recipients: Vec<String> = req
                .to
                .iter()
                .chain(&req.cc)
                .chain(&req.bcc)
                .cloned()
                .collect();
            let partial_warning = reply["value"]["data"]["warning"]
                .as_str()
                .map(str::to_owned)
                .filter(|s| !s.is_empty());
            return Ok(SendMailOutcome {
                message_id,
                from_address: from_used,
                accepted_recipients,
                rejected_recipients: Vec::new(),
                partial_warning,
            });
        }

        let delivery = reply["value"]["error"]["delivery"].as_str().unwrap_or("");
        let code = reply["value"]["error"]["code"].as_str().unwrap_or("");
        if delivery == "not_sent" || code == "invalid" {
            Err(BotOpError::send_rejected(None))
        } else {
            Err(BotOpError::send_outcome_unknown(None))
        }
    }

    fn apply_mail_action(
        &self,
        account_id: &str,
        action: MailActionKind,
        message_id: &str,
    ) -> Result<MailActionOutcome, BotOpError> {
        self.ensure_not_quiescent()?;
        let _bg_tick = self
            .core
            .enter_bg_db_tick()
            .ok_or_else(BotOpError::host_not_ready)?;
        let _active_guard = ActiveSpokeGuard::enter(&self.core.active_spokes);
        self.core.release_cached_db_for_write();

        let (channel, payload) = match action {
            MailActionKind::Archive => (
                "mail:archive",
                json!({
                    "accountId": account_id,
                    "emailId": message_id,
                }),
            ),
            MailActionKind::Trash => (
                "mail:delete",
                json!({
                    "accountId": account_id,
                    "emailId": message_id,
                    "moveToTrashOnly": true,
                }),
            ),
            MailActionKind::MarkRead(is_read) => (
                "mail:markRead",
                json!({
                    "accountId": account_id,
                    "emailId": message_id,
                    "isRead": is_read,
                }),
            ),
        };

        let mut host = CoreSpokeHost::new(&self.core, WindowKey::Main);
        let reply = morrow_mailbox_state::ipc::dispatch(&mut host, channel, &payload)
            .ok_or_else(BotOpError::unsupported_operation)?;
        self.core.release_cached_db_for_write();

        if reply["value"]["success"] != true {
            let err_code = reply["value"]["error"]["code"].as_str().unwrap_or("");
            return Err(match err_code {
                "email-gone" => BotOpError::not_found(),
                "mail_not_ready" | "mail_db" => BotOpError::host_not_ready(),
                _ => BotOpError::unsupported_operation(),
            });
        }

        fts_sync::sync_after_write(&self.core, channel, &payload, &reply);
        let data = &reply["value"]["data"];
        if let Some(outcome) = data["outcomes"].as_array().and_then(|arr| arr.first()) {
            let state = match outcome["status"].as_str().unwrap_or("") {
                "completed" => MailActionState::Completed,
                "failed" => MailActionState::Failed,
                "superseded" => MailActionState::Superseded,
                "not_attempted" => MailActionState::NotAttempted,
                _ => MailActionState::Unknown,
            };
            self.core.notify_event_wake();
            return Ok(MailActionOutcome {
                state,
                action_id: outcome["actionId"].as_str().map(ToOwned::to_owned),
                generation: outcome["generation"].as_u64(),
                undo_op_id: outcome["opId"].as_str().map(ToOwned::to_owned),
                error_code: None,
                warning: None,
            });
        }

        if let Some(pending) = data["pending"].as_array().and_then(|arr| arr.first()) {
            let action_id = pending["actionId"].as_str().map(ToOwned::to_owned);
            let generation = pending["generation"].as_u64();
            self.core.notify_action_wake();
            self.core.notify_event_wake();
            return Ok(MailActionOutcome {
                state: MailActionState::Pending,
                action_id,
                generation,
                undo_op_id: None,
                error_code: None,
                warning: None,
            });
        }

        Err(BotOpError::unsupported_operation())
    }

    fn poll_mail_action(
        &self,
        account_id: &str,
        message_id: &str,
        action_id: &str,
        generation: u64,
    ) -> Result<Option<MailActionOutcome>, BotOpError> {
        let Ok(res) = self.with_ro_mail_conn(|conn| {
        if !db::has_table(conn, "mail_actions") {
            return Ok(None);
        }
        struct PolledMailActionRow {
            phase: String,
            receipt: Option<String>,
            error: Option<String>,
            undo_op_id: Option<String>,
        }
        let gen_i64 = i64::try_from(generation).unwrap_or(i64::MAX);
        let row_opt: Option<PolledMailActionRow> = conn
            .query_row(
                "SELECT phase, receipt, error, undo_op_id
                 FROM main.mail_actions
                 WHERE id COLLATE BINARY = ?1
                   AND account_id COLLATE BINARY = ?2
                   AND message_id COLLATE BINARY = ?3
                   AND generation = ?4
                 LIMIT 1",
                params![action_id, account_id, message_id, gen_i64],
                |row| {
                    Ok(PolledMailActionRow {
                        phase: row.get(0)?,
                        receipt: row.get(1)?,
                        error: row.get(2)?,
                        undo_op_id: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|_| BotOpError::internal())?;
        let Some(polled) = row_opt else {
            return Ok(None);
        };
        if matches!(polled.phase.as_str(), "accepted" | "publishing") {
            return Ok(None);
        }
        let outcome = map_mail_action_receipt(
            polled.receipt.as_deref().unwrap_or(""),
            polled.error,
            polled.undo_op_id,
            action_id,
            generation,
        );
        Ok(Some(outcome))
        }) else {
            return Ok(None);
        };
        Ok(res)
    }
}

#[cfg(test)]
mod w8_rust_3_bot_tests {
    use super::*;

    #[test]
    fn msg_cols_detect_matches_schema_columns_and_tables() {
        let minimal = Connection::open_in_memory().unwrap();
        minimal
            .execute_batch(
                "CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, unread INTEGER);",
            )
            .unwrap();
        let min_cols = MsgCols::detect(&minimal);
        assert!(!min_cols.has_thread_id);
        assert!(!min_cols.has_from_address);
        assert!(!min_cols.has_from_display_name);
        assert!(!min_cols.has_snippet);
        assert!(!min_cols.has_has_body);
        assert!(!min_cols.has_body_complete);
        assert!(!min_cols.has_has_attachments);
        assert!(!min_cols.has_attachments_json);
        assert!(!min_cols.has_to_json);
        assert!(!min_cols.has_is_draft);
        assert!(!min_cols.has_text_body);
        assert!(!min_cols.has_html_body);
        assert!(!min_cols.has_snooze);
        assert!(!min_cols.has_gmail_id);
        assert!(!min_cols.has_gmail_messages);

        let full = Connection::open_in_memory().unwrap();
        full.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                Thread_ID TEXT,
                from_address TEXT,
                from_display_name TEXT,
                snippet TEXT,
                has_body INTEGER,
                body_complete INTEGER,
                has_attachments INTEGER,
                attachments_json TEXT,
                to_json TEXT,
                is_draft INTEGER,
                text_body TEXT,
                html_body TEXT,
                Gmail_ID TEXT
             );
             CREATE TABLE snooze (account_id TEXT, thread_id TEXT, until_iso TEXT);
             CREATE TABLE gmail_messages (id TEXT);",
        )
        .unwrap();
        let full_cols = MsgCols::detect(&full);
        assert!(full_cols.has_thread_id);
        assert!(full_cols.has_from_address);
        assert!(full_cols.has_from_display_name);
        assert!(full_cols.has_snippet);
        assert!(full_cols.has_has_body);
        assert!(full_cols.has_body_complete);
        assert!(full_cols.has_has_attachments);
        assert!(full_cols.has_attachments_json);
        assert!(full_cols.has_to_json);
        assert!(full_cols.has_is_draft);
        assert!(full_cols.has_text_body);
        assert!(full_cols.has_html_body);
        assert!(full_cols.has_snooze);
        assert!(full_cols.has_gmail_id);
        assert!(full_cols.has_gmail_messages);

        let partial = Connection::open_in_memory().unwrap();
        partial
            .execute_batch(
                "CREATE TABLE messages (id TEXT PRIMARY KEY, thread_id TEXT, snippet TEXT);
                 CREATE TABLE gmail_messages (id TEXT);",
            )
            .unwrap();
        let partial_cols = MsgCols::detect(&partial);
        assert!(partial_cols.has_thread_id);
        assert!(partial_cols.has_snippet);
        assert!(!partial_cols.has_gmail_id);
        assert!(!partial_cols.has_gmail_messages);
        assert!(!partial_cols.has_snooze);
    }
}
