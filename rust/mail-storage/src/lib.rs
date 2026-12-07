#![forbid(unsafe_code)]

//! Local SQLite working copy backed by the Electron-compatible MORROWJ1 journal.

mod journal;

pub use rusqlite::types::Value;

use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{params_from_iter, types::ToSqlOutput, Connection, Params, Row};
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const MAX_SEQUENCE: u64 = 9_007_199_254_740_991;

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
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(&dir)?;
                if !metadata.is_dir() {
                    return Err(invalid("invalid mail storage working directory").into());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(invalid("mail storage working directory is not private").into());
                    }
                }
                for name in WORKING_FILES {
                    let file = dir.join(name);
                    if regular_file(&file)? {
                        fs::remove_file(file)?;
                    }
                }
            }
            Err(error) => return Err(error.into()),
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
        Ok(meta) if meta.is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Err(invalid("mail storage file has multiple hard links"));
                }
            }
            Ok(true)
        }
        Ok(_) => Err(invalid("mail storage requires a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn open_writable(path: &Path) -> io::Result<File> {
    regular_file(path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn authorize(context: AuthContext<'_>, own_sql: bool) -> Authorization {
    use AuthAction::*;
    match context.action {
        Attach { .. } | Detach { .. } | Savepoint { .. } | Unknown { .. } => Authorization::Deny,
        Transaction { .. } | Pragma { .. } if !own_sql => Authorization::Deny,
        Insert { table_name }
        | Delete { table_name }
        | Update { table_name, .. }
        | CreateTrigger { table_name, .. }
        | DropTable { table_name }
        | AlterTable { table_name, .. }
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
            .filter(|path| !path.as_os_str().is_empty());
        let profile = parent.unwrap_or_else(|| Path::new(".")).canonicalize()?;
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
        fs::copy(&checkpoint, &live)?;
        let db = Connection::open(&live)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        db.pragma_update(None, "journal_mode", "DELETE")?;
        db.pragma_update(None, "foreign_keys", true)?;
        let (generation, sequence) = db.query_row(
            "SELECT generation, sequence FROM morrow_storage WHERE id = 1",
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
            journal::replay(&mut storage, &mut File::open(pending_path)?, false)?;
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
        self.own_sql.store(true, Ordering::Relaxed);
        let result = self.db.execute(sql, params);
        self.own_sql.store(false, Ordering::Relaxed);
        Ok(result?)
    }

    fn apply(&mut self, sequence: u64, execute: impl FnOnce(&Self) -> Result<()>) -> Result<()> {
        self.system_sql("BEGIN", [])?;
        let result = (|| -> Result<()> {
            execute(self)?;
            let updated = self.system_sql(
                "UPDATE morrow_storage SET sequence = ? WHERE id = 1",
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
}
