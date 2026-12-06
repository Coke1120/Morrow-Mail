use std::collections::HashSet;
use std::path::Path;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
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

pub fn open_timeline_db(profile_dir: &Path) -> Result<Connection, TimelineError> {
    let db_path = profile_dir.join("mail.sqlite");
    if read_regular_file_nofollow(&db_path, usize::MAX / 2)
        .map(|o| o.is_none())
        .unwrap_or(true)
    {
        // Reject symlinks explicitly; allow creating fresh DB only if absent?
        // Actually mail.sqlite should already exist as regular file or return timeline-failed cleanly if symlink.
        if let Ok(meta) = std::fs::symlink_metadata(&db_path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(TimelineError::new(
                    "timeline-failed",
                    "Mailbox database cannot be a symlink.",
                ));
            }
        } else {
            return Err(TimelineError::new(
                "timeline-failed",
                "Mailbox database is unavailable.",
            ));
        }
    }
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Mailbox database could not be opened."))?;
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "trusted_schema", false);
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

    conn.execute(
        "INSERT OR IGNORE INTO timeline_meta(name, value) VALUES ('namespace', ?1)",
        [new_uuid_v4()],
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

pub fn public_identity(
    conn: &Connection,
    account: &AccountRow,
    kind: &str,
    identity: &str,
) -> Result<String, TimelineError> {
    let key = serde_json::to_string(&json!([account.id, account.created_at, kind, identity]))
        .unwrap_or_default();
    if let Some(existing) = conn
        .query_row(
            "SELECT public_id FROM main.timeline_source_ids WHERE local_key = ?1",
            [&key],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| TimelineError::new("timeline-failed", "Identity query failed."))?
    {
        return Ok(existing);
    }
    let id = new_uuid_v4();
    conn.execute(
        "INSERT INTO main.timeline_source_ids(local_key, public_id, account_id) VALUES (?1, ?2, ?3)",
        params![key, id, account.id],
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Identity insert failed."))?;
    Ok(id)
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

fn message_select_sql(conn: &Connection) -> String {
    let cols = table_cols(conn, "messages");
    let pick = |name: &str, fallback: &str| -> String {
        if cols.contains(name) {
            name.to_string()
        } else {
            format!("{fallback} AS {name}")
        }
    };
    format!(
        "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM main.messages",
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
        pick("text_body", "NULL"),
        pick("html_body", "NULL"),
        pick("body_complete", "0"),
        pick("body_warning", "NULL"),
        pick("attachments_json", "'[]'"),
        pick("recipient_headers_json", "'{}'"),
        pick("draft_pending", "0"),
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

pub fn message_by_id(conn: &Connection, id: &str) -> Result<Option<MailRow>, TimelineError> {
    let sql = format!("{} WHERE id COLLATE BINARY = ?1", message_select_sql(conn));
    conn.query_row(&sql, [id], map_mail_row)
        .optional()
        .map_err(|_| TimelineError::new("timeline-failed", "Message query failed."))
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
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if tokens.is_empty() || tokens.len() > 16 || tokens.iter().any(|t| t.len() > 128) {
        return Err(TimelineError::new(
            "timeline-query",
            "Enter a simpler local search query.",
        ));
    }
    Ok(tokens)
}

pub fn search_messages(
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
            .to_ascii_lowercase();
            tokens.iter().all(|tok| hay.contains(tok))
        })
        .collect())
}

pub fn account_by_id(conn: &Connection, id: &str) -> Result<Option<AccountRow>, TimelineError> {
    let cols = table_cols(conn, "accounts");
    let created_col = if cols.contains("created_at") {
        "created_at"
    } else {
        "0 AS created_at"
    };
    let email_col = if cols.contains("email") {
        "email"
    } else {
        "'' AS email"
    };
    let sql = format!(
        "SELECT id, {email_col}, {created_col} FROM main.accounts WHERE id COLLATE BINARY = ?1"
    );
    conn.query_row(&sql, [id], |r| {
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
    .optional()
    .map_err(|_| TimelineError::new("timeline-failed", "Account lookup failed."))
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
    if res.is_ok() {
        let _ = conn.execute("COMMIT", []);
    } else {
        let _ = conn.execute("ROLLBACK", []);
    }
    res
}

pub fn list_timelines(conn: &Connection) -> Result<Value, TimelineError> {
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
    conn.execute(
        "DELETE FROM main.timeline_sources WHERE timeline_id = ?1",
        [id],
    )
    .map_err(|_| TimelineError::new("timeline-failed", "Timeline delete failed."))?;
    conn.execute("DELETE FROM main.timelines WHERE id = ?1", [id])
        .map_err(|_| TimelineError::new("timeline-failed", "Timeline delete failed."))?;
    Ok(())
}

pub fn source_records(
    conn: &Connection,
    timeline_id: &str,
) -> Result<Vec<(String, String, String, String)>, TimelineError> {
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

pub fn finish_job(conn: &Connection, job_id: &str, state: &str, calls: usize) {
    let _ = conn.execute(
        "UPDATE main.timeline_jobs SET state = ?1, calls = ?2 WHERE id = ?3",
        params![state, calls as i64, job_id],
    );
}

#[derive(Debug, Clone)]
pub struct AiEndpointConfig {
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

pub fn load_ai_status(
    profile_dir: Option<&Path>,
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    session_nonce: &str,
) -> Result<AiEndpointConfig, TimelineError> {
    let mut base_url = String::from("https://api.x.ai/v1");
    let mut model = String::from("grok-4.7");
    let mut api_key = String::new();
    let mut auth_mode = String::from("api_key");

    if let Some(dir) = profile_dir {
        if let Ok(Some(bytes)) = read_regular_file_nofollow(&dir.join("ai.json"), 64 * 1024) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(s) = val
                    .get("baseUrl")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    base_url = s.to_string();
                }
                if let Some(s) = val
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    model = s.to_string();
                }
                if let Some(s) = val
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    api_key = s.to_string();
                }
                if val.get("authMode").and_then(Value::as_str) == Some("chatgpt") {
                    auth_mode = "chatgpt".to_string();
                    if let Some(s) = val
                        .get("chatgptModel")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        model = s.to_string();
                    }
                }
            }
        }
    }

    if let Ok(v) = std::env::var("MORROW_AI_BASE_URL") {
        let t = v.trim();
        if !t.is_empty() {
            base_url = t.to_string();
        }
    }
    if let Ok(v) = std::env::var("MORROW_AI_MODEL") {
        let t = v.trim();
        if !t.is_empty() {
            model = t.to_string();
        }
    }
    if api_key.is_empty() {
        if let Ok(Some(sec)) = read_secret("ai:apiKey") {
            if let Ok(val) = serde_json::from_str::<Value>(&sec) {
                if let Some(s) = val
                    .as_str()
                    .or_else(|| val.get("apiKey").and_then(Value::as_str))
                {
                    api_key = s.trim().to_string();
                }
            } else if !sec.trim().is_empty() {
                api_key = sec.trim().to_string();
            }
        }
    }
    if api_key.is_empty() {
        if let Ok(v) = std::env::var("MORROW_AI_API_KEY").or_else(|_| std::env::var("XAI_API_KEY"))
        {
            let t = v.trim();
            if !t.is_empty() {
                api_key = t.to_string();
            }
        }
    }

    let trimmed_base = base_url.trim_end_matches('/');
    let completions = if trimmed_base.ends_with("/chat/completions") {
        trimmed_base.to_string()
    } else {
        format!("{trimmed_base}/chat/completions")
    };

    let parsed = reqwest::Url::parse(&completions).map_err(|_| {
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
        "Save an API key and model in Settings -> AI.".to_string()
    } else if api_key.is_empty() {
        "Save an API key in Settings -> AI.".to_string()
    } else if model.is_empty() {
        "Save a model in Settings -> AI.".to_string()
    } else {
        String::new()
    };

    let port_suffix = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let destination = format!("{}://{host}{port_suffix}{}", parsed.scheme(), parsed.path());
    let label = format!("API / custom endpoint · {host}{port_suffix}");
    let fp = sha256_hex(
        serde_json::to_string(&json!([auth_mode, completions, model, api_key]))
            .unwrap_or_default()
            .as_bytes(),
    );
    let token = sha256_hex(
        serde_json::to_string(&json!([session_nonce, fp, ready]))
            .unwrap_or_default()
            .as_bytes(),
    );

    Ok(AiEndpointConfig {
        base_url: completions,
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
