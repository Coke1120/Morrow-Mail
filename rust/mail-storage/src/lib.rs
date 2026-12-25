#![forbid(unsafe_code)]

//! Local SQLite working copy backed by the Electron-compatible MORROWJ1 journal.

mod journal;

pub use rusqlite::types::Value;

use morrow_fs_guard::{
    create_private_dir_nofollow, file_identity_from_open_file, inspect_regular_dir,
    open_regular_file_nofollow, remove_matching_regular_file,
    sqlite::{open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode},
    stat_regular_nofollow,
};
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{params_from_iter, types::ToSqlOutput, Connection, OpenFlags, Params, Row};
use sha2::{Digest, Sha256};
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_SEQUENCE: u64 = 9_007_199_254_740_991;
const MAX_REPLAY_FRAME_BYTES: u32 = 64 * 1024 * 1024;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 5_000;

const DISPOSABLE_LEGACY_SIDECARS: &[&str] = &[
    "mail.sqlite.live",
    "mail.sqlite.live-journal",
    "mail.sqlite.live-wal",
    "mail.sqlite.live-shm",
    "mail.sqlite.tmp",
    "mail.sqlite.tmp-journal",
    "mail.sqlite.tmp-wal",
    "mail.sqlite.tmp-shm",
];
const LEGACY_JOURNAL_SIDECARS: &[&str] = &["mail.sqlite.journal.pending", "mail.sqlite.journal"];
const SQLITE_NATIVE_SIDECARS: &[&str] =
    &["mail.sqlite-journal", "mail.sqlite-wal", "mail.sqlite-shm"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacySettlement {
    NoOp,
    Settled {
        replayed_frames: u64,
        removed_sidecars: usize,
        sequence: Option<u64>,
    },
}

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug)]
pub struct Command {
    pub sql: String,
    pub bindings: Vec<Vec<Value>>,
}

struct WorkingCopy(PathBuf);

const WORKING_FILES: &[&str] = &[
    "mail.sqlite",
    "mail.sqlite-journal",
    "mail.sqlite-wal",
    "mail.sqlite-shm",
];

impl WorkingCopy {
    fn open(profile: &Path) -> Result<Self> {
        let dir = profile.join(".morrow-storage-live");
        let dir = create_private_dir_nofollow(&dir)?;
        for name in WORKING_FILES {
            let file = dir.join(name);
            let _ = remove_verified_regular_file(&file)?;
        }
        Ok(Self(dir))
    }
}

impl Drop for WorkingCopy {
    fn drop(&mut self) {
        for name in WORKING_FILES {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

pub struct Storage {
    db: Connection,
    _working: WorkingCopy,
    active: File,
    generation: String,
    sequence: u64,
    poisoned: bool,
    own_sql: Arc<AtomicBool>,
    _lock: File,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

fn regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    stat_regular_nofollow(path)
        .map(|_| true)
        .map_err(|err| invalid_msg(err.message))
}

fn invalid_msg(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn open_writable(path: &Path) -> io::Result<File> {
    regular_file(path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    apply_nofollow_flags(&mut options);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    let open_meta = file.metadata()?;
    file_identity_from_open_file(&file, &open_meta).map_err(|err| invalid_msg(err.message))?;
    Ok(file)
}

fn authorize(context: AuthContext<'_>, own_sql: bool) -> Authorization {
    use AuthAction::*;
    if own_sql && context.accessor.is_some() {
        return Authorization::Deny;
    }
    match context.action {
        Attach { .. }
        | Detach { .. }
        | Savepoint { .. }
        | Unknown { .. }
        | CreateTempTable { .. }
        | CreateTempTrigger { .. }
        | CreateTempView { .. }
        | CreateTempIndex { .. }
        | DropTempTable { .. }
        | DropTempTrigger { .. }
        | DropTempView { .. }
        | DropTempIndex { .. } => Authorization::Deny,
        Transaction { .. } | Pragma { .. } if !own_sql => Authorization::Deny,
        _ if !own_sql
            && context
                .database_name
                .is_some_and(|db| db.eq_ignore_ascii_case("temp")) =>
        {
            Authorization::Deny
        }
        Insert { table_name }
        | Delete { table_name }
        | Update { table_name, .. }
        | CreateTable { table_name }
        | CreateTrigger { table_name, .. }
        | DropTrigger { table_name, .. }
        | CreateIndex { table_name, .. }
        | DropIndex { table_name, .. }
        | CreateView {
            view_name: table_name,
        }
        | DropView {
            view_name: table_name,
        }
        | CreateVtable { table_name, .. }
        | DropVtable { table_name, .. }
        | DropTable { table_name }
        | AlterTable { table_name, .. }
        | Reindex {
            index_name: table_name,
        }
        | Analyze { table_name }
            if !own_sql && table_name.eq_ignore_ascii_case("morrow_storage") =>
        {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}

impl Storage {
    /// Opens an existing Electron checkpoint inside an application-owned profile directory.
    /// The host must stop the Electron writer before opening this store.
    pub fn open(checkpoint: &Path) -> Result<Self> {
        let parent = checkpoint
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| invalid("missing profile directory"))?;
        let (profile, _) = inspect_regular_dir(parent)?;
        let checkpoint = profile.join(
            checkpoint
                .file_name()
                .ok_or_else(|| invalid("missing checkpoint name"))?,
        );
        let lock = open_writable(&profile.join("morrow-storage.lock"))?;
        lock.try_lock()?;
        if !regular_file(&checkpoint)? {
            return Err(invalid("mail journal has no matching SQLite checkpoint").into());
        }

        let working = WorkingCopy::open(&profile)?;
        let live = working.0.join("mail.sqlite");
        {
            let mut src = open_readonly_nofollow(&checkpoint)?;
            let mut dst_opts = OpenOptions::new();
            dst_opts.write(true).create_new(true);
            apply_nofollow_flags(&mut dst_opts);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                dst_opts.mode(0o600);
            }
            let mut dst = dst_opts.open(&live)?;
            let dst_meta = dst.metadata()?;
            file_identity_from_open_file(&dst, &dst_meta)
                .map_err(|err| invalid_msg(err.message))?;
            io::copy(&mut src, &mut dst)?;
            dst.sync_all()?;
        }
        let db = open_sqlite_guarded(
            &working.0,
            "mail.sqlite",
            &SqliteOpenOptions::read_write_create(
                SqliteSidecarMode::LiveSqlite,
                SQLITE_BUSY_TIMEOUT_MS,
            ),
        )?;
        ensure_delete_journal_mode(&db, Some(&working.0.join("mail.sqlite-wal")))?;
        db.pragma_update(None, "foreign_keys", true)?;
        let (generation, sequence) = db.query_row(
            "SELECT generation, sequence FROM main.morrow_storage WHERE id = 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        if generation.is_empty() || !(0..=MAX_SEQUENCE as i64).contains(&sequence) {
            return Err(invalid("invalid SQLite checkpoint state").into());
        }

        let active_path = sidecar(&checkpoint, ".journal");
        let pending_path = sidecar(&checkpoint, ".journal.pending");
        let active = open_writable(&active_path)?;
        active.sync_all()?;
        #[cfg(unix)]
        File::open(&profile)?.sync_all()?;

        let own_sql = Arc::new(AtomicBool::new(false));
        let trusted = Arc::clone(&own_sql);
        db.authorizer(Some(move |context: AuthContext<'_>| {
            authorize(context, trusted.load(Ordering::Relaxed))
        }))?;

        let mut storage = Self {
            db,
            _working: working,
            active,
            generation,
            sequence: sequence as u64,
            poisoned: false,
            own_sql,
            _lock: lock,
        };
        if regular_file(&pending_path)? {
            journal::replay(
                &mut storage,
                &mut open_readonly_nofollow(&pending_path)?,
                false,
            )?;
        }
        let mut active = storage.active.try_clone()?;
        journal::replay(&mut storage, &mut active, true)?;
        Ok(storage)
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn query_row<T>(
        &self,
        sql: &str,
        params: impl Params,
        read: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.check_healthy()?;
        let mut statement = self.db.prepare(sql)?;
        if !statement.readonly() {
            return Err(invalid("mail storage query must be read-only").into());
        }
        Ok(statement.query_row(params, read)?)
    }

    /// Commits the private SQLite copy, then syncs its journal frame.
    /// The returned sequence can be acknowledged to the caller.
    pub fn transact(&mut self, commands: &[Command]) -> Result<u64> {
        self.transact_with_append(commands, |journal, frame| {
            for part in frame.parts() {
                journal.write_all(part)?;
            }
            journal.sync_all()
        })
    }

    fn transact_with_append(
        &mut self,
        commands: &[Command],
        append: impl FnOnce(&mut File, journal::Frame<'_>) -> io::Result<()>,
    ) -> Result<u64> {
        self.check_healthy()?;
        if commands.is_empty() {
            return Ok(self.sequence);
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .filter(|next| *next <= MAX_SEQUENCE)
            .ok_or_else(|| invalid("mail journal sequence overflow"))?;
        let frame = journal::encode(&self.generation, sequence, commands)?;
        self.apply(sequence, |storage| {
            for command in commands {
                let mut stmt = storage.db.prepare(&command.sql)?;
                for params in &command.bindings {
                    let values = params
                        .iter()
                        .map(journal::sqlite_value)
                        .map(ToSqlOutput::Borrowed);
                    stmt.execute(params_from_iter(values))?;
                }
            }
            Ok(())
        })?;

        // The private copy is ahead until the journal sync succeeds.
        self.poisoned = true;
        let offset = self.active.seek(SeekFrom::End(0))?;
        if let Err(error) = append(&mut self.active, frame) {
            journal::truncate(&self.active, offset).map_err(|rewind| {
                io::Error::other(format!(
                    "mail journal append failed: {error}; rewind failed: {rewind}"
                ))
            })?;
            return Err(error.into());
        }
        self.sequence = sequence;
        self.poisoned = false;
        Ok(sequence)
    }

    fn check_healthy(&self) -> Result<()> {
        if self.poisoned {
            return Err(invalid("mail storage requires reopening").into());
        }
        Ok(())
    }

    fn system_sql(&self, sql: &str, params: impl Params) -> Result<usize> {
        let _guard = OwnSqlGuard::enter(&self.own_sql);
        Ok(self.db.execute(sql, params)?)
    }

    fn apply(&mut self, sequence: u64, execute: impl FnOnce(&Self) -> Result<()>) -> Result<()> {
        self.system_sql("BEGIN", [])?;
        let result = (|| -> Result<()> {
            execute(self)?;
            let updated = self.system_sql(
                "UPDATE main.morrow_storage SET sequence = ? WHERE id = 1",
                [sequence as i64],
            )?;
            if updated != 1 {
                return Err(invalid("mail storage checkpoint state is missing").into());
            }
            self.system_sql("COMMIT", [])?;
            Ok(())
        })();
        if let Err(error) = result {
            if !self.db.is_autocommit() && self.system_sql("ROLLBACK", []).is_err() {
                self.poisoned = true;
                return Err(io::Error::other(format!(
                    "mail storage rollback uncertain; reopen required: {error}"
                ))
                .into());
            }
            return Err(error);
        }
        Ok(())
    }
}

fn apply_nofollow_flags(options: &mut OpenOptions) {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0x0100); // O_NOFOLLOW
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0o400000); // O_NOFOLLOW
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0o100000); // O_NOFOLLOW
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let _ = options;
}

fn open_readonly_nofollow(path: &Path) -> io::Result<File> {
    let (file, _) = open_regular_file_nofollow(path).map_err(|err| invalid_msg(err.message))?;
    Ok(file)
}

#[cfg(windows)]
fn probe_exclusive_readonly_nofollow_windows(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    stat_regular_nofollow(path).map_err(|err| invalid_msg(err.message))?;
    let mut options = OpenOptions::new();
    options.read(true).share_mode(0);
    apply_nofollow_flags(&mut options);
    let file = options.open(path)?;
    let open_meta = file.metadata()?;
    file_identity_from_open_file(&file, &open_meta).map_err(|err| invalid_msg(err.message))?;
    Ok(())
}

fn remove_verified_regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    let id = stat_regular_nofollow(path).map_err(|err| invalid_msg(err.message))?;
    remove_matching_regular_file(path, &id).map_err(|err| invalid_msg(err.message))?;
    Ok(true)
}

struct SettlementLock {
    _file: File,
}

impl SettlementLock {
    fn acquire(path: &Path) -> io::Result<Self> {
        regular_file(path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        apply_nofollow_flags(&mut options);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        let file = options.open(path)?;
        let open_meta = file.metadata()?;
        file_identity_from_open_file(&file, &open_meta).map_err(|err| invalid_msg(err.message))?;
        file.try_lock()?;
        Ok(Self { _file: file })
    }
}

fn ensure_delete_journal_mode(db: &Connection, wal_path: Option<&Path>) -> Result<()> {
    let mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("delete") {
        if mode.eq_ignore_ascii_case("wal") {
            let (busy, _log, _checkpointed): (i64, i64, i64) =
                db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            if busy != 0 {
                return Err(invalid(
                    "mail storage WAL checkpoint is busy; refusing legacy replay",
                )
                .into());
            }
        }
        db.pragma_update(None, "journal_mode", "DELETE")?;
        let updated: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !updated.eq_ignore_ascii_case("delete") {
            return Err(invalid("failed to switch mail storage journal_mode to DELETE").into());
        }
        if wal_path.is_some_and(|path| path.exists()) {
            return Err(invalid("mail storage WAL sidecar remains after DELETE settlement").into());
        }
    }
    Ok(())
}

struct OwnSqlGuard<'a>(&'a AtomicBool);

impl<'a> OwnSqlGuard<'a> {
    fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Relaxed);
        Self(flag)
    }
}

impl Drop for OwnSqlGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

fn system_sql_conn(
    db: &Connection,
    own_sql: &AtomicBool,
    sql: &str,
    params: impl Params,
) -> Result<usize> {
    let _guard = OwnSqlGuard::enter(own_sql);
    Ok(db.execute(sql, params)?)
}

struct ReplayState<'a> {
    db: &'a Connection,
    own_sql: &'a AtomicBool,
    generation: &'a str,
    current_sequence: u64,
    in_tx: bool,
    replayed_frames: u64,
}

impl ReplayState<'_> {
    fn commit(&mut self) -> Result<()> {
        if !self.in_tx {
            return Ok(());
        }
        let updated = system_sql_conn(
            self.db,
            self.own_sql,
            "UPDATE main.morrow_storage SET sequence = ? WHERE id = 1",
            [self.current_sequence as i64],
        )?;
        if updated != 1 {
            return Err(invalid("mail storage checkpoint state is missing").into());
        }
        system_sql_conn(self.db, self.own_sql, "COMMIT", [])?;
        self.in_tx = false;
        Ok(())
    }

    fn rollback_if_active(&mut self) {
        if self.in_tx || !self.db.is_autocommit() {
            let _ = system_sql_conn(self.db, self.own_sql, "ROLLBACK", []);
            self.in_tx = false;
        }
    }
}

fn validate_legacy_stream(
    file: &mut File,
    generation: &str,
    expected_sequence: &mut u64,
    allow_torn_tail: bool,
) -> Result<u64> {
    file.seek(SeekFrom::Start(0))?;
    let file_size = file.metadata()?.len();
    let mut reader = BufReader::new(&mut *file);
    let mut offset: u64 = 0;
    let mut previous: Option<u64> = None;

    while file_size - offset >= journal::HEADER_SIZE as u64 {
        let mut header = [0u8; journal::HEADER_SIZE];
        reader.read_exact(&mut header)?;
        if &header[..8] != journal::MAGIC || journal::header_digest(&header) != header[16..48] {
            return Err(invalid("invalid mail journal header or checksum").into());
        }
        let length = u32::from_be_bytes(header[8..12].try_into()?);
        let json_length = u32::from_be_bytes(header[12..16].try_into()?);
        if length > MAX_REPLAY_FRAME_BYTES {
            return Err(invalid("mail journal frame exceeds 64 MiB limit").into());
        }
        if json_length == 0 || json_length > length {
            return Err(invalid("invalid mail journal length").into());
        }
        let Some(end) = offset.checked_add(journal::HEADER_SIZE as u64 + u64::from(length)) else {
            return Err(invalid("mail journal frame length overflow").into());
        };
        if end > file_size {
            break;
        }

        let mut payload = vec![0u8; length as usize];
        reader.read_exact(&mut payload)?;
        if Sha256::digest(&payload)[..] != header[48..] {
            return Err(invalid("mail journal payload checksum mismatch").into());
        }
        let (json, blobs) = payload.split_at(json_length as usize);
        let json = journal::normalize_utf16(json);
        let record: journal::Record<'_> = serde_json::from_slice(&json)?;
        let sequence = record.sequence;
        if record.generation != generation
            || !(1..=MAX_SEQUENCE).contains(&sequence)
            || previous.is_some_and(|last| sequence != last + 1)
        {
            return Err(invalid("mail journal generation or sequence mismatch").into());
        }
        previous = Some(sequence);
        if sequence > *expected_sequence {
            if sequence != *expected_sequence + 1 {
                return Err(invalid("mail journal has a transaction gap").into());
            }
            journal::validate_commands(&record.commands, blobs)?;
            *expected_sequence = sequence;
        }
        offset = end;
    }

    if offset != file_size {
        if !allow_torn_tail {
            return Err(invalid("incomplete sealed mail journal").into());
        }
        let remaining = (file_size - offset) as usize;
        if remaining < journal::HEADER_SIZE {
            let mut tail = vec![0u8; remaining];
            reader.read_exact(&mut tail)?;
            let prefix_len = tail.len().min(journal::MAGIC.len());
            if tail[..prefix_len] != journal::MAGIC[..prefix_len] {
                return Err(invalid("invalid mail journal header or checksum").into());
            }
        }
    }
    Ok(offset)
}

fn replay_legacy_stream(
    state: &mut ReplayState<'_>,
    file: &mut File,
    valid_end: u64,
) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let file_size = file.metadata()?.len();
    if file_size < valid_end {
        return Err(invalid("mail journal truncated during replay").into());
    }
    let mut reader = BufReader::new(&mut *file);
    let mut offset: u64 = 0;
    let mut previous: Option<u64> = None;

    while offset < valid_end {
        if valid_end - offset < journal::HEADER_SIZE as u64 {
            return Err(invalid("invalid mail journal header or checksum").into());
        }
        let mut header = [0u8; journal::HEADER_SIZE];
        reader.read_exact(&mut header)?;
        if &header[..8] != journal::MAGIC || journal::header_digest(&header) != header[16..48] {
            return Err(invalid("invalid mail journal header or checksum").into());
        }
        let length = u32::from_be_bytes(header[8..12].try_into()?);
        let json_length = u32::from_be_bytes(header[12..16].try_into()?);
        if length > MAX_REPLAY_FRAME_BYTES {
            return Err(invalid("mail journal frame exceeds 64 MiB limit").into());
        }
        if json_length == 0 || json_length > length {
            return Err(invalid("invalid mail journal length").into());
        }
        let Some(end) = offset.checked_add(journal::HEADER_SIZE as u64 + u64::from(length)) else {
            return Err(invalid("mail journal frame length overflow").into());
        };
        if end > valid_end {
            return Err(invalid("mail journal length changed during replay").into());
        }

        let mut payload = vec![0u8; length as usize];
        reader.read_exact(&mut payload)?;
        if Sha256::digest(&payload)[..] != header[48..] {
            return Err(invalid("mail journal payload checksum mismatch").into());
        }
        let (json, blobs) = payload.split_at(json_length as usize);
        let json = journal::normalize_utf16(json);
        let record: journal::Record<'_> = serde_json::from_slice(&json)?;
        let sequence = record.sequence;
        if record.generation != state.generation
            || !(1..=MAX_SEQUENCE).contains(&sequence)
            || previous.is_some_and(|last| sequence != last + 1)
        {
            return Err(invalid("mail journal generation or sequence mismatch").into());
        }
        previous = Some(sequence);
        if sequence > state.current_sequence {
            if sequence != state.current_sequence + 1 {
                return Err(invalid("mail journal has a transaction gap").into());
            }
            if !state.in_tx {
                system_sql_conn(state.db, state.own_sql, "BEGIN IMMEDIATE", [])?;
                state.in_tx = true;
            }
            journal::execute_commands(state.db, record.commands, blobs)?;
            state.current_sequence = sequence;
            state.replayed_frames += 1;
        }
        offset = end;
    }

    Ok(())
}

/// Settles legacy Electron `MORROWJ1` journals and disposable `.live`/`.tmp` sidecars in place.
pub fn settle_legacy_checkpoint(profile_dir: &Path) -> Result<LegacySettlement> {
    let mut any_legacy_sidecar = false;
    for name in DISPOSABLE_LEGACY_SIDECARS
        .iter()
        .chain(LEGACY_JOURNAL_SIDECARS.iter())
    {
        match fs::symlink_metadata(profile_dir.join(name)) {
            Ok(_) => {
                any_legacy_sidecar = true;
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    if !any_legacy_sidecar {
        return Ok(LegacySettlement::NoOp);
    }

    let (canon_dir, _) = inspect_regular_dir(profile_dir)?;

    let db_path = canon_dir.join("mail.sqlite");
    let db_id = stat_regular_nofollow(&db_path)?;
    if db_id.size == 0 {
        return Err(invalid("mail checkpoint database is empty").into());
    }

    for name in DISPOSABLE_LEGACY_SIDECARS
        .iter()
        .chain(LEGACY_JOURNAL_SIDECARS.iter())
        .chain(SQLITE_NATIVE_SIDECARS.iter())
    {
        let sidecar_path = canon_dir.join(name);
        match fs::symlink_metadata(&sidecar_path) {
            Ok(_) => {
                stat_regular_nofollow(&sidecar_path)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    let _lock = SettlementLock::acquire(&canon_dir.join("morrow-storage.lock"))?;

    let pending_path = canon_dir.join("mail.sqlite.journal.pending");
    let active_path = canon_dir.join("mail.sqlite.journal");
    let file_len = |path: &Path| -> io::Result<u64> {
        match fs::symlink_metadata(path) {
            Ok(_) => {
                let id = stat_regular_nofollow(path).map_err(|err| invalid_msg(err.message))?;
                Ok(id.size)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(err) => Err(err),
        }
    };
    let pending_len = file_len(&pending_path)?;
    let active_len = file_len(&active_path)?;

    if pending_len == 0 && active_len == 0 {
        {
            let db = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
            db.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
            db.pragma_update(None, "trusted_schema", false)?;
            ensure_delete_journal_mode(&db, Some(&canon_dir.join("mail.sqlite-wal")))?;
            db.close().map_err(|(_, err)| err)?;
        }
        let mut removed_sidecars = 0usize;
        for name in DISPOSABLE_LEGACY_SIDECARS {
            if remove_verified_regular_file(&canon_dir.join(name))? {
                removed_sidecars += 1;
            }
        }
        for path in [&pending_path, &active_path] {
            if remove_verified_regular_file(path)? {
                removed_sidecars += 1;
            }
        }
        #[cfg(unix)]
        File::open(&canon_dir)?.sync_all()?;
        return Ok(LegacySettlement::Settled {
            replayed_frames: 0,
            removed_sidecars,
            sequence: None,
        });
    }

    #[cfg(windows)]
    for name in DISPOSABLE_LEGACY_SIDECARS {
        probe_exclusive_readonly_nofollow_windows(&canon_dir.join(name))?;
    }

    let (final_sequence, replayed_frames) = {
        let mut pending_file = if pending_len > 0 {
            Some(open_readonly_nofollow(&pending_path)?)
        } else {
            None
        };
        let mut active_file = if active_len > 0 {
            Some(open_readonly_nofollow(&active_path)?)
        } else {
            None
        };

        let db = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        db.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
        db.pragma_update(None, "trusted_schema", false)?;

        let (generation, seq_i64) = db.query_row(
            "SELECT generation, sequence FROM main.morrow_storage WHERE id = 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        if generation.is_empty() || !(0..=MAX_SEQUENCE as i64).contains(&seq_i64) {
            return Err(invalid("invalid SQLite checkpoint state").into());
        }

        // Pre-validate every frame across pending and active journals before modifying mail.sqlite
        // or deleting any disposable sidecars.
        let mut validated_sequence = seq_i64 as u64;
        let pending_valid_end = match pending_file.as_mut() {
            Some(file) => {
                validate_legacy_stream(file, &generation, &mut validated_sequence, false)?
            }
            None => 0,
        };
        let active_valid_end = match active_file.as_mut() {
            Some(file) => validate_legacy_stream(file, &generation, &mut validated_sequence, true)?,
            None => 0,
        };

        ensure_delete_journal_mode(&db, Some(&canon_dir.join("mail.sqlite-wal")))?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "foreign_keys", true)?;

        let own_sql = Arc::new(AtomicBool::new(false));
        let trusted = Arc::clone(&own_sql);
        db.authorizer(Some(move |context: AuthContext<'_>| {
            authorize(context, trusted.load(Ordering::Relaxed))
        }))?;

        let mut state = ReplayState {
            db: &db,
            own_sql: &own_sql,
            generation: &generation,
            current_sequence: seq_i64 as u64,
            in_tx: false,
            replayed_frames: 0,
        };

        let replay_result = (|| -> Result<()> {
            if let Some(file) = pending_file.as_mut() {
                replay_legacy_stream(&mut state, file, pending_valid_end)?;
            }
            if let Some(file) = active_file.as_mut() {
                replay_legacy_stream(&mut state, file, active_valid_end)?;
            }
            state.commit()?;
            Ok(())
        })();
        if let Err(err) = replay_result {
            state.rollback_if_active();
            return Err(err);
        }

        let final_sequence = state.current_sequence;
        let replayed_frames = state.replayed_frames;
        db.close().map_err(|(_, err)| err)?;
        (final_sequence, replayed_frames)
    };

    let mut removed_sidecars = 0usize;
    for name in DISPOSABLE_LEGACY_SIDECARS {
        if remove_verified_regular_file(&canon_dir.join(name))? {
            removed_sidecars += 1;
        }
    }
    for path in [&pending_path, &active_path] {
        if remove_verified_regular_file(path)? {
            removed_sidecars += 1;
        }
    }
    #[cfg(unix)]
    File::open(&canon_dir)?.sync_all()?;

    Ok(LegacySettlement::Settled {
        replayed_frames,
        removed_sidecars,
        sequence: Some(final_sequence),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkpoint() -> Result<(TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("mail.sqlite");
        Connection::open(&file)?.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'test', 0);
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER
                 REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
        )?;
        Ok((dir, file))
    }

    use tempfile::TempDir;

    fn command(sql: &str) -> Command {
        Command {
            sql: sql.into(),
            bindings: vec![vec![]],
        }
    }

    #[test]
    fn failed_commit_skips_append_and_reuses_sequence() -> Result<()> {
        let (_dir, file) = checkpoint()?;
        let mut store = Storage::open(&file)?;
        store.transact(&[command("INSERT INTO parent VALUES (1)")])?;
        let journal = sidecar(&file, ".journal");
        let saved = fs::read(&journal)?;

        let error = store
            .transact_with_append(&[command("INSERT INTO child VALUES (1, 2)")], |_, _| {
                panic!("journal append started before deferred foreign key validation");
            })
            .unwrap_err();
        assert!(error.to_string().contains("FOREIGN KEY"));
        assert_eq!(fs::read(&journal)?, saved);
        assert_eq!(store.sequence(), 1);
        assert_eq!(
            store.query_row("SELECT count(*) FROM child", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            store.transact(&[command("INSERT INTO child VALUES (1, 1)")])?,
            2
        );
        drop(store);
        assert_eq!(Storage::open(&file)?.sequence(), 2);
        Ok(())
    }

    #[test]
    fn incomplete_append_recovers_acknowledged_rows() -> Result<()> {
        const CRASH_PROFILE: &str = "MORROW_TEST_APPEND_CRASH_PROFILE";
        if let Some(file) = std::env::var_os(CRASH_PROFILE) {
            let mut store = Storage::open(Path::new(&file))?;
            store.transact_with_append(
                &[command("INSERT INTO parent VALUES (2)")],
                |file, frame| {
                    file.write_all(frame.parts().next().unwrap())?;
                    file.sync_all()?;
                    std::process::exit(37);
                },
            )?;
            panic!("fixture did not exit during journal append");
        }

        let (dir, file) = checkpoint()?;
        Storage::open(&file)?.transact(&[command("INSERT INTO parent VALUES (1)")])?;
        let journal = sidecar(&file, ".journal");
        let saved = fs::read(&journal)?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "tests::incomplete_append_recovers_acknowledged_rows",
            ])
            .env(CRASH_PROFILE, &file)
            .output()?;
        assert_eq!(child.status.code(), Some(37), "{child:?}");
        assert!(fs::metadata(&journal)?.len() > saved.len() as u64);
        let live = Connection::open(dir.path().join(".morrow-storage-live/mail.sqlite"))?;
        assert_eq!(
            live.query_row("SELECT sum(id) FROM parent", [], |r| r.get::<_, i64>(0))?,
            3
        );
        drop(live);

        let mut store = Storage::open(&file)?;
        let parent = |store: &Storage| {
            store.query_row("SELECT sum(id) FROM parent", [], |r| r.get::<_, i64>(0))
        };
        assert_eq!(store.sequence(), 1);
        assert_eq!(parent(&store)?, 1);
        assert_eq!(fs::read(&journal)?, saved);

        let error = store
            .transact_with_append(
                &[command("INSERT INTO parent VALUES (2)")],
                |file, frame| {
                    file.write_all(frame.parts().next().unwrap())?;
                    Err(io::Error::other("injected append failure"))
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "injected append failure");
        assert_eq!(store.sequence(), 1);
        assert!(parent(&store)
            .unwrap_err()
            .to_string()
            .contains("reopening"));
        assert!(store
            .transact(&[])
            .unwrap_err()
            .to_string()
            .contains("reopening"));
        assert_eq!(fs::read(&journal)?, saved);
        drop(store);

        let mut reopened = Storage::open(&file)?;
        assert_eq!(reopened.sequence(), 1);
        assert_eq!(parent(&reopened)?, 1);
        assert_eq!(
            reopened.transact(&[command("INSERT INTO parent VALUES (2)")])?,
            2
        );
        Ok(())
    }

    #[test]
    fn skips_transaction_already_in_checkpoint() -> Result<()> {
        let (_dir, file) = checkpoint()?;
        let insert = [command("INSERT INTO parent VALUES (1)")];
        Storage::open(&file)?.transact(&insert)?;
        Connection::open(&file)?.execute_batch(
            "INSERT INTO parent VALUES (1); UPDATE morrow_storage SET sequence = 1;",
        )?;
        let mut store = Storage::open(&file)?;
        assert_eq!(store.sequence(), 1);
        assert_eq!(
            store.transact(&[command("INSERT INTO parent VALUES (2)")])?,
            2
        );
        Ok(())
    }

    #[test]
    fn complete_corruption_and_gaps_never_truncate_the_journal() -> Result<()> {
        let (_dir, file) = checkpoint()?;
        let journal = sidecar(&file, ".journal");
        let commands = [command("INSERT INTO parent VALUES (1)")];
        for (generation, sequence, corrupt) in
            [("test", 1, true), ("test", 2, false), ("other", 1, false)]
        {
            let mut bytes: Vec<u8> = journal::encode(generation, sequence, &commands)?
                .parts()
                .flatten()
                .copied()
                .collect();
            if corrupt {
                *bytes.last_mut().unwrap() ^= 1;
            }
            fs::write(&journal, &bytes)?;
            assert!(Storage::open(&file).is_err());
            assert_eq!(fs::read(&journal)?, bytes);
        }

        // Trailing < 80-byte non-MORROWJ1 corruption must fail closed without truncating.
        let valid = encode_frame_bytes("test", 1, &commands)?;
        let mut with_corrupt_tail = valid.clone();
        with_corrupt_tail.extend_from_slice(b"CORRUPT_SHORT");
        fs::write(&journal, &with_corrupt_tail)?;
        assert!(Storage::open(&file).is_err());
        assert_eq!(fs::read(&journal)?, with_corrupt_tail);

        // Trailing < 80-byte valid MORROWJ1 prefix IS a torn frame tail and is repaired.
        let mut with_torn_prefix = valid.clone();
        with_torn_prefix.extend_from_slice(&journal::MAGIC[..5]);
        fs::write(&journal, &with_torn_prefix)?;
        let reopened = Storage::open(&file)?;
        assert_eq!(reopened.sequence(), 1);
        assert_eq!(fs::read(&journal)?, valid);
        Ok(())
    }

    #[test]
    fn commands_cannot_escape_the_working_copy_or_commit_their_own_transaction() -> Result<()> {
        let (_dir, file) = checkpoint()?;
        let mut store = Storage::open(&file)?;
        for sql in [
            "COMMIT",
            "SAVEPOINT rogue",
            "PRAGMA foreign_keys = OFF",
            "ATTACH ':memory:' AS rogue",
            "DELETE FROM morrow_storage",
            "CREATE TRIGGER rogue AFTER UPDATE ON morrow_storage BEGIN DELETE FROM parent; END",
            "INSERT INTO parent VALUES (2); INSERT INTO parent VALUES (3)",
        ] {
            assert!(
                store
                    .transact(&[command("INSERT INTO parent VALUES (1)"), command(sql)])
                    .is_err(),
                "{sql}"
            );
            assert_eq!(store.sequence(), 0);
            assert_eq!(
                store.query_row("SELECT count(*) FROM parent", [], |r| r.get::<_, i64>(0))?,
                0
            );
            assert_eq!(fs::metadata(sidecar(&file, ".journal"))?.len(), 0);
        }
        Ok(())
    }

    fn encode_frame_bytes(
        generation: &str,
        sequence: u64,
        commands: &[Command],
    ) -> Result<Vec<u8>> {
        Ok(journal::encode(generation, sequence, commands)?
            .parts()
            .flatten()
            .copied()
            .collect())
    }

    #[test]
    fn settle_legacy_checkpoint_noop_when_no_legacy_sidecars() -> Result<()> {
        let (dir, _file) = checkpoint()?;
        assert_eq!(
            settle_legacy_checkpoint(dir.path())?,
            LegacySettlement::NoOp
        );
        assert!(!dir.path().join("morrow-storage.lock").exists());
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_replays_pending_and_active_in_batches_and_cleans_sidecars(
    ) -> Result<()> {
        let (dir, file) = checkpoint()?;
        let mut pending_bytes = Vec::new();
        for seq in 1..=3 {
            let cmd = [command(&format!("INSERT INTO parent VALUES ({seq})"))];
            pending_bytes.extend(encode_frame_bytes("test", seq, &cmd)?);
        }
        fs::write(sidecar(&file, ".journal.pending"), &pending_bytes)?;

        // Also exceed REPLAY_BATCH_FRAMES (256) across active journal to verify multi-batch commit
        // and idempotent skip on sequence 3 duplicated across rotation.
        let mut active_bytes =
            encode_frame_bytes("test", 3, &[command("INSERT INTO parent VALUES (3)")])?;
        for seq in 4..=262 {
            let cmd = [command(&format!("INSERT INTO parent VALUES ({seq})"))];
            active_bytes.extend(encode_frame_bytes("test", seq, &cmd)?);
        }
        // Append a torn tail frame at EOF in .journal (allowed per Electron active journal semantics).
        let torn = encode_frame_bytes("test", 263, &[command("INSERT INTO parent VALUES (263)")])?;
        active_bytes.extend(&torn[..journal::HEADER_SIZE + 5]);
        fs::write(sidecar(&file, ".journal"), &active_bytes)?;

        for suffix in [".live", ".live-wal", ".live-shm", ".tmp", ".tmp-journal"] {
            fs::write(sidecar(&file, suffix), b"disposable")?;
        }

        let outcome = settle_legacy_checkpoint(dir.path())?;
        assert_eq!(
            outcome,
            LegacySettlement::Settled {
                replayed_frames: 262,
                removed_sidecars: 7,
                sequence: Some(262),
            }
        );
        for suffix in DISPOSABLE_LEGACY_SIDECARS
            .iter()
            .chain(LEGACY_JOURNAL_SIDECARS.iter())
        {
            assert!(
                !dir.path().join(suffix).exists(),
                "{suffix} should be removed"
            );
        }
        assert!(dir.path().join("morrow-storage.lock").exists());

        let db = Connection::open(&file)?;
        let (count, seq): (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM parent), (SELECT sequence FROM morrow_storage WHERE id = 1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(count, 262);
        assert_eq!(seq, 262);
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_fails_closed_and_rolls_back_on_corruption() -> Result<()> {
        let (dir, file) = checkpoint()?;
        let mut bytes = encode_frame_bytes("test", 1, &[command("INSERT INTO parent VALUES (1)")])?;
        let mut corrupt =
            encode_frame_bytes("test", 2, &[command("INSERT INTO parent VALUES (2)")])?;
        *corrupt.last_mut().unwrap() ^= 1;
        bytes.extend(corrupt);
        let journal_path = sidecar(&file, ".journal");
        fs::write(&journal_path, &bytes)?;

        assert!(settle_legacy_checkpoint(dir.path()).is_err());
        assert_eq!(fs::read(&journal_path)?, bytes);
        assert!(dir.path().join("morrow-storage.lock").exists());

        let db = Connection::open(&file)?;
        let (count, seq): (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM parent), (SELECT sequence FROM morrow_storage WHERE id = 1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(count, 0);
        assert_eq!(seq, 0);
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_rejects_oversized_or_authorized_rogue_frames_and_symlinks(
    ) -> Result<()> {
        let (dir, file) = checkpoint()?;
        // Oversized header (> 64 MiB payload_len) must fail closed without allocating.
        let mut bad_header = [0u8; journal::HEADER_SIZE];
        bad_header[..8].copy_from_slice(journal::MAGIC);
        bad_header[8..12].copy_from_slice(&(MAX_REPLAY_FRAME_BYTES + 1).to_be_bytes());
        bad_header[12..16].copy_from_slice(&16u32.to_be_bytes());
        let digest = journal::header_digest(&bad_header);
        bad_header[16..48].copy_from_slice(&digest);
        fs::write(sidecar(&file, ".journal"), bad_header)?;
        assert!(settle_legacy_checkpoint(dir.path()).is_err());
        assert!(sidecar(&file, ".journal").exists());

        // Authorizer must block ATTACH / PRAGMA / morrow_storage mutation and roll back.
        let rogue = encode_frame_bytes("test", 1, &[command("ATTACH ':memory:' AS rogue")])?;
        fs::write(sidecar(&file, ".journal"), &rogue)?;
        assert!(settle_legacy_checkpoint(dir.path()).is_err());
        assert_eq!(fs::read(sidecar(&file, ".journal"))?, rogue);

        // Short non-MORROWJ1 garbage (< HEADER_SIZE) must also fail closed and stay on disk.
        fs::write(sidecar(&file, ".journal"), b"CORRUPT_SHORT")?;
        assert!(settle_legacy_checkpoint(dir.path()).is_err());
        assert_eq!(fs::read(sidecar(&file, ".journal"))?, b"CORRUPT_SHORT");

        #[cfg(unix)]
        {
            fs::remove_file(sidecar(&file, ".journal"))?;
            let target = dir.path().join("target.bin");
            fs::write(&target, b"x")?;
            std::os::unix::fs::symlink(&target, sidecar(&file, ".live"))?;
            assert!(settle_legacy_checkpoint(dir.path()).is_err());
            assert!(target.exists());
        }
        Ok(())
    }

    #[test]
    fn temp_trigger_and_temp_table_cannot_bypass_authorizer_in_transact() -> Result<()> {
        let (_dir, file) = checkpoint()?;
        let mut store = Storage::open(&file)?;
        store.transact(&[command("INSERT INTO parent VALUES (1)")])?;
        let journal = sidecar(&file, ".journal");
        let saved_journal = fs::read(&journal)?;

        for sql in [
            "CREATE TEMP TRIGGER rogue AFTER UPDATE ON morrow_storage BEGIN DELETE FROM parent; END",
            "CREATE TEMP TRIGGER rogue AFTER UPDATE ON main.morrow_storage BEGIN DELETE FROM parent; END",
            "CREATE TEMP TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER)",
            "CREATE TABLE temp.morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER)",
            "CREATE TEMP VIEW morrow_storage AS SELECT 1 AS id, 'x' AS generation, 0 AS sequence",
            "CREATE TEMP TABLE scratch (id INTEGER)",
            "CREATE TEMP TRIGGER rogue AFTER INSERT ON parent BEGIN DELETE FROM parent; END",
            "CREATE INDEX morrow_storage_idx ON morrow_storage(sequence)",
            "CREATE TABLE IF NOT EXISTS morrow_storage (id INTEGER PRIMARY KEY)",
        ] {
            assert!(
                store.transact(&[command(sql)]).is_err(),
                "expected authorizer to deny: {sql}"
            );
            assert_eq!(store.sequence(), 1, "sequence changed after: {sql}");
            assert_eq!(
                store.query_row("SELECT count(*) FROM parent", [], |r| r.get::<_, i64>(0))?,
                1,
                "parent mutated after: {sql}"
            );
            assert_eq!(fs::read(&journal)?, saved_journal);
        }

        // Legitimate writes and CTE / ORDER BY reads must still succeed.
        assert_eq!(
            store.transact(&[command("INSERT INTO parent VALUES (2)")])?,
            2
        );
        let sum = store.query_row(
            "WITH ordered AS (SELECT id FROM parent ORDER BY id DESC) SELECT sum(id) FROM ordered",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        assert_eq!(sum, 3);
        drop(store);

        // Storage::open must also reject temp trigger/table frames during journal replay.
        for sql in [
            "CREATE TEMP TRIGGER rogue AFTER UPDATE ON morrow_storage BEGIN DELETE FROM parent; END",
            "CREATE TEMP TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER)",
        ] {
            let (_dir2, file2) = checkpoint()?;
            let rogue_frame = encode_frame_bytes("test", 1, &[command(sql)])?;
            fs::write(sidecar(&file2, ".journal"), &rogue_frame)?;
            assert!(
                Storage::open(&file2).is_err(),
                "expected Storage::open replay to deny: {sql}"
            );
            assert_eq!(fs::read(sidecar(&file2, ".journal"))?, rogue_frame);
        }
        Ok(())
    }

    #[test]
    fn preexisting_trigger_on_morrow_storage_cannot_execute_under_own_sql() -> Result<()> {
        let (dir, file) = checkpoint()?;
        Connection::open(&file)?.execute_batch(
            "INSERT INTO parent VALUES (1);
             CREATE TRIGGER pre_evil AFTER UPDATE ON morrow_storage BEGIN DELETE FROM parent; END;",
        )?;

        let mut store = Storage::open(&file)?;
        assert!(store
            .transact(&[command("INSERT INTO parent VALUES (2)")])
            .is_err());
        assert_eq!(store.sequence(), 0);
        assert_eq!(
            store.query_row("SELECT count(*) FROM parent", [], |r| r.get::<_, i64>(0))?,
            1
        );
        drop(store);

        let frame = encode_frame_bytes("test", 1, &[command("INSERT INTO parent VALUES (2)")])?;
        fs::write(sidecar(&file, ".journal"), &frame)?;
        fs::write(sidecar(&file, ".live"), b"disposable")?;
        assert!(settle_legacy_checkpoint(dir.path()).is_err());
        assert!(sidecar(&file, ".live").exists());

        let db = Connection::open(&file)?;
        let (count, seq): (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM parent), (SELECT sequence FROM main.morrow_storage WHERE id = 1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(count, 1);
        assert_eq!(seq, 0);
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_blocks_temp_trigger_and_temp_table_bypass() -> Result<()> {
        for sql in [
            "CREATE TEMP TRIGGER rogue AFTER UPDATE ON morrow_storage BEGIN DELETE FROM parent; END",
            "CREATE TEMP TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER)",
            "CREATE TEMP VIEW morrow_storage AS SELECT 1 AS id, 'x' AS generation, 0 AS sequence",
        ] {
            let (dir, file) = checkpoint()?;
            Connection::open(&file)?.execute("INSERT INTO parent VALUES (1)", [])?;
            let frame = encode_frame_bytes("test", 1, &[command(sql)])?;
            let journal_path = sidecar(&file, ".journal");
            let live_path = sidecar(&file, ".live");
            fs::write(&journal_path, &frame)?;
            fs::write(&live_path, b"disposable")?;

            assert!(
                settle_legacy_checkpoint(dir.path()).is_err(),
                "expected settlement to reject: {sql}"
            );
            assert_eq!(fs::read(&journal_path)?, frame);
            assert!(live_path.exists(), ".live should remain intact after: {sql}");

            let db = Connection::open(&file)?;
            let (count, seq): (i64, i64) = db.query_row(
                "SELECT (SELECT count(*) FROM parent), (SELECT sequence FROM main.morrow_storage WHERE id = 1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(count, 1, "parent mutated after: {sql}");
            assert_eq!(seq, 0, "sequence mutated after: {sql}");
        }
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_rolls_back_all_frames_when_frame_257_is_corrupted() -> Result<()> {
        let (dir, file) = checkpoint()?;
        let mut bytes = Vec::new();
        for seq in 1..=256 {
            let cmd = [command(&format!("INSERT INTO parent VALUES ({seq})"))];
            bytes.extend(encode_frame_bytes("test", seq, &cmd)?);
        }
        let mut corrupt_257 =
            encode_frame_bytes("test", 257, &[command("INSERT INTO parent VALUES (257)")])?;
        *corrupt_257.last_mut().unwrap() ^= 1;
        bytes.extend(corrupt_257);

        let journal_path = sidecar(&file, ".journal");
        let live_path = sidecar(&file, ".live");
        let original_db_bytes = fs::read(&file)?;
        fs::write(&journal_path, &bytes)?;
        fs::write(&live_path, b"disposable")?;

        assert!(settle_legacy_checkpoint(dir.path()).is_err());
        assert_eq!(fs::read(&journal_path)?, bytes);
        assert_eq!(fs::read(&file)?, original_db_bytes);
        assert!(live_path.exists(), ".live must not be deleted on failure");
        assert!(dir.path().join("morrow-storage.lock").exists());

        let db = Connection::open(&file)?;
        let (count, seq): (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM parent), (SELECT sequence FROM main.morrow_storage WHERE id = 1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(count, 0);
        assert_eq!(seq, 0);

        // Also verify cross-file rollback when pending holds 256 valid frames and active frame 257 is corrupted.
        let (dir2, file2) = checkpoint()?;
        let mut pending_bytes = Vec::new();
        for seq in 1..=256 {
            let cmd = [command(&format!("INSERT INTO parent VALUES ({seq})"))];
            pending_bytes.extend(encode_frame_bytes("test", seq, &cmd)?);
        }
        let mut active_corrupt =
            encode_frame_bytes("test", 257, &[command("INSERT INTO parent VALUES (257)")])?;
        *active_corrupt.last_mut().unwrap() ^= 1;
        let original_db2_bytes = fs::read(&file2)?;
        fs::write(sidecar(&file2, ".journal.pending"), &pending_bytes)?;
        fs::write(sidecar(&file2, ".journal"), &active_corrupt)?;
        fs::write(sidecar(&file2, ".live"), b"disposable")?;

        assert!(settle_legacy_checkpoint(dir2.path()).is_err());
        assert_eq!(fs::read(&file2)?, original_db2_bytes);
        assert!(sidecar(&file2, ".live").exists());
        assert_eq!(
            fs::read(sidecar(&file2, ".journal.pending"))?,
            pending_bytes
        );
        assert_eq!(fs::read(sidecar(&file2, ".journal"))?, active_corrupt);
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_rolls_back_all_frames_when_frame_257_fails_sql_or_auth(
    ) -> Result<()> {
        for frame_257_sql in [
            "INSERT INTO parent VALUES (1)",
            "ATTACH ':memory:' AS rogue",
            "CREATE TEMP TRIGGER rogue AFTER UPDATE ON morrow_storage BEGIN DELETE FROM parent; END",
        ] {
            let (dir, file) = checkpoint()?;
            let mut bytes = Vec::new();
            for seq in 1..=256 {
                let cmd = [command(&format!("INSERT INTO parent VALUES ({seq})"))];
                bytes.extend(encode_frame_bytes("test", seq, &cmd)?);
            }
            bytes.extend(encode_frame_bytes("test", 257, &[command(frame_257_sql)])?);

            let journal_path = sidecar(&file, ".journal");
            let live_path = sidecar(&file, ".live");
            fs::write(&journal_path, &bytes)?;
            fs::write(&live_path, b"disposable")?;

            assert!(
                settle_legacy_checkpoint(dir.path()).is_err(),
                "expected frame 257 failure for: {frame_257_sql}"
            );
            assert_eq!(fs::read(&journal_path)?, bytes);
            assert!(
                live_path.exists(),
                ".live must not be deleted on frame 257 failure: {frame_257_sql}"
            );

            let db = Connection::open(&file)?;
            let (count, seq): (i64, i64) = db.query_row(
                "SELECT (SELECT count(*) FROM parent), (SELECT sequence FROM main.morrow_storage WHERE id = 1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(count, 0, "partial commit persisted for: {frame_257_sql}");
            assert_eq!(seq, 0, "sequence advanced for: {frame_257_sql}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn settlement_lock_preserves_lockfile_inode_on_drop() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let lock_path = dir.path().join("morrow-storage.lock");
        let first = SettlementLock::acquire(&lock_path)?;
        let first_ino = fs::symlink_metadata(&lock_path)?.ino();
        drop(first);
        assert!(lock_path.exists(), "lockfile must not be unlinked on drop");
        let second = SettlementLock::acquire(&lock_path)?;
        let second_ino = fs::symlink_metadata(&lock_path)?.ino();
        assert_eq!(first_ino, second_ino, "lockfile inode must remain stable");
        drop(second);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn open_writable_and_storage_open_reject_symlink_and_hardlink() -> Result<()> {
        let (dir, file) = checkpoint()?;
        let real = dir.path().join("real.bin");
        fs::write(&real, b"ok")?;
        let sym = dir.path().join("sym.bin");
        std::os::unix::fs::symlink(&real, &sym)?;
        assert!(open_writable(&sym).is_err());

        let hard = dir.path().join("hard.bin");
        fs::hard_link(&real, &hard)?;
        assert!(open_writable(&hard).is_err());

        let pending_link = sidecar(&file, ".journal.pending");
        fs::hard_link(&real, &pending_link)?;
        assert!(Storage::open(&file).is_err());
        Ok(())
    }

    #[test]
    fn journal_replay_rejects_oversized_frame_length_before_allocating() -> Result<()> {
        let (dir, file) = checkpoint()?;
        let mut header = [0u8; journal::HEADER_SIZE];
        header[..8].copy_from_slice(journal::MAGIC);
        header[8..12].copy_from_slice(&(MAX_REPLAY_FRAME_BYTES + 1).to_be_bytes());
        header[12..16].copy_from_slice(&1u32.to_be_bytes());
        let digest = journal::header_digest(&header);
        header[16..48].copy_from_slice(&digest);
        fs::write(sidecar(&file, ".journal"), header)?;

        let err = Storage::open(&file).err().expect("oversized frame must fail");
        assert!(
            err.to_string().contains("invalid mail journal length"),
            "unexpected error: {err}"
        );
        let _ = dir;
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_skips_redundant_delete_pragma_under_shared_reader() -> Result<()> {
        let (dir, file) = checkpoint()?;
        // Checkpoint is already at sequence 1 in DELETE mode; journal contains already-applied seq 1.
        Connection::open(&file)?.execute_batch(
            "PRAGMA journal_mode = DELETE;
             INSERT INTO parent VALUES (1);
             UPDATE morrow_storage SET sequence = 1 WHERE id = 1;",
        )?;
        let frame = encode_frame_bytes("test", 1, &[command("INSERT INTO parent VALUES (1)")])?;
        fs::write(sidecar(&file, ".journal"), &frame)?;
        fs::write(sidecar(&file, ".live"), b"disposable")?;

        // Hold a concurrent SHARED read lock on mail.sqlite.
        let reader = Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        reader.execute_batch("BEGIN;")?;
        let count: i64 = reader.query_row("SELECT count(*) FROM parent", [], |r| r.get(0))?;
        assert_eq!(count, 1);

        let outcome = settle_legacy_checkpoint(dir.path())?;
        assert_eq!(
            outcome,
            LegacySettlement::Settled {
                replayed_frames: 0,
                removed_sidecars: 2,
                sequence: Some(1),
            }
        );
        drop(reader);
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_converts_wal_to_delete_when_journals_are_empty() -> Result<()> {
        let (dir, file) = checkpoint()?;
        {
            let db = Connection::open(&file)?;
            let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
            assert_eq!(mode.to_ascii_lowercase(), "delete");
            db.pragma_update(None, "journal_mode", "WAL")?;
            db.execute("INSERT INTO parent VALUES (1)", [])?;
            let mode_after: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
            assert_eq!(mode_after.to_ascii_lowercase(), "wal");
        }
        // Empty legacy journal + disposable sidecar triggers the zero-length fast-path.
        fs::write(sidecar(&file, ".journal"), b"")?;
        fs::write(sidecar(&file, ".live"), b"disposable")?;

        let outcome = settle_legacy_checkpoint(dir.path())?;
        assert_eq!(
            outcome,
            LegacySettlement::Settled {
                replayed_frames: 0,
                removed_sidecars: 2,
                sequence: None,
            }
        );
        assert!(!dir.path().join("mail.sqlite-wal").exists());
        let db = Connection::open(&file)?;
        let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        assert_eq!(mode.to_ascii_lowercase(), "delete");
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_noop_when_only_native_wal_exists() -> Result<()> {
        let (dir, file) = checkpoint()?;
        let db = Connection::open(&file)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "wal_autocheckpoint", 0)?;
        db.execute("INSERT INTO parent VALUES (42)", [])?;
        assert!(
            dir.path().join("mail.sqlite-wal").exists(),
            "expected native -wal sidecar while WAL connection is open"
        );

        // Pure native -wal/-shm without any MORROWJ1 or disposable legacy sidecars must remain NoOp.
        assert_eq!(settle_legacy_checkpoint(dir.path())?, LegacySettlement::NoOp);
        assert!(dir.path().join("mail.sqlite-wal").exists());
        let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        drop(db);
        Ok(())
    }

    #[test]
    fn settle_legacy_checkpoint_checkpoints_wal_before_replaying_morrowj1() -> Result<()> {
        let (dir, file) = checkpoint()?;
        {
            let db = Connection::open(&file)?;
            db.pragma_update(None, "journal_mode", "WAL")?;
            db.pragma_update(None, "wal_autocheckpoint", 0)?;
            db.execute("INSERT INTO parent VALUES (10)", [])?;
        }
        let commands = [Command {
            sql: "INSERT INTO parent VALUES (?)".to_owned(),
            bindings: vec![vec![Value::Integer(20)]],
        }];
        let frame = journal::encode("test", 1, &commands)?;
        let mut raw = Vec::new();
        for part in frame.parts() {
            raw.extend_from_slice(part);
        }
        fs::write(sidecar(&file, ".journal"), raw)?;

        let outcome = settle_legacy_checkpoint(dir.path())?;
        assert_eq!(
            outcome,
            LegacySettlement::Settled {
                replayed_frames: 1,
                removed_sidecars: 1,
                sequence: Some(1),
            }
        );
        assert!(!dir.path().join("mail.sqlite-wal").exists());
        assert!(!sidecar(&file, ".journal").exists());
        let db = Connection::open(&file)?;
        let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        assert_eq!(mode.to_ascii_lowercase(), "delete");
        let count: i64 = db.query_row("SELECT COUNT(*) FROM parent WHERE id IN (10, 20)", [], |r| {
            r.get(0)
        })?;
        assert_eq!(count, 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn working_copy_open_rejects_symlink_directory() -> Result<()> {
        let (dir, file) = checkpoint()?;
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".morrow-storage-live"))?;
        assert!(Storage::open(&file).is_err());
        Ok(())
    }
}
