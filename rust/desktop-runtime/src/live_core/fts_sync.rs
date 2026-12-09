use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use morrow_sqlite_fts::index_terms;
use morrow_updater_policy::quiescence;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;

use super::{db, LiveCore, PlatformEffects, MAIL_DB};

pub const CATCH_UP_BATCH_LIMIT: usize = 64;
pub const CATCH_UP_SLICE_BUDGET: Duration = Duration::from_millis(8);
pub const MAX_FTS_BODY_CHARS: usize = 200_000;
const MAX_FTS_HEADER_CHARS: usize = 16_384;
const RW_BUSY_TIMEOUT_MS: u64 = 5_000;
const FTS_TRANSIENT_SIDECAR_WAIT: Duration = Duration::from_millis(5_000);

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
            | "mail:send"
            | "mail:delete"
            | "mail:deleteBatch"
            | "mail:threadTrash"
            | "mail:modifyMessageLabels"
            | "mail:moveToFolder"
            | "mail:undoRemoval"
            | "mail:transferToLocal"
    )
}

pub(crate) fn sync_after_write<E: PlatformEffects>(
    core: &LiveCore<E>,
    channel: &str,
    payload: &Value,
    reply: &Value,
) {
    if !should_sync_after_spoke(channel) || reply["value"]["success"] != true {
        return;
    }
    if channel == "mail:transferToLocal" && reply["value"]["data"]["status"] != "moved" {
        return;
    }
    if core.with_state(|state| quiescence::admit(state.updater.gate_closed(), false).is_err()) {
        return;
    }
    let Ok(_gate) = core.fts_sync_gate.try_lock() else {
        core.fts_catch_up_clean
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return;
    };
    let mut conn = match open_mail_db_rw_for_fts(
        &*core.effects.lock().unwrap_or_else(|p| p.into_inner()),
        &core.directory,
        core.sidecar_mode,
        true,
    ) {
        Ok(Some(conn)) => conn,
        _ => return,
    };
    if !has_fts_tables(&conn) {
        return;
    }

    match channel {
        "mail:listFromNetwork" => {
            let mut ids = Vec::new();
            if let Some(emails) = reply["value"]["data"]["emails"].as_array() {
                for item in emails {
                    if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) {
                        ids.push(id.to_owned());
                    }
                }
            }
            if !ids.is_empty() {
                let _ = index_message_ids(&mut conn, &ids);
            }
            if let Ok(report) =
                catch_up_slice_on_conn(&mut conn, CATCH_UP_BATCH_LIMIT, CATCH_UP_SLICE_BUDGET)
            {
                core.fts_catch_up_clean
                    .store(!report.remaining, std::sync::atomic::Ordering::SeqCst);
            }
        }
        "mail:send" => {
            let mut deleted_candidates = Vec::new();
            for key in ["draftId", "emailId"] {
                if let Some(id) = payload[key].as_str().filter(|s| !s.is_empty()) {
                    deleted_candidates.push(id.to_owned());
                }
            }
            if !deleted_candidates.is_empty() {
                let _ = prune_missing_ids(&mut conn, &deleted_candidates);
            }
            if let Some(sent_id) = reply["value"]["data"]["emailId"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                let _ = index_message_ids(&mut conn, &[sent_id.to_owned()]);
            }
        }
        "mail:delete"
        | "mail:deleteBatch"
        | "mail:threadTrash"
        | "mail:modifyMessageLabels"
        | "mail:moveToFolder"
        | "mail:undoRemoval"
        | "mail:transferToLocal" => {
            let mut ids = Vec::new();
            collect_payload_ids(payload, &mut ids);
            if !ids.is_empty() {
                let _ = prune_missing_ids(&mut conn, &ids);
            }
            if let Ok(report) =
                catch_up_slice_on_conn(&mut conn, CATCH_UP_BATCH_LIMIT, CATCH_UP_SLICE_BUDGET)
            {
                core.fts_catch_up_clean
                    .store(!report.remaining, std::sync::atomic::Ordering::SeqCst);
            }
        }
        _ => {}
    }
}

#[allow(dead_code)]
pub fn catch_up_slice(
    effects: &dyn PlatformEffects,
    directory: &Path,
    max_messages: usize,
    budget: Duration,
) -> Result<CatchUpReport, Value> {
    catch_up_slice_with_mode(
        effects,
        directory,
        max_messages,
        budget,
        db::SidecarMode::StrictSynthetic,
    )
}

pub fn catch_up_slice_with_mode(
    effects: &dyn PlatformEffects,
    directory: &Path,
    max_messages: usize,
    budget: Duration,
    mode: db::SidecarMode,
) -> Result<CatchUpReport, Value> {
    let Some(mut conn) = open_mail_db_rw_for_fts(effects, directory, mode, false)? else {
        return Ok(CatchUpReport::default());
    };
    if !has_fts_tables(&conn) {
        return Ok(CatchUpReport::default());
    }
    catch_up_slice_on_conn(&mut conn, max_messages, budget)
        .map_err(|_| super::error_envelope("mail_db", "Cooperative FTS catch-up failed."))
}

fn collect_payload_ids(payload: &Value, out: &mut Vec<String>) {
    if let Some(id) = payload["emailId"].as_str().filter(|s| !s.is_empty()) {
        out.push(id.to_owned());
    }
    for key in ["emailIds", "ids"] {
        if let Some(arr) = payload[key].as_array() {
            for item in arr {
                if let Some(id) = item.as_str().filter(|s| !s.is_empty()) {
                    out.push(id.to_owned());
                }
            }
        }
    }
    if let Some(arr) = payload["items"].as_array() {
        for item in arr {
            if let Some(id) = item["emailId"].as_str().filter(|s| !s.is_empty()) {
                out.push(id.to_owned());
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
    let start = Instant::now();
    let mut delay = Duration::from_millis(10);
    loop {
        match db::check_db_sidecars_with_mode(effects, directory, MAIL_DB, mode) {
            Ok(()) => break,
            Err((_, true))
                if (active_writer || mode == db::SidecarMode::LiveSqlite)
                    && start.elapsed() < FTS_TRANSIENT_SIDECAR_WAIT =>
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
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(super::error_envelope(
                "mail_db",
                "Mailbox database unavailable.",
            ))
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(super::error_envelope(
            "mail_db",
            "Database path must be a regular file without symlinks.",
        ));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Err(super::error_envelope(
            "mail_db",
            "Database path must not have extra hard links.",
        ));
    }
    let Ok(file) = effects.open_regular_profile_file(directory, MAIL_DB) else {
        return Ok(None);
    };
    drop(file);
    let canon_dir = super::updater::strip_windows_verbatim(
        fs::canonicalize(directory)
            .map_err(|_| super::error_envelope("mail_db", "Mailbox directory unavailable."))?,
    );
    let canon_db = canon_dir.join(MAIL_DB);
    let conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| super::error_envelope("mail_db", "Mailbox database could not be opened."))?;
    conn.busy_timeout(Duration::from_millis(RW_BUSY_TIMEOUT_MS))
        .map_err(|_| super::error_envelope("mail_db", "Mailbox busy policy failed."))?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|_| super::error_envelope("mail_db", "Mailbox security policy failed."))?;
    conn.pragma_update(None, "journal_mode", "DELETE")
        .map_err(|_| super::error_envelope("mail_db", "Mailbox journal policy failed."))?;
    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(|_| super::error_envelope("mail_db", "Mailbox sync policy failed."))?;
    Ok(Some(conn))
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
        for term in index_terms(content) {
            ins.execute(params![term, message_id, field])?;
        }
    }
    Ok(true)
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
    if !budget_hit && indexed < max_messages {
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
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM main.messages m LEFT JOIN main.message_fts_doc d ON d.message_id = m.id WHERE d.message_id IS NULL LIMIT 1)
                 OR EXISTS (SELECT 1 FROM main.message_fts_doc d LEFT JOIN main.messages m ON m.id = d.message_id WHERE m.id IS NULL LIMIT 1)",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    } else {
        false
    };

    Ok(CatchUpReport {
        indexed,
        pruned,
        remaining,
    })
}
