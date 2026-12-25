use std::{
    cmp::Ordering,
    collections::HashSet,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
    sync::{atomic::Ordering as AtomicOrdering, OnceLock},
    time::{Duration, Instant},
};

use morrow_attachment_store::{
    eml_preview, filename, fs_nofollow, preview, requests, save_list::TransferBudget,
    saved_location::FileIdentity, store, zip_pack, FILE_BYTES,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_storage_core::{MailDbEngine, ReadLane};
use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::{db, error_envelope, fts_sync, PlatformEffects, LOCAL_FOLDERS_DB};

pub const LOCAL_ACCOUNT_ID: &str = "__morrow_local__";
const ARCHIVE_FOLDER_ID: &str = "local-folder:archive";
const TRASH_FOLDER_ID: &str = "local-folder:trash";
const READONLY_BUSY_TIMEOUT_MS: u64 = 2_500;
const READONLY_CACHE_SIZE_KIB: i64 = -16_384;
const PREVIEW_MAX_CHARS: usize = 240;
const MAX_LOCAL_LEAF_BYTES: usize = 240;

fn controls_re() -> &'static Regex {
    static CONTROLS: OnceLock<Regex> = OnceLock::new();
    CONTROLS.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}]").expect("control and format categories"))
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c| {
        matches!(
            c,
            '\u{9}'..='\u{d}'
                | ' '
                | '\u{a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

fn is_windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let lower = stem.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) || lower
        .strip_prefix("com")
        .or_else(|| lower.strip_prefix("lpt"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn trim_to_utf8_bytes(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn sanitize_local_leaf(raw_name: &str, max_bytes: usize) -> String {
    let clean = controls_re().replace_all(raw_name, "");
    let basename = filename::PathStyle::Windows
        .basename(&clean)
        .replace(['<', '>', ':', '"', '|', '?', '*'], "_");
    let mut name = js_trim(&basename).trim_end_matches(['.', ' ']).to_owned();
    if name.is_empty() {
        name = "attachment".into();
    }
    if is_windows_device_name(&name) {
        name.insert(0, '_');
    }
    let dot = name
        .rfind('.')
        .filter(|&i| i > 0 && name.len() - i <= 16)
        .unwrap_or(name.len());
    let (stem, extension) = (&name[..dot], &name[dot..]);
    let room = max_bytes.saturating_sub(extension.len());
    let clipped = |limit: usize| {
        let part = trim_to_utf8_bytes(stem, limit).trim_end_matches(['.', ' ']);
        if part.is_empty() {
            trim_to_utf8_bytes("attachment", limit)
        } else {
            part
        }
    };
    let candidate = format!("{}{extension}", clipped(room));
    let out = if is_windows_device_name(&candidate) {
        format!("_{}{extension}", clipped(room.saturating_sub(1)))
    } else {
        candidate
    };
    if out.is_empty() {
        "attachment".into()
    } else {
        out
    }
}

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

fn is_single_link_open_handle_meta(meta: &fs::Metadata) -> bool {
    if db::is_reparse_or_symlink_meta(meta) || !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // nlink == 0 occurs when an active writer unlinks a transient rollback journal while open.
        if meta.nlink() > 1 {
            return false;
        }
    }
    true
}

fn local_sidecar_error() -> Value {
    error_envelope(
        "mail_sidecar",
        "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
    )
}

fn check_local_archive_sidecars_once(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<(), (Value, bool)> {
    for (suffix, journal) in [
        (".journal", true),
        (".journal.pending", true),
        (".live", false),
        (".tmp", false),
        ("-journal", false),
        ("-wal", false),
        ("-shm", false),
    ] {
        let sidecar_name = format!("{LOCAL_FOLDERS_DB}{suffix}");
        let path = directory.join(&sidecar_name);
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                #[cfg(windows)]
                if suffix == "-journal" && err.kind() == io::ErrorKind::PermissionDenied {
                    return Err((local_sidecar_error(), true));
                }
                let _ = err;
                return Err((local_sidecar_error(), false));
            }
            Ok(meta) => {
                if !is_single_link_open_handle_meta(&meta) {
                    return Err((local_sidecar_error(), false));
                }
            }
        }

        match effects.open_regular_profile_file(directory, &sidecar_name) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                let transient_unlinked = suffix == "-journal"
                    && err.kind() == io::ErrorKind::InvalidInput
                    && fs::symlink_metadata(&path)
                        .is_err_and(|meta_err| meta_err.kind() == io::ErrorKind::NotFound);
                let transient =
                    suffix == "-journal" && (is_sharing_violation(&err) || transient_unlinked);
                return Err((local_sidecar_error(), transient));
            }
            Ok(file) => {
                let handle_ok = file
                    .metadata()
                    .is_ok_and(|meta| is_single_link_open_handle_meta(&meta));
                if !handle_ok {
                    return Err((local_sidecar_error(), false));
                }
                match fs::symlink_metadata(&path) {
                    Ok(meta) if is_single_link_open_handle_meta(&meta) => {}
                    Ok(_) => return Err((local_sidecar_error(), false)),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    #[cfg(windows)]
                    Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                        return Err((local_sidecar_error(), suffix == "-journal"));
                    }
                    Err(_) => return Err((local_sidecar_error(), false)),
                }
                if journal {
                    if file.metadata().is_ok_and(|m| m.len() == 0) {
                        continue;
                    }
                    return Err((
                        error_envelope(
                            "mail_journal",
                            "The mail journal needs replay before the mailbox can be read.",
                        ),
                        false,
                    ));
                }
                // Background MBOX/EML imports write local-folders.sqlite using DELETE journal mode,
                // creating a legitimate regular single-link non-symlink `-journal` sidecar.
                // WAL/SHM/temp sidecars and symlink/hardlink journals remain strictly rejected.
                if suffix == "-journal" {
                    continue;
                }
                return Err((local_sidecar_error(), false));
            }
        }
    }
    Ok(())
}

fn check_local_archive_sidecars(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<(), Value> {
    let start = Instant::now();
    let max_wait = Duration::from_millis(READONLY_BUSY_TIMEOUT_MS);
    let mut delay = Duration::from_millis(10);
    loop {
        match check_local_archive_sidecars_once(effects, directory) {
            Ok(()) => return Ok(()),
            Err((_, true)) if start.elapsed() < max_wait => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            Err((err, _)) => return Err(err),
        }
    }
}

fn open_local_archive_connection(
    effects: &dyn PlatformEffects,
    directory: &Path,
    flags: OpenFlags,
) -> Result<Option<Connection>, Value> {
    check_local_archive_sidecars(effects, directory)?;

    let start = Instant::now();
    let max_wait = Duration::from_millis(READONLY_BUSY_TIMEOUT_MS);
    let mut delay = Duration::from_millis(10);
    loop {
        match effects.open_regular_profile_file(directory, LOCAL_FOLDERS_DB) {
            Ok(file) => {
                drop(file);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) if is_sharing_violation(&err) && start.elapsed() < max_wait => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            Err(_) => {
                return Err(error_envelope(
                    "local_archive",
                    "Local archive database is unavailable.",
                ));
            }
        }
    }

    let db_path = directory.join(LOCAL_FOLDERS_DB);
    let meta = fs::symlink_metadata(&db_path)
        .map_err(|_| error_envelope("local_archive", "Local archive database is unavailable."))?;
    if db::is_reparse_or_symlink_meta(&meta) || !meta.is_file() {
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
    let open_start = Instant::now();
    let mut open_delay = Duration::from_millis(10);
    let conn = loop {
        match Connection::open_with_flags(&canon_db, flags) {
            Ok(conn) => break conn,
            Err(err)
                if matches!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::CannotOpen)
                ) && open_start.elapsed() < max_wait =>
            {
                std::thread::sleep(open_delay);
                open_delay = (open_delay * 2).min(Duration::from_millis(50));
            }
            Err(_) => {
                return Err(error_envelope(
                    "local_archive",
                    "Local archive could not be opened.",
                ));
            }
        }
    };
    conn.busy_timeout(Duration::from_millis(READONLY_BUSY_TIMEOUT_MS))
        .map_err(|_| error_envelope("local_archive", "Local archive busy timeout failed."))?;
    Ok(Some(conn))
}

pub(crate) fn open_local_archive_readonly(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Option<Connection>, Value> {
    let Some(conn) = open_local_archive_connection(
        effects,
        directory,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?
    else {
        return Ok(None);
    };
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

fn has_non_inline_attachments(info: &Map<String, Value>, att_slice: &[Value]) -> bool {
    if !att_slice.is_empty() {
        return !db::attachments_slice_is_only_inline(att_slice);
    }
    info.get("hasAttachments").and_then(Value::as_bool) == Some(true)
}

fn info_str<'a>(info: &'a Map<String, Value>, key: &str) -> &'a str {
    info.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[allow(dead_code)]
pub(crate) fn handle_local_list_from_cache(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    handle_local_list_from_cache_with_engine(
        effects,
        directory,
        db::SidecarMode::StrictSynthetic,
        None,
        payload,
    )
}

pub(crate) fn handle_local_list_from_cache_with_engine(
    effects: &dyn PlatformEffects,
    directory: &Path,
    sidecar_mode: db::SidecarMode,
    mail_engine: Option<&MailDbEngine>,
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
        #[serde(default, rename = "filterToMe")]
        filter_to_me: bool,
        filter_attachments: Option<bool>,
        #[serde(default, alias = "attachment_kind")]
        attachment_kind: Option<String>,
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
    let filter_needle = query
        .list_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_nfc_lower);
    let filter_attachments = query.filter_attachments == Some(true);
    let attachment_kind = db::parse_attachment_kind(query.attachment_kind.as_deref())
        .map_err(|msg| error_envelope("invalid_list", msg))?;

    let sort_field = query.sort_by.as_deref().unwrap_or("date");
    let asc = query.sort_direction.as_deref() == Some("asc");
    let has_reveal_id = query.reveal_id.as_deref().is_some_and(|s| !s.is_empty());
    let use_sql_paging = sort_field == "date"
        && !asc
        && !query.filter_to_me
        && !filter_attachments
        && attachment_kind.is_none()
        && filter_needle.is_none()
        && !has_reveal_id;

    if use_sql_paging {
        let count_sql = format!(
            "SELECT COUNT(*)
             FROM main.messages
             WHERE folder_id COLLATE BINARY = ?1{unread_clause}"
        );
        let total: i64 = conn
            .prepare_cached(&count_sql)
            .map_err(|_| error_envelope("local_archive", "Local message list failed."))?
            .query_row([folder_id], |row| row.get(0))
            .map_err(|_| error_envelope("local_archive", "Local message list failed."))?;

        let offset_i64 = i64::from(query.offset);
        let limit_i64 = i64::from(query.limit);
        let mut page = Vec::new();
        if offset_i64 < total {
            // Strictly avoid selecting `raw` BLOB and `body` during list queries.
            let page_sql = format!(
                "SELECT id, info, unread, starred, sort_ts
                 FROM main.messages
                 WHERE folder_id COLLATE BINARY = ?1{unread_clause}
                 ORDER BY sort_ts DESC, id COLLATE BINARY DESC
                 LIMIT ?2 OFFSET ?3"
            );
            let mut stmt = conn
                .prepare_cached(&page_sql)
                .map_err(|_| error_envelope("local_archive", "Local message list failed."))?;
            let mut rows = stmt
                .query(params![folder_id, limit_i64, offset_i64])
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
                let (projected, _) = project_local_message(
                    &id,
                    folder_id,
                    &info_json,
                    None,
                    unread,
                    starred,
                    sort_ts,
                )?;
                page.push(projected);
            }
        }
        let has_more = offset_i64.saturating_add(page.len() as i64) < total;
        return Ok(json!({
            "emails": page,
            "total": total,
            "initialSyncDone": true,
            "hasMoreInCache": has_more,
        }));
    }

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
    let own_emails = if query.filter_to_me {
        load_connected_account_emails_with_engine(effects, directory, sidecar_mode, mail_engine)
    } else {
        Vec::new()
    };

    struct Entry {
        id: String,
        sort_ts: i64,
        sort_key_lower: String,
        row: Value,
    }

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
        let (mut projected, info) =
            project_local_message(&id, folder_id, &info_json, None, unread, starred, sort_ts)?;

        if query.filter_to_me && !info_matches_to_me(&info, &own_emails) {
            continue;
        }

        let att_slice = info
            .get("attachments")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if let Some(kind) = attachment_kind {
            let ok = if kind == db::AttachmentKindFilter::All {
                has_non_inline_attachments(&info, att_slice)
            } else {
                db::attachments_slice_matches_kind(att_slice, kind)
            };
            if !ok {
                continue;
            }
        } else if filter_attachments && !has_non_inline_attachments(&info, att_slice) {
            continue;
        }
        if let Some(needle) = filter_needle.as_deref() {
            let subj = info_str(&info, "subject");
            let from = info_str(&info, "from");
            let snip = info_str(&info, "snippet");
            let text_hit = db::literal_contains_folded(subj, needle)
                || db::literal_contains_folded(from, needle)
                || db::literal_contains_folded(snip, needle);
            let matched_atts = db::matched_attachment_filenames(att_slice, &[needle], needle);
            if !text_hit && matched_atts.is_empty() {
                continue;
            }
            if !matched_atts.is_empty() {
                projected["matchedAttachments"] = json!(matched_atts);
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

fn collect_account_emails_from_conn(conn: &Connection) -> Vec<String> {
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

fn load_connected_account_emails_with_engine(
    effects: &dyn PlatformEffects,
    directory: &Path,
    sidecar_mode: db::SidecarMode,
    mail_engine: Option<&MailDbEngine>,
) -> Vec<String> {
    if let Some(engine) = mail_engine {
        return engine
            .read(ReadLane::Pooled, None, |conn| {
                Ok(collect_account_emails_from_conn(conn))
            })
            .unwrap_or_default();
    }
    if sidecar_mode == db::SidecarMode::LiveSqlite {
        return Vec::new();
    }
    let Ok(conn) = db::open_mail_db_with_mode(effects, directory, sidecar_mode) else {
        return Vec::new();
    };
    collect_account_emails_from_conn(&conn)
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

#[cfg(test)]
thread_local! {
    static LAST_SEARCH_BODY_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn extract_body_plain(body_map: &Map<String, Value>) -> String {
    let raw_text_body = body_map
        .get("textBody")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let raw_html_body = body_map
        .get("htmlBody")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !raw_text_body.trim().is_empty() {
        raw_text_body.to_owned()
    } else if !raw_html_body.trim().is_empty() {
        fts_sync::strip_html_to_text(raw_html_body, fts_sync::MAX_FTS_BODY_CHARS)
    } else {
        String::new()
    }
}

fn join_non_inline_attachment_names_folded(att_slice: &[Value]) -> String {
    fold_nfc_lower(
        &att_slice
            .iter()
            .filter_map(Value::as_object)
            .filter(|obj| !db::is_inline_cid_or_signature_image(obj))
            .filter_map(|obj| {
                obj.get("filename")
                    .or_else(|| obj.get("name"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn ensure_local_search_body<'a>(
    body_stmt: &mut rusqlite::CachedStatement<'_>,
    msg_id: &str,
    slot: &'a mut Option<Map<String, Value>>,
) -> Result<&'a Map<String, Value>, Value> {
    if slot.is_none() {
        #[cfg(test)]
        LAST_SEARCH_BODY_LOADS.with(|c| c.set(c.get() + 1));
        let body_json: Option<String> = body_stmt
            .query_row([msg_id], |row| {
                Ok(row.get::<_, String>(0).unwrap_or_else(|_| "{}".into()))
            })
            .optional()
            .map_err(|_| error_envelope("local_archive", "Local search query failed."))?;
        let parsed = body_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Map<String, Value>>(s).ok())
            .unwrap_or_default();
        *slot = Some(parsed);
    }
    Ok(slot.as_ref().expect("body map populated"))
}

#[allow(dead_code)]
pub(crate) fn handle_local_search(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    handle_local_search_with_engine(
        effects,
        directory,
        db::SidecarMode::StrictSynthetic,
        None,
        payload,
    )
}

pub(crate) fn handle_local_search_with_engine(
    effects: &dyn PlatformEffects,
    directory: &Path,
    sidecar_mode: db::SidecarMode,
    mail_engine: Option<&MailDbEngine>,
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
        filter_attachments: bool,
        #[serde(alias = "attachment_kind")]
        attachment_kind: Option<String>,
        sort_by: Option<String>,
        sort_direction: Option<String>,
        include_search_preview: bool,
        limit: Option<f64>,
    }

    let req = LocalSearchPayload::deserialize(payload)
        .map_err(|_| error_envelope("search_invalid", "Invalid search request."))?;
    let attachment_kind = db::parse_attachment_kind(req.attachment_kind.as_deref())
        .map_err(|msg| error_envelope("search_invalid", msg))?;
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
        load_connected_account_emails_with_engine(effects, directory, sidecar_mode, mail_engine)
    } else {
        Vec::new()
    };

    #[cfg(test)]
    LAST_SEARCH_BODY_LOADS.with(|c| c.set(0));

    // Select metadata only in the main scan; defer loading `body` until filters
    // pass and body matching, relevance scoring, or preview extraction requires it.
    // Never SELECT `raw` BLOB.
    let (sql, folder_param) = match req.folder_id.as_deref().filter(|s| !s.is_empty()) {
        Some(fid) => (
            "SELECT id, folder_id, info, unread, starred, sort_ts
             FROM main.messages WHERE folder_id COLLATE BINARY = ?1",
            Some(fid),
        ),
        None => (
            "SELECT id, folder_id, info, unread, starred, sort_ts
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
    let mut body_stmt = conn
        .prepare_cached("SELECT body FROM main.messages WHERE id COLLATE BINARY = ?1")
        .map_err(|_| error_envelope("local_archive", "Local search query failed."))?;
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
        let unread: i64 = r.get(3).unwrap_or(0);
        let starred: i64 = r.get(4).unwrap_or(0);
        let sort_ts: i64 = r.get(5).unwrap_or(0);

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

        let info_atts = info.get("attachments").and_then(Value::as_array);
        let info_has_non_empty_atts = info_atts.is_some_and(|a| !a.is_empty());
        let info_definitively_no_atts =
            info.get("hasAttachments").and_then(Value::as_bool) == Some(false)
                && info_atts.is_none_or(Vec::is_empty);
        let mut attachments_resolved = info_has_non_empty_atts || info_definitively_no_atts;
        let mut body_map_opt: Option<Map<String, Value>> = None;

        if attachment_kind.is_some() || req.filter_attachments {
            if !attachments_resolved {
                ensure_local_search_body(&mut body_stmt, &id, &mut body_map_opt)?;
                attachments_resolved = true;
            }
            let att_slice = info_atts
                .filter(|a| !a.is_empty())
                .or_else(|| {
                    body_map_opt
                        .as_ref()
                        .and_then(|m| m.get("attachments"))
                        .and_then(Value::as_array)
                })
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if let Some(kind) = attachment_kind {
                let ok = if kind == db::AttachmentKindFilter::All {
                    has_non_inline_attachments(&info, att_slice)
                } else {
                    db::attachments_slice_matches_kind(att_slice, kind)
                };
                if !ok {
                    continue;
                }
            } else if req.filter_attachments && !has_non_inline_attachments(&info, att_slice) {
                continue;
            }
        }

        let subj = info_str(&info, "subject");
        let from = info_str(&info, "from");
        let snip = info_str(&info, "snippet");
        let recip = collect_recipient_strings(&info);

        let subj_f = fold_nfc_lower(subj);
        let from_f = fold_nfc_lower(from);
        let snip_f = fold_nfc_lower(snip);
        let recip_f = fold_nfc_lower(&recip);

        let initial_att_slice = info_atts
            .filter(|a| !a.is_empty())
            .or_else(|| {
                body_map_opt
                    .as_ref()
                    .and_then(|m| m.get("attachments"))
                    .and_then(Value::as_array)
            })
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut matched_atts =
            db::matched_attachment_filenames(initial_att_slice, &tokens, &folded_query);
        let mut att_names_joined_f = join_non_inline_attachment_names_folded(initial_att_slice);

        let meta_contains_phrase = subj_f.contains(&folded_query)
            || from_f.contains(&folded_query)
            || snip_f.contains(&folded_query)
            || recip_f.contains(&folded_query)
            || att_names_joined_f.contains(&folded_query);
        let meta_contains_all_tokens = tokens.len() > 1
            && tokens.iter().all(|tok| {
                subj_f.contains(tok)
                    || from_f.contains(tok)
                    || snip_f.contains(tok)
                    || recip_f.contains(tok)
                    || att_names_joined_f.contains(tok)
            });

        let mut body_plain_opt: Option<String> = None;
        let mut body_f_opt: Option<String> = None;

        if !meta_contains_phrase && !meta_contains_all_tokens {
            let body_map = ensure_local_search_body(&mut body_stmt, &id, &mut body_map_opt)?;
            if !attachments_resolved {
                let body_atts = body_map
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if !body_atts.is_empty() {
                    matched_atts =
                        db::matched_attachment_filenames(body_atts, &tokens, &folded_query);
                    att_names_joined_f = join_non_inline_attachment_names_folded(body_atts);
                }
            }
            let body_plain = extract_body_plain(body_map);
            let body_f = fold_nfc_lower(&body_plain);
            let contains_phrase = body_f.contains(&folded_query)
                || att_names_joined_f.contains(&folded_query);
            let contains_all_tokens = tokens.len() > 1
                && tokens.iter().all(|tok| {
                    subj_f.contains(tok)
                        || from_f.contains(tok)
                        || snip_f.contains(tok)
                        || recip_f.contains(tok)
                        || body_f.contains(tok)
                        || att_names_joined_f.contains(tok)
                });
            if !contains_phrase && !contains_all_tokens {
                continue;
            }
            body_plain_opt = Some(body_plain);
            body_f_opt = Some(body_f);
        } else if !attachments_resolved {
            let body_map = ensure_local_search_body(&mut body_stmt, &id, &mut body_map_opt)?;
            let body_atts = body_map
                .get("attachments")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if !body_atts.is_empty() {
                matched_atts = db::matched_attachment_filenames(body_atts, &tokens, &folded_query);
            }
        }

        if !matched_atts.is_empty() {
            projected["matchedAttachments"] = json!(matched_atts);
        }

        let subj_hit = tokens.iter().any(|t| subj_f.contains(t));
        let from_hit = tokens.iter().any(|t| from_f.contains(t));
        let snip_hit = tokens.iter().any(|t| snip_f.contains(t));
        let att_hit = !matched_atts.is_empty();

        let need_body_for_relevance = sort_field.is_none() && !snip_hit;
        let need_body_for_preview = req.include_search_preview
            && !(subj_hit && !subj.trim().is_empty())
            && !(from_hit && !from.trim().is_empty());
        let need_body_folded = need_body_for_relevance
            || (req.include_search_preview && !subj_hit && !from_hit && !snip_hit && att_hit);

        if (need_body_for_relevance || need_body_for_preview) && body_plain_opt.is_none() {
            let body_map = ensure_local_search_body(&mut body_stmt, &id, &mut body_map_opt)?;
            body_plain_opt = Some(extract_body_plain(body_map));
        }
        if need_body_folded && body_f_opt.is_none() {
            body_f_opt = Some(fold_nfc_lower(body_plain_opt.as_deref().unwrap_or_default()));
        }

        let body_hit = snip_hit
            || body_f_opt
                .as_deref()
                .is_some_and(|bf| tokens.iter().any(|t| bf.contains(t)));
        let relevance = (if subj_hit { 6 } else { 0 })
            + (if from_hit { 4 } else { 0 })
            + (if att_hit { 2 } else { 0 })
            + (if body_hit { 1 } else { 0 });

        if req.include_search_preview {
            if !subj_hit && !from_hit && !body_hit && att_hit {
                projected["searchPreview"] = json!({
                    "field": "attachment",
                    "text": db::truncate_attachment_preview(&matched_atts, PREVIEW_MAX_CHARS),
                });
            } else {
                let body_plain = body_plain_opt.as_deref().unwrap_or_default();
                let (preview_field, preview_source) = if subj_hit && !subj.trim().is_empty() {
                    ("subject", subj)
                } else if from_hit && !from.trim().is_empty() {
                    ("sender", from)
                } else if !body_plain.trim().is_empty() {
                    ("body", body_plain)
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

pub(crate) fn read_local_receipt_email(
    effects: &dyn PlatformEffects,
    directory: &Path,
    email_id: &str,
) -> Result<morrow_receipt_pdf::document::Email, Value> {
    if email_id.trim().is_empty() {
        return Err(error_envelope(
            "email-gone",
            "That local message is no longer available.",
        ));
    }
    let Some(conn) = open_local_archive_readonly(effects, directory)? else {
        return Err(error_envelope(
            "email-gone",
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
            "email-gone",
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
    let html_body = email["htmlBody"].as_str().map(str::to_owned);
    let text_body = email["textBody"].as_str().map(str::to_owned);
    let has_body = email
        .get("hasBody")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            html_body.as_deref().is_some_and(|s| !s.is_empty())
                || text_body.as_deref().is_some_and(|s| !s.is_empty())
        });
    let body_complete = email
        .get("bodyComplete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Ok(morrow_receipt_pdf::document::Email {
        subject: email["subject"].as_str().map(str::to_owned),
        from_address: email["fromAddress"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| email["from"].as_str())
            .map(str::to_owned),
        date: email["date"].as_str().map(str::to_owned),
        html_body,
        text_body,
        has_body,
        body_complete,
        body_warning: email["bodyWarning"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        encoding_warning: email["encodingWarning"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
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

fn open_local_archive_rw(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Option<Connection>, Value> {
    let Some(conn) = open_local_archive_connection(
        effects,
        directory,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?
    else {
        return Ok(None);
    };
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|_| error_envelope("local_archive", "Local archive security policy failed."))?;
    Ok(Some(conn))
}

fn map_att_err(err: morrow_attachment_store::Error) -> Value {
    error_envelope(err.code, err.message)
}

fn collect_local_batch_items(is_single: bool, payload: &Value) -> Vec<(Option<String>, String)> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    if is_single {
        if let Some(id) = payload
            .get("emailId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let acc = payload
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            items.push((acc, id.to_owned()));
        }
        return items;
    }
    if let Some(arr) = payload.get("items").and_then(Value::as_array) {
        for item in arr {
            let acc = item
                .get("accountId")
                .or_else(|| payload.get("accountId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(id) = item
                .get("emailId")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if seen.insert(id.to_owned()) {
                    items.push((acc, id.to_owned()));
                }
            }
        }
    }
    items
}

pub(crate) fn handle_local_mark_read(
    effects: &dyn PlatformEffects,
    directory: &Path,
    channel: &str,
    payload: &Value,
) -> Result<(Value, Vec<String>), Value> {
    let is_single = channel == "mail:markRead";
    let restore_read = channel == "mail:markReadBatch"
        && payload.get("restoreRead").and_then(Value::as_bool) == Some(true);
    let target_unread: i64 = if restore_read {
        1
    } else if is_single {
        let Some(is_read) = payload.get("isRead").and_then(Value::as_bool) else {
            return Err(error_envelope(
                "flags",
                "Read state needs a true or false value.",
            ));
        };
        i64::from(!is_read)
    } else {
        if payload
            .get("isRead")
            .is_some_and(|v| !v.is_null() && !v.is_boolean())
        {
            return Err(error_envelope(
                "flags",
                "Read state needs a true or false value.",
            ));
        }
        let is_read = payload
            .get("isRead")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        i64::from(!is_read)
    };

    let targets = collect_local_batch_items(is_single, payload);
    if is_single && targets.is_empty() {
        return Err(error_envelope(
            "email-gone",
            "That message is no longer in the mailbox.",
        ));
    }
    if targets.is_empty() {
        return Err(error_envelope("invalid", "Select at least one message."));
    }

    let mut conn = open_local_archive_rw(effects, directory)?
        .ok_or_else(|| error_envelope("email-gone", "That message is no longer in the mailbox."))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| error_envelope("local_archive", "Local archive transaction failed."))?;

    let mut outcomes = Vec::with_capacity(targets.len());
    let mut updated_ids = Vec::new();
    let mut touched_folders = Vec::new();

    for (acct_hint, id) in targets {
        if acct_hint
            .as_deref()
            .is_some_and(|a| !a.is_empty() && a != LOCAL_ACCOUNT_ID)
        {
            outcomes.push(json!({
                "id": id,
                "status": "failed",
                "kind": "read",
                "error": "That message is no longer in this mailbox.",
            }));
            continue;
        }
        let existing: Option<(String, i64, i64)> = tx
            .query_row(
                "SELECT folder_id, unread, starred FROM main.messages WHERE id COLLATE BINARY = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| error_envelope("local_archive", "Local archive query failed."))?;
        let Some((folder_id, prior_unread, starred)) = existing else {
            if is_single {
                return Err(error_envelope(
                    "email-gone",
                    "That message is no longer in the mailbox.",
                ));
            }
            outcomes.push(json!({
                "id": id,
                "status": "failed",
                "kind": "read",
                "error": "Message or account is no longer available.",
            }));
            continue;
        };
        tx.execute(
            "UPDATE main.messages SET unread = ?1 WHERE id COLLATE BINARY = ?2",
            params![target_unread, &id],
        )
        .map_err(|_| error_envelope("local_archive", "Local archive write failed."))?;
        updated_ids.push(id.clone());
        if !touched_folders.contains(&folder_id) {
            touched_folders.push(folder_id.clone());
        }
        outcomes.push(json!({
            "id": id,
            "status": "completed",
            "kind": "read",
            "readUndoable": prior_unread != 0 && target_unread == 0,
            "projection": {
                "id": id,
                "accountId": LOCAL_ACCOUNT_ID,
                "folderId": folder_id,
                "unread": target_unread != 0,
                "isRead": target_unread == 0,
                "isStarred": starred != 0,
            }
        }));
    }

    tx.commit()
        .map_err(|_| error_envelope("local_archive", "Local archive commit failed."))?;
    let mut res = json!({
        "pending": [],
        "outcomes": outcomes,
        "opIds": [],
        "updatedIds": updated_ids,
    });
    if is_single {
        res["unread"] = json!(target_unread != 0);
        res["isRead"] = json!(target_unread == 0);
    }
    Ok((res, touched_folders))
}

pub(crate) fn handle_local_toggle_star(
    effects: &dyn PlatformEffects,
    directory: &Path,
    channel: &str,
    payload: &Value,
) -> Result<(Value, Vec<String>), Value> {
    let is_single = channel == "mail:toggleStar";
    if payload
        .get("isStarred")
        .is_some_and(|v| !v.is_null() && !v.is_boolean())
    {
        return Err(error_envelope("flags", "Star needs a true or false value."));
    }
    let explicit_star = payload.get("isStarred").and_then(Value::as_bool);
    if !is_single && explicit_star.is_none() {
        return Err(error_envelope("flags", "Star needs a true or false value."));
    }

    let targets = collect_local_batch_items(is_single, payload);
    if is_single && targets.is_empty() {
        return Err(error_envelope(
            "email-gone",
            "That message is no longer in the mailbox.",
        ));
    }
    if targets.is_empty() {
        return Err(error_envelope("invalid", "Select at least one message."));
    }

    let mut conn = open_local_archive_rw(effects, directory)?
        .ok_or_else(|| error_envelope("email-gone", "That message is no longer in the mailbox."))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| error_envelope("local_archive", "Local archive transaction failed."))?;

    let mut outcomes = Vec::with_capacity(targets.len());
    let mut updated_ids = Vec::new();
    let mut touched_folders = Vec::new();
    let mut single_starred = explicit_star.unwrap_or(false);

    for (acct_hint, id) in targets {
        if acct_hint
            .as_deref()
            .is_some_and(|a| !a.is_empty() && a != LOCAL_ACCOUNT_ID)
        {
            outcomes.push(json!({
                "id": id,
                "status": "failed",
                "kind": "star",
                "error": "That message is no longer in this mailbox.",
            }));
            continue;
        }
        let existing: Option<(String, i64, i64)> = tx
            .query_row(
                "SELECT folder_id, unread, starred FROM main.messages WHERE id COLLATE BINARY = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| error_envelope("local_archive", "Local archive query failed."))?;
        let Some((folder_id, unread, prior_starred)) = existing else {
            if is_single {
                return Err(error_envelope(
                    "email-gone",
                    "That message is no longer in the mailbox.",
                ));
            }
            outcomes.push(json!({
                "id": id,
                "status": "failed",
                "kind": "star",
                "error": "Message or account is no longer available.",
            }));
            continue;
        };
        let next_starred = explicit_star.unwrap_or(prior_starred == 0);
        single_starred = next_starred;
        let next_val = i64::from(next_starred);
        tx.execute(
            "UPDATE main.messages SET starred = ?1 WHERE id COLLATE BINARY = ?2",
            params![next_val, &id],
        )
        .map_err(|_| error_envelope("local_archive", "Local archive write failed."))?;
        updated_ids.push(id.clone());
        if !touched_folders.contains(&folder_id) {
            touched_folders.push(folder_id.clone());
        }
        outcomes.push(json!({
            "id": id,
            "status": "completed",
            "kind": "star",
            "projection": {
                "id": id,
                "accountId": LOCAL_ACCOUNT_ID,
                "folderId": folder_id,
                "unread": unread != 0,
                "isRead": unread == 0,
                "isStarred": next_starred,
            }
        }));
    }

    tx.commit()
        .map_err(|_| error_envelope("local_archive", "Local archive commit failed."))?;
    let mut res = json!({
        "pending": [],
        "outcomes": outcomes,
        "opIds": [],
        "updatedIds": updated_ids,
    });
    if is_single {
        res["isStarred"] = json!(single_starred);
    }
    Ok((res, touched_folders))
}

struct LocalMessageAttachmentSource {
    folder_id: String,
    subject: String,
    attachments: Vec<Value>,
}

fn load_local_message_attachments(
    conn: &Connection,
    email_id: &str,
) -> Result<LocalMessageAttachmentSource, Value> {
    let row: Option<(String, String)> = conn
        .prepare_cached("SELECT folder_id, info FROM main.messages WHERE id COLLATE BINARY = ?1")
        .map_err(|_| error_envelope("local_archive", "Local message query failed."))?
        .query_row([email_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(|_| error_envelope("local_archive", "Local message query failed."))?;
    let Some((folder_id, info_json)) = row else {
        return Err(error_envelope(
            "not-found",
            "That attachment is no longer available.",
        ));
    };
    let info: Value = serde_json::from_str(&info_json).map_err(|_| {
        error_envelope(
            "local_archive",
            "Local message metadata verification failed.",
        )
    })?;
    let subject = info["subject"].as_str().unwrap_or("").to_owned();
    let attachments = info
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(LocalMessageAttachmentSource {
        folder_id,
        subject,
        attachments,
    })
}

fn read_local_attachment_blob(
    conn: &Connection,
    email_id: &str,
    attachment_id: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, Value> {
    if attachment_id.is_empty() {
        return Err(error_envelope(
            "not-found",
            "That attachment is no longer available.",
        ));
    }
    let opt_bytes: Option<Option<Vec<u8>>> = conn
        .prepare_cached(
            "SELECT CASE WHEN length(data) <= ?3 THEN data END
             FROM main.attachments
             WHERE message_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
             LIMIT 1",
        )
        .map_err(|_| error_envelope("local_archive", "Local attachment query failed."))?
        .query_row(params![email_id, attachment_id, max_bytes as i64], |r| {
            r.get(0)
        })
        .optional()
        .map_err(|_| error_envelope("local_archive", "Local attachment query failed."))?;
    let opt = opt_bytes
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    opt.ok_or_else(|| {
        error_envelope(
            "too-large",
            "This attachment exceeds the maximum allowed size.",
        )
    })
}

fn resolve_local_save_target(payload: &Value, default_filename: &str) -> Result<PathBuf, Value> {
    if let Some(target_str) = payload
        .get("targetPath")
        .or_else(|| payload.get("path"))
        .or_else(|| payload.get("filePath"))
        .and_then(Value::as_str)
    {
        let p = PathBuf::from(target_str);
        fs_nofollow::ensure_clean_absolute_path(&p).map_err(map_att_err)?;
        return Ok(p);
    }
    if let Some(dir_str) = payload.get("directory").and_then(Value::as_str) {
        let dir = PathBuf::from(dir_str);
        let (real_dir, _) = fs_nofollow::inspect_regular_dir(&dir).map_err(map_att_err)?;
        let leaf = sanitize_local_leaf(default_filename, MAX_LOCAL_LEAF_BYTES);
        return Ok(real_dir.join(leaf));
    }
    Err(error_envelope("cancelled", "cancelled"))
}

pub(crate) fn load_local_save_list_message(
    effects: &dyn PlatformEffects,
    directory: &Path,
    email_id: &str,
) -> Result<Option<Value>, Value> {
    let Some(conn) = open_local_archive_readonly(effects, directory)? else {
        return Ok(None);
    };
    let row: Option<(String, String)> = conn
        .prepare_cached("SELECT folder_id, info FROM main.messages WHERE id COLLATE BINARY = ?1")
        .map_err(|_| error_envelope("local_archive", "Local message query failed."))?
        .query_row([email_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(|_| error_envelope("local_archive", "Local message query failed."))?;
    let Some((folder_id, info_json)) = row else {
        return Ok(None);
    };
    let info: Map<String, Value> = serde_json::from_str(&info_json).map_err(|_| {
        error_envelope(
            "local_archive",
            "Local message metadata verification failed.",
        )
    })?;
    let subject = info_str(&info, "subject").to_owned();
    let from = {
        let primary = info_str(&info, "from");
        if primary.is_empty() {
            info_str(&info, "fromAddress").to_owned()
        } else {
            primary.to_owned()
        }
    };
    let date = {
        let primary = info_str(&info, "date");
        if primary.is_empty() {
            info_str(&info, "dateIso").to_owned()
        } else {
            primary.to_owned()
        }
    };
    let attachments = info
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(folder_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(subject.as_bytes());
    hasher.update(b"\0");
    hasher.update(from.as_bytes());
    hasher.update(b"\0");
    hasher.update(date.as_bytes());
    hasher.update(b"\0");
    hasher.update(
        serde_json::to_string(&attachments)
            .unwrap_or_default()
            .as_bytes(),
    );
    let digest = hasher.finalize();
    let mut snapshot_key = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut snapshot_key, "{byte:02x}");
    }
    Ok(Some(json!({
        "folderId": folder_id,
        "subject": subject,
        "from": from,
        "date": date,
        "attachments": attachments,
        "snapshotKey": snapshot_key,
    })))
}

pub(crate) fn read_local_attachment_blob_for_save_list(
    effects: &dyn PlatformEffects,
    directory: &Path,
    email_id: &str,
    attachment_id: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, Value> {
    let conn = open_local_archive_readonly(effects, directory)?
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    read_local_attachment_blob(&conn, email_id, attachment_id, max_bytes)
}

pub(crate) struct LocalRequestSession<'a> {
    host: &'a mut dyn SpokeHost,
    guard: &'a mut store::RequestGuard,
}

impl LocalRequestSession<'_> {
    fn check_cancelled(&self) -> Result<(), Value> {
        self.guard.check_cancelled().map_err(map_att_err)
    }

    fn emit_progress(&mut self, phase: &str, extra: Value) {
        self.guard.emit_progress(self.host, phase, extra);
    }

    fn check_cancelled_after_write(
        &self,
        written_path: &Path,
        identity: &FileIdentity,
        created_new: bool,
    ) -> Result<(), Value> {
        store::check_cancelled_after_write(self.guard, written_path, identity, created_new)
            .map_err(map_att_err)
    }
}

pub(crate) fn dispatch_local_attachment_with_host(
    host: &mut dyn SpokeHost,
    conn_opt: Option<&Connection>,
    channel: &str,
    payload: &Value,
) -> Result<Value, Value> {
    let mut guard = store::RequestGuard::acquire_for_host(host, payload).map_err(map_att_err)?;
    let mut session = LocalRequestSession {
        host,
        guard: &mut guard,
    };
    match channel {
        "mail:fetchAttachmentBytes" => {
            handle_local_fetch_attachment_bytes_inner(Some(&mut session), conn_opt, payload)
        }
        "mail:downloadAttachment" => {
            handle_local_download_attachment_inner(Some(&mut session), conn_opt, payload)
        }
        "mail:downloadAttachmentsZip" => {
            handle_local_download_attachments_zip_inner(Some(&mut session), conn_opt, payload)
        }
        "mail:openAttachmentExternally" => {
            handle_local_open_attachment_externally_inner(Some(&mut session), conn_opt, payload)
        }
        _ => handle_local_preview_attached_message_inner(Some(&mut session), conn_opt, payload),
    }
}

fn check_session_cancelled(session: &Option<&mut LocalRequestSession<'_>>) -> Result<(), Value> {
    if let Some(s) = session.as_deref() {
        s.check_cancelled()?;
    }
    Ok(())
}

fn handle_local_fetch_attachment_bytes_inner(
    session: Option<&mut LocalRequestSession<'_>>,
    conn_opt: Option<&Connection>,
    payload: &Value,
) -> Result<Value, Value> {
    check_session_cancelled(&session)?;
    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let conn = conn_opt
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let src = load_local_message_attachments(conn, email_id)?;
    let files = requests::select(
        payload,
        &Value::String(LOCAL_ACCOUNT_ID.to_owned()),
        &src.attachments,
        false,
    )
    .map_err(map_att_err)?
    .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let selected = files
        .first()
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let att_id = selected.get("id").and_then(Value::as_str).unwrap_or("");
    let max_bytes = payload
        .get("maxBytes")
        .and_then(Value::as_u64)
        .map_or(FILE_BYTES, |v| (v as usize).min(FILE_BYTES));
    let bytes = read_local_attachment_blob(conn, email_id, att_id, max_bytes)?;
    check_session_cancelled(&session)?;
    Ok(morrow_attachment_store::encode_ipc_bytes(&bytes))
}

pub(crate) fn handle_local_preview_attachment_data(
    effects: &dyn PlatformEffects,
    directory: &Path,
    seed: Option<&Value>,
    payload: &Value,
) -> Result<Value, Value> {
    let query = morrow_ipc_dispatcher::domain::parse_preview_attachment_request(seed, payload)
        .map_err(|err| json!(err))?;
    if query.account_id != LOCAL_ACCOUNT_ID {
        return Err(error_envelope(
            "not-found",
            "That attachment is no longer available.",
        ));
    }
    let conn = open_local_archive_readonly(effects, directory)?
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let src = load_local_message_attachments(&conn, query.email_id)?;
    let sel_payload = json!({
        "accountId": LOCAL_ACCOUNT_ID,
        "emailId": query.email_id,
        "attachmentId": query.attachment_id,
        "filename": query.filename,
    });
    let files = requests::select(
        &sel_payload,
        &Value::String(LOCAL_ACCOUNT_ID.to_owned()),
        &src.attachments,
        false,
    )
    .map_err(map_att_err)?
    .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let selected = files
        .first()
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let meta_filename = selected
        .get("filename")
        .or_else(|| selected.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(req_name) = query.filename {
        if !meta_filename.is_empty() && req_name != meta_filename {
            return Err(error_envelope(
                "not-found",
                "That attachment is no longer available.",
            ));
        }
    }
    let effective_filename = query.filename.unwrap_or(meta_filename);
    let meta_mime = selected
        .get("mimeType")
        .or_else(|| selected.get("contentType"))
        .and_then(Value::as_str);
    let kind = preview::kind(&json!({
        "filename": effective_filename,
        "mimeType": meta_mime.unwrap_or(""),
    }));
    let max_bytes = preview::max_bytes(kind);
    let att_id = selected.get("id").and_then(Value::as_str).unwrap_or("");
    let bytes = read_local_attachment_blob(&conn, query.email_id, att_id, max_bytes)?;
    db::preview_attachment_bytes(effective_filename, meta_mime, &bytes, false)
}

fn handle_local_preview_attached_message_inner(
    session: Option<&mut LocalRequestSession<'_>>,
    conn_opt: Option<&Connection>,
    payload: &Value,
) -> Result<Value, Value> {
    check_session_cancelled(&session)?;
    if payload.get("attachmentId").is_none_or(Value::is_null) {
        return Err(error_envelope(
            "invalid",
            "Select an attached email in the message reader.",
        ));
    }
    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let conn = conn_opt
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let src = load_local_message_attachments(conn, email_id)?;
    let files = requests::select(
        payload,
        &Value::String(LOCAL_ACCOUNT_ID.to_owned()),
        &src.attachments,
        false,
    )
    .map_err(map_att_err)?
    .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let selected = files
        .first()
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    if !eml_preview::matches(selected) {
        return Err(error_envelope(
            "invalid",
            "Select an attached email in the message reader.",
        ));
    }
    if let Some(sz) = selected.get("size").and_then(Value::as_u64) {
        if sz as usize > eml_preview::MAX_BYTES {
            let err = eml_preview::too_large();
            return Err(error_envelope(err.code, err.message));
        }
    }
    let att_id = selected.get("id").and_then(Value::as_str).unwrap_or("");
    let raw = read_local_attachment_blob(conn, email_id, att_id, eml_preview::MAX_BYTES).map_err(
        |e| {
            if e["error"]["code"].as_str() == Some("too-large") {
                let err = eml_preview::too_large();
                error_envelope(err.code, err.message)
            } else {
                e
            }
        },
    )?;
    check_session_cancelled(&session)?;
    eml_preview::parse(&raw).map_err(map_att_err)
}

#[cfg(test)]
pub(crate) fn handle_local_download_attachment(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let conn = open_local_archive_readonly(effects, directory)?;
    handle_local_download_attachment_inner(None, conn.as_ref(), payload)
}

fn handle_local_download_attachment_inner(
    mut session: Option<&mut LocalRequestSession<'_>>,
    conn_opt: Option<&Connection>,
    payload: &Value,
) -> Result<Value, Value> {
    check_session_cancelled(&session)?;
    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let conn = conn_opt
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let src = load_local_message_attachments(conn, email_id)?;
    let files = requests::select(
        payload,
        &Value::String(LOCAL_ACCOUNT_ID.to_owned()),
        &src.attachments,
        false,
    )
    .map_err(map_att_err)?
    .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let selected = files
        .first()
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let original_name = selected
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");

    let has_rename = payload
        .as_object()
        .is_some_and(|m| m.contains_key("renameStem"));
    let proposed = if has_rename {
        let stem = payload["renameStem"].as_str().unwrap_or("");
        if let Some(folder_id) = payload.get("folderId").and_then(Value::as_str) {
            if folder_id != src.folder_id {
                return Err(error_envelope(
                    "source-unavailable",
                    "This attachment is no longer available. Reopen the message before adding it.",
                ));
            }
        }
        if let Some(expected_name) = payload.get("filename").and_then(Value::as_str) {
            if expected_name != original_name {
                return Err(error_envelope(
                    "source-unavailable",
                    "This attachment is no longer available. Reopen the message before adding it.",
                ));
            }
        }
        let proposed_name = filename::proposed(stem, original_name).ok_or_else(|| {
            error_envelope(
                "invalid",
                "Enter a valid filename without changing the original extension.",
            )
        })?;
        Some(proposed_name)
    } else {
        None
    };

    if let Some(s) = session.as_deref_mut() {
        s.emit_progress("choosing", json!({}));
    }
    if payload.get("canceled").and_then(Value::as_bool) == Some(true)
        || payload.get("cancelled").and_then(Value::as_bool) == Some(true)
    {
        return Err(error_envelope("cancelled", "cancelled"));
    }

    let default_name = proposed
        .as_deref()
        .or_else(|| payload.get("filename").and_then(Value::as_str))
        .unwrap_or(original_name);
    let target_path = resolve_local_save_target(payload, default_name)?;
    let target_str = target_path.to_string_lossy().into_owned();
    if has_rename
        && !filename::native_target(&target_str, original_name, filename::PathStyle::native())
    {
        return Err(error_envelope(
            "invalid",
            "The chosen filename is invalid or changes the original extension. Try Save as… again.",
        ));
    }

    check_session_cancelled(&session)?;
    if let Some(s) = session.as_deref_mut() {
        s.emit_progress("downloading", json!({ "index": 0, "count": 1, "total": 1 }));
    }
    let att_id = selected.get("id").and_then(Value::as_str).unwrap_or("");
    let bytes = read_local_attachment_blob(conn, email_id, att_id, FILE_BYTES)?;
    check_session_cancelled(&session)?;
    if let Some(s) = session.as_deref_mut() {
        s.emit_progress(
            "ready",
            json!({ "index": 0, "count": 1, "total": 1, "loaded": bytes.len(), "cached": false }),
        );
    }
    let parent = target_path
        .parent()
        .ok_or_else(|| error_envelope("invalid", "Choose an absolute file destination."))?;
    let leaf = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| error_envelope("invalid", "Invalid destination filename."))?;
    if let Some(s) = session.as_deref_mut() {
        s.emit_progress(
            "waitingToSave",
            json!({ "index": 0, "count": 1, "total": 1 }),
        );
        s.emit_progress("writing", json!({ "index": 0, "count": 1, "total": 1 }));
    }
    check_session_cancelled(&session)?;
    let (written_path, identity, created_new) = fs_nofollow::write_file_nofollow_tracking_create(
        parent, leaf, &bytes, has_rename,
    )
    .map_err(|e| {
        if has_rename && e.code == "EEXIST" {
            error_envelope(
                "name-taken",
                "That name is already taken. The existing file was kept. Choose another name.",
            )
        } else {
            map_att_err(e)
        }
    })?;
    if let Some(s) = session.as_deref() {
        s.check_cancelled_after_write(&written_path, &identity, created_new)?;
    }
    Ok(json!({ "path": written_path }))
}

#[cfg(test)]
pub(crate) fn handle_local_download_attachments_zip(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let conn = open_local_archive_readonly(effects, directory)?;
    handle_local_download_attachments_zip_inner(None, conn.as_ref(), payload)
}

fn handle_local_download_attachments_zip_inner(
    mut session: Option<&mut LocalRequestSession<'_>>,
    conn_opt: Option<&Connection>,
    payload: &Value,
) -> Result<Value, Value> {
    check_session_cancelled(&session)?;
    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let conn = conn_opt
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let src = load_local_message_attachments(conn, email_id)?;
    let files = requests::select(
        payload,
        &Value::String(LOCAL_ACCOUNT_ID.to_owned()),
        &src.attachments,
        true,
    )
    .map_err(map_att_err)?
    .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    if files.is_empty() {
        return Err(error_envelope(
            "not-found",
            "That attachment is no longer available.",
        ));
    }
    if let Some(s) = session.as_deref_mut() {
        s.emit_progress("choosing", json!({}));
    }
    if payload.get("canceled").and_then(Value::as_bool) == Some(true)
        || payload.get("cancelled").and_then(Value::as_bool) == Some(true)
    {
        return Err(error_envelope("cancelled", "cancelled"));
    }

    let default_name = payload
        .get("filename")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| zip_pack::zip_download_name(&src.subject));
    let target_path = resolve_local_save_target(payload, &default_name)?;
    let parent = target_path
        .parent()
        .ok_or_else(|| error_envelope("invalid", "Choose an absolute destination path."))?;
    let _ = fs_nofollow::inspect_regular_dir(parent).map_err(map_att_err)?;
    let leaf = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| error_envelope("invalid", "Invalid ZIP filename."))?;

    let mut budget = TransferBudget::default();
    let total = files.len();
    let mut parts = Vec::with_capacity(total);
    for (index, file) in files.iter().enumerate() {
        check_session_cancelled(&session)?;
        if let Some(s) = session.as_deref_mut() {
            s.emit_progress(
                "downloading",
                json!({ "index": index, "count": total, "total": total }),
            );
        }
        let size_val = file.get("size").unwrap_or(&Value::Null);
        let limit = budget.read_limit(size_val).map_err(map_att_err)?;
        let att_id = file.get("id").and_then(Value::as_str).unwrap_or("");
        let data = read_local_attachment_blob(conn, email_id, att_id, limit).map_err(|e| {
            if e["error"]["code"].as_str() == Some("too-large") {
                map_att_err(budget.map_read_too_large(size_val))
            } else {
                e
            }
        })?;
        budget.charge(data.len()).map_err(map_att_err)?;
        check_session_cancelled(&session)?;
        if let Some(s) = session.as_deref_mut() {
            s.emit_progress(
                "ready",
                json!({
                    "index": index,
                    "count": total,
                    "total": total,
                    "loaded": data.len(),
                    "cached": false,
                }),
            );
        }
        let name = file
            .get("filename")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("attachment")
            .to_owned();
        parts.push(zip_pack::ZipPart { name, data });
    }

    if let Some(s) = session.as_deref_mut() {
        s.emit_progress(
            "packing",
            json!({ "index": 0, "count": total, "total": total }),
        );
    }
    let archive_bytes = if let Some(s) = session.as_deref_mut() {
        let cancel_flag = s.guard.cancelled_flag();
        let host = &mut *s.host;
        let guard = &mut *s.guard;
        zip_pack::pack_parts(
            &parts,
            || cancel_flag.load(AtomicOrdering::SeqCst),
            |done, pack_total| {
                let step_idx = done.min(pack_total.saturating_sub(1));
                guard.emit_progress(
                    host,
                    "packing",
                    json!({ "index": step_idx, "count": pack_total, "total": pack_total }),
                );
            },
        )
        .map_err(map_att_err)?
    } else {
        zip_pack::pack_parts(&parts, || false, |_, _| {}).map_err(map_att_err)?
    };

    if let Some(s) = session.as_deref_mut() {
        s.emit_progress(
            "waitingToSave",
            json!({ "index": total.saturating_sub(1), "count": total, "total": total }),
        );
    }
    check_session_cancelled(&session)?;
    if let Some(s) = session.as_deref_mut() {
        s.emit_progress(
            "writing",
            json!({ "index": total.saturating_sub(1), "count": total, "total": total }),
        );
    }
    check_session_cancelled(&session)?;
    let (written_path, identity, created_new) =
        fs_nofollow::write_file_nofollow_tracking_create(parent, leaf, &archive_bytes, false)
            .map_err(map_att_err)?;
    if let Some(s) = session.as_deref() {
        s.check_cancelled_after_write(&written_path, &identity, created_new)?;
    }
    Ok(json!({ "path": written_path }))
}

#[cfg(test)]
pub(crate) fn handle_local_open_attachment_externally(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let conn = open_local_archive_readonly(effects, directory)?;
    handle_local_open_attachment_externally_inner(None, conn.as_ref(), payload)
}

fn handle_local_open_attachment_externally_inner(
    mut session: Option<&mut LocalRequestSession<'_>>,
    conn_opt: Option<&Connection>,
    payload: &Value,
) -> Result<Value, Value> {
    check_session_cancelled(&session)?;
    let email_id = requests::message_id(payload)
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let conn = conn_opt
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let src = load_local_message_attachments(conn, email_id)?;
    let files = requests::select(
        payload,
        &Value::String(LOCAL_ACCOUNT_ID.to_owned()),
        &src.attachments,
        false,
    )
    .map_err(map_att_err)?
    .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let selected = files
        .first()
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let raw_name = selected
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("attachment");
    if let Some(s) = session.as_deref_mut() {
        s.emit_progress("downloading", json!({ "index": 0, "count": 1, "total": 1 }));
    }
    let att_id = selected.get("id").and_then(Value::as_str).unwrap_or("");
    let bytes = read_local_attachment_blob(conn, email_id, att_id, FILE_BYTES)?;
    check_session_cancelled(&session)?;
    if let Some(s) = session.as_deref_mut() {
        s.emit_progress("opening", json!({ "index": 0, "count": 1, "total": 1 }));
    }

    let base_tmp = std::env::temp_dir().join("morrow-mail-attachments");
    let clean_dir = fs_nofollow::create_private_dir_nofollow(&base_tmp).map_err(map_att_err)?;
    let safe_suffix = store::external_open_safe_suffix(raw_name);
    let nonce = super::now_epoch_ms();
    let leaf = format!("{nonce}-{safe_suffix}");
    let (written_path, identity, created_new) =
        fs_nofollow::write_file_nofollow_tracking_create(&clean_dir, &leaf, &bytes, true)
            .map_err(map_att_err)?;
    if let Some(s) = session.as_deref() {
        s.check_cancelled_after_write(&written_path, &identity, created_new)?;
    }
    Ok(json!({ "path": written_path }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_core::{
        is_allowed_readable_file, ClipboardOutput, ExternalUrlOutput, MemorySandboxSecrets,
        LOCAL_FOLDERS_DB,
    };
    use morrow_secrets_store::SecretStore;
    use std::fs::{File, OpenOptions};
    use std::io;

    #[derive(Default)]
    struct LocalOpenTestEffects {
        secrets: MemorySandboxSecrets,
        unlink_journal: std::sync::atomic::AtomicBool,
    }

    impl PlatformEffects for LocalOpenTestEffects {
        fn platform_tag(&self) -> &'static str {
            "darwin"
        }
        fn update_nonce_prefix(&self) -> &'static str {
            "local-open-test"
        }
        fn manual_update_message(&self) -> &'static str {
            "Manual update"
        }
        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Ok(ClipboardOutput::InMemory)
        }
        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }
        fn open_external_url(&mut self, _url: &str) -> Result<ExternalUrlOutput, String> {
            Ok(ExternalUrlOutput::Recorded)
        }
        fn smoke_external_urls(&self) -> &[String] {
            &[]
        }
        fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
            fs::canonicalize(directory)
        }
        fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
            if !is_allowed_readable_file(filename) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid profile file",
                ));
            }
            let path = directory.join(filename);
            if filename == "local-folders.sqlite-journal"
                && self.unlink_journal.swap(false, AtomicOrdering::Relaxed)
            {
                fs::remove_file(&path)?;
                return Err(io::ErrorKind::InvalidInput.into());
            }
            OpenOptions::new().read(true).open(path)
        }
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            self.secrets.get_raw(account)
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets.set_raw(account, secret_json)
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            self.secrets.delete_raw(account)
        }
        fn secrets_service(&self) -> &str {
            self.secrets.service()
        }
        fn secrets_status(&self) -> Value {
            json!({})
        }
    }

    #[test]
    fn local_open_attachment_externally_trims_trailing_dot_space_and_120_char_boundary() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-open-")
            .tempdir()
            .unwrap();
        let space_at_120 = format!("{} tail.txt", "b".repeat(119));
        let dot_at_120 = format!("{}.txt", "c".repeat(119));
        let info = json!({
            "subject": "Local open test",
            "attachments": [
                { "id": "a-trail", "filename": "notes.txt. ", "mimeType": "text/plain", "size": 5 },
                { "id": "a-space120", "filename": space_at_120, "mimeType": "text/plain", "size": 5 },
                { "id": "a-dot120", "filename": dot_at_120, "mimeType": "text/plain", "size": 5 },
                { "id": "a-dots", "filename": ". . ", "mimeType": "text/plain", "size": 5 }
            ]
        })
        .to_string();

        let ldb = Connection::open(dir.path().join(LOCAL_FOLDERS_DB)).unwrap();
        ldb.execute_batch(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL);
             CREATE TABLE attachments (message_id TEXT NOT NULL, id TEXT NOT NULL, data BLOB NOT NULL, sha256 TEXT NOT NULL);",
        )
        .unwrap();
        ldb.execute(
            "INSERT INTO messages VALUES ('local-message:m1', 'local-folder:archive', ?1)",
            [info],
        )
        .unwrap();
        for att_id in ["a-trail", "a-space120", "a-dot120", "a-dots"] {
            ldb.execute(
                "INSERT INTO attachments VALUES ('local-message:m1', ?1, ?2, 'unused')",
                params![att_id, b"local".as_slice()],
            )
            .unwrap();
        }
        drop(ldb);

        let effects = LocalOpenTestEffects::default();
        for (att_id, expected_end) in [
            ("a-trail", "-notes.txt"),
            ("a-space120", &format!("-{}.txt", "b".repeat(116))),
            ("a-dot120", &format!("-{}.txt", "c".repeat(116))),
            ("a-dots", "-attachment"),
        ] {
            let res = handle_local_open_attachment_externally(
                &effects,
                dir.path(),
                &json!({
                    "accountId": LOCAL_ACCOUNT_ID,
                    "emailId": "local-message:m1",
                    "attachmentId": att_id
                }),
            )
            .unwrap();
            let written = PathBuf::from(res["path"].as_str().unwrap());
            let leaf = written.file_name().unwrap().to_str().unwrap();
            assert!(!leaf.ends_with(['.', ' ']), "unexpected leaf: {leaf}");
            assert!(
                leaf.ends_with(expected_end),
                "expected leaf {leaf} to end with {expected_end}"
            );
            assert_eq!(fs::read(&written).unwrap(), b"local");
            let _ = fs::remove_file(&written);
        }
    }

    #[test]
    fn resolve_local_save_target_directory_sanitizes_windows_separators_controls_and_long_names() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-save-target-")
            .tempdir()
            .unwrap();
        let real_dir =
            super::super::updater::strip_windows_verbatim(fs::canonicalize(dir.path()).unwrap());
        let payload = json!({ "directory": dir.path() });

        assert_eq!(
            resolve_local_save_target(&payload, "C:\\Users\\alice\\Q4.pdf").unwrap(),
            real_dir.join("Q4.pdf")
        );
        assert_eq!(
            resolve_local_save_target(&payload, "..\\..\\secret\\Q4.pdf").unwrap(),
            real_dir.join("Q4.pdf")
        );
        assert_eq!(
            resolve_local_save_target(&payload, "dir/CON.txt. ").unwrap(),
            real_dir.join("_CON.txt")
        );
        assert_eq!(
            resolve_local_save_target(&payload, "bad\x07\u{202e}name.pdf . ").unwrap(),
            real_dir.join("badname.pdf")
        );
        assert_eq!(
            resolve_local_save_target(&payload, "a/..\\COM1.zip").unwrap(),
            real_dir.join("_COM1.zip")
        );
        assert_eq!(
            resolve_local_save_target(&payload, "...   ").unwrap(),
            real_dir.join("attachment")
        );

        let long_ascii = format!("{}.pdf", "a".repeat(260));
        assert_eq!(long_ascii.len(), 264);
        let long_target = resolve_local_save_target(&payload, &long_ascii).unwrap();
        assert_eq!(long_target.parent(), Some(real_dir.as_path()));
        let long_leaf = long_target.file_name().unwrap().to_str().unwrap();
        assert!(long_leaf.len() <= 255, "leaf too long: {}", long_leaf.len());
        assert!(
            long_leaf.ends_with(".pdf"),
            "expected .pdf extension: {long_leaf}"
        );

        let long_utf8 = format!("{}.pdf", "報".repeat(90));
        assert!(long_utf8.len() > 255);
        let utf8_target = resolve_local_save_target(&payload, &long_utf8).unwrap();
        assert_eq!(utf8_target.parent(), Some(real_dir.as_path()));
        let utf8_leaf = utf8_target.file_name().unwrap().to_str().unwrap();
        assert!(
            utf8_leaf.len() <= 255,
            "utf8 leaf too long: {}",
            utf8_leaf.len()
        );
        assert!(
            utf8_leaf.ends_with(".pdf"),
            "expected .pdf extension: {utf8_leaf}"
        );
    }

    #[test]
    fn local_download_attachment_writes_windows_backslash_and_long_filenames_inside_directory() {
        let profile = tempfile::Builder::new()
            .prefix("morrow-local-dl-profile-")
            .tempdir()
            .unwrap();
        let dest = tempfile::Builder::new()
            .prefix("morrow-local-dl-dest-")
            .tempdir()
            .unwrap();
        let real_dest =
            super::super::updater::strip_windows_verbatim(fs::canonicalize(dest.path()).unwrap());

        let long_ascii = format!("{}.pdf", "a".repeat(260));
        let long_utf8 = format!("{}.pdf", "報".repeat(90));
        let info = json!({
            "subject": "C:\\Users\\alice\\Subject",
            "attachments": [
                { "id": "a-win", "filename": "C:\\Users\\alice\\Q4.pdf", "mimeType": "application/pdf", "size": 7 },
                { "id": "a-long", "filename": long_ascii, "mimeType": "application/pdf", "size": 7 },
                { "id": "a-utf8", "filename": long_utf8, "mimeType": "application/pdf", "size": 7 },
                { "id": "a-trav", "filename": "..\\..\\evil.txt", "mimeType": "text/plain", "size": 7 }
            ]
        })
        .to_string();

        let ldb = Connection::open(profile.path().join(LOCAL_FOLDERS_DB)).unwrap();
        ldb.execute_batch(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL);
             CREATE TABLE attachments (message_id TEXT NOT NULL, id TEXT NOT NULL, data BLOB NOT NULL, sha256 TEXT NOT NULL);",
        )
        .unwrap();
        ldb.execute(
            "INSERT INTO messages VALUES ('local-message:m1', 'local-folder:archive', ?1)",
            [info],
        )
        .unwrap();
        for att_id in ["a-win", "a-long", "a-utf8", "a-trav"] {
            ldb.execute(
                "INSERT INTO attachments VALUES ('local-message:m1', ?1, ?2, 'unused')",
                params![att_id, b"payload".as_slice()],
            )
            .unwrap();
        }
        drop(ldb);

        let effects = LocalOpenTestEffects::default();

        let win_res = handle_local_download_attachment(
            &effects,
            profile.path(),
            &json!({
                "accountId": LOCAL_ACCOUNT_ID,
                "emailId": "local-message:m1",
                "attachmentId": "a-win",
                "directory": dest.path(),
            }),
        )
        .unwrap();
        let win_path = PathBuf::from(win_res["path"].as_str().unwrap());
        assert_eq!(win_path, real_dest.join("Q4.pdf"));
        assert_eq!(fs::read(&win_path).unwrap(), b"payload");

        let long_res = handle_local_download_attachment(
            &effects,
            profile.path(),
            &json!({
                "accountId": LOCAL_ACCOUNT_ID,
                "emailId": "local-message:m1",
                "attachmentId": "a-long",
                "directory": dest.path(),
            }),
        )
        .unwrap();
        let long_path = PathBuf::from(long_res["path"].as_str().unwrap());
        assert_eq!(long_path.parent(), Some(real_dest.as_path()));
        let long_leaf = long_path.file_name().unwrap().to_str().unwrap();
        assert!(long_leaf.len() <= 255);
        assert!(long_leaf.ends_with(".pdf"));
        assert_eq!(fs::read(&long_path).unwrap(), b"payload");

        let utf8_res = handle_local_download_attachment(
            &effects,
            profile.path(),
            &json!({
                "accountId": LOCAL_ACCOUNT_ID,
                "emailId": "local-message:m1",
                "attachmentId": "a-utf8",
                "directory": dest.path(),
            }),
        )
        .unwrap();
        let utf8_path = PathBuf::from(utf8_res["path"].as_str().unwrap());
        assert_eq!(utf8_path.parent(), Some(real_dest.as_path()));
        let utf8_leaf = utf8_path.file_name().unwrap().to_str().unwrap();
        assert!(utf8_leaf.len() <= 255);
        assert!(utf8_leaf.ends_with(".pdf"));
        assert_eq!(fs::read(&utf8_path).unwrap(), b"payload");

        let trav_res = handle_local_download_attachment(
            &effects,
            profile.path(),
            &json!({
                "accountId": LOCAL_ACCOUNT_ID,
                "emailId": "local-message:m1",
                "attachmentId": "a-trav",
                "directory": dest.path(),
            }),
        )
        .unwrap();
        let trav_path = PathBuf::from(trav_res["path"].as_str().unwrap());
        assert_eq!(trav_path, real_dest.join("evil.txt"));
        assert_eq!(fs::read(&trav_path).unwrap(), b"payload");

        let zip_res = handle_local_download_attachments_zip(
            &effects,
            profile.path(),
            &json!({
                "accountId": LOCAL_ACCOUNT_ID,
                "emailId": "local-message:m1",
                "directory": dest.path(),
                "filename": "C:\\Users\\alice\\..\\bundle.zip",
            }),
        )
        .unwrap();
        let zip_path = PathBuf::from(zip_res["path"].as_str().unwrap());
        assert_eq!(zip_path, real_dest.join("bundle.zip"));
        assert!(!fs::read(&zip_path).unwrap().is_empty());
    }

    fn seed_local_archive_for_concurrency_test(dir: &Path) {
        let db_path = dir.join(LOCAL_FOLDERS_DB);
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        conn.pragma_update(None, "synchronous", "EXTRA").unwrap();
        conn.execute_batch(
            "CREATE TABLE folders (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                parent_id TEXT,
                system INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                folder_id TEXT NOT NULL,
                info TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '{}',
                unread INTEGER NOT NULL DEFAULT 1,
                starred INTEGER NOT NULL DEFAULT 0,
                sort_ts INTEGER NOT NULL DEFAULT 1700000000000
             );
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             INSERT INTO messages (id, folder_id, info, body, unread, starred, sort_ts) VALUES
                ('local-message:m1', 'local-folder:archive', '{\"subject\":\"First\"}', '{\"text\":\"Body 1\"}', 1, 0, 1700000000100),
                ('local-message:m2', 'local-folder:archive', '{\"subject\":\"Second\"}', '{\"text\":\"Body 2\"}', 1, 0, 1700000000200);",
        )
        .unwrap();
    }

    #[test]
    fn local_archive_allows_concurrent_delete_journal_reads_and_immediate_writes() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-conc-")
            .tempdir()
            .unwrap();
        seed_local_archive_for_concurrency_test(dir.path());
        let db_path = dir.path().join(LOCAL_FOLDERS_DB);
        let journal_path = dir.path().join("local-folders.sqlite-journal");
        let effects = LocalOpenTestEffects::default();

        for (index, mutate, channel, email_id, flag) in [
            (
                1,
                handle_local_mark_read as fn(&dyn PlatformEffects, &Path, &str, &Value) -> _,
                "mail:markRead",
                "local-message:m1",
                "isRead",
            ),
            (
                2,
                handle_local_toggle_star,
                "mail:toggleStar",
                "local-message:m2",
                "isStarred",
            ),
        ] {
            let writer_path = db_path.clone();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                let mut conn = Connection::open(writer_path).unwrap();
                conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
                conn.pragma_update(None, "synchronous", "EXTRA").unwrap();
                conn.pragma_update(None, "fullfsync", true).unwrap();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .unwrap();
                tx.execute(
                    "INSERT INTO messages (id, folder_id, info) VALUES (?1, 'local-folder:archive', '{}')",
                    [format!("local-message:imported-{index}")],
                )
                .unwrap();
                ready_tx.send(()).unwrap();
                if release_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
                    std::thread::sleep(Duration::from_millis(150));
                }
                tx.commit().unwrap();
            });
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(journal_path.exists());
            assert!(handle_local_folders(&effects, dir.path(), &json!({}))
                .unwrap()
                .is_object());

            let mut payload = json!({ "accountId": LOCAL_ACCOUNT_ID, "emailId": email_id });
            payload[flag] = json!(true);
            release_tx.send(()).unwrap();
            let (result, touched) = mutate(&effects, dir.path(), channel, &payload).unwrap();
            writer.join().unwrap();
            assert_eq!(result[flag], true);
            assert_eq!(touched, ["local-folder:archive"]);
        }

        // Verify all concurrent inserts and RW flag updates persisted cleanly.
        let verify = open_local_archive_readonly(&effects, dir.path())
            .unwrap()
            .unwrap();
        let unread_m1: i64 = verify
            .query_row(
                "SELECT unread FROM messages WHERE id = 'local-message:m1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let starred_m2: i64 = verify
            .query_row(
                "SELECT starred FROM messages WHERE id = 'local-message:m2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let total: i64 = verify
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(unread_m1, 0);
        assert_eq!(starred_m2, 1);
        assert_eq!(total, 4);
    }

    #[test]
    fn local_archive_rejects_symlink_hardlink_journal_and_wal_shm_sidecars() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-sidecar-sec-")
            .tempdir()
            .unwrap();
        seed_local_archive_for_concurrency_test(dir.path());
        let effects = LocalOpenTestEffects::default();

        // WAL and SHM sidecars remain strictly rejected for both RO and RW paths.
        for suffix in ["-wal", "-shm", ".live", ".tmp"] {
            let sidecar = dir.path().join(format!("{LOCAL_FOLDERS_DB}{suffix}"));
            fs::write(&sidecar, b"sidecar").unwrap();
            let ro_err = open_local_archive_readonly(&effects, dir.path()).unwrap_err();
            assert_eq!(
                ro_err["error"]["code"], "mail_sidecar",
                "RO must reject {suffix}: {ro_err}"
            );
            let rw_err = handle_local_mark_read(
                &effects,
                dir.path(),
                "mail:markRead",
                &json!({
                    "accountId": LOCAL_ACCOUNT_ID,
                    "emailId": "local-message:m1",
                    "isRead": true
                }),
            )
            .unwrap_err();
            assert_eq!(
                rw_err["error"]["code"], "mail_sidecar",
                "RW must reject {suffix}: {rw_err}"
            );
            fs::remove_file(&sidecar).unwrap();
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let journal = dir.path().join("local-folders.sqlite-journal");

            // Symlink -journal pointing to a real file must be rejected.
            let target = dir.path().join("real-target.txt");
            fs::write(&target, b"target").unwrap();
            symlink(&target, &journal).unwrap();
            let ro_sym = open_local_archive_readonly(&effects, dir.path()).unwrap_err();
            assert_eq!(ro_sym["error"]["code"], "mail_sidecar");
            let rw_sym = handle_local_toggle_star(
                &effects,
                dir.path(),
                "mail:toggleStar",
                &json!({
                    "accountId": LOCAL_ACCOUNT_ID,
                    "emailId": "local-message:m1",
                    "isStarred": true
                }),
            )
            .unwrap_err();
            assert_eq!(rw_sym["error"]["code"], "mail_sidecar");
            fs::remove_file(&journal).unwrap();

            // Dangling symlink -journal must also be rejected.
            symlink(dir.path().join("does-not-exist"), &journal).unwrap();
            let ro_dangling = open_local_archive_readonly(&effects, dir.path()).unwrap_err();
            assert_eq!(ro_dangling["error"]["code"], "mail_sidecar");
            fs::remove_file(&journal).unwrap();

            // Hard-linked -journal (nlink > 1) must be rejected.
            fs::hard_link(&target, &journal).unwrap();
            let ro_hl = open_local_archive_readonly(&effects, dir.path()).unwrap_err();
            assert_eq!(ro_hl["error"]["code"], "mail_sidecar");
            let rw_hl = handle_local_mark_read(
                &effects,
                dir.path(),
                "mail:markRead",
                &json!({
                    "accountId": LOCAL_ACCOUNT_ID,
                    "emailId": "local-message:m1",
                    "isRead": true
                }),
            )
            .unwrap_err();
            assert_eq!(rw_hl["error"]["code"], "mail_sidecar");
            fs::remove_file(&journal).unwrap();
            fs::remove_file(&target).unwrap();
        }
    }

    #[test]
    fn local_archive_retries_transient_unlinked_journal_race() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-race-")
            .tempdir()
            .unwrap();
        seed_local_archive_for_concurrency_test(dir.path());
        fs::write(dir.path().join("local-folders.sqlite-journal"), b"journal").unwrap();

        let effects = LocalOpenTestEffects::default();
        effects.unlink_journal.store(true, AtomicOrdering::Relaxed);
        let conn = open_local_archive_readonly(&effects, dir.path())
            .unwrap()
            .unwrap();
        assert!(!effects.unlink_journal.load(AtomicOrdering::Relaxed));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn local_list_from_cache_respects_filter_to_me_and_pagination_totals() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-filter-to-me-")
            .tempdir()
            .unwrap();
        let ldb_path = dir.path().join(LOCAL_FOLDERS_DB);
        let ldb = Connection::open(&ldb_path).unwrap();
        ldb.pragma_update(None, "journal_mode", "DELETE").unwrap();
        ldb.execute_batch(
            "CREATE TABLE folders (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                parent_id TEXT,
                system INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                folder_id TEXT NOT NULL,
                info TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '{}',
                unread INTEGER NOT NULL DEFAULT 1,
                starred INTEGER NOT NULL DEFAULT 0,
                sort_ts INTEGER NOT NULL DEFAULT 1700000000000
             );
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);",
        )
        .unwrap();
        let msg_to_me_1 = json!({
            "subject": "For me 1",
            "from": "sender@example.com",
            "to": ["Me <me@example.com>"],
        })
        .to_string();
        let msg_to_other = json!({
            "subject": "For someone else",
            "from": "sender@example.com",
            "to": [{ "name": "Other", "address": "other@example.com" }],
        })
        .to_string();
        let msg_to_me_2 = json!({
            "subject": "For me 2",
            "from": "sender@example.com",
            "to": [{ "email": "ME@EXAMPLE.COM" }],
        })
        .to_string();
        ldb.execute(
            "INSERT INTO messages (id, folder_id, info, body, unread, starred, sort_ts) VALUES
                ('local-message:m1', 'local-folder:archive', ?1, '{}', 1, 0, 1700000000300),
                ('local-message:m2', 'local-folder:archive', ?2, '{}', 1, 0, 1700000000200),
                ('local-message:m3', 'local-folder:archive', ?3, '{}', 0, 0, 1700000000100)",
            params![msg_to_me_1, msg_to_other, msg_to_me_2],
        )
        .unwrap();
        drop(ldb);

        let effects = LocalOpenTestEffects::default();

        // Without any connected account in mail.sqlite, filterToMe: true returns 0 rows.
        let no_accounts_filtered = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({
                "folderId": "local-folder:archive",
                "filterToMe": true,
            }),
        )
        .unwrap();
        assert_eq!(no_accounts_filtered["emails"].as_array().unwrap().len(), 0);
        assert_eq!(no_accounts_filtered["total"], 0);
        assert_eq!(no_accounts_filtered["hasMoreInCache"], false);

        // Seed connected account in mail.sqlite.
        let mdb = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        mdb.pragma_update(None, "journal_mode", "DELETE").unwrap();
        mdb.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
             INSERT INTO accounts VALUES ('acc-1', 'me@example.com');",
        )
        .unwrap();
        drop(mdb);

        // With filterToMe: true, only the 2 messages addressed to me@example.com are returned.
        let filtered = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({
                "folderId": "local-folder:archive",
                "filterToMe": true,
            }),
        )
        .unwrap();
        let filtered_ids: Vec<&str> = filtered["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(filtered_ids, vec!["local-message:m1", "local-message:m3"]);
        assert_eq!(filtered["total"], 2);
        assert_eq!(filtered["hasMoreInCache"], false);

        // Pagination totals and hasMoreInCache reflect the filtered set.
        let page1 = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({
                "folderId": "local-folder:archive",
                "filterToMe": true,
                "limit": 1,
                "offset": 0,
            }),
        )
        .unwrap();
        assert_eq!(page1["emails"].as_array().unwrap().len(), 1);
        assert_eq!(page1["emails"][0]["id"], "local-message:m1");
        assert_eq!(page1["total"], 2);
        assert_eq!(page1["hasMoreInCache"], true);

        let page2 = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({
                "folderId": "local-folder:archive",
                "filterToMe": true,
                "limit": 1,
                "offset": 1,
            }),
        )
        .unwrap();
        assert_eq!(page2["emails"].as_array().unwrap().len(), 1);
        assert_eq!(page2["emails"][0]["id"], "local-message:m3");
        assert_eq!(page2["total"], 2);
        assert_eq!(page2["hasMoreInCache"], false);

        // With filterToMe: false (or omitted), all 3 messages are returned.
        for payload in [
            json!({ "folderId": "local-folder:archive", "filterToMe": false }),
            json!({ "folderId": "local-folder:archive" }),
        ] {
            let unfiltered = handle_local_list_from_cache(&effects, dir.path(), &payload).unwrap();
            assert_eq!(unfiltered["emails"].as_array().unwrap().len(), 3);
            assert_eq!(unfiltered["total"], 3);
            assert_eq!(unfiltered["hasMoreInCache"], false);
        }
    }

    #[test]
    fn local_list_from_cache_sql_paging_handles_pages_tiebreak_unread_and_skips_offpage_rows() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-sql-paging-")
            .tempdir()
            .unwrap();
        let ldb_path = dir.path().join(LOCAL_FOLDERS_DB);
        let ldb = Connection::open(&ldb_path).unwrap();
        ldb.pragma_update(None, "journal_mode", "DELETE").unwrap();
        ldb.execute_batch(
            "CREATE TABLE folders (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                parent_id TEXT,
                system INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                folder_id TEXT NOT NULL,
                info TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '{}',
                unread INTEGER NOT NULL DEFAULT 1,
                starred INTEGER NOT NULL DEFAULT 0,
                sort_ts INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);",
        )
        .unwrap();
        ldb.execute_batch(
            "INSERT INTO messages (id, folder_id, info, unread, starred, sort_ts) VALUES
                ('local-message:m-c', 'local-folder:archive', '{\"subject\":\"C\"}', 1, 0, 300),
                ('local-message:m-a', 'local-folder:archive', '{\"subject\":\"A\"}', 0, 0, 200),
                ('local-message:m-b', 'local-folder:archive', '{\"subject\":\"B\"}', 1, 0, 200),
                ('local-message:m-d', 'local-folder:archive', '{corrupt-offpage-json', 1, 0, 100),
                ('local-message:m-e', 'local-folder:archive', '{\"subject\":\"E\"}', 0, 0, 50);",
        )
        .unwrap();
        drop(ldb);

        let effects = LocalOpenTestEffects::default();

        // Page 1 (default sort_by=date, desc): tie-break on sort_ts=200 puts m-b before m-a,
        // and off-page corrupt row m-d is never deserialized.
        let p1 = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({ "folderId": "local-folder:archive", "limit": 2, "offset": 0 }),
        )
        .unwrap();
        let p1_ids: Vec<&str> = p1["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(p1_ids, vec!["local-message:m-c", "local-message:m-b"]);
        assert_eq!(p1["total"], 5);
        assert_eq!(p1["hasMoreInCache"], true);
        assert_eq!(p1["initialSyncDone"], true);
        assert!(p1.get("offset").is_none());

        // Single-item page at offset 2 returns m-a without touching m-d.
        let p2 = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({ "folderId": "local-folder:archive", "limit": 1, "offset": 2 }),
        )
        .unwrap();
        assert_eq!(p2["emails"].as_array().unwrap().len(), 1);
        assert_eq!(p2["emails"][0]["id"], "local-message:m-a");
        assert_eq!(p2["total"], 5);
        assert_eq!(p2["hasMoreInCache"], true);

        // Offset past total returns empty page and accurate total without touching m-d.
        let past_end = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({ "folderId": "local-folder:archive", "limit": 2, "offset": 5 }),
        )
        .unwrap();
        assert_eq!(past_end["emails"].as_array().unwrap().len(), 0);
        assert_eq!(past_end["total"], 5);
        assert_eq!(past_end["hasMoreInCache"], false);

        // filterUnread: true also uses SQL paging without touching off-page m-d.
        let unread_p1 = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({
                "folderId": "local-folder:archive",
                "filterUnread": true,
                "limit": 2,
                "offset": 0,
            }),
        )
        .unwrap();
        let unread_ids: Vec<&str> = unread_p1["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(unread_ids, vec!["local-message:m-c", "local-message:m-b"]);
        assert_eq!(unread_p1["total"], 3);
        assert_eq!(unread_p1["hasMoreInCache"], true);

        // Requesting the page containing corrupt m-d fails as expected.
        let corrupt_err = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({ "folderId": "local-folder:archive", "limit": 1, "offset": 3 }),
        )
        .unwrap_err();
        assert_eq!(corrupt_err["error"]["code"], "local_archive");

        // Repair m-d and verify full multi-page traversal, asc sort, and revealId parity.
        let ldb = Connection::open(&ldb_path).unwrap();
        ldb.execute(
            "UPDATE messages SET info = '{\"subject\":\"D\"}' WHERE id = 'local-message:m-d'",
            [],
        )
        .unwrap();
        drop(ldb);

        let mut collected = Vec::new();
        for (offset, expected_more) in [(0, true), (2, true), (4, false)] {
            let page = handle_local_list_from_cache(
                &effects,
                dir.path(),
                &json!({ "folderId": "local-folder:archive", "limit": 2, "offset": offset }),
            )
            .unwrap();
            assert_eq!(page["total"], 5);
            assert_eq!(page["hasMoreInCache"], expected_more);
            for email in page["emails"].as_array().unwrap() {
                collected.push(email["id"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(
            collected,
            vec![
                "local-message:m-c",
                "local-message:m-b",
                "local-message:m-a",
                "local-message:m-d",
                "local-message:m-e",
            ]
        );

        let asc_res = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({
                "folderId": "local-folder:archive",
                "sortBy": "date",
                "sortDirection": "asc",
                "limit": 10,
            }),
        )
        .unwrap();
        let asc_ids: Vec<&str> = asc_res["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            asc_ids,
            vec![
                "local-message:m-e",
                "local-message:m-d",
                "local-message:m-a",
                "local-message:m-b",
                "local-message:m-c",
            ]
        );

        let reveal_res = handle_local_list_from_cache(
            &effects,
            dir.path(),
            &json!({
                "folderId": "local-folder:archive",
                "limit": 2,
                "revealId": "local-message:m-a",
            }),
        )
        .unwrap();
        assert_eq!(reveal_res["offset"], 2);
        let reveal_ids: Vec<&str> = reveal_res["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(reveal_ids, vec!["local-message:m-a", "local-message:m-d"]);
    }

    #[test]
    fn local_search_defers_body_load_across_filters_metadata_and_body_hits() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-local-search-defer-")
            .tempdir()
            .unwrap();
        let mdb = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        mdb.pragma_update(None, "journal_mode", "DELETE").unwrap();
        mdb.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL);
             INSERT INTO accounts VALUES ('acc-1', 'me@example.com');",
        )
        .unwrap();
        drop(mdb);

        let ldb = Connection::open(dir.path().join(LOCAL_FOLDERS_DB)).unwrap();
        ldb.pragma_update(None, "journal_mode", "DELETE").unwrap();
        ldb.execute_batch(
            "CREATE TABLE folders (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                parent_id TEXT,
                system INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                folder_id TEXT NOT NULL,
                info TEXT NOT NULL,
                body TEXT NOT NULL DEFAULT '{}',
                unread INTEGER NOT NULL DEFAULT 1,
                starred INTEGER NOT NULL DEFAULT 0,
                sort_ts INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);",
        )
        .unwrap();

        let rows = [
            (
                "local-message:s-old",
                json!({
                    "subject": "Old report",
                    "from": "Old <old@example.com>",
                    "to": ["me@example.com"],
                    "date": "2026-01-05T10:00:00Z",
                    "snippet": "archived",
                    "attachments": [],
                    "hasAttachments": false,
                }),
                json!({ "textBody": "obsidian-token budget-2026 quarterly invoice" }),
                100i64,
            ),
            (
                "local-message:s-other",
                json!({
                    "subject": "Someone else",
                    "from": "Other <other@example.com>",
                    "to": ["someone@example.com"],
                    "date": "2026-06-15T10:00:00Z",
                    "snippet": "not to me",
                    "attachments": [],
                    "hasAttachments": false,
                }),
                json!({ "textBody": "obsidian-token budget-2026 quarterly invoice" }),
                150i64,
            ),
            (
                "local-message:s-html-body",
                json!({
                    "subject": "Ops digest",
                    "from": "Ops <ops@example.com>",
                    "to": ["me@example.com"],
                    "date": "2026-06-15T11:00:00Z",
                    "snippet": "routine summary",
                    "attachments": [],
                    "hasAttachments": false,
                }),
                json!({ "htmlBody": "<div>Deep <strong>obsidian-token</strong> inside HTML</div>" }),
                200i64,
            ),
            (
                "local-message:s-meta",
                json!({
                    "subject": "Quarterly Invoice Alpha",
                    "from": "Billing <billing@example.com>",
                    "to": ["me@example.com"],
                    "date": "2026-06-15T12:00:00Z",
                    "snippet": "Summary for quarterly invoice",
                    "attachments": [],
                    "hasAttachments": false,
                }),
                json!({ "htmlBody": "<p>Unrelated body text</p>" }),
                300i64,
            ),
            (
                "local-message:s-att",
                json!({
                    "subject": "Files ready",
                    "from": "Finance <fin@example.com>",
                    "to": ["me@example.com"],
                    "date": "2026-06-15T13:00:00Z",
                    "snippet": "",
                    "attachments": [
                        { "id": "a1", "filename": "budget-2026.pdf", "mimeType": "application/pdf", "size": 120 }
                    ],
                    "hasAttachments": true,
                }),
                json!({ "textBody": "See attached file" }),
                400i64,
            ),
            (
                "local-message:s-multi",
                json!({
                    "subject": "Project Phoenix",
                    "from": "Lead <lead@example.com>",
                    "to": ["me@example.com"],
                    "date": "2026-06-15T14:00:00Z",
                    "snippet": "",
                    "attachments": [],
                    "hasAttachments": false,
                }),
                json!({ "textBody": "Contains emerald-secret in body" }),
                500i64,
            ),
        ];

        for (id, info, body, sort_ts) in rows {
            ldb.execute(
                "INSERT INTO messages (id, folder_id, info, body, unread, starred, sort_ts)
                 VALUES (?1, 'local-folder:archive', ?2, ?3, 1, 0, ?4)",
                params![id, info.to_string(), body.to_string(), sort_ts],
            )
            .unwrap();
        }
        drop(ldb);

        let effects = LocalOpenTestEffects::default();

        // 1) Attachment + date + toMe filter with explicit sortBy and no preview:
        //    metadata resolves the attachment hit with ZERO body loads.
        let att_no_preview = handle_local_search(
            &effects,
            dir.path(),
            &json!({
                "query": "budget-2026",
                "dateFrom": "2026-06-01",
                "dateThrough": "2026-06-30",
                "filterToMe": true,
                "attachmentKind": "pdf",
                "sortBy": "date",
                "includeSearchPreview": false,
            }),
        )
        .unwrap();
        assert_eq!(LAST_SEARCH_BODY_LOADS.with(std::cell::Cell::get), 0);
        let att_arr = att_no_preview.as_array().unwrap();
        assert_eq!(att_arr.len(), 1);
        assert_eq!(att_arr[0]["id"], "local-message:s-att");
        assert_eq!(att_arr[0]["matchedAttachments"], json!(["budget-2026.pdf"]));

        // 2) Same attachment query with includeSearchPreview: true:
        //    5 filtered-out rows skip body load; only s-att loads body to verify !body_hit for preview.
        let att_with_preview = handle_local_search(
            &effects,
            dir.path(),
            &json!({
                "query": "budget-2026",
                "dateFrom": "2026-06-01",
                "dateThrough": "2026-06-30",
                "filterToMe": true,
                "filterAttachments": true,
                "sortBy": "date",
                "includeSearchPreview": true,
            }),
        )
        .unwrap();
        assert_eq!(LAST_SEARCH_BODY_LOADS.with(std::cell::Cell::get), 1);
        assert_eq!(
            att_with_preview[0]["searchPreview"]["field"],
            json!("attachment")
        );

        // 3) Metadata hit (subject + snippet) with date + toMe + sortBy=date + includeSearchPreview:
        //    s-old (date), s-other (toMe), and s-meta (metadata hit) all skip body load -> 3 loads total.
        let meta_hit = handle_local_search(
            &effects,
            dir.path(),
            &json!({
                "query": "Quarterly Invoice",
                "dateFrom": "2026-06-01",
                "dateThrough": "2026-06-30",
                "filterToMe": true,
                "sortBy": "date",
                "includeSearchPreview": true,
            }),
        )
        .unwrap();
        assert_eq!(LAST_SEARCH_BODY_LOADS.with(std::cell::Cell::get), 3);
        let meta_arr = meta_hit.as_array().unwrap();
        assert_eq!(meta_arr.len(), 1);
        assert_eq!(meta_arr[0]["id"], "local-message:s-meta");
        assert_eq!(meta_arr[0]["searchPreview"]["field"], json!("subject"));
        assert!(meta_arr[0]["searchPreview"]["text"]
            .as_str()
            .unwrap()
            .contains("Quarterly Invoice Alpha"));

        // 4) HTML body-only hit: strips HTML and builds body preview; s-old and s-other never load body.
        let body_hit = handle_local_search(
            &effects,
            dir.path(),
            &json!({
                "query": "obsidian-token",
                "dateFrom": "2026-06-01",
                "dateThrough": "2026-06-30",
                "filterToMe": true,
                "includeSearchPreview": true,
            }),
        )
        .unwrap();
        assert_eq!(LAST_SEARCH_BODY_LOADS.with(std::cell::Cell::get), 4);
        let body_arr = body_hit.as_array().unwrap();
        assert_eq!(body_arr.len(), 1);
        assert_eq!(body_arr[0]["id"], "local-message:s-html-body");
        assert_eq!(body_arr[0]["searchPreview"]["field"], json!("body"));
        let body_preview = body_arr[0]["searchPreview"]["text"].as_str().unwrap();
        assert!(body_preview.contains("obsidian-token"));
        assert!(!body_preview.contains("<strong>"));

        // 5) Multi-token query split across subject ("phoenix") and body ("emerald-secret").
        let multi_hit = handle_local_search(
            &effects,
            dir.path(),
            &json!({
                "query": "phoenix emerald-secret",
                "dateFrom": "2026-06-01",
                "dateThrough": "2026-06-30",
                "filterToMe": true,
                "includeSearchPreview": true,
            }),
        )
        .unwrap();
        let multi_arr = multi_hit.as_array().unwrap();
        assert_eq!(multi_arr.len(), 1);
        assert_eq!(multi_arr[0]["id"], "local-message:s-multi");
        assert_eq!(multi_arr[0]["searchPreview"]["field"], json!("subject"));
    }
}
