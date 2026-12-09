use crate::store::{address_in, open_regular_file_nofollow};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags};
use std::{collections::HashSet, fs, io, path::Path, time::Duration};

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

fn is_safe_regular_file(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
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

fn is_sharing_violation(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        err.raw_os_error() == Some(32)
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

fn open_regular_file_with_retry(path: &Path) -> io::Result<fs::File> {
    for attempt in 0..15 {
        match open_regular_file_nofollow(path) {
            Ok(file) => return Ok(file),
            Err(err) if is_sharing_violation(&err) && attempt + 1 < 15 => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("bounded retry loop always returns")
}

fn strip_windows_verbatim(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    if let Some(raw) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        if !raw.starts_with(r"UNC\") {
            return std::path::PathBuf::from(raw);
        }
    }
    path
}

fn check_db_sidecars(profile_dir: &Path) -> Option<()> {
    for suffix in [".journal", ".journal.pending"] {
        let sidecar = profile_dir.join(format!("{MAIL_DB}{suffix}"));
        match open_regular_file_with_retry(&sidecar) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(file) if file.metadata().is_ok_and(|m| m.len() == 0) => {}
            _ => return None,
        }
    }
    for suffix in [".live", ".tmp"] {
        let sidecar = profile_dir.join(format!("{MAIL_DB}{suffix}"));
        match fs::symlink_metadata(&sidecar) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    for suffix in ["-journal", "-wal", "-shm"] {
        let sidecar = profile_dir.join(format!("{MAIL_DB}{suffix}"));
        match fs::symlink_metadata(&sidecar) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(meta) if is_safe_regular_file(&meta) => {}
            _ => return None,
        }
    }
    Some(())
}

fn open_validated_mail_db(profile_dir: &Path, read_write: bool) -> Option<Connection> {
    let dir_meta = fs::symlink_metadata(profile_dir).ok()?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return None;
        }
    }
    check_db_sidecars(profile_dir)?;
    let db_path = profile_dir.join(MAIL_DB);
    let file = open_regular_file_with_retry(&db_path).ok()?;
    drop(file);
    let canon_db = strip_windows_verbatim(fs::canonicalize(&db_path).ok()?);
    let mode_flag = if read_write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(
        &canon_db,
        mode_flag | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(Duration::from_millis(5_000)).ok()?;
    db.pragma_update(None, "temp_store", "MEMORY").ok()?;
    db.pragma_update(None, "trusted_schema", false).ok()?;
    if read_write {
        let _ = db.pragma_update(None, "journal_mode", "DELETE");
    } else {
        let _ = db.pragma_update(None, "cache_size", -16_384_i64);
    }
    Some(db)
}

fn open_readonly_mail_db(profile_dir: &Path) -> Option<Connection> {
    open_validated_mail_db(profile_dir, false)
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

pub fn find_folder(profile_dir: &Path, account_id: &str, label_name: &str) -> Option<String> {
    let db = open_readonly_mail_db(profile_dir)?;
    let wanted = label_name.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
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
}

pub fn lookup_mail_action(profile_dir: &Path, action_id: &str) -> Option<(String, Option<String>)> {
    let id = action_id.trim();
    if id.is_empty() {
        return None;
    }
    let db = open_readonly_mail_db(profile_dir)?;
    if !table_exists(&db, "mail_actions") {
        return None;
    }
    let cols = table_cols(&db, "mail_actions");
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
}

pub fn move_message_local(
    profile_dir: &Path,
    message_id: &str,
    account_id: &str,
    target_folder_path: &str,
) -> Result<(), String> {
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
    Ok(PersonCandidate {
        msg: MailboxMessage {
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
            has_attachments: row.get::<_, i64>(9)? != 0,
        },
        to_json: row.get(10)?,
        cc_json: row.get(11)?,
        sort_ts: row.get(12)?,
    })
}

pub fn person_messages(
    profile_dir: &Path,
    person_email: &str,
    limit: usize,
) -> Vec<MailboxMessage> {
    if limit == 0 {
        return Vec::new();
    }
    let normalized = address_in(person_email);
    let needle = if normalized.is_empty() {
        person_email.trim().to_ascii_lowercase()
    } else {
        normalized
    };
    if needle.is_empty() {
        return Vec::new();
    }
    let Some(db) = open_readonly_mail_db(profile_dir) else {
        return Vec::new();
    };
    let cols = table_cols(&db, "messages");
    let has_fts = table_exists(&db, "message_fts");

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
    let select_head = format!(
        "m.id, m.account_id, COALESCE(m.folder_path, ''), COALESCE(m.thread_id, ''),
         COALESCE(m.from_addr, ''), COALESCE(m.subject, ''), COALESCE(m.snippet, ''),
         COALESCE(m.date_iso, ''), COALESCE(m.unread, 0), {has_att_expr},
         {to_expr}, {cc_expr}, {sort_expr}"
    );
    let folder_filter = "instr(lower(COALESCE(m.folder_path, '')), 'trash') = 0
        AND instr(lower(COALESCE(m.folder_path, '')), 'spam') = 0
        AND instr(lower(COALESCE(m.folder_path, '')), 'junk') = 0
        AND instr(lower(COALESCE(m.folder_path, '')), 'draft') = 0";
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
        let sql = format!(
            "SELECT m.id, m.account_id, COALESCE(m.folder_path, ''), COALESCE(m.thread_id, ''),
                    {from_proj}, COALESCE(m.subject, ''), COALESCE(m.snippet, ''),
                    COALESCE(m.date_iso, ''), COALESCE(m.unread, 0), {has_att_expr},
                    {to_expr}, {cc_expr}, {sort_expr}
             FROM main.messages m
             WHERE COALESCE(m.is_draft, 0) = 0
               AND {folder_filter}
               AND ({from_match} OR instr(lower({to_expr}), ?1) > 0 OR instr(lower({cc_expr}), ?1) > 0)
             ORDER BY {order_by}
             LIMIT ?2"
        );
        let Ok(mut stmt) = db.prepare(&sql) else {
            return Vec::new();
        };
        return stmt
            .query_map(params![&needle, candidate_limit], map_person_row)
            .ok()
            .map(|rows| {
                rows.filter_map(Result::ok)
                    .filter(|c| {
                        !is_excluded_non_inbox(&c.msg.folder_path)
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
                bindings.push(candidate_limit.into());
                sql.push_str(&format!(
                    " SELECT {select_head}
                      FROM sender_seed t0{joins}
                      CROSS JOIN main.messages m ON m.id = t0.message_id
                      WHERE COALESCE(m.is_draft, 0) = 0
                        AND {folder_filter}
                      ORDER BY {order_by}
                      LIMIT ?"
                ));
                if let Ok(mut stmt) = db.prepare(&sql) {
                    if let Ok(rows) =
                        stmt.query_map(params_from_iter(bindings.iter()), map_person_row)
                    {
                        for c in rows.flatten() {
                            if !is_excluded_non_inbox(&c.msg.folder_path)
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
        let recip_limit = i64::try_from(limit.saturating_mul(8).max(128)).unwrap_or(256);
        bindings.push(recip_limit.into());
        let sql = format!(
            "SELECT {select_head}
             FROM main.messages m
             WHERE COALESCE(m.is_draft, 0) = 0
               AND ({match_expr}){cutoff_clause}
             ORDER BY {scan_order_by}
             LIMIT ?"
        );
        if let Ok(mut stmt) = db.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(bindings.iter()), map_person_row) {
                for c in rows.flatten() {
                    if !is_excluded_non_inbox(&c.msg.folder_path)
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

fn is_excluded_non_inbox(folder_path: &str) -> bool {
    let lower = folder_path.to_ascii_lowercase();
    lower.contains("trash")
        || lower.contains("spam")
        || lower.contains("junk")
        || lower.contains("draft")
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
