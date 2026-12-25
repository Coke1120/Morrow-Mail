use std::fs::{self, File};
use std::path::{Path, PathBuf};

use crate::{saved_location::FileIdentity, EntryIdentity, Error};

fn map_fs_err(err: morrow_fs_guard::FsGuardError) -> Error {
    let message = match err.code {
        "ENOENT" => "The chosen folder is not available.",
        "EACCES" => "Permission denied for the chosen folder.",
        "EEXIST" => "That name is already taken. The existing file was kept.",
        "too-large" => "File exceeds maximum allowed size.",
        "read" => "Failed to read file.",
        "saved-location-unavailable" => "The file is no longer available.",
        "destination-changed" => "The destination path changed or is not a regular single-link entry.",
        "write-failed" => "Could not save attachment.",
        _ => "Invalid filesystem path or target.",
    };
    Error::new(err.code, message)
}

fn map_entry_identity(id: morrow_fs_guard::EntryIdentity) -> EntryIdentity {
    EntryIdentity {
        #[cfg(unix)]
        dev: u64::from(id.dev as u32),
        #[cfg(not(unix))]
        dev: id.dev,
        ino: id.ino,
        birthtime_ns: id.birthtime_ns,
    }
}

fn map_file_identity(id: morrow_fs_guard::FileIdentity) -> FileIdentity {
    FileIdentity {
        entry: map_entry_identity(id.entry),
        mtime_ns: id.mtime_ns,
        ctime_ns: id.ctime_ns,
        size: id.size,
    }
}

fn to_guard_file_identity(id: &FileIdentity) -> morrow_fs_guard::FileIdentity {
    morrow_fs_guard::FileIdentity {
        entry: morrow_fs_guard::EntryIdentity {
            dev: id.entry.dev,
            ino: id.entry.ino,
            birthtime_ns: id.entry.birthtime_ns,
        },
        mtime_ns: id.mtime_ns,
        ctime_ns: id.ctime_ns,
        size: id.size,
    }
}

pub(crate) fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    morrow_fs_guard::strip_windows_verbatim(path)
}

pub fn ensure_clean_absolute_path(path: &Path) -> Result<(), Error> {
    morrow_fs_guard::ensure_clean_absolute_path(path).map_err(map_fs_err)
}

pub fn entry_identity_from_meta(meta: &fs::Metadata) -> EntryIdentity {
    map_entry_identity(morrow_fs_guard::entry_identity_from_meta(meta))
}

pub fn file_identity_from_meta(meta: &fs::Metadata) -> FileIdentity {
    map_file_identity(morrow_fs_guard::file_identity_from_meta(meta))
}

pub fn ensure_clean_dir_chain(dir: &Path) -> Result<PathBuf, Error> {
    morrow_fs_guard::ensure_clean_dir_chain(dir).map_err(map_fs_err)
}

pub fn inspect_regular_dir(dir: &Path) -> Result<(PathBuf, EntryIdentity), Error> {
    let (real, id) = morrow_fs_guard::inspect_regular_dir(dir).map_err(map_fs_err)?;
    Ok((real, map_entry_identity(id)))
}

pub fn create_private_dir_nofollow(dir: &Path) -> Result<PathBuf, Error> {
    morrow_fs_guard::create_private_dir_nofollow(dir).map_err(map_fs_err)
}

pub fn stat_regular_nofollow(path: &Path) -> Result<FileIdentity, Error> {
    morrow_fs_guard::stat_regular_nofollow(path)
        .map(map_file_identity)
        .map_err(map_fs_err)
}

pub fn open_regular_file_nofollow(path: &Path) -> Result<(File, FileIdentity), Error> {
    let (file, id) = morrow_fs_guard::open_regular_file_nofollow(path).map_err(map_fs_err)?;
    Ok((file, map_file_identity(id)))
}

pub fn read_regular_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, Error> {
    morrow_fs_guard::read_regular_file_bounded(path, max_bytes).map_err(map_fs_err)
}

pub fn write_file_nofollow_tracking_create(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    exclusive: bool,
) -> Result<(PathBuf, FileIdentity, bool), Error> {
    let (target, id, created) =
        morrow_fs_guard::write_file_nofollow_tracking_create(dir, filename, bytes, exclusive)
            .map_err(map_fs_err)?;
    Ok((target, map_file_identity(id), created))
}

pub fn write_file_nofollow(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    exclusive: bool,
) -> Result<(PathBuf, FileIdentity), Error> {
    let (target, id) =
        morrow_fs_guard::write_file_nofollow(dir, filename, bytes, exclusive)
            .map_err(map_fs_err)?;
    Ok((target, map_file_identity(id)))
}

pub fn remove_matching_regular_file(path: &Path, created: &FileIdentity) -> Result<(), Error> {
    let current = stat_regular_nofollow(path)?;
    if current.entry != created.entry {
        return Err(Error::new(
            "destination-changed",
            "File identity changed before cleanup.",
        ));
    }
    let guard_expected = to_guard_file_identity(&current);
    morrow_fs_guard::remove_matching_regular_file(path, &guard_expected).map_err(map_fs_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-fs-nofollow-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let canonical = fs::canonicalize(&dir).unwrap_or(dir);
            Self(canonical)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Ok(entries) = fs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Ok(meta) = fs::symlink_metadata(&path) {
                        let mut perms = meta.permissions();
                        if perms.readonly() {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                perms.set_mode(0o600);
                            }
                            #[cfg(windows)]
                            perms.set_readonly(false);
                            let _ = fs::set_permissions(&path, perms);
                        }
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn open_and_read_regular_file_nofollow_supports_writable_and_readonly_files() {
        let dir = TempDirGuard::new("read-write");
        let payload = b"hello-nofollow-payload";
        let (written_path, written_id) =
            write_file_nofollow(dir.path(), "payload.bin", payload, true).unwrap();
        assert_eq!(written_id.size, payload.len() as u64);

        let bounded = read_regular_file_bounded(&written_path, 64).unwrap();
        assert_eq!(bounded, payload);

        let (mut file, opened_id) = open_regular_file_nofollow(&written_path).unwrap();
        assert_eq!(opened_id.entry, written_id.entry);
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, payload);
        assert!(file.write_all(b"mutate").is_err());
        drop(file);

        let mut perms = fs::metadata(&written_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&written_path, perms).unwrap();

        let (mut ro_file, _) = open_regular_file_nofollow(&written_path).unwrap();
        let mut ro_buf = Vec::new();
        ro_file.read_to_end(&mut ro_buf).unwrap();
        assert_eq!(ro_buf, payload);
        drop(ro_file);
        assert_eq!(
            read_regular_file_bounded(&written_path, 64).unwrap(),
            payload
        );
    }

    #[test]
    fn read_regular_file_bounded_enforces_size_limit_and_rejects_hardlinks() {
        let dir = TempDirGuard::new("limits-hardlinks");
        let (file_path, _) = write_file_nofollow(dir.path(), "data.bin", b"12345", true).unwrap();

        let too_large = read_regular_file_bounded(&file_path, 4).unwrap_err();
        assert_eq!(too_large.code, "too-large");

        let hardlink_path = dir.path().join("alias.bin");
        fs::hard_link(&file_path, &hardlink_path).unwrap();
        assert!(open_regular_file_nofollow(&file_path).is_err());
        assert!(open_regular_file_nofollow(&hardlink_path).is_err());
        assert!(read_regular_file_bounded(&hardlink_path, 64).is_err());
    }

    #[test]
    fn open_regular_file_nofollow_rejects_symlinks_and_non_regular_paths() {
        let dir = TempDirGuard::new("symlinks");
        let (real_file, _) = write_file_nofollow(dir.path(), "real.txt", b"secret", true).unwrap();
        assert!(open_regular_file_nofollow(dir.path()).is_err());
        assert!(open_regular_file_nofollow(Path::new("relative.txt")).is_err());

        let link_file = dir.path().join("link.txt");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_file, &link_file).unwrap();
            assert!(open_regular_file_nofollow(&link_file).is_err());
            assert!(read_regular_file_bounded(&link_file, 64).is_err());
        }
        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_file(&real_file, &link_file) {
                Ok(()) => {
                    assert!(open_regular_file_nofollow(&link_file).is_err());
                    assert!(read_regular_file_bounded(&link_file, 64).is_err());
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(err) => panic!("unexpected symlink_file error: {err}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn w19_rust2_create_private_dir_nofollow_tightens_existing_permissive_dir() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = TempDirGuard::new("private-dir-mode");
        let precreated = dir.path().join("morrow-mail-attachments");
        fs::create_dir(&precreated).unwrap();
        fs::set_permissions(&precreated, fs::Permissions::from_mode(0o777)).unwrap();

        let real = create_private_dir_nofollow(&precreated).unwrap();
        let meta = fs::symlink_metadata(&real).unwrap();
        let mode = meta.mode() & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "existing private dir must be tightened to 0o700, got {mode:#o}"
        );
    }

    #[test]
    fn w19_rust2_deferred_truncate_preserves_raced_hardlink_and_supports_clean_overwrite() {
        let dir = TempDirGuard::new("deferred-truncate");
        let (path, _original_id, created) =
            write_file_nofollow_tracking_create(dir.path(), "report.txt", b"original-secret", true)
                .unwrap();
        assert!(created);

        let (path2, id2, created2) =
            write_file_nofollow_tracking_create(dir.path(), "report.txt", b"short", false).unwrap();
        assert!(!created2);
        assert_eq!(path2, path);
        assert_eq!(id2.size, 5);
        assert_eq!(fs::read(&path).unwrap(), b"short");

        let alias = dir.path().join("alias.txt");
        fs::hard_link(&path, &alias).unwrap();

        let err = write_file_nofollow_tracking_create(dir.path(), "alias.txt", b"x", false)
            .unwrap_err();
        assert_eq!(err.code, "destination-changed");
        assert_eq!(fs::read(&path).unwrap(), b"short");
    }

    #[test]
    fn w19_rust2_strip_windows_verbatim_handles_drive_and_unc_prefixes() {
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\C:\MorrowFixture\Mail").as_deref(),
            Some(r"C:\MorrowFixture\Mail")
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\UNC\fileserver\share\Mail")
                .as_deref(),
            Some(r"\\fileserver\share\Mail")
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\unc\fileserver\share\Mail")
                .as_deref(),
            Some(r"\\fileserver\share\Mail")
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"C:\MorrowFixture\Mail"),
            None
        );
    }
}
