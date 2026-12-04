#![forbid(unsafe_code)]

mod body_metadata;

use rusqlite::{Connection, OpenFlags};
use std::error::Error;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

#[cfg(unix)]
fn fixture_path() -> Result<PathBuf, Box<dyn Error>> {
    use std::env;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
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

    let file = root.join("fixture.sqlite");
    let metadata = check_file(&file, fs::symlink_metadata(&file)?)?;
    let marker = root.join(".morrow-startup-upgrade-fixture");
    let seal = format!(
        "morrow-startup-upgrade-fixture-v1\n{}:{}\n",
        metadata.dev(),
        metadata.ino()
    );
    let marker_metadata = fs::symlink_metadata(&marker)
        .map_err(|error| io::Error::new(error.kind(), format!("fixture marker: {error}")))?;
    let marker_metadata = check_file(&marker, marker_metadata)?;
    if marker_metadata.len() != seal.len() as u64 || fs::read_to_string(marker)? != seal {
        return Err("fixture marker does not match this copy".into());
    }

    // This fixture restarts at committed boundaries. Refuse pre-existing SQLite sidecars.
    for name in [
        "fixture.sqlite-journal",
        "fixture.sqlite-wal",
        "fixture.sqlite-shm",
    ] {
        let sidecar = root.join(name);
        match fs::symlink_metadata(&sidecar) {
            Ok(_) => return Err("expected a fixture without SQLite sidecars".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(file)
}

#[cfg(not(unix))]
fn fixture_path() -> Result<PathBuf, Box<dyn Error>> {
    Err("the startup-upgrade fixture requires Unix file identity checks".into())
}

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::args_os().len() != 1 {
        return Err("the startup-upgrade fixture accepts no arguments".into());
    }
    let mut db = Connection::open_with_flags(
        fixture_path()?,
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
    loop {
        let changed = body_metadata::backfill_batch(&mut db, body_metadata::SLICE)?;
        if changed == 0 {
            return Ok(());
        }
        // The harness can inspect or kill the process here, after SQLite's COMMIT.
        writeln!(output, "batch {changed}")?;
        output.flush()?;
        let mut reply = String::new();
        input.read_line(&mut reply)?;
        if reply != "continue\n" {
            return Err("expected the fixture harness to acknowledge the committed batch".into());
        }
    }
}
