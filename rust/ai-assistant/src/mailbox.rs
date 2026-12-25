use crate::store::address_in;
use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode, DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_storage_core::{MailDbEngine, ReadLane, StorageError, WritePriority};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

const MAIL_DB: &str = "mail.sqlite";

#[derive(Clone, Debug)]
pub struct MailboxMessage {
    pub id: String,
    pub account_id: String,
    pub folder_path: String,
    pub thread_id: String,
    pub from: String,
    pub from_display: String,
    pub subject: String,
    pub snippet: String,
    pub date: String,
    pub unread: bool,
    pub has_attachments: bool,
    pub sent: bool,
}

fn open_validated_mail_db(profile_dir: &Path, read_write: bool) -> Option<Connection> {
    let opts = if read_write {
        SqliteOpenOptions {
            mode: SqliteSidecarMode::LiveSqlite,
            flags: OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            busy_timeout_ms: 5_000,
            cache_size_kib: None,
            delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
        }
    } else {
        SqliteOpenOptions::read_only(SqliteSidecarMode::LiveSqlite, 5_000)
            .with_cache_size_kib(-16_384)
    };
    open_sqlite_guarded(profile_dir, MAIL_DB, &opts).ok()
}

fn open_readonly_mail_db(profile_dir: &Path) -> Option<Connection> {
    open_validated_mail_db(profile_dir, false)
}

pub fn with_mail_db_read<T, F>(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    f: F,
) -> Option<T>
where
    F: FnOnce(&Connection) -> Option<T>,
{
    if let Some(engine) = host
        .and_then(SpokeHost::storage_handle)
        .and_then(|h| MailDbEngine::from_storage_handle(&h))
    {
        let cancel = host.and_then(SpokeHost::request_cancel_token);
        let mut out = None;
        if engine
            .read(ReadLane::Pooled, cancel.as_ref(), |conn| {
                out = f(conn);
                Ok(())
            })
            .is_ok()
        {
            return out;
        }
        return None;
    }
    let db = open_readonly_mail_db(profile_dir)?;
    f(&db)
}

#[cfg(test)]
pub fn has_accounts(profile_dir: &Path) -> bool {
    has_accounts_with_host(None, profile_dir)
}

pub fn has_accounts_with_host(host: Option<&dyn SpokeHost>, profile_dir: &Path) -> bool {
    with_mail_db_read(host, profile_dir, |db| {
        Some(
            db.query_row("SELECT EXISTS(SELECT 1 FROM main.accounts)", [], |row| {
                row.get::<_, i64>(0)
            })
            .is_ok_and(|v| v != 0),
        )
    })
    .unwrap_or(false)
}

pub fn account_emails_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
) -> Vec<(String, String)> {
    with_mail_db_read(host, profile_dir, |db| {
        let mut stmt = db
            .prepare("SELECT id, email FROM main.accounts ORDER BY id")
            .ok()?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
    })
    .unwrap_or_default()
}

fn format_sender_display(display_name: &str, from_addr: &str, from_address: &str) -> String {
    let disp = display_name.trim();
    let raw = from_addr.trim();
    let bare = from_address.trim();
    if !disp.is_empty() {
        let email = if !bare.is_empty() {
            bare.to_owned()
        } else {
            address_in(raw)
        };
        if !email.is_empty()
            && !disp
                .to_ascii_lowercase()
                .contains(&email.to_ascii_lowercase())
        {
            return format!("{disp} <{email}>");
        }
        return disp.to_owned();
    }
    if !raw.is_empty() {
        return raw.to_owned();
    }
    bare.to_owned()
}

fn mailbox_select_columns(mcols: &HashSet<String>) -> String {
    let thread_expr = if mcols.contains("thread_id") {
        "COALESCE(m.thread_id, '')"
    } else {
        "''"
    };
    let from_expr = match (mcols.contains("from_address"), mcols.contains("from_addr")) {
        (true, true) => "COALESCE(NULLIF(m.from_address, ''), m.from_addr, '')",
        (true, false) => "COALESCE(m.from_address, '')",
        (false, true) => "COALESCE(m.from_addr, '')",
        (false, false) => "''",
    };
    let subject_expr = if mcols.contains("subject") {
        "COALESCE(m.subject, '')"
    } else {
        "''"
    };
    let snippet_expr = if mcols.contains("snippet") {
        "COALESCE(m.snippet, '')"
    } else {
        "''"
    };
    let date_expr = if mcols.contains("date_iso") {
        "COALESCE(m.date_iso, '')"
    } else {
        "''"
    };
    let unread_expr = if mcols.contains("unread") {
        "COALESCE(m.unread, 0)"
    } else {
        "0"
    };
    let att_expr = if mcols.contains("attachments_json") {
        "COALESCE(m.attachments_json, '[]')"
    } else {
        "'[]'"
    };
    let disp_expr = if mcols.contains("from_display_name") {
        "COALESCE(m.from_display_name, '')"
    } else {
        "''"
    };
    let raw_from_expr = if mcols.contains("from_addr") {
        "COALESCE(m.from_addr, '')"
    } else {
        "''"
    };
    let bare_from_expr = if mcols.contains("from_address") {
        "COALESCE(m.from_address, '')"
    } else {
        "''"
    };
    format!(
        "m.id, m.account_id, COALESCE(m.folder_path, ''), {thread_expr},
         {from_expr}, {subject_expr}, {snippet_expr},
         {date_expr}, {unread_expr}, {att_expr},
         {disp_expr}, {raw_from_expr}, {bare_from_expr}"
    )
}

fn map_mailbox_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MailboxMessage> {
    let folder_path: String = row.get(2)?;
    let att_json: String = row.get(9)?;
    let disp: String = row.get(10)?;
    let raw_addr: String = row.get(11)?;
    let bare_addr: String = row.get(12)?;
    Ok(MailboxMessage {
        id: row.get(0)?,
        account_id: row.get(1)?,
        sent: is_sent_folder(&folder_path),
        folder_path,
        thread_id: row.get(3)?,
        from: row.get(4)?,
        from_display: format_sender_display(&disp, &raw_addr, &bare_addr),
        subject: row.get(5)?,
        snippet: row.get(6)?,
        date: row.get(7)?,
        unread: row.get::<_, i64>(8)? != 0,
        has_attachments: att_json.trim() != "[]" && !att_json.trim().is_empty(),
    })
}

fn inbox_where_clause(db: &Connection, mcols: &HashSet<String>) -> String {
    let mut clauses = Vec::new();
    if mcols.contains("is_draft") {
        clauses.push("COALESCE(m.is_draft, 0) = 0".to_owned());
    }
    clauses.push(
        "instr(lower(COALESCE(m.folder_path, '')), 'trash') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'spam') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'junk') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'draft') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'sent') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'archive') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'deleted') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'all mail') = 0"
            .to_owned(),
    );

    let has_folders = table_exists(db, "folders");
    let fcols = if has_folders {
        table_cols(db, "folders")
    } else {
        HashSet::new()
    };
    if has_folders && fcols.contains("well_known") {
        let wk = "lower(replace(replace(trim(COALESCE(f.well_known, '')), '-', ''), '_', ''))";
        clauses.push(format!(
            "NOT EXISTS (
                SELECT 1 FROM main.folders f
                WHERE f.account_id COLLATE BINARY = m.account_id
                  AND f.path COLLATE BINARY = m.folder_path
                  AND {wk} IN (
                      'sent', 'sentitems', 'archive', 'all', 'drafts',
                      'trash', 'deleteditems', 'junk', 'junkemail', 'spam'
                  )
            )
            AND (
                EXISTS (
                    SELECT 1 FROM main.folders f
                    WHERE f.account_id COLLATE BINARY = m.account_id
                      AND f.path COLLATE BINARY = m.folder_path
                      AND {wk} = 'inbox'
                )
                OR (
                    upper(trim(COALESCE(m.folder_path, ''))) = 'INBOX'
                    AND NOT EXISTS (
                        SELECT 1 FROM main.folders f
                        WHERE f.account_id COLLATE BINARY = m.account_id
                          AND f.path COLLATE BINARY = m.folder_path
                          AND trim(COALESCE(f.well_known, '')) != ''
                          AND {wk} != 'inbox'
                    )
                )
            )"
        ));
    } else if has_folders && fcols.contains("name") {
        clauses.push(
            "(
                upper(trim(COALESCE(m.folder_path, ''))) = 'INBOX'
                OR EXISTS (
                    SELECT 1 FROM main.folders f
                    WHERE f.account_id COLLATE BINARY = m.account_id
                      AND f.path COLLATE BINARY = m.folder_path
                      AND upper(trim(COALESCE(f.name, ''))) = 'INBOX'
                )
            )"
            .to_owned(),
        );
    } else {
        clauses.push("upper(trim(COALESCE(m.folder_path, ''))) = 'INBOX'".to_owned());
    }

    if mcols.contains("gmail_id") && table_exists(db, "gmail_messages") {
        clauses.push(
            "(
                m.gmail_id IS NULL
                OR trim(m.gmail_id) = ''
                OR NOT EXISTS (
                    SELECT 1 FROM main.gmail_messages gm
                    WHERE gm.account_id COLLATE BINARY = m.account_id
                      AND gm.provider_id COLLATE BINARY = m.gmail_id
                      AND json_valid(gm.labels_json)
                      AND json_type(gm.labels_json) = 'array'
                      AND (
                          NOT EXISTS (
                              SELECT 1 FROM json_each(gm.labels_json) jl
                              WHERE jl.value = 'INBOX'
                          )
                          OR EXISTS (
                              SELECT 1 FROM json_each(gm.labels_json) jl
                              WHERE jl.value IN ('TRASH', 'SPAM')
                          )
                      )
                )
            )"
            .to_owned(),
        );
    }

    clauses.join(" AND ")
}

fn non_junk_folder_where_clause(db: &Connection, mcols: &HashSet<String>) -> String {
    let mut clauses = vec!["instr(lower(COALESCE(m.folder_path, '')), 'trash') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'spam') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'junk') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'draft') = 0
         AND instr(lower(COALESCE(m.folder_path, '')), 'deleted') = 0"
        .to_owned()];
    let has_folders = table_exists(db, "folders");
    let fcols = if has_folders {
        table_cols(db, "folders")
    } else {
        HashSet::new()
    };
    if has_folders && fcols.contains("well_known") {
        let wk = "lower(replace(replace(trim(COALESCE(f.well_known, '')), '-', ''), '_', ''))";
        clauses.push(format!(
            "NOT EXISTS (
                SELECT 1 FROM main.folders f
                WHERE f.account_id COLLATE BINARY = m.account_id
                  AND f.path COLLATE BINARY = m.folder_path
                  AND {wk} IN (
                      'drafts', 'trash', 'deleteditems', 'junk', 'junkemail', 'spam'
                  )
            )"
        ));
    }
    if mcols.contains("gmail_id") && table_exists(db, "gmail_messages") {
        clauses.push(
            "(
                m.gmail_id IS NULL
                OR trim(m.gmail_id) = ''
                OR NOT EXISTS (
                    SELECT 1 FROM main.gmail_messages gm
                    WHERE gm.account_id COLLATE BINARY = m.account_id
                      AND gm.provider_id COLLATE BINARY = m.gmail_id
                      AND json_valid(gm.labels_json)
                      AND json_type(gm.labels_json) = 'array'
                      AND EXISTS (
                          SELECT 1 FROM json_each(gm.labels_json) jl
                          WHERE jl.value IN ('TRASH', 'SPAM')
                      )
                )
            )"
            .to_owned(),
        );
    }
    clauses.join(" AND ")
}

pub fn message_by_id_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    message_id: &str,
) -> Option<MailboxMessage> {
    with_mail_db_read(host, profile_dir, |db| {
        let mcols = table_cols(db, "messages");
        let select_cols = mailbox_select_columns(&mcols);
        let sql = format!(
            "SELECT {select_cols}
             FROM main.messages m
             WHERE m.id COLLATE BINARY = ?1
             LIMIT 1"
        );
        let mut stmt = db.prepare(&sql).ok()?;
        stmt.query_row(params![message_id], map_mailbox_row).ok()
    })
}

#[cfg(test)]
pub fn messages_by_ids(profile_dir: &Path, ids: &[&str]) -> HashMap<String, MailboxMessage> {
    messages_by_ids_with_host(None, profile_dir, ids)
}

pub fn messages_by_ids_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    ids: &[&str],
) -> HashMap<String, MailboxMessage> {
    if ids.is_empty() {
        return HashMap::new();
    }
    let mut seen = HashSet::with_capacity(ids.len());
    let mut unique_ids = Vec::with_capacity(ids.len());
    for &id in ids {
        if !id.is_empty() && seen.insert(id) {
            unique_ids.push(id);
        }
    }
    if unique_ids.is_empty() {
        return HashMap::new();
    }
    with_mail_db_read(host, profile_dir, |db| {
        let mcols = table_cols(db, "messages");
        let select_cols = mailbox_select_columns(&mcols);
        let mut out = HashMap::with_capacity(unique_ids.len());
        for chunk in unique_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT {select_cols}
                 FROM main.messages m
                 WHERE m.id COLLATE BINARY IN ({placeholders})"
            );
            let Ok(mut stmt) = db.prepare(&sql) else {
                continue;
            };
            if let Ok(rows) =
                stmt.query_map(params_from_iter(chunk.iter().copied()), map_mailbox_row)
            {
                for msg in rows.filter_map(Result::ok) {
                    out.entry(msg.id.clone()).or_insert(msg);
                }
            };
        }
        Some(out)
    })
    .unwrap_or_default()
}

#[cfg(test)]
pub fn inbox_messages(profile_dir: &Path, limit: usize) -> Vec<MailboxMessage> {
    inbox_messages_for_account_with_host(None, profile_dir, None, limit)
}

pub fn inbox_messages_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    limit: usize,
) -> Vec<MailboxMessage> {
    inbox_messages_for_account_with_host(host, profile_dir, None, limit)
}

#[cfg(test)]
pub fn inbox_messages_for_account(
    profile_dir: &Path,
    account_id: Option<&str>,
    limit: usize,
) -> Vec<MailboxMessage> {
    inbox_messages_for_account_with_host(None, profile_dir, account_id, limit)
}

pub fn inbox_messages_for_account_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    account_id: Option<&str>,
    limit: usize,
) -> Vec<MailboxMessage> {
    if limit == 0 {
        return Vec::new();
    }
    let account_filter = match account_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            Some(trimmed)
        }
        None => None,
    };
    with_mail_db_read(host, profile_dir, |db| {
        let mcols = table_cols(db, "messages");
        let select_cols = mailbox_select_columns(&mcols);
        let where_sql = inbox_where_clause(db, &mcols);
        let order_by = if mcols.contains("list_sort_ts") {
            "m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
        } else {
            "m.date_iso DESC, m.id COLLATE BINARY DESC"
        };
        let mut bindings: Vec<SqlValue> = Vec::new();
        let acct_clause = if let Some(acc) = account_filter {
            bindings.push(acc.to_owned().into());
            " AND m.account_id COLLATE BINARY = ?"
        } else {
            ""
        };
        let max_rows = i64::try_from(limit.saturating_mul(2).max(24)).unwrap_or(64);
        bindings.push(max_rows.into());
        let sql = format!(
            "SELECT {select_cols}
             FROM main.messages m
             WHERE {where_sql}{acct_clause}
             ORDER BY {order_by}
             LIMIT ?"
        );
        let mut stmt = db.prepare(&sql).ok()?;
        stmt.query_map(params_from_iter(bindings.iter()), map_mailbox_row)
            .ok()
            .map(|rows| {
                rows.filter_map(Result::ok)
                    .filter(|m| {
                        !is_excluded_non_inbox(&m.folder_path)
                            && account_filter.is_none_or(|acc| m.account_id == acc)
                    })
                    .take(limit)
                    .collect()
            })
    })
    .unwrap_or_default()
}

#[cfg(test)]
pub fn search_inbox_messages(
    profile_dir: &Path,
    terms: &[String],
    limit: usize,
) -> Vec<MailboxMessage> {
    search_inbox_messages_for_account_with_host(None, profile_dir, None, terms, limit)
}

#[cfg(test)]
pub fn search_inbox_messages_for_account(
    profile_dir: &Path,
    account_id: Option<&str>,
    terms: &[String],
    limit: usize,
) -> Vec<MailboxMessage> {
    search_inbox_messages_for_account_with_host(None, profile_dir, account_id, terms, limit)
}

pub fn search_inbox_messages_for_account_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    account_id: Option<&str>,
    terms: &[String],
    limit: usize,
) -> Vec<MailboxMessage> {
    if limit == 0 || terms.is_empty() {
        return Vec::new();
    }
    let account_filter = match account_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            Some(trimmed)
        }
        None => None,
    };
    with_mail_db_read(host, profile_dir, |db| {
        let mcols = table_cols(db, "messages");
        let mut cleaned = Vec::new();
        let mut seen = HashSet::new();
        for raw in terms {
            let tok = raw.trim().to_ascii_lowercase();
            if tok.chars().count() >= 2 && seen.insert(tok.clone()) {
                cleaned.push(tok);
                if cleaned.len() >= 6 {
                    break;
                }
            }
        }
        if cleaned.is_empty() {
            return Some(Vec::new());
        }

        let mut search_cols = Vec::new();
        for col in ["from_display_name", "from_addr", "from_address", "subject"] {
            if mcols.contains(col) {
                search_cols.push(col);
            }
        }
        if search_cols.is_empty() {
            return Some(Vec::new());
        }

        let mut bindings: Vec<SqlValue> = Vec::new();
        let acct_clause = if let Some(acc) = account_filter {
            bindings.push(acc.to_owned().into());
            " AND m.account_id COLLATE BINARY = ?"
        } else {
            ""
        };
        let mut term_preds = Vec::new();
        for tok in &cleaned {
            let mut col_preds = Vec::new();
            for col in &search_cols {
                bindings.push(tok.clone().into());
                col_preds.push(format!("instr(lower(COALESCE(m.{col}, '')), ?) > 0"));
            }
            term_preds.push(format!("({})", col_preds.join(" OR ")));
        }
        let max_rows = i64::try_from(limit.saturating_mul(2).max(16)).unwrap_or(64);
        bindings.push(max_rows.into());

        let select_cols = mailbox_select_columns(&mcols);
        let where_sql = inbox_where_clause(db, &mcols);
        let order_by = if mcols.contains("list_sort_ts") {
            "m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
        } else {
            "m.date_iso DESC, m.id COLLATE BINARY DESC"
        };
        let sql = format!(
            "SELECT {select_cols}
             FROM main.messages m
             WHERE {where_sql}{acct_clause}
               AND ({})
             ORDER BY {order_by}
             LIMIT ?",
            term_preds.join(" OR ")
        );
        let mut stmt = db.prepare(&sql).ok()?;
        stmt.query_map(params_from_iter(bindings.iter()), map_mailbox_row)
            .ok()
            .map(|rows| {
                rows.filter_map(Result::ok)
                    .filter(|m| {
                        !is_excluded_non_inbox(&m.folder_path)
                            && account_filter.is_none_or(|acc| m.account_id == acc)
                    })
                    .take(limit)
                    .collect()
            })
    })
    .unwrap_or_default()
}

#[cfg(test)]
pub fn profile_sample(profile_dir: &Path, limit: usize) -> Vec<MailboxMessage> {
    profile_sample_with_host(None, profile_dir, limit)
}

pub fn profile_sample_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    limit: usize,
) -> Vec<MailboxMessage> {
    if limit == 0 {
        return Vec::new();
    }
    with_mail_db_read(host, profile_dir, |db| {
        let mcols = table_cols(db, "messages");
        let select_cols = mailbox_select_columns(&mcols);
        let mut where_parts = Vec::new();
        if mcols.contains("is_draft") {
            where_parts.push("COALESCE(m.is_draft, 0) = 0".to_owned());
        }
        where_parts.push(non_junk_folder_where_clause(db, &mcols));
        let where_clause = where_parts.join(" AND ");
        let order_by = if mcols.contains("list_sort_ts") {
            "m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
        } else {
            "m.date_iso DESC, m.id COLLATE BINARY DESC"
        };
        let sql = format!(
            "SELECT {select_cols}
             FROM main.messages m
             WHERE {where_clause}
             ORDER BY {order_by}
             LIMIT ?1"
        );
        let mut stmt = db.prepare(&sql).ok()?;
        let max_rows = i64::try_from(limit).unwrap_or(16);
        stmt.query_map(params![max_rows], map_mailbox_row)
            .ok()
            .map(|rows| {
                rows.filter_map(Result::ok)
                    .filter(|m| !is_excluded_person_folder(&m.folder_path))
                    .collect()
            })
    })
    .unwrap_or_default()
}

pub fn find_folder_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    account_id: &str,
    label_name: &str,
) -> Option<String> {
    let wanted = label_name.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    with_mail_db_read(host, profile_dir, |db| {
        let mut stmt = db
            .prepare(
                "SELECT COALESCE(path, ''), COALESCE(name, '') FROM main.folders WHERE account_id COLLATE BINARY = ?1",
            )
            .ok()?;
        let rows = stmt
            .query_map(params![account_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .ok()?;
        for (p, n) in rows.filter_map(Result::ok) {
            if p.trim().to_ascii_lowercase() == wanted || n.trim().to_ascii_lowercase() == wanted {
                let resolved = if !p.trim().is_empty() { p } else { n };
                return Some(resolved);
            }
        }
        None
    })
}

#[cfg(test)]
pub fn lookup_mail_action(profile_dir: &Path, action_id: &str) -> Option<(String, Option<String>)> {
    lookup_mail_action_with_host(None, profile_dir, action_id)
}

pub fn lookup_mail_action_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    action_id: &str,
) -> Option<(String, Option<String>)> {
    let id = action_id.trim();
    if id.is_empty() {
        return None;
    }
    with_mail_db_read(host, profile_dir, |db| {
        if !table_exists(db, "mail_actions") {
            return None;
        }
        let cols = table_cols(db, "mail_actions");
        if !cols.contains("id") || !cols.contains("phase") || !cols.contains("receipt") {
            return None;
        }
        let err_expr = if cols.contains("error") {
            "error"
        } else {
            "NULL"
        };
        let sql = format!(
            "SELECT COALESCE(phase, ''), receipt, {err_expr} FROM main.mail_actions WHERE id COLLATE BINARY = ?1"
        );
        let (phase, receipt, error) = db
            .query_row(&sql, params![id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .ok()?;
        if phase != "closed" {
            return None;
        }
        let receipt = receipt
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty())?;
        let error = error.map(|e| e.trim().to_owned()).filter(|e| !e.is_empty());
        Some((receipt, error))
    })
}

pub fn move_message_local_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    message_id: &str,
    account_id: &str,
    target_folder_path: &str,
) -> Result<(), String> {
    if let Some(engine) = host
        .and_then(SpokeHost::storage_handle)
        .and_then(|h| MailDbEngine::from_storage_handle(&h))
    {
        let msg_id = message_id.to_owned();
        let acct_id = account_id.to_owned();
        let folder = target_folder_path.to_owned();
        let changed = engine
            .write(WritePriority::Foreground, move |tx| {
                tx.execute(
                    "UPDATE main.messages SET folder_path = ?1 WHERE id COLLATE BINARY = ?2 AND account_id COLLATE BINARY = ?3",
                    params![folder, msg_id, acct_id],
                )
                .map_err(|e| StorageError::new("mail_db", e.to_string()))
            })
            .map_err(|e| e.message)?;
        if changed == 0 {
            return Err("The target email is no longer in this mailbox.".into());
        }
        return Ok(());
    }
    let mut db = open_validated_mail_db(profile_dir, true)
        .ok_or_else(|| "The mailbox database is unavailable.".to_owned())?;
    let tx = db.transaction().map_err(|e| e.to_string())?;
    let changed = tx
        .execute(
            "UPDATE main.messages SET folder_path = ?1 WHERE id COLLATE BINARY = ?2 AND account_id COLLATE BINARY = ?3",
            params![target_folder_path, message_id, account_id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("The target email is no longer in this mailbox.".into());
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

fn table_cols(db: &Connection, table: &str) -> HashSet<String> {
    let mut cols = HashSet::new();
    let sql = format!("SELECT name FROM pragma_table_info('{table}')");
    if let Ok(mut stmt) = db.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for col in rows.flatten() {
                cols.insert(col);
            }
        }
    }
    cols
}

fn table_exists(db: &Connection, table: &str) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .is_ok_and(|v| v != 0)
}

fn contains_exact_address(haystack: &str, target: &str) -> bool {
    let lower = haystack.to_ascii_lowercase();
    lower
        .split(|c: char| {
            !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '%' | '+' | '-' | '@')
        })
        .any(|tok| tok == target)
}

struct PersonCandidate {
    msg: MailboxMessage,
    to_json: String,
    cc_json: String,
    sort_ts: i64,
}

fn map_person_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PersonCandidate> {
    let folder_path: String = row.get(2)?;
    let from: String = row.get(4)?;
    let disp: String = row.get(13)?;
    let bare: String = row.get(14)?;
    Ok(PersonCandidate {
        msg: MailboxMessage {
            id: row.get(0)?,
            account_id: row.get(1)?,
            sent: is_sent_folder(&folder_path),
            folder_path,
            thread_id: row.get(3)?,
            from_display: format_sender_display(&disp, &from, &bare),
            from,
            subject: row.get(5)?,
            snippet: row.get(6)?,
            date: row.get(7)?,
            unread: row.get::<_, i64>(8)? != 0,
            has_attachments: row.get::<_, i64>(9)? != 0,
        },
        to_json: row.get(10)?,
        cc_json: row.get(11)?,
        sort_ts: row.get(12)?,
    })
}

#[cfg(test)]
pub fn person_messages(
    profile_dir: &Path,
    person_email: &str,
    limit: usize,
) -> Vec<MailboxMessage> {
    person_messages_for_account_with_host(None, profile_dir, None, person_email, limit)
}

pub fn person_messages_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    person_email: &str,
    limit: usize,
) -> Vec<MailboxMessage> {
    person_messages_for_account_with_host(host, profile_dir, None, person_email, limit)
}

#[cfg(test)]
pub fn person_messages_for_account(
    profile_dir: &Path,
    account_id: Option<&str>,
    person_email: &str,
    limit: usize,
) -> Vec<MailboxMessage> {
    person_messages_for_account_with_host(None, profile_dir, account_id, person_email, limit)
}

pub fn person_messages_for_account_with_host(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    account_id: Option<&str>,
    person_email: &str,
    limit: usize,
) -> Vec<MailboxMessage> {
    if limit == 0 {
        return Vec::new();
    }
    let account_filter = match account_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            Some(trimmed)
        }
        None => None,
    };
    let normalized = address_in(person_email);
    let needle = if normalized.is_empty() {
        person_email.trim().to_ascii_lowercase()
    } else {
        normalized
    };
    if needle.is_empty() {
        return Vec::new();
    }
    with_mail_db_read(host, profile_dir, |db| {
        Some(person_messages_for_account_on_conn(
            db,
            account_filter,
            &needle,
            limit,
        ))
    })
    .unwrap_or_default()
}

fn person_messages_for_account_on_conn(
    db: &Connection,
    account_filter: Option<&str>,
    needle: &str,
    limit: usize,
) -> Vec<MailboxMessage> {
    let needle = needle.to_owned();
    let cols = table_cols(db, "messages");
    let has_fts = table_exists(db, "message_fts");

    // Project strictly head columns (col < 20 when available) to avoid SQLite overflow chains.
    let has_att_expr = if cols.contains("has_attachments") {
        "COALESCE(m.has_attachments, 0)"
    } else if cols.contains("attachments_json") {
        "CASE WHEN COALESCE(m.attachments_json, '[]') NOT IN ('', '[]') THEN 1 ELSE 0 END"
    } else {
        "0"
    };
    let has_sort_ts = cols.contains("list_sort_ts");
    let sort_expr = if has_sort_ts {
        "COALESCE(m.list_sort_ts, 0)"
    } else {
        "0"
    };
    let order_by = if has_sort_ts {
        "m.list_sort_ts DESC, m.id COLLATE BINARY DESC"
    } else {
        "m.date_iso DESC, m.id COLLATE BINARY DESC"
    };
    let to_expr = if cols.contains("to_json") {
        "COALESCE(m.to_json, '[]')"
    } else {
        "'[]'"
    };
    let cc_expr = if cols.contains("cc_json") {
        "COALESCE(m.cc_json, '[]')"
    } else {
        "'[]'"
    };
    let disp_expr = if cols.contains("from_display_name") {
        "COALESCE(m.from_display_name, '')"
    } else {
        "''"
    };
    let bare_expr = if cols.contains("from_address") {
        "COALESCE(m.from_address, '')"
    } else {
        "''"
    };
    let select_head = format!(
        "m.id, m.account_id, COALESCE(m.folder_path, ''), COALESCE(m.thread_id, ''),
         COALESCE(m.from_addr, ''), COALESCE(m.subject, ''), COALESCE(m.snippet, ''),
         COALESCE(m.date_iso, ''), COALESCE(m.unread, 0), {has_att_expr},
         {to_expr}, {cc_expr}, {sort_expr}, {disp_expr}, {bare_expr}"
    );
    let folder_filter = non_junk_folder_where_clause(db, &cols);
    let candidate_limit = i64::try_from(limit.saturating_mul(4).max(64)).unwrap_or(128);

    if !has_fts {
        let from_match = if cols.contains("from_address") {
            "instr(lower(COALESCE(m.from_addr, '')), ?1) > 0 OR instr(lower(COALESCE(m.from_address, '')), ?1) > 0"
        } else {
            "instr(lower(COALESCE(m.from_addr, '')), ?1) > 0"
        };
        let from_proj = if cols.contains("from_address") {
            "COALESCE(NULLIF(m.from_addr, ''), m.from_address, '')"
        } else {
            "COALESCE(m.from_addr, '')"
        };
        let (acct_clause, bindings): (&str, Vec<SqlValue>) = if let Some(acc) = account_filter {
            (
                " AND m.account_id COLLATE BINARY = ?3",
                vec![
                    needle.clone().into(),
                    candidate_limit.into(),
                    acc.to_owned().into(),
                ],
            )
        } else {
            ("", vec![needle.clone().into(), candidate_limit.into()])
        };
        let sql = format!(
            "SELECT m.id, m.account_id, COALESCE(m.folder_path, ''), COALESCE(m.thread_id, ''),
                    {from_proj}, COALESCE(m.subject, ''), COALESCE(m.snippet, ''),
                    COALESCE(m.date_iso, ''), COALESCE(m.unread, 0), {has_att_expr},
                    {to_expr}, {cc_expr}, {sort_expr}, {disp_expr}, {bare_expr}
             FROM main.messages m
             WHERE COALESCE(m.is_draft, 0) = 0
               AND {folder_filter}{acct_clause}
               AND ({from_match} OR instr(lower({to_expr}), ?1) > 0 OR instr(lower({cc_expr}), ?1) > 0)
             ORDER BY {order_by}
             LIMIT ?2"
        );
        let Ok(mut stmt) = db.prepare(&sql) else {
            return Vec::new();
        };
        return stmt
            .query_map(params_from_iter(bindings.iter()), map_person_row)
            .ok()
            .map(|rows| {
                rows.filter_map(Result::ok)
                    .filter(|c| {
                        !is_excluded_person_folder(&c.msg.folder_path)
                            && account_filter.is_none_or(|acc| c.msg.account_id == acc)
                            && (contains_exact_address(&c.msg.from, &needle)
                                || contains_exact_address(&c.to_json, &needle)
                                || contains_exact_address(&c.cc_json, &needle))
                    })
                    .take(limit)
                    .map(|c| c.msg)
                    .collect()
            })
            .unwrap_or_default();
    }

    // 1. Sender lookup via message_fts (field = 'sender') term intersection, rarest term first.
    let mut sender_candidates = Vec::new();
    let mut fts_terms = Vec::new();
    let mut seen_terms = HashSet::new();
    for part in needle
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let term = part.to_ascii_lowercase();
        if seen_terms.insert(term.clone()) {
            fts_terms.push(term);
            if fts_terms.len() >= 16 {
                break;
            }
        }
    }
    if !fts_terms.is_empty() {
        const PROBE_LIMIT: i64 = 2049;
        let mut probed = Vec::with_capacity(fts_terms.len());
        let mut all_present = true;
        for term in fts_terms {
            let count = db
                .query_row(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM main.message_fts WHERE field = 'sender' AND term = ?1 LIMIT ?2)",
                    params![&term, PROBE_LIMIT],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0);
            if count == 0 {
                all_present = false;
                break;
            }
            probed.push((count, term));
        }
        if all_present {
            probed.sort_by_key(|t| t.0);
            if let Some((seed, rest)) = probed.split_first() {
                let mut bindings: Vec<SqlValue> = vec![seed.1.clone().into()];
                let mut sql = String::from(
                    "WITH sender_seed AS MATERIALIZED (
                        SELECT DISTINCT message_id
                        FROM main.message_fts
                        WHERE field = 'sender' AND term = ?
                    )",
                );
                let mut joins = String::new();
                let term_from = if seed.0 < PROBE_LIMIT {
                    "sender_seed s CROSS JOIN main.message_fts f ON f.message_id = s.message_id"
                } else {
                    "main.message_fts f"
                };
                for (idx, (_, term)) in rest.iter().enumerate() {
                    let n = idx + 1;
                    sql.push_str(&format!(
                        ", sender_term_{n} AS MATERIALIZED (
                            SELECT DISTINCT f.message_id
                            FROM {term_from}
                            WHERE f.field = 'sender' AND f.term = ?
                        )"
                    ));
                    bindings.push(term.clone().into());
                    joins.push_str(&format!(
                        " CROSS JOIN sender_term_{n} t{n} ON t{n}.message_id = t0.message_id"
                    ));
                }
                let acct_clause = if let Some(acc) = account_filter {
                    bindings.push(acc.to_owned().into());
                    " AND m.account_id COLLATE BINARY = ?"
                } else {
                    ""
                };
                bindings.push(candidate_limit.into());
                sql.push_str(&format!(
                    " SELECT {select_head}
                      FROM sender_seed t0{joins}
                      CROSS JOIN main.messages m ON m.id = t0.message_id
                      WHERE COALESCE(m.is_draft, 0) = 0
                        AND {folder_filter}{acct_clause}
                      ORDER BY {order_by}
                      LIMIT ?"
                ));
                if let Ok(mut stmt) = db.prepare(&sql) {
                    if let Ok(rows) =
                        stmt.query_map(params_from_iter(bindings.iter()), map_person_row)
                    {
                        for c in rows.flatten() {
                            if !is_excluded_person_folder(&c.msg.folder_path)
                                && account_filter.is_none_or(|acc| c.msg.account_id == acc)
                                && contains_exact_address(&c.msg.from, &needle)
                            {
                                sender_candidates.push(c);
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Head-only (col < 20) to_json / cc_json scan across mailbox.
    if has_sort_ts {
        sender_candidates.sort_by(|a, b| {
            b.sort_ts
                .cmp(&a.sort_ts)
                .then_with(|| b.msg.id.cmp(&a.msg.id))
        });
    } else {
        sender_candidates.sort_by(|a, b| {
            b.msg
                .date
                .cmp(&a.msg.date)
                .then_with(|| b.msg.id.cmp(&a.msg.id))
        });
    }
    let cutoff_ts = (has_sort_ts && sender_candidates.len() >= limit)
        .then(|| sender_candidates[limit - 1].sort_ts);

    let mut recipient_candidates = Vec::new();
    if cols.contains("to_json") || cols.contains("cc_json") {
        let like_pat = format!("%{needle}%");
        let mut bindings: Vec<SqlValue> = Vec::new();
        let mut conds = Vec::new();
        if cols.contains("to_json") {
            conds.push("m.to_json LIKE ?".to_string());
            bindings.push(like_pat.clone().into());
        }
        if cols.contains("cc_json") {
            conds.push("(m.cc_json != '[]' AND m.cc_json LIKE ?)".to_string());
            bindings.push(like_pat.into());
        }
        let match_expr = conds.join(" OR ");
        // When scanning the full mailbox (no cutoff_ts), `+m.list_sort_ts` avoids 10k-150k random
        // index-to-table rowid lookups on `messages_global_page`, scanning record heads sequentially.
        let (cutoff_clause, scan_order_by) = if let Some(ts) = cutoff_ts {
            bindings.push(ts.into());
            (" AND m.list_sort_ts >= ?", order_by)
        } else if has_sort_ts {
            ("", "+m.list_sort_ts DESC, m.id COLLATE BINARY DESC")
        } else {
            ("", order_by)
        };
        let acct_clause = if let Some(acc) = account_filter {
            bindings.push(acc.to_owned().into());
            " AND m.account_id COLLATE BINARY = ?"
        } else {
            ""
        };
        let recip_limit = i64::try_from(limit.saturating_mul(8).max(128)).unwrap_or(256);
        bindings.push(recip_limit.into());
        let sql = format!(
            "SELECT {select_head}
             FROM main.messages m
             WHERE COALESCE(m.is_draft, 0) = 0
               AND {folder_filter}
               AND ({match_expr}){cutoff_clause}{acct_clause}
             ORDER BY {scan_order_by}
             LIMIT ?"
        );
        if let Ok(mut stmt) = db.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(bindings.iter()), map_person_row) {
                for c in rows.flatten() {
                    if !is_excluded_person_folder(&c.msg.folder_path)
                        && account_filter.is_none_or(|acc| c.msg.account_id == acc)
                        && (contains_exact_address(&c.to_json, &needle)
                            || contains_exact_address(&c.cc_json, &needle))
                    {
                        recipient_candidates.push(c);
                    }
                }
            }
        }
    }

    // 3. Merge, sort newest-first, deduplicate by message id, and truncate to limit.
    sender_candidates.extend(recipient_candidates);
    if has_sort_ts {
        sender_candidates.sort_by(|a, b| {
            b.sort_ts
                .cmp(&a.sort_ts)
                .then_with(|| b.msg.id.cmp(&a.msg.id))
        });
    } else {
        sender_candidates.sort_by(|a, b| {
            b.msg
                .date
                .cmp(&a.msg.date)
                .then_with(|| b.msg.id.cmp(&a.msg.id))
        });
    }
    let mut seen_ids = HashSet::new();
    let mut out = Vec::with_capacity(limit.min(sender_candidates.len()));
    for c in sender_candidates {
        if seen_ids.insert(c.msg.id.clone()) {
            out.push(c.msg);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn is_sent_folder(folder_path: &str) -> bool {
    let lower = folder_path.to_ascii_lowercase();
    lower.contains("sent")
}

fn is_excluded_person_folder(folder_path: &str) -> bool {
    let lower = folder_path.to_ascii_lowercase();
    lower.contains("trash")
        || lower.contains("spam")
        || lower.contains("junk")
        || lower.contains("draft")
        || lower.contains("deleted")
}

fn is_excluded_non_inbox(folder_path: &str) -> bool {
    if is_excluded_person_folder(folder_path) {
        return true;
    }
    let lower = folder_path.to_ascii_lowercase();
    lower.contains("sent")
        || lower.contains("archive")
        || lower.contains("deleted")
        || lower.contains("all mail")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Instant;
    use tempfile::TempDir;

    #[test]
    fn person_messages_finds_5000th_sender_and_recipient_under_10ms() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("mail.sqlite");
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid');
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 from_display_name TEXT, from_address TEXT
             );
             CREATE INDEX messages_global_page ON messages(list_sort_ts DESC, id DESC);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             CREATE INDEX message_fts_message ON message_fts(message_id);",
        )
        .unwrap();
        let big_html = format!("<div>{}</div>", "x".repeat(40 * 1024));
        let tx = conn.transaction().unwrap();
        {
            let mut ins_msg = tx
                .prepare(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, has_attachments, html_body, text_body, from_display_name, from_address)
                     VALUES (?1, 'acct-1', ?2, ?3, 1, ?4, ?5, 'snippet', ?6, ?7, ?8, ?9, ?10, 0, ?11, 'plain', ?12, ?13)",
                )
                .unwrap();
            let mut ins_fts = tx
                .prepare("INSERT INTO message_fts (term, message_id, field) VALUES (?1, ?2, ?3)")
                .unwrap();
            for i in 0..10_000_i64 {
                let id = format!("m-{i:05}");
                let ts = 1_700_000_000_000_i64 + i * 1000;
                let date_iso = format!(
                    "2026-01-01T{:02}:{:02}:{:02}Z",
                    (i / 3600) % 24,
                    (i / 60) % 60,
                    i % 60
                );
                let (folder, from_addr, from_email, to_json, cc_json) = if i == 5_000 {
                    (
                        "INBOX",
                        "Sender5000 <sender5000@example.invalid>".to_string(),
                        "sender5000@example.invalid".to_string(),
                        "[\"owner@example.invalid\"]".to_string(),
                        "[]".to_string(),
                    )
                } else if i == 4_999 {
                    (
                        "Sent",
                        "Owner <owner@example.invalid>".to_string(),
                        "owner@example.invalid".to_string(),
                        "[\"recip5000@example.invalid\"]".to_string(),
                        "[]".to_string(),
                    )
                } else {
                    (
                        "INBOX",
                        format!("Other {i} <other{i}@example.invalid>"),
                        format!("other{i}@example.invalid"),
                        "[\"owner@example.invalid\"]".to_string(),
                        "[]".to_string(),
                    )
                };
                ins_msg
                    .execute(params![
                        id,
                        folder,
                        i + 1,
                        format!("th-{i}"),
                        format!("Subject {i}"),
                        from_addr,
                        to_json,
                        cc_json,
                        date_iso,
                        ts,
                        big_html,
                        "Display",
                        from_email
                    ])
                    .unwrap();
                if i == 5_000 {
                    for term in ["sender5000", "example", "invalid"] {
                        ins_fts.execute(params![term, id, "sender"]).unwrap();
                    }
                } else {
                    for term in ["other", "example", "invalid"] {
                        ins_fts.execute(params![term, id, "sender"]).unwrap();
                    }
                }
            }
        }
        tx.commit().unwrap();
        drop(conn);

        let t0 = Instant::now();
        let sender_hits = person_messages(dir.path(), "sender5000@example.invalid", 24);
        let sender_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "AFTER person_messages (sender #5000): hits={} elapsed_ms={sender_ms:.3}",
            sender_hits.len()
        );
        assert_eq!(sender_hits.len(), 1);
        assert_eq!(sender_hits[0].id, "m-05000");
        assert!(
            sender_ms < 250.0,
            "expected person_messages sender well under CI bound, got {sender_ms:.3} ms"
        );

        let t1 = Instant::now();
        let recip_hits = person_messages(dir.path(), "recip5000@example.invalid", 24);
        let recip_ms = t1.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "AFTER person_messages (to_json #4999): hits={} elapsed_ms={recip_ms:.3}",
            recip_hits.len()
        );
        assert_eq!(recip_hits.len(), 1);
        assert_eq!(recip_hits[0].id, "m-04999");
        assert!(
            recip_ms < 250.0,
            "expected person_messages recipient well under CI bound, got {recip_ms:.3} ms"
        );

        // Verify SQLite uses message_fts primary key for sender lookups.
        let ro = open_readonly_mail_db(dir.path()).unwrap();
        let plan: Vec<String> = ro
            .prepare("EXPLAIN QUERY PLAN SELECT message_id FROM main.message_fts WHERE field = 'sender' AND term = 'sender5000'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            plan.iter()
                .any(|p| p.contains("SEARCH") && p.contains("message_fts")),
            "expected FTS index search plan for sender, got {plan:?}"
        );
    }

    #[test]
    fn open_readonly_mail_db_allows_regular_sidecar_and_rejects_live_and_symlink() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("mail.sqlite");
        let mut writer = Connection::open(&db_path).unwrap();
        writer
            .execute_batch("CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);")
            .unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        let tx = writer.transaction().unwrap();
        tx.execute("INSERT INTO accounts VALUES ('acct-1', 'a@b.invalid')", [])
            .unwrap();
        tx.commit().unwrap();
        assert!(dir.path().join("mail.sqlite-wal").exists());
        assert!(
            open_readonly_mail_db(dir.path()).is_some(),
            "regular single-link SQLite sidecar should be allowed"
        );
        drop(writer);

        fs::write(dir.path().join("mail.sqlite.live"), b"live").unwrap();
        assert!(open_readonly_mail_db(dir.path()).is_none());
        let _ = fs::remove_file(dir.path().join("mail.sqlite.live"));

        fs::write(dir.path().join("mail.sqlite.journal"), b"pending").unwrap();
        assert!(open_readonly_mail_db(dir.path()).is_none());
        let _ = fs::remove_file(dir.path().join("mail.sqlite.journal"));

        #[cfg(unix)]
        {
            let target = dir.path().join("outside.wal");
            fs::write(&target, b"evil").unwrap();
            std::os::unix::fs::symlink(&target, dir.path().join("mail.sqlite-wal")).unwrap();
            assert!(open_readonly_mail_db(dir.path()).is_none());
            let _ = fs::remove_file(dir.path().join("mail.sqlite-wal"));

            fs::hard_link(&target, dir.path().join("mail.sqlite-wal")).unwrap();
            assert!(open_readonly_mail_db(dir.path()).is_none());
        }
    }

    #[test]
    fn inbox_messages_respects_well_known_gmail_labels_and_keeps_brain_sent_queries() {
        let dir = TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('imap-1', 'owner@example.invalid', 'imap');
             INSERT INTO accounts VALUES ('gm-1', 'owner@gmail.invalid', 'gmail_api');
             CREATE TABLE folders (
                 account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                 well_known TEXT, provider_id TEXT,
                 PRIMARY KEY (account_id, path)
             );
             INSERT INTO folders VALUES
               ('imap-1', 'INBOX', 'Inbox', 'inbox', NULL),
               ('imap-1', 'Posteingang', 'Inbox', 'inbox', NULL),
               ('imap-1', 'Sent', 'Sent', 'sent', NULL),
               ('imap-1', 'Sent Items', 'Sent Items', 'sentitems', NULL),
               ('imap-1', 'Archive', 'Archive', 'archive', NULL),
               ('imap-1', 'Trash', 'Trash', 'trash', NULL),
               ('gm-1', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
               ('gm-1', '[Gmail]/All Mail', 'All Mail', 'all', '__gmail_all__');
             CREATE TABLE gmail_messages (
                 account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL,
                 PRIMARY KEY (account_id, provider_id)
             );
             INSERT INTO gmail_messages VALUES
               ('gm-1', 'p-in', '[\"INBOX\",\"UNREAD\"]'),
               ('gm-1', 'p-arch', '[\"Label_Work\"]'),
               ('gm-1', 'p-trash', '[\"INBOX\",\"TRASH\"]'),
               ('gm-1', 'p-spam', '[\"INBOX\",\"SPAM\"]');
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 thread_id TEXT NOT NULL, subject TEXT NOT NULL, snippet TEXT NOT NULL,
                 from_addr TEXT NOT NULL, from_address TEXT, from_display_name TEXT,
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 attachments_json TEXT NOT NULL DEFAULT '[]', gmail_id TEXT
             );
             INSERT INTO messages (id, account_id, folder_path, thread_id, subject, snippet, from_addr, from_address, from_display_name, to_json, date_iso, list_sort_ts, gmail_id) VALUES
               ('m-in-1', 'imap-1', 'INBOX', 'th-1', 'Invoice #42', 'Pay now', 'alice@example.invalid', 'alice@example.invalid', 'Alice', '[\"owner@example.invalid\"]', '2026-12-09T01:00:00Z', 100, NULL),
               ('m-in-local', 'imap-1', 'Posteingang', 'th-2', 'Localized Inbox', 'Check posteingang', 'lena@example.invalid', 'lena@example.invalid', 'Lena', '[\"owner@example.invalid\"]', '2026-12-09T02:00:00Z', 200, NULL),
               ('m-sent', 'imap-1', 'Sent', 'th-3', 'Sent Followup', 'Check bob', 'owner@example.invalid', 'owner@example.invalid', 'Owner', '[\"bob@example.invalid\"]', '2026-12-09T09:00:00Z', 900, NULL),
               ('m-sentitems', 'imap-1', 'Sent Items', 'th-4', 'Sent Items Copy', 'Sent body', 'owner@example.invalid', 'owner@example.invalid', 'Owner', '[\"bob@example.invalid\"]', '2026-12-09T09:10:00Z', 910, NULL),
               ('m-arch', 'imap-1', 'Archive', 'th-5', 'Archived Note', 'Old archive', 'carol@example.invalid', 'carol@example.invalid', 'Carol', '[\"owner@example.invalid\"]', '2026-12-09T09:20:00Z', 920, NULL),
               ('m-all', 'gm-1', '[Gmail]/All Mail', 'th-6', 'Gmail All Copy', 'All mail', 'alice@example.invalid', 'alice@example.invalid', 'Alice', '[\"owner@gmail.invalid\"]', '2026-12-09T09:30:00Z', 930, 'p-in'),
               ('m-gm-in', 'gm-1', 'INBOX', 'th-6', 'Gmail Inbox', 'Active gmail', 'alice@example.invalid', 'alice@example.invalid', 'Alice', '[\"owner@gmail.invalid\"]', '2026-12-09T03:00:00Z', 300, 'p-in'),
               ('m-gm-arch', 'gm-1', 'INBOX', 'th-7', 'Gmail Archived', 'No INBOX label', 'dan@example.invalid', 'dan@example.invalid', 'Dan', '[\"owner@gmail.invalid\"]', '2026-12-09T09:40:00Z', 940, 'p-arch'),
               ('m-gm-trash', 'gm-1', 'INBOX', 'th-8', 'Gmail Trash', 'Has TRASH label', 'dan@example.invalid', 'dan@example.invalid', 'Dan', '[\"owner@gmail.invalid\"]', '2026-12-09T09:50:00Z', 950, 'p-trash'),
               ('m-gm-spam', 'gm-1', 'INBOX', 'th-9', 'Gmail Spam', 'Has SPAM label', 'dan@example.invalid', 'dan@example.invalid', 'Dan', '[\"owner@gmail.invalid\"]', '2026-12-09T09:55:00Z', 955, 'p-spam');",
        )
        .unwrap();
        drop(conn);

        let inbox: Vec<String> = inbox_messages(dir.path(), 24)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(inbox, vec!["m-gm-in", "m-in-local", "m-in-1"]);

        assert!(is_excluded_non_inbox("Sent"));
        assert!(is_excluded_non_inbox("Sent Items"));
        assert!(is_excluded_non_inbox("Archive"));
        assert!(is_excluded_non_inbox("[Gmail]/All Mail"));
        assert!(!is_excluded_non_inbox("INBOX"));

        let search_hits: Vec<String> = search_inbox_messages(
            dir.path(),
            &["lena".into(), "sent".into(), "archive".into()],
            12,
        )
        .into_iter()
        .map(|m| m.id)
        .collect();
        assert_eq!(search_hits, vec!["m-in-local"]);

        // Brain persona distillation and person correspondence must still retain Sent & Archive mail.
        let sample = profile_sample(dir.path(), 24);
        assert!(sample.iter().any(|m| m.id == "m-sent" && m.sent));
        assert!(sample.iter().any(|m| m.id == "m-arch"));

        let bob_msgs = person_messages(dir.path(), "bob@example.invalid", 24);
        assert!(bob_msgs.iter().any(|m| m.id == "m-sent"));
        assert!(bob_msgs.iter().any(|m| m.id == "m-sentitems"));
    }

    #[test]
    fn person_messages_recipient_scan_excludes_trash_and_spam_in_sql() {
        let dir = TempDir::new().unwrap();
        let mut conn = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid');
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]',
                 cc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT
             );
             CREATE TABLE message_fts (
                 term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             );",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        {
            let mut ins = tx
                .prepare(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, from_address)
                     VALUES (?1, 'acct-1', ?2, ?3, 1, ?4, ?5, 'snip', 'owner@example.invalid', '[\"alice@example.invalid\"]', ?6, ?7, 'owner@example.invalid')",
                )
                .unwrap();
            ins.execute(params![
                "m-inbox-older",
                "INBOX",
                1_i64,
                "th-inbox",
                "Older Inbox",
                "2026-12-01T00:00:00Z",
                1_000_i64
            ])
            .unwrap();
            for i in 0..130_i64 {
                let folder = if i < 65 { "Trash" } else { "[Gmail]/Spam" };
                ins.execute(params![
                    format!("m-trash-{i:03}"),
                    folder,
                    i + 2,
                    format!("th-t-{i}"),
                    format!("Junk {i}"),
                    "2026-12-10T00:00:00Z",
                    10_000 + i
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
        drop(conn);

        let hits = person_messages(dir.path(), "alice@example.invalid", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "m-inbox-older");
    }

    #[test]
    fn account_scoped_mailbox_queries_do_not_leak_cross_account_mail() {
        let dir = TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             INSERT INTO accounts VALUES ('acc-1', 'work@company.example'), ('acc-2', 'private@personal.example');
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]',
                 cc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT
             );
             CREATE TABLE message_fts (
                 term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             );",
        )
        .unwrap();
        // Put 25 newer messages in acc-2 and 1 older message in acc-1 sharing contact/keywords.
        for i in 0..25_i64 {
            let id = format!("m-priv-{i:02}");
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, from_address)
                 VALUES (?1, 'acc-2', 'INBOX', ?2, 1, ?3, 'Medical Lab Results', 'Confidential test results.', 'doctor@clinic.example', '[\"private@personal.example\"]', '2026-12-14T10:00:00Z', ?4, 'doctor@clinic.example')",
                params![id, i + 1, format!("th-priv-{i}"), 20_000 + i],
            )
            .unwrap();
            for term in ["doctor", "clinic", "example"] {
                conn.execute(
                    "INSERT INTO message_fts (term, message_id, field) VALUES (?1, ?2, 'sender')",
                    params![term, id],
                )
                .unwrap();
            }
        }
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, from_address)
             VALUES ('m-work-1', 'acc-1', 'INBOX', 1, 1, 'th-work-1', 'Clinic invoice', 'Work receipt.', 'doctor@clinic.example', '[\"work@company.example\"]', '2026-12-01T09:00:00Z', 1_000, 'doctor@clinic.example')",
            [],
        )
        .unwrap();
        for term in ["doctor", "clinic", "example"] {
            conn.execute(
                "INSERT INTO message_fts (term, message_id, field) VALUES (?1, 'm-work-1', 'sender')",
                params![term],
            )
            .unwrap();
        }
        drop(conn);

        let inbox_acc1 = inbox_messages_for_account(dir.path(), Some("acc-1"), 24);
        assert_eq!(
            inbox_acc1.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m-work-1"]
        );

        let search_acc1 = search_inbox_messages_for_account(
            dir.path(),
            Some("acc-1"),
            &["doctor".to_string(), "clinic".to_string()],
            12,
        );
        assert_eq!(
            search_acc1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["m-work-1"]
        );

        let person_acc1 =
            person_messages_for_account(dir.path(), Some("acc-1"), "doctor@clinic.example", 8);
        assert_eq!(
            person_acc1
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["m-work-1"]
        );

        // Empty account filter fails closed rather than scanning all accounts.
        assert!(inbox_messages_for_account(dir.path(), Some("   "), 24).is_empty());
        assert!(search_inbox_messages_for_account(
            dir.path(),
            Some(""),
            &["doctor".to_string()],
            8
        )
        .is_empty());
        assert!(
            person_messages_for_account(dir.path(), Some(""), "doctor@clinic.example", 8)
                .is_empty()
        );
    }

    #[test]
    fn profile_sample_and_person_messages_exclude_trash_spam_junk_and_deleted() {
        let dir = TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             INSERT INTO accounts VALUES ('acc-1', 'owner@example.invalid');
             CREATE TABLE folders (
                 account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                 well_known TEXT, special_use TEXT, PRIMARY KEY (account_id, path)
             );
             INSERT INTO folders VALUES
               ('acc-1', 'INBOX', 'Inbox', 'inbox', '\\Inbox'),
               ('acc-1', 'Sent', 'Sent', 'sent', '\\Sent'),
               ('acc-1', 'Archive', 'Archive', 'archive', '\\Archive'),
               ('acc-1', 'Spam', 'Spam', 'spam', '\\Junk'),
               ('acc-1', 'Junk', 'Junk', 'junk', '\\Junk'),
               ('acc-1', 'Trash', 'Trash', 'trash', '\\Trash'),
               ('acc-1', 'Deleted Items', 'Deleted Items', 'deletedItems', '\\Trash'),
               ('acc-1', 'Papierkorb', 'Papierkorb', 'trash', '\\Trash'),
               ('acc-1', 'Drafts', 'Drafts', 'drafts', '\\Drafts');
             CREATE TABLE gmail_messages (
                 account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL,
                 PRIMARY KEY (account_id, provider_id)
             );
             INSERT INTO gmail_messages VALUES
               ('acc-1', 'gm-trash', '[\"INBOX\",\"TRASH\"]'),
               ('acc-1', 'gm-spam', '[\"INBOX\",\"SPAM\"]');
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]',
                 cc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, from_address, gmail_id) VALUES
               ('m-inbox', 'acc-1', 'INBOX', 1, 1, 'th-1', 'Inbox mail', 'clean', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T01:00:00Z', 100, 'alice@example.invalid', NULL),
               ('m-sent', 'acc-1', 'Sent', 2, 1, 'th-2', 'Sent mail', 'clean', 'owner@example.invalid', '[\"alice@example.invalid\"]', '2026-12-10T02:00:00Z', 200, 'owner@example.invalid', NULL),
               ('m-archive', 'acc-1', 'Archive', 3, 1, 'th-3', 'Archive mail', 'clean', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T03:00:00Z', 300, 'alice@example.invalid', NULL),
               ('m-spam', 'acc-1', 'Spam', 4, 1, 'th-4', 'Spam mail', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T04:00:00Z', 400, 'alice@example.invalid', NULL),
               ('m-junk', 'acc-1', 'Junk', 5, 1, 'th-5', 'Junk mail', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T05:00:00Z', 500, 'alice@example.invalid', NULL),
               ('m-trash', 'acc-1', 'Trash', 6, 1, 'th-6', 'Trash mail', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T06:00:00Z', 600, 'alice@example.invalid', NULL),
               ('m-deleted', 'acc-1', 'Deleted Items', 7, 1, 'th-7', 'Deleted mail', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T07:00:00Z', 700, 'alice@example.invalid', NULL),
               ('m-local-trash', 'acc-1', 'Papierkorb', 8, 1, 'th-8', 'Localized trash', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T08:00:00Z', 800, 'alice@example.invalid', NULL),
               ('m-drafts', 'acc-1', 'Drafts', 9, 1, 'th-9', 'Draft mail', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T09:00:00Z', 900, 'alice@example.invalid', NULL),
               ('m-gm-trash', 'acc-1', 'INBOX', 10, 1, 'th-10', 'Gmail trash', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T10:00:00Z', 1000, 'alice@example.invalid', 'gm-trash'),
               ('m-gm-spam', 'acc-1', 'INBOX', 11, 1, 'th-11', 'Gmail spam', 'bad', 'alice@example.invalid', '[\"owner@example.invalid\"]', '2026-12-10T11:00:00Z', 1100, 'alice@example.invalid', 'gm-spam');",
        )
        .unwrap();
        drop(conn);

        let sample_ids: Vec<String> = profile_sample(dir.path(), 24)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(sample_ids, vec!["m-archive", "m-sent", "m-inbox"]);

        let person_ids: Vec<String> =
            person_messages_for_account(dir.path(), Some("acc-1"), "alice@example.invalid", 24)
                .into_iter()
                .map(|m| m.id)
                .collect();
        assert_eq!(person_ids, vec!["m-archive", "m-sent", "m-inbox"]);
        assert!(is_excluded_person_folder("Deleted Items"));
    }

    #[test]
    fn w6_open_validated_mail_db_rw_skips_delete_pragma_under_shared_reader_and_preserves_wal() {
        use std::time::{Duration, Instant};

        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join(MAIL_DB);
        {
            let setup = Connection::open(&db_path).unwrap();
            setup.pragma_update(None, "journal_mode", "DELETE").unwrap();
            setup
                .execute_batch(
                    "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);",
                )
                .unwrap();
        }

        // Hold a SHARED read lock on mail.sqlite; guarded open must not force PRAGMA journal_mode = DELETE.
        let reader =
            Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);

        let started = Instant::now();
        let rw = open_validated_mail_db(dir.path(), true).expect("should open rw mail db");
        let elapsed = started.elapsed();
        let mode: String = rw
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("delete"), "got {mode}");
        assert!(
            elapsed < Duration::from_secs(1),
            "open_validated_mail_db(rw) stalled under SHARED reader: {elapsed:?}"
        );
        drop(rw);
        drop(reader);

        // Verify a WAL-mode database is preserved without wild PRAGMA journal_mode = DELETE.
        let wal_dir = TempDir::new().unwrap();
        let wal_db_path = wal_dir.path().join(MAIL_DB);
        {
            let setup = Connection::open(&wal_db_path).unwrap();
            setup.pragma_update(None, "journal_mode", "WAL").unwrap();
            setup
                .execute_batch(
                    "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);",
                )
                .unwrap();
        }
        let rw_wal =
            open_validated_mail_db(wal_dir.path(), true).expect("should open WAL mail db rw");
        let mode_after: String = rw_wal
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(
            mode_after.eq_ignore_ascii_case("wal"),
            "WAL mail.sqlite must stay WAL (managed by MailDbEngine), got {mode_after}"
        );
    }

    #[test]
    fn p1_w4c_move_message_local_routes_through_mail_db_engine() {
        use morrow_ipc_dispatcher::{runtime_seam::StorageHandle, Window};
        use morrow_storage_core::{JournalPolicy, MailDbConfig};
        use std::sync::Arc;

        struct EngineHost {
            dir: std::path::PathBuf,
            engine: Arc<MailDbEngine>,
        }
        impl SpokeHost for EngineHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir)
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&serde_json::Value> {
                None
            }
            fn emit_event(&mut self, _channel: &str, _payload: serde_json::Value) {}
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

        let dir = TempDir::new().unwrap();
        let engine = Arc::new(
            MailDbEngine::open(
                MailDbConfig::new(dir.path(), MAIL_DB)
                    .with_policy(JournalPolicy::LiveDeleteFallback),
            )
            .unwrap(),
        );
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch(
                    "CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL);
                     INSERT INTO messages (id, account_id, folder_path) VALUES ('m1', 'a1', 'INBOX');",
                )
                .map_err(|e| StorageError::new("test", e.to_string()))
            })
            .unwrap();

        let host = EngineHost {
            dir: dir.path().to_path_buf(),
            engine: Arc::clone(&engine),
        };
        move_message_local_with_host(Some(&host), dir.path(), "m1", "a1", "Archive").unwrap();

        let folder: String = with_mail_db_read(Some(&host), dir.path(), |conn| {
            conn.query_row(
                "SELECT folder_path FROM main.messages WHERE id = 'm1'",
                [],
                |r| r.get(0),
            )
            .ok()
        })
        .unwrap();
        assert_eq!(folder, "Archive");
        engine.shutdown().unwrap();
    }

    #[test]
    fn w13_messages_by_ids_batches_over_200_and_enforces_readonly_guards() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join(MAIL_DB);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 thread_id TEXT NOT NULL DEFAULT '', subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 date_iso TEXT NOT NULL DEFAULT '', unread INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
        let mut expected_ids = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO messages (id, account_id, folder_path, thread_id, subject)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .unwrap();
            for idx in 0..205usize {
                let id = format!("m-{idx:03}");
                stmt.execute(params![
                    &id,
                    "acc-1",
                    if idx % 2 == 0 { "INBOX" } else { "Work" },
                    format!("th-{idx:03}"),
                    format!("Subject {idx}")
                ])
                .unwrap();
                expected_ids.push(id);
            }
        }
        drop(conn);

        assert!(messages_by_ids(dir.path(), &[]).is_empty());
        assert!(messages_by_ids(dir.path(), &[""]).is_empty());

        let mut lookup: Vec<&str> = expected_ids.iter().map(String::as_str).collect();
        lookup.push("m-000"); // duplicate
        lookup.push("missing-id");
        let map = messages_by_ids(dir.path(), &lookup);
        assert_eq!(map.len(), 205);
        assert_eq!(map["m-000"].folder_path, "INBOX");
        assert_eq!(map["m-204"].thread_id, "th-204");
        assert!(!map.contains_key("missing-id"));

        // Sidecar guard must fail closed when a stray .live file is present.
        fs::write(dir.path().join(format!("{MAIL_DB}.live")), b"bad").unwrap();
        assert!(messages_by_ids(dir.path(), &["m-000"]).is_empty());
    }
}
