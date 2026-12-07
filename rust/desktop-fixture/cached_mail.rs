use super::{ARCHIVE_ID, INBOX_ID};
#[path = "zip_directory.rs"]
mod zip_directory;
use rusqlite::{params, Connection, OptionalExtension, MAIN_DB};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
#[derive(Default)]
pub(super) struct Thread {
    pub account_id: String,
    pub thread_id: String,
    pub email_id: String,
    pub headers_only: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Page {
    account_id: String,
    folder_id: String,
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    offset: u32,
    #[serde(default, rename = "cacheOnly")]
    _cache_only: bool,
    sort_by: Option<SortBy>,
    sort_direction: Option<Direction>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum SortBy {
    Date,
    Sender,
    Subject,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Asc,
    Desc,
}

fn default_limit() -> u32 {
    2000
}

pub(super) fn page(snapshot: &[u8], payload: &Value) -> Result<Value, &'static str> {
    let page: Page = Page::deserialize(payload).map_err(|_| "Unsupported cached mail page")?;
    if !(1..=2000).contains(&page.limit) {
        return Err("Unsupported cached mail page");
    }
    read_page(snapshot, page).map_err(|_| "Invalid cached mail snapshot")
}

pub(super) fn open_snapshot(snapshot: &[u8]) -> rusqlite::Result<Connection> {
    if snapshot.get(18..20) != Some(&[1, 1]) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut db = Connection::open_in_memory()?;
    db.deserialize_read_exact(MAIN_DB, snapshot, snapshot.len(), true)?;
    db.pragma_update(None, "temp_store", "MEMORY")?;
    db.pragma_update(None, "trusted_schema", false)?;
    Ok(db)
}

pub(super) fn active_snoozes(snapshot: &[u8], account_id: &str) -> rusqlite::Result<Vec<Value>> {
    let db = open_snapshot(snapshot)?;
    let ordinary_table: Option<bool> = db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('snooze')
                            WHERE schema = 'main' AND type = 'table')
             FROM main.sqlite_schema WHERE name = 'snooze' COLLATE NOCASE LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match ordinary_table {
        None => return Ok(vec![]),
        Some(false) => return Err(rusqlite::Error::InvalidQuery),
        Some(true) => {}
    }
    let mut statement = db.prepare(
        "SELECT thread_id, until_iso FROM main.snooze
         WHERE account_id COLLATE BINARY = ?1
           AND until_iso COLLATE BINARY > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         ORDER BY until_iso COLLATE BINARY ASC",
    )?;
    let rows = statement.query_map([account_id], |row| {
        Ok(json!({
            "threadId": row.get::<_, String>(0)?, "accountId": account_id,
            "state": "snoozed", "snoozedUntil": row.get::<_, String>(1)?,
        }))
    })?;
    rows.collect()
}

pub(super) fn body(
    snapshot: &[u8],
    account_id: &str,
    message_id: &str,
    reader: bool,
    product_inbox: bool,
) -> rusqlite::Result<Option<Value>> {
    let db = open_snapshot(snapshot)?;
    let thread = if has_threads(&db)? {
        "thread_id"
    } else {
        "NULL"
    };
    let (folders, complete) = if product_inbox {
        (["INBOX"; 2], "AND body_complete = 1")
    } else {
        ([INBOX_ID, ARCHIVE_ID], "")
    };
    let mut email = db
        .query_row(
            &format!("SELECT subject, from_addr, date_iso, unread, text_body, folder_path, {thread} FROM main.messages
         WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
           AND folder_path COLLATE BINARY IN (?3, ?4) AND has_body = 1 AND text_body IS NOT NULL {complete}"),
            params![account_id, message_id, folders[0], folders[1]],
            |row| {
                let mut email = json!({
                    "id": message_id, "accountId": account_id, "folderId": row.get::<_, String>(5)?,
                    "subject": row.get::<_, String>(0)?, "from": row.get::<_, String>(1)?,
                    "date": row.get::<_, String>(2)?, "unread": row.get::<_, bool>(3)?,
                    "textBody": row.get::<_, String>(4)?, "hasBody": true, "bodyComplete": true,
                });
                if let Some(thread) = row.get::<_, Option<String>>(6)? {
                    email["threadId"] = json!(thread);
                    email["bodyEpoch"] = json!(0);
                }
                Ok(email)
            },
        )
        .optional()?;
    if let Some(email) = email.as_mut().filter(|_| reader) {
        let files = attachment_metadata(&db, account_id, message_id)?;
        email["hasAttachments"] = json!(!files.is_empty());
        email["attachments"] = json!(files);
    }
    Ok(email)
}

fn has_threads(db: &Connection) -> rusqlite::Result<bool> {
    let ordinary: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list('messages')
                        WHERE schema = 'main' AND type = 'table')",
        [],
        |row| row.get(0),
    )?;
    if !ordinary {
        return Err(rusqlite::Error::InvalidQuery);
    }
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('messages', 'main') WHERE name = 'thread_id')",
        [], |row| row.get(0),
    )
}

// shortcut: ZIP bytes are inline in stationary synthetic snapshots, use the reviewed attachment cache before live reads.
fn has_zip_attachments(db: &Connection) -> rusqlite::Result<bool> {
    let kind: Option<String> = db
        .query_row(
            "SELECT type FROM pragma_table_list('zip_attachments') WHERE schema = 'main'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match kind.as_deref() {
        None => Ok(false),
        Some("table") => Ok(true),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn attachment_metadata(
    db: &Connection,
    account: &str,
    email: &str,
) -> rusqlite::Result<Vec<Value>> {
    if !has_zip_attachments(db)? {
        return Ok(vec![]);
    }
    let mut query = db.prepare(
        "SELECT attachment_id, filename, length(data) FROM main.zip_attachments
         WHERE account_id COLLATE BINARY = ?1 AND email_id COLLATE BINARY = ?2
         GROUP BY attachment_id COLLATE BINARY
         HAVING count(*) = 1 AND typeof(data) = 'blob' AND attachment_id <> '' AND filename <> ''
         ORDER BY attachment_id COLLATE BINARY",
    )?;
    let rows = query.query_map(params![account, email], |row| {
        Ok(json!({
            "id": row.get::<_, String>(0)?, "filename": row.get::<_, String>(1)?,
            "mimeType": "application/zip", "size": row.get::<_, u32>(2)?,
        }))
    })?;
    rows.collect()
}

pub(super) fn preview_zip(
    snapshot: &[u8],
    account: &str,
    email: &str,
    attachment: &str,
    filename: Option<&str>,
) -> Result<Value, (&'static str, &'static str)> {
    const INVALID: (&str, &str) = ("invalid-data-preview", "Invalid cached mail snapshot");
    const MISSING: (&str, &str) = ("not-found", "That attachment is no longer available.");
    let db = open_snapshot(snapshot).map_err(|_| INVALID)?;
    if !has_zip_attachments(&db).map_err(|_| INVALID)? {
        return Err(MISSING);
    }
    // Validate the message table before joining and keep the same folder/body restriction as openEmail.
    has_threads(&db).map_err(|_| INVALID)?;
    let bytes: Option<Vec<u8>> = db
        .query_row(
            "SELECT CASE WHEN length(data) <= ?5 THEN data END FROM main.zip_attachments
         WHERE account_id COLLATE BINARY = ?1 AND email_id COLLATE BINARY = ?2
           AND attachment_id COLLATE BINARY = ?3 AND EXISTS (
             SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1
               AND id COLLATE BINARY = ?2 AND folder_path COLLATE BINARY IN (?6, ?7)
               AND has_body = 1 AND text_body IS NOT NULL
           )
         GROUP BY attachment_id COLLATE BINARY
         HAVING count(*) = 1 AND typeof(data) = 'blob' AND filename <> ''
           AND (?4 IS NULL OR filename COLLATE BINARY = ?4)",
            params![
                account,
                email,
                attachment,
                filename,
                zip_directory::MAX_BYTES,
                INBOX_ID,
                ARCHIVE_ID
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| INVALID)?
        .ok_or(MISSING)?;
    let bytes = bytes.ok_or(("too-large", zip_directory::TOO_LARGE))?;
    zip_directory::read(&bytes).map_err(|message| ("invalid-data-preview", message))
}

pub(super) fn sender_preview(raw: String, address: Option<String>, name: Option<String>) -> String {
    // Match the bare-address branch of Electron's list row formatter.
    let address = address
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(&raw);
    let whitespace = |ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}';
    let bare = address.trim_matches(whitespace);
    if let Some(name) = name.filter(|value| !value.is_empty()) {
        let valid = bare.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && domain
                    .char_indices()
                    .any(|(index, ch)| ch == '.' && index > 0 && index + 1 < domain.len())
                && !domain.contains('@')
                && !bare.chars().any(|ch| {
                    whitespace(ch) || matches!(ch, '\0' | '<' | '>' | ',' | ';' | ':' | '"' | '\\')
                })
        });
        if valid {
            return format!("{name} <{}>", bare.to_lowercase());
        }
    }
    raw
}

// shortcut: bare addresses and synthetic Name <address> labels, use a header parser for general RFC From fields.
fn sender_address(from: &str) -> String {
    if from.contains(['\r', '\n', '\0']) {
        return String::new();
    }
    let from = from.trim();
    let address = match from
        .strip_suffix('>')
        .and_then(|from| from.rsplit_once('<'))
    {
        Some((label, address)) if !label.contains(['<', '>']) => address.trim(),
        _ => from,
    };
    if let Some((local, domain)) = address.split_once('@') {
        if !local.is_empty()
            && domain
                .rsplit_once('.')
                .is_some_and(|(name, suffix)| !name.is_empty() && !suffix.is_empty())
            && !address.chars().any(|c| {
                c.is_whitespace()
                    || matches!(c, '<' | '>' | ',' | ';' | ':' | '"' | '\\' | '\u{feff}')
            })
            && !domain.contains('@')
        {
            return address.to_lowercase();
        }
    }
    String::new()
}

pub(super) enum MessageScope<'a> {
    Fixture,
    Conversation,
    Selected(Option<&'a str>),
}

pub(super) fn thread(
    db: &Connection,
    query: &Thread,
    scope: MessageScope<'_>,
) -> rusqlite::Result<Vec<Value>> {
    if !has_threads(db)? {
        return Ok(vec![]);
    }
    // shortcut: stored synthetic content, extend the contract before adding Electron's MIME presentation.
    let fixture = matches!(scope, MessageScope::Fixture);
    let bodies = match (query.headers_only, fixture) {
        (true, _) => "NULL, NULL",
        (false, true) => "text_body, NULL",
        (false, false) => "text_body, html_body",
    };
    let metadata = if fixture {
        "has_body, NULL, NULL, NULL, NULL, 0, 1"
    } else {
        "body_complete, from_address, from_display_name, date_source, body_warning, draft_pending, uid"
    };
    let recipients = if fixture {
        "NULL, NULL, NULL"
    } else {
        "to_json, cc_json, bcc_json"
    };
    let filter = match scope {
        MessageScope::Fixture => {
            "thread_id COLLATE BINARY = ?2 AND folder_path COLLATE BINARY IN (?3, ?4)"
        }
        MessageScope::Conversation => "thread_id COLLATE BINARY = ?2",
        MessageScope::Selected(_) => {
            "id COLLATE BINARY = ?2 AND (?3 IS NULL OR folder_path COLLATE BINARY = ?3)"
        }
    };
    let mut statement = db.prepare(&format!(
        "SELECT id, folder_path, subject, from_addr, date_iso, list_sort_ts, unread,
                has_body, snippet, gmail_id, thread_id, {metadata}, {bodies}, {recipients}
         FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND {filter}
         ORDER BY list_sort_ts ASC, rowid ASC"
    ))?;
    let mut rows = match scope {
        MessageScope::Fixture => statement.query(params![
            query.account_id,
            query.thread_id,
            INBOX_ID,
            ARCHIVE_ID
        ])?,
        MessageScope::Conversation => {
            statement.query(params![query.account_id, query.thread_id])?
        }
        MessageScope::Selected(folder) => {
            statement.query(params![query.account_id, query.email_id, folder])?
        }
    };
    let mut members = Vec::new();
    let mut copies = HashMap::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let provider_id: Option<String> = row.get(9)?;
        let draft_pending = row.get::<_, i64>(16)? != 0;
        let provider_id = provider_id.filter(|id| {
            !draft_pending
                && !id.is_empty()
                && id.encode_utf16().count() <= 512
                && !id.chars().any(|c| {
                    matches!(c, '\0'..='\u{1f}' | '\u{feff}')
                        || (c.is_whitespace() && c != '\u{85}')
                })
        });
        let position = provider_id.map(|id| *copies.entry(id).or_insert(members.len()));
        if position.is_some_and(|index| index < members.len()) && id != query.email_id {
            continue;
        }
        let folder: String = row.get(1)?;
        let raw: String = row.get(3)?;
        let address: Option<String> = row.get(12)?;
        let date: String = row.get(4)?;
        let date_source: Option<String> = row.get(14)?;
        let received = (date_source.as_deref() == Some("received")).then_some(&date);
        let thread_id: Option<String> = row.get(10)?;
        let unread = row.get::<_, i64>(6)? == 1;
        let text: Option<String> = row.get(18)?;
        let html: Option<String> = row.get(19)?;
        let has_body = row.get::<_, Option<i64>>(7)?.map_or_else(
            || text.iter().chain(&html).any(|body| !body.trim().is_empty()),
            |flag| flag == 1,
        );
        let recipient_list = |index| -> rusqlite::Result<Vec<Value>> {
            Ok(row
                .get_ref(index)?
                .as_str()
                .ok()
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default())
        };
        let mut message = json!({
            "id": id, "accountId": query.account_id, "threadId": thread_id,
            "conversationId": thread_id, "folderId": folder, "folders": [folder],
            "subject": row.get::<_, String>(2)?,
            "from": sender_preview(raw.clone(), address.clone(), row.get(13)?), "date": date,
            "listSortTs": row.get::<_, i64>(5)?, "snippet": row.get::<_, String>(8)?,
            "unread": unread, "isRead": !unread, "isStarred": false, "isDraft": false,
            "replied": null, "forwarded": null, "actionGeneration": 0,
            "to": recipient_list(20)?, "cc": recipient_list(21)?, "bcc": recipient_list(22)?,
            "received": received, "recipientHeaders": {}, "replyTo": [],
            "messageId": null, "inReplyTo": null, "unsubscribe": null, "unsubscribeChecked": row.get::<_, i64>(17)? <= 0,
            "attachments": [], "hasAttachments": false, "unifiedCategory": "primary",
            "providerCategory": "primary", "platform": "imap",
            "bodyWarning": row.get::<_, Option<String>>(15)?.unwrap_or_default(),
            "hasBody": has_body, "bodyComplete": row.get::<_, Option<i64>>(11)? == Some(1), "bodyEpoch": 0, "bodyVersion": 0,
        });
        if !query.headers_only {
            message["textBody"] = json!(text);
            message["htmlBody"] = json!(html);
            message["headerTimes"] = json!({
                "sent": (date_source.as_deref() == Some("header")).then_some(&date),
                "received": received,
            });
            message["encodingWarning"] = json!("");
            message["dsnRedraftAvailable"] = json!(false);
            message["bodyMetadataVersion"] = json!(0);
            let saved = address
                .as_deref()
                .map(str::trim)
                .filter(|address| !address.contains(['<', '>']));
            let from_address = saved
                .map(sender_address)
                .filter(|address| !address.is_empty())
                .unwrap_or_else(|| sender_address(&raw));
            message["fromAddress"] = json!(from_address);
        }
        match position {
            Some(index) if index < members.len() => members[index] = message,
            _ => members.push(message),
        }
    }
    Ok(members)
}

fn read_page(snapshot: &[u8], page: Page) -> rusqlite::Result<Value> {
    let db = open_snapshot(snapshot)?;
    // shortcut: date, sender and subject offset pages in two synthetic folders, add other queries with separate parity coverage.
    let sort_key = match page.sort_by {
        Some(SortBy::Sender) => {
            let has_display_name: bool = db.query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_xinfo('messages', 'main')
                                WHERE name = 'from_display_name' COLLATE NOCASE)",
                [],
                |row| row.get(0),
            )?;
            if has_display_name {
                "COALESCE(NULLIF(from_display_name, ''), from_addr, '') COLLATE NOCASE"
            } else {
                "COALESCE(from_addr, '') COLLATE NOCASE"
            }
        }
        Some(SortBy::Subject) => "COALESCE(subject, '') COLLATE NOCASE",
        Some(SortBy::Date) | None => "list_sort_ts",
    };
    let direction = match page.sort_direction {
        Some(Direction::Asc) => "ASC",
        Some(Direction::Desc) | None => "DESC",
    };
    let scope =
        "FROM messages WHERE account_id COLLATE BINARY = ?1 AND folder_path COLLATE BINARY = ?2";
    let total: u32 = db.query_row(
        &format!("SELECT count(*) {scope}"),
        params![page.account_id, page.folder_id],
        |row| row.get(0),
    )?;
    let mut statement = db.prepare(&format!(
        "SELECT id, subject, from_addr, date_iso, unread, has_body {scope}
         ORDER BY {sort_key} {direction}, id COLLATE BINARY {direction} LIMIT ?3 OFFSET ?4"
    ))?;
    let emails = statement
        .query_map(
            params![page.account_id, page.folder_id, page.limit, page.offset],
            |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "accountId": page.account_id,
                    "folderId": page.folder_id,
                    "subject": row.get::<_, String>(1)?,
                    "from": row.get::<_, String>(2)?,
                    "date": row.get::<_, String>(3)?,
                    "unread": row.get::<_, bool>(4)?,
                    "hasBody": row.get::<_, bool>(5)?,
                }))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = u64::from(page.offset) + (emails.len() as u64) < u64::from(total);
    Ok(json!({
        "emails": emails, "total": total, "initialSyncDone": true,
        "hasMore": has_more, "hasMoreBelow": has_more, "hasMoreInCache": has_more,
        "geometry": { "total": total, "aboveTop": page.offset, "pageSize": emails.len() }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_sort_uses_addresses_in_older_snapshots() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE messages (id TEXT, account_id TEXT, folder_path TEXT, subject TEXT,
                from_addr TEXT, date_iso TEXT, unread INTEGER, has_body INTEGER);
             INSERT INTO messages VALUES
                ('a', 'populated', 'fixture-archive', 'Subject', 'Zulu@example.test', '2026-01-01', 0, 1),
                ('b', 'populated', 'fixture-archive', 'Subject', 'alpha@example.test', '2026-01-01', 0, 1);",
        )?;
        let result = page(
            &db.serialize(MAIN_DB)?,
            &json!({
                "accountId": "populated", "folderId": ARCHIVE_ID,
                "sortBy": "sender", "sortDirection": "asc",
            }),
        )
        .expect("older snapshots should support sender sorting");
        assert_eq!(result["emails"][0]["id"], "b");
        assert_eq!(result["emails"][1]["id"], "a");
        Ok(())
    }

    #[test]
    fn cached_thread_keeps_the_selected_gmail_copy_in_its_first_slot() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE messages (id TEXT, account_id TEXT COLLATE NOCASE,
                thread_id TEXT COLLATE NOCASE, folder_path TEXT COLLATE NOCASE, subject TEXT,
                from_addr TEXT, date_iso TEXT, list_sort_ts INTEGER, unread INTEGER,
                has_body INTEGER, snippet TEXT, gmail_id TEXT, text_body TEXT);
             INSERT INTO messages SELECT column1, column2, column3, column4, 'Subject',
                 'sender@example.test', '2026-01-01', column5, 0, column6 IS NOT NULL, 'Preview', column7, column6
             FROM (VALUES
                 ('first', 'populated', 'thread', 'fixture-inbox', 1, 'First', 'copy'),
                 ('other', 'populated', 'thread', 'fixture-archive', 1, NULL, 'invalid id'),
                 ('third', 'populated', 'thread', 'fixture-inbox', 2, 'Third', 'invalid id'),
                 ('selected', 'populated', 'thread', 'fixture-archive', 3, 'Filed copy', 'copy'),
                 ('wrong-folder', 'populated', 'thread', 'Fixture-Archive', 0, 'Hidden', 'copy'),
                 ('wrong-thread', 'populated', 'Thread', 'fixture-archive', 0, 'Hidden', 'copy'),
                 ('wrong-account', 'Populated', 'thread', 'fixture-archive', 0, 'Hidden', 'copy'));",
        )?;
        let db = open_snapshot(&db.serialize(MAIN_DB)?)?;
        let read = |email_id: &str, headers_only| {
            thread(
                &db,
                &Thread {
                    account_id: "populated".into(),
                    thread_id: "thread".into(),
                    email_id: email_id.into(),
                    headers_only,
                },
                MessageScope::Fixture,
            )
        };
        let headers = read("", true)?;
        assert_eq!(
            headers
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["first", "other", "third"]
        );
        assert!(headers
            .iter()
            .all(|row| row.get("textBody").is_none() && row.get("htmlBody").is_none()));
        let details = read("selected", false)?;
        assert_eq!(details[0]["id"], "selected");
        assert_eq!(details[0]["folderId"], ARCHIVE_ID);
        assert_eq!(details[0]["textBody"], "Filed copy");
        assert_eq!(details[1]["textBody"], Value::Null);
        assert_eq!(details[1]["hasBody"], false);
        assert_eq!(read("wrong-folder", true)?, headers);
        Ok(())
    }

    #[test]
    fn active_snoozes_use_exact_account_and_ascending_expiry() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE snooze (account_id TEXT COLLATE NOCASE, thread_id TEXT, until_iso TEXT);
             INSERT INTO snooze VALUES
                ('populated', 'archive', '2099-01-02T00:00:00.000Z'),
                ('populated', 'inbox', '2099-01-01T00:00:00.000Z'),
                ('populated', 'expired', '2000-01-01T00:00:00.000Z'),
                ('Populated', 'other', '2099-01-01T00:00:00.001Z');",
        )?;
        assert_eq!(
            json!(active_snoozes(&db.serialize(MAIN_DB)?, "populated")?),
            json!([
                {"threadId": "inbox", "accountId": "populated", "state": "snoozed", "snoozedUntil": "2099-01-01T00:00:00.000Z"},
                {"threadId": "archive", "accountId": "populated", "state": "snoozed", "snoozedUntil": "2099-01-02T00:00:00.000Z"}
            ])
        );
        Ok(())
    }

    #[test]
    fn missing_snooze_table_is_compatible_but_invalid_schema_fails_closed() -> rusqlite::Result<()>
    {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE messages (id TEXT)")?;
        assert!(active_snoozes(&db.serialize(MAIN_DB)?, "populated")?.is_empty());
        for (create, drop) in [
            ("CREATE VIEW snooze AS SELECT 'populated' AS account_id, 'a' AS thread_id, '2099-01-01T00:00:00.000Z' AS until_iso", "DROP VIEW snooze"),
            ("CREATE VIRTUAL TABLE snooze USING fts5(account_id, thread_id, until_iso)", "DROP TABLE snooze"),
            ("CREATE INDEX snooze ON messages(id)", "DROP INDEX snooze"),
            ("CREATE TABLE snooze (account_id TEXT)", "DROP TABLE snooze"),
        ] {
            db.execute_batch(create)?;
            assert!(active_snoozes(&db.serialize(MAIN_DB)?, "populated").is_err(), "{create}");
            db.execute_batch(drop)?;
        }
        Ok(())
    }
}
