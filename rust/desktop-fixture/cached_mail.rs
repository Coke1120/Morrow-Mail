use super::{ARCHIVE_ID, INBOX_ID};
use rusqlite::{params, Connection, OptionalExtension, MAIN_DB};
use serde::Deserialize;
use serde_json::{json, Value};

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

fn open_snapshot(snapshot: &[u8]) -> rusqlite::Result<Connection> {
    if snapshot.get(18..20) != Some(&[1, 1]) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut db = Connection::open_in_memory()?;
    db.deserialize_read_exact(MAIN_DB, snapshot, snapshot.len(), true)?;
    db.pragma_update(None, "temp_store", "MEMORY")?;
    db.pragma_update(None, "trusted_schema", false)?;
    Ok(db)
}

pub(super) fn body(
    snapshot: &[u8],
    account_id: &str,
    message_id: &str,
) -> rusqlite::Result<Option<Value>> {
    open_snapshot(snapshot)?
        .query_row(
            "SELECT subject, from_addr, date_iso, unread, text_body, folder_path FROM messages
         WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
           AND folder_path COLLATE BINARY IN (?3, ?4) AND has_body = 1 AND text_body IS NOT NULL",
            params![account_id, message_id, INBOX_ID, ARCHIVE_ID],
            |row| {
                Ok(json!({
                    "id": message_id, "accountId": account_id, "folderId": row.get::<_, String>(5)?,
                    "subject": row.get::<_, String>(0)?, "from": row.get::<_, String>(1)?,
                    "date": row.get::<_, String>(2)?, "unread": row.get::<_, bool>(3)?,
                    "textBody": row.get::<_, String>(4)?, "hasBody": true, "bodyComplete": true,
                }))
            },
        )
        .optional()
}

fn read_page(snapshot: &[u8], page: Page) -> rusqlite::Result<Value> {
    let db = open_snapshot(snapshot)?;
    // shortcut: date and subject offset pages in two synthetic folders, add other queries with separate parity coverage.
    let sort_key = match page.sort_by {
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
