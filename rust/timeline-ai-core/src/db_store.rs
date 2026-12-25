use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, verify_sqlite_sidecars, SqliteOpenOptions, SqliteSidecarMode,
    DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_ipc_dispatcher::cancel::CancelToken;
use morrow_storage_core::{MailDbEngine, ReadLane, StorageError, WritePriority};
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

use crate::crypto::{new_uuid_v4, read_regular_file_nofollow, sha256_hex};
use crate::extract::{hash_json, html_to_plain, validate_document, TimelineError};
use crate::timeline::date_evidence;

#[derive(Debug, Clone)]
pub struct MailRow {
    pub id: String,
    pub account_id: String,
    pub folder_path: String,
    pub thread_id: String,
    pub gmail_id: Option<String>,
    pub uid: i64,
    pub uid_validity: i64,
    pub rfc_message_id: Option<String>,
    pub subject: String,
    pub from_addr: String,
    pub from_address: String,
    pub from_display_name: Option<String>,
    pub to_json: String,
    pub cc_json: String,
    pub date_iso: String,
    pub date_source: Option<String>,
    pub text_body: Option<String>,
    pub html_body: Option<String>,
    pub body_complete: i64,
    pub body_warning: Option<String>,
    pub attachments_json: String,
    pub recipient_headers_json: String,
    pub draft_pending: i64,
}

impl MailRow {
    pub fn fingerprint(&self) -> String {
        hash_json(&json!([
            self.account_id,
            self.id,
            self.thread_id,
            self.gmail_id,
            self.uid,
            self.uid_validity,
            self.folder_path,
            self.rfc_message_id,
            self.subject,
            self.from_addr,
            self.from_address,
            self.from_display_name,
            self.to_json,
            self.cc_json,
            self.date_iso,
            self.date_source,
            self.text_body,
            self.html_body,
            self.body_complete,
            self.body_warning,
            self.attachments_json,
            self.recipient_headers_json,
            self.draft_pending,
        ]))
    }

    pub fn message_preview(&self) -> Value {
        let ev = date_evidence(Some(self.date_iso.as_str()), self.date_source.as_deref());
        let complete =
            self.body_complete == 1 && self.body_warning.as_deref().unwrap_or("").is_empty();
        let subj: String = self.subject.chars().take(500).collect();
        let from: String = self.from_addr.chars().take(500).collect();
        json!({
            "messageId": self.id,
            "accountId": self.account_id,
            "threadId": if self.thread_id.is_empty() { &self.id } else { &self.thread_id },
            "subject": subj,
            "from": from,
            "date": ev.date,
            "dateSource": ev.date_source,
            "complete": complete,
        })
    }

    pub fn plain_text(&self) -> String {
        match self.text_body.as_deref() {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => html_to_plain(self.html_body.as_deref().unwrap_or("")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccountRow {
    pub id: String,
    pub email: String,
    pub created_at: Value,
}

pub(crate) fn verify_db_sidecars_and_path(profile_dir: &Path) -> Result<PathBuf, TimelineError> {
    let canon_dir = verify_sqlite_sidecars(
        profile_dir,
        "mail.sqlite",
        SqliteSidecarMode::LiveSqlite,
        DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    )
    .map_err(|e| {
        let msg = if e.code == "mail_sidecar" || e.code == "mail_journal" {
            "Mailbox database has active sidecar files."
        } else {
            "Mailbox database failed safe file verification."
        };
        TimelineError::new("timeline-failed", msg)
    })?;
    let canon_db = morrow_fs_guard::strip_windows_verbatim(canon_dir).join("mail.sqlite");
    if matches!(
        std::fs::symlink_metadata(&canon_db),
        Err(ref err) if err.kind() == std::io::ErrorKind::NotFound
    ) {
        return Err(TimelineError::new(
            "timeline-failed",
            "Mailbox database is unavailable.",
        ));
    }
    morrow_fs_guard::stat_regular_nofollow(&canon_db).map_err(|_| {
        TimelineError::new(
            "timeline-failed",
            "Mailbox database failed safe file verification.",
        )
    })?;
    Ok(canon_db)
}

pub(crate) fn query_data_version(conn: &Connection) -> Result<i64, TimelineError> {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
        .map_err(|_| TimelineError::new("timeline-failed", "Database version check failed."))
}

pub fn open_timeline_db_readonly(profile_dir: &Path) -> Result<Connection, TimelineError> {
    let opts = SqliteOpenOptions::read_only(SqliteSidecarMode::LiveSqlite, 5_000)
        .with_cache_size_kib(-16_384);
    open_sqlite_guarded(profile_dir, "mail.sqlite", &opts)
        .map_err(|_| TimelineError::new("timeline-failed", "Mailbox database could not be opened."))
}

pub(crate) fn open_timeline_db_unmigrated_with_path(
    profile_dir: &Path,
) -> Result<(Connection, PathBuf), TimelineError> {
    let db_path = verify_db_sidecars_and_path(profile_dir)?;
    let opts = SqliteOpenOptions {
        mode: SqliteSidecarMode::LiveSqlite,
        flags: OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        busy_timeout_ms: 5_000,
        cache_size_kib: None,
        delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    };
    let conn = open_sqlite_guarded(profile_dir, "mail.sqlite", &opts).map_err(|_| {
        TimelineError::new("timeline-failed", "Mailbox database could not be opened.")
    })?;
    Ok((conn, db_path))
}

pub(crate) fn with_timeline_db_read<T, F>(
    engine: Option<&MailDbEngine>,
    cancel: Option<&CancelToken>,
    profile_dir: &Path,
    f: F,
) -> Result<T, TimelineError>
where
    F: FnOnce(&Connection) -> Result<T, TimelineError>,
{
    if let Some(engine) = engine {
        let mut out: Option<Result<T, TimelineError>> = None;
        engine
            .read(ReadLane::Pooled, cancel, |conn| {
                out = Some(f(conn));
                Ok(())
            })
            .map_err(|_| {
                TimelineError::new("timeline-failed", "Mailbox database could not be opened.")
            })?;
        return out.unwrap_or_else(|| {
            Err(TimelineError::new(
                "timeline-failed",
                "Mailbox database could not be opened.",
            ))
        });
    }
    let conn = open_timeline_db_readonly(profile_dir)?;
    f(&conn)
}

pub(crate) fn with_timeline_db_write<T, F>(
    engine: Option<&MailDbEngine>,
    profile_dir: &Path,
    priority: WritePriority,
    f: F,
) -> Result<T, TimelineError>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T, TimelineError> + Send + 'static,
{
    if let Some(engine) = engine {
        return engine
            .write_raw(priority, move |conn| match f(conn) {
                Ok(v) => Ok(Ok(v)),
                Err(tl_err) => Ok(Err(tl_err)),
            })
            .map_err(|_: StorageError| {
                TimelineError::new("timeline-failed", "Mailbox database write failed.")
            })?;
    }
    let conn = open_timeline_db_unmigrated(profile_dir)?;
    f(&conn)
}

pub fn open_timeline_db_unmigrated(profile_dir: &Path) -> Result<Connection, TimelineError> {
    open_timeline_db_unmigrated_with_path(profile_dir).map(|(conn, _)| conn)
}

#[cfg(test)]
pub fn open_timeline_db(profile_dir: &Path) -> Result<Connection, TimelineError> {
    let conn = open_timeline_db_unmigrated(profile_dir)?;
    migrate(&conn)?;
    Ok(conn)
}

pub fn migrate(conn: &Connection) -> Result<(), TimelineError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS timeline_meta (name TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS timelines (
             id TEXT PRIMARY KEY,
             document_json TEXT NOT NULL,
             revision INTEGER NOT NULL,
             generated_at TEXT NOT NULL,
             digest TEXT NOT NULL,
             prompt_version TEXT NOT NULL,
             usage_json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS timeline_source_ids (
             local_key TEXT PRIMARY KEY,
             public_id TEXT NOT NULL UNIQUE,
             account_id TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS timeline_sources (
             timeline_id TEXT NOT NULL,
             account_id TEXT NOT NULL,
             message_id TEXT NOT NULL,
             thread_id TEXT NOT NULL,
             fingerprint TEXT NOT NULL,
             PRIMARY KEY(timeline_id, message_id)
         );
         CREATE INDEX IF NOT EXISTS timeline_sources_account ON timeline_sources(account_id, timeline_id);
         CREATE TABLE IF NOT EXISTS timeline_jobs (
             id TEXT PRIMARY KEY,
             owner INTEGER NOT NULL,
             state TEXT NOT NULL,
             created_at TEXT NOT NULL,
             calls INTEGER NOT NULL DEFAULT 0
         );
         UPDATE timeline_jobs SET state = 'interrupted' WHERE state = 'running';",
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Failed to initialize timeline storage."))?;

    let ns_id = new_uuid_v4()
        .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?;
    conn.execute(
        "INSERT OR IGNORE INTO timeline_meta(name, value) VALUES ('namespace', ?1)",
        [ns_id],
    )
    .map_err(|_| {
        TimelineError::new(
            "timeline-failed",
            "Failed to initialize timeline namespace.",
        )
    })?;
    Ok(())
}

pub fn namespace(conn: &Connection) -> Result<String, TimelineError> {
    conn.query_row(
        "SELECT value FROM main.timeline_meta WHERE name = 'namespace'",
        [],
        |r| r.get(0),
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Timeline namespace missing."))
}

pub fn public_identity_key(account: &AccountRow, kind: &str, identity: &str) -> String {
    serde_json::to_string(&json!([account.id, account.created_at, kind, identity]))
        .unwrap_or_default()
}

pub fn lookup_public_identity(
    conn: &Connection,
    account: &AccountRow,
    kind: &str,
    identity: &str,
) -> Result<Option<String>, TimelineError> {
    if !table_exists(conn, "timeline_source_ids") {
        return Ok(None);
    }
    let key = public_identity_key(account, kind, identity);
    conn.query_row(
        "SELECT public_id FROM main.timeline_source_ids WHERE local_key = ?1",
        [&key],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(|_| TimelineError::new("timeline-failed", "Identity query failed."))
}

fn query_public_identities_by_keys(
    conn: &Connection,
    keys: &[&str],
    out: &mut HashMap<String, String>,
) -> Result<(), TimelineError> {
    for chunk in keys.chunks(250) {
        let placeholders = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT local_key, public_id FROM main.timeline_source_ids WHERE local_key IN ({placeholders})"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|_| TimelineError::new("timeline-failed", "Identity query failed."))?;
        let rows = stmt
            .query_map(params_from_iter(chunk.iter().copied()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|_| TimelineError::new("timeline-failed", "Identity query failed."))?;
        for row in rows {
            let (k, v) =
                row.map_err(|_| TimelineError::new("timeline-failed", "Identity query failed."))?;
            out.insert(k, v);
        }
    }
    Ok(())
}

fn resolve_public_identities_batch_with_hook<F>(
    conn: &Connection,
    requests: &[(&AccountRow, &str, &str)],
    before_insert: F,
) -> Result<HashMap<String, String>, TimelineError>
where
    F: FnOnce(),
{
    let mut out = HashMap::new();
    if requests.is_empty() {
        return Ok(out);
    }
    let mut pending: Vec<(String, String)> = Vec::new();
    let mut seen = HashSet::new();
    for &(account, kind, identity) in requests {
        let key = public_identity_key(account, kind, identity);
        if seen.insert(key.clone()) {
            pending.push((key, account.id.clone()));
        }
    }

    let pending_keys: Vec<&str> = pending.iter().map(|(k, _)| k.as_str()).collect();
    query_public_identities_by_keys(conn, &pending_keys, &mut out)?;

    let missing: Vec<(String, String, String)> = pending
        .into_iter()
        .filter(|(k, _)| !out.contains_key(k))
        .map(|(k, acct_id)| {
            let id = new_uuid_v4()
                .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?;
            Ok((k, id, acct_id))
        })
        .collect::<Result<Vec<_>, TimelineError>>()?;

    if !missing.is_empty() {
        before_insert();
        conn.execute("BEGIN IMMEDIATE", [])
            .map_err(|_| TimelineError::new("timeline-failed", "Transaction failed."))?;
        let res = (|| -> Result<(), TimelineError> {
            let mut stmt = conn
                .prepare_cached(
                    "INSERT OR IGNORE INTO main.timeline_source_ids(local_key, public_id, account_id) VALUES (?1, ?2, ?3)",
                )
                .map_err(|_| TimelineError::new("timeline-failed", "Identity insert failed."))?;
            let mut conflicted: Vec<&str> = Vec::new();
            for (k, id, acct_id) in &missing {
                let changes = stmt.execute(params![k, id, acct_id]).map_err(|_| {
                    TimelineError::new("timeline-failed", "Identity insert failed.")
                })?;
                if changes == 0 {
                    conflicted.push(k.as_str());
                } else {
                    out.insert(k.clone(), id.clone());
                }
            }
            if !conflicted.is_empty() {
                query_public_identities_by_keys(conn, &conflicted, &mut out)?;
                if conflicted.iter().any(|&k| !out.contains_key(k)) {
                    return Err(TimelineError::new(
                        "timeline-failed",
                        "Identity insert failed.",
                    ));
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute("COMMIT", [])
                    .map_err(|_| TimelineError::new("timeline-failed", "Transaction failed."))?;
            }
            Err(err) => {
                let _ = conn.execute("ROLLBACK", []);
                return Err(err);
            }
        }
    }

    Ok(out)
}

pub fn resolve_public_identities_batch(
    conn: &Connection,
    requests: &[(&AccountRow, &str, &str)],
) -> Result<HashMap<String, String>, TimelineError> {
    resolve_public_identities_batch_with_hook(conn, requests, || {})
}

#[derive(Debug, Clone)]
pub struct CachedSchema {
    pub messages_cols: HashSet<String>,
    pub accounts_cols: HashSet<String>,
}

impl CachedSchema {
    pub fn load(conn: &Connection) -> Self {
        Self {
            messages_cols: table_cols(conn, "messages"),
            accounts_cols: table_cols(conn, "accounts"),
        }
    }
}

fn table_cols(conn: &Connection, table: &str) -> HashSet<String> {
    let mut cols = HashSet::new();
    let sql = format!("SELECT name FROM pragma_table_info('{table}')");
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for col in rows.flatten() {
                cols.insert(col);
            }
        }
    }
    cols
}

fn message_select_cols(
    cols: &HashSet<String>,
    alias: Option<&str>,
    include_bodies: bool,
) -> String {
    let qualify = |name: &str| -> String {
        match alias {
            Some(a) => format!("{a}.{name}"),
            None => name.to_string(),
        }
    };
    let pick = |name: &str, fallback: &str| -> String {
        if cols.contains(name) {
            qualify(name)
        } else {
            format!("{fallback} AS {name}")
        }
    };
    let text_col = if include_bodies {
        pick("text_body", "NULL")
    } else {
        "NULL AS text_body".to_string()
    };
    let html_col = if include_bodies {
        pick("html_body", "NULL")
    } else {
        "NULL AS html_body".to_string()
    };
    let att_col = if include_bodies {
        pick("attachments_json", "'[]'")
    } else {
        "'[]' AS attachments_json".to_string()
    };
    let rec_col = if include_bodies {
        pick("recipient_headers_json", "'{}'")
    } else {
        "'{}' AS recipient_headers_json".to_string()
    };
    format!(
        "{}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {text_col}, {html_col}, {}, {}, {att_col}, {rec_col}, {}",
        pick("id", "''"),
        pick("account_id", "''"),
        pick("folder_path", "''"),
        pick("thread_id", "''"),
        pick("gmail_id", "NULL"),
        pick("uid", "0"),
        pick("uid_validity", "0"),
        pick("rfc_message_id", "NULL"),
        pick("subject", "''"),
        pick("from_addr", "''"),
        pick("from_address", "''"),
        pick("from_display_name", "NULL"),
        pick("to_json", "'[]'"),
        pick("cc_json", "'[]'"),
        pick("date_iso", "''"),
        pick("date_source", "NULL"),
        pick("body_complete", "0"),
        pick("body_warning", "NULL"),
        pick("draft_pending", "0"),
    )
}

fn message_select_sql(conn: &Connection) -> String {
    let cols = table_cols(conn, "messages");
    format!(
        "SELECT {} FROM main.messages",
        message_select_cols(&cols, None, true)
    )
}

fn map_mail_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MailRow> {
    Ok(MailRow {
        id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
        account_id: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        folder_path: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        thread_id: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        gmail_id: r.get(4)?,
        uid: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
        uid_validity: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
        rfc_message_id: r.get(7)?,
        subject: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
        from_addr: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
        from_address: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
        from_display_name: r.get(11)?,
        to_json: r
            .get::<_, Option<String>>(12)?
            .unwrap_or_else(|| "[]".into()),
        cc_json: r
            .get::<_, Option<String>>(13)?
            .unwrap_or_else(|| "[]".into()),
        date_iso: r.get::<_, Option<String>>(14)?.unwrap_or_default(),
        date_source: r.get(15)?,
        text_body: r.get(16)?,
        html_body: r.get(17)?,
        body_complete: r.get::<_, Option<i64>>(18)?.unwrap_or(0),
        body_warning: r.get(19)?,
        attachments_json: r
            .get::<_, Option<String>>(20)?
            .unwrap_or_else(|| "[]".into()),
        recipient_headers_json: r
            .get::<_, Option<String>>(21)?
            .unwrap_or_else(|| "{}".into()),
        draft_pending: r.get::<_, Option<i64>>(22)?.unwrap_or(0),
    })
}

pub fn messages_by_ids_batch(
    conn: &Connection,
    schema: &CachedSchema,
    ids: &[&str],
) -> Result<HashMap<String, MailRow>, TimelineError> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let mut unique_ids = Vec::with_capacity(ids.len());
    let mut seen = HashSet::new();
    for &id in ids {
        if !id.is_empty() && seen.insert(id) {
            unique_ids.push(id);
        }
    }
    let cols_sql = message_select_cols(&schema.messages_cols, None, true);
    for chunk in unique_ids.chunks(250) {
        let placeholders = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {cols_sql} FROM main.messages WHERE id COLLATE BINARY IN ({placeholders})"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|_| TimelineError::new("timeline-failed", "Message query failed."))?;
        let rows = stmt
            .query_map(params_from_iter(chunk.iter().copied()), map_mail_row)
            .map_err(|_| TimelineError::new("timeline-failed", "Message query failed."))?;
        for row in rows {
            let row =
                row.map_err(|_| TimelineError::new("timeline-failed", "Message query failed."))?;
            out.insert(row.id.clone(), row);
        }
    }
    Ok(out)
}

pub fn thread_messages(
    conn: &Connection,
    account_id: &str,
    thread_id: &str,
) -> Result<Vec<MailRow>, TimelineError> {
    let sql = format!(
        "{} WHERE account_id COLLATE BINARY = ?1 AND (thread_id COLLATE BINARY = ?2 OR id COLLATE BINARY = ?2)",
        message_select_sql(conn)
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|_| TimelineError::new("timeline-failed", "Thread query failed."))?;
    let rows = stmt
        .query_map(params![account_id, thread_id], map_mail_row)
        .map_err(|_| TimelineError::new("timeline-failed", "Thread query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| TimelineError::new("timeline-failed", "Thread query failed."))?;
    Ok(rows)
}

pub fn inspect_search_tokens(query: &str) -> Result<Vec<String>, TimelineError> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-'))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    if tokens.is_empty() || tokens.len() > 16 || tokens.iter().any(|t| t.len() > 128) {
        return Err(TimelineError::new(
            "timeline-query",
            "Enter a simpler local search query.",
        ));
    }
    Ok(tokens)
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .is_ok_and(|v| v != 0)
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

fn fts_query_terms(tokens: &[String]) -> Vec<String> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    for tok in tokens {
        for sub in tok
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
        {
            let folded = sub.to_lowercase();
            if !folded.is_empty() && seen.insert(folded.clone()) {
                terms.push(folded);
                if terms.len() >= 16 {
                    return terms;
                }
            }
        }
    }
    terms
}

fn search_messages_fts(
    conn: &Connection,
    account_id: Option<&str>,
    tokens: &[String],
) -> Result<Vec<MailRow>, TimelineError> {
    const FTS_PROBE_LIMIT: i64 = 2049;
    const ACCOUNT_PROBE_LIMIT: i64 = 8192;
    const ACCOUNT_TERM_PROBE_LIMIT: i64 = 65536;

    let fts_terms = fts_query_terms(tokens);
    if fts_terms.is_empty() {
        return Ok(Vec::new());
    }

    let mut probed = Vec::with_capacity(fts_terms.len());
    for term in fts_terms {
        let upper = prefix_upper(&term);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT 1 FROM main.message_fts WHERE term >= ?1 AND term < ?2 LIMIT ?3)",
                params![&term, &upper, FTS_PROBE_LIMIT],
                |r| r.get(0),
            )
            .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?;
        if count == 0 {
            return Ok(Vec::new());
        }
        probed.push((count, term, upper));
    }
    probed.sort_by_key(|entry| entry.0);
    let Some((seed, rest)) = probed.split_first() else {
        return Ok(Vec::new());
    };

    let acct = account_id.filter(|a| !a.is_empty());
    let mut account_first = false;
    if let Some(a) = acct {
        let acct_size: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 LIMIT ?2)",
                params![a, ACCOUNT_PROBE_LIMIT + 1],
                |r| r.get(0),
            )
            .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?;
        if acct_size == 0 {
            return Ok(Vec::new());
        }
        account_first = acct_size < seed.0;
        if !account_first && acct_size <= ACCOUNT_PROBE_LIMIT && seed.0 >= FTS_PROBE_LIMIT {
            let threshold = ACCOUNT_TERM_PROBE_LIMIT.min(acct_size * 8);
            let term_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM main.message_fts WHERE term >= ?1 AND term < ?2 LIMIT ?3)",
                    params![&seed.1, &seed.2, threshold + 1],
                    |r| r.get(0),
                )
                .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?;
            account_first = term_cnt > threshold;
        }
    }

    let mut bindings: Vec<rusqlite::types::Value> =
        vec![seed.1.clone().into(), seed.2.clone().into()];
    let mut scope_clause = String::new();
    if let Some(a) = acct {
        scope_clause.push_str(" AND scoped.account_id COLLATE BINARY = ?");
        bindings.push(a.to_owned().into());
    }
    let seed_from = if acct.is_none() {
        "main.message_fts f"
    } else if account_first {
        "main.messages scoped CROSS JOIN main.message_fts f ON f.message_id = scoped.id"
    } else {
        "main.message_fts f CROSS JOIN main.messages scoped ON scoped.id = f.message_id"
    };

    let mut sql = format!(
        "WITH search_seed AS MATERIALIZED (
            SELECT DISTINCT f.message_id
            FROM {seed_from}
            WHERE f.term >= ? AND f.term < ?{scope_clause}
        )"
    );
    let mut joins = String::new();
    let term_from = if account_first || seed.0 < FTS_PROBE_LIMIT {
        "search_seed s CROSS JOIN main.message_fts f ON f.message_id = s.message_id"
    } else {
        "main.message_fts f"
    };
    for (idx, (_, term, upper)) in rest.iter().enumerate() {
        let number = idx + 1;
        sql.push_str(&format!(
            ", search_term_{number} AS MATERIALIZED (
                SELECT DISTINCT f.message_id
                FROM {term_from}
                WHERE f.term >= ? AND f.term < ?
            )"
        ));
        bindings.push(term.clone().into());
        bindings.push(upper.clone().into());
        joins.push_str(&format!(
            " CROSS JOIN search_term_{number} t{number} ON t{number}.message_id = t0.message_id"
        ));
    }

    let cols = table_cols(conn, "messages");
    let sort_col = if cols.contains("list_sort_ts") {
        "m.list_sort_ts"
    } else {
        "m.date_iso"
    };
    let where_acct = if let Some(a) = acct {
        bindings.push(a.to_owned().into());
        " WHERE m.account_id COLLATE BINARY = ?"
    } else {
        ""
    };
    sql.push_str(&format!(
        ", search_page AS MATERIALIZED (
            SELECT m.id AS message_key, {sort_col} AS sort_key
            FROM search_seed t0{joins}
            CROSS JOIN main.messages m ON m.id = t0.message_id{where_acct}
            ORDER BY sort_key DESC, message_key DESC
            LIMIT 1001
        )
        SELECT {}
        FROM search_page p
        CROSS JOIN main.messages m ON m.id = p.message_key
        ORDER BY p.sort_key DESC, p.message_key DESC",
        message_select_cols(&cols, Some("m"), false)
    ));

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?;
    let rows = stmt
        .query_map(params_from_iter(bindings.iter()), map_mail_row)
        .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?;
    Ok(rows)
}

fn search_messages_scan(
    conn: &Connection,
    account_id: Option<&str>,
    tokens: &[String],
) -> Result<Vec<MailRow>, TimelineError> {
    let sql = if account_id.is_some_and(|a| !a.is_empty()) {
        format!(
            "{} WHERE account_id COLLATE BINARY = ?1 ORDER BY date_iso DESC, id DESC LIMIT 1001",
            message_select_sql(conn)
        )
    } else {
        format!(
            "{} ORDER BY date_iso DESC, id DESC LIMIT 1001",
            message_select_sql(conn)
        )
    };
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?;
    let candidates: Vec<MailRow> = if let Some(acct) = account_id.filter(|a| !a.is_empty()) {
        stmt.query_map([acct], map_mail_row)
            .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?
    } else {
        stmt.query_map([], map_mail_row)
            .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| TimelineError::new("timeline-failed", "Search query failed."))?
    };

    Ok(candidates
        .into_iter()
        .filter(|row| {
            let hay = format!(
                "{}\n{}\n{}\n{}",
                row.subject,
                row.from_addr,
                row.text_body.as_deref().unwrap_or(""),
                row.html_body.as_deref().unwrap_or("")
            )
            .to_lowercase();
            tokens.iter().all(|tok| hay.contains(tok))
        })
        .collect())
}

pub fn search_messages(
    conn: &Connection,
    account_id: Option<&str>,
    tokens: &[String],
) -> Result<Vec<MailRow>, TimelineError> {
    if table_exists(conn, "message_fts") {
        search_messages_fts(conn, account_id, tokens)
    } else {
        search_messages_scan(conn, account_id, tokens)
    }
}

pub fn accounts_by_ids_batch(
    conn: &Connection,
    schema: &CachedSchema,
    ids: &[&str],
) -> Result<HashMap<String, AccountRow>, TimelineError> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let mut unique_ids = Vec::with_capacity(ids.len());
    let mut seen = HashSet::new();
    for &id in ids {
        if !id.is_empty() && seen.insert(id) {
            unique_ids.push(id);
        }
    }
    let created_col = if schema.accounts_cols.contains("created_at") {
        "created_at"
    } else {
        "0 AS created_at"
    };
    let email_col = if schema.accounts_cols.contains("email") {
        "email"
    } else {
        "'' AS email"
    };
    for chunk in unique_ids.chunks(250) {
        let placeholders = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id, {email_col}, {created_col} FROM main.accounts WHERE id COLLATE BINARY IN ({placeholders})"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|_| TimelineError::new("timeline-failed", "Account lookup failed."))?;
        let rows = stmt
            .query_map(params_from_iter(chunk.iter().copied()), |r| {
                let created_val = match r.get::<_, rusqlite::types::Value>(2) {
                    Ok(rusqlite::types::Value::Integer(n)) => json!(n),
                    Ok(rusqlite::types::Value::Text(s)) => Value::String(s),
                    _ => json!(0),
                };
                Ok(AccountRow {
                    id: r.get(0)?,
                    email: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    created_at: created_val,
                })
            })
            .map_err(|_| TimelineError::new("timeline-failed", "Account lookup failed."))?;
        for row in rows {
            let row =
                row.map_err(|_| TimelineError::new("timeline-failed", "Account lookup failed."))?;
            out.insert(row.id.clone(), row);
        }
    }
    Ok(out)
}

pub fn save_timeline(
    conn: &Connection,
    doc: &Value,
    records: &[(String, String, String, String)],
    digest: &str,
    prompt_version: &str,
    usage: &Value,
) -> Result<(), TimelineError> {
    validate_document(doc).map_err(|c| TimelineError::new(c, "Timeline document invalid."))?;
    let id = doc["timeline_id"].as_str().unwrap_or("");
    let generated_at = doc["generated_at"].as_str().unwrap_or("");
    let doc_str = serde_json::to_string(doc).unwrap_or_default();
    let usage_str = serde_json::to_string(usage).unwrap_or_default();

    conn.execute("BEGIN IMMEDIATE", [])
        .map_err(|_| TimelineError::new("timeline-failed", "Transaction failed."))?;
    let res = (|| -> Result<(), TimelineError> {
        conn.execute(
            "INSERT INTO main.timelines(id, document_json, revision, generated_at, digest, prompt_version, usage_json)
             VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6)",
            params![id, doc_str, generated_at, digest, prompt_version, usage_str],
        )
        .map_err(|_| TimelineError::new("timeline-failed", "Failed to save timeline."))?;
        for (acct_id, msg_id, thread_id, fp) in records {
            conn.execute(
                "INSERT INTO main.timeline_sources(timeline_id, account_id, message_id, thread_id, fingerprint)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, acct_id, msg_id, thread_id, fp],
            )
            .map_err(|_| TimelineError::new("timeline-failed", "Failed to save timeline source."))?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn.execute("COMMIT", []).map(|_| ()).map_err(|_| {
            let _ = conn.execute("ROLLBACK", []);
            TimelineError::new("timeline-failed", "Failed to save timeline.")
        }),
        Err(err) => {
            let _ = conn.execute("ROLLBACK", []);
            Err(err)
        }
    }
}

pub fn list_timelines(conn: &Connection) -> Result<Value, TimelineError> {
    if !table_exists(conn, "timelines") {
        return Ok(Value::Array(Vec::new()));
    }
    let mut stmt = conn
        .prepare("SELECT id, generated_at, revision FROM main.timelines ORDER BY generated_at DESC, id DESC LIMIT 100")
        .map_err(|_| TimelineError::new("timeline-failed", "Timeline list failed."))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "generated_at": r.get::<_, String>(1)?,
                "revision": r.get::<_, i64>(2)?,
            }))
        })
        .map_err(|_| TimelineError::new("timeline-failed", "Timeline list failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| TimelineError::new("timeline-failed", "Timeline list failed."))?;
    Ok(Value::Array(rows))
}

pub fn get_timeline(conn: &Connection, id: &str) -> Result<(Value, i64), TimelineError> {
    if !table_exists(conn, "timelines") {
        return Err(TimelineError::new(
            "timeline-not-found",
            "Timeline was not found.",
        ));
    }
    let row = conn
        .query_row(
            "SELECT document_json, revision FROM main.timelines WHERE id COLLATE BINARY = ?1",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|_| TimelineError::new("timeline-failed", "Timeline read failed."))?
        .ok_or_else(|| TimelineError::new("timeline-not-found", "Timeline was not found."))?;
    let doc: Value = serde_json::from_str(&row.0).map_err(|_| {
        TimelineError::new("timeline-validation", "Stored timeline JSON is corrupt.")
    })?;
    validate_document(&doc).map_err(|c| TimelineError::new(c, "Stored timeline is invalid."))?;
    Ok((doc, row.1))
}

pub fn delete_timeline(conn: &Connection, id: &str) -> Result<(), TimelineError> {
    if !table_exists(conn, "timeline_sources") && !table_exists(conn, "timelines") {
        return Ok(());
    }
    conn.execute("BEGIN IMMEDIATE", [])
        .map_err(|_| TimelineError::new("timeline-failed", "Timeline delete failed."))?;
    let res = (|| -> Result<(), TimelineError> {
        if table_exists(conn, "timeline_sources") {
            conn.execute(
                "DELETE FROM main.timeline_sources WHERE timeline_id = ?1",
                [id],
            )
            .map_err(|_| TimelineError::new("timeline-failed", "Timeline delete failed."))?;
        }
        if table_exists(conn, "timelines") {
            conn.execute("DELETE FROM main.timelines WHERE id = ?1", [id])
                .map_err(|_| TimelineError::new("timeline-failed", "Timeline delete failed."))?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn.execute("COMMIT", []).map(|_| ()).map_err(|_| {
            let _ = conn.execute("ROLLBACK", []);
            TimelineError::new("timeline-failed", "Timeline delete failed.")
        }),
        Err(err) => {
            let _ = conn.execute("ROLLBACK", []);
            Err(err)
        }
    }
}

pub fn source_records(
    conn: &Connection,
    timeline_id: &str,
) -> Result<Vec<(String, String, String, String)>, TimelineError> {
    if !table_exists(conn, "timeline_sources") {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare("SELECT message_id, account_id, thread_id, fingerprint FROM main.timeline_sources WHERE timeline_id = ?1")
        .map_err(|_| TimelineError::new("timeline-failed", "Source lookup failed."))?;
    let rows = stmt
        .query_map([timeline_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| TimelineError::new("timeline-failed", "Source lookup failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| TimelineError::new("timeline-failed", "Source lookup failed."))?;
    Ok(rows)
}

pub fn start_job(
    conn: &Connection,
    job_id: &str,
    owner: i64,
    now_iso: &str,
) -> Result<(), TimelineError> {
    conn.execute(
        "DELETE FROM main.timeline_jobs WHERE state != 'running'",
        [],
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Job start failed."))?;
    conn.execute(
        "INSERT INTO main.timeline_jobs(id, owner, state, created_at) VALUES (?1, ?2, 'running', ?3)",
        params![job_id, owner, now_iso],
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Job insert failed."))?;
    Ok(())
}

pub fn finish_job(
    conn: &Connection,
    job_id: &str,
    state: &str,
    calls: usize,
) -> Result<(), TimelineError> {
    conn.execute(
        "UPDATE main.timeline_jobs SET state = ?1, calls = ?2 WHERE id = ?3",
        params![state, calls as i64, job_id],
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Job finish failed."))?;
    Ok(())
}

pub fn reap_stale_running_jobs(
    conn: &Connection,
    active_job_ids: &[&str],
) -> Result<usize, TimelineError> {
    if active_job_ids.is_empty() {
        return conn
            .execute(
                "UPDATE main.timeline_jobs SET state = 'interrupted' WHERE state = 'running'",
                [],
            )
            .map_err(|_| TimelineError::new("timeline-failed", "Stale job cleanup failed."));
    }
    let placeholders = (1..=active_job_ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "UPDATE main.timeline_jobs SET state = 'interrupted' WHERE state = 'running' AND id NOT IN ({placeholders})"
    );
    conn.execute(&sql, params_from_iter(active_job_ids.iter().copied()))
        .map_err(|_| TimelineError::new("timeline-failed", "Stale job cleanup failed."))
}

#[derive(Debug, Clone)]
pub struct AiEndpointConfig {
    pub auth_mode: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub destination: String,
    pub label: String,
    pub ready: bool,
    pub token: String,
    pub locality: String,
    pub provider_terms: String,
}

fn is_chatgpt_token_expired(expires_at: Option<&Value>) -> bool {
    let Some(val) = expires_at else {
        return false;
    };
    if val.is_null() {
        return false;
    }
    let Ok(now_dur) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return true;
    };
    let now_ms = now_dur.as_millis() as f64;
    if let Some(n) = val.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return true;
        }
        let expires_ms = if n < 10_000_000_000.0 { n * 1000.0 } else { n };
        return expires_ms <= now_ms;
    }
    if let Some(s) = val.as_str().map(str::trim) {
        if s.is_empty() {
            return false;
        }
        return match chrono::DateTime::parse_from_rfc3339(s) {
            Ok(dt) => (dt.timestamp_millis() as f64) <= now_ms,
            Err(_) => true,
        };
    }
    true
}

fn extract_secret_api_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(s) = val
            .as_str()
            .or_else(|| val.get("apiKey").and_then(Value::as_str))
        {
            let inner = s.trim();
            if !inner.is_empty() {
                return Some(inner.to_string());
            }
        }
        return None;
    }
    Some(trimmed.to_string())
}

fn parse_chatgpt_credentials(raw: &str) -> Option<(String, String, String)> {
    let creds: Value = serde_json::from_str(raw.trim()).ok()?;
    if creds.get("version").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let active_id = creds
        .get("activeId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let active = creds
        .get("registrations")
        .and_then(Value::as_array)?
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(active_id))?;
    if active.get("connected").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let scopes: Vec<&str> = active
        .get("scopes")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !scopes.contains(&"resource.invoke") || !scopes.contains(&"chatgpt.tokens.use.direct") {
        return None;
    }
    if is_chatgpt_token_expired(active.get("expiresAt")) {
        return None;
    }
    let token = active
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let account_label = active
        .get("email")
        .or_else(|| active.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Connected account")
        .to_string();
    Some((active_id.to_string(), account_label, token))
}

pub fn load_ai_status(
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    session_nonce: &str,
) -> Result<AiEndpointConfig, TimelineError> {
    let env_base_url = std::env::var("MORROW_AI_BASE_URL").ok();
    let env_model = std::env::var("MORROW_AI_MODEL").ok();
    let env_api_key = std::env::var("MORROW_AI_API_KEY").ok();
    let env_xai_key = std::env::var("XAI_API_KEY").ok();
    load_ai_status_with_env(
        profile_dir,
        read_secret,
        session_nonce,
        env_base_url.as_deref(),
        env_model.as_deref(),
        env_api_key.as_deref(),
        env_xai_key.as_deref(),
    )
}

fn non_empty_trimmed(val: Option<&str>) -> Option<String> {
    val.map(|s| s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}'))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn load_ai_status_with_env(
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    session_nonce: &str,
    env_base_url: Option<&str>,
    env_model: Option<&str>,
    env_api_key: Option<&str>,
    env_xai_key: Option<&str>,
) -> Result<AiEndpointConfig, TimelineError> {
    let mut file_base_url: Option<String> = None;
    let mut file_model: Option<String> = None;
    let mut file_api_key: Option<String> = None;
    let mut auth_mode = String::from("api_key");
    let mut chatgpt_model = String::new();
    #[cfg(test)]
    let mut chatgpt_endpoint_override: Option<String> = None;

    if let Some(dir) = profile_dir {
        if let Ok(Some(bytes)) = read_regular_file_nofollow(&dir.join("ai.json"), 64 * 1024) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                file_base_url = non_empty_trimmed(val.get("baseUrl").and_then(Value::as_str));
                file_model = non_empty_trimmed(val.get("model").and_then(Value::as_str));
                file_api_key = non_empty_trimmed(val.get("apiKey").and_then(Value::as_str));
                if let Some(s) = non_empty_trimmed(val.get("chatgptModel").and_then(Value::as_str)) {
                    chatgpt_model = s;
                }
                #[cfg(test)]
                if let Some(s) =
                    non_empty_trimmed(val.get("chatgptEndpoint").and_then(Value::as_str))
                {
                    chatgpt_endpoint_override = Some(s);
                }
                if val.get("authMode").and_then(Value::as_str) == Some("chatgpt") {
                    auth_mode = "chatgpt".to_string();
                }
            }
        }
    }

    let mut api_key = String::new();
    let mut chatgpt_active_id = String::new();
    let mut chatgpt_account_label = String::from("Connected account");
    let (model, endpoint_url) = if auth_mode == "chatgpt" {
        if let Ok(Some(raw)) = read_secret("ai:chatgpt_credentials") {
            if let Some((active_id, acct_label, token)) = parse_chatgpt_credentials(&raw) {
                chatgpt_active_id = active_id;
                chatgpt_account_label = acct_label;
                api_key = token;
            }
        }
        #[cfg(test)]
        let url = chatgpt_endpoint_override
            .unwrap_or_else(|| "https://api.openai.com/v1/responses".to_string());
        #[cfg(not(test))]
        let url = "https://api.openai.com/v1/responses".to_string();
        (chatgpt_model, url)
    } else {
        let base_url = file_base_url
            .or_else(|| non_empty_trimmed(env_base_url))
            .unwrap_or_else(|| "https://api.x.ai/v1".to_string());
        let resolved_model = file_model
            .or_else(|| non_empty_trimmed(env_model))
            .unwrap_or_else(|| "grok-4.7".to_string());
        for key_name in ["ai:api_key", "ai-config", "ai:apiKey"] {
            if let Ok(Some(sec)) = read_secret(key_name) {
                if let Some(parsed_key) = extract_secret_api_key(&sec) {
                    api_key = parsed_key;
                    break;
                }
            }
        }
        if api_key.is_empty() {
            if let Some(key) = file_api_key {
                api_key = key;
            } else if let Some(key) =
                non_empty_trimmed(env_api_key).or_else(|| non_empty_trimmed(env_xai_key))
            {
                api_key = key;
            }
        }

        let trimmed_base = base_url.trim_end_matches('/');
        let url = if trimmed_base.ends_with("/chat/completions") {
            trimmed_base.to_string()
        } else {
            format!("{trimmed_base}/chat/completions")
        };
        (resolved_model, url)
    };

    let parsed = reqwest::Url::parse(&endpoint_url).map_err(|_| {
        TimelineError::new(
            "ai-consent-required",
            "Use an HTTP(S) AI endpoint without embedded login credentials or a fragment.",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(TimelineError::new(
            "ai-consent-required",
            "Use an HTTP(S) AI endpoint without embedded login credentials or a fragment.",
        ));
    }

    let host = parsed.host_str().unwrap_or("");
    let local = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    let mut consent_revoked = false;
    if let Some(dir) = profile_dir {
        if let Ok(Some(bytes)) = read_regular_file_nofollow(&dir.join("ai-consent.json"), 64 * 1024)
        {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if val.get("revoked").and_then(Value::as_bool) == Some(true)
                    || val.get("manual").and_then(Value::as_bool) == Some(false)
                {
                    consent_revoked = true;
                }
            }
        }
    }

    let ready = !consent_revoked && !api_key.is_empty() && !model.is_empty();
    let _blocker = if consent_revoked {
        "Grant AI consent in Settings -> AI.".to_string()
    } else if api_key.is_empty() && model.is_empty() {
        if auth_mode == "chatgpt" {
            "Connect ChatGPT and choose a model in Settings -> AI.".to_string()
        } else {
            "Save an API key and model in Settings -> AI.".to_string()
        }
    } else if api_key.is_empty() {
        if auth_mode == "chatgpt" {
            "Connect ChatGPT in Settings -> AI.".to_string()
        } else {
            "Save an API key in Settings -> AI.".to_string()
        }
    } else if model.is_empty() {
        "Save a model in Settings -> AI.".to_string()
    } else {
        String::new()
    };

    let port_suffix = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let destination = format!("{}://{host}{port_suffix}{}", parsed.scheme(), parsed.path());
    let label = if auth_mode == "chatgpt" {
        format!("OpenAI · ChatGPT · {chatgpt_account_label}")
    } else {
        format!("API / custom endpoint · {host}{port_suffix}")
    };
    let fp = if auth_mode == "chatgpt" {
        sha256_hex(
            serde_json::to_string(&json!([
                auth_mode,
                endpoint_url,
                model,
                chatgpt_active_id,
                api_key
            ]))
            .unwrap_or_default()
            .as_bytes(),
        )
    } else {
        sha256_hex(
            serde_json::to_string(&json!([auth_mode, endpoint_url, model, api_key]))
                .unwrap_or_default()
                .as_bytes(),
        )
    };
    let token = sha256_hex(
        serde_json::to_string(&json!([session_nonce, fp, ready]))
            .unwrap_or_default()
            .as_bytes(),
    );

    Ok(AiEndpointConfig {
        auth_mode,
        base_url: endpoint_url,
        model,
        api_key,
        destination,
        label,
        ready,
        token,
        locality: if local {
            "A local endpoint receives the reviewed source and may forward it according to its configuration.".into()
        } else {
            "The selected destination receives the reviewed source directly.".into()
        },
        provider_terms: "Provider handling depends on its service and settings.".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn search_messages_fts_hits_5000th_message_under_10ms_without_reading_bodies() {
        let dir = std::env::temp_dir().join(format!("morrow-sf3-tl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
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
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             CREATE INDEX messages_folder_page ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);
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
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, html_body, text_body, body_complete, date_source, from_display_name, from_address)
                     VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?3, ?4, 'snippet', ?5, ?6, '[]', ?7, ?8, ?9, 'plain', 1, 'header', ?10, ?11)",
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
                let is_target = i == 5_000;
                let subj = if is_target {
                    "Project Helios Milestone 5000".to_string()
                } else {
                    format!("Routine update {i}")
                };
                let from_addr = if is_target {
                    "Bob5000 <bob5000@example.invalid>".to_string()
                } else {
                    format!("Sender {i} <sender{i}@example.invalid>")
                };
                let from_name = if is_target {
                    "Bob5000".to_string()
                } else {
                    format!("Sender {i}")
                };
                let from_email = if is_target {
                    "bob5000@example.invalid".to_string()
                } else {
                    format!("sender{i}@example.invalid")
                };
                ins_msg
                    .execute(params![
                        id,
                        i + 1,
                        format!("th-{i}"),
                        subj,
                        from_addr,
                        "[\"owner@example.invalid\"]",
                        date_iso,
                        ts,
                        big_html,
                        from_name,
                        from_email
                    ])
                    .unwrap();
                if is_target {
                    ins_fts.execute(params!["helios", id, "subject"]).unwrap();
                    ins_fts.execute(params!["milestone", id, "body"]).unwrap();
                    ins_fts.execute(params!["routine", id, "subject"]).unwrap();
                    ins_fts.execute(params!["bob5000", id, "sender"]).unwrap();
                } else {
                    ins_fts.execute(params!["routine", id, "subject"]).unwrap();
                    ins_fts.execute(params!["update", id, "subject"]).unwrap();
                }
            }
        }
        tx.commit().unwrap();
        drop(conn);

        let ro = open_timeline_db_readonly(&dir).unwrap();
        let toks = inspect_search_tokens("routine helios").unwrap();
        let t0 = Instant::now();
        let rows = search_messages(&ro, Some("acct-1"), &toks).unwrap();
        let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "AFTER timeline search_messages: hits={} elapsed_ms={dt_ms:.3}",
            rows.len()
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "m-05000");
        assert!(rows[0].text_body.is_none());
        assert!(rows[0].html_body.is_none());
        assert!(
            dt_ms < 250.0,
            "expected FTS search well under CI bound, got {dt_ms:.3} ms"
        );

        // Verify SQLite uses message_fts B-tree index rather than scanning messages.
        let plan: Vec<String> = ro
            .prepare("EXPLAIN QUERY PLAN SELECT message_id FROM main.message_fts WHERE term >= 'helios' AND term < 'heliot'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            plan.iter()
                .any(|p| p.contains("SEARCH") && p.contains("message_fts")),
            "expected FTS index search plan, got {plan:?}"
        );

        // Prefix query & no-match short-circuit
        let prefix_rows =
            search_messages(&ro, Some("acct-1"), &inspect_search_tokens("heli").unwrap()).unwrap();
        assert_eq!(prefix_rows.len(), 1);
        let empty_rows = search_messages(
            &ro,
            Some("acct-1"),
            &inspect_search_tokens("nonexistent999").unwrap(),
        )
        .unwrap();
        assert!(empty_rows.is_empty());

        // Sidecar check allows regular single-link SQLite write transaction sidecars
        // and rejects .live, non-empty .journal, and symlink/hardlink sidecars.
        drop(ro);
        let mut writer = Connection::open(&db_path).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        let tx = writer.transaction().unwrap();
        tx.execute(
            "INSERT INTO accounts VALUES ('acct-2', 'other@example.invalid', 2)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(dir.join("mail.sqlite-wal").exists());
        assert!(open_timeline_db_readonly(&dir).is_ok());
        drop(writer);
        let rw = open_timeline_db(&dir).unwrap();
        let mode: String = rw
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        drop(rw);

        std::fs::write(dir.join("mail.sqlite.live"), b"active").unwrap();
        assert!(open_timeline_db_readonly(&dir).is_err());
        let _ = std::fs::remove_file(dir.join("mail.sqlite.live"));

        #[cfg(unix)]
        {
            let target = dir.join("outside.wal");
            std::fs::write(&target, b"evil").unwrap();
            std::os::unix::fs::symlink(&target, dir.join("mail.sqlite-wal")).unwrap();
            assert!(open_timeline_db_readonly(&dir).is_err());
            let _ = std::fs::remove_file(dir.join("mail.sqlite-wal"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_ai_status_reads_canonical_ai_api_key_and_legacy_fallback() {
        let dir = std::env::temp_dir().join(format!("morrow-w1d-tl-apikey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": "https://api.x.ai/v1",
                "model": "grok-4.7"
            }))
            .unwrap(),
        )
        .unwrap();

        let canonical = load_ai_status(
            Some(&dir),
            &|k| match k {
                "ai:api_key" => Ok(Some("canonical-key-123".into())),
                "ai:apiKey" => Ok(Some("legacy-key-999".into())),
                _ => Ok(None),
            },
            "nonce-1",
        )
        .unwrap();
        assert_eq!(canonical.auth_mode, "api_key");
        assert!(canonical.ready);
        assert_eq!(canonical.api_key, "canonical-key-123");

        let json_canonical = load_ai_status(
            Some(&dir),
            &|k| match k {
                "ai:api_key" => Ok(Some(r#"{"apiKey":"canonical-json-456"}"#.into())),
                _ => Ok(None),
            },
            "nonce-1",
        )
        .unwrap();
        assert!(json_canonical.ready);
        assert_eq!(json_canonical.api_key, "canonical-json-456");

        let legacy = load_ai_status(
            Some(&dir),
            &|k| match k {
                "ai:apiKey" => Ok(Some("legacy-only-789".into())),
                _ => Ok(None),
            },
            "nonce-1",
        )
        .unwrap();
        assert!(legacy.ready);
        assert_eq!(legacy.api_key, "legacy-only-789");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_ai_status_supports_chatgpt_oauth_and_enforces_expiry_and_scopes() {
        let dir =
            std::env::temp_dir().join(format!("morrow-w1d-tl-chatgpt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5.4",
                "model": "grok-4.7"
            }))
            .unwrap(),
        )
        .unwrap();

        let valid_creds = json!({
            "version": 1,
            "activeId": "reg-1",
            "registrations": [{
                "id": "reg-1",
                "email": "leo@example.invalid",
                "connected": true,
                "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                "accessToken": "oauth-access-token-1",
                "expiresAt": "2099-01-01T00:00:00Z"
            }]
        })
        .to_string();

        let ok_cfg = load_ai_status(
            Some(&dir),
            &|k| {
                if k == "ai:chatgpt_credentials" {
                    Ok(Some(valid_creds.clone()))
                } else {
                    Ok(None)
                }
            },
            "nonce-1",
        )
        .unwrap();
        assert_eq!(ok_cfg.auth_mode, "chatgpt");
        assert!(ok_cfg.ready);
        assert_eq!(ok_cfg.model, "gpt-5.4");
        assert_eq!(ok_cfg.api_key, "oauth-access-token-1");
        assert_eq!(ok_cfg.base_url, "https://api.openai.com/v1/responses");
        assert!(ok_cfg.label.contains("OpenAI · ChatGPT"));

        let expired_creds = json!({
            "version": 1,
            "activeId": "reg-1",
            "registrations": [{
                "id": "reg-1",
                "connected": true,
                "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                "accessToken": "oauth-expired",
                "expiresAt": "2020-01-01T00:00:00Z"
            }]
        })
        .to_string();
        let expired_cfg = load_ai_status(
            Some(&dir),
            &|k| {
                if k == "ai:chatgpt_credentials" {
                    Ok(Some(expired_creds.clone()))
                } else {
                    Ok(None)
                }
            },
            "nonce-1",
        )
        .unwrap();
        assert!(!expired_cfg.ready);
        assert!(expired_cfg.api_key.is_empty());

        let missing_scope_creds = json!({
            "version": 1,
            "activeId": "reg-1",
            "registrations": [{
                "id": "reg-1",
                "connected": true,
                "scopes": ["resource.invoke"],
                "accessToken": "oauth-no-direct-scope",
                "expiresAt": "2099-01-01T00:00:00Z"
            }]
        })
        .to_string();
        let no_scope_cfg = load_ai_status(
            Some(&dir),
            &|k| {
                if k == "ai:chatgpt_credentials" {
                    Ok(Some(missing_scope_creds.clone()))
                } else {
                    Ok(None)
                }
            },
            "nonce-1",
        )
        .unwrap();
        assert!(!no_scope_cfg.ready);

        // If chatgptModel is unset, never fall back to API-key `model` field.
        std::fs::write(
            dir.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "chatgpt",
                "model": "grok-4.7"
            }))
            .unwrap(),
        )
        .unwrap();
        let no_model_cfg = load_ai_status(
            Some(&dir),
            &|k| {
                if k == "ai:chatgpt_credentials" {
                    Ok(Some(valid_creds.clone()))
                } else {
                    Ok(None)
                }
            },
            "nonce-1",
        )
        .unwrap();
        assert!(!no_model_cfg.ready);
        assert!(no_model_cfg.model.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r5_a1_load_ai_status_prefers_saved_config_over_morrow_ai_env() {
        let dir = std::env::temp_dir().join(format!("morrow-r5-a1-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Saved ai.json + SecretStore win over MORROW_AI_* / XAI_API_KEY in api_key mode.
        std::fs::write(
            dir.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": "https://saved.example.invalid/v1",
                "model": "saved-model",
                "apiKey": "sk-file-key"
            }))
            .unwrap(),
        )
        .unwrap();

        let saved_wins = load_ai_status_with_env(
            Some(&dir),
            &|k| match k {
                "ai:api_key" => Ok(Some(r#"{"apiKey":"sk-secret-key"}"#.into())),
                "ai-config" => Ok(Some(r#"{"apiKey":"sk-legacy-config"}"#.into())),
                _ => Ok(None),
            },
            "nonce-1",
            Some("https://env-override.invalid/v1"),
            Some("env-model"),
            Some("sk-env-morrow"),
            Some("sk-env-xai"),
        )
        .unwrap();
        assert_eq!(saved_wins.auth_mode, "api_key");
        assert_eq!(saved_wins.base_url, "https://saved.example.invalid/v1/chat/completions");
        assert_eq!(saved_wins.model, "saved-model");
        assert_eq!(saved_wins.api_key, "sk-secret-key");

        // 2. When ai.json omits baseUrl/model and SecretStore has no key, fall back to MORROW_AI_*.
        std::fs::write(
            dir.join("ai.json"),
            serde_json::to_vec(&json!({ "authMode": "api_key" })).unwrap(),
        )
        .unwrap();
        let env_fallback = load_ai_status_with_env(
            Some(&dir),
            &|_| Ok(None),
            "nonce-1",
            Some("https://fallback.example.invalid/v1"),
            Some("fallback-model"),
            Some("sk-morrow-fallback"),
            Some("sk-xai-fallback"),
        )
        .unwrap();
        assert_eq!(env_fallback.base_url, "https://fallback.example.invalid/v1/chat/completions");
        assert_eq!(env_fallback.model, "fallback-model");
        assert_eq!(env_fallback.api_key, "sk-morrow-fallback");

        // 3. chatgpt mode completely ignores MORROW_AI_* / XAI_API_KEY.
        std::fs::write(
            dir.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5.4"
            }))
            .unwrap(),
        )
        .unwrap();
        let cg_ignores_env = load_ai_status_with_env(
            Some(&dir),
            &|_| Ok(None),
            "nonce-1",
            Some("https://env-override.invalid/v1"),
            Some("env-model"),
            Some("sk-env-morrow"),
            Some("sk-env-xai"),
        )
        .unwrap();
        assert_eq!(cg_ignores_env.auth_mode, "chatgpt");
        assert_eq!(cg_ignores_env.base_url, "https://api.openai.com/v1/responses");
        assert_eq!(cg_ignores_env.model, "gpt-5.4");
        assert!(cg_ignores_env.api_key.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_public_identities_batch_handles_concurrent_and_preexisting_keys() {
        use std::sync::{Arc, Barrier};

        let dir = std::env::temp_dir().join(format!("morrow-tl-ident-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
                 INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);",
            )
            .unwrap();
            migrate(&conn).unwrap();
        }

        let acct = AccountRow {
            id: "acct-1".into(),
            email: "owner@example.invalid".into(),
            created_at: json!(1000),
        };

        // 1. Deterministic interleaving: a concurrent writer inserts 260 (>250 batch boundary)
        // of the missing keys after initial SELECT and before BEGIN IMMEDIATE.
        let conn_main = open_timeline_db_unmigrated(&dir).unwrap();
        let pre_reqs: Vec<(&AccountRow, &str, &str)> = vec![(&acct, "local-message", "pre-0")];
        let pre_map = resolve_public_identities_batch(&conn_main, &pre_reqs).unwrap();
        let pre_key = public_identity_key(&acct, "local-message", "pre-0");
        let pre_id = pre_map[&pre_key].clone();

        let idents: Vec<String> = (0..270).map(|i| format!("race-{i:03}")).collect();
        let mut mix_reqs: Vec<(&AccountRow, &str, &str)> = vec![(&acct, "local-message", "pre-0")];
        for id in &idents {
            mix_reqs.push((&acct, "local-message", id.as_str()));
        }

        let dir_clone = dir.clone();
        let acct_clone = acct.clone();
        let raced_idents = idents[..260].to_vec();
        let mut expected_raced = HashMap::new();
        let resolved = resolve_public_identities_batch_with_hook(&conn_main, &mix_reqs, || {
            let conn_other = open_timeline_db_unmigrated(&dir_clone).unwrap();
            let other_reqs: Vec<(&AccountRow, &str, &str)> = raced_idents
                .iter()
                .map(|id| (&acct_clone, "local-message", id.as_str()))
                .collect();
            expected_raced = resolve_public_identities_batch(&conn_other, &other_reqs).unwrap();
        })
        .unwrap();

        assert_eq!(resolved.len(), 271);
        assert_eq!(resolved[&pre_key], pre_id);
        for (k, v) in &expected_raced {
            assert_eq!(
                resolved.get(k),
                Some(v),
                "conflicted key {k} must return existing DB public_id"
            );
        }
        drop(conn_main);

        // 2. Multi-threaded barrier contention across 4 connections for 300 fresh keys (>250 batch).
        let barrier = Arc::new(Barrier::new(4));
        let concurrent_ids: Arc<Vec<String>> =
            Arc::new((0..300).map(|i| format!("mt-{i:03}")).collect());
        let mut handles = Vec::new();
        for _ in 0..4 {
            let b = Arc::clone(&barrier);
            let d = dir.clone();
            let a = acct.clone();
            let ids = Arc::clone(&concurrent_ids);
            handles.push(std::thread::spawn(move || {
                let c = open_timeline_db_unmigrated(&d).unwrap();
                let reqs: Vec<(&AccountRow, &str, &str)> = ids
                    .iter()
                    .map(|id| (&a, "local-message", id.as_str()))
                    .collect();
                b.wait();
                resolve_public_identities_batch(&c, &reqs).unwrap()
            }));
        }
        let results: Vec<HashMap<String, String>> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        for res in &results {
            assert_eq!(res.len(), 300);
            assert_eq!(res, &results[0]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_valid_timeline_doc(id: &str) -> Value {
        json!({
            "$schema": "urn:morrow-mail:timeline:1.0.0",
            "schema_version": "1.0.0",
            "timeline_id": id,
            "title": "W8 Atomicity Test",
            "generated_at": "2026-12-23T00:00:00Z",
            "display_timezone": "UTC",
            "source_threads": [
                {
                    "thread_id": "thr-1",
                    "selected_message_count": 1
                }
            ],
            "coverage": {
                "selected_message_count": 1,
                "included_message_count": 1,
                "omitted_message_count": 0,
                "selection_truncated": false
            },
            "events": [
                {
                    "event_id": "evt-1",
                    "source_thread_id": "thr-1",
                    "source_message_id": "msg-1",
                    "occurred_at": "2026-12-23T00:00:00Z",
                    "date_source": "header",
                    "from": { "name": "Alice", "email": "alice@example.invalid" },
                    "to": [],
                    "cc": [],
                    "summary": "Initial message",
                    "attachments": [],
                    "open_actions": [],
                    "unclear": []
                }
            ]
        })
    }

    #[test]
    fn w8_delete_timeline_rolls_back_sources_when_timelines_delete_fails() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w8-delete-atomicity-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            migrate(&conn).unwrap();
        }
        let conn = open_timeline_db_unmigrated(&dir).unwrap();
        let doc = make_valid_timeline_doc("tl-w8-atomic-del");
        let records = vec![
            ("acct-1".to_string(), "msg-1".to_string(), "thr-1".to_string(), "fp-1".to_string()),
            ("acct-1".to_string(), "msg-2".to_string(), "thr-1".to_string(), "fp-2".to_string()),
        ];
        save_timeline(&conn, &doc, &records, "digest-1", "v1", &json!({})).unwrap();
        assert_eq!(source_records(&conn, "tl-w8-atomic-del").unwrap().len(), 2);

        conn.execute_batch(
            "CREATE TRIGGER fail_timelines_delete
             BEFORE DELETE ON timelines
             BEGIN
                 SELECT RAISE(ABORT, 'simulated timelines delete failure');
             END;",
        )
        .unwrap();

        let err = delete_timeline(&conn, "tl-w8-atomic-del")
            .expect_err("delete_timeline must fail when timelines delete aborts");
        assert_eq!(err.code, "timeline-failed");
        assert!(conn.is_autocommit(), "connection must not remain in open transaction");
        assert_eq!(
            source_records(&conn, "tl-w8-atomic-del").unwrap().len(),
            2,
            "timeline_sources must be rolled back atomically when timelines delete fails"
        );
        assert!(get_timeline(&conn, "tl-w8-atomic-del").is_ok());

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w8_save_timeline_propagates_commit_error_and_rolls_back() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w8-save-commit-err-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            migrate(&conn).unwrap();
        }
        let conn = open_timeline_db_unmigrated(&dir).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE fk_parent (id INTEGER PRIMARY KEY);
             CREATE TABLE fk_child (
                 parent_id INTEGER NOT NULL REFERENCES fk_parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TRIGGER fail_commit_on_save
             AFTER INSERT ON timelines
             BEGIN
                 INSERT INTO fk_child(parent_id) VALUES (999999);
             END;",
        )
        .unwrap();

        let doc = make_valid_timeline_doc("tl-w8-commit-fail");
        let records = vec![(
            "acct-1".to_string(),
            "msg-1".to_string(),
            "thr-1".to_string(),
            "fp-1".to_string(),
        )];
        let err = save_timeline(&conn, &doc, &records, "digest-1", "v1", &json!({}))
            .expect_err("save_timeline must propagate COMMIT failure");
        assert_eq!(err.code, "timeline-failed");
        assert!(conn.is_autocommit(), "failed COMMIT must roll back transaction");
        assert!(get_timeline(&conn, "tl-w8-commit-fail").is_err());
        assert!(source_records(&conn, "tl-w8-commit-fail").unwrap().is_empty());

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w8_open_timeline_db_unmigrated_skips_delete_pragma_under_shared_reader() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w8-delete-pragma-probe-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
            migrate(&conn).unwrap();
        }

        // Hold a SHARED read lock on the DELETE-mode DB.
        let reader = open_timeline_db_readonly(&dir).unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let _cnt: i64 = reader
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();

        let start = std::time::Instant::now();
        let opened = open_timeline_db_unmigrated(&dir)
            .expect("open_timeline_db_unmigrated must not stall under SHARED reader when already DELETE");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "open_timeline_db_unmigrated stalled for {:?}",
            start.elapsed()
        );
        drop(opened);
        reader.execute_batch("COMMIT;").unwrap();
        drop(reader);

        // Also verify under an active BEGIN IMMEDIATE (RESERVED) writer on a DELETE-mode DB.
        let writer_lock = open_timeline_db_unmigrated(&dir).unwrap();
        writer_lock.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let start_w = std::time::Instant::now();
        let opened_under_writer = open_timeline_db_unmigrated(&dir)
            .expect("open_timeline_db_unmigrated must not stall under RESERVED writer when already DELETE");
        assert!(
            start_w.elapsed() < std::time::Duration::from_secs(2),
            "open_timeline_db_unmigrated stalled under writer for {:?}",
            start_w.elapsed()
        );
        drop(opened_under_writer);
        writer_lock.execute_batch("ROLLBACK;").unwrap();
        drop(writer_lock);

        // WAL-mode DB must be preserved without wild PRAGMA journal_mode = DELETE.
        {
            let writer = Connection::open(&db_path).unwrap();
            writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        }
        let opened_wal = open_timeline_db_unmigrated(&dir).unwrap();
        let mode: String = opened_wal
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");

        drop(opened_wal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p1_w4c_timeline_db_engine_read_and_write() {
        use morrow_storage_core::{JournalPolicy, MailDbConfig};

        let dir = std::env::temp_dir().join(format!(
            "timeline-engine-{}",
            new_uuid_v4().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);")
                .unwrap();
        }
        let engine = MailDbEngine::open(
            MailDbConfig::new(&dir, "mail.sqlite").with_policy(JournalPolicy::LiveDeleteFallback),
        )
        .unwrap();

        // Read before migrate returns empty list without touching readonly connection for DDL.
        let initial = with_timeline_db_read(Some(&engine), None, &dir, list_timelines).unwrap();
        assert!(initial.as_array().unwrap().is_empty());

        // Write via MailDbEngine migrates tables and persists a timeline_meta entry.
        with_timeline_db_write(Some(&engine), &dir, WritePriority::Foreground, |conn| {
            migrate(conn)?;
            conn.execute(
                "INSERT OR REPLACE INTO timeline_meta (name, value) VALUES ('smoke', 'ok')",
                [],
            )
            .map_err(|_| TimelineError::new("timeline-failed", "write failed"))?;
            Ok(())
        })
        .unwrap();

        let val: String = with_timeline_db_read(Some(&engine), None, &dir, |conn| {
            conn.query_row(
                "SELECT value FROM timeline_meta WHERE name = 'smoke'",
                [],
                |r| r.get(0),
            )
            .map_err(|_| TimelineError::new("timeline-failed", "read failed"))
        })
        .unwrap();
        assert_eq!(val, "ok");

        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_job_propagates_write_error_and_reap_recovers_stale_running_jobs() {
        let dir = std::env::temp_dir().join(format!(
            "timeline-finish-job-{}",
            new_uuid_v4().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            migrate(&conn).unwrap();
            start_job(&conn, "job-active", 1, "2026-12-25T00:00:00Z").unwrap();
            conn.execute(
                "INSERT INTO main.timeline_jobs(id, owner, state, created_at) VALUES (?1, 1, 'running', ?2)",
                params!["job-stale", "2026-12-25T00:00:01Z"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO main.timeline_jobs(id, owner, state, created_at) VALUES (?1, 1, 'completed', ?2)",
                params!["job-done", "2026-12-25T00:00:02Z"],
            )
            .unwrap();
        }

        // Read-only connection must propagate error from finish_job instead of swallowing it.
        let ro = open_timeline_db_readonly(&dir).unwrap();
        let err = finish_job(&ro, "job-stale", "failed", 3).unwrap_err();
        assert_eq!(err.code, "timeline-failed");
        drop(ro);

        // Reaping with active job list interrupts only stale running rows, leaving active & completed intact.
        let rw = open_timeline_db_unmigrated(&dir).unwrap();
        let reaped = reap_stale_running_jobs(&rw, &["job-active"]).unwrap();
        assert_eq!(reaped, 1);

        let state_of = |id: &str| -> String {
            rw.query_row(
                "SELECT state FROM main.timeline_jobs WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(state_of("job-active"), "running");
        assert_eq!(state_of("job-stale"), "interrupted");
        assert_eq!(state_of("job-done"), "completed");

        // Reaping with empty active list interrupts remaining running jobs.
        let reaped_all = reap_stale_running_jobs(&rw, &[]).unwrap();
        assert_eq!(reaped_all, 1);
        assert_eq!(state_of("job-active"), "interrupted");

        drop(rw);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
