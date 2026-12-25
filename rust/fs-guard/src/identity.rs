use std::fs::{self, File};
use std::io;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::fs::OpenOptions;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::path::Path;

use crate::FsGuardError;

#[cfg(windows)]
pub(crate) const FILE_READ_ATTRIBUTES: u32 = 0x0080;
#[cfg(windows)]
pub(crate) const GENERIC_READ: u32 = 0x8000_0000;
#[cfg(windows)]
pub(crate) const GENERIC_WRITE: u32 = 0x4000_0000;
#[cfg(windows)]
pub(crate) const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
pub(crate) const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
pub(crate) const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x0010;
#[cfg(windows)]
pub(crate) const FILE_ATTRIBUTE_REPARSE_POINT: u64 = 0x0400;

/// Stable filesystem object identity (`(dev, ino)` on Unix,
/// `(volume_serial_number, file_index)` on Windows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryIdentity {
    pub dev: u64,
    pub ino: u64,
    pub birthtime_ns: i128,
}

/// File identity snapshot including size and timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    pub entry: EntryIdentity,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    pub size: u64,
}

pub fn entry_identity_from_meta(meta: &fs::Metadata) -> EntryIdentity {
    #[cfg(unix)]
    {
        EntryIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            birthtime_ns: birthtime_ns(meta),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        EntryIdentity {
            dev: 0,
            ino: 0,
            birthtime_ns: 0,
        }
    }
}

pub fn file_identity_from_meta(meta: &fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
        FileIdentity {
            entry: entry_identity_from_meta(meta),
            mtime_ns,
            ctime_ns,
            size: meta.size(),
        }
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = system_time_ns(meta.modified());
        FileIdentity {
            entry: entry_identity_from_meta(meta),
            mtime_ns,
            ctime_ns: mtime_ns,
            size: meta.len(),
        }
    }
}

#[cfg(any(unix, windows))]
fn birthtime_ns(meta: &fs::Metadata) -> i128 {
    system_time_ns(meta.created())
}

fn system_time_ns(value: io::Result<std::time::SystemTime>) -> i128 {
    value
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128)
}

#[cfg(windows)]
pub(crate) fn open_nofollow_attributes_handle(path: &Path, is_dir: bool) -> io::Result<File> {
    let flags = if is_dir {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    } else {
        FILE_FLAG_OPEN_REPARSE_POINT
    };
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(flags)
        .open(path)
}

#[cfg(windows)]
pub(crate) fn windows_entry_identity(
    meta: &fs::Metadata,
    info: &winapi_util::file::Information,
) -> EntryIdentity {
    EntryIdentity {
        dev: info.volume_serial_number(),
        ino: info.file_index(),
        birthtime_ns: birthtime_ns(meta),
    }
}

#[cfg(windows)]
pub(crate) fn windows_file_identity(
    meta: &fs::Metadata,
    info: &winapi_util::file::Information,
) -> FileIdentity {
    let mtime_ns = system_time_ns(meta.modified());
    FileIdentity {
        entry: windows_entry_identity(meta, info),
        mtime_ns,
        ctime_ns: mtime_ns,
        size: info.file_size(),
    }
}

pub fn file_identity_from_open_file(
    file: &File,
    meta: &fs::Metadata,
) -> Result<FileIdentity, FsGuardError> {
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file).map_err(|_| {
            FsGuardError::new("write-failed", "Saved file metadata could not be verified.")
        })?;
        Ok(windows_file_identity(meta, &info))
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        Ok(file_identity_from_meta(meta))
    }
}
