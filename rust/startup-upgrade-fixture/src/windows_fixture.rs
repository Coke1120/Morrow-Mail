use crate::run_directory::{open_regular, RunDirectory, SHARE_NO_DELETE};
use cap_fs_ext::MetadataExt as _;
use cap_std::fs::{File, Metadata};
use std::{
    env, fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

const MARKER: &str = ".morrow-startup-upgrade-fixture";
const DATABASE: &str = "fixture.sqlite";
const JOURNAL: &str = "fixture.sqlite-journal";
const BACKUP: &str = "legacy-backup.sqlite";
const WAL: &str = "fixture.sqlite-wal";
const SHM: &str = "fixture.sqlite-shm";
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

pub struct FixtureLock {
    _run: RunDirectory,
    _database: File,
    _backup: File,
    _journal: File,
    _wal: File,
    _shm: File,
    _marker: fs::File,
}

fn id(metadata: Metadata) -> String {
    format!("{}:{}", metadata.dev(), metadata.ino())
}

fn marker_error(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("fixture marker: {error}"))
}

fn fixture(seal: bool) -> io::Result<(PathBuf, FixtureLock)> {
    let run = RunDirectory::open(&env::current_dir()?)?;
    let dir = &run.pinned.dir;
    let marker = || open_regular(dir, MARKER, true, seal, SHARE_NO_DELETE).map_err(marker_error);
    let acquire = |(file, metadata): (File, Metadata)| -> io::Result<_> {
        let file = file.into_std();
        file.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "startup-upgrade fixture already has a writer",
            ),
            fs::TryLockError::Error(error) => error,
        })?;
        Ok((file, metadata))
    };
    let existing = if seal {
        None
    } else {
        Some(acquire(marker()?)?)
    };

    let (mut database, database_meta) = open_regular(dir, DATABASE, false, false, SHARE_NO_DELETE)?;
    let (backup, backup_meta) = open_regular(dir, BACKUP, false, false, FILE_SHARE_READ)
        .map_err(|error| io::Error::new(error.kind(), format!("Fixture backup: {error}")))?;
    if !backup_meta.permissions().readonly()
        || backup_meta.dev() != database_meta.dev()
        || backup_meta.ino() == database_meta.ino()
    {
        return Err(io::Error::other(
            "Expected an independent read-only legacy-backup.sqlite",
        ));
    }
    let mut header = [0; 100];
    database.read_exact(&mut header)?;
    if &header[..16] != b"SQLite format 3\0" || header[18..20] != [1, 1] {
        return Err(io::Error::other("Expected a rollback-mode SQLite fixture"));
    }

    let (mut journal, journal_meta) = open_regular(dir, JOURNAL, false, false, SHARE_NO_DELETE)?;
    if seal && journal_meta.len() != 0 {
        return Err(io::Error::other("The journal must be empty before sealing"));
    }
    if journal_meta.len() >= 16 {
        let mut tail = [0; 8];
        journal.seek(SeekFrom::End(-8))?;
        journal.read_exact(&mut tail)?;
        // SQLite's readSuperJournal uses this trailer to follow a path.
        if tail == JOURNAL_MAGIC {
            return Err(io::Error::other(
                "fixture journal has a possible SQLite super-journal trailer",
            ));
        }
    }

    // Win32 SQLite treats empty sidecars as absent. Reserve both names against writes and deletion.
    let (wal, wal_meta) = open_regular(dir, WAL, false, false, FILE_SHARE_READ)?;
    let (shm, shm_meta) = open_regular(dir, SHM, false, false, FILE_SHARE_READ)?;
    if wal_meta.len() != 0 || shm_meta.len() != 0 {
        return Err(io::Error::other(
            "expected a fixture without WAL or SHM contents",
        ));
    }

    let (mut marker, marker_meta) = match existing {
        Some(locked) => locked,
        None => acquire(marker()?)?,
    };
    let expected = format!(
        "morrow-startup-upgrade-fixture-windows-v1\n{}\n",
        [
            dir.dir_metadata()?,
            marker_meta,
            database_meta,
            backup_meta,
            journal_meta,
            wal_meta,
            shm_meta
        ]
        .map(id)
        .join("\n")
    );
    if seal {
        marker.write_all(expected.as_bytes())?;
        marker.sync_all()?;
    } else {
        let mut actual = Vec::new();
        (&marker)
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut actual)?;
        if actual != expected.as_bytes() {
            return Err(io::Error::other("fixture marker does not match this copy"));
        }
    }
    Ok((
        run.path.join(DATABASE),
        FixtureLock {
            _run: run,
            _database: database,
            _backup: backup,
            _journal: journal,
            _wal: wal,
            _shm: shm,
            _marker: marker,
        },
    ))
}

pub fn seal() -> io::Result<()> {
    fixture(true).map(|_| ())
}

pub fn lock_fixture() -> io::Result<(PathBuf, FixtureLock)> {
    fixture(false)
}
