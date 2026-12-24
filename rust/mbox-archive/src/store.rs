use crate::{
    export,
    mime::{new_uuid, sha256_hex, ParsedArchive},
};
use rusqlite::{
    functions::FunctionFlags, params, Connection, ErrorCode, OptionalExtension, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const ACCOUNT_ID: &str = "__morrow_local__";
pub(crate) const ARCHIVE_ID: &str = "local-folder:archive";
pub(crate) const TRASH_ID: &str = "local-folder:trash";

#[derive(Clone, Debug)]
pub(crate) struct StoreError {
    pub code: &'static str,
    pub message: String,
}

impl StoreError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(sqlite_err, _) = &err {
            if sqlite_err.code == ErrorCode::ConstraintViolation && sqlite_err.extended_code == 2067
            {
                return Self::new(
                    "local_archive",
                    "A local folder with that name already exists here.",
                );
            }
        }
        Self::new("local_archive", err.to_string())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ImportSnapshot {
    pub sha: String,
    pub stamp: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ImportFileRecord {
    pub source: String,
    pub name: String,
    pub size: u64,
    #[serde(rename = "sourceStamp")]
    pub source_stamp: String,
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<ImportSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ImportErrorRecord {
    pub file: String,
    pub start: u64,
    pub end: u64,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ImportJobRecord {
    pub id: String,
    pub status: String,
    pub format: String,
    pub destination: Option<String>,
    pub variant: Option<String>,
    pub files: Vec<ImportFileRecord>,
    pub imported: u64,
    pub skipped: u64,
    pub failed: u64,
    pub expunged: u64,
    pub detail: String,
    pub errors: Vec<ImportErrorRecord>,
}

#[derive(Clone, Debug)]
pub(crate) struct TransferReceipt {
    pub message_id: String,
    pub status: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub(crate) struct OriginalMeta {
    pub from: String,
    pub subject: String,
    pub date: Option<String>,
    pub folder_id: String,
    pub size: usize,
    pub raw_sha: String,
}

pub(crate) struct LocalStore {
    conn: Connection,
}

struct VerifiedMessageRow {
    info: String,
    info_sha: String,
    body: String,
    body_sha: String,
    raw: Vec<u8>,
    raw_sha: String,
    raw_size: i64,
}

pub(crate) fn ensure_safe_path_shape(path: &Path) -> Result<(), StoreError> {
    if !path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(StoreError::new(
            "local_archive",
            "Refusing a non-absolute or relative archive path.",
        ));
    }
    Ok(())
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & 0x0400) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub(crate) fn check_dir_no_symlink(dir: &Path) -> Result<(), StoreError> {
    ensure_safe_path_shape(dir)?;
    let meta = fs::symlink_metadata(dir)
        .map_err(|_| StoreError::new("local_archive", "Archive directory is unavailable."))?;
    if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_dir() {
        return Err(StoreError::new(
            "local_archive",
            "Refusing a symbolic link directory.",
        ));
    }
    Ok(())
}

pub(crate) fn apply_o_nofollow(opts: &mut fs::OpenOptions) {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0104); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o100000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let _ = opts;
}

pub(crate) fn check_regular_single_link(meta: &fs::Metadata) -> Result<(), StoreError> {
    if meta.file_type().is_symlink() || is_reparse_point(meta) || !meta.is_file() {
        return Err(StoreError::new(
            "local_archive",
            "The local archive path is not a regular file.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(StoreError::new(
                "local_archive",
                "Refusing a hard-linked local archive file.",
            ));
        }
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn strip_windows_verbatim_str(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(raw)
    }
}

pub(crate) fn canonical_dir_for_sqlite(dir: &Path) -> Result<PathBuf, StoreError> {
    let canon =
        fs::canonicalize(dir).map_err(|e| StoreError::new("local_archive", e.to_string()))?;
    #[cfg(windows)]
    let clean = if let Some(raw) = canon.to_str() {
        strip_windows_verbatim_str(raw)
    } else {
        canon
    };
    #[cfg(not(windows))]
    let clean = canon;
    let meta = fs::symlink_metadata(&clean)
        .map_err(|_| StoreError::new("local_archive", "Archive directory is unavailable."))?;
    if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_dir() {
        return Err(StoreError::new(
            "local_archive",
            "Refusing a symbolic link directory.",
        ));
    }
    Ok(clean)
}

pub(crate) fn open_existing_regular_nofollow(
    path: &Path,
) -> Result<(fs::File, fs::Metadata), StoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::new("local_archive", "Invalid archive path."))?;
    check_dir_no_symlink(parent)?;
    let lmeta = fs::symlink_metadata(path)
        .map_err(|_| StoreError::new("local_archive", "Archive file is unavailable."))?;
    check_regular_single_link(&lmeta)?;

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    apply_o_nofollow(&mut opts);
    let file = opts.open(path).map_err(|_| {
        StoreError::new("local_archive", "Archive file could not be opened safely.")
    })?;
    let fmeta = file
        .metadata()
        .map_err(|_| StoreError::new("local_archive", "Archive file metadata unavailable."))?;
    check_regular_single_link(&fmeta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return Err(StoreError::new(
                "local_archive",
                "The archive path changed while opening.",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if fmeta.creation_time() != lmeta.creation_time() || fmeta.len() != lmeta.len() {
            return Err(StoreError::new(
                "local_archive",
                "The archive path changed while opening.",
            ));
        }
    }
    Ok((file, fmeta))
}

fn ensure_delete_journal_mode(conn: &Connection, wal_path: &Path) -> Result<(), StoreError> {
    let current_mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if !current_mode.eq_ignore_ascii_case("delete") {
        conn.pragma_update(None, "journal_mode", "DELETE")?;
        let settled_mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if !settled_mode.eq_ignore_ascii_case("delete") {
            return Err(StoreError::new(
                "local_archive",
                "Could not switch the local archive out of WAL journal mode.",
            ));
        }
    }
    match fs::symlink_metadata(wal_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(StoreError::new(
            "local_archive",
            "Local archive WAL sidecar is still present after settling journal mode.",
        )),
        Err(err) => Err(StoreError::new("local_archive", err.to_string())),
    }
}

pub(crate) fn check_sqlite_sidecars(dir: &Path, filename: &str) -> Result<(), StoreError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = dir.join(format!("{filename}{suffix}"));
        match fs::symlink_metadata(&sidecar) {
            Ok(meta) => check_regular_single_link(&meta)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(StoreError::new("local_archive", err.to_string())),
        }
    }
    Ok(())
}

impl LocalStore {
    pub fn open_readonly(profile_dir: &Path) -> Result<Option<Self>, StoreError> {
        ensure_safe_path_shape(profile_dir)?;
        match fs::symlink_metadata(profile_dir) {
            Ok(meta) if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_dir() => {
                return Err(StoreError::new(
                    "local_archive",
                    "The local archive directory cannot be a symbolic link.",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(StoreError::new("local_archive", err.to_string())),
        }
        check_dir_no_symlink(profile_dir)?;
        let safe_dir = canonical_dir_for_sqlite(profile_dir)?;
        let db_path = safe_dir.join("local-folders.sqlite");
        check_sqlite_sidecars(&safe_dir, "local-folders.sqlite")?;
        match fs::symlink_metadata(&db_path) {
            Ok(meta) => {
                check_regular_single_link(&meta)?;
                if meta.len() == 0 {
                    return Err(StoreError::new(
                        "local_archive",
                        "The local archive file is incomplete. Its file was retained; restore a backup before continuing.",
                    ));
                }
                let _ = open_existing_regular_nofollow(&db_path)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(StoreError::new("local_archive", err.to_string())),
        }

        let conn = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        conn.pragma_update(None, "trusted_schema", "OFF")?;
        register_functions(&conn)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 1 {
            return Err(StoreError::new(
                "local_archive",
                "This local archive needs a newer version of Morrow Mail. Its files were retained.",
            ));
        }
        if version != 1 {
            return Err(StoreError::new(
                "local_archive",
                "This local archive format could not be recognized. Its files were retained; restore a backup before continuing.",
            ));
        }
        let table_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('folders','messages','attachments','transfers')",
            [],
            |row| row.get(0),
        )?;
        if table_count != 4 {
            return Err(StoreError::new(
                "local_archive",
                "The local archive schema is incomplete. Its files were retained; restore a backup before continuing.",
            ));
        }
        Ok(Some(Self { conn }))
    }

    pub fn open(profile_dir: &Path) -> Result<Self, StoreError> {
        ensure_safe_path_shape(profile_dir)?;
        match fs::symlink_metadata(profile_dir) {
            Ok(meta) if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_dir() => {
                return Err(StoreError::new(
                    "local_archive",
                    "The local archive directory cannot be a symbolic link.",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = profile_dir.parent() {
                    if fs::symlink_metadata(parent).is_ok() {
                        check_dir_no_symlink(parent)?;
                    }
                }
                fs::create_dir_all(profile_dir)
                    .map_err(|e| StoreError::new("local_archive", e.to_string()))?;
            }
            Err(err) => return Err(StoreError::new("local_archive", err.to_string())),
        }
        check_dir_no_symlink(profile_dir)?;
        let safe_dir = canonical_dir_for_sqlite(profile_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&safe_dir, fs::Permissions::from_mode(0o700));
        }

        let db_path = safe_dir.join("local-folders.sqlite");
        check_sqlite_sidecars(&safe_dir, "local-folders.sqlite")?;
        let existed = match fs::symlink_metadata(&db_path) {
            Ok(meta) => {
                check_regular_single_link(&meta)?;
                if meta.len() == 0 {
                    return Err(StoreError::new(
                        "local_archive",
                        "The local archive file is incomplete. Its file was retained; restore a backup before continuing.",
                    ));
                }
                let _ = open_existing_regular_nofollow(&db_path)?;
                true
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(StoreError::new("local_archive", err.to_string())),
        };

        let mut conn = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
        let post_meta = fs::symlink_metadata(&db_path)
            .map_err(|e| StoreError::new("local_archive", e.to_string()))?;
        check_regular_single_link(&post_meta)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600));
        }
        conn.pragma_update(None, "trusted_schema", "OFF")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 1 {
            return Err(StoreError::new(
                "local_archive",
                "This local archive needs a newer version of Morrow Mail. Its files were retained.",
            ));
        }
        if existed && version != 1 {
            return Err(StoreError::new(
                "local_archive",
                "This local archive format could not be recognized. Its files were retained; restore a backup before continuing.",
            ));
        }
        let mut needs_schema_init = version != 1;
        if version == 1 {
            let table_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('folders','messages','attachments','transfers')",
                [],
                |row| row.get(0),
            )?;
            if table_count != 4 {
                return Err(StoreError::new(
                    "local_archive",
                    "The local archive schema is incomplete. Its files were retained; restore a backup before continuing.",
                ));
            }
            let has_jobs_table: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='mbox_import_jobs')",
                [],
                |row| row.get(0),
            )?;
            let folder_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM folders WHERE id IN (?1, ?2)",
                params![ARCHIVE_ID, TRASH_ID],
                |row| row.get(0),
            )?;
            needs_schema_init = !has_jobs_table || folder_count < 2;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let wal_path = safe_dir.join("local-folders.sqlite-wal");
        ensure_delete_journal_mode(&conn, &wal_path)?;
        conn.pragma_update(None, "synchronous", "EXTRA")?;
        conn.pragma_update(None, "fullfsync", "ON")?;
        register_functions(&conn)?;

        if needs_schema_init {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS folders (
                  id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT REFERENCES folders(id), system INTEGER NOT NULL DEFAULT 0
                );
                CREATE UNIQUE INDEX IF NOT EXISTS local_folder_names ON folders(COALESCE(parent_id,''), name COLLATE NOCASE);
                CREATE TABLE IF NOT EXISTS messages (
                  id TEXT PRIMARY KEY, folder_id TEXT NOT NULL REFERENCES folders(id), info TEXT NOT NULL, info_sha TEXT NOT NULL,
                  body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL, raw_size INTEGER NOT NULL,
                  unread INTEGER NOT NULL, starred INTEGER NOT NULL, sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS local_message_folder ON messages(folder_id, sort_ts DESC, id);
                CREATE TABLE IF NOT EXISTS attachments (
                  message_id TEXT NOT NULL REFERENCES messages(id), id TEXT NOT NULL, data BLOB NOT NULL, sha TEXT NOT NULL,
                  PRIMARY KEY(message_id,id)
                );
                CREATE TABLE IF NOT EXISTS transfers (
                  source_key TEXT NOT NULL, destination TEXT NOT NULL, message_id TEXT NOT NULL REFERENCES messages(id),
                  status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', PRIMARY KEY(source_key,destination)
                );
                CREATE TABLE IF NOT EXISTS mbox_import_jobs (
                  id TEXT PRIMARY KEY, state TEXT NOT NULL, sha TEXT NOT NULL, updated_at INTEGER NOT NULL
                );",
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO folders(id,name,system) VALUES(?1,?2,1)",
                params![ARCHIVE_ID, "Archive"],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO folders(id,name,system) VALUES(?1,?2,1)",
                params![TRASH_ID, "Trash"],
            )?;
            tx.pragma_update(None, "user_version", 1i64)?;
            tx.commit()?;

            sync_dir(&safe_dir);
        }
        Ok(Self { conn })
    }

    pub fn ensure_folder(
        &self,
        id: &str,
    ) -> Result<(String, String, Option<String>, bool), StoreError> {
        self.conn
            .query_row(
                "SELECT id, name, parent_id, system FROM folders WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, i64>(3)? != 0,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::new(
                    "local_archive",
                    "That local folder is no longer available. Choose a folder again.",
                )
            })
    }

    pub fn account(&self) -> Result<Value, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.name, f.parent_id, f.system, COUNT(m.id) AS total, COALESCE(SUM(m.unread), 0) AS unread
             FROM folders f
             LEFT JOIN messages m ON m.folder_id = f.id
             GROUP BY f.id
             ORDER BY f.system DESC, f.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let parent_id: Option<String> = row.get(2)?;
            let system = row.get::<_, i64>(3)? != 0;
            let total: i64 = row.get(4)?;
            let unread: i64 = row.get(5)?;
            let well_known = if id == TRASH_ID {
                Value::String("deleteditems".into())
            } else if id == ARCHIVE_ID {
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
        })?;
        let mut folders = Vec::new();
        for item in rows {
            folders.push(item?);
        }
        Ok(json!({
            "id": ACCOUNT_ID,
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
                "primary": folders,
                "more": [],
            },
        }))
    }

    pub fn manage_folder(
        &mut self,
        action: &str,
        folder_id: Option<&str>,
        parent_id: Option<&str>,
        name: Option<&str>,
    ) -> Result<Value, StoreError> {
        let trimmed = name.unwrap_or("").trim();
        if action != "delete" {
            let char_count = trimmed.chars().count();
            if char_count == 0
                || char_count > 200
                || trimmed.chars().any(|c| {
                    c.is_control()
                        || matches!(
                            c,
                            '/' | '\\'
                                | '\u{061c}'
                                | '\u{200e}'..='\u{200f}'
                                | '\u{202a}'..='\u{202e}'
                                | '\u{2066}'..='\u{2069}'
                                | '\u{feff}'
                        )
                })
            {
                return Err(StoreError::new(
                    "local_archive",
                    "Use a folder name of 1–200 characters without slashes or control characters.",
                ));
            }
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        match action {
            "create" => {
                if let Some(pid) = parent_id.filter(|s| !s.is_empty()) {
                    let exists: Option<i64> = tx
                        .query_row("SELECT 1 FROM folders WHERE id = ?1", params![pid], |r| {
                            r.get(0)
                        })
                        .optional()?;
                    if exists.is_none() {
                        return Err(StoreError::new(
                            "local_archive",
                            "That local folder is no longer available. Choose a folder again.",
                        ));
                    }
                }
                let id = format!("local-folder:{}", new_uuid());
                tx.execute(
                    "INSERT INTO folders(id, name, parent_id) VALUES(?1, ?2, ?3)",
                    params![id, trimmed, parent_id.filter(|s| !s.is_empty())],
                )?;
                tx.commit()?;
                Ok(json!({ "id": id }))
            }
            "rename" | "delete" => {
                let target_id = folder_id.filter(|s| !s.is_empty()).ok_or_else(|| {
                    StoreError::new(
                        "local_archive",
                        "That local folder is no longer available. Choose a folder again.",
                    )
                })?;
                let system: Option<i64> = tx
                    .query_row(
                        "SELECT system FROM folders WHERE id = ?1",
                        params![target_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(system) = system else {
                    return Err(StoreError::new(
                        "local_archive",
                        "That local folder is no longer available. Choose a folder again.",
                    ));
                };
                if system != 0 {
                    return Err(StoreError::new(
                        "local_archive",
                        "Archive and Trash are permanent local folders.",
                    ));
                }
                if action == "rename" {
                    tx.execute(
                        "UPDATE folders SET name = ?1 WHERE id = ?2",
                        params![trimmed, target_id],
                    )?;
                } else {
                    let has_msg: Option<i64> = tx
                        .query_row(
                            "SELECT 1 FROM messages WHERE folder_id = ?1 LIMIT 1",
                            params![target_id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let has_sub: Option<i64> = tx
                        .query_row(
                            "SELECT 1 FROM folders WHERE parent_id = ?1 LIMIT 1",
                            params![target_id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if has_msg.is_some() || has_sub.is_some() {
                        return Err(StoreError::new(
                            "local_archive",
                            "Move all messages and subfolders out before deleting this local folder.",
                        ));
                    }
                    tx.execute("DELETE FROM folders WHERE id = ?1", params![target_id])?;
                }
                tx.commit()?;
                Ok(json!({ "id": target_id }))
            }
            _ => Err(StoreError::new(
                "local_archive",
                "Choose create, rename or delete.",
            )),
        }
    }

    pub fn message_projection(&self, id: &str, full: bool) -> Result<Value, StoreError> {
        let row: Option<(String, String, i64, i64, Option<String>)> = if full {
            self.conn
                .query_row(
                    "SELECT folder_id, info, unread, starred, body FROM messages WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            Some(row.get(4)?),
                        ))
                    },
                )
                .optional()?
        } else {
            self.conn
                .query_row(
                    "SELECT folder_id, info, unread, starred FROM messages WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, None)),
                )
                .optional()?
        };
        let Some((folder_id, info_json, unread, starred, body_json)) = row else {
            return Err(StoreError::new(
                "local_archive",
                "That local message is no longer available.",
            ));
        };
        let mut obj: serde_json::Map<String, Value> =
            serde_json::from_str(&info_json).map_err(|_| {
                StoreError::new(
                    "local_archive",
                    "Local message metadata verification failed.",
                )
            })?;
        if let Some(body_str) = body_json {
            let body_obj: serde_json::Map<String, Value> = serde_json::from_str(&body_str)
                .map_err(|_| StoreError::new("local_archive", "Local copy verification failed."))?;
            for (k, v) in body_obj {
                obj.insert(k, v);
            }
            obj.insert("encodingWarning".into(), Value::String(String::new()));
        }
        obj.insert("id".into(), Value::String(id.to_owned()));
        obj.insert("accountId".into(), Value::String(ACCOUNT_ID.to_owned()));
        obj.insert("folderId".into(), Value::String(folder_id.clone()));
        obj.insert("folders".into(), json!([folder_id]));
        obj.insert("threadId".into(), Value::String(id.to_owned()));
        obj.insert("conversationId".into(), Value::String(id.to_owned()));
        obj.insert("unread".into(), Value::Bool(unread != 0));
        obj.insert("isRead".into(), Value::Bool(unread == 0));
        obj.insert("isStarred".into(), Value::Bool(starred != 0));
        obj.insert("bodyEpoch".into(), json!(0));
        obj.insert("bodyVersion".into(), json!(0));
        Ok(Value::Object(obj))
    }

    pub fn verify(&self, id: &str) -> Result<Value, StoreError> {
        let row: Option<VerifiedMessageRow> = self
            .conn
            .query_row(
                "SELECT info, info_sha, body, body_sha, raw, raw_sha, raw_size FROM messages WHERE id = ?1",
                params![id],
                |row| {
                    Ok(VerifiedMessageRow {
                        info: row.get(0)?,
                        info_sha: row.get(1)?,
                        body: row.get(2)?,
                        body_sha: row.get(3)?,
                        raw: row.get(4)?,
                        raw_sha: row.get(5)?,
                        raw_size: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Err(StoreError::new(
                "local_archive",
                "Local copy verification failed. Its stored bytes were retained. Check storage and restore a known-good backup before continuing.",
            ));
        };
        if row.raw.len() as i64 != row.raw_size
            || sha256_hex(&row.raw) != row.raw_sha
            || sha256_hex(row.info.as_bytes()) != row.info_sha
            || sha256_hex(row.body.as_bytes()) != row.body_sha
        {
            return Err(StoreError::new(
                "local_archive",
                "Local copy verification failed. Its stored bytes were retained. Check storage and restore a known-good backup before continuing.",
            ));
        }

        let info_val: Value = serde_json::from_str(&row.info).map_err(|_| {
            StoreError::new(
                "local_archive",
                "Local message metadata verification failed.",
            )
        })?;
        let expected = info_val["attachments"].as_array().ok_or_else(|| {
            StoreError::new("local_archive", "Local attachment verification failed. Its stored bytes were retained for recovery.")
        })?;
        let mut stmt = self
            .conn
            .prepare("SELECT id, data, sha FROM attachments WHERE message_id = ?1")?;
        let parts = stmt.query_map(params![id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut count = 0usize;
        for part in parts {
            let (att_id, data, sha) = part?;
            count += 1;
            let matches_meta = expected.iter().any(|item| {
                item["id"].as_str() == Some(&att_id)
                    && item["size"].as_u64() == Some(data.len() as u64)
            });
            if sha256_hex(&data) != sha || !matches_meta {
                return Err(StoreError::new(
                    "local_archive",
                    "Local attachment verification failed. Its stored bytes were retained for recovery.",
                ));
            }
        }
        if count != expected.len() {
            return Err(StoreError::new(
                "local_archive",
                "Local attachment verification failed. Its stored bytes were retained for recovery.",
            ));
        }
        self.message_projection(id, true)
    }

    pub fn raw(&self, id: &str) -> Result<Vec<u8>, StoreError> {
        let row: Option<(Vec<u8>, String, i64)> = self
            .conn
            .query_row(
                "SELECT raw, raw_sha, raw_size FROM messages WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((raw, raw_sha, raw_size)) = row else {
            return Err(StoreError::new(
                "local_archive",
                "That local message is no longer available.",
            ));
        };
        if raw.len() as i64 != raw_size || sha256_hex(&raw) != raw_sha {
            return Err(StoreError::new(
                "local_archive",
                "Original MIME verification failed. Its bytes were retained for recovery.",
            ));
        }
        Ok(raw)
    }

    pub fn original_metadata(&self, id: &str) -> Result<Option<OriginalMeta>, StoreError> {
        let row: Option<(String, String, String, i64, String)> = self
            .conn
            .query_row(
                "SELECT folder_id, info, info_sha, raw_size, raw_sha FROM messages WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((folder_id, info_json, info_sha, raw_size, raw_sha)) = row else {
            return Ok(None);
        };
        if sha256_hex(info_json.as_bytes()) != info_sha {
            return Err(StoreError::new(
                "local_archive",
                "Local message metadata verification failed.",
            ));
        }
        let info: Value = serde_json::from_str(&info_json).map_err(|_| {
            StoreError::new(
                "local_archive",
                "Local message metadata verification failed.",
            )
        })?;
        let size = usize::try_from(raw_size).map_err(|_| {
            StoreError::new(
                "local_archive",
                "Local message metadata verification failed.",
            )
        })?;
        Ok(Some(OriginalMeta {
            from: info["from"].as_str().unwrap_or("").to_owned(),
            subject: info["subject"].as_str().unwrap_or("").to_owned(),
            date: info["date"].as_str().map(str::to_owned),
            folder_id,
            size,
            raw_sha,
        }))
    }

    pub fn export_original_for(&self, id: &str) -> Result<Option<export::Original>, StoreError> {
        Ok(self.original_metadata(id)?.map(|m| export::Original {
            folder_id: m.folder_id,
            from: m.from,
            subject: m.subject,
            date: m.date,
            size: u64::try_from(m.size).unwrap_or(0),
            raw_sha: m.raw_sha,
        }))
    }

    pub fn verify_in_folder(&self, id: &str, expected_folder: &str) -> Result<(), StoreError> {
        self.verify(id)?;
        let actual_folder: Option<String> = self
            .conn
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if actual_folder.as_deref() != Some(expected_folder) {
            return Err(StoreError::new(
                "local_archive",
                "Local copy destination verification failed.",
            ));
        }
        Ok(())
    }

    pub fn receipt(
        &self,
        source_key: &str,
        destination: &str,
    ) -> Result<Option<TransferReceipt>, StoreError> {
        self.conn
            .query_row(
                "SELECT t.message_id, t.status, t.detail
                 FROM transfers t
                 JOIN messages m ON m.id = t.message_id
                 WHERE t.source_key = ?1
                   AND t.destination = ?2
                   AND m.folder_id = t.destination",
                params![source_key, destination],
                |row| {
                    Ok(TransferReceipt {
                        message_id: row.get(0)?,
                        status: row.get(1)?,
                        detail: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn source_receipt(&self, source_key: &str) -> Result<Option<TransferReceipt>, StoreError> {
        self.conn
            .query_row(
                "SELECT t.message_id, t.status, t.detail
                 FROM transfers t
                 JOIN messages m ON m.id = t.message_id
                 WHERE t.source_key = ?1
                   AND (m.folder_id != ?2 OR t.status IN ('moved', 'remote_unknown'))
                 ORDER BY CASE t.status WHEN 'remote_unknown' THEN 0 WHEN 'moved' THEN 1 ELSE 2 END
                 LIMIT 1",
                params![source_key, TRASH_ID],
                |row| {
                    Ok(TransferReceipt {
                        message_id: row.get(0)?,
                        status: row.get(1)?,
                        detail: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn set_receipt(
        &self,
        source_key: &str,
        destination: &str,
        status: &str,
        detail: &str,
    ) -> Result<TransferReceipt, StoreError> {
        if !matches!(
            status,
            "copied" | "moved" | "remote_failed" | "remote_unknown"
        ) {
            return Err(StoreError::new("local_archive", "Invalid transfer state."));
        }
        self.conn.execute(
            "UPDATE transfers SET status = ?1, detail = ?2 WHERE source_key = ?3 AND destination = ?4",
            params![status, detail, source_key, destination],
        )?;
        self.receipt(source_key, destination)?
            .ok_or_else(|| StoreError::new("local_archive", "Transfer receipt could not be found."))
    }

    pub fn save_message(
        &mut self,
        source_key: &str,
        destination: &str,
        archive: &ParsedArchive,
        unread: bool,
        is_starred: bool,
        updated_job: Option<&ImportJobRecord>,
    ) -> Result<TransferReceipt, StoreError> {
        if let Some(job) = updated_job {
            if !is_valid_job_id(&job.id) {
                return Err(StoreError::new(
                    "local_archive",
                    "Invalid import job identifier.",
                ));
            }
        }
        self.ensure_folder(destination)?;
        if let Some(prior) = self.receipt(source_key, destination)? {
            self.verify_in_folder(&prior.message_id, destination)?;
            if let Some(job) = updated_job {
                self.job_write(job)?;
            }
            return Ok(prior);
        }

        let id = format!("local-message:{}", new_uuid());
        let info_str = serde_json::to_string(&archive.info)
            .map_err(|e| StoreError::new("local_archive", e.to_string()))?;
        let body_str = serde_json::to_string(&archive.body)
            .map_err(|e| StoreError::new("local_archive", e.to_string()))?;
        let info_sha = sha256_hex(info_str.as_bytes());
        let body_sha = sha256_hex(body_str.as_bytes());
        let raw_sha = sha256_hex(&archive.raw);
        let raw_size = i64::try_from(archive.raw.len())
            .map_err(|_| StoreError::new("local_archive", "Message size out of bounds."))?;
        let now_ms = now_unix_ms();

        {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO messages VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    id,
                    destination,
                    info_str,
                    info_sha,
                    body_str,
                    body_sha,
                    archive.raw,
                    raw_sha,
                    raw_size,
                    i64::from(unread),
                    i64::from(is_starred),
                    archive.sort_ts,
                    now_ms,
                ],
            )?;
            {
                let mut stmt = tx.prepare("INSERT INTO attachments VALUES(?1,?2,?3,?4)")?;
                for att in &archive.files {
                    stmt.execute(params![id, att.id, att.data, sha256_hex(&att.data)])?;
                }
            }
            tx.execute(
                "INSERT INTO transfers(source_key,destination,message_id,status,detail)
                 VALUES(?1,?2,?3,'copied','')
                 ON CONFLICT(source_key,destination) DO UPDATE
                 SET message_id = excluded.message_id,
                     status = CASE
                         WHEN transfers.status IN ('moved', 'remote_unknown') THEN transfers.status
                         ELSE excluded.status
                     END,
                     detail = CASE
                         WHEN transfers.status IN ('moved', 'remote_unknown') THEN transfers.detail
                         ELSE excluded.detail
                     END",
                params![source_key, destination, id],
            )?;
            if let Some(job) = updated_job {
                let state = serde_json::to_string(job)
                    .map_err(|e| StoreError::new("local_archive", e.to_string()))?;
                tx.execute(
                    "INSERT INTO mbox_import_jobs VALUES(?1,?2,?3,?4)
                     ON CONFLICT(id) DO UPDATE SET state=excluded.state, sha=excluded.sha, updated_at=excluded.updated_at",
                    params![job.id, state, sha256_hex(state.as_bytes()), now_ms],
                )?;
            }
            tx.commit()?;
        }

        self.verify_in_folder(&id, destination)?;
        self.receipt(source_key, destination)?.ok_or_else(|| {
            StoreError::new(
                "local_archive",
                "Saved message receipt could not be read back.",
            )
        })
    }

    pub fn move_or_copy_messages(
        &mut self,
        mode: &str,
        destination: &str,
        ids: &[String],
    ) -> Result<Value, StoreError> {
        self.ensure_folder(destination)?;
        for id in ids {
            self.verify(id)?;
        }
        let mut results = Vec::with_capacity(ids.len());
        if mode == "move" {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for id in ids {
                let current_folder: String = tx.query_row(
                    "SELECT folder_id FROM messages WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )?;
                if current_folder == destination {
                    continue;
                }
                tx.execute(
                    "UPDATE messages SET folder_id = ?1 WHERE id = ?2",
                    params![destination, id],
                )?;
                reconcile_moved_message_transfers(&tx, id, destination)?;
            }
            tx.commit()?;
            for id in ids {
                results.push(self.message_projection(id, true)?);
            }
        } else {
            for id in ids {
                let (info_str, body_str, raw, raw_sha, unread, starred, sort_ts): (
                    String,
                    String,
                    Vec<u8>,
                    String,
                    i64,
                    i64,
                    i64,
                ) = self.conn.query_row(
                    "SELECT info, body, raw, raw_sha, unread, starred, sort_ts FROM messages WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )?;
                let mut stmt = self
                    .conn
                    .prepare("SELECT id, data FROM attachments WHERE message_id = ?1")?;
                let files_rows = stmt.query_map(params![id], |row| {
                    Ok(crate::mime::ParsedAttachment {
                        id: row.get(0)?,
                        filename: String::new(),
                        mime_type: String::new(),
                        content_id: None,
                        is_inline_from_api: false,
                        data: row.get(1)?,
                    })
                })?;
                let mut files = Vec::new();
                for f in files_rows {
                    files.push(f?);
                }
                drop(stmt);

                let archive = ParsedArchive {
                    raw,
                    info: serde_json::from_str(&info_str).map_err(|_| {
                        StoreError::new(
                            "local_archive",
                            "Local message metadata verification failed.",
                        )
                    })?,
                    body: serde_json::from_str(&body_str).map_err(|_| {
                        StoreError::new("local_archive", "Local copy verification failed.")
                    })?,
                    files,
                    sort_ts,
                };
                let copy_key = sha256_hex(
                    format!(
                        "[{},{}]",
                        serde_json::to_string(id).unwrap_or_default(),
                        serde_json::to_string(&raw_sha).unwrap_or_default()
                    )
                    .as_bytes(),
                );
                let receipt = self.save_message(
                    &copy_key,
                    destination,
                    &archive,
                    unread != 0,
                    starred != 0,
                    None,
                )?;
                results.push(json!({
                    "message_id": receipt.message_id,
                    "status": receipt.status,
                    "detail": receipt.detail,
                }));
            }
        }
        Ok(Value::Array(results))
    }

    #[cfg(test)]
    pub(crate) fn conn_for_test(&self) -> &Connection {
        &self.conn
    }

    pub fn job_read(&self, id: &str) -> Result<ImportJobRecord, StoreError> {
        if !is_valid_job_id(id) {
            return Err(StoreError::new(
                "local_archive",
                "Invalid import job identifier.",
            ));
        }
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT state, sha FROM mbox_import_jobs WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((state, sha)) = row else {
            return Err(StoreError::new(
                "local_archive",
                "That import is no longer available.",
            ));
        };
        if sha256_hex(state.as_bytes()) != sha {
            return Err(StoreError::new(
                "local_archive",
                "Import progress verification failed. Archive and source files were retained.",
            ));
        }
        let record: ImportJobRecord = serde_json::from_str(&state)
            .map_err(|e| StoreError::new("local_archive", e.to_string()))?;
        if record.id != id || !is_valid_job_id(&record.id) {
            return Err(StoreError::new(
                "local_archive",
                "Import progress verification failed. Archive and source files were retained.",
            ));
        }
        Ok(record)
    }

    pub fn job_list(&self) -> Result<Vec<ImportJobRecord>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM mbox_import_jobs ORDER BY updated_at DESC LIMIT 100")?;
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut jobs = Vec::with_capacity(ids.len());
        for id in ids {
            jobs.push(self.job_read(&id)?);
        }
        Ok(jobs)
    }

    pub fn job_write(&self, job: &ImportJobRecord) -> Result<(), StoreError> {
        if !is_valid_job_id(&job.id) {
            return Err(StoreError::new(
                "local_archive",
                "Invalid import job identifier.",
            ));
        }
        let state = serde_json::to_string(job)
            .map_err(|e| StoreError::new("local_archive", e.to_string()))?;
        let sha = sha256_hex(state.as_bytes());
        self.conn.execute(
            "INSERT INTO mbox_import_jobs VALUES(?1,?2,?3,?4)
             ON CONFLICT(id) DO UPDATE SET state=excluded.state, sha=excluded.sha, updated_at=excluded.updated_at",
            params![job.id, state, sha, now_unix_ms()],
        )?;
        Ok(())
    }
}

fn register_functions(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.create_scalar_function(
        "morrow_list_text",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let s: Option<String> = ctx.get(0)?;
            let f: Option<String> = ctx.get(1)?;
            let sn: Option<String> = ctx.get(2)?;
            Ok(format!(
                "{}\n{}\n{}",
                s.unwrap_or_default(),
                f.unwrap_or_default(),
                sn.unwrap_or_default()
            )
            .to_lowercase())
        },
    )?;
    conn.create_scalar_function(
        "morrow_local_search_text",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v: Option<String> = ctx.get(0)?;
            Ok(v.unwrap_or_default().to_lowercase())
        },
    )?;
    Ok(())
}

fn is_remote_finalized(status: &str) -> bool {
    matches!(status, "moved" | "remote_unknown")
}

fn reconcile_moved_message_transfers(
    tx: &rusqlite::Transaction<'_>,
    message_id: &str,
    destination: &str,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare(
        "SELECT source_key, destination, status, detail FROM transfers WHERE message_id = ?1",
    )?;
    let rows = stmt
        .query_map(params![message_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    for (source_key, old_dest, status, detail) in rows {
        let remote_finalized = is_remote_finalized(&status);
        if destination == TRASH_ID {
            if !remote_finalized {
                tx.execute(
                    "DELETE FROM transfers WHERE source_key = ?1 AND destination = ?2",
                    params![source_key, old_dest],
                )?;
            }
            continue;
        }
        if old_dest == destination {
            continue;
        }
        let existing_live: Option<String> = tx
            .query_row(
                "SELECT t.status
                 FROM transfers t
                 JOIN messages m ON m.id = t.message_id
                 WHERE t.source_key = ?1
                   AND t.destination = ?2
                   AND m.folder_id = t.destination",
                params![source_key, destination],
                |row| row.get(0),
            )
            .optional()?;
        match existing_live {
            None => {
                // Preserve an existing trashed finalized receipt when moving a non-finalized local copy into destination.
                let existing_dest: Option<(String, String)> = tx
                    .query_row(
                        "SELECT status, detail FROM transfers WHERE source_key = ?1 AND destination = ?2",
                        params![source_key, destination],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                tx.execute(
                    "DELETE FROM transfers WHERE source_key = ?1 AND destination = ?2",
                    params![source_key, destination],
                )?;
                if let Some((dest_status, dest_detail)) = existing_dest
                    .filter(|(s, _)| !remote_finalized && is_remote_finalized(s))
                {
                    tx.execute(
                        "UPDATE transfers SET destination = ?1, status = ?2, detail = ?3 WHERE source_key = ?4 AND destination = ?5",
                        params![destination, dest_status, dest_detail, source_key, old_dest],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE transfers SET destination = ?1 WHERE source_key = ?2 AND destination = ?3",
                        params![destination, source_key, old_dest],
                    )?;
                }
            }
            Some(existing_status) => {
                if remote_finalized && !is_remote_finalized(&existing_status) {
                    tx.execute(
                        "UPDATE transfers SET status = ?1, detail = ?2 WHERE source_key = ?3 AND destination = ?4",
                        params![status, detail, source_key, destination],
                    )?;
                }
                tx.execute(
                    "DELETE FROM transfers WHERE source_key = ?1 AND destination = ?2",
                    params![source_key, old_dest],
                )?;
            }
        }
    }
    Ok(())
}

pub(crate) fn now_unix_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
    )
    .unwrap_or(0)
}

pub(crate) fn is_valid_job_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() || b.is_ascii_uppercase() {
            return false;
        }
    }
    true
}

pub(crate) fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        apply_o_nofollow(&mut opts);
        if let Ok(file) = opts.open(dir) {
            if file
                .metadata()
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                let _ = file.sync_all();
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "morrow-w21-store-{}-{}-{}",
                label,
                std::process::id(),
                new_uuid()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dummy_job(id: &str) -> ImportJobRecord {
        ImportJobRecord {
            id: id.to_owned(),
            status: "queued".to_owned(),
            format: "mbox".to_owned(),
            destination: Some(ARCHIVE_ID.to_owned()),
            variant: None,
            files: Vec::new(),
            imported: 0,
            skipped: 0,
            failed: 0,
            expunged: 0,
            detail: String::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn w21_manage_folder_rejects_bidi_del_and_c1_controls() {
        let tmp = TempDirGuard::new("bidi");
        let mut store = LocalStore::open(&tmp.0).unwrap();
        for bad in [
            "bad\x7fname",
            "bad\u{0085}name",
            "bad\u{202e}name",
            "bad\u{2066}name",
            "bad\u{feff}name",
            "bad\u{061c}name",
        ] {
            assert!(
                store
                    .manage_folder("create", None, None, Some(bad))
                    .is_err(),
                "expected rejection for {bad:?}"
            );
        }
        assert!(store
            .manage_folder("create", None, None, Some("專案 2026"))
            .is_ok());
    }

    #[test]
    fn w21_job_write_and_save_message_reject_invalid_job_id() {
        let tmp = TempDirGuard::new("jobid");
        let mut store = LocalStore::open(&tmp.0).unwrap();
        let bad_job = dummy_job("NOT-A-VALID-UUID");
        assert!(store.job_write(&bad_job).is_err());

        let archive = ParsedArchive {
            raw: b"Subject: test\r\n\r\nhi\r\n".to_vec(),
            info: json!({ "subject": "test", "attachments": [] }),
            body: json!({ "text": "hi" }),
            files: Vec::new(),
            sort_ts: 1,
        };
        assert!(store
            .save_message("src:1", ARCHIVE_ID, &archive, false, false, Some(&bad_job))
            .is_err());
        assert_eq!(store.job_list().unwrap().len(), 0);
    }

    #[test]
    fn w21_open_rejects_unsettled_wal_mode_and_residual_wal_sidecar() {
        let tmp = TempDirGuard::new("wal");
        let store = LocalStore::open(&tmp.0).unwrap();
        drop(store);

        let db_path = tmp.0.join("local-folders.sqlite");
        let reader = Connection::open(&db_path).unwrap();
        reader.pragma_update(None, "journal_mode", "WAL").unwrap();
        reader.execute_batch("BEGIN; SELECT COUNT(*) FROM folders;").unwrap();

        // While reader holds an active WAL snapshot, switching to DELETE cannot settle.
        assert!(LocalStore::open(&tmp.0).is_err());

        reader.execute_batch("COMMIT;").unwrap();
        drop(reader);

        // Once reader releases, open settles journal_mode back to DELETE.
        let store = LocalStore::open(&tmp.0).unwrap();
        let mode: String = store
            .conn_for_test()
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("delete"));
        drop(store);

        // Residual -wal sidecar file present during journal_mode settlement must be rejected.
        let wal_path = tmp.0.join("local-folders.sqlite-wal");
        let store = LocalStore::open(&tmp.0).unwrap();
        fs::write(&wal_path, b"residual wal sidecar").unwrap();
        assert!(ensure_delete_journal_mode(store.conn_for_test(), &wal_path).is_err());
        let _ = fs::remove_file(&wal_path);
        assert!(ensure_delete_journal_mode(store.conn_for_test(), &wal_path).is_ok());
    }

    #[test]
    fn w21_strip_windows_verbatim_and_nofollow_guards() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\profile"),
            PathBuf::from(r"\\server\share\profile")
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Archive\profile"),
            PathBuf::from(r"C:\Archive\profile")
        );
        assert_eq!(
            strip_windows_verbatim_str(r"C:\Archive\profile"),
            PathBuf::from(r"C:\Archive\profile")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            use std::process::Command;

            let tmp = TempDirGuard::new("fifo-sync");
            let real_dir = tmp.0.join("real");
            fs::create_dir(&real_dir).unwrap();
            let link_dir = tmp.0.join("link");
            symlink(&real_dir, &link_dir).unwrap();
            // sync_dir on symlink must not panic or follow the symlink
            sync_dir(&link_dir);
            sync_dir(&real_dir);

            let fifo_path = real_dir.join("local-folders.sqlite");
            if Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .is_ok_and(|s| s.success())
            {
                // O_NONBLOCK ensures opening a FIFO does not hang and is rejected.
                let mut opts = fs::OpenOptions::new();
                opts.read(true);
                apply_o_nofollow(&mut opts);
                let opened = opts.open(&fifo_path);
                if let Ok(file) = opened {
                    assert!(check_regular_single_link(&file.metadata().unwrap()).is_err());
                }
                assert!(open_existing_regular_nofollow(&fifo_path).is_err());
            }
        }
    }
}
