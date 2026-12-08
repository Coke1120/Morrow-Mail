use std::{cmp::Ordering, fs, path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::{db, error_envelope, fts_sync, PlatformEffects, LOCAL_FOLDERS_DB};

pub const LOCAL_ACCOUNT_ID: &str = "__morrow_local__";
const ARCHIVE_FOLDER_ID: &str = "local-folder:archive";
const TRASH_FOLDER_ID: &str = "local-folder:trash";
const READONLY_BUSY_TIMEOUT_MS: u64 = 2_500;
const READONLY_CACHE_SIZE_KIB: i64 = -16_384;
const PREVIEW_MAX_CHARS: usize = 240;

pub(crate) fn fold_nfc_lower(text: &str) -> String {
    text.nfc().collect::<String>().to_lowercase()
}

pub(crate) fn build_search_excerpt(text: &str, needles: &[&str], max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let total_chars = collapsed.chars().count();
    if total_chars <= max_chars {
        return collapsed;
    }

    let lower = fold_nfc_lower(&collapsed);
    let mut match_char_pos: Option<usize> = None;
    for needle in needles {
        if needle.is_empty() {
            continue;
        }
        if let Some(byte_pos) = lower.find(needle) {
            let char_pos = lower[..byte_pos].chars().count();
            match_char_pos = Some(match_char_pos.map_or(char_pos, |cur| cur.min(char_pos)));
        }
    }

    let start_char = match match_char_pos {
        Some(pos) => pos.saturating_sub(max_chars / 4),
        None => 0,
    };
    let end_char = (start_char + max_chars).min(total_chars);
    let adjusted_start = if end_char == total_chars {
        total_chars.saturating_sub(max_chars)
    } else {
        start_char
    };

    let start_byte = collapsed
        .char_indices()
        .nth(adjusted_start)
        .map_or(collapsed.len(), |(idx, _)| idx);
    let end_byte = collapsed
        .char_indices()
        .nth(end_char)
        .map_or(collapsed.len(), |(idx, _)| idx);
    let slice = collapsed[start_byte..end_byte].trim();

    let mut out = String::new();
    if adjusted_start > 0 {
        out.push('…');
    }
    out.push_str(slice);
    if end_char < total_chars {
        out.push('…');
    }
    if out.chars().count() > max_chars {
        let keep = max_chars.saturating_sub(1);
        let cut = out
            .char_indices()
            .nth(keep)
            .map_or(out.len(), |(idx, _)| idx);
        let mut trimmed = out[..cut].to_owned();
        trimmed.push('…');
        return trimmed;
    }
    out
}

fn open_local_archive_readonly(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Option<Connection>, Value> {
    db::check_db_sidecars(effects, directory, LOCAL_FOLDERS_DB)?;
    let file = match effects.open_regular_profile_file(directory, LOCAL_FOLDERS_DB) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(error_envelope(
                "local_archive",
                "Local archive database is unavailable.",
            ));
        }
    };
    drop(file);

    let db_path = directory.join(LOCAL_FOLDERS_DB);
    let meta = fs::symlink_metadata(&db_path)
        .map_err(|_| error_envelope("local_archive", "Local archive database is unavailable."))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(error_envelope(
            "local_archive",
            "Local archive path must be a regular file without symlinks.",
        ));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Err(error_envelope(
            "local_archive",
            "Local archive path must not have extra hard links.",
        ));
    }

    let canon_dir = super::updater::strip_windows_verbatim(
        fs::canonicalize(directory)
            .map_err(|_| error_envelope("local_archive", "Profile directory unavailable."))?,
    );
    let canon_db = canon_dir.join(LOCAL_FOLDERS_DB);
    let conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| error_envelope("local_archive", "Local archive could not be opened."))?;
    conn.busy_timeout(Duration::from_millis(READONLY_BUSY_TIMEOUT_MS))
        .map_err(|_| error_envelope("local_archive", "Local archive busy timeout failed."))?;
    conn.pragma_update(None, "temp_store", "MEMORY")
        .map_err(|_| error_envelope("local_archive", "Local archive config failed."))?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|_| error_envelope("local_archive", "Local archive security policy failed."))?;
    conn.pragma_update(None, "cache_size", READONLY_CACHE_SIZE_KIB)
        .map_err(|_| error_envelope("local_archive", "Local archive cache config failed."))?;
    Ok(Some(conn))
}

pub(crate) fn handle_local_folders(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    if let Some(account) = payload.get("accountId").and_then(Value::as_str) {
        if !account.is_empty() && account != LOCAL_ACCOUNT_ID {
            return Err(error_envelope(
                "email-gone",
                "That local message does not belong to this mailbox.",
            ));
        }
    }
    let Some(conn) = open_local_archive_readonly(effects, directory)? else {
        return Ok(Value::Null);
    };
    let mut stmt = conn
        .prepare_cached(
            "SELECT f.id, f.name, f.parent_id, f.system, COUNT(m.id) AS total, COALESCE(SUM(m.unread), 0) AS unread
             FROM main.folders f
             LEFT JOIN main.messages m ON m.folder_id = f.id
             GROUP BY f.id
             ORDER BY f.system DESC, f.name COLLATE NOCASE",
        )
        .map_err(|_| error_envelope("local_archive", "Local folders query failed."))?;
    let rows = stmt
        .query_map([], |row| {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let parent_id: Option<String> = row.get(2)?;
            let system = row.get::<_, i64>(3)? != 0;
            let total: i64 = row.get(4)?;
            let unread: i64 = row.get(5)?;
            let well_known = if id == TRASH_FOLDER_ID {
                Value::String("deleteditems".into())
            } else if id == ARCHIVE_FOLDER_ID {
                Value::String("archive".into())
            } else {
                Value::Null
            };
            Ok(json!({
                "id": id,
                "name": name,
                "parentId": parent_id,
                "wellKnownName": well_known,
                "type": "local",
                "system": system,
                "totalCount": total,
                "unreadCount": unread,
                "syncs": false,
                "emptyCopy": "No messages in this local folder. Use Copy to Local Folders on a downloaded server message.",
            }))
        })
        .map_err(|_| error_envelope("local_archive", "Local folders query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("local_archive", "Local folders query failed."))?;

    Ok(json!({
        "id": LOCAL_ACCOUNT_ID,
        "platform": "local",
        "mailTransport": "local",
        "isLocal": true,
        "name": "Local Folders",
        "label": "Local Folders",
        "email": "",
        "displayEmail": "On this computer",
        "isConnected": false,
        "delimiter": "/",
        "folders": {
            "primary": rows,
            "more": [],
        },
    }))
}

fn project_local_message(
    id: &str,
    folder_id: &str,
    info_json: &str,
    body_json: Option<&str>,
    unread: i64,
    starred: i64,
    sort_ts: i64,
) -> Result<(Value, Map<String, Value>), Value> {
    let mut obj: Map<String, Value> = serde_json::from_str(info_json).map_err(|_| {
        error_envelope(
            "local_archive",
            "Local message metadata verification failed.",
        )
    })?;
    let info_snapshot = obj.clone();
    if let Some(body_str) = body_json {
        let body_obj: Map<String, Value> = serde_json::from_str(body_str)
            .map_err(|_| error_envelope("local_archive", "Local copy verification failed."))?;
        for (k, v) in body_obj {
            obj.insert(k, v);
        }
        obj.insert("encodingWarning".into(), Value::String(String::new()));
    }
    obj.insert("id".into(), Value::String(id.to_owned()));
    obj.insert(
        "accountId".into(),
        Value::String(LOCAL_ACCOUNT_ID.to_owned()),
    );
    obj.insert("folderId".into(), Value::String(folder_id.to_owned()));
    obj.insert("folders".into(), json!([folder_id]));
    obj.entry("threadId".to_owned())
        .or_insert_with(|| Value::String(id.to_owned()));
    obj.entry("conversationId".to_owned())
        .or_insert_with(|| Value::String(id.to_owned()));
    obj.insert("unread".into(), Value::Bool(unread != 0));
    obj.insert("isRead".into(), Value::Bool(unread == 0));
    obj.insert("isStarred".into(), Value::Bool(starred != 0));
    obj.entry("listSortTs".to_owned())
        .or_insert_with(|| json!(sort_ts));
    obj.insert("bodyEpoch".into(), json!(0));
    obj.insert("bodyVersion".into(), json!(0));
    Ok((Value::Object(obj), info_snapshot))
}

fn first_recipient_text(info: &Map<String, Value>) -> String {
    let Some(arr) = info.get("to").and_then(Value::as_array) else {
        return String::new();
    };
    let Some(first) = arr.first() else {
        return String::new();
    };
    match first {
        Value::String(s) => s.trim().to_owned(),
        Value::Object(obj) => {
            let addr = obj
                .get("address")
                .or_else(|| obj.get("email"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            if name.is_empty() {
                addr.to_owned()
            } else if addr.is_empty() {
                name.to_owned()
            } else {
                format!("{name} <{addr}>")
            }
        }
        _ => String::new(),
    }
}

fn has_attachments_flag(info: &Map<String, Value>) -> bool {
    info.get("hasAttachments").and_then(Value::as_bool) == Some(true)
        || info
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
}

fn info_str<'a>(info: &'a Map<String, Value>, key: &str) -> &'a str {
    info.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn handle_local_list_from_cache(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LocalListQuery {
        folder_id: Option<String>,
        #[serde(default = "default_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
        sort_by: Option<String>,
        sort_direction: Option<String>,
        filter_unread: Option<bool>,
        filter_attachments: Option<bool>,
        list_filter: Option<String>,
        reveal_id: Option<String>,
    }
    fn default_limit() -> u32 {
        200
    }

    let query = LocalListQuery::deserialize(payload)
        .map_err(|_| error_envelope("invalid_list", "Invalid cached mail list request."))?;
    if !(1..=2000).contains(&query.limit) {
        return Err(error_envelope(
            "invalid_list",
            "Invalid cached mail page limit.",
        ));
    }
    let folder_id = query
        .folder_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("unknown_folder", "Unknown local folder"))?;
    let Some(conn) = open_local_archive_readonly(effects, directory)? else {
        return Err(error_envelope("unknown_folder", "Unknown local folder"));
    };
    let folder_exists: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM main.folders WHERE id COLLATE BINARY = ?1)")
        .map_err(|_| error_envelope("local_archive", "Local folder lookup failed."))?
        .query_row([folder_id], |row| row.get(0))
        .map_err(|_| error_envelope("local_archive", "Local folder lookup failed."))?;
    if !folder_exists {
        return Err(error_envelope("unknown_folder", "Unknown local folder"));
    }

    let unread_clause = if query.filter_unread == Some(true) {
        " AND unread = 1"
    } else {
        ""
    };
    // Strictly avoid selecting `raw` BLOB and `body` during list queries.
    let sql = format!(
        "SELECT id, info, unread, starred, sort_ts
         FROM main.messages
         WHERE folder_id COLLATE BINARY = ?1{unread_clause}
         ORDER BY sort_ts DESC, id COLLATE BINARY DESC"
    );
    let mut stmt = conn
        .prepare_cached(&sql)
        .map_err(|_| error_envelope("local_archive", "Local message list failed."))?;
    let filter_needle = query
        .list_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_nfc_lower);
    let filter_attachments = query.filter_attachments == Some(true);

    struct Entry {
        id: String,
        sort_ts: i64,
        sort_key_lower: String,
        row: Value,
    }

    let sort_field = query.sort_by.as_deref().unwrap_or("date");
    let mut items = Vec::new();
    let mut rows = stmt
        .query([folder_id])
        .map_err(|_| error_envelope("local_archive", "Local message list failed."))?;
    while let Some(r) = rows
        .next()
        .map_err(|_| error_envelope("local_archive", "Local message list failed."))?
    {
        let id: String = r.get(0).unwrap_or_default();
        let info_json: String = r.get(1).unwrap_or_else(|_| "{}".into());
        let unread: i64 = r.get(2).unwrap_or(0);
        let starred: i64 = r.get(3).unwrap_or(0);
        let sort_ts: i64 = r.get(4).unwrap_or(0);
        let (projected, info) =
            project_local_message(&id, folder_id, &info_json, None, unread, starred, sort_ts)?;

        if filter_attachments && !has_attachments_flag(&info) {
            continue;
        }
        if let Some(needle) = filter_needle.as_deref() {
            let subj = info_str(&info, "subject");
            let from = info_str(&info, "from");
            let snip = info_str(&info, "snippet");
            let combined = fold_nfc_lower(&format!("{subj}\n{from}\n{snip}"));
            if !combined.contains(needle) {
                continue;
            }
        }
        let sort_key_lower = match sort_field {
            "sender" => fold_nfc_lower(info_str(&info, "from")),
            "subject" => fold_nfc_lower(info_str(&info, "subject")),
            "recipient" => fold_nfc_lower(&first_recipient_text(&info)),
            _ => String::new(),
        };
        items.push(Entry {
            id,
            sort_ts,
            sort_key_lower,
            row: projected,
        });
    }

    let asc = query.sort_direction.as_deref() == Some("asc");
    if sort_field != "date" || asc {
        items.sort_by(|a, b| {
            let ord = match sort_field {
                "sender" | "subject" | "recipient" => a
                    .sort_key_lower
                    .cmp(&b.sort_key_lower)
                    .then_with(|| a.id.cmp(&b.id)),
                _ => a.sort_ts.cmp(&b.sort_ts).then_with(|| a.id.cmp(&b.id)),
            };
            if asc {
                ord
            } else {
                ord.reverse()
            }
        });
    }

    let total = items.len() as i64;
    let limit = query.limit as usize;
    let effective_offset =
        if let Some(reveal_id) = query.reveal_id.as_deref().filter(|s| !s.is_empty()) {
            if let Some(pos) = items.iter().position(|item| item.id == reveal_id) {
                (pos / limit) * limit
            } else {
                query.offset as usize
            }
        } else {
            query.offset as usize
        };

    let page: Vec<Value> = items
        .into_iter()
        .skip(effective_offset)
        .take(limit)
        .map(|entry| entry.row)
        .collect();
    let has_more = ((effective_offset + page.len()) as i64) < total;
    let mut resp = json!({
        "emails": page,
        "total": total,
        "initialSyncDone": true,
        "hasMoreInCache": has_more,
    });
    if query.reveal_id.as_deref().is_some_and(|s| !s.is_empty()) {
        resp["offset"] = json!(effective_offset);
    }
    Ok(resp)
}

fn collect_recipient_strings(info: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    for key in ["to", "cc"] {
        if let Some(arr) = info.get(key).and_then(Value::as_array) {
            for item in arr {
                match item {
                    Value::String(s) => parts.push(s.as_str().to_owned()),
                    Value::Object(obj) => {
                        if let Some(name) = obj.get("name").and_then(Value::as_str) {
                            parts.push(name.to_owned());
                        }
                        if let Some(addr) = obj
                            .get("address")
                            .or_else(|| obj.get("email"))
                            .and_then(Value::as_str)
                        {
                            parts.push(addr.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    parts.join(" ")
}

fn load_connected_account_emails(effects: &dyn PlatformEffects, directory: &Path) -> Vec<String> {
    let Ok(conn) = db::open_mail_db(effects, directory) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare_cached("SELECT email FROM main.accounts") else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok)
        .map(|s| db::bare_address(&s))
        .filter(|s| !s.is_empty())
        .collect()
}

fn info_matches_to_me(info: &Map<String, Value>, own_emails: &[String]) -> bool {
    if info.get("toMe").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if own_emails.is_empty() {
        return false;
    }
    let Some(arr) = info.get("to").and_then(Value::as_array) else {
        return false;
    };
    arr.iter().any(|item| {
        let raw = match item {
            Value::String(s) => Some(s.as_str()),
            Value::Object(obj) => obj
                .get("address")
                .and_then(Value::as_str)
                .or_else(|| obj.get("email").and_then(Value::as_str)),
            _ => None,
        };
        raw.is_some_and(|r| {
            let bare = db::bare_address(r);
            !bare.is_empty() && own_emails.iter().any(|e| e == &bare)
        })
    })
}

pub(crate) fn handle_local_search(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct LocalSearchPayload {
        query: String,
        folder_id: Option<String>,
        date_from: Option<String>,
        date_through: Option<String>,
        filter_to_me: bool,
        sort_by: Option<String>,
        sort_direction: Option<String>,
        include_search_preview: bool,
        limit: Option<f64>,
    }

    let req = LocalSearchPayload::deserialize(payload)
        .map_err(|_| error_envelope("search_invalid", "Invalid search request."))?;
    let (date_from_iso, date_before_iso) =
        db::parse_date_bounds(req.date_from.as_deref(), req.date_through.as_deref())?;

    let Some(conn) = open_local_archive_readonly(effects, directory)? else {
        if req.folder_id.as_deref().is_some_and(|s| !s.is_empty()) {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        }
        return Ok(json!([]));
    };

    if let Some(folder_id) = req.folder_id.as_deref().filter(|s| !s.is_empty()) {
        let exists: bool = conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.folders WHERE id COLLATE BINARY = ?1)",
            )
            .map_err(|_| error_envelope("local_archive", "Search scope query failed."))?
            .query_row([folder_id], |row| row.get(0))
            .map_err(|_| error_envelope("local_archive", "Search scope query failed."))?;
        if !exists {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        }
    }

    let folded_query = fold_nfc_lower(req.query.trim());
    if folded_query.is_empty() {
        return Ok(json!([]));
    }
    let tokens: Vec<&str> = folded_query.split_whitespace().collect();
    let needles: Vec<&str> = if tokens.len() > 1 {
        tokens.clone()
    } else {
        vec![folded_query.as_str()]
    };

    let own_emails = if req.filter_to_me {
        load_connected_account_emails(effects, directory)
    } else {
        Vec::new()
    };

    // Strictly select metadata + body JSON ONLY; never SELECT `raw` BLOB.
    let (sql, folder_param) = match req.folder_id.as_deref().filter(|s| !s.is_empty()) {
        Some(fid) => (
            "SELECT id, folder_id, info, body, unread, starred, sort_ts
             FROM main.messages WHERE folder_id COLLATE BINARY = ?1",
            Some(fid),
        ),
        None => (
            "SELECT id, folder_id, info, body, unread, starred, sort_ts
             FROM main.messages",
            None,
        ),
    };

    struct Hit {
        id: String,
        sort_ts: i64,
        sort_key_lower: String,
        relevance: i64,
        row: Value,
    }

    let sort_field = req.sort_by.as_deref().filter(|s| !s.is_empty());
    let mut hits = Vec::new();
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|_| error_envelope("local_archive", "Local search query failed."))?;
    let mut rows = if let Some(fid) = folder_param {
        stmt.query([fid])
    } else {
        stmt.query([])
    }
    .map_err(|_| error_envelope("local_archive", "Local search query failed."))?;

    while let Some(r) = rows
        .next()
        .map_err(|_| error_envelope("local_archive", "Local search query failed."))?
    {
        let id: String = r.get(0).unwrap_or_default();
        let folder_id: String = r.get(1).unwrap_or_default();
        let info_json: String = r.get(2).unwrap_or_else(|_| "{}".into());
        let body_json: String = r.get(3).unwrap_or_else(|_| "{}".into());
        let unread: i64 = r.get(4).unwrap_or(0);
        let starred: i64 = r.get(5).unwrap_or(0);
        let sort_ts: i64 = r.get(6).unwrap_or(0);

        let (mut projected, info) =
            project_local_message(&id, &folder_id, &info_json, None, unread, starred, sort_ts)?;

        if req.filter_to_me && !info_matches_to_me(&info, &own_emails) {
            continue;
        }
        if date_from_iso.is_some() || date_before_iso.is_some() {
            let date_iso = info_str(&info, "date");
            if date_iso.is_empty() {
                continue;
            }
            if let Some(from) = date_from_iso.as_deref() {
                if date_iso < from {
                    continue;
                }
            }
            if let Some(before) = date_before_iso.as_deref() {
                if date_iso >= before {
                    continue;
                }
            }
        }

        let body_map: Map<String, Value> = serde_json::from_str(&body_json).unwrap_or_default();
        let raw_text_body = body_map
            .get("textBody")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let raw_html_body = body_map
            .get("htmlBody")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let body_plain = if !raw_text_body.trim().is_empty() {
            raw_text_body.to_owned()
        } else if !raw_html_body.trim().is_empty() {
            fts_sync::strip_html_to_text(raw_html_body, fts_sync::MAX_FTS_BODY_CHARS)
        } else {
            String::new()
        };

        let subj = info_str(&info, "subject");
        let from = info_str(&info, "from");
        let snip = info_str(&info, "snippet");
        let recip = collect_recipient_strings(&info);

        let subj_f = fold_nfc_lower(subj);
        let from_f = fold_nfc_lower(from);
        let snip_f = fold_nfc_lower(snip);
        let recip_f = fold_nfc_lower(&recip);
        let body_f = fold_nfc_lower(&body_plain);

        let contains_phrase = subj_f.contains(&folded_query)
            || from_f.contains(&folded_query)
            || snip_f.contains(&folded_query)
            || recip_f.contains(&folded_query)
            || body_f.contains(&folded_query);
        let contains_all_tokens = tokens.len() > 1
            && tokens.iter().all(|tok| {
                subj_f.contains(tok)
                    || from_f.contains(tok)
                    || snip_f.contains(tok)
                    || recip_f.contains(tok)
                    || body_f.contains(tok)
            });

        if !contains_phrase && !contains_all_tokens {
            continue;
        }

        let subj_hit = tokens.iter().any(|t| subj_f.contains(t));
        let from_hit = tokens.iter().any(|t| from_f.contains(t));
        let body_hit = tokens
            .iter()
            .any(|t| body_f.contains(t) || snip_f.contains(t));
        let relevance = (if subj_hit { 6 } else { 0 })
            + (if from_hit { 4 } else { 0 })
            + (if body_hit { 1 } else { 0 });

        if req.include_search_preview {
            let (preview_field, preview_source) = if subj_hit && !subj.trim().is_empty() {
                ("subject", subj)
            } else if from_hit && !from.trim().is_empty() {
                ("sender", from)
            } else if !body_plain.trim().is_empty() {
                ("body", body_plain.as_str())
            } else if !snip.trim().is_empty() {
                ("body", snip)
            } else {
                ("subject", subj)
            };
            let excerpt = build_search_excerpt(preview_source, &needles, PREVIEW_MAX_CHARS);
            if !excerpt.is_empty() {
                projected["searchPreview"] = json!({
                    "field": preview_field,
                    "text": excerpt,
                });
            }
        }

        let sort_key_lower = match sort_field {
            Some("sender") => from_f,
            Some("subject") => subj_f,
            Some("recipient") => fold_nfc_lower(&first_recipient_text(&info)),
            _ => String::new(),
        };

        hits.push(Hit {
            id,
            sort_ts,
            sort_key_lower,
            relevance,
            row: projected,
        });
    }

    let asc = sort_field.is_some() && req.sort_direction.as_deref() == Some("asc");
    hits.sort_by(|a, b| {
        if sort_field.is_none() {
            let rel = b.relevance.cmp(&a.relevance);
            if rel != Ordering::Equal {
                return rel;
            }
        }
        let ord = match sort_field {
            Some("sender") | Some("subject") | Some("recipient") => a
                .sort_key_lower
                .cmp(&b.sort_key_lower)
                .then_with(|| a.id.cmp(&b.id)),
            _ => a.sort_ts.cmp(&b.sort_ts).then_with(|| a.id.cmp(&b.id)),
        };
        if asc {
            ord
        } else {
            ord.reverse()
        }
    });

    let limit = req
        .limit
        .filter(|n| n.is_finite())
        .unwrap_or(100.0)
        .clamp(1.0, 100.0) as usize;
    let results: Vec<Value> = hits.into_iter().take(limit).map(|h| h.row).collect();
    Ok(json!(results))
}

pub(crate) fn local_message_exists(
    effects: &dyn PlatformEffects,
    directory: &Path,
    email_id: &str,
) -> Result<bool, Value> {
    let Some(conn) = open_local_archive_readonly(effects, directory)? else {
        return Ok(false);
    };
    let exists: bool = conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM main.messages WHERE id COLLATE BINARY = ?1)")
        .map_err(|_| error_envelope("local_archive", "Local message check failed."))?
        .query_row([email_id], |row| row.get(0))
        .unwrap_or(false);
    Ok(exists)
}

pub(crate) fn handle_local_open_email(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let email_id = payload["emailId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("email-gone", "That message is no longer in the mailbox."))?;
    let Some(conn) = open_local_archive_readonly(effects, directory)? else {
        return Err(error_envelope(
            "local_archive",
            "That local message is no longer available.",
        ));
    };
    let row: Option<(String, String, i64, i64, String, i64)> = conn
        .prepare_cached(
            "SELECT folder_id, info, unread, starred, body, sort_ts
             FROM main.messages WHERE id COLLATE BINARY = ?1",
        )
        .map_err(|_| error_envelope("local_archive", "Local message query failed."))?
        .query_row([email_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .optional()
        .map_err(|_| error_envelope("local_archive", "Local message query failed."))?;
    let Some((folder_id, info_json, unread, starred, body_json, sort_ts)) = row else {
        return Err(error_envelope(
            "local_archive",
            "That local message is no longer available.",
        ));
    };
    let (email, _) = project_local_message(
        email_id,
        &folder_id,
        &info_json,
        Some(&body_json),
        unread,
        starred,
        sort_ts,
    )?;
    Ok(json!({
        "email": email,
        "isThread": false,
        "threadMessages": [],
    }))
}

pub(crate) fn handle_local_read_cached_body(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    if payload.get("contextOwners").is_some() {
        return Err(error_envelope(
            "invalid_context",
            "This reviewed message action is invalid. Close it and review the messages again.",
        ));
    }
    let opened = handle_local_open_email(effects, directory, payload)?;
    if payload["bodyEpoch"].as_i64() != Some(0) {
        return Err(error_envelope(
            "message_changed",
            "The mailbox connection changed. Reopen the message.",
        ));
    }
    Ok(json!({ "email": opened["email"] }))
}
