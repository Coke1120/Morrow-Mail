use crate::store::open_regular_file_nofollow;
use rusqlite::{params, Connection, OpenFlags};
use std::{fs, io, path::Path};

const MAIL_DB: &str = "mail.sqlite";

#[derive(Clone, Debug)]
pub struct MailboxMessage {
    pub id: String,
    pub account_id: String,
    pub folder_path: String,
    pub thread_id: String,
    pub from: String,
    pub subject: String,
    pub snippet: String,
    pub date: String,
    pub unread: bool,
    pub has_attachments: bool,
    pub sent: bool,
}

fn check_db_sidecars(profile_dir: &Path) -> Option<()> {
    for (suffix, allow_empty_journal) in [
        (".journal", true),
        (".journal.pending", true),
        (".live", false),
        (".tmp", false),
        ("-journal", false),
        ("-wal", false),
        ("-shm", false),
    ] {
        let sidecar = profile_dir.join(format!("{MAIL_DB}{suffix}"));
        match open_regular_file_nofollow(&sidecar) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(file) if allow_empty_journal && file.metadata().is_ok_and(|m| m.len() == 0) => {}
            _ => return None,
        }
    }
    Some(())
}

fn open_readonly_mail_db(profile_dir: &Path) -> Option<Connection> {
    check_db_sidecars(profile_dir)?;
    let db_path = profile_dir.join(MAIL_DB);
    let file = open_regular_file_nofollow(&db_path).ok()?;
    drop(file);
    let canon_db = fs::canonicalize(&db_path).ok()?;
    let db = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.pragma_update(None, "temp_store", "MEMORY").ok()?;
    db.pragma_update(None, "trusted_schema", false).ok()?;
    Some(db)
}

pub fn has_accounts(profile_dir: &Path) -> bool {
    let Some(db) = open_readonly_mail_db(profile_dir) else {
        return false;
    };
    db.query_row("SELECT EXISTS(SELECT 1 FROM main.accounts)", [], |row| {
        row.get::<_, i64>(0)
    })
    .is_ok_and(|v| v != 0)
}

pub fn account_emails(profile_dir: &Path) -> Vec<(String, String)> {
    let Some(db) = open_readonly_mail_db(profile_dir) else {
        return Vec::new();
    };
    let Ok(mut stmt) = db.prepare("SELECT id, email FROM main.accounts ORDER BY id") else {
        return Vec::new();
    };
    stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })
    .ok()
    .map(|rows| rows.filter_map(Result::ok).collect())
    .unwrap_or_default()
}

pub fn message_by_id(profile_dir: &Path, message_id: &str) -> Option<MailboxMessage> {
    let db = open_readonly_mail_db(profile_dir)?;
    let mut stmt = db
        .prepare(
            "SELECT id, account_id, COALESCE(folder_path, ''), COALESCE(thread_id, ''),
                    COALESCE(NULLIF(from_address, ''), from_addr, ''), COALESCE(subject, ''),
                    COALESCE(snippet, ''), COALESCE(date_iso, ''), COALESCE(unread, 0),
                    COALESCE(attachments_json, '[]')
             FROM main.messages
             WHERE id COLLATE BINARY = ?1
             LIMIT 1",
        )
        .ok()?;
    stmt.query_row(params![message_id], |row| {
        let folder_path: String = row.get(2)?;
        let att_json: String = row.get(9)?;
        Ok(MailboxMessage {
            id: row.get(0)?,
            account_id: row.get(1)?,
            sent: is_sent_folder(&folder_path),
            folder_path,
            thread_id: row.get(3)?,
            from: row.get(4)?,
            subject: row.get(5)?,
            snippet: row.get(6)?,
            date: row.get(7)?,
            unread: row.get::<_, i64>(8)? != 0,
            has_attachments: att_json.trim() != "[]" && !att_json.trim().is_empty(),
        })
    })
    .ok()
}

pub fn inbox_messages(profile_dir: &Path, limit: usize) -> Vec<MailboxMessage> {
    let Some(db) = open_readonly_mail_db(profile_dir) else {
        return Vec::new();
    };
    let Ok(mut stmt) = db.prepare(
        "SELECT id, account_id, COALESCE(folder_path, ''), COALESCE(thread_id, ''),
                COALESCE(NULLIF(from_address, ''), from_addr, ''), COALESCE(subject, ''),
                COALESCE(snippet, ''), COALESCE(date_iso, ''), COALESCE(unread, 0),
                COALESCE(attachments_json, '[]')
         FROM main.messages
         WHERE COALESCE(is_draft, 0) = 0
         ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC
         LIMIT ?1",
    ) else {
        return Vec::new();
    };
    let max_rows = i64::try_from(limit.saturating_mul(2).max(24)).unwrap_or(64);
    stmt.query_map(params![max_rows], |row| {
        let folder_path: String = row.get(2)?;
        let att_json: String = row.get(9)?;
        Ok(MailboxMessage {
            id: row.get(0)?,
            account_id: row.get(1)?,
            sent: is_sent_folder(&folder_path),
            folder_path,
            thread_id: row.get(3)?,
            from: row.get(4)?,
            subject: row.get(5)?,
            snippet: row.get(6)?,
            date: row.get(7)?,
            unread: row.get::<_, i64>(8)? != 0,
            has_attachments: att_json.trim() != "[]" && !att_json.trim().is_empty(),
        })
    })
    .ok()
    .map(|rows| {
        rows.filter_map(Result::ok)
            .filter(|m| !is_excluded_non_inbox(&m.folder_path))
            .take(limit)
            .collect()
    })
    .unwrap_or_default()
}

pub fn profile_sample(profile_dir: &Path, limit: usize) -> Vec<MailboxMessage> {
    let Some(db) = open_readonly_mail_db(profile_dir) else {
        return Vec::new();
    };
    let Ok(mut stmt) = db.prepare(
        "SELECT id, account_id, COALESCE(folder_path, ''), COALESCE(thread_id, ''),
                COALESCE(NULLIF(from_address, ''), from_addr, ''), COALESCE(subject, ''),
                COALESCE(snippet, ''), COALESCE(date_iso, ''), COALESCE(unread, 0),
                COALESCE(attachments_json, '[]')
         FROM main.messages
         WHERE COALESCE(is_draft, 0) = 0
         ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC
         LIMIT ?1",
    ) else {
        return Vec::new();
    };
    let max_rows = i64::try_from(limit).unwrap_or(16);
    stmt.query_map(params![max_rows], |row| {
        let folder_path: String = row.get(2)?;
        let att_json: String = row.get(9)?;
        Ok(MailboxMessage {
            id: row.get(0)?,
            account_id: row.get(1)?,
            sent: is_sent_folder(&folder_path),
            folder_path,
            thread_id: row.get(3)?,
            from: row.get(4)?,
            subject: row.get(5)?,
            snippet: row.get(6)?,
            date: row.get(7)?,
            unread: row.get::<_, i64>(8)? != 0,
            has_attachments: att_json.trim() != "[]" && !att_json.trim().is_empty(),
        })
    })
    .ok()
    .map(|rows| rows.filter_map(Result::ok).collect())
    .unwrap_or_default()
}

pub fn has_folder(
    profile_dir: &Path,
    account_id: &str,
    label_name: &str,
) -> Result<bool, io::Error> {
    let Some(db) = open_readonly_mail_db(profile_dir) else {
        return Ok(false);
    };
    let wanted = label_name.trim().to_ascii_lowercase();
    let Ok(mut stmt) = db.prepare(
        "SELECT COALESCE(path, ''), COALESCE(name, '') FROM main.folders WHERE account_id COLLATE BINARY = ?1",
    ) else {
        return Ok(false);
    };
    let found = stmt
        .query_map(params![account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .ok()
        .map(|rows| {
            rows.filter_map(Result::ok).any(|(p, n)| {
                p.trim().to_ascii_lowercase() == wanted || n.trim().to_ascii_lowercase() == wanted
            })
        })
        .unwrap_or(false);
    Ok(found)
}

fn is_sent_folder(folder_path: &str) -> bool {
    let lower = folder_path.to_ascii_lowercase();
    lower.contains("sent")
}

fn is_excluded_non_inbox(folder_path: &str) -> bool {
    let lower = folder_path.to_ascii_lowercase();
    lower.contains("trash")
        || lower.contains("spam")
        || lower.contains("junk")
        || lower.contains("draft")
}
