//! Local mail state actions, undo-op CAS journaling, Unread deferred-removal generation
//! tracking, and snooze timestamp bounds in `mail.sqlite`.

use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::Path,
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

const SNOOZE_MAX_MS: i64 = 365 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct StateError {
    pub code: &'static str,
    pub message: String,
}

impl StateError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
struct MessageRow {
    id: String,
    account_id: String,
    folder_path: String,
    uid: i64,
    uid_validity: i64,
    rfc_message_id: String,
    gmail_id: String,
    unread: i64,
    starred: i64,
    is_draft: i64,
}

#[derive(Debug, Clone)]
struct ActionRow {
    id: String,
    #[allow(dead_code)]
    batch_id: String,
    message_id: String,
    account_id: String,
    generation: i64,
    intent: Value,
    prior: Value,
    prior_row: Option<Value>,
    phase: String,
    receipt: Option<String>,
    reconciled_at: Option<i64>,
}

fn next_id(prefix: &str) -> String {
    static COUNTER: OnceLock<Mutex<u64>> = OnceLock::new();
    let seq = {
        let mut guard = COUNTER.get_or_init(|| Mutex::new(1)).lock().unwrap();
        let val = *guard;
        *guard += 1;
        val
    };
    let ts = now_millis();
    format!("{prefix}-{ts:x}-{seq}")
}

fn next_clock() -> i64 {
    static CLOCK: OnceLock<Mutex<i64>> = OnceLock::new();
    let mut guard = CLOCK.get_or_init(|| Mutex::new(0)).lock().unwrap();
    *guard += 1;
    *guard
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    let _ = meta;
    false
}

fn is_safe_regular_file(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() || !meta.is_file() || is_reparse_point(meta) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return false;
        }
    }
    true
}

fn open_mail_db_raw(profile_dir: &Path, flags: OpenFlags) -> Result<Connection, StateError> {
    match fs::symlink_metadata(profile_dir) {
        Ok(dir_meta) => {
            if !dir_meta.is_dir()
                || dir_meta.file_type().is_symlink()
                || is_reparse_point(&dir_meta)
            {
                return Err(StateError::new(
                    "mail_db",
                    "Synthetic database is unavailable.",
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(StateError::new(
                "mail_not_ready",
                "Local mail is still opening. Try again when the mailbox is ready.",
            ));
        }
        Err(_) => {
            return Err(StateError::new(
                "mail_db",
                "Synthetic database is unavailable.",
            ));
        }
    }
    let canonical_dir = fs::canonicalize(profile_dir)
        .map_err(|_| StateError::new("mail_db", "Synthetic database is unavailable."))?;
    let path = canonical_dir.join("mail.sqlite");
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !is_safe_regular_file(&meta) {
                return Err(StateError::new(
                    "mail_db",
                    "Synthetic database is unavailable.",
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(StateError::new(
                "mail_not_ready",
                "Local mail is still opening. Try again when the mailbox is ready.",
            ));
        }
        Err(_) => {
            return Err(StateError::new(
                "mail_db",
                "Synthetic database is unavailable.",
            ));
        }
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = canonical_dir.join(format!("mail.sqlite{suffix}"));
        match fs::symlink_metadata(&sidecar) {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Ok(meta) if is_safe_regular_file(&meta) => {}
            _ => {
                return Err(StateError::new(
                    "mail_db",
                    "Synthetic database is unavailable.",
                ));
            }
        }
    }
    let conn = Connection::open_with_flags(&path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .map_err(|_| StateError::new("mail_db", "Synthetic database could not be opened."))?;
    conn.busy_timeout(Duration::from_millis(5_000))
        .map_err(|_| StateError::new("mail_db", "Synthetic database configuration failed."))?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|_| StateError::new("mail_db", "Synthetic database configuration failed."))?;
    Ok(conn)
}

fn open_ro_mail_db(profile_dir: &Path) -> Result<Connection, StateError> {
    open_mail_db_raw(
        profile_dir,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
}

fn open_rw_mail_db(profile_dir: &Path) -> Result<Connection, StateError> {
    let conn = open_mail_db_raw(
        profile_dir,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.pragma_update(None, "journal_mode", "DELETE")
        .map_err(|_| StateError::new("mail_db", "Synthetic database configuration failed."))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS snooze (
            account_id TEXT NOT NULL,
            thread_id TEXT NOT NULL,
            until_iso TEXT NOT NULL,
            PRIMARY KEY (account_id, thread_id)
        );
        CREATE TABLE IF NOT EXISTS ops (
            id TEXT PRIMARY KEY,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS mail_actions (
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
            created_at INTEGER NOT NULL,
            reconciled_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_mail_actions_message_generation
            ON mail_actions(message_id, generation DESC);
        CREATE INDEX IF NOT EXISTS idx_mail_actions_message_open_phase
            ON mail_actions(message_id, phase) WHERE phase <> 'closed';",
    )
    .map_err(|_| StateError::new("mail_db", "Mailbox state schema initialization failed."))?;
    if !column_exists(&conn, "mail_actions", "reconciled_at") {
        let _ = conn.execute(
            "ALTER TABLE mail_actions ADD COLUMN reconciled_at INTEGER",
            [],
        );
    }
    Ok(conn)
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if row.get::<_, String>(1).ok().as_deref() == Some(col) {
            return true;
        }
    }
    false
}

fn account_exists(conn: &Connection, account_id: &str) -> Result<Option<String>, StateError> {
    let has_transport = column_exists(conn, "accounts", "mail_transport");
    let sql = format!(
        "SELECT {} FROM accounts WHERE id = ?1",
        if has_transport {
            "COALESCE(mail_transport, 'imap')"
        } else {
            "'imap'"
        }
    );
    conn.query_row(&sql, [account_id], |r| r.get::<_, String>(0))
        .optional()
        .map_err(|_| StateError::new("mail_db", "Account lookup failed."))
}

fn load_message(conn: &Connection, id: &str) -> Result<Option<MessageRow>, StateError> {
    let has_rfc = column_exists(conn, "messages", "rfc_message_id");
    let has_gmail = column_exists(conn, "messages", "gmail_id");
    let sql =
        format!(
        "SELECT id, account_id, folder_path, uid, uid_validity, {}, {}, unread, starred, is_draft
         FROM messages WHERE id = ?1",
        if has_rfc { "COALESCE(rfc_message_id, '')" } else { "''" },
        if has_gmail { "COALESCE(gmail_id, '')" } else { "''" },
    );
    conn.query_row(&sql, [id], |r| {
        Ok(MessageRow {
            id: r.get(0)?,
            account_id: r.get(1)?,
            folder_path: r.get(2)?,
            uid: r.get(3)?,
            uid_validity: r.get(4)?,
            rfc_message_id: r.get(5)?,
            gmail_id: r.get(6)?,
            unread: r.get(7)?,
            starred: r.get(8)?,
            is_draft: r.get(9)?,
        })
    })
    .optional()
    .map_err(|_| StateError::new("mail_db", "Message lookup failed."))
}

fn folder_by_path(conn: &Connection, account_id: &str, path: &str) -> Option<(String, String)> {
    conn.query_row(
        "SELECT path, COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND path = ?2",
        params![account_id, path],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .ok()
}

fn folder_by_well_known(
    conn: &Connection,
    account_id: &str,
    well_known: &str,
) -> Option<(String, String)> {
    let aliases: &[&str] = match well_known {
        "deleteditems" => &["deleteditems", "trash"],
        "junkemail" => &["junkemail", "spam", "junk"],
        "archive" => &["archive"],
        "all" => &["all"],
        "inbox" => &["inbox"],
        other => return conn
            .query_row(
                "SELECT path, COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND LOWER(well_known) = LOWER(?2) LIMIT 1",
                params![account_id, other],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok(),
    };
    for candidate in aliases {
        if let Ok(found) = conn.query_row(
            "SELECT path, COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND LOWER(well_known) = ?2 LIMIT 1",
            params![account_id, candidate],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ) {
            return Some(found);
        }
    }
    None
}

fn load_actions_for_message(conn: &Connection, message_id: &str) -> Vec<ActionRow> {
    let reconciled_expr = if column_exists(conn, "mail_actions", "reconciled_at") {
        "reconciled_at"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, phase, receipt, {reconciled_expr}
         FROM mail_actions WHERE message_id = ?1 ORDER BY generation DESC"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([message_id], |r| {
        Ok(ActionRow {
            id: r.get(0)?,
            batch_id: r.get(1)?,
            message_id: r.get(2)?,
            account_id: r.get(3)?,
            generation: r.get(4)?,
            intent: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
            prior: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
            prior_row: r
                .get::<_, Option<String>>(7)?
                .and_then(|s| serde_json::from_str(&s).ok()),
            phase: r.get(8)?,
            receipt: r.get(9)?,
            reconciled_at: r.get(10)?,
        })
    }) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn max_action_generation(conn: &Connection, message_id: &str) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(generation), 0) FROM mail_actions WHERE message_id = ?1",
        [message_id],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

fn prior_of(msg: &MessageRow) -> Value {
    json!({
        "folderPath": msg.folder_path,
        "uid": msg.uid,
        "uidValidity": msg.uid_validity,
        "unread": if msg.unread != 0 { 1 } else { 0 },
        "starred": if msg.starred != 0 { 1 } else { 0 },
        "isDraft": if msg.is_draft != 0 { 1 } else { 0 },
    })
}

fn source_of(msg: &MessageRow) -> Value {
    let mut obj = json!({
        "folderPath": msg.folder_path,
        "uid": msg.uid,
        "uidValidity": msg.uid_validity,
        "confirmed": true,
    });
    if !msg.gmail_id.is_empty() {
        obj["gmailId"] = json!(msg.gmail_id);
    }
    obj
}

fn display_of(msg: Option<&MessageRow>) -> Value {
    let Some(m) = msg else { return Value::Null };
    json!({
        "isStarred": m.starred == 1,
        "unread": m.unread == 1,
        "isRead": m.unread != 1,
        "folderId": m.folder_path,
    })
}

fn changes_unread_to_read(prior: &Value, intent: &Value) -> bool {
    intent.get("kind").and_then(Value::as_str) == Some("read")
        && intent.get("unread").and_then(Value::as_i64) == Some(0)
        && prior.get("unread").and_then(Value::as_i64) == Some(1)
}

fn intent_matches_prior(prior: &Value, intent: &Value) -> bool {
    match intent.get("kind").and_then(Value::as_str) {
        Some("star") => {
            prior.get("starred").and_then(Value::as_i64)
                == intent.get("starred").and_then(Value::as_i64)
        }
        Some("read") => {
            prior.get("unread").and_then(Value::as_i64)
                == intent.get("unread").and_then(Value::as_i64)
        }
        Some("remove") if intent.get("permanent").and_then(Value::as_bool) != Some(true) => {
            prior.get("folderPath").and_then(Value::as_str)
                == intent.get("destPath").and_then(Value::as_str)
        }
        _ => false,
    }
}

fn assert_identity_ready(conn: &Connection, message_id: &str) -> Result<(), String> {
    let mut ids = vec![message_id.to_string()];
    if let Ok(Some(msg)) = load_message(conn, message_id) {
        if account_exists(conn, &msg.account_id)
            .ok()
            .flatten()
            .as_deref()
            == Some("gmail_api")
            && !msg.gmail_id.is_empty()
        {
            if let Ok(mut stmt) =
                conn.prepare("SELECT id FROM messages WHERE account_id = ?1 AND gmail_id = ?2")
            {
                if let Ok(rows) = stmt.query_map(params![msg.account_id, msg.gmail_id], |r| {
                    r.get::<_, String>(0)
                }) {
                    for id in rows.flatten() {
                        if !ids.contains(&id) {
                            ids.push(id);
                        }
                    }
                }
            }
        }
    }
    for id in ids {
        let actions = load_actions_for_message(conn, &id);
        for action in &actions {
            let kind = action.intent.get("kind").and_then(Value::as_str);
            if matches!(kind, Some("remove" | "undo"))
                && matches!(action.phase.as_str(), "accepted" | "publishing")
            {
                return Err(
                    "This message is moving or being deleted. Wait for server confirmation, then try again."
                        .to_string(),
                );
            }
        }
        let max_completed_move_gen = actions
            .iter()
            .filter(|a| {
                matches!(
                    a.intent.get("kind").and_then(Value::as_str),
                    Some("remove" | "undo")
                ) && a.phase == "closed"
                    && a.receipt.as_deref() == Some("completed")
            })
            .map(|a| a.generation)
            .max();
        for action in &actions {
            let kind = action.intent.get("kind").and_then(Value::as_str);
            if matches!(kind, Some("remove" | "undo"))
                && matches!(action.receipt.as_deref(), Some("unknown" | "superseded"))
            {
                if action.phase == "closed" && action.reconciled_at.is_some_and(|ts| ts > 0) {
                    continue;
                }
                if action.phase == "closed"
                    && action.receipt.as_deref() == Some("superseded")
                    && max_completed_move_gen.is_some_and(|g| g > action.generation)
                {
                    continue;
                }
                return Err(if action.phase == "closed" {
                    "The previous move or delete was not confirmed. Refresh the source and destination folders and select a confirmed server copy before acting again."
                } else {
                    "This message is moving or being deleted. Wait for server confirmation, then try again."
                }
                .to_string());
            }
        }
    }
    Ok(())
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn load_gmail_labels_snapshot(
    conn: &Connection,
    account_id: &str,
    gmail_id: &str,
) -> Option<Value> {
    if gmail_id.is_empty() || !table_exists(conn, "gmail_messages") {
        return None;
    }
    let raw_json: Option<String> = conn
        .query_row(
            "SELECT labels_json FROM gmail_messages WHERE account_id = ?1 AND provider_id = ?2",
            params![account_id, gmail_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    raw_json.map(|raw| match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(labels) => json!(labels),
        Err(_) => Value::String(raw),
    })
}

fn try_restore_gmail_labels_snapshot(
    conn: &Connection,
    account_id: &str,
    gmail_id: &str,
    snapshot: &Value,
) -> rusqlite::Result<()> {
    if gmail_id.is_empty() || !table_exists(conn, "gmail_messages") {
        return Ok(());
    }
    let next_json = match snapshot {
        Value::Array(_) => serde_json::to_string(snapshot).ok(),
        Value::String(raw) => Some(raw.clone()),
        _ => None,
    };
    let Some(labels_json) = next_json else {
        return Ok(());
    };
    conn.execute(
        "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
        params![labels_json, account_id, gmail_id],
    )?;
    Ok(())
}

fn try_sync_gmail_labels_on_move(
    conn: &Connection,
    msg: &MessageRow,
    src_path: &str,
    dest_path: &str,
) -> rusqlite::Result<()> {
    if src_path == dest_path
        || msg.gmail_id.is_empty()
        || !table_exists(conn, "gmail_messages")
        || account_exists(conn, &msg.account_id)
            .ok()
            .flatten()
            .as_deref()
            != Some("gmail_api")
    {
        return Ok(());
    }
    let Ok(Some(raw_json)) = conn
        .query_row(
            "SELECT labels_json FROM gmail_messages WHERE account_id = ?1 AND provider_id = ?2",
            params![msg.account_id, msg.gmail_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
    else {
        return Ok(());
    };
    let Ok(mut labels) = serde_json::from_str::<Vec<String>>(&raw_json) else {
        return Ok(());
    };

    let (src_label, src_well) = gmail_label_for_folder(conn, &msg.account_id, src_path);
    let (dest_label, _) = gmail_label_for_folder(conn, &msg.account_id, dest_path);

    if !src_label.is_empty() && src_label != "__gmail_all__" && src_label != dest_label {
        labels.retain(|l| l != &src_label);
    }
    if matches!(src_well.as_str(), "deleteditems" | "trash") && dest_label != "TRASH" {
        labels.retain(|l| l != "TRASH");
    }
    if matches!(src_well.as_str(), "junkemail" | "spam" | "junk") && dest_label != "SPAM" {
        labels.retain(|l| l != "SPAM");
    }
    if !dest_label.is_empty()
        && dest_label != "__gmail_all__"
        && !labels.iter().any(|l| l == &dest_label)
    {
        labels.push(dest_label);
    }

    if let Ok(next_json) = serde_json::to_string(&labels) {
        conn.execute(
            "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
            params![next_json, msg.account_id, msg.gmail_id],
        )?;
    }
    Ok(())
}

fn try_recompute_folder_counts(
    conn: &Connection,
    account_id: &str,
    folder_paths: &[&str],
) -> rusqlite::Result<()> {
    let has_unread = column_exists(conn, "folders", "unread");
    let has_total = column_exists(conn, "folders", "total");
    if !has_unread && !has_total {
        return Ok(());
    }
    let not_pending = if column_exists(conn, "messages", "draft_pending") {
        "COALESCE(draft_pending, 0) = 0"
    } else {
        "1 = 1"
    };
    let mut seen = HashSet::new();
    for &fp in folder_paths {
        if fp.is_empty() || !seen.insert(fp) {
            continue;
        }
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
             FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending}"
        );
        if let Ok((total, unread)) = conn.query_row(&sql, params![account_id, fp], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        }) {
            if has_unread && has_total {
                conn.execute(
                    "UPDATE folders SET total = ?1, unread = ?2 WHERE account_id = ?3 AND path = ?4",
                    params![total, unread, account_id, fp],
                )?;
            } else if has_unread {
                conn.execute(
                    "UPDATE folders SET unread = ?1 WHERE account_id = ?2 AND path = ?3",
                    params![unread, account_id, fp],
                )?;
            } else {
                conn.execute(
                    "UPDATE folders SET total = ?1 WHERE account_id = ?2 AND path = ?3",
                    params![total, account_id, fp],
                )?;
            }
        }
    }
    Ok(())
}

fn try_project_intent(conn: &Connection, message_id: &str, intent: &Value) -> rusqlite::Result<()> {
    let kind = intent.get("kind").and_then(Value::as_str).unwrap_or("");
    let prev = load_message(conn, message_id).ok().flatten();
    match kind {
        "star" => {
            let val = intent.get("starred").and_then(Value::as_i64).unwrap_or(0);
            conn.execute(
                "UPDATE messages SET starred = ?1 WHERE id = ?2",
                params![val, message_id],
            )?;
        }
        "read" => {
            let val = intent.get("unread").and_then(Value::as_i64).unwrap_or(0);
            conn.execute(
                "UPDATE messages SET unread = ?1 WHERE id = ?2",
                params![val, message_id],
            )?;
            if let Some(ref p) = prev {
                try_recompute_folder_counts(conn, &p.account_id, &[p.folder_path.as_str()])?;
            }
        }
        "remove" if intent.get("permanent").and_then(Value::as_bool) == Some(true) => {
            conn.execute("DELETE FROM messages WHERE id = ?1", [message_id])?;
            if let Some(ref p) = prev {
                try_recompute_folder_counts(conn, &p.account_id, &[p.folder_path.as_str()])?;
            }
        }
        "remove" => {
            let dest_path = intent.get("destPath").and_then(Value::as_str).unwrap_or("");
            let is_draft = if intent.get("destWell").and_then(Value::as_str) == Some("drafts") {
                1
            } else {
                0
            };
            conn.execute(
                "UPDATE messages SET folder_path = ?1, is_draft = ?2 WHERE id = ?3",
                params![dest_path, is_draft, message_id],
            )?;
            if let Some(ref p) = prev {
                try_sync_gmail_labels_on_move(conn, p, &p.folder_path, dest_path)?;
                try_recompute_folder_counts(conn, &p.account_id, &[p.folder_path.as_str(), dest_path])?;
            }
        }
        "undo" => {
            if let Some(restore) = intent.get("restore") {
                let fp = restore
                    .get("folderPath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uid = restore.get("uid").and_then(Value::as_i64).unwrap_or(0);
                let uv = restore
                    .get("uidValidity")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let is_draft = restore.get("isDraft").and_then(Value::as_i64).unwrap_or(0);
                conn.execute(
                    "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
                    params![fp, uid, uv, is_draft, message_id],
                )?;
                if let Some(ref p) = prev {
                    try_sync_gmail_labels_on_move(conn, p, &p.folder_path, fp)?;
                    try_recompute_folder_counts(conn, &p.account_id, &[p.folder_path.as_str(), fp])?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn list_table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn snapshot_message_row(conn: &Connection, message_id: &str) -> Option<Value> {
    let cols = list_table_columns(conn, "messages");
    if cols.is_empty() {
        return None;
    }
    let select_list = cols
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {select_list} FROM messages WHERE id = ?1 LIMIT 1");
    let mut stmt = conn.prepare(&sql).ok()?;
    let mut rows = stmt.query([message_id]).ok()?;
    let row = rows.next().ok()??;
    let mut map = serde_json::Map::with_capacity(cols.len());
    for (idx, col) in cols.into_iter().enumerate() {
        let val = match row.get_ref(idx).ok()? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(i) => json!(i),
            rusqlite::types::ValueRef::Real(f) => {
                serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
            }
            rusqlite::types::ValueRef::Text(bytes) => {
                Value::String(String::from_utf8_lossy(bytes).into_owned())
            }
            rusqlite::types::ValueRef::Blob(bytes) => {
                let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                json!({ "__blob_hex": hex })
            }
        };
        map.insert(col, val);
    }
    Some(Value::Object(map))
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let (chunks, _) = hex.as_bytes().as_chunks::<2>();
    for pair in chunks {
        let s = std::str::from_utf8(pair).ok()?;
        let byte = u8::from_str_radix(s, 16).ok()?;
        out.push(byte);
    }
    Some(out)
}

fn try_restore_message_row(conn: &Connection, row_val: &Value) -> rusqlite::Result<()> {
    let Some(obj) = row_val.as_object() else {
        return Ok(());
    };
    let valid_cols: HashSet<String> = list_table_columns(conn, "messages").into_iter().collect();
    if valid_cols.is_empty() {
        return Ok(());
    }
    let mut cols = Vec::with_capacity(obj.len());
    let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(obj.len());
    for (col, val) in obj {
        if !valid_cols.contains(col) {
            continue;
        }
        let sql_val = match val {
            Value::Null => rusqlite::types::Value::Null,
            Value::Bool(b) => rusqlite::types::Value::Integer(i64::from(*b)),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    rusqlite::types::Value::Integer(i)
                } else if let Some(f) = n.as_f64() {
                    rusqlite::types::Value::Real(f)
                } else {
                    rusqlite::types::Value::Null
                }
            }
            Value::String(s) => rusqlite::types::Value::Text(s.clone()),
            Value::Object(m) => {
                if let Some(bytes) = m
                    .get("__blob_hex")
                    .and_then(Value::as_str)
                    .and_then(decode_hex_bytes)
                {
                    rusqlite::types::Value::Blob(bytes)
                } else {
                    rusqlite::types::Value::Null
                }
            }
            Value::Array(_) => rusqlite::types::Value::Null,
        };
        cols.push(quote_ident(col));
        vals.push(sql_val);
    }
    if cols.is_empty() {
        return Ok(());
    }
    let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT OR IGNORE INTO messages ({}) VALUES ({})",
        cols.join(", "),
        placeholders.join(", ")
    );
    conn.execute(&sql, rusqlite::params_from_iter(vals))?;
    Ok(())
}

fn try_write_prior(conn: &Connection, action: &ActionRow) -> rusqlite::Result<()> {
    let kind = action
        .intent
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind == "undo" {
        return Ok(());
    }
    let prev = load_message(conn, &action.message_id).ok().flatten();
    if kind == "read" {
        let unread = action
            .prior
            .get("unread")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        conn.execute(
            "UPDATE messages SET unread = ?1 WHERE id = ?2",
            params![unread, action.message_id],
        )?;
        if let Some(ref p) = prev {
            try_recompute_folder_counts(conn, &p.account_id, &[p.folder_path.as_str()])?;
        }
        return Ok(());
    }
    if kind == "star" {
        let starred = action
            .prior
            .get("starred")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        conn.execute(
            "UPDATE messages SET starred = ?1 WHERE id = ?2",
            params![starred, action.message_id],
        )?;
        return Ok(());
    }
    if action.intent.get("permanent").and_then(Value::as_bool) == Some(true) {
        if let Some(ref prior_row) = action.prior_row {
            try_restore_message_row(conn, prior_row)?;
            let fp = action
                .prior
                .get("folderPath")
                .and_then(Value::as_str)
                .or_else(|| prior_row.get("folder_path").and_then(Value::as_str))
                .unwrap_or("");
            if !fp.is_empty() {
                try_recompute_folder_counts(conn, &action.account_id, &[fp])?;
            }
        }
        return Ok(());
    }
    let fp = action
        .prior
        .get("folderPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let uid = action.prior.get("uid").and_then(Value::as_i64).unwrap_or(0);
    let uv = action
        .prior
        .get("uidValidity")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let is_draft = action
        .prior
        .get("isDraft")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    conn.execute(
        "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
        params![fp, uid, uv, is_draft, action.message_id],
    )?;
    if let Some(ref p) = prev {
        if let Some(gmail_snap) = action.prior.get("gmailLabels") {
            try_restore_gmail_labels_snapshot(conn, &p.account_id, &p.gmail_id, gmail_snap)?;
        } else {
            try_sync_gmail_labels_on_move(conn, p, &p.folder_path, fp)?;
        }
        try_recompute_folder_counts(conn, &p.account_id, &[p.folder_path.as_str(), fp])?;
    }
    Ok(())
}

#[derive(Clone)]
struct Command {
    message_id: String,
    op_id: Option<String>,
    error: Option<(String, bool)>,
    intent: Value,
    source: Option<Value>,
    stop_batch: bool,
}

fn is_move_to_folder_batch(channel: &str, payload: &Value) -> bool {
    channel == "mail:moveToFolder"
        && payload.get("emailId").is_none_or(Value::is_null)
        && payload.get("items").and_then(Value::as_array).is_some()
}

fn verify_payload_account_targets(
    conn: &Connection,
    channel: &str,
    payload: &Value,
) -> Result<(), StateError> {
    let mismatch_err = || StateError::new("email-gone", "That message is no longer in this mailbox.");
    let top_acc_val = payload.get("accountId").filter(|v| !v.is_null());
    if top_acc_val.is_some_and(|v| v.as_str().is_none()) {
        return Err(mismatch_err());
    }
    let top_acc = top_acc_val.and_then(Value::as_str);

    let mut check_targets: Vec<(Option<&str>, Option<&str>)> = Vec::new();
    if channel.ends_with("Batch") || is_move_to_folder_batch(channel, payload) {
        if let Some(items) = payload.get("items").and_then(Value::as_array) {
            for item in items {
                let item_acc_val = item.get("accountId").filter(|v| !v.is_null());
                if item_acc_val.is_some_and(|v| v.as_str().is_none()) {
                    return Err(mismatch_err());
                }
                check_targets.push((
                    item_acc_val.and_then(Value::as_str).or(top_acc),
                    item.get("emailId")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str),
                ));
            }
        }
    } else if let Some(id) = payload.get("emailId").and_then(Value::as_str) {
        check_targets.push((top_acc, Some(id)));
    }

    for (hint_acc, msg_id) in check_targets {
        if let (Some(acc), Some(id)) = (hint_acc, msg_id.filter(|s| !s.is_empty())) {
            if let Some(row) = load_message(conn, id)? {
                if row.account_id != acc {
                    return Err(mismatch_err());
                }
            }
        }
    }
    Ok(())
}

fn is_trash_folder(conn: &Connection, account_id: &str, folder_path: &str) -> bool {
    let wk = folder_by_path(conn, account_id, folder_path)
        .map(|(_, w)| w)
        .unwrap_or_default();
    let trash_path = folder_by_well_known(conn, account_id, "deleteditems").map(|(p, _)| p);
    matches!(wk.to_ascii_lowercase().as_str(), "deleteditems" | "trash")
        || trash_path.as_deref() == Some(folder_path)
}

fn ids_from(conn: &Connection, channel: &str, params: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let is_thread = matches!(
        channel,
        "mail:threadArchive" | "mail:threadTrash" | "mail:threadMove"
    );
    let is_batch = channel.ends_with("Batch") || is_move_to_folder_batch(channel, params);
    let source_folder = params
        .get("sourceFolderId")
        .or_else(|| params.get("folderId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let exclude_drafts = matches!(channel, "mail:threadArchive" | "mail:threadTrash");
    if is_thread {
        if let (Some(account_id), Some(thread_id)) = (
            params.get("accountId").and_then(Value::as_str),
            params.get("threadId").and_then(Value::as_str),
        ) {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT id, folder_path, is_draft FROM messages WHERE account_id = ?1 AND thread_id = ?2",
            ) {
                if let Ok(rows) = stmt.query_map(params![account_id, thread_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                }) {
                    let mut folder_matched: Vec<(String, String)> = Vec::new();
                    for (id, fp, is_draft) in rows.flatten() {
                        if exclude_drafts && is_draft != 0 {
                            continue;
                        }
                        if source_folder.is_none_or(|sf| sf == fp) {
                            folder_matched.push((id, fp));
                        }
                    }
                    if source_folder.is_none()
                        && matches!(channel, "mail:threadArchive" | "mail:threadTrash")
                    {
                        let non_trash: Vec<String> = folder_matched
                            .iter()
                            .filter(|(_, fp)| !is_trash_folder(conn, account_id, fp))
                            .map(|(id, _)| id.clone())
                            .collect();
                        if !non_trash.is_empty() {
                            ids.extend(non_trash);
                        } else if channel == "mail:threadTrash" {
                            ids.extend(folder_matched.into_iter().map(|(id, _)| id));
                        }
                    } else {
                        ids.extend(folder_matched.into_iter().map(|(id, _)| id));
                    }
                }
            }
        }
    }
    if is_batch {
        if let Some(items) = params.get("items").and_then(Value::as_array) {
            for item in items {
                if let Some(id) = item
                    .get("emailId")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                {
                    ids.push(id.to_string());
                }
            }
        }
    } else if !is_thread {
        if let Some(id) = params.get("emailId").and_then(Value::as_str) {
            ids.push(id.to_string());
        }
    } else if ids.is_empty() {
        if let Some(id) = params.get("emailId").and_then(Value::as_str) {
            if let Ok(Some(row)) = load_message(conn, id) {
                let account_ok = params
                    .get("accountId")
                    .and_then(Value::as_str)
                    .is_none_or(|a| a == row.account_id);
                let draft_ok = !exclude_drafts || row.is_draft == 0;
                let folder_ok = source_folder.is_none_or(|sf| sf == row.folder_path);
                let trash_ok = channel != "mail:threadArchive"
                    || source_folder.is_some()
                    || !is_trash_folder(conn, &row.account_id, &row.folder_path);
                if account_ok && draft_ok && folder_ok && trash_ok {
                    ids.push(id.to_string());
                }
            }
        }
    }
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| !id.is_empty() && seen.insert(id.clone()))
        .collect()
}

fn build_remove_command(
    conn: &Connection,
    message_id: &str,
    mut well: Option<&str>,
    target_path: Option<&str>,
    mut permanent: bool,
) -> Command {
    let Ok(Some(row)) = load_message(conn, message_id) else {
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: Some(("Message or account is no longer available.".into(), true)),
            intent: json!({ "kind": "remove" }),
            source: None,
            stop_batch: true,
        };
    };
    let Ok(Some(transport)) = account_exists(conn, &row.account_id) else {
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: Some(("Message or account is no longer available.".into(), true)),
            intent: json!({ "kind": "remove" }),
            source: None,
            stop_batch: true,
        };
    };
    let is_gmail = transport == "gmail_api";
    if permanent && is_gmail {
        permanent = false;
        well = Some("deleteditems");
    }
    if permanent {
        let in_trash =
            folder_by_path(conn, &row.account_id, &row.folder_path).is_some_and(|(_, wk)| {
                matches!(wk.to_ascii_lowercase().as_str(), "deleteditems" | "trash")
            });
        if !in_trash {
            return Command {
                message_id: message_id.to_string(),
                op_id: None,
                error: Some((
                    "This message is no longer in Trash. Refresh before deleting permanently."
                        .into(),
                    false,
                )),
                intent: json!({ "kind": "remove" }),
                source: None,
                stop_batch: true,
            };
        }
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: None,
            intent: json!({
                "kind": "remove",
                "permanent": true,
                "destPath": row.folder_path,
            }),
            source: None,
            stop_batch: true,
        };
    }
    let folder = if let Some(tp) = target_path {
        folder_by_path(conn, &row.account_id, tp)
    } else if let Some(wk) = well {
        folder_by_well_known(conn, &row.account_id, wk).or_else(|| {
            if wk == "archive" && is_gmail {
                folder_by_well_known(conn, &row.account_id, "all")
            } else {
                None
            }
        })
    } else {
        None
    };
    let Some((dest_path, dest_well)) = folder else {
        return Command {
            message_id: message_id.to_string(),
            op_id: None,
            error: Some(("That folder is not on this account.".into(), false)),
            intent: json!({ "kind": "remove" }),
            source: None,
            stop_batch: true,
        };
    };
    Command {
        message_id: message_id.to_string(),
        op_id: None,
        error: None,
        intent: json!({
            "kind": "remove",
            "permanent": false,
            "destPath": dest_path,
            "destWell": dest_well,
            "well": well,
        }),
        source: None,
        stop_batch: true,
    }
}

fn undo_commands(conn: &Connection, op_ids: &[String]) -> Vec<Command> {
    let mut commands = Vec::new();
    for op_id in op_ids {
        let payload_raw: Option<String> = conn
            .query_row("SELECT payload_json FROM ops WHERE id = ?1", [op_id], |r| {
                r.get(0)
            })
            .ok();
        let saved: Value = payload_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let moves = saved.get("moves").and_then(Value::as_array);
        if moves.is_none_or(|m| m.is_empty()) {
            commands.push(Command {
                message_id: String::new(),
                op_id: Some(op_id.clone()),
                error: Some(("This Undo is no longer available.".into(), false)),
                intent: json!({ "kind": "undo" }),
                source: None,
                stop_batch: false,
            });
            continue;
        }
        for snap in moves.unwrap() {
            let id = snap.get("id").and_then(Value::as_str).unwrap_or("");
            let acc = snap.get("accountId").and_then(Value::as_str).unwrap_or("");
            let dest = &snap["destination"];
            let d_path = dest.get("folderPath").and_then(Value::as_str).unwrap_or("");
            let d_uid = dest.get("uid").and_then(Value::as_i64).unwrap_or(-1);
            let d_uv = dest
                .get("uidValidity")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let row = load_message(conn, id).ok().flatten();
            let valid = row.as_ref().is_some_and(|r| {
                r.account_id == acc
                    && r.folder_path == d_path
                    && r.uid == d_uid
                    && r.uid_validity == d_uv
            });
            if !valid {
                commands.push(Command {
                    message_id: id.to_string(),
                    op_id: Some(op_id.clone()),
                    error: Some((
                        "Message changed since this operation. Refresh before acting again.".into(),
                        false,
                    )),
                    intent: json!({ "kind": "undo" }),
                    source: None,
                    stop_batch: false,
                });
                continue;
            }
            commands.push(Command {
                message_id: id.to_string(),
                op_id: Some(op_id.clone()),
                error: None,
                intent: json!({
                    "kind": "undo",
                    "opId": op_id,
                    "restore": {
                        "folderPath": snap["folderPath"],
                        "uid": snap["uid"],
                        "uidValidity": snap["uidValidity"],
                        "isDraft": snap["isDraft"].as_i64().unwrap_or(0),
                    },
                    "providerUndo": snap.get("providerUndo").cloned().unwrap_or(Value::Null),
                }),
                source: Some(dest.clone()),
                stop_batch: false,
            });
        }
    }
    commands
}

fn can_restore_read(conn: &Connection, msg: &MessageRow, generation: i64) -> bool {
    let actions = load_actions_for_message(conn, &msg.id);
    let Some(latest_read) = actions
        .into_iter()
        .find(|a| a.intent.get("kind").and_then(Value::as_str) == Some("read"))
    else {
        return false;
    };
    latest_read.generation == generation
        && latest_read.account_id == msg.account_id
        && (matches!(latest_read.phase.as_str(), "accepted" | "publishing")
            || latest_read.receipt.as_deref() == Some("completed"))
        && changes_unread_to_read(&latest_read.prior, &latest_read.intent)
}

fn try_remember_move_op(
    conn: &Connection,
    msg: &MessageRow,
    source: &Value,
    prior: &Value,
    dest_path: &str,
    dest_uv: i64,
) -> rusqlite::Result<String> {
    try_remember_move_op_with_dest(conn, msg, source, prior, dest_path, 0, dest_uv)
}

fn remember_move_op_with_dest(
    conn: &Connection,
    msg: &MessageRow,
    source: &Value,
    prior: &Value,
    dest_path: &str,
    dest_uid: i64,
    dest_uv: i64,
) -> Option<String> {
    try_remember_move_op_with_dest(conn, msg, source, prior, dest_path, dest_uid, dest_uv).ok()
}

fn try_remember_move_op_with_dest(
    conn: &Connection,
    msg: &MessageRow,
    source: &Value,
    prior: &Value,
    dest_path: &str,
    dest_uid: i64,
    dest_uv: i64,
) -> rusqlite::Result<String> {
    let op_id = next_id("op");
    let payload = json!({
        "moves": [{
            "id": msg.id,
            "accountId": msg.account_id,
            "folderPath": source["folderPath"],
            "uid": source["uid"],
            "uidValidity": source["uidValidity"],
            "isDraft": if prior["isDraft"].as_i64().unwrap_or(0) != 0 { 1 } else { 0 },
            "destination": {
                "folderPath": dest_path,
                "uid": dest_uid,
                "uidValidity": dest_uv,
            }
        }]
    });
    conn.execute(
        "INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?1, ?2)",
        params![op_id, payload.to_string()],
    )?;
    Ok(op_id)
}

fn find_open_action_in_family(actions: Vec<ActionRow>, kind: &str) -> Option<ActionRow> {
    let target_family = intent_family(kind);
    actions.into_iter().find(|a| {
        matches!(a.phase.as_str(), "accepted" | "publishing")
            && a.intent
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| intent_family(k) == target_family)
    })
}

fn accept_all(
    profile_dir: &Path,
    ro_conn: &Connection,
    commands: Vec<Command>,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let batch_id = next_id("batch");
    let mut pending = Vec::new();
    let mut outcomes = Vec::new();
    let mut stopped = false;
    let mut gmail_seen = HashSet::new();
    let mut rw_conn: Option<Connection> = None;
    let mut started_tx = false;

    let run_commands = || -> Result<(), StateError> {
        for cmd in commands {
            let conn = rw_conn.as_ref().unwrap_or(ro_conn);
            if let Ok(Some(row)) = load_message(conn, &cmd.message_id) {
                let kind = cmd.intent.get("kind").and_then(Value::as_str).unwrap_or("");
                if cmd.error.is_none()
                    && matches!(kind, "remove" | "undo")
                    && account_exists(conn, &row.account_id)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some("gmail_api")
                {
                    let ident = if !row.gmail_id.is_empty() {
                        format!("id:{}", row.gmail_id)
                    } else if row.uid > 0 && !row.rfc_message_id.is_empty() {
                        format!("rfc:{}", row.rfc_message_id)
                    } else {
                        String::new()
                    };
                    if !ident.is_empty()
                        && !gmail_seen.insert((row.account_id.clone(), kind.to_string(), ident))
                    {
                        continue;
                    }
                }
            }

            if stopped {
                outcomes.push(json!({
                    "id": if cmd.message_id.is_empty() { cmd.op_id.unwrap_or_default() } else { cmd.message_id },
                    "status": "not_attempted",
                    "kind": cmd.intent.get("kind").and_then(Value::as_str).unwrap_or(""),
                }));
                continue;
            }
            if let Some((err_msg, _)) = cmd.error {
                if cmd.stop_batch {
                    stopped = true;
                }
                outcomes.push(json!({
                    "id": if cmd.message_id.is_empty() { cmd.op_id.unwrap_or_default() } else { cmd.message_id },
                    "status": "failed",
                    "error": err_msg,
                    "kind": cmd.intent.get("kind").and_then(Value::as_str).unwrap_or(""),
                }));
                continue;
            }
            let kind = cmd.intent.get("kind").and_then(Value::as_str).unwrap_or("");
            let row = load_message(conn, &cmd.message_id).ok().flatten();
            if row.is_none() && kind != "undo" {
                if cmd.stop_batch {
                    stopped = true;
                }
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "status": "failed",
                    "error": "Message or account is no longer available.",
                    "kind": kind,
                }));
                continue;
            }
            if let Err(err_msg) = assert_identity_ready(conn, &cmd.message_id) {
                if cmd.stop_batch {
                    stopped = true;
                }
                let proj = display_of(row.as_ref());
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "status": "failed",
                    "kind": kind,
                    "error": err_msg,
                    "projection": proj,
                    "generation": max_action_generation(conn, &cmd.message_id),
                }));
                continue;
            }

            let current = row.unwrap();
            let transport = account_exists(conn, &current.account_id).ok().flatten();
            let pre_source = cmd.source.clone().unwrap_or_else(|| source_of(&current));
            let pre_source_uid = pre_source.get("uid").and_then(Value::as_i64).unwrap_or(0);
            let restore_uid = cmd
                .intent
                .get("restore")
                .and_then(|r| r.get("uid"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if kind == "undo" && transport.is_some() && pre_source_uid <= 0 && restore_uid > 0 {
                if cmd.stop_batch {
                    stopped = true;
                }
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "status": "failed",
                    "kind": kind,
                    "error": "Message UID in the destination folder is unknown. Refresh before undoing.",
                    "projection": display_of(Some(&current)),
                    "generation": max_action_generation(conn, &cmd.message_id),
                }));
                continue;
            }
            let gmail_archive = transport.as_deref() == Some("gmail_api")
                && kind == "remove"
                && matches!(
                    cmd.intent.get("well").and_then(Value::as_str),
                    Some("archive")
                );
            let actions = load_actions_for_message(conn, &cmd.message_id);
            let open = find_open_action_in_family(actions, kind);

            let mut just_opened_rw = false;
            if rw_conn.is_none() {
                match open_rw_mail_db(profile_dir) {
                    Ok(opened) => {
                        if opened.is_autocommit() {
                            opened.execute_batch("BEGIN IMMEDIATE").map_err(|_| {
                                StateError::new(
                                    "mail_db",
                                    "Could not start mailbox state transaction.",
                                )
                            })?;
                            started_tx = true;
                        }
                        rw_conn = Some(opened);
                        just_opened_rw = true;
                    }
                    Err(err) => {
                        stopped = true;
                        outcomes.push(json!({
                            "id": cmd.message_id,
                            "status": "failed",
                            "error": err.message,
                            "kind": kind,
                        }));
                        continue;
                    }
                }
            }
            let conn = rw_conn.as_ref().expect("rw_conn opened");
            let (current, transport, gmail_archive, open) = if just_opened_rw {
                let Some(fresh_row) = load_message(conn, &cmd.message_id).ok().flatten() else {
                    if cmd.stop_batch {
                        stopped = true;
                    }
                    outcomes.push(json!({
                        "id": cmd.message_id,
                        "status": "failed",
                        "error": "Message or account is no longer available.",
                        "kind": kind,
                    }));
                    continue;
                };
                if let Err(err_msg) = assert_identity_ready(conn, &cmd.message_id) {
                    if cmd.stop_batch {
                        stopped = true;
                    }
                    outcomes.push(json!({
                        "id": cmd.message_id,
                        "status": "failed",
                        "kind": kind,
                        "error": err_msg,
                        "projection": display_of(Some(&fresh_row)),
                        "generation": max_action_generation(conn, &cmd.message_id),
                    }));
                    continue;
                }
                let fresh_transport = account_exists(conn, &fresh_row.account_id).ok().flatten();
                let fresh_gmail_archive = fresh_transport.as_deref() == Some("gmail_api")
                    && kind == "remove"
                    && matches!(
                        cmd.intent.get("well").and_then(Value::as_str),
                        Some("archive")
                    );
                let fresh_open =
                    find_open_action_in_family(load_actions_for_message(conn, &cmd.message_id), kind);
                (fresh_row, fresh_transport, fresh_gmail_archive, fresh_open)
            } else {
                (current, transport, gmail_archive, open)
            };

            if let Some(open_row) = open {
                if open_row.phase == "accepted"
                    && open_row.intent.get("kind").and_then(Value::as_str) == Some(kind)
                {
                    let new_gen = max_action_generation(conn, &cmd.message_id) + 1;
                    conn.execute(
                        "UPDATE mail_actions SET generation = ?1, intent_json = ?2 WHERE id = ?3",
                        params![new_gen, cmd.intent.to_string(), open_row.id],
                    )
                    .map_err(|_| StateError::new("mail_db", "Could not update mail action."))?;
                    if intent_matches_prior(&open_row.prior, &cmd.intent) && !gmail_archive {
                        let restored = ActionRow {
                            intent: cmd.intent.clone(),
                            generation: new_gen,
                            ..open_row
                        };
                        try_write_prior(conn, &restored)
                            .map_err(|_| StateError::new("mail_db", "Could not restore mail state."))?;
                        conn.execute(
                            "UPDATE mail_actions SET phase = 'closed', receipt = 'completed' WHERE id = ?1",
                            [restored.id.clone()],
                        )
                        .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
                        let fresh_row = load_message(conn, &cmd.message_id).ok().flatten();
                        outcomes.push(json!({
                            "id": cmd.message_id,
                            "actionId": restored.id,
                            "generation": new_gen,
                            "status": "completed",
                            "kind": kind,
                            "projection": display_of(fresh_row.as_ref()),
                        }));
                        continue;
                    }
                    try_project_intent(conn, &cmd.message_id, &cmd.intent)
                        .map_err(|_| StateError::new("mail_db", "Could not update mail state."))?;
                    let fresh_row = load_message(conn, &cmd.message_id).ok().flatten();
                    pending.push(json!({
                        "id": cmd.message_id,
                        "actionId": open_row.id,
                        "generation": new_gen,
                        "readUndoable": changes_unread_to_read(&open_row.prior, &cmd.intent),
                        "projection": display_of(fresh_row.as_ref()),
                    }));
                    continue;
                }
            }

            let mut prior = prior_of(&current);
            if transport.as_deref() == Some("gmail_api") {
                if let Some(labels_snap) =
                    load_gmail_labels_snapshot(conn, &current.account_id, &current.gmail_id)
                {
                    prior["gmailLabels"] = labels_snap;
                }
            }
            let source = cmd.source.clone().unwrap_or_else(|| source_of(&current));
            let generation = max_action_generation(conn, &cmd.message_id) + 1;
            let act_id = next_id("act");
            let created_at = next_clock();
            let source_uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
            let has_account = transport.is_some();

            let settle_local =
                !has_account || (source_uid == 0 && (kind != "undo" || restore_uid == 0));
            let is_permanent_remove =
                kind == "remove" && cmd.intent.get("permanent").and_then(Value::as_bool) == Some(true);
            let prior_row_json = if is_permanent_remove && !settle_local {
                snapshot_message_row(conn, &cmd.message_id).map(|v| v.to_string())
            } else {
                None
            };
            if kind != "undo" || settle_local {
                try_project_intent(conn, &cmd.message_id, &cmd.intent)
                    .map_err(|_| StateError::new("mail_db", "Could not update mail state."))?;
            }

            let mut undo_op_id: Option<String> = None;
            if settle_local {
                if kind == "undo" {
                    if let Some(op_id) = cmd.intent.get("opId").and_then(Value::as_str) {
                        conn.execute(
                            "INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?1, '{\"moves\":[]}')",
                            [op_id],
                        )
                        .map_err(|_| StateError::new("mail_db", "Could not record undo operation."))?;
                    }
                } else if kind == "remove"
                    && cmd.intent.get("permanent").and_then(Value::as_bool) != Some(true)
                {
                    let dest_path = cmd
                        .intent
                        .get("destPath")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let src_path = source
                        .get("folderPath")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let same_gmail = transport.as_deref() == Some("gmail_api") && src_path == dest_path;
                    if !same_gmail {
                        undo_op_id = Some(
                            try_remember_move_op(
                                conn,
                                &current,
                                &source,
                                &prior,
                                dest_path,
                                source
                                    .get("uidValidity")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0),
                            )
                            .map_err(|_| StateError::new("mail_db", "Could not record undo operation."))?,
                        );
                    }
                }
            }

            let phase = if settle_local { "closed" } else { "accepted" };
            let receipt = if settle_local {
                Some("completed")
            } else {
                None
            };
            conn.execute(
                "INSERT INTO mail_actions (id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt, error, undo_op_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?13)",
                params![
                    act_id,
                    batch_id,
                    cmd.message_id,
                    current.account_id,
                    generation,
                    cmd.intent.to_string(),
                    prior.to_string(),
                    prior_row_json,
                    source.to_string(),
                    phase,
                    receipt,
                    undo_op_id,
                    created_at,
                ],
            )
            .map_err(|_| StateError::new("mail_db", "Could not record mail action."))?;

            let fresh_row = load_message(conn, &cmd.message_id).ok().flatten();
            if settle_local {
                outcomes.push(json!({
                    "id": cmd.message_id,
                    "actionId": act_id,
                    "generation": generation,
                    "status": "completed",
                    "kind": kind,
                    "readUndoable": if kind == "read" { Value::Bool(changes_unread_to_read(&prior, &cmd.intent)) } else { Value::Null },
                    "opId": undo_op_id,
                    "projection": display_of(fresh_row.as_ref()),
                }));
            } else {
                let mut p = json!({
                    "id": cmd.message_id,
                    "actionId": act_id,
                    "generation": generation,
                    "projection": display_of(fresh_row.as_ref()),
                });
                if changes_unread_to_read(&prior, &cmd.intent) {
                    p["readUndoable"] = json!(true);
                }
                pending.push(p);
            }
            if cmd.stop_batch && outcomes.last().is_some_and(|o| o["status"] == "failed") {
                stopped = true;
            }
        }
        Ok(())
    };

    let res = run_commands();
    if let Some(conn) = rw_conn.as_ref() {
        match res {
            Ok(()) => {
                if started_tx && !conn.is_autocommit() && conn.execute_batch("COMMIT").is_err() {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(StateError::new(
                        "mail_db",
                        "Could not commit mailbox state changes.",
                    ));
                }
            }
            Err(err) => {
                if started_tx && !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(err);
            }
        }
    } else {
        res?;
    }

    let op_ids: Vec<String> = outcomes
        .iter()
        .filter(|o| o["status"] == "completed")
        .filter_map(|o| o["opId"].as_str().map(String::from))
        .collect();
    if !pending.is_empty() || !outcomes.is_empty() {
        emit("mail:accountsUpdated", json!({ "source": "local" }));
    }
    if !outcomes.is_empty() {
        emit(
            "mail:actionsSettled",
            json!({ "outcomes": outcomes, "opIds": op_ids }),
        );
    }
    Ok(json!({
        "pending": pending,
        "outcomes": outcomes,
        "opIds": op_ids,
    }))
}

pub fn handle_action(
    profile_dir: &Path,
    channel: &str,
    payload: &Value,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let conn = open_ro_mail_db(profile_dir)?;
    let single = !channel.ends_with("Batch") && !channel.starts_with("mail:thread");
    let _ = single;

    match channel {
        "mail:snoozeThread" => handle_snooze(profile_dir, payload, emit),
        "mail:unsnoozeThread" => handle_unsnooze(profile_dir, payload, emit),
        "mail:markRead" | "mail:markReadBatch" => {
            if channel == "mail:markReadBatch"
                && payload.get("restoreRead").and_then(Value::as_bool) == Some(true)
            {
                let items = payload
                    .get("items")
                    .and_then(Value::as_array)
                    .ok_or_else(|| StateError::new("invalid", "Missing messages to restore."))?;
                let mut commands = Vec::new();
                for item in items {
                    let Some(id) = item
                        .get("emailId")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let Ok(Some(row)) = load_message(&conn, id) else {
                        continue;
                    };
                    if let Some(acc_val) = item
                        .get("accountId")
                        .filter(|v| !v.is_null())
                        .or_else(|| payload.get("accountId").filter(|v| !v.is_null()))
                    {
                        if acc_val.as_str() != Some(row.account_id.as_str()) {
                            continue;
                        }
                    }
                    let Some(gen) = item.get("generation").and_then(Value::as_i64) else {
                        continue;
                    };
                    if !can_restore_read(&conn, &row, gen) {
                        continue;
                    }
                    commands.push(Command {
                        message_id: id.to_string(),
                        op_id: None,
                        error: None,
                        intent: json!({ "kind": "read", "unread": 1 }),
                        source: None,
                        stop_batch: true,
                    });
                }
                return accept_all(profile_dir, &conn, commands, emit);
            }
            if channel == "mail:markRead" {
                let Some(id) = payload
                    .get("emailId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                };
                if payload.get("isRead").and_then(Value::as_bool).is_none() {
                    return Err(StateError::new(
                        "flags",
                        "Read state needs a true or false value.",
                    ));
                }
                if load_message(&conn, id)?.is_none() {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                }
            }
            let is_read = if channel == "mail:markRead" {
                payload["isRead"].as_bool().unwrap()
            } else {
                payload
                    .get("isRead")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            };
            verify_payload_account_targets(&conn, channel, payload)?;
            let ids = ids_from(&conn, channel, payload);
            if ids.is_empty() {
                return Err(StateError::new("invalid", "Select at least one message."));
            }
            let unread = if is_read { 0 } else { 1 };
            let commands = ids
                .into_iter()
                .map(|message_id| Command {
                    message_id,
                    op_id: None,
                    error: None,
                    intent: json!({ "kind": "read", "unread": unread }),
                    source: None,
                    stop_batch: true,
                })
                .collect();
            accept_all(profile_dir, &conn, commands, emit)
        }
        "mail:toggleStar" | "mail:toggleStarBatch" => {
            if channel == "mail:toggleStar" {
                let Some(id) = payload
                    .get("emailId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                };
                if load_message(&conn, id)?.is_none() {
                    return Err(StateError::new(
                        "email-gone",
                        "That message is no longer in the mailbox.",
                    ));
                }
            }
            let starred = payload
                .get("isStarred")
                .and_then(Value::as_bool)
                .ok_or_else(|| StateError::new("flags", "Star needs a true or false value."))?;
            verify_payload_account_targets(&conn, channel, payload)?;
            let ids = ids_from(&conn, channel, payload);
            if ids.is_empty() {
                return Err(StateError::new("invalid", "Select at least one message."));
            }
            let commands = ids
                .into_iter()
                .map(|message_id| Command {
                    message_id,
                    op_id: None,
                    error: None,
                    intent: json!({ "kind": "star", "starred": if starred { 1 } else { 0 } }),
                    source: None,
                    stop_batch: true,
                })
                .collect();
            let mut data = accept_all(profile_dir, &conn, commands, emit)?;
            if channel == "mail:toggleStar" {
                data["isStarred"] = json!(starred);
            }
            Ok(data)
        }
        "mail:undoRemoval" => {
            let op_ids: Vec<String> = payload
                .get("opIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if op_ids.is_empty() {
                return Err(StateError::new("invalid", "No operation to undo."));
            }
            let commands = undo_commands(&conn, &op_ids);
            accept_all(profile_dir, &conn, commands, emit)
        }
        "mail:archive" | "mail:archiveBatch" | "mail:threadArchive" | "mail:delete"
        | "mail:deleteBatch" | "mail:threadTrash" | "mail:moveToFolder" => {
            let is_move_batch = is_move_to_folder_batch(channel, payload);
            if matches!(
                channel,
                "mail:archive" | "mail:delete" | "mail:moveToFolder"
            ) && !is_move_batch
                && payload
                    .get("emailId")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                return Err(StateError::new(
                    "email-gone",
                    "That message is no longer in the mailbox.",
                ));
            }
            if matches!(channel, "mail:threadArchive" | "mail:threadTrash")
                && (payload
                    .get("accountId")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                    || payload
                        .get("threadId")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty))
            {
                return Err(StateError::new("invalid", "Missing thread."));
            }
            let target_well_raw = payload
                .get("targetWellKnown")
                .or_else(|| payload.get("wellKnown"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let wants_junk_well = matches!(
                target_well_raw.to_ascii_lowercase().as_str(),
                "junkemail" | "spam" | "junk"
            );
            if channel == "mail:moveToFolder" {
                let target = payload
                    .get("targetFolderId")
                    .or_else(|| payload.get("destination"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if matches!(
                    target,
                    crate::virtual_folders::STARRED_ID
                        | crate::virtual_folders::UNREAD_ID
                        | "__morrow_all__"
                        | "__morrow_attention__"
                        | "__morrow_snoozed__"
                        | "__morrow_recent__"
                ) || target.starts_with("__morrow_")
                {
                    return Err(StateError::new(
                        "move",
                        "Choose a real folder. Filtered views cannot receive moved messages.",
                    ));
                }
                if target.is_empty() && !wants_junk_well {
                    return Err(StateError::new("move", "Choose a folder."));
                }
            }

            verify_payload_account_targets(&conn, channel, payload)?;

            let ids = ids_from(&conn, channel, payload);
            if ids.is_empty() {
                return Err(StateError::new("invalid", "Select at least one message."));
            }
            if payload.get("moveToTrashOnly").and_then(Value::as_bool) == Some(true) {
                if !matches!(
                    channel,
                    "mail:delete" | "mail:threadTrash" | "mail:deleteBatch"
                ) {
                    return Err(StateError::new(
                        "invalid",
                        "Choose the Move to Trash action.",
                    ));
                }
                for id in &ids {
                    if let Some(row) = load_message(&conn, id)? {
                        if is_trash_folder(&conn, &row.account_id, &row.folder_path) {
                            return Err(StateError::new(
                                "already-trash",
                                "A selected message is already in Trash. Refresh and use Move to folder to restore it. No message was deleted.",
                            ));
                        }
                    }
                }
            }

            let folder_well = payload
                .get("folderWellKnownName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let permanent = channel == "mail:deleteBatch"
                && payload.get("moveToTrashOnly").and_then(Value::as_bool) != Some(true)
                && matches!(folder_well, "deleteditems" | "trash");
            let (well, target_path) = if channel == "mail:moveToFolder" {
                let raw_target = payload
                    .get("targetFolderId")
                    .or_else(|| payload.get("destination"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if raw_target.is_none() && wants_junk_well {
                    (Some("junkemail"), None)
                } else {
                    (None, raw_target)
                }
            } else if !permanent {
                let wk = if matches!(
                    channel,
                    "mail:delete" | "mail:threadTrash" | "mail:deleteBatch"
                ) {
                    "deleteditems"
                } else {
                    "archive"
                };
                (Some(wk), None)
            } else {
                (None, None)
            };

            if channel == "mail:moveToFolder" {
                let is_junk_alias = wants_junk_well
                    || target_path.is_some_and(|tp| {
                        tp.eq_ignore_ascii_case("Junk")
                            || tp.eq_ignore_ascii_case("Spam")
                            || tp.eq_ignore_ascii_case("Junk Email")
                            || tp.eq_ignore_ascii_case("Junk E-mail")
                            || tp.eq_ignore_ascii_case("Bulk Mail")
                    });
                if is_junk_alias {
                    for id in &ids {
                        if let Some(row) = load_message(&conn, id)? {
                            let is_imap = account_exists(&conn, &row.account_id)?.as_deref()
                                != Some("gmail_api");
                            let has_target = target_path
                                .and_then(|tp| folder_by_path(&conn, &row.account_id, tp))
                                .is_some();
                            let has_junk =
                                folder_by_well_known(&conn, &row.account_id, "junkemail").is_some();
                            if is_imap && !has_target && !has_junk {
                                return Err(StateError::new(
                                    "no_junk_folder",
                                    "This IMAP server has no Spam or Junk folder. Create a “Junk” folder in Folders & labels first, or use Move to trash.",
                                ));
                            }
                        }
                    }
                }
            }

            let commands = ids
                .into_iter()
                .map(|id| build_remove_command(&conn, &id, well, target_path, permanent))
                .collect();
            accept_all(profile_dir, &conn, commands, emit)
        }
        _ => Err(StateError::new("unsupported", "Unsupported channel.")),
    }
}

fn handle_snooze(
    profile_dir: &Path,
    payload: &Value,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let raw_until = payload
        .get("snoozedUntil")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = now_millis();
    let Some(when) = parse_iso8601_millis(raw_until) else {
        return Err(StateError::new(
            "snoozed_until_in_past",
            "Pick a time in the future.",
        ));
    };
    if when <= now + 1000 {
        return Err(StateError::new(
            "snoozed_until_in_past",
            "Pick a time in the future.",
        ));
    }
    if when - now > SNOOZE_MAX_MS {
        return Err(StateError::new(
            "snoozed_until_too_far",
            "Snooze stays within a year.",
        ));
    }
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    let iso = format_iso8601_millis(when);
    let conn = open_rw_mail_db(profile_dir)?;
    conn.execute(
        "INSERT OR REPLACE INTO snooze (account_id, thread_id, until_iso) VALUES (?1, ?2, ?3)",
        params![account_id, thread_id, iso],
    )
    .map_err(|_| StateError::new("mail_db", "Snooze update failed."))?;
    emit("mail:accountsUpdated", json!({ "source": "local" }));
    Ok(json!({ "snoozedUntil": iso }))
}

fn handle_unsnooze(
    profile_dir: &Path,
    payload: &Value,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StateError::new("invalid", "Missing thread."))?;
    let conn = open_rw_mail_db(profile_dir)?;
    let _ = conn.execute(
        "DELETE FROM snooze WHERE account_id = ?1 AND thread_id = ?2",
        params![account_id, thread_id],
    );
    emit("mail:accountsUpdated", json!({ "source": "local" }));
    Ok(Value::Bool(true))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y.checked_sub(i64::from(m <= 2))?;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m as u32, d as u32)
}

fn parse_iso8601_millis(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if !s.is_ascii() {
        return None;
    }
    let (date_part, rest) = s.split_once('T')?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some()
        || !(0..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }

    let (time_part, offset_ms): (&str, i64) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0)
    } else {
        let idx = rest.rfind(['+', '-'])?;
        let (t, off) = rest.split_at(idx);
        let sign: i64 = if off.starts_with('+') { 1 } else { -1 };
        let (oh, om) = off[1..].split_once(':')?;
        let h: i64 = oh.parse().ok()?;
        let m: i64 = om.parse().ok()?;
        if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
            return None;
        }
        (t, sign * (h * 3600 + m * 60) * 1000)
    };

    let (hms, ms_str) = time_part.split_once('.').unwrap_or((time_part, "0"));
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if t.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    if !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms_padded = format!("{:0<3}", ms_str.get(..ms_str.len().min(3))?);
    let ms: i64 = ms_padded.parse().ok()?;

    let days = days_from_civil(year, month, day)?;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec)?;
    secs.checked_mul(1000)?
        .checked_add(ms)?
        .checked_sub(offset_ms)
}

pub fn format_iso8601_millis(epoch_ms: i64) -> String {
    let total_secs = epoch_ms.div_euclid(1000);
    let ms = epoch_ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let rem = total_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let h = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{sec:02}.{ms:03}Z")
}

#[derive(Debug, Clone)]
pub struct AcceptedImapMoveInfo {
    pub action_id: String,
    pub account_id: String,
    pub message_id: String,
    pub kind: String,
    pub src_folder: String,
    pub dest_folder: String,
    pub uid: i64,
    pub uid_validity: i64,
}

#[derive(Debug, Clone)]
pub enum ImapMoveSettlementKind {
    Completed { new_uid: i64, new_uid_validity: i64 },
    Failed { error: String },
    Unknown { error: String },
}

#[derive(Debug, Clone)]
pub struct PendingMailAction {
    pub action_id: String,
    pub account_id: String,
    pub mail_transport: String,
    pub message_id: String,
    pub generation: i64,
    pub kind: String,
    pub unread: Option<i64>,
    pub starred: Option<i64>,
    pub permanent: bool,
    pub well: Option<String>,
    pub dest_well: Option<String>,
    pub src_folder: String,
    pub dest_folder: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: String,
    pub src_label_id: String,
    pub dest_label_id: String,
    pub src_well: String,
}

#[derive(Debug, Clone)]
pub enum ClaimActionOutcome {
    NotFound,
    NotAccepted,
    Superseded(Value),
    Claimed(Box<PendingMailAction>),
}

#[derive(Debug, Clone)]
pub enum MailActionSettlementKind {
    Completed {
        new_uid: Option<i64>,
        new_uid_validity: Option<i64>,
        gmail_labels: Option<Vec<String>>,
    },
    Failed {
        error: String,
    },
    Unknown {
        error: String,
    },
    Superseded,
}

fn intent_family(kind: &str) -> &str {
    match kind {
        "remove" | "undo" => "move",
        other => other,
    }
}

fn gmail_label_for_folder(conn: &Connection, account_id: &str, path: &str) -> (String, String) {
    if path.is_empty() {
        return (String::new(), String::new());
    }
    let has_provider_id = column_exists(conn, "folders", "provider_id");
    let sql = if has_provider_id {
        "SELECT COALESCE(NULLIF(TRIM(provider_id), ''), ''), COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND path = ?2"
    } else {
        "SELECT '', COALESCE(well_known, '') FROM folders WHERE account_id = ?1 AND path = ?2"
    };
    let (pid, wk) = conn
        .query_row(sql, params![account_id, path], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap_or_else(|_| (String::new(), String::new()));
    let label = if !pid.is_empty() {
        pid
    } else {
        match wk.trim().to_ascii_lowercase().as_str() {
            "inbox" => "INBOX".to_owned(),
            "sentitems" | "sent" => "SENT".to_owned(),
            "drafts" => "DRAFT".to_owned(),
            "deleteditems" | "trash" => "TRASH".to_owned(),
            "junkemail" | "spam" | "junk" => "SPAM".to_owned(),
            "all" => "__gmail_all__".to_owned(),
            _ => path.to_owned(),
        }
    };
    (label, wk.to_ascii_lowercase())
}

fn has_newer_pending_in_family(
    conn: &Connection,
    message_id: &str,
    generation: i64,
    kind: &str,
) -> bool {
    let target_family = intent_family(kind);
    let Ok(mut stmt) = conn.prepare(
        "SELECT intent_json FROM mail_actions
         WHERE message_id = ?1 AND generation > ?2 AND phase IN ('accepted', 'publishing')",
    ) else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![message_id, generation], |r| r.get::<_, String>(0))
    else {
        return false;
    };
    for raw in rows.flatten() {
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let row_kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");
        if intent_family(row_kind) == target_family {
            return true;
        }
    }
    false
}

fn update_gmail_messages_labels(
    conn: &Connection,
    account_id: &str,
    gmail_id: &str,
    labels: &[String],
) {
    if gmail_id.is_empty() || !table_exists(conn, "gmail_messages") {
        return;
    }
    let Ok(labels_json) = serde_json::to_string(labels) else {
        return;
    };
    let updated = conn
        .execute(
            "UPDATE gmail_messages SET labels_json = ?3 WHERE account_id = ?1 AND provider_id = ?2",
            params![account_id, gmail_id, labels_json],
        )
        .unwrap_or(0);
    if updated == 0 {
        if column_exists(conn, "gmail_messages", "local_uid") {
            let next_uid: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(local_uid), 0) + 1 FROM gmail_messages WHERE account_id = ?1",
                    [account_id],
                    |r| r.get(0),
                )
                .unwrap_or(1);
            let _ = conn.execute(
                "INSERT INTO gmail_messages (account_id, provider_id, local_uid, labels_json) VALUES (?1, ?2, ?3, ?4)",
                params![account_id, gmail_id, next_uid, labels_json],
            );
        } else {
            let _ = conn.execute(
                "INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES (?1, ?2, ?3)",
                params![account_id, gmail_id, labels_json],
            );
        }
    }
}

pub fn list_pending_action_ids_for_account(
    profile_dir: &Path,
    account_id: &str,
) -> Result<Vec<String>, StateError> {
    let conn = open_ro_mail_db(profile_dir)?;
    if !table_exists(&conn, "mail_actions") {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare(
            "SELECT id FROM mail_actions
             WHERE account_id = ?1 AND phase = 'accepted'
             ORDER BY created_at ASC, generation ASC",
        )
        .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?;
    let ids = stmt
        .query_map([account_id], |r| r.get::<_, String>(0))
        .map_err(|_| StateError::new("mail_db", "Could not query pending mail actions."))?
        .filter_map(Result::ok)
        .collect();
    Ok(ids)
}

pub fn claim_pending_action(
    profile_dir: &Path,
    action_id: &str,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<ClaimActionOutcome, StateError> {
    let conn = open_rw_mail_db(profile_dir)?;
    if !table_exists(&conn, "mail_actions") {
        return Ok(ClaimActionOutcome::NotFound);
    }
    let row = conn
        .query_row(
            "SELECT message_id, account_id, generation, intent_json, source_json, phase
             FROM mail_actions WHERE id = ?1",
            [action_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|_| StateError::new("mail_db", "Could not inspect pending mail action."))?;
    let Some((message_id, account_id, generation, intent_raw, source_raw, phase)) = row else {
        return Ok(ClaimActionOutcome::NotFound);
    };
    if phase != "accepted" {
        return Ok(ClaimActionOutcome::NotAccepted);
    }
    let intent: Value = serde_json::from_str(&intent_raw).unwrap_or(Value::Null);
    let source: Value = serde_json::from_str(&source_raw).unwrap_or(Value::Null);
    let kind = intent
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if has_newer_pending_in_family(&conn, &message_id, generation, &kind) {
        conn.execute(
            "UPDATE mail_actions SET phase = 'closed', receipt = 'superseded' WHERE id = ?1 AND phase = 'accepted'",
            [action_id],
        )
        .map_err(|_| StateError::new("mail_db", "Could not supersede stale mail action."))?;
        let fresh_row = load_message(&conn, &message_id).ok().flatten();
        let outcome_val = json!({
            "id": message_id,
            "actionId": action_id,
            "generation": generation,
            "status": "superseded",
            "kind": kind,
            "projection": display_of(fresh_row.as_ref()),
        });
        emit(
            "mail:actionsSettled",
            json!({ "outcomes": [outcome_val.clone()], "opIds": [] }),
        );
        return Ok(ClaimActionOutcome::Superseded(outcome_val));
    }

    let claimed = conn
        .execute(
            "UPDATE mail_actions SET phase = 'publishing' WHERE id = ?1 AND phase = 'accepted'",
            [action_id],
        )
        .map_err(|_| StateError::new("mail_db", "Could not claim pending mail action."))?;
    if claimed == 0 {
        return Ok(ClaimActionOutcome::NotAccepted);
    }

    let mail_transport = account_exists(&conn, &account_id)?.unwrap_or_else(|| "imap".to_owned());
    let msg_row = load_message(&conn, &message_id).ok().flatten();
    let gmail_id = msg_row
        .as_ref()
        .map(|m| m.gmail_id.clone())
        .unwrap_or_default();
    let uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
    let uid_validity = source
        .get("uidValidity")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let src_folder = source
        .get("folderPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let dest_folder = if kind == "undo" {
        intent
            .get("restore")
            .and_then(|r| r.get("folderPath"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        intent
            .get("destPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let (src_label_id, src_well) = gmail_label_for_folder(&conn, &account_id, &src_folder);
    let (dest_label_id, _) = gmail_label_for_folder(&conn, &account_id, &dest_folder);

    Ok(ClaimActionOutcome::Claimed(Box::new(PendingMailAction {
        action_id: action_id.to_owned(),
        account_id,
        mail_transport,
        message_id,
        generation,
        kind,
        unread: intent.get("unread").and_then(Value::as_i64),
        starred: intent.get("starred").and_then(Value::as_i64),
        permanent: intent.get("permanent").and_then(Value::as_bool) == Some(true),
        well: intent
            .get("well")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        dest_well: intent
            .get("destWell")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        src_folder,
        dest_folder,
        uid,
        uid_validity,
        gmail_id,
        src_label_id,
        dest_label_id,
        src_well,
    })))
}

pub fn release_claimed_action(profile_dir: &Path, action_id: &str) -> Result<(), StateError> {
    let conn = open_rw_mail_db(profile_dir)?;
    if !table_exists(&conn, "mail_actions") {
        return Ok(());
    }
    conn.execute(
        "UPDATE mail_actions SET phase = 'accepted' WHERE id = ?1 AND phase = 'publishing'",
        [action_id],
    )
    .map_err(|_| StateError::new("mail_db", "Could not release claimed mail action."))?;
    Ok(())
}

pub fn inspect_post_publish_state(
    profile_dir: &Path,
    action_id: &str,
    message_id: &str,
    generation: i64,
    kind: &str,
) -> Result<(bool, bool), StateError> {
    let conn = open_ro_mail_db(profile_dir)?;
    if !table_exists(&conn, "mail_actions") {
        return Ok((false, false));
    }
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM mail_actions WHERE id = ?1 LIMIT 1",
            [action_id],
            |_| Ok(true),
        )
        .optional()
        .map_err(|_| StateError::new("mail_db", "Could not inspect post-publish mail action."))?
        .unwrap_or(false);
    if !exists {
        return Ok((false, false));
    }
    let newer = has_newer_pending_in_family(&conn, message_id, generation, kind);
    Ok((true, newer))
}

fn resolved_move_uid_uv(
    transport: &str,
    src_folder: &str,
    dest_path: &str,
    fallback_uid: i64,
    fallback_uv: i64,
    new_uid: Option<i64>,
    new_uid_validity: Option<i64>,
) -> (i64, i64) {
    if transport != "gmail_api" && src_folder != dest_path {
        match new_uid {
            Some(u) if u > 0 => (u, new_uid_validity.filter(|&uv| uv > 0).unwrap_or(0)),
            _ => (0, 0),
        }
    } else {
        let final_uid = match new_uid {
            Some(u) if u > 0 => u,
            Some(_) => 0,
            None => fallback_uid,
        };
        let final_uv = match new_uid_validity {
            Some(uv) if uv > 0 => uv,
            _ => fallback_uv,
        };
        (final_uid, final_uv)
    }
}

fn settle_action_on_conn(
    conn: &Connection,
    action: &ActionRow,
    source: &Value,
    outcome: MailActionSettlementKind,
) -> Result<Value, StateError> {
    let kind = action
        .intent
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let src_folder = source
        .get("folderPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let transport = account_exists(conn, &action.account_id)?.unwrap_or_default();

    let settled_outcome = match outcome {
        MailActionSettlementKind::Superseded => {
            conn.execute(
                "UPDATE mail_actions SET phase = 'closed', receipt = 'superseded' WHERE id = ?1 AND phase IN ('accepted', 'publishing')",
                [&action.id],
            )
            .map_err(|_| StateError::new("mail_db", "Could not supersede mail action."))?;
            let fresh_row = load_message(conn, &action.message_id).ok().flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "superseded",
                "kind": kind,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
        MailActionSettlementKind::Completed {
            new_uid,
            new_uid_validity,
            gmail_labels,
        } => {
            let mut undo_op_id: Option<String> = None;
            let mut read_undoable = Value::Null;
            if kind == "read" || kind == "star" {
                let msg_row = load_message(conn, &action.message_id).ok().flatten();
                if let (Some(labels), Some(msg)) = (gmail_labels.as_ref(), msg_row.as_ref()) {
                    update_gmail_messages_labels(conn, &action.account_id, &msg.gmail_id, labels);
                }
                if kind == "read" {
                    read_undoable =
                        Value::Bool(changes_unread_to_read(&action.prior, &action.intent));
                    if let Some(ref msg) = msg_row {
                        try_recompute_folder_counts(
                            conn,
                            &action.account_id,
                            &[msg.folder_path.as_str()],
                        )
                        .map_err(|_| {
                            StateError::new("mail_db", "Could not update folder counts.")
                        })?;
                    }
                }
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed' WHERE id = ?1 AND phase IN ('accepted', 'publishing')",
                    [&action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            } else if kind == "remove"
                && action.intent.get("permanent").and_then(Value::as_bool) == Some(true)
            {
                try_recompute_folder_counts(conn, &action.account_id, &[src_folder.as_str()])
                    .map_err(|_| StateError::new("mail_db", "Could not update folder counts."))?;
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', prior_row_json = NULL WHERE id = ?1 AND phase IN ('accepted', 'publishing')",
                    [&action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            } else if kind == "undo" {
                let restore = &action.intent["restore"];
                let dest_path = restore
                    .get("folderPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let restore_uid = restore.get("uid").and_then(Value::as_i64).unwrap_or(0);
                let restore_uv = restore
                    .get("uidValidity")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let (final_uid, final_uv) = resolved_move_uid_uv(
                    &transport,
                    &src_folder,
                    &dest_path,
                    restore_uid,
                    restore_uv,
                    new_uid,
                    new_uid_validity,
                );
                let is_draft = restore.get("isDraft").and_then(Value::as_i64).unwrap_or(0);
                let prev_msg = load_message(conn, &action.message_id).ok().flatten();
                conn.execute(
                    "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
                    params![dest_path, final_uid, final_uv, is_draft, action.message_id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not restore moved message."))?;
                if let Some(ref msg) = prev_msg {
                    if let Some(ref labels) = gmail_labels {
                        update_gmail_messages_labels(
                            conn,
                            &action.account_id,
                            &msg.gmail_id,
                            labels,
                        );
                    } else {
                        try_sync_gmail_labels_on_move(conn, msg, &src_folder, &dest_path).map_err(
                            |_| StateError::new("mail_db", "Could not update Gmail labels."),
                        )?;
                    }
                }
                if let Some(op_id) = action.intent.get("opId").and_then(Value::as_str) {
                    let _ = conn.execute(
                        "INSERT OR REPLACE INTO ops (id, payload_json) VALUES (?1, '{\"moves\":[]}')",
                        [op_id],
                    );
                }
                try_recompute_folder_counts(
                    conn,
                    &action.account_id,
                    &[src_folder.as_str(), dest_path.as_str()],
                )
                .map_err(|_| StateError::new("mail_db", "Could not update folder counts."))?;
                let dest_well = folder_by_path(conn, &action.account_id, &dest_path)
                    .map(|(_, w)| w)
                    .unwrap_or_default();
                if (dest_well.eq_ignore_ascii_case("inbox")
                    || dest_path.eq_ignore_ascii_case("INBOX"))
                    && final_uid > 0
                    && table_exists(conn, "inbox_rules")
                {
                    let _ = conn.execute(
                        "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2",
                        params![final_uid, action.account_id],
                    );
                }
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', undo_op_id = ?1 WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                    params![undo_op_id, action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            } else {
                let dest_path = action
                    .intent
                    .get("destPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let source_uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
                let source_uv = source
                    .get("uidValidity")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let (final_uid, final_uv) = resolved_move_uid_uv(
                    &transport,
                    &src_folder,
                    &dest_path,
                    source_uid,
                    source_uv,
                    new_uid,
                    new_uid_validity,
                );
                let is_draft =
                    if action.intent.get("destWell").and_then(Value::as_str) == Some("drafts") {
                        1
                    } else {
                        0
                    };
                let prev_msg = load_message(conn, &action.message_id).ok().flatten();
                conn.execute(
                    "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3, is_draft = ?4 WHERE id = ?5",
                    params![dest_path, final_uid, final_uv, is_draft, action.message_id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not update moved message."))?;
                if let Some(ref msg) = prev_msg {
                    if let Some(ref labels) = gmail_labels {
                        update_gmail_messages_labels(
                            conn,
                            &action.account_id,
                            &msg.gmail_id,
                            labels,
                        );
                    }
                }
                if let Some(msg) = load_message(conn, &action.message_id)? {
                    let same_gmail = transport == "gmail_api" && src_folder == dest_path;
                    let missing_remote_move_uid =
                        transport != "gmail_api" && src_folder != dest_path && final_uid <= 0;
                    if !same_gmail && !missing_remote_move_uid {
                        undo_op_id = remember_move_op_with_dest(
                            conn,
                            &msg,
                            source,
                            &action.prior,
                            &dest_path,
                            final_uid,
                            final_uv,
                        );
                    }
                }
                try_recompute_folder_counts(
                    conn,
                    &action.account_id,
                    &[src_folder.as_str(), dest_path.as_str()],
                )
                .map_err(|_| StateError::new("mail_db", "Could not update folder counts."))?;
                let dest_well = folder_by_path(conn, &action.account_id, &dest_path)
                    .map(|(_, w)| w)
                    .unwrap_or_default();
                if (dest_well.eq_ignore_ascii_case("inbox")
                    || dest_path.eq_ignore_ascii_case("INBOX"))
                    && final_uid > 0
                    && table_exists(conn, "inbox_rules")
                {
                    let _ = conn.execute(
                        "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2",
                        params![final_uid, action.account_id],
                    );
                }
                conn.execute(
                    "UPDATE mail_actions SET phase = 'closed', receipt = 'completed', undo_op_id = ?1 WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                    params![undo_op_id, action.id],
                )
                .map_err(|_| StateError::new("mail_db", "Could not close mail action."))?;
            }

            let fresh_row = load_message(conn, &action.message_id).ok().flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "completed",
                "kind": kind,
                "readUndoable": read_undoable,
                "opId": undo_op_id,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
        MailActionSettlementKind::Failed { error } => {
            try_write_prior(conn, action)
                .map_err(|_| StateError::new("mail_db", "Could not restore mail state."))?;
            conn.execute(
                "UPDATE mail_actions SET phase = 'closed', receipt = 'failed', error = ?1, prior_row_json = NULL WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                params![error, action.id],
            )
            .map_err(|_| StateError::new("mail_db", "Could not close failed mail action."))?;
            let fresh_row = load_message(conn, &action.message_id).ok().flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "failed",
                "kind": kind,
                "error": error,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
        MailActionSettlementKind::Unknown { error } => {
            try_write_prior(conn, action)
                .map_err(|_| StateError::new("mail_db", "Could not restore mail state."))?;
            conn.execute(
                "UPDATE mail_actions SET phase = 'closed', receipt = 'unknown', error = ?1, prior_row_json = NULL WHERE id = ?2 AND phase IN ('accepted', 'publishing')",
                params![error, action.id],
            )
            .map_err(|_| StateError::new("mail_db", "Could not close uncertain mail action."))?;
            let fresh_row = load_message(conn, &action.message_id).ok().flatten();
            json!({
                "id": action.message_id,
                "actionId": action.id,
                "generation": action.generation,
                "status": "unknown",
                "kind": kind,
                "error": error,
                "projection": display_of(fresh_row.as_ref()),
            })
        }
    };
    Ok(settled_outcome)
}

pub fn recover_interrupted_actions(profile_dir: &Path) -> Result<Vec<String>, StateError> {
    let conn = open_rw_mail_db(profile_dir)?;
    if !table_exists(&conn, "mail_actions") {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt
             FROM mail_actions
             WHERE phase = 'publishing'
             ORDER BY created_at ASC, generation ASC",
        )
        .map_err(|_| StateError::new("mail_db", "Could not query interrupted mail actions."))?;
    let rows: Vec<(ActionRow, Value)> = stmt
        .query_map([], |r| {
            Ok((
                ActionRow {
                    id: r.get(0)?,
                    batch_id: r.get(1)?,
                    message_id: r.get(2)?,
                    account_id: r.get(3)?,
                    generation: r.get(4)?,
                    intent: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
                    prior: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                    prior_row: r
                        .get::<_, Option<String>>(7)?
                        .and_then(|s| serde_json::from_str(&s).ok()),
                    phase: r.get(9)?,
                    receipt: r.get(10)?,
                    reconciled_at: None,
                },
                serde_json::from_str::<Value>(&r.get::<_, String>(8)?).unwrap_or(Value::Null),
            ))
        })
        .map_err(|_| StateError::new("mail_db", "Could not query interrupted mail actions."))?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);

    let mut restored_remove_ids = Vec::new();
    for (action, source) in rows {
        let kind = action
            .intent
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let outcome =
            if has_newer_pending_in_family(&conn, &action.message_id, action.generation, &kind) {
                MailActionSettlementKind::Superseded
            } else {
                if kind == "remove" && !restored_remove_ids.contains(&action.message_id) {
                    restored_remove_ids.push(action.message_id.clone());
                }
                MailActionSettlementKind::Unknown {
                    error: "Action was interrupted before server confirmation.".to_owned(),
                }
            };
        let _ = settle_action_on_conn(&conn, &action, &source, outcome)?;
    }
    Ok(restored_remove_ids)
}

pub fn settle_claimed_action(
    profile_dir: &Path,
    action_id: &str,
    outcome: MailActionSettlementKind,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Option<Value>, StateError> {
    let mut conn = open_rw_mail_db(profile_dir)?;
    if !table_exists(&conn, "mail_actions") {
        return Ok(None);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| {
            StateError::new(
                "mail_db",
                "Could not start mail action settlement transaction.",
            )
        })?;
    let row = tx
        .query_row(
            "SELECT id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt
             FROM mail_actions WHERE id = ?1",
            [action_id],
            |r| {
                Ok((
                    ActionRow {
                        id: r.get(0)?,
                        batch_id: r.get(1)?,
                        message_id: r.get(2)?,
                        account_id: r.get(3)?,
                        generation: r.get(4)?,
                        intent: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
                        prior: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                        prior_row: r
                            .get::<_, Option<String>>(7)?
                            .and_then(|s| serde_json::from_str(&s).ok()),
                        phase: r.get(9)?,
                        receipt: r.get(10)?,
                        reconciled_at: None,
                    },
                    serde_json::from_str::<Value>(&r.get::<_, String>(8)?).unwrap_or(Value::Null),
                ))
            },
        )
        .optional()
        .map_err(|_| StateError::new("mail_db", "Could not read pending mail action."))?;

    let Some((action, source)) = row else {
        return Ok(None);
    };
    if !matches!(action.phase.as_str(), "accepted" | "publishing") {
        return Err(StateError::new("conflict", "Mail action already settled."));
    }

    let settled_outcome = settle_action_on_conn(&tx, &action, &source, outcome)?;
    tx.commit()
        .map_err(|_| StateError::new("mail_db", "Could not commit mail action settlement."))?;

    let op_ids: Vec<String> = settled_outcome
        .get("opId")
        .and_then(Value::as_str)
        .filter(|_| settled_outcome["status"] == "completed")
        .map(|s| vec![s.to_owned()])
        .unwrap_or_default();
    emit("mail:accountsUpdated", json!({ "source": "local" }));
    emit(
        "mail:actionsSettled",
        json!({ "outcomes": [settled_outcome], "opIds": op_ids }),
    );
    Ok(Some(settled_outcome))
}

pub fn read_accepted_imap_move_info(
    profile_dir: &Path,
    action_id: &str,
) -> Result<Option<AcceptedImapMoveInfo>, StateError> {
    let conn = open_ro_mail_db(profile_dir)?;
    if !table_exists(&conn, "mail_actions") {
        return Ok(None);
    }
    let row = conn
        .query_row(
            "SELECT message_id, account_id, intent_json, source_json, phase
             FROM mail_actions WHERE id = ?1",
            [action_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|_| StateError::new("mail_db", "Could not inspect pending mail action."))?;
    let Some((message_id, account_id, intent_raw, source_raw, phase)) = row else {
        return Ok(None);
    };
    if phase != "accepted" {
        return Ok(None);
    }
    if account_exists(&conn, &account_id)?.as_deref() != Some("imap") {
        return Ok(None);
    }
    let intent: Value = serde_json::from_str(&intent_raw).unwrap_or(Value::Null);
    let source: Value = serde_json::from_str(&source_raw).unwrap_or(Value::Null);
    let kind = intent
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !matches!(kind.as_str(), "remove" | "undo") {
        return Ok(None);
    }
    if kind == "remove" && intent.get("permanent").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let uid = source.get("uid").and_then(Value::as_i64).unwrap_or(0);
    if uid <= 0 {
        return Ok(None);
    }
    let uid_validity = source
        .get("uidValidity")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let src_folder = source
        .get("folderPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let dest_folder = if kind == "undo" {
        intent
            .get("restore")
            .and_then(|r| r.get("folderPath"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        intent
            .get("destPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    if src_folder.is_empty() || dest_folder.is_empty() {
        return Ok(None);
    }
    Ok(Some(AcceptedImapMoveInfo {
        action_id: action_id.to_owned(),
        account_id,
        message_id,
        kind,
        src_folder,
        dest_folder,
        uid,
        uid_validity,
    }))
}

pub fn settle_imap_move_action(
    profile_dir: &Path,
    action_id: &str,
    outcome: ImapMoveSettlementKind,
    emit: &mut dyn FnMut(&str, Value),
) -> Result<Value, StateError> {
    let mapped = match outcome {
        ImapMoveSettlementKind::Completed {
            new_uid,
            new_uid_validity,
        } => MailActionSettlementKind::Completed {
            new_uid: Some(new_uid),
            new_uid_validity: Some(new_uid_validity),
            gmail_labels: None,
        },
        ImapMoveSettlementKind::Failed { error } => MailActionSettlementKind::Failed { error },
        ImapMoveSettlementKind::Unknown { error } => MailActionSettlementKind::Unknown { error },
    };
    settle_claimed_action(profile_dir, action_id, mapped, emit)?
        .ok_or_else(|| StateError::new("not-found", "Mail action is no longer pending."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn fail_closed_and_rejected_actions_do_not_modify_mail_sqlite() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-state-ro-test-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, kind TEXT);
                 CREATE TABLE folders (account_id TEXT, path TEXT, well_known TEXT);
                 CREATE TABLE messages (
                    id TEXT PRIMARY KEY,
                    account_id TEXT,
                    folder_path TEXT,
                    thread_id TEXT,
                    uid INTEGER,
                    uid_validity INTEGER,
                    gmail_id TEXT,
                    rfc_message_id TEXT,
                    is_read INTEGER,
                    is_starred INTEGER,
                    is_draft INTEGER
                 );",
            )
            .unwrap();
        }
        let before = fs::read(&db_path).unwrap();

        let empty = json!({});
        let channels = [
            "mail:delete",
            "mail:deleteBatch",
            "mail:archive",
            "mail:archiveBatch",
            "mail:threadArchive",
            "mail:threadTrash",
            "mail:moveToFolder",
            "mail:markRead",
            "mail:markReadBatch",
            "mail:toggleStar",
            "mail:toggleStarBatch",
            "mail:snoozeThread",
            "mail:unsnoozeThread",
            "mail:undoRemoval",
            "mail:unsupported",
        ];
        for ch in channels {
            let _ = handle_action(&dir, ch, &empty, &mut |_, _| {});
        }
        let _ = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "nonexistent-msg-id" }),
            &mut |_, _| {},
        );
        let _ = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "opIds": ["missing-op"] }),
            &mut |_, _| {},
        );

        let after = fs::read(&db_path).unwrap();
        assert_eq!(
            before, after,
            "fail-closed calls must leave mail.sqlite untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w1b_parse_iso8601_millis_handles_non_ascii_without_panic() {
        assert_eq!(parse_iso8601_millis("2026-12-1é"), None);
        assert_eq!(parse_iso8601_millis("2026-12-12T00:00:00.1é0Z"), None);
        assert_eq!(parse_iso8601_millis("2026-12-12T00:00:00.é€Z"), None);
        assert!(parse_iso8601_millis("2026-12-12T00:00:00.1234Z").is_some());
    }

    #[test]
    fn r7_parse_iso8601_millis_rejects_extreme_years_without_overflow_panic() {
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil((i64::MAX / 400) * 400, 1, 1), None);
        for bad in [
            "10000-01-01T00:00:00Z",
            "292278994-08-17T07:12:56Z",
            "999999999999999-01-01T00:00:00Z",
            "9223372036854775807-01-01T00:00:00Z",
            "-2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00+-5:00",
        ] {
            assert_eq!(parse_iso8601_millis(bad), None, "{bad}");
        }
        assert!(parse_iso8601_millis("9999-12-31T23:59:59.999Z").is_some());
        assert!(parse_iso8601_millis("0000-01-01T00:00:00.000Z").is_some());
    }

    fn init_r17_actions_db(dir: &Path) -> Connection {
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, mail_transport TEXT);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT DEFAULT '', well_known TEXT DEFAULT '', provider_id TEXT DEFAULT '', unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, thread_id TEXT DEFAULT '', uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0, rfc_message_id TEXT DEFAULT '', gmail_id TEXT DEFAULT '', unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));",
        )
        .unwrap();
        conn
    }

    #[test]
    fn r17_w3a_imap_move_missing_new_uid_clears_stale_source_and_blocks_local_undo() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3a-bug5-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 3),
                   ('im1', 'Trash', 'deleteditems', 0, 0);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity) VALUES
                   ('m1', 'im1', 'INBOX', 101, 10),
                   ('m2', 'im1', 'INBOX', 202, 10),
                   ('m3', 'im1', 'INBOX', 303, 10);",
            )
            .unwrap();
        }

        // Case A: new_uid = Some(0) must NOT store source_uv or a uid=0 opId, and undoRemoval with uid=0 must NOT settle locally.
        let del1 = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "m1" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act1 = del1["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act1, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let s1 = settle_claimed_action(
            &dir,
            &act1,
            MailActionSettlementKind::Completed {
                new_uid: Some(0),
                new_uid_validity: Some(0),
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert!(
            s1["opId"].is_null(),
            "missing COPYUID must not emit broken opId: {s1}"
        );
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (fp, uid, uv): (String, i64, i64) = conn
                .query_row(
                    "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((fp.as_str(), uid, uv), ("Trash", 0, 0));
            conn.execute(
                "INSERT INTO ops (id, payload_json) VALUES (?1, ?2)",
                params![
                    "op-zero-uid",
                    json!({
                        "moves": [{
                            "id": "m1",
                            "accountId": "im1",
                            "folderPath": "INBOX",
                            "uid": 101,
                            "uidValidity": 10,
                            "isDraft": 0,
                            "destination": { "folderPath": "Trash", "uid": 0, "uidValidity": 0 }
                        }]
                    })
                    .to_string(),
                ],
            )
            .unwrap();
        }
        let undo1 = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "opIds": ["op-zero-uid"] }),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(undo1["pending"].as_array().unwrap().is_empty(), "{undo1}");
        assert_eq!(undo1["outcomes"][0]["status"], "failed", "{undo1}");
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let fp: String = conn
                .query_row(
                    "SELECT folder_path FROM messages WHERE id = 'm1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(fp, "Trash", "failed undo must leave m1 in Trash");
        }

        // Case B: new_uid = None on IMAP cross-folder move must NOT retain stale source UID/UV or emit opId.
        let del2 = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "m2" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act2 = del2["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act2, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let s2 = settle_claimed_action(
            &dir,
            &act2,
            MailActionSettlementKind::Completed {
                new_uid: None,
                new_uid_validity: None,
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        assert!(
            s2["opId"].is_null(),
            "missing new_uid must not emit opId with source UID: {s2}"
        );
        {
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (fp, uid, uv): (String, i64, i64) = conn
                .query_row(
                    "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((fp.as_str(), uid, uv), ("Trash", 0, 0));
        }

        // Case C: valid new_uid > 0 still preserves undoRemoval flow.
        let del3 = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "m3" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act3 = del3["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act3, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let s3 = settle_claimed_action(
            &dir,
            &act3,
            MailActionSettlementKind::Completed {
                new_uid: Some(903),
                new_uid_validity: Some(77),
                gmail_labels: None,
            },
            &mut |_, _| {},
        )
        .unwrap()
        .unwrap();
        let op3 = s3["opId"].as_str().unwrap().to_owned();
        let undo3 = handle_action(
            &dir,
            "mail:undoRemoval",
            &json!({ "opIds": [op3] }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(undo3["pending"].as_array().unwrap().len(), 1, "{undo3}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3a_gmail_move_rollback_restores_preexisting_labels_snapshot() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r17-w3a-bug6-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('g1', 'gmail_api');
                 INSERT INTO folders (account_id, path, well_known, provider_id) VALUES
                   ('g1', 'INBOX', 'inbox', 'INBOX'),
                   ('g1', 'Work', '', 'Label_Work'),
                   ('g1', 'Trash', 'deleteditems', 'TRASH');
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, gmail_id) VALUES
                   ('gm1', 'g1', 'INBOX', 1, 1, 'gm-1'),
                   ('gm2', 'g1', 'INBOX', 2, 1, 'gm-2');
                 INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES
                   ('g1', 'gm-1', '[\"INBOX\",\"Label_Work\"]'),
                   ('g1', 'gm-2', '[\"INBOX\",\"Label_Work\",\"STARRED\"]');",
            )
            .unwrap();
        }

        let mv = handle_action(
            &dir,
            "mail:moveToFolder",
            &json!({ "emailId": "gm1", "targetFolderId": "Work" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act_id = mv["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act_id, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let _ = settle_claimed_action(
            &dir,
            &act_id,
            MailActionSettlementKind::Failed {
                error: "500".into(),
            },
            &mut |_, _| {},
        )
        .unwrap();

        let del = handle_action(
            &dir,
            "mail:delete",
            &json!({ "emailId": "gm2" }),
            &mut |_, _| {},
        )
        .unwrap();
        let act_del = del["pending"][0]["actionId"].as_str().unwrap().to_owned();
        assert!(matches!(
            claim_pending_action(&dir, &act_del, &mut |_, _| {}).unwrap(),
            ClaimActionOutcome::Claimed(_)
        ));
        let _ = settle_claimed_action(
            &dir,
            &act_del,
            MailActionSettlementKind::Unknown {
                error: "timeout".into(),
            },
            &mut |_, _| {},
        )
        .unwrap();

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let fp1: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'gm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels1_raw: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels1: Vec<String> = serde_json::from_str(&labels1_raw).unwrap();
        assert_eq!(fp1, "INBOX");
        assert_eq!(
            labels1,
            vec!["INBOX".to_string(), "Label_Work".to_string()],
            "rollback must restore preexisting Label_Work: {labels1:?}"
        );

        let fp2: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'gm2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels2_raw: String = conn
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels2: Vec<String> = serde_json::from_str(&labels2_raw).unwrap();
        assert_eq!(fp2, "INBOX");
        assert_eq!(
            labels2,
            vec![
                "INBOX".to_string(),
                "Label_Work".to_string(),
                "STARRED".to_string()
            ],
            "unknown rollback must restore preexisting labels snapshot: {labels2:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_w3a_settle_claimed_action_concurrent_preserves_folder_unread_counts() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base_dir = std::env::temp_dir().join(format!("morrow-r17-w3a-bug7-{unique}"));
        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&base_dir).unwrap();

        for trial in 0..200 {
            let dir = base_dir.join(format!("t{trial}"));
            fs::create_dir_all(&dir).unwrap();
            {
                let conn = init_r17_actions_db(&dir);
                conn.execute_batch(
                    "INSERT INTO accounts VALUES ('im1', 'imap');
                     INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                       ('im1', 'INBOX', 'inbox', 2, 2);
                     INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, unread) VALUES
                       ('m1', 'im1', 'INBOX', 1, 1, 1),
                       ('m2', 'im1', 'INBOX', 2, 1, 1);",
                )
                .unwrap();
            }
            let r1 = handle_action(
                &dir,
                "mail:markRead",
                &json!({ "emailId": "m1", "isRead": true }),
                &mut |_, _| {},
            )
            .unwrap();
            let act1 = r1["pending"][0]["actionId"].as_str().unwrap().to_owned();
            assert!(matches!(
                claim_pending_action(&dir, &act1, &mut |_, _| {}).unwrap(),
                ClaimActionOutcome::Claimed(_)
            ));

            let settle_kind = if trial % 4 == 0 {
                MailActionSettlementKind::Failed {
                    error: "reject".into(),
                }
            } else {
                MailActionSettlementKind::Completed {
                    new_uid: None,
                    new_uid_validity: None,
                    gmail_labels: None,
                }
            };
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let b1 = std::sync::Arc::clone(&barrier);
            let b2 = std::sync::Arc::clone(&barrier);
            let d1 = dir.clone();
            let d2 = dir.clone();
            let a1 = act1.clone();
            std::thread::scope(|s| {
                let h1 = s.spawn(move || {
                    b1.wait();
                    settle_claimed_action(&d1, &a1, settle_kind, &mut |_, _| {})
                });
                let h2 = s.spawn(move || {
                    b2.wait();
                    handle_action(
                        &d2,
                        "mail:markRead",
                        &json!({ "emailId": "m2", "isRead": true }),
                        &mut |_, _| {},
                    )
                });
                h1.join().unwrap().unwrap();
                h2.join().unwrap().unwrap();
            });

            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            let (actual_total, actual_unread): (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(unread), 0) FROM messages WHERE account_id = 'im1' AND folder_path = 'INBOX'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let (cached_total, cached_unread): (i64, i64) = conn
                .query_row(
                    "SELECT total, unread FROM folders WHERE account_id = 'im1' AND path = 'INBOX'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let _ = fs::remove_dir_all(&dir);
            assert_eq!(
                (cached_total, cached_unread),
                (actual_total, actual_unread),
                "folder counts drifted at trial={trial}"
            );
        }
        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn mail_actions_indexes_auto_create_on_legacy_db_and_avoid_table_scans() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-mail-actions-idx-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Seed a legacy DB with mail_actions but without the secondary/partial indexes.
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "CREATE TABLE mail_actions (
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
                    created_at INTEGER NOT NULL,
                    reconciled_at INTEGER
                );
                INSERT INTO mail_actions VALUES
                    ('a1', 'b1', 'm1', 'im1', 1, '{}', '{}', NULL, '{}', 'closed', 'completed', NULL, NULL, 1, NULL),
                    ('a2', 'b2', 'm1', 'im1', 2, '{}', '{}', NULL, '{}', 'accepted', NULL, NULL, NULL, 2, NULL);",
            )
            .unwrap();
        }

        // Opening via startup/rw maintenance creates both indexes idempotently.
        let conn = open_rw_mail_db(&dir).unwrap();
        let _ = open_rw_mail_db(&dir).unwrap();

        let explain = |sql: &str| -> Vec<String> {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };

        let gen_plan = explain(
            "SELECT message_id, COALESCE(MAX(generation), 0)
             FROM main.mail_actions
             WHERE message_id COLLATE BINARY IN ('m1', 'm2')
             GROUP BY message_id",
        );
        assert!(
            gen_plan
                .iter()
                .any(|line| line.contains("idx_mail_actions_message_generation")),
            "expected idx_mail_actions_message_generation in plan: {gen_plan:?}"
        );
        assert!(
            !gen_plan
                .iter()
                .any(|line| line.contains("SCAN main.mail_actions")
                    || line.contains("SCAN mail_actions")),
            "unexpected full scan in plan: {gen_plan:?}"
        );

        let load_plan = explain(
            "SELECT id, generation FROM main.mail_actions WHERE message_id = 'm1' ORDER BY generation DESC",
        );
        assert!(
            load_plan
                .iter()
                .any(|line| line.contains("idx_mail_actions_message_generation")),
            "expected idx_mail_actions_message_generation in plan: {load_plan:?}"
        );
        assert!(
            !load_plan.iter().any(|line| line.contains("TEMP B-TREE")),
            "unexpected temp B-tree sort in plan: {load_plan:?}"
        );

        let open_phase_plan = explain(
            "SELECT EXISTS (SELECT 1 FROM main.mail_actions WHERE message_id COLLATE BINARY = 'm1' AND phase <> 'closed')",
        );
        assert!(
            open_phase_plan
                .iter()
                .any(|line| line.contains("idx_mail_actions_message_open_phase")),
            "expected idx_mail_actions_message_open_phase in plan: {open_phase_plan:?}"
        );
        assert!(
            !open_phase_plan
                .iter()
                .any(|line| line.contains("SCAN main.mail_actions")
                    || line.contains("SCAN mail_actions")),
            "unexpected full scan in plan: {open_phase_plan:?}"
        );

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thread_trash_respects_source_folder_and_skips_already_trashed_messages() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-thread-trash-folder-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 2),
                   ('im1', 'Trash', 'deleteditems', 0, 3);
                 INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, is_draft) VALUES
                   ('m1', 'im1', 'INBOX', 't1', 101, 10, 0),
                   ('m2', 'im1', 'Trash', 't1', 102, 10, 0),
                   ('m3', 'im1', 'INBOX', 't2', 103, 10, 0),
                   ('m4', 'im1', 'Trash', 't2', 104, 10, 0),
                   ('m5', 'im1', 'Trash', 't3', 105, 10, 0);",
            )
            .unwrap();
        }

        // Case A: explicit folderId = INBOX with moveToTrashOnly = true moves only m1, not failing on m2(Trash).
        let res = handle_action(
            &dir,
            "mail:threadTrash",
            &json!({
                "accountId": "im1",
                "threadId": "t1",
                "folderId": "INBOX",
                "moveToTrashOnly": true
            }),
            &mut |_, _| {},
        )
        .expect("threadTrash with folderId=INBOX should succeed for m1");
        let pending = res["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1, "expected only m1 pending: {res}");
        assert_eq!(pending[0]["id"], "m1");

        // Case B: omitted folderId with mixed INBOX + Trash thread skips m4(Trash) and moves only m3.
        let res2 = handle_action(
            &dir,
            "mail:threadTrash",
            &json!({
                "accountId": "im1",
                "threadId": "t2",
                "moveToTrashOnly": true
            }),
            &mut |_, _| {},
        )
        .expect("threadTrash without folderId should skip already-trashed m4");
        let pending2 = res2["pending"].as_array().unwrap();
        assert_eq!(pending2.len(), 1, "expected only m3 pending: {res2}");
        assert_eq!(pending2[0]["id"], "m3");

        // Case C: thread where every message is already in Trash still returns already-trash.
        let err = handle_action(
            &dir,
            "mail:threadTrash",
            &json!({
                "accountId": "im1",
                "threadId": "t3",
                "moveToTrashOnly": true
            }),
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "already-trash");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thread_archive_preserves_thread_drafts_without_clearing_is_draft() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-thread-archive-draft-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 0, 2),
                   ('im1', 'Drafts', 'drafts', 0, 1),
                   ('im1', 'Archive', 'archive', 0, 0);
                 INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, is_draft) VALUES
                   ('m1', 'im1', 'INBOX', 't1', 201, 10, 0),
                   ('d1', 'im1', 'Drafts', 't1', 202, 10, 1),
                   ('d2', 'im1', 'INBOX', 't1', 203, 10, 1);",
            )
            .unwrap();
        }

        let res = handle_action(
            &dir,
            "mail:threadArchive",
            &json!({
                "accountId": "im1",
                "threadId": "t1"
            }),
            &mut |_, _| {},
        )
        .expect("threadArchive should succeed for non-draft message");
        let pending = res["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1, "only non-draft m1 should be archived: {res}");
        assert_eq!(pending[0]["id"], "m1");

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (d1_folder, d1_draft): (String, i64) = conn
            .query_row(
                "SELECT folder_path, is_draft FROM messages WHERE id = 'd1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((d1_folder.as_str(), d1_draft), ("Drafts", 1));
        let (d2_folder, d2_draft): (String, i64) = conn
            .query_row(
                "SELECT folder_path, is_draft FROM messages WHERE id = 'd2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((d2_folder.as_str(), d2_draft), ("INBOX", 1));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_all_merges_and_cancels_read_action_across_interleaved_star() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-accept-all-interleaved-star-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let conn = init_r17_actions_db(&dir);
            conn.execute_batch(
                "INSERT INTO accounts VALUES ('im1', 'imap');
                 INSERT INTO folders (account_id, path, well_known, unread, total) VALUES
                   ('im1', 'INBOX', 'inbox', 1, 1);
                 INSERT INTO messages (id, account_id, folder_path, thread_id, uid, uid_validity, unread, starred, is_draft) VALUES
                   ('m1', 'im1', 'INBOX', 't1', 301, 10, 1, 0, 0);",
            )
            .unwrap();
        }

        let r1 = handle_action(
            &dir,
            "mail:markRead",
            &json!({ "emailId": "m1", "isRead": true }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(r1["pending"][0]["generation"], 1);

        let r2 = handle_action(
            &dir,
            "mail:toggleStar",
            &json!({ "emailId": "m1", "isStarred": true }),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(r2["pending"][0]["generation"], 2);

        let r3 = handle_action(
            &dir,
            "mail:markReadBatch",
            &json!({
                "items": [{ "emailId": "m1", "generation": 1 }],
                "restoreRead": true
            }),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(
            r3["pending"].as_array().unwrap().is_empty(),
            "restoreRead must cancel locally with no extra read pending: {r3}"
        );
        let outcomes = r3["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), 1, "{r3}");
        assert_eq!(outcomes[0]["status"], "completed", "{r3}");
        assert_eq!(outcomes[0]["kind"], "read", "{r3}");

        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (unread, starred): (i64, i64) = conn
            .query_row(
                "SELECT unread, starred FROM messages WHERE id = 'm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((unread, starred), (1, 1));

        let open_read: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE message_id = 'm1' AND phase <> 'closed' AND json_extract(intent_json, '$.kind') = 'read'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let open_star: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE message_id = 'm1' AND phase <> 'closed' AND json_extract(intent_json, '$.kind') = 'star'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open_read, 0, "expected zero open read actions");
        assert_eq!(open_star, 1, "interleaved star action must remain pending");

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
