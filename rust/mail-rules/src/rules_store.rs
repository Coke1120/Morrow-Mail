#![forbid(unsafe_code)]

use crate::net::{api_json, AccountRow, ApiError, TestLoopbackEndpoints};
use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode, DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_storage_core::{MailDbEngine, ReadLane, StorageError, WritePriority};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOCAL_RULES: i64 = 100;
const MAX_REMOTE_RULES: usize = 200;
const MAX_GMAIL_RULE_LABELS: usize = 1;
const MAX_CACHED_TABLE_SCHEMAS: usize = 64;
pub const MAX_BATCH_APPLY_LIMIT: usize = 200;
const MAX_PREVIEW_SCAN_ROWS: usize = 10_000;
static RULE_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DbFileIdentity {
    path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    creation_time: u64,
}

impl DbFileIdentity {
    fn from_path_and_meta(path: PathBuf, meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                path,
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            Self {
                path,
                creation_time: meta.creation_time(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = meta;
            Self { path }
        }
    }
}

type TableColumnCache = HashMap<(DbFileIdentity, i64, &'static str), Arc<HashSet<String>>>;

thread_local! {
    static TABLE_COLUMN_CACHE: RefCell<TableColumnCache> = RefCell::new(HashMap::new());
}

#[cfg(test)]
thread_local! {
    static TABLE_INFO_PRAGMA_EXECUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn table_column_cache_key(
    db: &Connection,
    table: &'static str,
) -> Option<(DbFileIdentity, i64, &'static str)> {
    let path = db.path().filter(|p| !p.is_empty())?;
    let meta = fs::metadata(path).ok()?;
    let schema_version: i64 = db
        .pragma_query_value(None, "schema_version", |row| row.get(0))
        .ok()?;
    Some((
        DbFileIdentity::from_path_and_meta(PathBuf::from(path), &meta),
        schema_version,
        table,
    ))
}

fn table_columns(db: &Connection, table: &'static str) -> Arc<HashSet<String>> {
    if !matches!(table, "accounts" | "folders" | "messages" | "gmail_messages") {
        return Arc::new(HashSet::new());
    }
    let cache_key = table_column_cache_key(db, table);
    if let Some(ref key) = cache_key {
        if let Some(cols) = TABLE_COLUMN_CACHE.with(|cache| cache.borrow().get(key).cloned()) {
            return cols;
        }
    }
    #[cfg(test)]
    TABLE_INFO_PRAGMA_EXECUTIONS.with(|count| count.set(count.get() + 1));
    let cols_res: rusqlite::Result<HashSet<String>> = (|| {
        let mut stmt = db.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect()
    })();
    match cols_res {
        Ok(cols) => {
            let cols = Arc::new(cols);
            if let Some(key) = cache_key {
                TABLE_COLUMN_CACHE.with(|cache| {
                    let mut map = cache.borrow_mut();
                    if map.len() >= MAX_CACHED_TABLE_SCHEMAS {
                        map.clear();
                    }
                    map.insert(key, Arc::clone(&cols));
                });
            }
            cols
        }
        Err(_) => Arc::new(HashSet::new()),
    }
}

pub fn open_mail_db(profile_dir: Option<&Path>) -> Result<Connection, ApiError> {
    let dir = profile_dir.ok_or_else(|| {
        ApiError::new(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        )
    })?;
    if matches!(
        fs::symlink_metadata(dir),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        return Err(ApiError::new(
            "mail_not_ready",
            "Local mail directory is unavailable.",
        ));
    }
    let db_path = dir.join("mail.sqlite");
    if matches!(
        fs::symlink_metadata(&db_path),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        return Err(ApiError::new(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ));
    }
    let opts = SqliteOpenOptions {
        mode: SqliteSidecarMode::LiveSqlite,
        flags: OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        busy_timeout_ms: 5_000,
        cache_size_kib: None,
        delete_pending_retry_budget: DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    };
    open_sqlite_guarded(dir, "mail.sqlite", &opts).map_err(|e| {
        let code = match e.code {
            "mail_sidecar" | "mail_journal" | "mail_db" => e.code,
            _ => "mail_db",
        };
        ApiError::new(code, "Mailbox database could not be opened.")
    })
}

fn table_exists(db: &Connection, table: &str) -> bool {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1)",
    )
    .and_then(|mut stmt| stmt.query_row([table], |row| row.get::<_, i64>(0)))
    .is_ok_and(|v| v != 0)
}

pub fn with_mail_db_read<T, F>(host: &dyn SpokeHost, f: F) -> Result<T, ApiError>
where
    F: FnOnce(&Connection) -> Result<T, ApiError>,
{
    if let Some(engine) = host
        .storage_handle()
        .and_then(|h| MailDbEngine::from_storage_handle(&h))
    {
        let cancel = host.request_cancel_token();
        let mut out: Option<Result<T, ApiError>> = None;
        engine
            .read(ReadLane::Pooled, cancel.as_ref(), |conn| {
                out = Some(f(conn));
                Ok(())
            })
            .map_err(|_| ApiError::new("mail_db", "Mailbox database could not be opened."))?;
        return out.unwrap_or_else(|| {
            Err(ApiError::new(
                "mail_db",
                "Mailbox database could not be opened.",
            ))
        });
    }
    let conn = open_mail_db(host.profile_dir())?;
    f(&conn)
}

pub fn with_mail_db_write<T, F>(
    host: &dyn SpokeHost,
    priority: WritePriority,
    f: F,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T, ApiError> + Send + 'static,
{
    if let Some(engine) = host
        .storage_handle()
        .and_then(|h| MailDbEngine::from_storage_handle(&h))
    {
        return engine
            .write_raw(priority, move |conn| match f(conn) {
                Ok(v) => Ok(Ok(v)),
                Err(api_err) => Ok(Err(api_err)),
            })
            .map_err(|e: StorageError| ApiError::new("mail_db", &e.message))?;
    }
    let conn = open_mail_db(host.profile_dir())?;
    f(&conn)
}

pub fn account_by_id(db: &Connection, id: &str) -> Option<AccountRow> {
    if id.is_empty() {
        return None;
    }
    let cols = table_columns(db, "accounts");
    if cols.is_empty() {
        return None;
    }
    let col_or = |name: &str, default_expr: &str| -> String {
        if cols.contains(name) {
            name.to_owned()
        } else {
            format!("{default_expr} AS {name}")
        }
    };
    let sql = format!(
        "SELECT id, email, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM accounts WHERE id = ?1 LIMIT 1",
        col_or("username", "email"),
        col_or("profile", "'custom'"),
        col_or("auth_kind", "'password'"),
        col_or("mail_transport", "'imap'"),
        col_or("imap_host", "''"),
        col_or("imap_port", "993"),
        col_or("imap_tls", "1"),
        col_or("created_at", "0"),
        col_or("gmail_generation", "NULL"),
    );
    db.prepare_cached(&sql)
        .and_then(|mut stmt| stmt.query_row([id], |row| {
        Ok(AccountRow {
            id: row.get(0)?,
            email: row.get(1)?,
            username: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            profile: row
                .get::<_, Option<String>>(3)?
                .unwrap_or_else(|| "custom".into()),
            auth_kind: row
                .get::<_, Option<String>>(4)?
                .unwrap_or_else(|| "password".into()),
            mail_transport: row
                .get::<_, Option<String>>(5)?
                .unwrap_or_else(|| "imap".into()),
            imap_host: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            imap_port: u16::try_from(row.get::<_, i64>(7).unwrap_or(993).clamp(0, 65535))
                .unwrap_or(993),
            imap_tls: row.get::<_, i64>(8).unwrap_or(1) != 0,
            created_at: row.get::<_, i64>(9).unwrap_or(0),
            gmail_generation: row.get::<_, Option<i64>>(10)?,
        })
    }))
    .optional()
    .ok()
    .flatten()
}

pub fn vacation_identity(
    db: &Connection,
    host: &dyn SpokeHost,
    account: &AccountRow,
) -> Option<String> {
    let current = account_by_id(db, &account.id)?;
    let sec_main = host
        .read_secret(&account.id)
        .ok()
        .flatten()
        .unwrap_or_default();
    let sec_bundle = host
        .read_secret(&format!("{}:bundle", account.id))
        .ok()
        .flatten()
        .unwrap_or_default();
    let sec_vac = host
        .read_secret(&format!("{}:vacation", account.id))
        .ok()
        .flatten()
        .unwrap_or_default();
    Some(format!(
        "{}|{}|{}|{}|{}|{}|{}",
        current.created_at,
        current.auth_kind,
        current.mail_transport,
        current.imap_host,
        sec_main,
        sec_bundle,
        sec_vac
    ))
}

#[derive(Debug, Clone)]
pub struct FolderRow {
    pub path: String,
    pub name: String,
    pub well_known: String,
    pub provider_id: String,
    pub uid_cursor: i64,
}

pub fn folders_for(db: &Connection, account_id: &str) -> Vec<FolderRow> {
    let cols = table_columns(db, "folders");
    if cols.is_empty() {
        return Vec::new();
    }
    let provider_id_expr = if cols.contains("provider_id") {
        "COALESCE(provider_id, '')"
    } else {
        "''"
    };
    let uid_cursor_expr = if cols.contains("uid_cursor") {
        "COALESCE(uid_cursor, 0)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT path, COALESCE(name, path), COALESCE(well_known, ''), {provider_id_expr}, {uid_cursor_expr} FROM folders WHERE account_id = ?1 ORDER BY path ASC"
    );
    let Ok(mut stmt) = db.prepare_cached(&sql) else {
        return Vec::new();
    };
    stmt.query_map([account_id], |row| {
        Ok(FolderRow {
            path: row.get(0)?,
            name: row.get(1)?,
            well_known: row.get(2)?,
            provider_id: row.get(3)?,
            uid_cursor: row.get(4)?,
        })
    })
    .ok()
    .into_iter()
    .flatten()
    .filter_map(Result::ok)
    .collect()
}

pub fn backend_for(account: &AccountRow) -> &'static str {
    if account.auth_kind != "oauth2" {
        return "imap";
    }
    match account.provider() {
        "google" => "gmail",
        "microsoft" => "microsoft",
        _ => "imap",
    }
}

pub fn rules_message(backend: &str) -> &'static str {
    match backend {
        "gmail" => "Gmail stores these filters and applies them to mail that arrives after you save. Morrow Mail does not forward mail.",
        "microsoft" => "Outlook stores these rules on the mailbox and applies them to mail that arrives after you save. Morrow Mail does not forward mail.",
        _ => "These rules run in Morrow Mail when new Inbox mail is downloaded. They are not stored on the mail server. Mail already stored stays where it is.",
    }
}

fn is_gmail_reserved(id: &str) -> bool {
    matches!(
        id,
        "INBOX" | "UNREAD" | "STARRED" | "TRASH" | "SPAM" | "DRAFT" | "IMPORTANT" | "CHAT" | "SENT"
    )
}

fn clean_folder_id(raw: &str) -> String {
    let id = raw.trim();
    if id.is_empty() || id.len() > 1024 || id.chars().any(char::is_control) {
        String::new()
    } else {
        id.to_owned()
    }
}

/// Validates a rule ID as a single URL-safe path segment (rejects separators,
/// traversal segments, query/fragment/percent escapes, whitespace, and control chars).
pub(crate) fn clean_rule_id(raw: &str) -> String {
    if raw.is_empty()
        || raw.len() > 1024
        || raw == "."
        || raw.contains("..")
        || raw.chars().any(|c| {
            matches!(c, '/' | '\\' | '?' | '#' | '%') || c.is_whitespace() || c.is_control()
        })
    {
        String::new()
    } else {
        raw.to_owned()
    }
}

fn clean_text(val: &Value, label: &str) -> Result<String, ApiError> {
    let text = val.as_str().unwrap_or("").trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    if text.chars().count() > 200
        || text
            .chars()
            .any(|c| matches!(c, '\0'..='\u{1f}' | '\u{7f}'))
    {
        return Err(ApiError::new(
            "invalid",
            &format!("{label} is too long or has unsupported characters."),
        ));
    }
    Ok(text.to_owned())
}

fn clean_move_id(raw: &str, backend: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let id = clean_folder_id(trimmed);
    if id.is_empty() {
        return Err(ApiError::new("invalid", "Choose a folder on this mailbox."));
    }
    if backend == "imap" && id.split('/').any(|seg| seg == "..") {
        return Err(ApiError::new("invalid", "Choose a folder on this mailbox."));
    }
    if backend == "gmail" && (is_gmail_reserved(&id) || id.starts_with("CATEGORY_")) {
        return Err(ApiError::new(
            "invalid",
            "Choose a Gmail label. Star, archive, and trash have their own checkboxes.",
        ));
    }
    Ok(id)
}

#[derive(Debug, Clone)]
pub struct NormalizedRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub text: String,
    pub has_attachment: Option<bool>,
    pub mark_read: bool,
    pub star: bool,
    pub archive: bool,
    pub trash: bool,
    pub move_to_id: String,
    pub add_label_ids: Vec<String>,
    pub stop_processing: bool,
}

impl NormalizedRule {
    pub fn match_json(&self) -> Value {
        json!({
            "from": self.from,
            "to": self.to,
            "subject": self.subject,
            "text": self.text,
            "hasAttachment": self.has_attachment,
        })
    }

    pub fn actions_json(&self) -> Value {
        json!({
            "markRead": self.mark_read,
            "star": self.star,
            "archive": self.archive,
            "trash": self.trash,
            "moveToId": self.move_to_id,
            "addLabelIds": self.add_label_ids,
            "stopProcessing": self.stop_processing,
        })
    }
}

pub fn normalize_draft(input: &Value, backend: &str) -> Result<NormalizedRule, ApiError> {
    if !matches!(backend, "gmail" | "microsoft" | "imap") {
        return Err(ApiError::new(
            "invalid",
            "This mailbox cannot store that rule.",
        ));
    }
    let name = clean_text(&input["name"], "Name")?;
    if backend != "gmail" && name.is_empty() {
        return Err(ApiError::new("invalid", "Add a name for this rule."));
    }
    if backend == "gmail" && input["enabled"].as_bool() == Some(false) {
        return Err(ApiError::new(
            "invalid",
            "Gmail filters stay on until you delete them.",
        ));
    }
    let enabled = if backend == "gmail" {
        true
    } else {
        input["enabled"].as_bool() != Some(false)
    };
    let id = match input.get("id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if s.is_empty() => String::new(),
        Some(Value::String(s)) => {
            let cleaned = clean_rule_id(s);
            if cleaned.is_empty() {
                return Err(ApiError::new("invalid", "That rule id is not valid."));
            }
            cleaned
        }
        _ => return Err(ApiError::new("invalid", "That rule id is not valid.")),
    };
    let match_src = &input["match"];
    let has_attachment = match match_src.get("hasAttachment") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::Bool(b)) => Some(*b),
        _ => {
            return Err(ApiError::new(
                "invalid",
                "Attachment match must be yes, no, or any.",
            ))
        }
    };
    let from = clean_text(&match_src["from"], "From")?;
    let to = clean_text(&match_src["to"], "To")?;
    let subject = clean_text(&match_src["subject"], "Subject")?;
    let text = clean_text(&match_src["text"], "Text")?;
    if from.is_empty()
        && to.is_empty()
        && subject.is_empty()
        && text.is_empty()
        && has_attachment.is_none()
    {
        return Err(ApiError::new(
            "invalid",
            "Add something for the rule to match.",
        ));
    }

    let action_src = &input["actions"];
    if backend == "microsoft" && action_src["star"].as_bool() == Some(true) {
        return Err(ApiError::new(
            "invalid",
            "Outlook rules cannot star mail. Mark it read, move it, or trash it instead.",
        ));
    }
    let mut add_label_ids = Vec::new();
    match action_src.get("addLabelIds") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            if backend != "gmail" && !items.is_empty() {
                return Err(ApiError::new(
                    "invalid",
                    "Only Gmail rules can add a label.",
                ));
            }
            if items.len() > 5 {
                return Err(ApiError::new("invalid", "A rule can add at most 1 label."));
            }
            for item in items {
                let raw = item.as_str().unwrap_or("");
                let label = clean_move_id(raw, "gmail")?;
                if !label.is_empty() && !add_label_ids.contains(&label) {
                    add_label_ids.push(label);
                }
            }
        }
        _ => return Err(ApiError::new("invalid", "Labels must be a list.")),
    }

    let move_to_id = clean_move_id(action_src["moveToId"].as_str().unwrap_or(""), backend)?;
    let mark_read = action_src["markRead"].as_bool() == Some(true);
    let star = backend != "microsoft" && action_src["star"].as_bool() == Some(true);
    let archive = action_src["archive"].as_bool() == Some(true);
    let trash = action_src["trash"].as_bool() == Some(true);
    if backend == "gmail" {
        add_label_ids.retain(|l| l != &move_to_id);
        let total_gmail_labels =
            add_label_ids.len() + usize::from(!trash && !move_to_id.is_empty());
        if total_gmail_labels > MAX_GMAIL_RULE_LABELS {
            return Err(ApiError::new("invalid", "A rule can add at most 1 label."));
        }
    } else {
        add_label_ids.clear();
    }
    let stop_processing =
        backend != "gmail" && action_src["stopProcessing"].as_bool() != Some(false);

    if trash && (archive || !move_to_id.is_empty() || !add_label_ids.is_empty()) {
        return Err(ApiError::new(
            "invalid",
            "Trash cannot be combined with move, archive, or label.",
        ));
    }
    if backend != "gmail" && archive && !move_to_id.is_empty() {
        return Err(ApiError::new(
            "invalid",
            "Choose archive or a folder, not both.",
        ));
    }
    if !mark_read
        && !star
        && !archive
        && !trash
        && move_to_id.is_empty()
        && add_label_ids.is_empty()
    {
        return Err(ApiError::new("invalid", "Choose what the rule should do."));
    }

    Ok(NormalizedRule {
        id,
        name,
        enabled,
        from,
        to,
        subject,
        text,
        has_attachment,
        mark_read,
        star,
        archive,
        trash,
        move_to_id,
        add_label_ids,
        stop_processing,
    })
}

pub fn assert_local_destination(
    rule: &NormalizedRule,
    folders: &[FolderRow],
) -> Result<(), ApiError> {
    if rule.trash && !folders.iter().any(|f| f.well_known == "deleteditems") {
        return Err(ApiError::new(
            "invalid",
            "This mailbox has no Trash folder for that rule.",
        ));
    }
    if rule.archive && !folders.iter().any(|f| f.well_known == "archive") {
        return Err(ApiError::new(
            "invalid",
            "This mailbox has no Archive folder for that rule.",
        ));
    }
    if !rule.move_to_id.is_empty() {
        let found = folders.iter().find(|f| f.path == rule.move_to_id);
        if found.is_none_or(|f| f.well_known == "inbox") {
            return Err(ApiError::new("invalid", "Choose a folder on this mailbox."));
        }
    }
    Ok(())
}

pub fn ensure_inbox_rules_table(db: &Connection) -> Result<(), ApiError> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS inbox_rules (
            account_id TEXT NOT NULL,
            id TEXT NOT NULL,
            name TEXT NOT NULL DEFAULT '',
            enabled INTEGER NOT NULL DEFAULT 1,
            match_json TEXT NOT NULL,
            actions_json TEXT NOT NULL,
            since_uid INTEGER NOT NULL DEFAULT 0,
            position INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (account_id, id)
        );",
    )
    .map_err(|_| ApiError::new("mail_db", "Could not prepare inbox rules table."))
}

pub fn ensure_blocked_sender_rules_table(db: &Connection) -> Result<(), ApiError> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS blocked_sender_rules (
            account_id TEXT NOT NULL,
            rule_id TEXT NOT NULL,
            sender_email TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (account_id, rule_id)
        );
        CREATE INDEX IF NOT EXISTS idx_blocked_sender_rules_lookup
            ON blocked_sender_rules (account_id, sender_email);",
    )
    .map_err(|_| ApiError::new("mail_db", "Could not prepare blocked sender rules table."))
}

pub const BLOCKED_SENDER_PREFIX: &str = "Blocked sender: ";

fn strip_quoted_display_segments(prefix: &str) -> Option<String> {
    let mut out = String::with_capacity(prefix.len());
    let mut chars = prefix.chars();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '\\' {
                chars.next()?;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else {
            out.push(ch);
        }
    }
    if in_quotes {
        return None;
    }
    Some(out)
}

fn strip_trailing_rfc5322_comments(input: &str) -> Option<&str> {
    let mut s = input.trim_end();
    if !s.ends_with(')') {
        return Some(s);
    }
    let mut chars = s.char_indices();
    let mut in_quotes = false;
    let mut comment_depth: usize = 0;
    let mut comment_start: usize = 0;
    let mut top_level_comments: Vec<(usize, usize)> = Vec::new();

    while let Some((idx, ch)) = chars.next() {
        if comment_depth > 0 {
            if ch == '\\' {
                chars.next()?;
            } else if ch == '(' {
                comment_depth += 1;
            } else if ch == ')' {
                comment_depth -= 1;
                if comment_depth == 0 {
                    top_level_comments.push((comment_start, idx + ch.len_utf8()));
                }
            }
        } else if in_quotes {
            if ch == '\\' {
                chars.next()?;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else {
            match ch {
                '"' => in_quotes = true,
                '(' => {
                    comment_depth = 1;
                    comment_start = idx;
                }
                ')' => return None,
                _ => {}
            }
        }
    }
    if in_quotes || comment_depth != 0 {
        return None;
    }
    for &(start, end) in top_level_comments.iter().rev() {
        if end == s.len() {
            s = s[..start].trim_end();
        } else {
            break;
        }
    }
    Some(s)
}

/// Strictly normalizes a single bare email address (`local@domain.tld`) for `block_sender` rules.
pub fn normalize_block_sender_email(raw: &str) -> Result<String, ApiError> {
    let invalid = || ApiError::new("invalid", "Enter a single valid email address to block.");
    if raw.contains(['\r', '\n']) {
        return Err(invalid());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 512
        || trimmed
            .chars()
            .any(|c| matches!(c, '\0'..='\u{1f}' | '\u{7f}'))
    {
        return Err(invalid());
    }
    let trimmed = strip_trailing_rfc5322_comments(trimmed).ok_or_else(invalid)?;
    if trimmed.is_empty() {
        return Err(invalid());
    }
    let candidate = if trimmed.contains('<') || trimmed.contains('>') {
        let Some(without_end) = trimmed.strip_suffix('>') else {
            return Err(invalid());
        };
        let Some((prefix, inside)) = without_end.rsplit_once('<') else {
            return Err(invalid());
        };
        let Some(unquoted_prefix) = strip_quoted_display_segments(prefix) else {
            return Err(invalid());
        };
        if unquoted_prefix.contains(['<', '>', '@', ',', ';', '\\', '"', '\r', '\n']) {
            return Err(invalid());
        }
        inside.trim()
    } else {
        trimmed
    };

    if candidate.is_empty() || candidate.chars().count() > 200 {
        return Err(invalid());
    }
    if candidate.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '\0'..='\u{1f}'
                    | '\u{7f}'
                    | '"'
                    | '\''
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '<'
                    | '>'
                    | ','
                    | ';'
                    | ':'
                    | '\\'
                    | '/'
            )
    }) {
        return Err(invalid());
    }
    let Some((local, domain)) = candidate.split_once('@') else {
        return Err(invalid());
    };
    if local.is_empty()
        || local.len() > 64
        || domain.is_empty()
        || domain.contains('@')
        || !local.is_ascii()
        || !domain.is_ascii()
    {
        return Err(invalid());
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|lbl| {
            lbl.is_empty()
                || lbl.len() > 63
                || lbl.starts_with('-')
                || lbl.ends_with('-')
                || !lbl.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(invalid());
    }
    let tld = labels.last().copied().unwrap_or("");
    if tld.len() < 2 || tld.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    Ok(candidate.to_ascii_lowercase())
}

fn collect_alias_emails(value: &Value, out: &mut HashSet<String>) {
    let push = |raw: &str, out: &mut HashSet<String>| {
        if let Ok(addr) = normalize_block_sender_email(raw) {
            out.insert(addr);
        }
    };
    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    push(s, out);
                } else if let Some(obj) = item.as_object() {
                    for key in ["email", "address"] {
                        if let Some(s) = obj.get(key).and_then(Value::as_str) {
                            push(s, out);
                        }
                    }
                }
            }
        }
        Value::Object(map) => {
            if let Some(s) = map.get("email").and_then(Value::as_str) {
                push(s, out);
            }
            for list_key in ["identities", "aliases", "sendAs"] {
                if let Some(arr) = map.get(list_key) {
                    collect_alias_emails(arr, out);
                }
            }
        }
        _ => {}
    }
}

pub fn own_account_emails(db: &Connection) -> HashSet<String> {
    let mut own = HashSet::new();
    let cols = table_columns(db, "accounts");
    if cols.is_empty() || !cols.contains("email") {
        return own;
    }
    let user_expr = if cols.contains("username") {
        "COALESCE(username, '')"
    } else {
        "''"
    };
    let send_as_expr = if cols.contains("send_as_json") {
        "send_as_json"
    } else {
        "NULL"
    };
    let sql = format!("SELECT email, {user_expr}, {send_as_expr} FROM accounts");
    let Ok(mut stmt) = db.prepare_cached(&sql) else {
        return own;
    };
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok);
    for (email, username, send_as_json) in rows {
        if let Ok(addr) = normalize_block_sender_email(&email) {
            own.insert(addr);
        }
        if username.contains('@') {
            if let Ok(addr) = normalize_block_sender_email(&username) {
                own.insert(addr);
            }
        }
        if let Some(raw_json) = send_as_json.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw_json) {
                collect_alias_emails(&parsed, &mut own);
            }
        }
    }
    own
}

pub fn assert_not_self_block(db: &Connection, sender_email: &str) -> Result<(), ApiError> {
    if own_account_emails(db).contains(sender_email) {
        return Err(ApiError::new(
            "self_block",
            "You cannot block your own email address.",
        ));
    }
    Ok(())
}

pub fn list_blocked_sender_rules_map(
    db: &Connection,
    account_id: &str,
) -> Result<HashMap<String, String>, ApiError> {
    if !table_exists(db, "blocked_sender_rules") {
        return Ok(HashMap::new());
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT rule_id, sender_email FROM blocked_sender_rules WHERE account_id = ?1",
        )
        .map_err(|_| ApiError::new("mail_db", "Blocked sender rules query failed."))?;
    let rows = stmt
        .query_map([account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| ApiError::new("mail_db", "Blocked sender rules query failed."))?
        .collect::<rusqlite::Result<HashMap<_, _>>>()
        .map_err(|_| ApiError::new("mail_db", "Blocked sender rules query failed."))?;
    Ok(rows)
}

pub fn upsert_blocked_sender_rule(
    db: &Connection,
    account_id: &str,
    rule_id: &str,
    sender_email: &str,
) -> Result<(), ApiError> {
    ensure_blocked_sender_rules_table(db)?;
    db.prepare_cached(
        "INSERT OR REPLACE INTO blocked_sender_rules (account_id, rule_id, sender_email, created_at)
         VALUES (?1, ?2, ?3, ?4)",
    )
    .and_then(|mut stmt| stmt.execute(params![account_id, rule_id, sender_email, now_iso_utc()]))
    .map_err(|_| ApiError::new("mail_db", "Could not record blocked sender rule."))?;
    Ok(())
}

pub fn delete_blocked_sender_rule(
    db: &Connection,
    account_id: &str,
    rule_id: &str,
) -> Result<(), ApiError> {
    ensure_blocked_sender_rules_table(db)?;
    db.prepare_cached("DELETE FROM blocked_sender_rules WHERE account_id = ?1 AND rule_id = ?2")
        .and_then(|mut stmt| stmt.execute(params![account_id, rule_id]))
        .map_err(|_| ApiError::new("mail_db", "Could not remove blocked sender rule."))?;
    Ok(())
}

pub fn prune_stale_blocked_sender_rules(
    db: &Connection,
    account_id: &str,
    live_rules: &[Value],
) -> Result<(), ApiError> {
    if live_rules.len() >= MAX_REMOTE_RULES {
        return Ok(());
    }
    ensure_blocked_sender_rules_table(db)?;
    let live_ids: HashSet<&str> = live_rules.iter().filter_map(|r| r["id"].as_str()).collect();
    let existing = list_blocked_sender_rules_map(db, account_id)?;
    for rule_id in existing.keys() {
        if !live_ids.contains(rule_id.as_str()) {
            delete_blocked_sender_rule(db, account_id, rule_id)?;
        }
    }
    Ok(())
}

fn has_only_from_match(rule: &Value) -> bool {
    let m = &rule["match"];
    m["to"].as_str().unwrap_or("").trim().is_empty()
        && m["subject"].as_str().unwrap_or("").trim().is_empty()
        && m["text"].as_str().unwrap_or("").trim().is_empty()
        && m["hasAttachment"].is_null()
}

fn matches_block_sender_shape(
    rule: &Value,
    backend: &str,
    expected_addr: &str,
) -> Option<String> {
    if rule["editable"].as_bool() == Some(false) || !has_only_from_match(rule) {
        return None;
    }
    let from_addr =
        normalize_block_sender_email(rule["match"]["from"].as_str().unwrap_or("")).ok()?;
    if from_addr != expected_addr {
        return None;
    }
    let actions = &rule["actions"];
    if actions["star"].as_bool() == Some(true) || actions["archive"].as_bool() == Some(true) {
        return None;
    }
    let move_empty = actions["moveToId"].as_str().unwrap_or("").trim().is_empty();
    let trash = actions["trash"].as_bool() == Some(true);
    let valid_actions = if backend == "gmail" {
        trash
            && move_empty
            && actions["addLabelIds"]
                .as_array()
                .is_none_or(|items| items.is_empty())
    } else {
        trash || !move_empty
    };
    valid_actions.then_some(from_addr)
}

fn implicit_named_block_sender(rule: &Value, backend: &str) -> Option<String> {
    let name = rule["name"].as_str().unwrap_or("").trim();
    let suffix = name.strip_prefix(BLOCKED_SENDER_PREFIX)?;
    let name_addr = normalize_block_sender_email(suffix).ok()?;
    matches_block_sender_shape(rule, backend, &name_addr)
}

pub fn annotate_rule_kinds(
    rules: &mut [Value],
    backend: &str,
    blocked_map: &HashMap<String, String>,
) {
    for rule in rules {
        let id = rule["id"].as_str().unwrap_or("").to_owned();
        let tracked = blocked_map
            .get(&id)
            .and_then(|s| normalize_block_sender_email(s).ok())
            .and_then(|addr| matches_block_sender_shape(rule, backend, &addr));
        let matched = tracked.or_else(|| {
            if backend == "gmail" {
                None
            } else {
                implicit_named_block_sender(rule, backend)
            }
        });
        if let Some(obj) = rule.as_object_mut() {
            if let Some(addr) = matched {
                obj.insert("kind".into(), json!("block_sender"));
                obj.insert("blockedSender".into(), json!(addr));
            } else {
                obj.insert("kind".into(), json!("general"));
                obj.remove("blockedSender");
            }
        }
    }
}

pub fn is_equivalent_block_sender_rule(
    rule: &Value,
    addr: &str,
    backend: &str,
    junk_folder_id: &str,
    require_enabled: bool,
) -> bool {
    if rule["editable"].as_bool() == Some(false) {
        return false;
    }
    if require_enabled && rule["enabled"].as_bool() == Some(false) {
        return false;
    }
    if !has_only_from_match(rule) {
        return false;
    }
    let Ok(rule_from) = normalize_block_sender_email(rule["match"]["from"].as_str().unwrap_or(""))
    else {
        return false;
    };
    if rule_from != addr {
        return false;
    }
    let actions = &rule["actions"];
    if actions["star"].as_bool() == Some(true) || actions["archive"].as_bool() == Some(true) {
        return false;
    }
    let move_to = actions["moveToId"].as_str().unwrap_or("").trim();
    let trash = actions["trash"].as_bool() == Some(true);
    match backend {
        "gmail" => {
            trash
                && move_to.is_empty()
                && actions["addLabelIds"]
                    .as_array()
                    .is_none_or(|items| items.is_empty())
        }
        "microsoft" | "imap" => {
            if junk_folder_id.is_empty() {
                trash && move_to.is_empty()
            } else {
                move_to == junk_folder_id || (trash && move_to.is_empty())
            }
        }
        _ => false,
    }
}

pub fn enable_local_rule(db: &Connection, account_id: &str, id: &str) -> Result<Value, ApiError> {
    ensure_inbox_rules_table(db)?;
    db.execute(
        "UPDATE inbox_rules SET enabled = 1, updated_at = ?1 WHERE account_id = ?2 AND id = ?3",
        params![now_iso_utc(), account_id, id],
    )
    .map_err(|_| ApiError::new("mail_db", "Could not enable inbox rule."))?;
    local_rule_by_id(db, account_id, id).ok_or_else(|| {
        ApiError::new(
            "not-found",
            "That inbox rule is no longer on this computer.",
        )
    })
}

fn decode_local_rule(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let enabled: i64 = row.get(2)?;
    let match_json: String = row.get(3)?;
    let actions_json: String = row.get(4)?;
    let since_uid: i64 = row.get(5)?;
    let position: i64 = row.get(6)?;
    let updated_at: String = row.get(7)?;
    let match_val: Value = serde_json::from_str(&match_json).unwrap_or_else(|_| json!({}));
    let actions_val: Value = serde_json::from_str(&actions_json).unwrap_or_else(|_| json!({}));
    Ok(json!({
        "id": id,
        "name": name,
        "kind": "general",
        "enabled": enabled != 0,
        "editable": true,
        "unsupported": "",
        "sinceUid": since_uid,
        "position": position,
        "sequence": position,
        "updatedAt": updated_at,
        "match": match_val,
        "actions": actions_val,
    }))
}

pub fn list_local_rules(db: &Connection, account_id: &str) -> Result<Vec<Value>, ApiError> {
    if !table_exists(db, "inbox_rules") {
        return Ok(Vec::new());
    }
    let blocked_map = list_blocked_sender_rules_map(db, account_id)?;
    let mut stmt = db
        .prepare_cached(
            "SELECT id, name, enabled, match_json, actions_json, since_uid, position, updated_at
             FROM inbox_rules WHERE account_id = ?1 ORDER BY position ASC, id ASC",
        )
        .map_err(|_| ApiError::new("mail_db", "Inbox rules query failed."))?;
    let mut rows = stmt
        .query_map([account_id], decode_local_rule)
        .map_err(|_| ApiError::new("mail_db", "Inbox rules query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| ApiError::new("mail_db", "Inbox rules query failed."))?;
    annotate_rule_kinds(&mut rows, "imap", &blocked_map);
    Ok(rows)
}

pub fn local_rule_by_id(db: &Connection, account_id: &str, id: &str) -> Option<Value> {
    let mut rule = db
        .prepare_cached(
            "SELECT id, name, enabled, match_json, actions_json, since_uid, position, updated_at
             FROM inbox_rules WHERE account_id = ?1 AND id = ?2",
        )
        .and_then(|mut stmt| stmt.query_row(params![account_id, id], decode_local_rule))
        .optional()
        .ok()
        .flatten()?;
    if let Ok(blocked_map) = list_blocked_sender_rules_map(db, account_id) {
        annotate_rule_kinds(std::slice::from_mut(&mut rule), "imap", &blocked_map);
    }
    Some(rule)
}

fn new_rule_id() -> String {
    let seq = RULE_NONCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    format!("rule-{nanos:x}-{seq}")
}

fn now_iso_utc() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));
    crate::vacation::millis_to_iso(ms)
}

pub fn save_local_rule(
    db: &Connection,
    account_id: &str,
    rule: &NormalizedRule,
) -> Result<Value, ApiError> {
    ensure_inbox_rules_table(db)?;
    let existing = if !rule.id.is_empty() {
        let found = db
            .query_row(
                "SELECT since_uid, position FROM inbox_rules WHERE account_id = ?1 AND id = ?2",
                params![account_id, rule.id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(|_| ApiError::new("mail_db", "Inbox rules query failed."))?;
        if found.is_none() {
            return Err(ApiError::new(
                "not-found",
                "That inbox rule is no longer on this computer.",
            ));
        }
        found
    } else {
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM inbox_rules WHERE account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .map_err(|_| ApiError::new("mail_db", "Inbox rules count query failed."))?;
        if count >= MAX_LOCAL_RULES {
            return Err(ApiError::new(
                "too_many",
                "This mailbox already has 100 inbox rules.",
            ));
        }
        None
    };

    let folders = folders_for(db, account_id);
    assert_local_destination(rule, &folders)?;

    let id = if rule.id.is_empty() {
        new_rule_id()
    } else {
        rule.id.clone()
    };
    let now = now_iso_utc();
    let match_json = serde_json::to_string(&rule.match_json()).unwrap_or_else(|_| "{}".into());
    let actions_json = serde_json::to_string(&rule.actions_json()).unwrap_or_else(|_| "{}".into());

    if existing.is_some() {
        db.execute(
            "UPDATE inbox_rules
             SET name = ?1, enabled = ?2, match_json = ?3, actions_json = ?4, updated_at = ?5
             WHERE account_id = ?6 AND id = ?7",
            params![
                rule.name,
                i64::from(rule.enabled),
                match_json,
                actions_json,
                now,
                account_id,
                id
            ],
        )
        .map_err(|_| ApiError::new("mail_db", "Could not update inbox rule."))?;
        delete_blocked_sender_rule(db, account_id, &id)?;
    } else {
        let since_uid = folders
            .iter()
            .find(|f| f.well_known == "inbox")
            .map_or(0, |f| f.uid_cursor);
        let position: i64 = db
            .query_row(
                "SELECT COALESCE(MAX(position), 0) + 1 FROM inbox_rules WHERE account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .unwrap_or(1);
        db.execute(
            "INSERT INTO inbox_rules (
                account_id, id, name, enabled, match_json, actions_json, since_uid, position, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                account_id,
                id,
                rule.name,
                i64::from(rule.enabled),
                match_json,
                actions_json,
                since_uid,
                position,
                now
            ],
        )
        .map_err(|_| ApiError::new("mail_db", "Could not save inbox rule."))?;
    }

    local_rule_by_id(db, account_id, &id)
        .ok_or_else(|| ApiError::new("mail_db", "Saved inbox rule could not be read back."))
}

pub fn delete_local_rule(db: &Connection, account_id: &str, id: &str) -> Result<(), ApiError> {
    ensure_inbox_rules_table(db)?;
    let changed = db
        .execute(
            "DELETE FROM inbox_rules WHERE account_id = ?1 AND id = ?2",
            params![account_id, id],
        )
        .map_err(|_| ApiError::new("mail_db", "Could not delete inbox rule."))?;
    if changed == 0 {
        return Err(ApiError::new(
            "not-found",
            "That inbox rule is no longer on this computer.",
        ));
    }
    delete_blocked_sender_rule(db, account_id, id)?;
    Ok(())
}

fn gmail_root(overrides: &TestLoopbackEndpoints) -> String {
    if let Some(port) = overrides.gmail_port {
        format!("http://127.0.0.1:{port}/gmail/v1/users/me")
    } else {
        "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
    }
}

fn graph_root(overrides: &TestLoopbackEndpoints) -> String {
    if let Some(port) = overrides.graph_port {
        format!("http://127.0.0.1:{port}/v1.0/me")
    } else {
        "https://graph.microsoft.com/v1.0/me".to_owned()
    }
}

pub fn gmail_vacation_url(overrides: &TestLoopbackEndpoints) -> String {
    format!("{}/settings/vacation", gmail_root(overrides))
}

pub fn graph_vacation_read_url(overrides: &TestLoopbackEndpoints) -> String {
    format!(
        "{}/mailboxSettings/automaticRepliesSetting",
        graph_root(overrides)
    )
}

pub fn graph_vacation_write_url(overrides: &TestLoopbackEndpoints) -> String {
    format!("{}/mailboxSettings", graph_root(overrides))
}

pub fn list_gmail_destinations(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError>,
) -> Result<Vec<Value>, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let url = format!("{}/labels", gmail_root(&overrides));
    let json = api_json(host, account, "rules", &url, "GET", None, check_current)?;
    let labels = json["labels"].as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for lbl in labels {
        let id = lbl["id"].as_str().unwrap_or("");
        let name = lbl["name"].as_str().unwrap_or("");
        let label_type = lbl["type"].as_str().unwrap_or("");
        let editable = lbl["editable"].as_bool().unwrap_or(label_type == "user");
        if !id.is_empty() && !name.is_empty() && editable && !is_gmail_reserved(id) {
            out.push(json!({
                "id": id,
                "name": name,
                "wellKnown": "",
            }));
        }
    }
    Ok(out)
}

pub fn list_graph_folders(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError>,
) -> Result<Vec<Value>, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let url = format!("{}/mailFolders?$top=100", graph_root(&overrides));
    let json = api_json(host, account, "rules", &url, "GET", None, check_current)?;
    let rows = json["value"].as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for row in rows {
        let id = row["id"].as_str().unwrap_or("");
        let name = row["displayName"].as_str().unwrap_or("");
        let well_known = row["wellKnownName"].as_str().unwrap_or("");
        if !id.is_empty() && !name.is_empty() {
            out.push(json!({
                "id": id,
                "name": name,
                "wellKnown": well_known,
            }));
        }
    }
    Ok(out)
}

pub fn from_gmail_filter(filter: &Value) -> Option<Value> {
    let id = clean_rule_id(filter.get("id")?.as_str()?);
    if id.is_empty() {
        return None;
    }
    let criteria = &filter["criteria"];
    let action = &filter["action"];
    let add: Vec<String> = action["addLabelIds"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let remove: Vec<String> = action["removeLabelIds"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut unsupported = "";
    if action
        .get("forward")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        unsupported = "forward";
    } else if criteria
        .get("negatedQuery")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        || criteria
            .get("sizeComparison")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        || criteria
            .get("size")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        || criteria.get("excludeChats").and_then(Value::as_bool) == Some(false)
        || add.iter().any(|l| {
            (is_gmail_reserved(l) && l != "STARRED" && l != "TRASH") || l.starts_with("CATEGORY_")
        })
        || remove.iter().any(|l| l != "UNREAD" && l != "INBOX")
    {
        unsupported = "custom";
    }

    let user_adds: Vec<String> = add
        .iter()
        .filter(|l| !is_gmail_reserved(l) && !l.starts_with("CATEGORY_"))
        .cloned()
        .collect();
    if unsupported.is_empty() && user_adds.len() > MAX_GMAIL_RULE_LABELS {
        unsupported = "custom";
    }
    if unsupported.is_empty() && add.is_empty() && remove.is_empty() {
        unsupported = "custom";
    }
    let leaves_inbox = remove.iter().any(|l| l == "INBOX");
    let has_trash = add.iter().any(|l| l == "TRASH");

    Some(json!({
        "id": id,
        "name": "",
        "kind": "general",
        "enabled": true,
        "editable": unsupported.is_empty(),
        "unsupported": unsupported,
        "sequence": 0,
        "sinceUid": 0,
        "position": 0,
        "match": {
            "from": criteria["from"].as_str().unwrap_or("").trim(),
            "to": criteria["to"].as_str().unwrap_or("").trim(),
            "subject": criteria["subject"].as_str().unwrap_or("").trim(),
            "text": criteria["query"].as_str().unwrap_or("").trim(),
            "hasAttachment": match criteria.get("hasAttachment").and_then(Value::as_bool) {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        },
        "actions": {
            "markRead": remove.iter().any(|l| l == "UNREAD"),
            "star": add.iter().any(|l| l == "STARRED"),
            "archive": leaves_inbox && !has_trash,
            "trash": has_trash,
            "moveToId": "",
            "addLabelIds": user_adds,
            "stopProcessing": false,
        }
    }))
}

pub fn gmail_body(rule: &NormalizedRule) -> Result<Value, ApiError> {
    let mut criteria = serde_json::Map::new();
    criteria.insert("excludeChats".into(), Value::Bool(true));
    if !rule.from.is_empty() {
        criteria.insert("from".into(), Value::String(rule.from.clone()));
    }
    if !rule.to.is_empty() {
        criteria.insert("to".into(), Value::String(rule.to.clone()));
    }
    if !rule.subject.is_empty() {
        criteria.insert("subject".into(), Value::String(rule.subject.clone()));
    }
    if !rule.text.is_empty() {
        criteria.insert("query".into(), Value::String(rule.text.clone()));
    }
    if let Some(att) = rule.has_attachment {
        criteria.insert("hasAttachment".into(), Value::Bool(att));
    }

    let mut add: Vec<String> = Vec::new();
    let mut remove: Vec<String> = Vec::new();
    let push_uniq = |list: &mut Vec<String>, item: &str| {
        if !item.is_empty() && !list.iter().any(|x| x == item) {
            list.push(item.to_owned());
        }
    };
    if rule.star {
        push_uniq(&mut add, "STARRED");
    }
    if rule.trash {
        push_uniq(&mut add, "TRASH");
    }
    if rule.mark_read {
        push_uniq(&mut remove, "UNREAD");
    }
    if !rule.trash && (rule.archive || !rule.move_to_id.is_empty()) {
        push_uniq(&mut remove, "INBOX");
    }
    if !rule.trash && !rule.move_to_id.is_empty() {
        push_uniq(&mut add, &rule.move_to_id);
    }
    for label in &rule.add_label_ids {
        if !remove.iter().any(|r| r == label) {
            push_uniq(&mut add, label);
        }
    }
    if add.is_empty() && remove.is_empty() {
        return Err(ApiError::new("invalid", "Choose what the rule should do."));
    }
    let mut action = serde_json::Map::new();
    if !add.is_empty() {
        action.insert(
            "addLabelIds".into(),
            Value::Array(add.into_iter().map(Value::String).collect()),
        );
    }
    if !remove.is_empty() {
        action.insert(
            "removeLabelIds".into(),
            Value::Array(remove.into_iter().map(Value::String).collect()),
        );
    }
    Ok(json!({ "criteria": Value::Object(criteria), "action": Value::Object(action) }))
}

pub fn from_graph_rule(rule: &Value, archive_folder_id: &str) -> Option<Value> {
    let id = clean_rule_id(rule.get("id")?.as_str()?);
    if id.is_empty() {
        return None;
    }
    let conditions = &rule["conditions"];
    let actions = &rule["actions"];
    let known_conditions = [
        "senderContains",
        "recipientContains",
        "subjectContains",
        "bodyContains",
        "hasAttachments",
    ];
    let known_actions = [
        "moveToFolder",
        "markAsRead",
        "delete",
        "stopProcessingRules",
    ];
    let filled = |v: &Value| -> bool {
        match v {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            Value::Array(arr) => arr
                .iter()
                .any(|x| !x.as_str().unwrap_or("").trim().is_empty()),
            _ => true,
        }
    };
    let has_extra = |obj: &Value, known: &[&str]| -> bool {
        obj.as_object().is_some_and(|map| {
            map.iter()
                .any(|(k, v)| !known.contains(&k.as_str()) && filled(v))
        })
    };
    let multi = [
        "senderContains",
        "recipientContains",
        "subjectContains",
        "bodyContains",
    ]
    .iter()
    .any(|key| {
        conditions[key].as_array().is_some_and(|arr| {
            arr.iter()
                .filter(|x| !x.as_str().unwrap_or("").trim().is_empty())
                .count()
                > 1
        })
    });
    let unsupported = rule["isReadOnly"].as_bool() == Some(true)
        || multi
        || has_extra(&rule["exceptions"], &[])
        || has_extra(conditions, &known_conditions)
        || has_extra(actions, &known_actions);

    let first_str = |key: &str| -> String {
        conditions[key]
            .as_array()
            .and_then(|arr| arr.iter().find_map(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned()
    };

    let move_id = clean_folder_id(actions["moveToFolder"].as_str().unwrap_or(""));
    let trash = actions["delete"].as_bool() == Some(true);
    let archive_id = clean_folder_id(archive_folder_id);
    let archive = !trash && !archive_id.is_empty() && move_id == archive_id;
    let seq = rule["sequence"].as_i64().unwrap_or(0);

    Some(json!({
        "id": id,
        "name": rule["displayName"].as_str().unwrap_or("").trim(),
        "kind": "general",
        "enabled": rule["isEnabled"].as_bool() != Some(false),
        "editable": !unsupported,
        "unsupported": if unsupported { "custom" } else { "" },
        "sequence": seq,
        "sinceUid": 0,
        "position": seq,
        "match": {
            "from": first_str("senderContains"),
            "to": first_str("recipientContains"),
            "subject": first_str("subjectContains"),
            "text": first_str("bodyContains"),
            "hasAttachment": match conditions.get("hasAttachments").and_then(Value::as_bool) {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        },
        "actions": {
            "markRead": actions["markAsRead"].as_bool() == Some(true),
            "star": false,
            "archive": archive,
            "trash": trash,
            "moveToId": if archive || trash { "" } else { &move_id },
            "addLabelIds": [],
            "stopProcessing": actions["stopProcessingRules"].as_bool() != Some(false),
        }
    }))
}

pub fn graph_body(
    rule: &NormalizedRule,
    sequence: i64,
    archive_folder_id: &str,
) -> Result<Value, ApiError> {
    let mut conditions = serde_json::Map::new();
    if !rule.from.is_empty() {
        conditions.insert("senderContains".into(), json!([rule.from]));
    }
    if !rule.to.is_empty() {
        conditions.insert("recipientContains".into(), json!([rule.to]));
    }
    if !rule.subject.is_empty() {
        conditions.insert("subjectContains".into(), json!([rule.subject]));
    }
    if !rule.text.is_empty() {
        conditions.insert("bodyContains".into(), json!([rule.text]));
    }
    if let Some(att) = rule.has_attachment {
        conditions.insert("hasAttachments".into(), Value::Bool(att));
    }
    let archive_id = clean_folder_id(archive_folder_id);
    if rule.archive && archive_id.is_empty() {
        return Err(ApiError::new(
            "invalid",
            "Outlook has no Archive folder for that rule.",
        ));
    }
    let move_dest = if rule.trash {
        ""
    } else if rule.archive {
        &archive_id
    } else {
        &rule.move_to_id
    };
    let mut actions = serde_json::Map::new();
    actions.insert(
        "stopProcessingRules".into(),
        Value::Bool(rule.stop_processing),
    );
    actions.insert("markAsRead".into(), Value::Bool(rule.mark_read));
    actions.insert("delete".into(), Value::Bool(rule.trash));
    if !move_dest.is_empty() {
        actions.insert("moveToFolder".into(), Value::String(move_dest.to_owned()));
    }
    Ok(json!({
        "displayName": rule.name,
        "sequence": sequence.max(1),
        "isEnabled": rule.enabled,
        "conditions": Value::Object(conditions),
        "actions": Value::Object(actions),
    }))
}

pub fn list_gmail_rules(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError> + Copy,
) -> Result<Vec<Value>, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let url = format!("{}/settings/filters", gmail_root(&overrides));
    let json = api_json(host, account, "rules", &url, "GET", None, check_current)?;
    if !json.is_object() {
        return Err(ApiError::new("provider", "Gmail did not return filters."));
    }
    if let Some(val) = json.get("filter") {
        let Some(rows) = val.as_array() else {
            return Err(ApiError::new("provider", "Gmail did not return filters."));
        };
        if rows.len() > MAX_REMOTE_RULES {
            return Err(ApiError::new(
                "too_many",
                "This mailbox has more than 200 filters.",
            ));
        }
        return Ok(rows.iter().filter_map(from_gmail_filter).collect());
    }
    Ok(Vec::new())
}

pub fn save_gmail_rule(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    rule: &NormalizedRule,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError> + Copy,
) -> Result<Value, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let base = format!("{}/settings/filters", gmail_root(&overrides));
    let existing_id = if rule.id.is_empty() {
        String::new()
    } else {
        let valid = clean_rule_id(&rule.id);
        if valid.is_empty() {
            return Err(ApiError::new("invalid", "That rule id is not valid."));
        }
        valid
    };
    if !existing_id.is_empty() {
        let get_url = format!("{base}/{existing_id}");
        let cur_json = api_json(host, account, "rules", &get_url, "GET", None, check_current)
            .map_err(|e| {
                if e.status == 404 {
                    ApiError::new("not-found", "That inbox rule is no longer on the provider.")
                } else {
                    e
                }
            })?;
        let parsed = from_gmail_filter(&cur_json).ok_or_else(|| {
            ApiError::new("not-found", "That inbox rule is no longer on the provider.")
        })?;
        if parsed["editable"].as_bool() != Some(true) {
            return Err(ApiError::new(
                "invalid",
                "That Gmail filter uses an action Morrow Mail does not rewrite. Delete it, then create a new one.",
            ));
        }
    }
    let body = gmail_body(rule)?;
    let created_json = api_json(
        host,
        account,
        "rules",
        &base,
        "POST",
        Some(&body),
        check_current,
    )?;
    let created = from_gmail_filter(&created_json)
        .ok_or_else(|| ApiError::new("provider", "Gmail did not return the new filter."))?;
    if !existing_id.is_empty() && created["id"].as_str() != Some(existing_id.as_str()) {
        let del_url = format!("{base}/{existing_id}");
        if let Err(err) = api_json(
            host,
            account,
            "rules",
            &del_url,
            "DELETE",
            None,
            check_current,
        ) {
            if err.status != 404 {
                return Err(ApiError::new(
                    "partial",
                    "The new Gmail filter was saved, but the previous one is still there.",
                ));
            }
        }
    }
    Ok(created)
}

pub fn delete_gmail_rule(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    rule_id: &str,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    let rule_id = clean_rule_id(rule_id);
    if rule_id.is_empty() {
        return Err(ApiError::new("invalid", "That rule id is not valid."));
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let url = format!("{}/settings/filters/{rule_id}", gmail_root(&overrides));
    match api_json(host, account, "rules", &url, "DELETE", None, check_current) {
        Ok(_) => Ok(()),
        Err(err) if err.status == 404 => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn list_graph_rules(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    archive_folder_id: &str,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError> + Copy,
) -> Result<Vec<Value>, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let mut url = format!("{}/mailFolders/inbox/messageRules", graph_root(&overrides));
    let mut rules = Vec::new();
    let mut seen = HashSet::new();
    for _ in 0..10 {
        let json = api_json(host, account, "rules", &url, "GET", None, check_current)?;
        let Some(rows) = json["value"].as_array() else {
            return Err(ApiError::new(
                "provider",
                "Outlook did not return inbox rules.",
            ));
        };
        for row in rows {
            if let Some(parsed) = from_graph_rule(row, archive_folder_id) {
                let id = parsed["id"].as_str().unwrap_or("").to_owned();
                if seen.insert(id) {
                    rules.push(parsed);
                    if rules.len() >= MAX_REMOTE_RULES {
                        return Ok(rules);
                    }
                }
            }
        }
        let next = json["@odata.nextLink"]
            .as_str()
            .filter(|s| {
                s.starts_with("https://graph.microsoft.com/")
                    || (overrides.graph_port.is_some() && s.starts_with("http://127.0.0.1:"))
            })
            .filter(|s| *s != url)
            .map(ToOwned::to_owned);
        match next {
            Some(n) => url = n,
            None => break,
        }
    }
    Ok(rules)
}

pub fn create_graph_rule_with_sequence(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    rule: &NormalizedRule,
    sequence: i64,
    archive_folder_id: &str,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError> + Copy,
) -> Result<Value, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let base = format!("{}/mailFolders/inbox/messageRules", graph_root(&overrides));
    let body = graph_body(rule, sequence, archive_folder_id)?;
    let created_json = api_json(
        host,
        account,
        "rules",
        &base,
        "POST",
        Some(&body),
        check_current,
    )?;
    from_graph_rule(&created_json, archive_folder_id)
        .ok_or_else(|| ApiError::new("provider", "Outlook did not return the new rule."))
}

pub fn save_graph_rule(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    rule: &NormalizedRule,
    archive_folder_id: &str,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError> + Copy,
) -> Result<Value, ApiError> {
    let overrides = TestLoopbackEndpoints::from_env();
    let base = format!("{}/mailFolders/inbox/messageRules", graph_root(&overrides));
    let existing_id = if rule.id.is_empty() {
        String::new()
    } else {
        let valid = clean_rule_id(&rule.id);
        if valid.is_empty() {
            return Err(ApiError::new("invalid", "That rule id is not valid."));
        }
        valid
    };
    let sequence = if !existing_id.is_empty() {
        let get_url = format!("{base}/{existing_id}");
        let cur_json = api_json(host, account, "rules", &get_url, "GET", None, check_current)
            .map_err(|e| {
                if e.status == 404 {
                    ApiError::new("not-found", "That inbox rule is no longer on the provider.")
                } else {
                    e
                }
            })?;
        let parsed = from_graph_rule(&cur_json, archive_folder_id).ok_or_else(|| {
            ApiError::new("not-found", "That inbox rule is no longer on the provider.")
        })?;
        if parsed["editable"].as_bool() != Some(true) {
            return Err(ApiError::new(
                "invalid",
                "That Outlook rule uses an action Morrow Mail does not rewrite. Delete it, then create a new one.",
            ));
        }
        parsed["sequence"].as_i64().unwrap_or(1).max(1)
    } else {
        let listed = list_graph_rules(host, account, archive_folder_id, check_current)?;
        listed
            .iter()
            .filter_map(|r| r["sequence"].as_i64())
            .max()
            .unwrap_or(0)
            + 1
    };

    let created = create_graph_rule_with_sequence(
        host,
        account,
        rule,
        sequence,
        archive_folder_id,
        check_current,
    )?;
    if !existing_id.is_empty() && created["id"].as_str() != Some(existing_id.as_str()) {
        let del_url = format!("{base}/{existing_id}");
        if let Err(err) = api_json(
            host,
            account,
            "rules",
            &del_url,
            "DELETE",
            None,
            check_current,
        ) {
            if err.status != 404 {
                return Err(ApiError::new(
                    "partial",
                    "The new Outlook rule was saved, but the previous one is still there.",
                ));
            }
        }
    }
    Ok(created)
}

pub fn delete_graph_rule(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    rule_id: &str,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    let rule_id = clean_rule_id(rule_id);
    if rule_id.is_empty() {
        return Err(ApiError::new("invalid", "That rule id is not valid."));
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let url = format!(
        "{}/mailFolders/inbox/messageRules/{rule_id}",
        graph_root(&overrides)
    );
    match api_json(host, account, "rules", &url, "DELETE", None, check_current) {
        Ok(_) => Ok(()),
        Err(err) if err.status == 404 => Ok(()),
        Err(err) => Err(err),
    }
}

fn is_truthy_flag(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            trimmed.eq_ignore_ascii_case("true") || trimmed == "1"
        }
        _ => false,
    }
}

/// Rejects any attempt to request permanent deletion in rule actions or batch-apply payloads.
pub fn reject_permanent_delete(value: &Value) -> Result<(), ApiError> {
    const FORBIDDEN_KEYS: [&str; 5] = [
        "permanentDelete",
        "permanent_delete",
        "deletePermanently",
        "hardDelete",
        "expunge",
    ];
    let has_forbidden = |obj: &Value| {
        FORBIDDEN_KEYS
            .iter()
            .any(|key| is_truthy_flag(obj.get(*key)))
    };
    if has_forbidden(value)
        || value.get("actions").is_some_and(has_forbidden)
        || value
            .get("rule")
            .and_then(|r| r.get("actions"))
            .is_some_and(has_forbidden)
    {
        return Err(ApiError::new(
            "invalid",
            "Permanent delete is not supported for inbox rule batch apply.",
        ));
    }
    Ok(())
}

/// Returns the folder path(s) strictly corresponding to `INBOX` for `account_id`.
/// Never includes `Sent`, `Archive`, `Trash`, `Junk`, or custom folders.
pub fn inbox_folder_paths(db: &Connection, account_id: &str) -> Vec<String> {
    let mut paths: Vec<String> = folders_for(db, account_id)
        .into_iter()
        .filter(|f| {
            !f.path.is_empty()
                && (f.well_known.eq_ignore_ascii_case("inbox")
                    || (f.well_known.is_empty() && f.path.eq_ignore_ascii_case("inbox")))
        })
        .map(|f| f.path)
        .collect();
    if paths.is_empty() {
        paths.push("INBOX".to_owned());
    }
    paths.sort();
    paths.dedup();
    paths
}

#[derive(Debug, Clone)]
pub struct DownloadedInboxMessage {
    pub id: String,
    pub uid: i64,
    pub folder_path: String,
    pub from_addr: String,
    pub from_address: String,
    pub from_display_name: String,
    pub to_json: String,
    pub cc_json: String,
    pub subject: String,
    pub snippet: String,
    pub text_body: String,
    pub date_iso: String,
    pub unread: bool,
    pub starred: bool,
    pub has_attachments: bool,
    pub gmail_id: String,
}

impl DownloadedInboxMessage {
    pub fn as_borrowed_message(&self) -> crate::imap::BorrowedMessage<'_> {
        crate::imap::BorrowedMessage {
            from_addr: &self.from_addr,
            from_address: &self.from_address,
            to_json: &self.to_json,
            cc_json: &self.cc_json,
            subject: &self.subject,
            snippet: &self.snippet,
            text_body: &self.text_body,
            has_attachments: self.has_attachments,
        }
    }

    pub fn to_matcher_value(&self) -> Value {
        json!({
            "id": self.id,
            "uid": self.uid,
            "from": self.from_addr,
            "from_addr": self.from_addr,
            "fromAddress": self.from_address,
            "from_address": self.from_address,
            "to_json": self.to_json,
            "cc_json": self.cc_json,
            "subject": self.subject,
            "snippet": self.snippet,
            "text_body": self.text_body,
            "hasAttachments": self.has_attachments,
            "has_attachments": i64::from(self.has_attachments),
        })
    }

    pub fn to_preview_json(&self) -> Value {
        json!({
            "id": self.id,
            "uid": self.uid,
            "folderPath": self.folder_path,
            "from": self.from_addr,
            "fromAddress": self.from_address,
            "fromDisplayName": self.from_display_name,
            "subject": self.subject,
            "snippet": self.snippet,
            "dateIso": self.date_iso,
            "unread": self.unread,
            "starred": self.starred,
            "hasAttachments": self.has_attachments,
        })
    }
}

/// Pure read-only scan of downloaded `INBOX` headers for `account_id`.
/// Strictly excludes drafts and all non-`INBOX` folders (`Sent`, `Archive`, `Trash`, etc.).
pub fn list_downloaded_inbox_headers(
    db: &Connection,
    account_id: &str,
    inbox_paths: &[String],
    email_ids: Option<&[String]>,
) -> Result<Vec<DownloadedInboxMessage>, ApiError> {
    list_downloaded_inbox_headers_projected(db, account_id, inbox_paths, email_ids, true, true)
}

/// Projected variant of [`list_downloaded_inbox_headers`] that skips reading `to_json`/`cc_json`
/// and/or `text_body` when the compiled rule has no recipient/text conditions, avoiding overflow
/// page reads and per-row heap allocations while preserving exact scan order and semantics.
pub fn list_downloaded_inbox_headers_projected(
    db: &Connection,
    account_id: &str,
    inbox_paths: &[String],
    email_ids: Option<&[String]>,
    include_recipients: bool,
    include_text_body: bool,
) -> Result<Vec<DownloadedInboxMessage>, ApiError> {
    if inbox_paths.is_empty() || !table_exists(db, "messages") {
        return Ok(Vec::new());
    }
    if email_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let cols = table_columns(db, "messages");
    if !cols.contains("id") || !cols.contains("account_id") || !cols.contains("folder_path") {
        return Ok(Vec::new());
    }
    let col_or = |name: &str, fallback: &str| -> String {
        if cols.contains(name) {
            format!("COALESCE({name}, {fallback})")
        } else {
            fallback.to_owned()
        }
    };

    let mut bound: Vec<rusqlite::types::Value> = Vec::with_capacity(
        2 + inbox_paths.len() + email_ids.map_or(0, <[String]>::len),
    );
    bound.push(rusqlite::types::Value::Text(account_id.to_owned()));

    let mut folder_placeholders = Vec::with_capacity(inbox_paths.len());
    for p in inbox_paths {
        bound.push(rusqlite::types::Value::Text(p.clone()));
        folder_placeholders.push(format!("?{}", bound.len()));
    }

    let mut where_clauses = vec![
        "account_id = ?1".to_owned(),
        format!("folder_path IN ({})", folder_placeholders.join(", ")),
    ];
    if cols.contains("is_draft") {
        where_clauses.push("COALESCE(is_draft, 0) = 0".to_owned());
    }
    if cols.contains("draft_pending") {
        where_clauses.push("COALESCE(draft_pending, 0) = 0".to_owned());
    }
    if let Some(ids) = email_ids {
        let mut id_placeholders = Vec::with_capacity(ids.len());
        for id in ids {
            bound.push(rusqlite::types::Value::Text(id.clone()));
            id_placeholders.push(format!("?{}", bound.len()));
        }
        where_clauses.push(format!("id IN ({})", id_placeholders.join(", ")));
    }

    let order_by = if cols.contains("list_sort_ts") && cols.contains("uid") {
        "ORDER BY COALESCE(list_sort_ts, 0) DESC, COALESCE(uid, 0) DESC, id ASC"
    } else if cols.contains("uid") {
        "ORDER BY COALESCE(uid, 0) DESC, id ASC"
    } else {
        "ORDER BY id ASC"
    };

    bound.push(rusqlite::types::Value::Integer(
        i64::try_from(MAX_PREVIEW_SCAN_ROWS).unwrap_or(10_000),
    ));
    let limit_param = bound.len();

    let to_expr = if include_recipients {
        col_or("to_json", "'[]'")
    } else {
        "''".to_owned()
    };
    let cc_expr = if include_recipients {
        col_or("cc_json", "'[]'")
    } else {
        "''".to_owned()
    };
    let text_body_expr = if include_text_body {
        col_or("text_body", "''")
    } else {
        "''".to_owned()
    };

    let sql = format!(
        "SELECT id, {}, folder_path, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}
         FROM messages
         WHERE {}
         {}
         LIMIT ?{limit_param}",
        col_or("uid", "0"),
        col_or("from_addr", "''"),
        col_or("from_address", "''"),
        col_or("from_display_name", "''"),
        to_expr,
        cc_expr,
        col_or("subject", "''"),
        col_or("snippet", "''"),
        text_body_expr,
        col_or("date_iso", "''"),
        col_or("unread", "0"),
        col_or("starred", "0"),
        col_or("has_attachments", "0"),
        col_or("gmail_id", "''"),
        where_clauses.join(" AND "),
        order_by,
    );

    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<DownloadedInboxMessage> {
        Ok(DownloadedInboxMessage {
            id: row.get(0)?,
            uid: row.get(1)?,
            folder_path: row.get(2)?,
            from_addr: row.get(3)?,
            from_address: row.get(4)?,
            from_display_name: row.get(5)?,
            to_json: row.get(6)?,
            cc_json: row.get(7)?,
            subject: row.get(8)?,
            snippet: row.get(9)?,
            text_body: row.get(10)?,
            date_iso: row.get(11)?,
            unread: row.get::<_, i64>(12)? != 0,
            starred: row.get::<_, i64>(13)? != 0,
            has_attachments: row.get::<_, i64>(14)? != 0,
            gmail_id: row.get(15)?,
        })
    };

    if email_ids.is_none() {
        let mut stmt = db
            .prepare_cached(&sql)
            .map_err(|_| ApiError::new("mail_db", "Inbox header query failed."))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bound.iter()), map_row)
            .map_err(|_| ApiError::new("mail_db", "Inbox header query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| ApiError::new("mail_db", "Inbox header query failed."))?;
        Ok(rows)
    } else {
        let mut stmt = db
            .prepare(&sql)
            .map_err(|_| ApiError::new("mail_db", "Inbox header query failed."))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bound.iter()), map_row)
            .map_err(|_| ApiError::new("mail_db", "Inbox header query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| ApiError::new("mail_db", "Inbox header query failed."))?;
        Ok(rows)
    }
}

#[derive(Debug, Clone)]
pub struct BatchApplyAction {
    pub mark_read: bool,
    pub star: bool,
    pub archive: bool,
    pub trash: bool,
    pub move_to_id: String,
    pub add_label_ids: Vec<String>,
    pub target_folder: Option<String>,
    pub remote_archive_dest_id: Option<String>,
}

pub fn resolve_batch_apply_action(
    db: &Connection,
    account_id: &str,
    backend: &str,
    rule: &Value,
) -> Result<BatchApplyAction, ApiError> {
    reject_permanent_delete(rule)?;
    let actions = &rule["actions"];
    let mark_read = actions["markRead"].as_bool() == Some(true);
    let star = backend != "microsoft" && actions["star"].as_bool() == Some(true);
    let archive = actions["archive"].as_bool() == Some(true);
    let trash = actions["trash"].as_bool() == Some(true);
    let move_to_id = clean_move_id(actions["moveToId"].as_str().unwrap_or(""), backend)?;
    let mut add_label_ids = Vec::new();
    if let Some(items) = actions.get("addLabelIds").and_then(Value::as_array) {
        if backend != "gmail" && !items.is_empty() {
            return Err(ApiError::new(
                "invalid",
                "Only Gmail rules can add a label.",
            ));
        }
        for item in items {
            let label = clean_move_id(item.as_str().unwrap_or(""), "gmail")?;
            if !label.is_empty() && !add_label_ids.contains(&label) {
                add_label_ids.push(label);
            }
        }
    }
    if trash && (archive || !move_to_id.is_empty() || !add_label_ids.is_empty()) {
        return Err(ApiError::new(
            "invalid",
            "Trash cannot be combined with move, archive, or label.",
        ));
    }
    if backend != "gmail" && archive && !move_to_id.is_empty() {
        return Err(ApiError::new(
            "invalid",
            "Choose archive or a folder, not both.",
        ));
    }
    if !mark_read
        && !star
        && !archive
        && !trash
        && move_to_id.is_empty()
        && add_label_ids.is_empty()
    {
        return Err(ApiError::new("invalid", "Choose what the rule should do."));
    }

    let folders = folders_for(db, account_id);
    let mut effective_move_to_id = move_to_id.clone();
    let mut remote_archive_dest_id: Option<String> = None;

    let target_folder = if trash {
        let found = folders
            .iter()
            .find(|f| {
                !f.path.is_empty()
                    && (f.well_known.eq_ignore_ascii_case("deleteditems")
                        || (backend == "gmail" && f.provider_id == "TRASH"))
            })
            .map(|f| f.path.clone());
        let Some(path) = found else {
            return Err(ApiError::new(
                "invalid",
                "This mailbox has no Trash folder for that rule.",
            ));
        };
        Some(path)
    } else if !move_to_id.is_empty() {
        let found = folders
            .iter()
            .find(|f| !f.path.is_empty() && !f.provider_id.is_empty() && f.provider_id == move_to_id)
            .or_else(|| folders.iter().find(|f| !f.path.is_empty() && f.path == move_to_id));
        let Some(folder) = found else {
            return Err(ApiError::new("invalid", "Choose a folder on this mailbox."));
        };
        if folder.well_known.eq_ignore_ascii_case("inbox") {
            return Err(ApiError::new("invalid", "Choose a folder on this mailbox."));
        }
        if !folder.provider_id.is_empty() {
            effective_move_to_id = folder.provider_id.clone();
        }
        Some(folder.path.clone())
    } else if archive {
        let found = folders
            .iter()
            .find(|f| !f.path.is_empty() && f.well_known.eq_ignore_ascii_case("archive"))
            .or_else(|| {
                folders
                    .iter()
                    .find(|f| !f.path.is_empty() && f.well_known.eq_ignore_ascii_case("all"))
            })
            .or_else(|| {
                folders
                    .iter()
                    .find(|f| !f.path.is_empty() && f.provider_id == "__gmail_all__")
            });
        let Some(folder) = found else {
            return Err(ApiError::new(
                "invalid",
                "This mailbox has no Archive folder for that rule.",
            ));
        };
        remote_archive_dest_id = if !folder.provider_id.is_empty()
            && folder.provider_id != "__gmail_all__"
        {
            Some(folder.provider_id.clone())
        } else {
            Some("archive".to_owned())
        };
        Some(folder.path.clone())
    } else {
        None
    };

    Ok(BatchApplyAction {
        mark_read,
        star,
        archive,
        trash,
        move_to_id: effective_move_to_id,
        add_label_ids,
        target_folder,
        remote_archive_dest_id,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalApplyOutcome {
    Applied,
    Skipped,
}

fn refresh_folder_counts_in_tx(
    tx: &Transaction<'_>,
    account_id: &str,
    folder_path: &str,
    mcols: &HashSet<String>,
    fcols: &HashSet<String>,
) {
    if folder_path.is_empty() || !fcols.contains("unread") || !fcols.contains("total") {
        return;
    }
    let draft_guard = if mcols.contains("draft_pending") {
        "AND COALESCE(draft_pending, 0) = 0"
    } else {
        ""
    };
    let unread_expr = if mcols.contains("unread") {
        "COALESCE(SUM(CASE WHEN COALESCE(unread, 0) != 0 THEN 1 ELSE 0 END), 0)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT COUNT(*), {unread_expr} FROM messages WHERE account_id = ?1 AND folder_path = ?2 {draft_guard}"
    );
    if let Ok((total, unread)) = tx.prepare_cached(&sql).and_then(|mut stmt| {
        stmt.query_row(params![account_id, folder_path], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })
    }) {
        let _ = tx
            .prepare_cached(
                "UPDATE folders SET total = ?1, unread = ?2 WHERE account_id = ?3 AND path = ?4",
            )
            .and_then(|mut stmt| stmt.execute(params![total, unread, account_id, folder_path]));
    }
}

/// Applies a validated rule action to a single downloaded `INBOX` message inside an explicit
/// `TransactionBehavior::Immediate` SQLite transaction. Never performs permanent deletion.
pub fn apply_rule_action_local_tx(
    db: &Connection,
    account_id: &str,
    message_id: &str,
    gmail_id: &str,
    inbox_paths: &[String],
    action: &BatchApplyAction,
) -> Result<LocalApplyOutcome, ApiError> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)
        .map_err(|_| ApiError::new("mail_db", "Could not start inbox rule write transaction."))?;

    let mcols = table_columns(&tx, "messages");
    if !mcols.contains("id") || !mcols.contains("account_id") || !mcols.contains("folder_path") {
        return Ok(LocalApplyOutcome::Skipped);
    }
    let draft_expr = if mcols.contains("is_draft") {
        "COALESCE(is_draft, 0)"
    } else {
        "0"
    };
    let pending_expr = if mcols.contains("draft_pending") {
        "COALESCE(draft_pending, 0)"
    } else {
        "0"
    };
    let select_sql = format!(
        "SELECT folder_path, {draft_expr}, {pending_expr} FROM messages WHERE account_id = ?1 AND id = ?2 LIMIT 1"
    );
    let current: Option<(String, i64, i64)> = tx
        .prepare_cached(&select_sql)
        .and_then(|mut stmt| {
            stmt.query_row(params![account_id, message_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
        })
        .optional()
        .map_err(|_| ApiError::new("mail_db", "Could not verify inbox message before update."))?;

    let Some((current_folder, is_draft, draft_pending)) = current else {
        return Ok(LocalApplyOutcome::Skipped);
    };
    if is_draft != 0 || draft_pending != 0 || !inbox_paths.iter().any(|p| p == &current_folder) {
        return Ok(LocalApplyOutcome::Skipped);
    }

    if action.mark_read && mcols.contains("unread") {
        tx.prepare_cached("UPDATE messages SET unread = 0 WHERE account_id = ?1 AND id = ?2")
            .and_then(|mut stmt| stmt.execute(params![account_id, message_id]))
            .map_err(|_| ApiError::new("mail_db", "Could not mark message read."))?;
    }
    if action.star && mcols.contains("starred") {
        tx.prepare_cached("UPDATE messages SET starred = 1 WHERE account_id = ?1 AND id = ?2")
            .and_then(|mut stmt| stmt.execute(params![account_id, message_id]))
            .map_err(|_| ApiError::new("mail_db", "Could not star message."))?;
    }
    let mut touched_dest: Option<&str> = None;
    if let Some(ref dest) = action.target_folder {
        if !dest.is_empty() && dest != &current_folder {
            tx.prepare_cached(
                "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND id = ?3",
            )
            .and_then(|mut stmt| stmt.execute(params![dest, account_id, message_id]))
            .map_err(|_| ApiError::new("mail_db", "Could not move message."))?;
            touched_dest = Some(dest.as_str());
        }
    }

    if !gmail_id.is_empty() && table_exists(&tx, "gmail_messages") {
        let existing_labels: Option<String> = tx
            .prepare_cached(
                "SELECT labels_json FROM gmail_messages WHERE account_id = ?1 AND provider_id = ?2",
            )
            .and_then(|mut stmt| stmt.query_row(params![account_id, gmail_id], |r| r.get(0)))
            .optional()
            .map_err(|_| ApiError::new("mail_db", "Could not read Gmail labels."))?;
        if let Some(raw) = existing_labels {
            let mut labels: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
            let push_uniq = |list: &mut Vec<String>, item: &str| {
                if !item.is_empty() && !list.iter().any(|x| x == item) {
                    list.push(item.to_owned());
                }
            };
            if action.mark_read {
                labels.retain(|l| l != "UNREAD");
            }
            if action.star {
                push_uniq(&mut labels, "STARRED");
            }
            if action.trash {
                labels.retain(|l| l != "INBOX");
                push_uniq(&mut labels, "TRASH");
            } else {
                if action.archive || !action.move_to_id.is_empty() {
                    labels.retain(|l| l != "INBOX");
                }
                if !action.move_to_id.is_empty() {
                    push_uniq(&mut labels, &action.move_to_id);
                }
                for lbl in &action.add_label_ids {
                    push_uniq(&mut labels, lbl);
                }
            }
            let updated_json = serde_json::to_string(&labels).unwrap_or_else(|_| "[]".into());
            tx.prepare_cached(
                "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
            )
            .and_then(|mut stmt| stmt.execute(params![updated_json, account_id, gmail_id]))
            .map_err(|_| ApiError::new("mail_db", "Could not update Gmail labels."))?;
        }
    }

    let fcols = table_columns(&tx, "folders");
    refresh_folder_counts_in_tx(&tx, account_id, &current_folder, &mcols, &fcols);
    if let Some(dest) = touched_dest {
        refresh_folder_counts_in_tx(&tx, account_id, dest, &mcols, &fcols);
    }

    tx.commit()
        .map_err(|_| ApiError::new("mail_db", "Could not commit inbox rule update."))?;
    Ok(LocalApplyOutcome::Applied)
}

/// Applies a validated rule action remotely via Gmail `messages.modify` (strictly outside DB locks).
/// Never invokes `DELETE` / permanent deletion.
pub fn apply_gmail_message_action(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    gmail_id: &str,
    action: &BatchApplyAction,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError> + Copy,
) -> Result<(), ApiError> {
    let clean_id = clean_rule_id(gmail_id);
    if clean_id.is_empty() {
        return Err(ApiError::new("invalid", "Invalid Gmail message id."));
    }
    let mut add: Vec<String> = Vec::new();
    let mut remove: Vec<String> = Vec::new();
    let push_uniq = |list: &mut Vec<String>, item: &str| {
        if !item.is_empty() && !list.iter().any(|x| x == item) {
            list.push(item.to_owned());
        }
    };
    if action.mark_read {
        push_uniq(&mut remove, "UNREAD");
    }
    if action.star {
        push_uniq(&mut add, "STARRED");
    }
    if action.trash {
        push_uniq(&mut add, "TRASH");
        push_uniq(&mut remove, "INBOX");
    } else {
        if action.archive || !action.move_to_id.is_empty() {
            push_uniq(&mut remove, "INBOX");
        }
        if !action.move_to_id.is_empty() {
            push_uniq(&mut add, &action.move_to_id);
        }
        for lbl in &action.add_label_ids {
            push_uniq(&mut add, lbl);
        }
    }
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let url = format!("{}/messages/{clean_id}/modify", gmail_root(&overrides));
    let body = json!({
        "addLabelIds": add,
        "removeLabelIds": remove,
    });
    api_json(
        host,
        account,
        "messages_modify",
        &url,
        "POST",
        Some(&body),
        check_current,
    )?;
    Ok(())
}

/// Applies a validated rule action remotely via Microsoft Graph (strictly outside DB locks).
/// Never invokes `DELETE` / permanent deletion.
pub fn apply_graph_message_action(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    provider_msg_id: &str,
    action: &BatchApplyAction,
    check_current: impl Fn(&dyn SpokeHost) -> Result<(), ApiError> + Copy,
) -> Result<(), ApiError> {
    let clean_id = clean_rule_id(provider_msg_id);
    if clean_id.is_empty() {
        return Err(ApiError::new("invalid", "Invalid Outlook message id."));
    }
    let overrides = TestLoopbackEndpoints::from_env();
    if action.mark_read {
        let patch_url = format!("{}/messages/{clean_id}", graph_root(&overrides));
        let body = json!({ "isRead": true });
        api_json(
            host,
            account,
            "messages_modify",
            &patch_url,
            "PATCH",
            Some(&body),
            check_current,
        )?;
    }
    let dest = if action.trash {
        Some("deleteditems".to_owned())
    } else if action.archive {
        action
            .remote_archive_dest_id
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some("archive".to_owned()))
    } else if !action.move_to_id.is_empty() {
        Some(action.move_to_id.clone())
    } else {
        None
    };
    if let Some(destination_id) = dest {
        let move_url = format!("{}/messages/{clean_id}/move", graph_root(&overrides));
        let body = json!({ "destinationId": destination_id });
        api_json(
            host,
            account,
            "messages_modify",
            &move_url,
            "POST",
            Some(&body),
            check_current,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gmail_single_label_and_same_move_to_id_round_trip_as_editable() {
        // 1 user label via addLabelIds round-trips as editable and re-normalizes cleanly.
        let single_draft = json!({
            "match": { "from": "billing@example.com" },
            "actions": { "addLabelIds": ["Label_1"] }
        });
        let single_norm = normalize_draft(&single_draft, "gmail").expect("1 label should normalize");
        let mut single_body = gmail_body(&single_norm).expect("gmail body should build");
        single_body["id"] = json!("flt-1");
        let single_parsed = from_gmail_filter(&single_body).expect("filter should parse");
        assert_eq!(single_parsed["editable"], json!(true), "{single_parsed}");
        assert_eq!(single_parsed["unsupported"], json!(""));
        assert_eq!(single_parsed["actions"]["archive"], json!(false));
        assert_eq!(single_parsed["actions"]["addLabelIds"], json!(["Label_1"]));
        let single_renorm =
            normalize_draft(&single_parsed, "gmail").expect("round-trip draft should normalize");
        assert_eq!(single_renorm.add_label_ids, vec!["Label_1".to_owned()]);

        // moveToId with identical addLabelIds deduplicates to 1 user label -> editable on readback.
        let move_same_draft = json!({
            "match": { "from": "invoices@example.com" },
            "actions": {
                "moveToId": "Label_Dest",
                "addLabelIds": ["Label_Dest"]
            }
        });
        let move_norm = normalize_draft(&move_same_draft, "gmail")
            .expect("moveToId + same addLabelIds should normalize");
        assert_eq!(move_norm.move_to_id, "Label_Dest");
        assert!(move_norm.add_label_ids.is_empty());
        let mut move_body = gmail_body(&move_norm).expect("gmail body should build");
        move_body["id"] = json!("flt-move-same");
        let move_parsed = from_gmail_filter(&move_body).expect("filter should parse");
        assert_eq!(move_parsed["editable"], json!(true), "{move_parsed}");
        assert_eq!(move_parsed["unsupported"], json!(""));
        assert_eq!(move_parsed["actions"]["archive"], json!(true));
        assert_eq!(
            move_parsed["actions"]["addLabelIds"],
            json!(["Label_Dest"])
        );
        normalize_draft(&move_parsed, "gmail")
            .expect("parsed moveToId filter should re-normalize");
    }

    #[test]
    fn gmail_multi_label_writes_rejected_and_external_multi_label_filters_stay_readonly() {
        // Reject 2+ distinct user labels in addLabelIds.
        let multi_labels = json!({
            "match": { "from": "billing@example.com" },
            "actions": { "addLabelIds": ["Label_1", "Label_2"] }
        });
        let err = normalize_draft(&multi_labels, "gmail").expect_err("2 labels must be rejected");
        assert_eq!(err.code, "invalid");

        // Reject moveToId combined with a different label in addLabelIds.
        let move_plus_other = json!({
            "match": { "from": "invoices@example.com" },
            "actions": {
                "moveToId": "Label_Dest",
                "addLabelIds": ["Label_1"]
            }
        });
        let err = normalize_draft(&move_plus_other, "gmail")
            .expect_err("moveToId + distinct addLabelIds must be rejected");
        assert_eq!(err.code, "invalid");

        // External Gmail filters with 2+ user labels remain read-only so editing cannot drop labels.
        for labels in [
            vec!["L1", "L2"],
            vec!["L1", "L2", "L3", "L4", "L5"],
            vec!["L1", "L2", "L3", "L4", "L5", "L6"],
        ] {
            let external = json!({
                "id": format!("flt-ext-{}", labels.len()),
                "criteria": { "from": "ext@example.com" },
                "action": { "addLabelIds": labels }
            });
            let parsed = from_gmail_filter(&external).expect("external filter should parse");
            assert_eq!(parsed["editable"], json!(false), "{parsed}");
            assert_eq!(parsed["unsupported"], json!("custom"), "{parsed}");
            assert_eq!(parsed["actions"]["addLabelIds"], json!(labels));
        }
    }

    #[test]
    fn normalize_block_sender_email_handles_quoted_display_names_and_rejects_unquoted_delimiters() {
        assert_eq!(
            normalize_block_sender_email(r#""ceo@example.com" <Scammer@Evil.Example>"#)
                .expect("quoted @ in display name should normalize"),
            "scammer@evil.example"
        );
        assert_eq!(
            normalize_block_sender_email(r#""CEO \"ceo@example.com\"" <Scammer@Evil.Example>"#)
                .expect("escaped quotes with @ in display name should normalize"),
            "scammer@evil.example"
        );
        assert_eq!(
            normalize_block_sender_email(r#""Doe, Jane; Admin" <Jane@Example.Com>"#)
                .expect("quoted comma and semicolon in display name should normalize"),
            "jane@example.com"
        );

        for invalid in [
            "ceo@example.com <scammer@evil.example>",
            "Doe, Jane <jane@example.com>",
            r#""ceo@example.com"; <scammer@evil.example>"#,
            r#""unterminated <scammer@evil.example>"#,
            r#"bad\ <scammer@evil.example>"#,
            "good@example.com\n",
        ] {
            let err = normalize_block_sender_email(invalid)
                .expect_err(&format!("expected rejection for {invalid:?}"));
            assert_eq!(err.code, "invalid");
        }
    }

    #[test]
    fn w14_normalize_block_sender_email_handles_rfc5322_trailing_comments() {
        for (raw, expected) in [
            ("scammer@evil.example (Promo)", "scammer@evil.example"),
            (r#""Promo" <Scammer@Evil.Example> (Mailer)"#, "scammer@evil.example"),
            (
                r#"scammer@evil.example (outer (inner) \) \\) (second)"#,
                "scammer@evil.example",
            ),
            (
                r#""Promo (Dept)" <scammer@evil.example> (促銷)"#,
                "scammer@evil.example",
            ),
        ] {
            assert_eq!(
                normalize_block_sender_email(raw)
                    .unwrap_or_else(|e| panic!("expected valid for {raw:?}, got {e:?}")),
                expected
            );
        }

        for invalid in [
            "scammer@evil.example (unbalanced",
            "scammer@evil.example (outer (inner)",
            "scammer@evil.example (comment))",
            r#"scammer@evil.example (dangling \)"#,
            "ceo@example.com <scammer@evil.example> (Promo)",
            "<ceo@example.com>, <scammer@evil.example> (Promo)",
            r#""unterminated <scammer@evil.example> (Promo)"#,
            "(only comment)",
        ] {
            let err = normalize_block_sender_email(invalid)
                .expect_err(&format!("expected rejection for {invalid:?}"));
            assert_eq!(err.code, "invalid");
        }
    }

    #[test]
    fn w14_table_info_cache_reuses_per_schema_version_and_skips_memory_and_errors() {
        use std::time::Duration;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("morrow-w14-table-info-cache-{pid}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let setup = Connection::open(&db_path).unwrap();
            setup.pragma_update(None, "journal_mode", "DELETE").unwrap();
            setup
                .execute_batch(
                    "CREATE TABLE accounts (
                        id TEXT PRIMARY KEY,
                        email TEXT NOT NULL
                    );
                    CREATE TABLE folders (
                        account_id TEXT NOT NULL,
                        path TEXT NOT NULL,
                        name TEXT,
                        well_known TEXT
                    );
                    INSERT INTO accounts (id, email) VALUES ('acc-1', 'user@example.com');
                    INSERT INTO folders (account_id, path, name, well_known) VALUES ('acc-1', 'INBOX', 'Inbox', 'inbox');",
                )
                .unwrap();
        }

        let db = open_mail_db(Some(&dir)).expect("open_mail_db");
        let before = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert!(account_by_id(&db, "acc-1").is_some());
        assert!(own_account_emails(&db).contains("user@example.com"));
        assert!(account_by_id(&db, "acc-1").is_some());
        let after_accounts = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert_eq!(
            after_accounts.saturating_sub(before),
            1,
            "PRAGMA table_info(accounts) should execute once and hit cache"
        );

        let initial_folders = folders_for(&db, "acc-1");
        assert_eq!(initial_folders.len(), 1);
        assert_eq!(initial_folders[0].uid_cursor, 0);
        assert_eq!(folders_for(&db, "acc-1").len(), 1);
        let after_folders = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert_eq!(
            after_folders.saturating_sub(after_accounts),
            1,
            "PRAGMA table_info(folders) should execute once and hit cache"
        );

        // Schema change bumps schema_version and invalidates cached columns.
        db.execute_batch(
            "ALTER TABLE folders ADD COLUMN uid_cursor INTEGER DEFAULT 0;
             UPDATE folders SET uid_cursor = 77 WHERE account_id = 'acc-1';",
        )
        .unwrap();
        let updated_folders = folders_for(&db, "acc-1");
        assert_eq!(updated_folders.len(), 1);
        assert_eq!(updated_folders[0].uid_cursor, 77);
        let after_alter = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert_eq!(after_alter.saturating_sub(after_folders), 1);

        // :memory: DBs must bypass cache.
        let mem = Connection::open_in_memory().unwrap();
        mem.execute_batch("CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);")
            .unwrap();
        let before_mem = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        let _ = own_account_emails(&mem);
        let _ = own_account_emails(&mem);
        let after_mem = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert_eq!(after_mem.saturating_sub(before_mem), 2);

        // Transient SQLITE_BUSY under EXCLUSIVE lock must not poison cache.
        let db2 = open_mail_db(Some(&dir)).expect("open_mail_db second");
        db2.busy_timeout(Duration::ZERO).unwrap();
        // Bump schema_version via another DDL so cache misses for accounts.
        db.execute_batch("ALTER TABLE accounts ADD COLUMN username TEXT;")
            .unwrap();
        let locker = Connection::open(&db_path).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        assert!(account_by_id(&db2, "acc-1").is_none());
        locker.execute_batch("ROLLBACK;").unwrap();
        drop(locker);
        assert!(
            account_by_id(&db2, "acc-1").is_some(),
            "cache must recover after transient lock failure"
        );

        drop(db2);
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn own_account_emails_and_self_block_match_quoted_display_names() {
        let db = Connection::open_in_memory().expect("in-memory sqlite");
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                email TEXT,
                username TEXT,
                send_as_json TEXT
            );",
        )
        .expect("create accounts");
        db.execute(
            "INSERT INTO accounts (id, email, username, send_as_json) VALUES (?1, ?2, ?3, ?4)",
            params![
                "acc-1",
                r#""Me, @Work" <Me@Example.Com>"#,
                "login@example.com",
                r#"[{"email":"\"Alias @Corp\" <Alias@Example.Com>"}]"#,
            ],
        )
        .expect("insert account");

        let own = own_account_emails(&db);
        assert!(own.contains("me@example.com"), "{own:?}");
        assert!(own.contains("login@example.com"), "{own:?}");
        assert!(own.contains("alias@example.com"), "{own:?}");

        let err = assert_not_self_block(&db, "me@example.com")
            .expect_err("self-block must reject own account email with quoted display name");
        assert_eq!(err.code, "self_block");
        let alias_err = assert_not_self_block(&db, "alias@example.com")
            .expect_err("self-block must reject own alias with quoted display name");
        assert_eq!(alias_err.code, "self_block");
        assert_not_self_block(&db, "other@example.com").expect("external sender allowed");
    }

    #[test]
    fn w7_open_mail_db_skips_delete_pragma_under_shared_reader_and_converts_wal() {
        use std::time::{Duration, Instant};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("morrow-w7-rules-store-{pid}-{nanos}"));
        let wal_dir = std::env::temp_dir().join(format!("morrow-w7-rules-store-wal-{pid}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&wal_dir).unwrap();

        let db_path = dir.join("mail.sqlite");
        {
            let setup = Connection::open(&db_path).unwrap();
            setup.pragma_update(None, "journal_mode", "DELETE").unwrap();
            setup
                .execute_batch(
                    "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);",
                )
                .unwrap();
        }

        let reader =
            Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);

        let started = Instant::now();
        let rw = open_mail_db(Some(&dir));
        let elapsed = started.elapsed();
        drop(reader);

        let rw = match rw {
            Ok(conn) => conn,
            Err(err) => {
                let _ = fs::remove_dir_all(&dir);
                let _ = fs::remove_dir_all(&wal_dir);
                panic!(
                    "open_mail_db should succeed under SHARED reader, got {}: {} (elapsed {:?})",
                    err.code, err.message, elapsed
                );
            }
        };
        let mode: String = rw
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("delete"), "got {mode}");
        assert!(
            elapsed < Duration::from_secs(1),
            "open_mail_db stalled under SHARED reader: {elapsed:?}"
        );
        drop(rw);

        // Hold a RESERVED write lock (BEGIN IMMEDIATE) on a DELETE-mode db; read-only
        // journal_mode probe must still succeed without stalling on PRAGMA journal_mode = DELETE.
        let writer = Connection::open(&db_path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (2);").unwrap();
        let started_reserved = Instant::now();
        let rw_reserved = open_mail_db(Some(&dir)).expect("open_mail_db should succeed under RESERVED lock");
        let elapsed_reserved = started_reserved.elapsed();
        drop(rw_reserved);
        writer.execute_batch("ROLLBACK;").unwrap();
        drop(writer);
        assert!(
            elapsed_reserved < Duration::from_secs(1),
            "open_mail_db stalled under RESERVED lock: {elapsed_reserved:?}"
        );

        let wal_db_path = wal_dir.join("mail.sqlite");
        {
            let setup = Connection::open(&wal_db_path).unwrap();
            setup.pragma_update(None, "journal_mode", "WAL").unwrap();
            setup
                .execute_batch(
                    "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);",
                )
                .unwrap();
        }
        let rw_wal = open_mail_db(Some(&wal_dir)).expect("should open WAL mail.sqlite rw");
        let mode_after: String = rw_wal
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        drop(rw_wal);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&wal_dir);
        assert!(
            mode_after.eq_ignore_ascii_case("wal"),
            "WAL mail.sqlite must stay WAL (managed by MailDbEngine), got {mode_after}"
        );
    }

    #[test]
    fn save_local_rule_propagates_count_query_error_instead_of_bypassing_limit() {
        let db = Connection::open_in_memory().expect("in-memory sqlite");
        // Pre-create a corrupted inbox_rules schema lacking account_id so
        // ensure_inbox_rules_table succeeds as a no-op while SELECT COUNT(*) fails.
        db.execute_batch("CREATE TABLE inbox_rules (id TEXT PRIMARY KEY);")
            .expect("create malformed inbox_rules");

        let rule = NormalizedRule {
            id: String::new(),
            name: "Should fail on count query".to_owned(),
            enabled: true,
            from: "sender@example.test".to_owned(),
            to: String::new(),
            subject: String::new(),
            text: String::new(),
            has_attachment: None,
            mark_read: true,
            star: false,
            archive: false,
            trash: false,
            // Invalid move destination proves we failed at COUNT(*) with mail_db
            // rather than swallowing the error and reaching assert_local_destination.
            move_to_id: "NonExistentFolder".to_owned(),
            add_label_ids: Vec::new(),
            stop_processing: false,
        };

        let err = save_local_rule(&db, "acc-1", &rule)
            .expect_err("COUNT(*) DB error must propagate instead of bypassing MAX_LOCAL_RULES");
        assert_eq!(err.code, "mail_db", "got unexpected error: {}: {}", err.code, err.message);

        // Verify MAX_LOCAL_RULES enforcement still rejects the 101st rule on a valid table.
        let valid_db = Connection::open_in_memory().expect("in-memory sqlite");
        ensure_inbox_rules_table(&valid_db).expect("ensure table");
        for i in 0..MAX_LOCAL_RULES {
            valid_db
                .execute(
                    "INSERT INTO inbox_rules (account_id, id, name, enabled, match_json, actions_json, since_uid, position, updated_at)
                     VALUES ('acc-1', ?1, 'r', 1, '{}', '{}', 0, ?2, '2026-01-01T00:00:00Z')",
                    params![format!("r-{i}"), i + 1],
                )
                .expect("seed rule");
        }
        let valid_rule = NormalizedRule {
            move_to_id: String::new(),
            ..rule
        };
        let limit_err = save_local_rule(&valid_db, "acc-1", &valid_rule)
            .expect_err("101st local rule must fail with too_many");
        assert_eq!(limit_err.code, "too_many");
    }

    #[test]
    fn perf4_projected_inbox_scan_and_local_apply_avoid_redundant_table_info_probes() {
        let db = Connection::open_in_memory().expect("in-memory sqlite");
        db.execute_batch(
            "CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, total INTEGER, unread INTEGER);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER,
                 from_addr TEXT,
                 from_address TEXT,
                 from_display_name TEXT,
                 to_json TEXT,
                 cc_json TEXT,
                 subject TEXT,
                 snippet TEXT,
                 text_body TEXT,
                 date_iso TEXT,
                 list_sort_ts INTEGER,
                 unread INTEGER,
                 starred INTEGER,
                 has_attachments INTEGER,
                 is_draft INTEGER,
                 draft_pending INTEGER,
                 gmail_id TEXT
             );
             INSERT INTO folders VALUES ('acc-1', 'INBOX', 'Inbox', 'inbox', 1, 1);
             INSERT INTO folders VALUES ('acc-1', 'Archive', 'Archive', 'archive', 0, 0);
             INSERT INTO messages VALUES (
                 'm-1', 'acc-1', 'INBOX', 10, 'Billing <billing@vendor.example>', 'billing@vendor.example',
                 'Billing', '[\"me@example.com\"]', '[\"cc@example.com\"]', 'Invoice 1', 'Snippet 1',
                 'Huge body payload', '2026-12-01T10:00:00Z', 1764583200000, 1, 0, 1, 0, 0, 'gm-1'
             );",
        )
        .expect("seed db");

        let inbox_paths = vec!["INBOX".to_owned()];
        let projected = list_downloaded_inbox_headers_projected(
            &db,
            "acc-1",
            &inbox_paths,
            None,
            false,
            false,
        )
        .expect("projected scan");
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].id, "m-1");
        assert_eq!(projected[0].subject, "Invoice 1");
        assert!(projected[0].to_json.is_empty());
        assert!(projected[0].cc_json.is_empty());
        assert!(projected[0].text_body.is_empty());

        let full = list_downloaded_inbox_headers(&db, "acc-1", &inbox_paths, None)
            .expect("full scan");
        assert_eq!(full[0].to_preview_json(), projected[0].to_preview_json());
        assert_eq!(full[0].text_body, "Huge body payload");

        // Even on an in-memory DB (where schema cache is skipped), apply_rule_action_local_tx
        // moving between folders must probe PRAGMA table_info only twice total (1 messages + 1 folders),
        // not re-probing messages/folders inside each refresh_folder_counts_in_tx call.
        let action = BatchApplyAction {
            mark_read: true,
            star: false,
            archive: true,
            trash: false,
            move_to_id: String::new(),
            add_label_ids: Vec::new(),
            target_folder: Some("Archive".to_owned()),
            remote_archive_dest_id: None,
        };
        let before = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        let outcome =
            apply_rule_action_local_tx(&db, "acc-1", "m-1", "gm-1", &inbox_paths, &action)
                .expect("local apply");
        let after = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert_eq!(outcome, LocalApplyOutcome::Applied);
        assert_eq!(
            after - before,
            2,
            "expected exactly 1 messages + 1 folders PRAGMA table_info probe, got {}",
            after - before
        );
    }
}
