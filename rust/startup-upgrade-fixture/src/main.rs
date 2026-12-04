#![forbid(unsafe_code)]

mod body_metadata;

use rusqlite::{Connection, OpenFlags};
use std::error::Error;
use std::io::{self, BufRead, Write};
use std::{fs::File, path::PathBuf};

#[cfg(unix)]
fn lock_fixture() -> Result<(PathBuf, File), Box<dyn Error>> {
    use std::env;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::path::Path;

    let target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()?
        .join("target");
    let root = env::current_dir()?.canonicalize()?;
    let run_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("startup-upgrade-"));
    let directory = fs::metadata(&root)?;
    if root.parent() != Some(target.as_path())
        || target.canonicalize()? != target
        || !run_name
            .is_some_and(|name| name.len() == 6 && name.bytes().all(|b| b.is_ascii_alphanumeric()))
        || directory.mode() & 0o077 != 0
    {
        return Err(
            "expected a private startup-upgrade fixture directory under this crate's target".into(),
        );
    }

    let check_file =
        |file: &Path, metadata: fs::Metadata| -> Result<fs::Metadata, Box<dyn Error>> {
            if !metadata.is_file()
                || metadata.nlink() != 1
                || metadata.uid() != directory.uid()
                || file.canonicalize()? != file
            {
                return Err(
                    "expected a regular, single-link fixture file inside the run directory".into(),
                );
            }
            Ok(metadata)
        };

    let marker = root.join(".morrow-startup-upgrade-fixture");
    let marker_metadata = fs::symlink_metadata(&marker)
        .map_err(|error| io::Error::new(error.kind(), format!("fixture marker: {error}")))?;
    let marker_metadata = check_file(&marker, marker_metadata)?;
    let lock = File::open(&marker)?;
    let opened = check_file(&marker, lock.metadata()?)?;
    if (opened.dev(), opened.ino()) != (marker_metadata.dev(), marker_metadata.ino()) {
        return Err("fixture marker changed during preflight".into());
    }
    lock.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "startup-upgrade fixture already has a writer",
        ),
        fs::TryLockError::Error(error) => error,
    })?;

    let file = root.join("fixture.sqlite");
    let metadata = check_file(&file, fs::symlink_metadata(&file)?)?;
    let seal = format!(
        "morrow-startup-upgrade-fixture-v1\n{}:{}\n",
        metadata.dev(),
        metadata.ino()
    );
    let mut contents = Vec::new();
    (&lock)
        .take(seal.len() as u64 + 1)
        .read_to_end(&mut contents)?;
    if contents != seal.as_bytes() {
        return Err("fixture marker does not match this copy".into());
    }

    for name in ["fixture.sqlite-wal", "fixture.sqlite-shm"] {
        let sidecar = root.join(name);
        match fs::symlink_metadata(&sidecar) {
            Ok(_) => return Err("expected a fixture without WAL or SHM sidecars".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let journal = root.join("fixture.sqlite-journal");
    match fs::symlink_metadata(&journal) {
        Ok(metadata) => {
            let size = check_file(&journal, metadata)?.len();
            if size >= 16 {
                let mut tail = [0; 8];
                fs::File::open(&journal)?.read_exact_at(&mut tail, size - 8)?;
                // SQLite's readSuperJournal uses this trailer to follow a path.
                if tail == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7] {
                    return Err(
                        "fixture journal has a possible SQLite super-journal trailer".into(),
                    );
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok((file, lock))
}

#[cfg(not(unix))]
fn lock_fixture() -> Result<(PathBuf, File), Box<dyn Error>> {
    Err("the startup-upgrade fixture requires Unix file identity checks".into())
}

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::args_os().len() != 1 {
        return Err("the startup-upgrade fixture accepts no arguments".into());
    }
    // Declare the lock first so SQLite closes before the marker is unlocked.
    let (file, _lock) = lock_fixture()?;
    let mut db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch(
        "PRAGMA trusted_schema = OFF; PRAGMA temp_store = MEMORY;
                      PRAGMA journal_mode = DELETE; PRAGMA synchronous = EXTRA;",
    )?;

    body_metadata::migrate(&mut db)?;
    let pending: i64 = db.query_row(
        "SELECT COUNT(*) FROM messages WHERE has_body IS NULL",
        [],
        |row| row.get(0),
    )?;
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    writeln!(output, "pending {pending}")?;
    let precommit =
        std::env::var_os("MORROW_STARTUP_FIXTURE_PRECOMMIT").is_some_and(|value| value == "1");
    let mut pause = |phase, changed| -> Result<(), Box<dyn Error>> {
        writeln!(output, "{phase} {changed}")?;
        output.flush()?;
        let mut reply = String::new();
        input.read_line(&mut reply)?;
        if reply != "continue\n" {
            return Err("expected the fixture harness to acknowledge the batch".into());
        }
        Ok(())
    };
    loop {
        let changed =
            body_metadata::backfill_batch(&mut db, body_metadata::SLICE, |db, changed| {
                if precommit {
                    db.cache_flush()?;
                    pause("precommit", changed)?;
                }
                Ok(())
            })?;
        if changed == 0 {
            return Ok(());
        }
        pause("batch", changed)?;
    }
}
