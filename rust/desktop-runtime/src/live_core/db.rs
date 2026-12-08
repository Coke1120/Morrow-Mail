use std::{
    fmt::Write as _,
    fs, io,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, UNIX_EPOCH},
};

use morrow_ipc_dispatcher::domain::{self, BotAccountEntry};
use morrow_receipt_pdf::document;
use morrow_sqlite_fts::{build_query, Search, SortField};
use rusqlite::{
    functions::FunctionFlags, params, params_from_iter, Connection, OpenFlags, OptionalExtension,
    Row,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::zip_directory;

use super::{
    error_envelope,
    recipient_index::{self, DbIdentity, RecipientIndex},
    PlatformEffects, MAIL_DB, TEMPLATES_DB,
};

const READONLY_BUSY_TIMEOUT_MS: u64 = 2_500;
const READONLY_CACHE_SIZE_KIB: i64 = -16_384;
const STATEMENT_CACHE_CAPACITY: usize = 64;
const LIST_COUNT_CACHE_CAPACITY: usize = 16;
pub(crate) const QUERY_INTERRUPTED_CODE: &str = "__query_interrupted__";

pub(crate) fn is_query_interrupted_envelope(value: &Value) -> bool {
    value["error"]["code"].as_str() == Some(QUERY_INTERRUPTED_CODE)
}

fn map_db_err(err: rusqlite::Error, code: &str, message: &str) -> Value {
    if recipient_index::is_interrupted(&err) {
        error_envelope(QUERY_INTERRUPTED_CODE, "Query interrupted")
    } else {
        error_envelope(code, message)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SummaryColumns {
    pub(crate) has_from_address: bool,
    pub(crate) has_from_display_name: bool,
    pub(crate) has_has_body: bool,
    pub(crate) has_to_json: bool,
    pub(crate) has_cc_json: bool,
    pub(crate) has_bcc_json: bool,
    pub(crate) has_starred: bool,
    pub(crate) has_is_draft: bool,
    pub(crate) has_has_attachments: bool,
}

impl SummaryColumns {
    pub(crate) fn detect(db: &Connection) -> Self {
        let mut cols = Self::default();
        let Ok(mut stmt) = db.prepare_cached("PRAGMA table_info(messages)") else {
            return cols;
        };
        let Ok(mut rows) = stmt.query([]) else {
            return cols;
        };
        while let Ok(Some(row)) = rows.next() {
            let Ok(name) = row.get::<_, String>(1) else {
                continue;
            };
            match name.as_str() {
                "from_address" => cols.has_from_address = true,
                "from_display_name" => cols.has_from_display_name = true,
                "has_body" => cols.has_has_body = true,
                "to_json" => cols.has_to_json = true,
                "cc_json" => cols.has_cc_json = true,
                "bcc_json" => cols.has_bcc_json = true,
                "starred" => cols.has_starred = true,
                "is_draft" => cols.has_is_draft = true,
                "has_attachments" => cols.has_has_attachments = true,
                _ => {}
            }
        }
        cols
    }

    fn select_exprs(&self) -> String {
        let from_address = if self.has_from_address {
            "from_address"
        } else {
            "NULL AS from_address"
        };
        let from_display_name = if self.has_from_display_name {
            "from_display_name"
        } else {
            "NULL AS from_display_name"
        };
        let has_body = if self.has_has_body {
            "has_body"
        } else {
            "0 AS has_body"
        };
        let to_json = if self.has_to_json {
            "to_json"
        } else {
            "'[]' AS to_json"
        };
        let cc_json = if self.has_cc_json {
            "cc_json"
        } else {
            "'[]' AS cc_json"
        };
        let bcc_json = if self.has_bcc_json {
            "bcc_json"
        } else {
            "'[]' AS bcc_json"
        };
        let starred = if self.has_starred {
            "starred"
        } else {
            "0 AS starred"
        };
        let is_draft = if self.has_is_draft {
            "is_draft"
        } else {
            "0 AS is_draft"
        };
        let has_attachments = if self.has_has_attachments {
            "has_attachments"
        } else {
            "0 AS has_attachments"
        };
        format!(
            "id, account_id, folder_path, subject, from_addr, {from_address}, {from_display_name},
             date_iso, unread, {has_body}, thread_id, snippet, list_sort_ts,
             {to_json}, {cc_json}, {bcc_json}, {starred}, {is_draft}, {has_attachments}"
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified_ns: Option<u128>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    nlink: u64,
}

fn file_fingerprint(path: &Path) -> io::Result<FileFingerprint> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Database path must be a regular file without symlinks",
        ));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Database path must not have extra hard links",
        ));
    }
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Ok(FileFingerprint {
        len: meta.len(),
        modified_ns,
        #[cfg(unix)]
        dev: std::os::unix::fs::MetadataExt::dev(&meta),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
        #[cfg(unix)]
        nlink: std::os::unix::fs::MetadataExt::nlink(&meta),
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ListCountScope {
    Primary {
        boxes_json: String,
        filter_unread: bool,
    },
    Folder {
        account_id: String,
        folder_id: String,
        filter_unread: bool,
    },
}

pub(crate) struct CachedDb {
    pub(crate) conn: Connection,
    fingerprint: FileFingerprint,
    pub(crate) data_version: i64,
    count_cache: Vec<(ListCountScope, i64)>,
    pub(crate) summary_cols: SummaryColumns,
    pub(crate) db_identity: Option<DbIdentity>,
}

impl CachedDb {
    fn lookup_count(&self, scope: &ListCountScope) -> Option<i64> {
        self.count_cache
            .iter()
            .find_map(|(k, v)| (k == scope).then_some(*v))
    }

    fn insert_count(&mut self, scope: ListCountScope, total: i64) {
        if let Some((_, existing)) = self.count_cache.iter_mut().find(|(k, _)| k == &scope) {
            *existing = total;
            return;
        }
        if self.count_cache.len() >= LIST_COUNT_CACHE_CAPACITY {
            self.count_cache.remove(0);
        }
        self.count_cache.push((scope, total));
    }

    fn refresh_data_version(&mut self) -> Result<(), ()> {
        let dv: i64 = self
            .conn
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .map_err(|_| ())?;
        if dv != self.data_version {
            self.count_cache.clear();
            self.data_version = dv;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct DbCache {
    mail: Option<CachedDb>,
    templates: Option<CachedDb>,
}

impl DbCache {
    pub fn close_all(&mut self) {
        self.mail = None;
        self.templates = None;
    }

    #[cfg(test)]
    pub(crate) fn has_cached_mail(&self) -> bool {
        self.mail.is_some()
    }

    fn ensure_slot_once<'a>(
        slot: &'a mut Option<CachedDb>,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        directory: &Path,
        filename: &str,
        register_functions: bool,
    ) -> Result<&'a mut CachedDb, (Value, bool)> {
        if let Err((err, transient)) = check_db_sidecars_with_opener(open_file, directory, filename)
        {
            *slot = None;
            return Err((err, transient));
        }
        let Ok(fp) = file_fingerprint(&directory.join(filename)) else {
            *slot = None;
            let db =
                open_readonly_db_after_sidecar_check_with_opener(open_file, directory, filename)?;
            drop(db);
            return Err((
                error_envelope("mail_db", "Synthetic database is unavailable."),
                false,
            ));
        };
        let hit = match slot.as_mut() {
            Some(cached) if cached.fingerprint == fp => cached.refresh_data_version().is_ok(),
            _ => false,
        };
        if !hit {
            *slot = None;
            let db =
                open_readonly_db_after_sidecar_check_with_opener(open_file, directory, filename)?;
            if register_functions {
                register_sqlite_functions(&db).map_err(|_| {
                    (
                        error_envelope("mail_db", "Synthetic mailbox functions failed."),
                        false,
                    )
                })?;
            }
            let dv = db
                .pragma_query_value(None, "data_version", |row| row.get(0))
                .unwrap_or(0);
            let (summary_cols, db_identity) = if filename == MAIL_DB {
                (
                    SummaryColumns::detect(&db),
                    recipient_index::read_db_identity(&db, &directory.join(filename)),
                )
            } else {
                (SummaryColumns::default(), None)
            };
            *slot = Some(CachedDb {
                conn: db,
                fingerprint: fp,
                data_version: dv,
                count_cache: Vec::new(),
                summary_cols,
                db_identity,
            });
        }
        Ok(slot.as_mut().expect("cached database slot populated"))
    }

    fn ensure_slot_with_opener<'a>(
        slot: &'a mut Option<CachedDb>,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: Option<&AtomicUsize>,
        directory: &Path,
        filename: &str,
        register_functions: bool,
    ) -> Result<&'a mut CachedDb, Value> {
        const MAX_SPOKE_RETRY_ATTEMPTS: usize = 25;
        let is_active = || active_spokes.is_some_and(|c| c.load(Ordering::SeqCst) > 0);
        let mut saw_active = is_active();
        let mut attempt = 0usize;
        loop {
            match Self::ensure_slot_once(slot, open_file, directory, filename, register_functions) {
                Ok(_) => return Ok(slot.as_mut().expect("cached database slot populated")),
                Err((err, true)) => {
                    let active_now = is_active();
                    if active_now && attempt + 1 < MAX_SPOKE_RETRY_ATTEMPTS {
                        saw_active = true;
                        attempt += 1;
                        std::thread::sleep(Duration::from_millis(10));
                    } else if saw_active && !active_now {
                        saw_active = false;
                    } else {
                        return Err(err);
                    }
                }
                Err((err, false)) => return Err(err),
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn with_mail_db<T>(
        &mut self,
        effects: &dyn PlatformEffects,
        directory: &Path,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            &open_file,
            None,
            directory,
            MAIL_DB,
            true,
        )?;
        f(cached)
    }

    pub(crate) fn with_mail_db_shared<T>(
        &mut self,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: &AtomicUsize,
        directory: &Path,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            open_file,
            Some(active_spokes),
            directory,
            MAIL_DB,
            true,
        )?;
        f(cached)
    }

    #[allow(dead_code)]
    pub(crate) fn with_optional_mail_db<T>(
        &mut self,
        effects: &dyn PlatformEffects,
        directory: &Path,
        f: impl FnOnce(Option<&mut CachedDb>) -> T,
    ) -> T {
        let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            &open_file,
            None,
            directory,
            MAIL_DB,
            true,
        )
        .ok();
        f(cached)
    }

    pub(crate) fn with_optional_mail_db_shared<T>(
        &mut self,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: &AtomicUsize,
        directory: &Path,
        f: impl FnOnce(Option<&mut CachedDb>) -> T,
    ) -> T {
        let cached = Self::ensure_slot_with_opener(
            &mut self.mail,
            open_file,
            Some(active_spokes),
            directory,
            MAIL_DB,
            true,
        )
        .ok();
        f(cached)
    }

    #[allow(dead_code)]
    pub(crate) fn with_templates_db<T>(
        &mut self,
        effects: &dyn PlatformEffects,
        directory: &Path,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
        let cached = Self::ensure_slot_with_opener(
            &mut self.templates,
            &open_file,
            None,
            directory,
            TEMPLATES_DB,
            false,
        )?;
        f(cached)
    }

    pub(crate) fn with_templates_db_shared<T>(
        &mut self,
        open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
        active_spokes: &AtomicUsize,
        directory: &Path,
        f: impl FnOnce(&mut CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let cached = Self::ensure_slot_with_opener(
            &mut self.templates,
            open_file,
            Some(active_spokes),
            directory,
            TEMPLATES_DB,
            false,
        )?;
        f(cached)
    }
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

fn check_db_sidecars_with_opener(
    open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
    directory: &Path,
    db_name: &str,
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
        match open_file(directory, &format!("{db_name}{suffix}")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(file) if journal && file.metadata().is_ok_and(|m| m.len() == 0) => {}
            Ok(_) if journal => {
                return Err((
                    error_envelope(
                        "mail_journal",
                        "The mail journal needs replay before the mailbox can be read.",
                    ),
                    false,
                ));
            }
            Ok(_) if suffix == "-journal" => {
                return Err((
                    error_envelope(
                        "mail_sidecar",
                        "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                    ),
                    true,
                ));
            }
            Err(err) if suffix == "-journal" && is_sharing_violation(&err) => {
                return Err((
                    error_envelope(
                        "mail_sidecar",
                        "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                    ),
                    true,
                ));
            }
            _ => {
                return Err((
                    error_envelope(
                        "mail_sidecar",
                        "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                    ),
                    false,
                ));
            }
        }
    }
    Ok(())
}

pub fn check_db_sidecars(
    effects: &dyn PlatformEffects,
    directory: &Path,
    db_name: &str,
) -> Result<(), Value> {
    let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
    check_db_sidecars_with_opener(&open_file, directory, db_name).map_err(|(err, _)| err)
}

fn open_readonly_db_after_sidecar_check_with_opener(
    open_file: &dyn Fn(&Path, &str) -> io::Result<fs::File>,
    directory: &Path,
    filename: &str,
) -> Result<Connection, (Value, bool)> {
    let db_path = directory.join(filename);
    let file = open_file(directory, filename).map_err(|err| {
        let transient = is_sharing_violation(&err);
        let code = if filename == TEMPLATES_DB && err.kind() == io::ErrorKind::NotFound {
            "mail_not_ready"
        } else {
            "mail_db"
        };
        let message = if code == "mail_not_ready" {
            "Local mail is still opening. Try again when the mailbox is ready."
        } else {
            "Synthetic database is unavailable."
        };
        (error_envelope(code, message), transient)
    })?;
    drop(file);
    let _ = &db_path;
    let canon_dir =
        super::updater::strip_windows_verbatim(fs::canonicalize(directory).map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database is unavailable."),
                false,
            )
        })?);
    let canon_db_path = canon_dir.join(filename);
    let db = Connection::open_with_flags(
        &canon_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| {
        (
            error_envelope("mail_db", "Synthetic database could not be opened."),
            false,
        )
    })?;
    db.busy_timeout(Duration::from_millis(READONLY_BUSY_TIMEOUT_MS))
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.pragma_update(None, "temp_store", "MEMORY")
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.pragma_update(None, "trusted_schema", false)
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.pragma_update(None, "cache_size", READONLY_CACHE_SIZE_KIB)
        .map_err(|_| {
            (
                error_envelope("mail_db", "Synthetic database configuration failed."),
                false,
            )
        })?;
    db.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    Ok(db)
}

fn open_readonly_db_after_sidecar_check(
    effects: &dyn PlatformEffects,
    directory: &Path,
    filename: &str,
) -> Result<Connection, Value> {
    let open_file = |dir: &Path, name: &str| effects.open_regular_profile_file(dir, name);
    open_readonly_db_after_sidecar_check_with_opener(&open_file, directory, filename)
        .map_err(|(err, _)| err)
}

pub fn open_readonly_db(
    effects: &dyn PlatformEffects,
    directory: &Path,
    filename: &str,
) -> Result<Connection, Value> {
    check_db_sidecars(effects, directory, filename)?;
    open_readonly_db_after_sidecar_check(effects, directory, filename)
}

pub fn open_mail_db(effects: &dyn PlatformEffects, directory: &Path) -> Result<Connection, Value> {
    let db = open_readonly_db(effects, directory, MAIL_DB)?;
    register_sqlite_functions(&db)
        .map_err(|_| error_envelope("mail_db", "Synthetic mailbox functions failed."))?;
    Ok(db)
}

pub fn register_sqlite_functions(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "morrow_to_me",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let to_json: Option<String> = ctx.get(0)?;
            let account_email: Option<String> = ctx.get(1)?;
            let owner = account_email
                .as_deref()
                .map(bare_address)
                .filter(|s| !s.is_empty());
            let Some(owner) = owner else {
                return Ok(0_i64);
            };
            let Some(to_json) = to_json.as_deref() else {
                return Ok(0_i64);
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(to_json) else {
                return Ok(0_i64);
            };
            let matched = items.iter().any(|item| {
                let raw = match item {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => obj
                        .get("address")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("email").and_then(Value::as_str)),
                    _ => None,
                };
                raw.is_some_and(|r| bare_address(r) == owner)
            });
            Ok(i64::from(matched))
        },
    )?;
    db.create_scalar_function(
        "morrow_first_draft_to",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let to_json: Option<String> = ctx.get(0)?;
            let Some(to_json) = to_json.as_deref() else {
                return Ok(String::new());
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(to_json) else {
                return Ok(String::new());
            };
            let first = items
                .into_iter()
                .find_map(|item| match item {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                    Value::Object(obj) => {
                        let addr = obj
                            .get("address")
                            .or_else(|| obj.get("email"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let name = obj
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default();
                        if name.is_empty() {
                            Some(addr.to_owned())
                        } else {
                            Some(format!("{name} <{addr}>"))
                        }
                    }
                    _ => None,
                })
                .unwrap_or_default();
            Ok(first)
        },
    )?;
    Ok(())
}

pub fn bare_address(raw: &str) -> String {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_suffix('>')
        .and_then(|head| head.rsplit_once('<'))
        .map_or(trimmed, |(_, addr)| addr.trim());
    if let Some((local, domain)) = candidate.split_once('@') {
        if !local.is_empty() && domain.contains('.') && !candidate.contains(char::is_whitespace) {
            return candidate.to_lowercase();
        }
    }
    String::new()
}

pub fn sender_preview(raw: String, address: Option<String>, name: Option<String>) -> String {
    let addr = address
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&raw)
        .trim();
    if let Some(name) = name.filter(|s| !s.is_empty()) {
        let bare = bare_address(addr);
        if !bare.is_empty() {
            return format!("{name} <{bare}>");
        }
    }
    raw
}

fn parse_json_array(raw: Option<String>) -> Value {
    raw.as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]))
}

fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    let from = sender_preview(row.get(4)?, row.get(5)?, row.get(6)?);
    let to = parse_json_array(row.get::<_, Option<String>>(13)?);
    let cc = parse_json_array(row.get::<_, Option<String>>(14)?);
    let bcc = parse_json_array(row.get::<_, Option<String>>(15)?);
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "accountId": row.get::<_, String>(1)?,
        "folderId": row.get::<_, String>(2)?,
        "subject": row.get::<_, String>(3)?,
        "from": from,
        "date": row.get::<_, String>(7)?,
        "unread": row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
        "hasBody": row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
        "threadId": row.get::<_, Option<String>>(10)?,
        "snippet": row.get::<_, Option<String>>(11)?.unwrap_or_default(),
        "listSortTs": row.get::<_, i64>(12)?,
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "isStarred": row.get::<_, Option<i64>>(16)?.unwrap_or(0) != 0,
        "isDraft": row.get::<_, Option<i64>>(17)?.unwrap_or(0) != 0,
        "hasAttachments": row.get::<_, Option<i64>>(18)?.unwrap_or(0) != 0,
    }))
}

pub fn read_full_email(
    db: &Connection,
    account_id: Option<&str>,
    email_id: &str,
) -> Result<Option<Value>, Value> {
    let cols = SummaryColumns::detect(db);
    let starred_expr = if cols.has_starred {
        "starred"
    } else {
        "0 AS starred"
    };
    let full_sql = format!(
        "SELECT id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                date_iso, unread, has_body, body_complete, body_warning, thread_id, snippet,
                list_sort_ts, text_body, html_body, to_json, cc_json, bcc_json,
                attachments_json, is_draft, draft_pending, rfc_message_id, in_reply_to,
                {starred_expr}
         FROM main.messages
         WHERE id COLLATE BINARY = ?1 AND (?2 IS NULL OR account_id COLLATE BINARY = ?2)"
    );
    let mut stmt = db
        .prepare_cached(&full_sql)
        .map_err(|_| error_envelope("mail_db", "Message query failed."))?;
    let mut rows = stmt
        .query(params![email_id, account_id])
        .map_err(|_| error_envelope("mail_db", "Message query failed."))?;
    let Some(row) = rows
        .next()
        .map_err(|_| error_envelope("mail_db", "Message query failed."))?
    else {
        return Ok(None);
    };
    let subject: String = row.get(3).unwrap_or_default();
    let from_raw: String = row.get(4).unwrap_or_default();
    let from_addr: Option<String> = row.get(5).unwrap_or(None);
    let from_name: Option<String> = row.get(6).unwrap_or(None);
    let text_body: Option<String> = row.get(15).unwrap_or(None);
    let html_body: Option<String> = row.get(16).unwrap_or(None);
    let attachments_json: String = row.get(20).unwrap_or_else(|_| "[]".into());
    let attachments: Value = serde_json::from_str(&attachments_json).unwrap_or_else(|_| json!([]));
    let to = parse_json_array(row.get::<_, Option<String>>(17).unwrap_or(None));
    let cc = parse_json_array(row.get::<_, Option<String>>(18).unwrap_or(None));
    let bcc = parse_json_array(row.get::<_, Option<String>>(19).unwrap_or(None));
    let is_draft = row.get::<_, i64>(21).unwrap_or(0) != 0;
    let draft_pending = row.get::<_, i64>(22).unwrap_or(0) != 0;
    let is_starred = row.get::<_, Option<i64>>(25).unwrap_or(None).unwrap_or(0) != 0;
    let mut revision = String::with_capacity(64);
    for byte in Sha256::digest(format!(
        "{}:{}:{}",
        email_id,
        subject,
        text_body.as_deref().unwrap_or_default()
    )) {
        let _ = write!(revision, "{byte:02x}");
    }
    Ok(Some(json!({
        "id": row.get::<_, String>(0).unwrap_or_default(),
        "accountId": row.get::<_, String>(1).unwrap_or_default(),
        "folderId": row.get::<_, String>(2).unwrap_or_default(),
        "subject": subject,
        "from": sender_preview(from_raw, from_addr.clone(), from_name.clone()),
        "fromAddress": from_addr,
        "fromDisplayName": from_name,
        "date": row.get::<_, String>(7).unwrap_or_default(),
        "unread": row.get::<_, i64>(8).unwrap_or(0) != 0,
        "isStarred": is_starred,
        "hasBody": row.get::<_, i64>(9).unwrap_or(0) != 0,
        "bodyComplete": row.get::<_, i64>(10).unwrap_or(0) != 0,
        "bodyWarning": row.get::<_, Option<String>>(11).unwrap_or(None).unwrap_or_default(),
        "threadId": row.get::<_, Option<String>>(12).unwrap_or(None),
        "snippet": row.get::<_, Option<String>>(13).unwrap_or(None).unwrap_or_default(),
        "listSortTs": row.get::<_, i64>(14).unwrap_or(0),
        "textBody": text_body,
        "htmlBody": html_body,
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "attachments": attachments,
        "hasAttachments": attachments.as_array().is_some_and(|a| !a.is_empty()),
        "isDraft": is_draft,
        "draftPending": draft_pending,
        "draftRevision": revision,
        "messageId": row.get::<_, Option<String>>(23).unwrap_or(None),
        "inReplyTo": row.get::<_, Option<String>>(24).unwrap_or(None),
        "bodyEpoch": 0,
    })))
}

pub fn read_thread(
    db: &Connection,
    account_id: &str,
    thread_id: &str,
) -> Result<Vec<Value>, Value> {
    let select_cols = SummaryColumns::detect(db).select_exprs();
    let thread_sql = format!(
        "SELECT {select_cols}
         FROM main.messages
         WHERE account_id COLLATE BINARY = ?1 AND thread_id COLLATE BINARY = ?2
         ORDER BY list_sort_ts ASC, id COLLATE BINARY ASC"
    );
    let mut stmt = db
        .prepare_cached(&thread_sql)
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?;
    let rows = stmt
        .query_map(params![account_id, thread_id], map_summary_row)
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?;
    Ok(rows)
}

pub fn read_receipt_email(
    db: &Connection,
    account_id: &str,
    email_id: &str,
) -> Result<document::Email, Value> {
    let email = read_full_email(db, Some(account_id), email_id)?.ok_or_else(|| {
        error_envelope("email-gone", "That message is no longer in this mailbox.")
    })?;
    Ok(document::Email {
        subject: email["subject"].as_str().map(str::to_owned),
        from_address: email["fromAddress"]
            .as_str()
            .or_else(|| email["from"].as_str())
            .map(str::to_owned),
        date: email["date"].as_str().map(str::to_owned),
        html_body: email["htmlBody"].as_str().map(str::to_owned),
        text_body: email["textBody"].as_str().map(str::to_owned),
        has_body: email["hasBody"] == true,
        body_complete: email["bodyComplete"] == true,
        body_warning: email["bodyWarning"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        encoding_warning: None,
    })
}

pub fn parse_date_bounds(
    date_from: Option<&str>,
    date_through: Option<&str>,
) -> Result<(Option<String>, Option<String>), Value> {
    fn days_in_month(year: i32, month: u32) -> u32 {
        match month {
            4 | 6 | 9 | 11 => 30,
            2 => {
                let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
                if leap {
                    29
                } else {
                    28
                }
            }
            _ => 31,
        }
    }

    fn parse_ymd(value: &str) -> Result<(i32, u32, u32), Value> {
        let parts: Vec<&str> = value.split('-').collect();
        if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
            return Err(error_envelope("search_date", "Enter a valid search date."));
        }
        let year = parts[0]
            .parse::<i32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        let month = parts[1]
            .parse::<u32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        let day = parts[2]
            .parse::<u32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        if !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || day > days_in_month(year, month)
        {
            return Err(error_envelope("search_date", "Enter a valid search date."));
        }
        Ok((year, month, day))
    }

    let from = match date_from.filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_ymd(raw)?),
        None => None,
    };
    let through = match date_through.filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_ymd(raw)?),
        None => None,
    };
    if let (Some(f), Some(t)) = (from, through) {
        if f > t {
            return Err(error_envelope(
                "search_date",
                "Start date must be on or before end date.",
            ));
        }
    }
    let from_iso = from.map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}T00:00:00.000Z"));
    let before_iso = through.map(|(y, m, d)| {
        let max_day = days_in_month(y, m);
        let (ny, nm, nd) = if d < max_day {
            (y, m, d + 1)
        } else if m < 12 {
            (y, m + 1, 1)
        } else {
            (y + 1, 1, 1)
        };
        format!("{ny:04}-{nm:02}-{nd:02}T00:00:00.000Z")
    });
    Ok((from_iso, before_iso))
}

pub fn derive_db_local_link_proof(
    db: &Connection,
    account_id: &str,
    message_id: &str,
    body_epoch: Option<i64>,
) -> Option<String> {
    if account_id.is_empty() || message_id.is_empty() || body_epoch.is_some_and(|epoch| epoch != 0)
    {
        return None;
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT m.folder_path, m.is_draft, m.draft_pending, m.body_complete, m.body_warning,
                    m.rfc_message_id, m.subject, m.text_body, m.html_body, f.well_known
             FROM main.messages m
             LEFT JOIN main.folders f
               ON f.account_id COLLATE BINARY = m.account_id
              AND f.path COLLATE BINARY = m.folder_path
             WHERE m.account_id COLLATE BINARY = ?1 AND m.id COLLATE BINARY = ?2",
        )
        .ok()?;
    let row = stmt
        .query_row(params![account_id, message_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })
        .ok()?;
    let (
        folder_path,
        is_draft,
        draft_pending,
        body_complete,
        body_warning,
        rfc_message_id,
        subject,
        text_body,
        html_body,
        well_known,
    ) = row;
    let normalized_folder: String = well_known
        .unwrap_or_default()
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace() && *ch != '_' && *ch != '-')
        .collect();
    if is_draft != 0
        || draft_pending != 0
        || body_complete == 0
        || body_warning.as_deref().is_some_and(|w| !w.is_empty())
        || matches!(
            normalized_folder.as_str(),
            "trash" | "deleteditems" | "junk" | "junkemail" | "spam"
        )
    {
        return None;
    }
    let identity = json!([
        account_id,
        message_id,
        folder_path,
        rfc_message_id,
        subject,
        text_body,
        html_body,
    ]);
    let mut proof_hex = String::with_capacity(64);
    for byte in Sha256::digest(identity.to_string().as_bytes()) {
        let _ = write!(proof_hex, "{byte:02x}");
    }
    Some(proof_hex)
}

pub fn handle_bot_get_access(effects: &dyn PlatformEffects, directory: &Path) -> Value {
    let db = open_mail_db(effects, directory).ok();
    handle_bot_get_access_with_db(db.as_ref())
}

pub(crate) fn handle_bot_get_access_with_db(db: Option<&Connection>) -> Value {
    let accounts = match db {
        Some(db) => db
            .prepare_cached("SELECT id, email, label FROM main.accounts ORDER BY id")
            .and_then(|mut stmt| {
                stmt.query_map([], |row| {
                    Ok(BotAccountEntry {
                        account_id: row.get::<_, String>(0)?,
                        email: row.get::<_, String>(1)?,
                        display_name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default(),
        None => Vec::new(),
    };
    json!({ "value": { "success": true, "data": domain::bot_get_access_snapshot(accounts) } })
}

pub fn handle_list_templates(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_readonly_db(effects, directory, TEMPLATES_DB)?;
    handle_list_templates_with_db(&db, payload)
}

pub(crate) fn handle_list_templates_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let req = domain::parse_list_templates_request(payload).map_err(|err| json!(err))?;
    let account = req.account_id;
    let known: bool = db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)")
        .map_err(|_| error_envelope("mail_db", "Templates account query failed."))?
        .query_row([account], |row| row.get(0))
        .map_err(|_| error_envelope("mail_db", "Templates account query failed."))?;
    if !known {
        return Err(error_envelope(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ));
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT id, name, subject, html_body FROM main.mail_templates
             WHERE account_id COLLATE BINARY = ?1 ORDER BY name COLLATE NOCASE, id",
        )
        .map_err(|_| error_envelope("mail_db", "Templates query failed."))?;
    let rows = stmt
        .query_map([account], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "subject": row.get::<_, String>(2)?,
                "htmlBody": row.get::<_, String>(3)?,
            }))
        })
        .map_err(|_| error_envelope("mail_db", "Templates query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Templates query failed."))?;
    Ok(json!(rows))
}

pub fn handle_preview_attachment_data(
    effects: &dyn PlatformEffects,
    directory: &Path,
    seed: Option<&Value>,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_preview_attachment_data_with_db(&db, seed, payload)
}

pub(crate) fn handle_preview_attachment_data_with_db(
    db: &Connection,
    seed: Option<&Value>,
    payload: &Value,
) -> Result<Value, Value> {
    let query =
        domain::parse_preview_attachment_request(seed, payload).map_err(|err| json!(err))?;
    let has_table: bool = db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('zip_attachments') WHERE schema = 'main' AND type = 'table')",
        )
        .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?
        .query_row([], |row| row.get(0))
        .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?;
    if !has_table {
        return Err(error_envelope(
            "not-found",
            "That attachment is no longer available.",
        ));
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT CASE WHEN length(data) <= ?5 THEN data END FROM main.zip_attachments
             WHERE account_id COLLATE BINARY = ?1 AND email_id COLLATE BINARY = ?2
               AND attachment_id COLLATE BINARY = ?3
               AND EXISTS (
                   SELECT 1 FROM main.messages
                   WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
                     AND has_body = 1 AND text_body IS NOT NULL
               )
             GROUP BY attachment_id COLLATE BINARY
             HAVING count(*) = 1 AND typeof(data) = 'blob' AND filename <> ''
               AND (?4 IS NULL OR filename COLLATE BINARY = ?4)",
        )
        .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?;
    let bytes: Option<Vec<u8>> = stmt
        .query_row(
            params![
                query.account_id,
                query.email_id,
                query.attachment_id,
                query.filename,
                zip_directory::MAX_BYTES
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?
        .ok_or_else(|| error_envelope("not-found", "That attachment is no longer available."))?;
    let bytes = bytes.ok_or_else(|| error_envelope("too-large", zip_directory::TOO_LARGE))?;
    zip_directory::read(&bytes).map_err(|msg| error_envelope("invalid-data-preview", msg))
}

pub fn handle_list_accounts(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_list_accounts_with_db(&db)
}

pub(crate) fn handle_list_accounts_with_db(db: &Connection) -> Result<Value, Value> {
    let mut stmt = db
        .prepare_cached("SELECT id, email, label, profile FROM main.accounts ORDER BY id")
        .map_err(|_| error_envelope("mail_db", "Accounts query failed."))?;
    let accounts = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|_| error_envelope("mail_db", "Accounts query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Accounts query failed."))?;
    let mut folder_stmt = db
        .prepare_cached(
            "SELECT path, name, well_known FROM main.folders WHERE account_id COLLATE BINARY = ?1
             ORDER BY (path COLLATE BINARY = 'INBOX') DESC, path COLLATE BINARY",
        )
        .map_err(|_| error_envelope("mail_db", "Folders query failed."))?;
    let mut out = Vec::with_capacity(accounts.len());
    for (id, email, label, profile) in accounts {
        let primary = folder_stmt
            .query_map([&id], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "name": row.get::<_, String>(1)?,
                    "wellKnownName": row.get::<_, Option<String>>(2)?,
                }))
            })
            .map_err(|_| error_envelope("mail_db", "Folders query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| error_envelope("mail_db", "Folders query failed."))?;
        out.push(json!({
            "id": id,
            "email": email,
            "label": label,
            "profile": profile.unwrap_or_else(|| "custom".into()),
            "folders": { "primary": primary },
        }));
    }
    Ok(json!(out))
}

fn sqlite_ref_to_json(val: rusqlite::types::ValueRef<'_>) -> Value {
    use rusqlite::types::ValueRef;
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::Array(bytes.iter().map(|b| json!(b)).collect()),
    }
}

/// Read sanitized account rows from `main.accounts` for Spoke crates, supporting both
/// minimal 4-column test fixtures and full 18-column production schemas.
pub fn list_spoke_accounts(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Value, String> {
    let db = open_mail_db(effects, directory).map_err(|envelope| {
        let code = envelope["error"]["code"].as_str().unwrap_or("mail_db");
        let message = envelope["error"]["message"]
            .as_str()
            .unwrap_or("Synthetic database is unavailable.");
        format!("{code}: {message}")
    })?;
    let mut stmt = db
        .prepare("SELECT * FROM main.accounts")
        .map_err(|_| "mail_db: Accounts query failed.".to_owned())?;
    let columns: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
    let mut rows = stmt
        .query([])
        .map_err(|_| "mail_db: Accounts query failed.".to_owned())?;
    let mut records: Vec<(i64, String, Value)> = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|_| "mail_db: Accounts query failed.".to_owned())?
    {
        let mut map = serde_json::Map::new();
        for (idx, col) in columns.iter().enumerate() {
            let value = sqlite_ref_to_json(
                row.get_ref(idx)
                    .map_err(|_| "mail_db: Accounts query failed.".to_owned())?,
            );
            map.insert(col.clone(), value);
        }
        let get_or_null = |key: &str| map.get(key).cloned().unwrap_or(Value::Null);
        let non_empty_str_or = |key: &str, default: &str| -> Value {
            match map.get(key).and_then(Value::as_str) {
                Some(s) if !s.is_empty() => Value::String(s.to_owned()),
                _ => Value::String(default.to_owned()),
            }
        };
        let created_at = map.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let id_val = get_or_null("id");
        let sort_id = id_val.as_str().unwrap_or_default().to_owned();
        let entry = json!({
            "id": id_val,
            "email": get_or_null("email"),
            "username": get_or_null("username"),
            "profile": get_or_null("profile"),
            "label": get_or_null("label"),
            "display_name": get_or_null("display_name"),
            "auth_kind": non_empty_str_or("auth_kind", "password"),
            "mail_transport": non_empty_str_or("mail_transport", "imap"),
            "gmail_generation": get_or_null("gmail_generation"),
            "imap_host": get_or_null("imap_host"),
            "imap_port": get_or_null("imap_port"),
            "imap_tls": get_or_null("imap_tls"),
            "smtp_host": get_or_null("smtp_host"),
            "smtp_port": get_or_null("smtp_port"),
            "smtp_tls": get_or_null("smtp_tls"),
            "delimiter": non_empty_str_or("delimiter", "/"),
            "auth_error": get_or_null("auth_error"),
            "created_at": created_at,
        });
        records.push((created_at, sort_id, entry));
    }
    records.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(Value::Array(
        records.into_iter().map(|(_, _, entry)| entry).collect(),
    ))
}

pub fn handle_list_from_cache(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    let summary_cols = SummaryColumns::detect(&db);
    let mut cache = CachedDb {
        conn: db,
        fingerprint: FileFingerprint {
            len: 0,
            modified_ns: None,
            #[cfg(unix)]
            dev: 0,
            #[cfg(unix)]
            ino: 0,
            #[cfg(unix)]
            nlink: 1,
        },
        data_version: 0,
        count_cache: Vec::new(),
        summary_cols,
        db_identity: None,
    };
    handle_list_from_cache_with_db(&mut cache, payload)
}

pub(crate) fn handle_list_from_cache_with_db(
    cached: &mut CachedDb,
    payload: &Value,
) -> Result<Value, Value> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MailboxRef {
        account_id: String,
        path: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ListQuery {
        account_id: Option<String>,
        folder_id: Option<String>,
        folder_key: Option<String>,
        mailboxes: Option<Vec<MailboxRef>>,
        #[serde(default = "default_list_limit")]
        limit: u32,
        #[serde(default)]
        offset: u32,
        sort_by: Option<String>,
        sort_direction: Option<String>,
        filter_unread: Option<bool>,
        known_total: Option<i64>,
    }
    fn default_list_limit() -> u32 {
        200
    }

    let query = ListQuery::deserialize(payload)
        .map_err(|_| error_envelope("invalid_list", "Invalid cached mail list request."))?;
    if !(1..=2000).contains(&query.limit) {
        return Err(error_envelope(
            "invalid_list",
            "Invalid cached mail page limit.",
        ));
    }
    let filter_unread = query.filter_unread == Some(true);
    let unread_clause = if filter_unread { " AND unread = 1" } else { "" };
    let order_col = match query.sort_by.as_deref() {
        Some("sender") => "COALESCE(NULLIF(from_display_name, ''), from_addr, '') COLLATE NOCASE",
        Some("subject") => "COALESCE(subject, '') COLLATE NOCASE",
        _ => "list_sort_ts",
    };
    let direction = if query.sort_direction.as_deref() == Some("asc") {
        "ASC"
    } else {
        "DESC"
    };

    let select_cols = cached.summary_cols.select_exprs();

    if query.folder_key.as_deref() == Some("primary") {
        let pairs: Vec<(String, String)> = match query.mailboxes {
            Some(boxes) => boxes
                .into_iter()
                .filter(|b| !b.account_id.is_empty() && !b.path.is_empty())
                .map(|b| (b.account_id, b.path))
                .collect(),
            None => cached
                .conn
                .prepare_cached(
                    "SELECT account_id, path FROM main.folders WHERE well_known = 'inbox'",
                )
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?,
        };
        if pairs.is_empty() {
            return Ok(
                json!({ "emails": [], "total": 0, "initialSyncDone": true, "hasMoreInCache": false }),
            );
        }
        let boxes_json = json!(pairs
            .iter()
            .map(|(a, p)| json!({ "a": a, "p": p }))
            .collect::<Vec<_>>())
        .to_string();
        let scope_sql = format!(
            "EXISTS (SELECT 1 FROM json_each(?1) j WHERE json_extract(j.value, '$.a') = account_id COLLATE BINARY AND json_extract(j.value, '$.p') = folder_path COLLATE BINARY){unread_clause}"
        );
        let scope = ListCountScope::Primary {
            boxes_json: boxes_json.clone(),
            filter_unread,
        };
        let total = if query.offset > 0 {
            if let Some(known) = query.known_total.filter(|&n| n >= 0) {
                known
            } else if let Some(cached_total) = cached.lookup_count(&scope) {
                cached_total
            } else {
                let count_sql = format!("SELECT COUNT(*) FROM main.messages WHERE {scope_sql}");
                let computed: i64 = cached
                    .conn
                    .prepare_cached(&count_sql)
                    .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?
                    .query_row([&boxes_json], |row| row.get(0))
                    .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?;
                cached.insert_count(scope, computed);
                computed
            }
        } else {
            let count_sql = format!("SELECT COUNT(*) FROM main.messages WHERE {scope_sql}");
            let computed: i64 = cached
                .conn
                .prepare_cached(&count_sql)
                .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?
                .query_row([&boxes_json], |row| row.get(0))
                .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?;
            cached.insert_count(scope, computed);
            computed
        };
        let list_sql = format!(
            "SELECT {select_cols}
             FROM main.messages WHERE {scope_sql}
             ORDER BY {order_col} {direction}, id COLLATE BINARY {direction}
             LIMIT ?2 OFFSET ?3"
        );
        let mut stmt = cached
            .conn
            .prepare_cached(&list_sql)
            .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
        let emails = stmt
            .query_map(
                params![boxes_json, i64::from(query.limit), i64::from(query.offset)],
                map_summary_row,
            )
            .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
        let has_more = i64::from(query.offset) + (emails.len() as i64) < total;
        return Ok(json!({
            "emails": emails,
            "total": total,
            "initialSyncDone": true,
            "hasMoreInCache": has_more,
        }));
    }

    let account_id = query
        .account_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("unknown_folder", "Unknown synthetic mailbox"))?;
    let folder_id = query
        .folder_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("unknown_folder", "Unknown synthetic folder"))?;
    let known: bool = cached
        .conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2)",
        )
        .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?
        .query_row(params![account_id, folder_id], |row| row.get(0))
        .map_err(|err| map_db_err(err, "mail_db", "Folders query failed."))?;
    if !known {
        return Err(error_envelope("unknown_folder", "Unknown synthetic folder"));
    }

    let scope = ListCountScope::Folder {
        account_id: account_id.to_owned(),
        folder_id: folder_id.to_owned(),
        filter_unread,
    };
    let total = if query.offset > 0 {
        if let Some(known) = query.known_total.filter(|&n| n >= 0) {
            known
        } else if let Some(cached_total) = cached.lookup_count(&scope) {
            cached_total
        } else {
            let count_sql = format!(
                "SELECT COUNT(*) FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1 AND folder_path COLLATE BINARY = ?2{unread_clause}"
            );
            let computed: i64 = cached
                .conn
                .prepare_cached(&count_sql)
                .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?
                .query_row(params![account_id, folder_id], |row| row.get(0))
                .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?;
            cached.insert_count(scope, computed);
            computed
        }
    } else {
        let count_sql = format!(
            "SELECT COUNT(*) FROM main.messages
             WHERE account_id COLLATE BINARY = ?1 AND folder_path COLLATE BINARY = ?2{unread_clause}"
        );
        let computed: i64 = cached
            .conn
            .prepare_cached(&count_sql)
            .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?
            .query_row(params![account_id, folder_id], |row| row.get(0))
            .map_err(|err| map_db_err(err, "mail_db", "Message count failed."))?;
        cached.insert_count(scope, computed);
        computed
    };

    let list_sql = format!(
        "SELECT {select_cols}
         FROM main.messages
         WHERE account_id COLLATE BINARY = ?1 AND folder_path COLLATE BINARY = ?2{unread_clause}
         ORDER BY {order_col} {direction}, id COLLATE BINARY {direction}
         LIMIT ?3 OFFSET ?4"
    );
    let mut stmt = cached
        .conn
        .prepare_cached(&list_sql)
        .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
    let emails = stmt
        .query_map(
            params![
                account_id,
                folder_id,
                i64::from(query.limit),
                i64::from(query.offset)
            ],
            map_summary_row,
        )
        .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| map_db_err(err, "mail_db", "Message list query failed."))?;
    let has_more = i64::from(query.offset) + (emails.len() as i64) < total;
    Ok(json!({
        "emails": emails,
        "total": total,
        "initialSyncDone": true,
        "hasMoreInCache": has_more,
    }))
}

pub fn handle_search(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_search_with_db(&db, payload)
}

pub(crate) fn handle_search_with_db(db: &Connection, payload: &Value) -> Result<Value, Value> {
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct SearchPayload {
        query: String,
        tokens: Option<Vec<String>>,
        account_id: Option<String>,
        account_required: bool,
        folder_id: Option<String>,
        date_from: Option<String>,
        date_through: Option<String>,
        filter_to_me: bool,
        sort_by: Option<String>,
        sort_direction: Option<String>,
        include_draft_to: bool,
        timeline: bool,
        limit: Option<f64>,
    }

    let req = SearchPayload::deserialize(payload)
        .map_err(|_| error_envelope("search_invalid", "Invalid search request."))?;
    if let Some(account_id) = req.account_id.as_deref().filter(|s| !s.is_empty()) {
        let exists: bool = db
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)",
            )
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?
            .query_row([account_id], |row| row.get(0))
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?;
        if !exists {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        }
    }
    if let Some(folder_id) = req.folder_id.as_deref().filter(|s| !s.is_empty()) {
        let Some(account_id) = req.account_id.as_deref().filter(|s| !s.is_empty()) else {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        };
        let exists: bool = db
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2)",
            )
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?
            .query_row(params![account_id, folder_id], |row| row.get(0))
            .map_err(|err| map_db_err(err, "mail_db", "Search scope query failed."))?;
        if !exists {
            return Err(error_envelope(
                "search_scope",
                "The search account or folder is unavailable. Choose an available scope and search again.",
            ));
        }
    }

    let (date_from_iso, date_before_iso) =
        parse_date_bounds(req.date_from.as_deref(), req.date_through.as_deref())?;

    let sort = req
        .sort_by
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|field| match field {
            "sender" => SortField::Sender,
            "recipient" => SortField::Recipient,
            "subject" => SortField::Subject,
            _ => SortField::Date,
        });
    let options = Search {
        query: &req.query,
        tokens: req.tokens.as_deref(),
        account: req.account_id.as_deref(),
        account_required: req.account_required,
        folder: req.folder_id.as_deref(),
        date_from: date_from_iso.as_deref(),
        date_before: date_before_iso.as_deref(),
        filter_to_me: req.filter_to_me,
        sort,
        ascending: req.sort_direction.as_deref() == Some("asc"),
        include_draft_to: req.include_draft_to,
        timeline: req.timeline,
        limit: req.limit,
    };
    let select_cols = SummaryColumns::detect(db).select_exprs();
    let tx = db
        .unchecked_transaction()
        .map_err(|err| map_db_err(err, "mail_db", "Search snapshot failed."))?;
    let count = |sql: &str, bindings: &[morrow_sqlite_fts::Value]| {
        tx.query_row(sql, params_from_iter(bindings), |row| {
            row.get::<_, i64>(0).map(|n| n as u64)
        })
    };
    let Some(planned) = build_query(&options, count)
        .map_err(|err| map_db_err(err, "search_index", "Search index query failed."))?
    else {
        return Ok(json!([]));
    };
    let ids = {
        let mut id_stmt = tx
            .prepare_cached(&planned.sql)
            .map_err(|err| map_db_err(err, "search_index", "Search query failed."))?;
        let collected = id_stmt
            .query_map(params_from_iter(&planned.bindings), |row| {
                row.get::<_, String>(0)
            })
            .map_err(|err| map_db_err(err, "search_index", "Search query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| map_db_err(err, "search_index", "Search query failed."))?;
        collected
    };
    if ids.is_empty() {
        return Ok(json!([]));
    }

    let search_row_sql =
        format!("SELECT {select_cols} FROM main.messages WHERE id COLLATE BINARY = ?1");
    let rows = {
        let mut row_stmt = tx
            .prepare_cached(&search_row_sql)
            .map_err(|err| map_db_err(err, "mail_db", "Search projection failed."))?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            match row_stmt.query_row([&id], map_summary_row) {
                Ok(item) => out.push(item),
                Err(err) if recipient_index::is_interrupted(&err) => {
                    return Err(map_db_err(err, "mail_db", "Search projection failed."));
                }
                Err(_) => {}
            }
        }
        out
    };
    drop(tx);
    Ok(json!(rows))
}

pub fn handle_open_email(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
    allow_thread: bool,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_open_email_with_db(&db, payload, allow_thread)
}

pub(crate) fn handle_open_email_with_db(
    db: &Connection,
    payload: &Value,
    allow_thread: bool,
) -> Result<Value, Value> {
    let email_id = payload["emailId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("email-gone", "That message is no longer in the mailbox."))?;
    let account_id = payload["accountId"].as_str().filter(|s| !s.is_empty());
    let mut email = read_full_email(db, account_id, email_id)?.ok_or_else(|| {
        error_envelope("email-gone", "That message is no longer in this mailbox.")
    })?;
    if payload["cacheOnly"] == true
        && email["bodyComplete"] == false
        && email["bodyWarning"].as_str().unwrap_or_default().is_empty()
    {
        email["bodyWarning"] =
            json!("Only downloaded content is shown. Use Retry download for the complete message.");
    }
    let mut members = Vec::new();
    if allow_thread && payload["includeThread"] != false {
        if let Some(thread_id) = email["threadId"].as_str().filter(|s| !s.is_empty()) {
            let acct = email["accountId"].as_str().unwrap_or_default();
            members = read_thread(db, acct, thread_id)?;
        }
    }
    Ok(json!({
        "email": email,
        "isThread": allow_thread && members.len() > 1,
        "threadMessages": members,
    }))
}

pub fn handle_read_cached_body(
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
    let db = open_mail_db(effects, directory)?;
    handle_read_cached_body_with_db(&db, payload)
}

pub(crate) fn handle_read_cached_body_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    if payload.get("contextOwners").is_some() {
        return Err(error_envelope(
            "invalid_context",
            "This reviewed message action is invalid. Close it and review the messages again.",
        ));
    }
    let account_id = payload["accountId"].as_str().filter(|s| !s.is_empty());
    let email_id = payload["emailId"].as_str().filter(|s| !s.is_empty());
    let (Some(account_id), Some(email_id)) = (account_id, email_id) else {
        return Err(error_envelope(
            "email-gone",
            "That message is no longer in this mailbox.",
        ));
    };
    let Some(email) = read_full_email(db, Some(account_id), email_id)? else {
        return Err(error_envelope(
            "email-gone",
            "That message is no longer in this mailbox.",
        ));
    };
    if payload["bodyEpoch"].as_i64() != Some(0) {
        return Err(error_envelope(
            "message_changed",
            "The mailbox connection changed. Reopen the message.",
        ));
    }
    Ok(json!({ "email": email }))
}

pub fn handle_list_thread_messages(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let account_id = payload["accountId"].as_str().unwrap_or_default();
    let thread_id = payload["threadId"].as_str().unwrap_or_default();
    if account_id.is_empty() || thread_id.is_empty() {
        return Ok(json!([]));
    }
    let db = open_mail_db(effects, directory)?;
    handle_list_thread_messages_with_db(&db, payload)
}

pub(crate) fn handle_list_thread_messages_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let account_id = payload["accountId"].as_str().unwrap_or_default();
    let thread_id = payload["threadId"].as_str().unwrap_or_default();
    if account_id.is_empty() || thread_id.is_empty() {
        return Ok(json!([]));
    }
    let members = read_thread(db, account_id, thread_id)?;
    Ok(json!(members))
}

pub fn handle_search_sender(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_search_sender_with_db(&db, payload)
}

pub(crate) fn handle_search_sender_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let address = payload["address"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error_envelope("invalid_sender", "Choose a sender address."))?
        .to_lowercase();
    let select_cols = SummaryColumns::detect(db).select_exprs();
    let sender_sql = format!(
        "SELECT {select_cols}
         FROM main.messages
         WHERE lower(COALESCE(NULLIF(from_address, ''), from_addr, '')) LIKE ?1
         ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC
         LIMIT 50"
    );
    let mut stmt = db
        .prepare_cached(&sender_sql)
        .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
    let pattern = format!("%{address}%");
    let rows = stmt
        .query_map([pattern], map_summary_row)
        .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| map_db_err(err, "mail_db", "Sender history query failed."))?;
    Ok(json!({ "rows": rows, "accounts": [], "resume": Value::Null }))
}

pub fn handle_suggest_recipients(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    let db = open_mail_db(effects, directory)?;
    handle_suggest_recipients_with_db(&db, payload)
}

pub(crate) fn handle_suggest_recipients_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let mut index = RecipientIndex::default();
    let dv = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .unwrap_or(0);
    handle_suggest_recipients_with_index(db, None, dv, &mut index, payload)
}

pub(crate) fn handle_suggest_recipients_with_index(
    db: &Connection,
    db_identity: Option<DbIdentity>,
    data_version: i64,
    index: &mut RecipientIndex,
    payload: &Value,
) -> Result<Value, Value> {
    index
        .sync(db, db_identity, data_version)
        .map_err(|err| map_db_err(err, "mail_db", "Recipient suggestion query failed."))?;
    let raw_query = payload["query"].as_str().unwrap_or_default();
    let suggestions = index.query(raw_query);
    Ok(json!({ "suggestions": suggestions }))
}

pub fn handle_list_snoozed(
    effects: &dyn PlatformEffects,
    directory: &Path,
    payload: &Value,
) -> Result<Value, Value> {
    if payload["accountId"].as_str().is_none_or(str::is_empty) {
        return Ok(json!({ "records": [] }));
    }
    let db = open_mail_db(effects, directory)?;
    handle_list_snoozed_with_db(&db, payload)
}

pub(crate) fn handle_list_snoozed_with_db(
    db: &Connection,
    payload: &Value,
) -> Result<Value, Value> {
    let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(json!({ "records": [] }));
    };
    let has_snooze: bool = db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('snooze') WHERE schema = 'main' AND type = 'table')",
        )
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?
        .query_row([], |row| row.get(0))
        .unwrap_or(false);
    if !has_snooze {
        return Ok(json!({ "records": [] }));
    }
    let mut stmt = db
        .prepare_cached(
            "SELECT thread_id, until_iso FROM main.snooze
             WHERE account_id COLLATE BINARY = ?1
               AND until_iso COLLATE BINARY > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             ORDER BY until_iso COLLATE BINARY ASC",
        )
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?;
    let records = stmt
        .query_map([account_id], |row| {
            Ok(json!({
                "threadId": row.get::<_, String>(0)?,
                "accountId": account_id,
                "state": "snoozed",
                "snoozedUntil": row.get::<_, String>(1)?,
            }))
        })
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?;
    Ok(json!({ "records": records }))
}
