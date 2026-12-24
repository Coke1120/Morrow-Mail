use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::{saved_location::FileIdentity, EntryIdentity, Error};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::OnceLock;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

#[cfg(windows)]
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
#[cfg(windows)]
const GENERIC_READ: u32 = 0x8000_0000;
#[cfg(windows)]
const GENERIC_WRITE: u32 = 0x4000_0000;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x0010;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u64 = 0x0400;

#[cfg(unix)]
const O_NOFOLLOW_FLAG: i32 = {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        0o400000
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
        0o100000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")),
        all(
            target_os = "linux",
            any(
                target_arch = "aarch64",
                target_arch = "riscv64",
                target_arch = "loongarch64"
            )
        )
    )))]
    {
        0
    }
};

#[cfg(unix)]
const O_NONBLOCK_FLAG: i32 = {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0004
    }
    #[cfg(target_os = "linux")]
    {
        0o4000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
};

#[cfg(unix)]
const UNIX_OPEN_FLAGS: i32 = O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG;

#[cfg(unix)]
static CURRENT_UID: OnceLock<u32> = OnceLock::new();
#[cfg(unix)]
static UID_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(any(windows, test))]
fn strip_windows_verbatim_str(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix(r"\\?\")?;
    if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(br"UNC\") {
        Some(format!(r"\\{}", &rest[4..]))
    } else {
        Some(rest.to_owned())
    }
}

pub(crate) fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(stripped) = path.to_str().and_then(strip_windows_verbatim_str) {
        return PathBuf::from(stripped);
    }
    path
}

pub fn ensure_clean_absolute_path(path: &Path) -> Result<(), Error> {
    if !path.is_absolute() {
        return Err(Error::new("invalid", "Choose an absolute path."));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir | Component::CurDir) {
            return Err(Error::new(
                "invalid",
                "Relative path segments are not allowed.",
            ));
        }
    }
    Ok(())
}

pub fn entry_identity_from_meta(meta: &fs::Metadata) -> EntryIdentity {
    #[cfg(unix)]
    {
        EntryIdentity {
            dev: u64::from(meta.dev() as u32),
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
fn open_nofollow_attributes_handle(path: &Path, is_dir: bool) -> io::Result<File> {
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
fn windows_entry_identity(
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
fn windows_file_identity(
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

fn file_identity_from_open_file(file: &File, meta: &fs::Metadata) -> Result<FileIdentity, Error> {
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file).map_err(|_| {
            Error::new("write-failed", "Saved file metadata could not be verified.")
        })?;
        Ok(windows_file_identity(meta, &info))
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        Ok(file_identity_from_meta(meta))
    }
}

pub fn ensure_clean_dir_chain(dir: &Path) -> Result<PathBuf, Error> {
    ensure_clean_absolute_path(dir)?;
    let lmeta = fs::symlink_metadata(dir).map_err(|err| map_dir_io_err(&err))?;
    if lmeta.file_type().is_symlink() || !lmeta.is_dir() {
        return Err(Error::new(
            "destination-changed",
            "Choose a regular folder, not a link.",
        ));
    }
    #[cfg(windows)]
    let dir_info = {
        let dir_handle =
            open_nofollow_attributes_handle(dir, true).map_err(|err| map_dir_io_err(&err))?;
        let info =
            winapi_util::file::information(&dir_handle).map_err(|err| map_dir_io_err(&err))?;
        if (info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || (info.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) == 0
        {
            return Err(Error::new(
                "destination-changed",
                "Choose a regular folder, not a link.",
            ));
        }
        info
    };
    let real = strip_windows_verbatim(fs::canonicalize(dir).map_err(|err| map_dir_io_err(&err))?);
    let real_meta = fs::symlink_metadata(&real).map_err(|err| map_dir_io_err(&err))?;
    if real_meta.file_type().is_symlink() || !real_meta.is_dir() {
        return Err(Error::new(
            "destination-changed",
            "Choose an available folder.",
        ));
    }
    #[cfg(unix)]
    if real_meta.dev() != lmeta.dev() || real_meta.ino() != lmeta.ino() {
        return Err(Error::new(
            "destination-changed",
            "The destination folder changed.",
        ));
    }
    #[cfg(windows)]
    {
        let real_handle =
            open_nofollow_attributes_handle(&real, true).map_err(|err| map_dir_io_err(&err))?;
        let real_info =
            winapi_util::file::information(&real_handle).map_err(|err| map_dir_io_err(&err))?;
        if (real_info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || (real_info.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) == 0
        {
            return Err(Error::new(
                "destination-changed",
                "Choose an available folder.",
            ));
        }
        if real_info.volume_serial_number() != dir_info.volume_serial_number()
            || real_info.file_index() != dir_info.file_index()
        {
            return Err(Error::new(
                "destination-changed",
                "The destination folder changed.",
            ));
        }
    }
    Ok(real)
}

fn map_dir_io_err(err: &io::Error) -> Error {
    match err.kind() {
        io::ErrorKind::NotFound => Error::new("ENOENT", "The chosen folder is not available."),
        io::ErrorKind::PermissionDenied => {
            Error::new("EACCES", "Permission denied for the chosen folder.")
        }
        _ => Error::new("destination-changed", "Choose an available folder."),
    }
}

pub fn inspect_regular_dir(dir: &Path) -> Result<(PathBuf, EntryIdentity), Error> {
    let real = ensure_clean_dir_chain(dir)?;
    let meta = fs::symlink_metadata(&real).map_err(|err| map_dir_io_err(&err))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::new(
            "destination-changed",
            "Choose an available folder.",
        ));
    }
    #[cfg(windows)]
    {
        let handle =
            open_nofollow_attributes_handle(&real, true).map_err(|err| map_dir_io_err(&err))?;
        let info = winapi_util::file::information(&handle).map_err(|err| map_dir_io_err(&err))?;
        if (info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || (info.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) == 0
        {
            return Err(Error::new(
                "destination-changed",
                "Choose an available folder.",
            ));
        }
        return Ok((real, windows_entry_identity(&meta, &info)));
    }
    #[cfg(not(windows))]
    Ok((real, entry_identity_from_meta(&meta)))
}

#[cfg(unix)]
fn probe_uid_in_dir(dir: &Path) -> io::Result<u32> {
    let seq = UID_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".morrow-uid-probe-{}-{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true).mode(0o600);
    if UNIX_OPEN_FLAGS != 0 {
        opts.custom_flags(UNIX_OPEN_FLAGS);
    }
    let file = opts.open(&probe)?;
    let uid_res = file.metadata().map(|meta| meta.uid());
    drop(file);
    let _ = fs::remove_file(&probe);
    uid_res
}

#[cfg(unix)]
fn current_process_uid(parent: &Path) -> Result<u32, Error> {
    if let Some(&uid) = CURRENT_UID.get() {
        return Ok(uid);
    }
    let uid = probe_uid_in_dir(parent)
        .or_else(|_| probe_uid_in_dir(&std::env::temp_dir()))
        .map_err(|_| {
            Error::new(
                "destination-changed",
                "Temporary attachment directory ownership could not be verified.",
            )
        })?;
    let _ = CURRENT_UID.set(uid);
    Ok(uid)
}

#[cfg(unix)]
fn verify_private_dir_unix(real: &Path, expected_uid: u32) -> Result<(), Error> {
    let meta = fs::symlink_metadata(real).map_err(|err| map_dir_io_err(&err))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::new(
            "destination-changed",
            "Temporary attachment directory is unsafe.",
        ));
    }
    if meta.uid() != expected_uid {
        return Err(Error::new(
            "destination-changed",
            "Temporary attachment directory is owned by another user.",
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        fs::set_permissions(real, fs::Permissions::from_mode(0o700)).map_err(|_| {
            Error::new(
                "destination-changed",
                "Temporary attachment directory permissions could not be tightened.",
            )
        })?;
        let refreshed = fs::symlink_metadata(real).map_err(|err| map_dir_io_err(&err))?;
        if refreshed.file_type().is_symlink()
            || !refreshed.is_dir()
            || refreshed.dev() != meta.dev()
            || refreshed.ino() != meta.ino()
            || refreshed.uid() != expected_uid
            || (refreshed.mode() & 0o077) != 0
        {
            return Err(Error::new(
                "destination-changed",
                "Temporary attachment directory permissions are unsafe.",
            ));
        }
    }
    Ok(())
}

pub fn create_private_dir_nofollow(dir: &Path) -> Result<PathBuf, Error> {
    ensure_clean_absolute_path(dir)?;
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::new(
                    "destination-changed",
                    "Temporary attachment directory is unsafe.",
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let parent = dir
                .parent()
                .ok_or_else(|| Error::new("invalid", "Invalid temporary path."))?;
            ensure_clean_dir_chain(parent)?;
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir).or_else(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(Error::new(
                        "write-failed",
                        "Could not create attachment directory.",
                    ))
                }
            })?;
        }
        Err(_) => {
            return Err(Error::new(
                "destination-changed",
                "Temporary attachment directory is unavailable.",
            ));
        }
    }
    let (real, _) = inspect_regular_dir(dir)?;
    #[cfg(unix)]
    {
        let probe_parent = real.parent().unwrap_or(&real);
        let expected_uid = current_process_uid(probe_parent)?;
        verify_private_dir_unix(&real, expected_uid)?;
    }
    Ok(real)
}

pub fn stat_regular_nofollow(path: &Path) -> Result<FileIdentity, Error> {
    ensure_clean_absolute_path(path)?;
    let meta = fs::symlink_metadata(path).map_err(|_| {
        Error::new(
            "saved-location-unavailable",
            "The file is no longer available.",
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Error::new(
            "saved-location-unavailable",
            "The file is not a regular file.",
        ));
    }
    #[cfg(unix)]
    if meta.nlink() != 1 {
        return Err(Error::new(
            "saved-location-unavailable",
            "The file has unexpected extra links.",
        ));
    }
    #[cfg(windows)]
    {
        let handle = open_nofollow_attributes_handle(path, false).map_err(|_| {
            Error::new(
                "saved-location-unavailable",
                "The file is no longer available.",
            )
        })?;
        let info = winapi_util::file::information(&handle).map_err(|_| {
            Error::new(
                "saved-location-unavailable",
                "The file is no longer available.",
            )
        })?;
        if (info.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
        {
            return Err(Error::new(
                "saved-location-unavailable",
                "The file is not a regular file.",
            ));
        }
        if info.number_of_links() != 1 {
            return Err(Error::new(
                "saved-location-unavailable",
                "The file has unexpected extra links.",
            ));
        }
        return Ok(windows_file_identity(&meta, &info));
    }
    #[cfg(not(windows))]
    Ok(file_identity_from_meta(&meta))
}

pub fn open_regular_file_nofollow(path: &Path) -> Result<(File, FileIdentity), Error> {
    ensure_clean_absolute_path(path)?;
    let lmeta = fs::symlink_metadata(path)
        .map_err(|_| Error::new("invalid", "Target file is not available."))?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return Err(Error::new("invalid", "Symbolic links are not allowed."));
    }
    #[cfg(unix)]
    if lmeta.nlink() != 1 {
        return Err(Error::new(
            "invalid",
            "Target file identity changed or has extra links.",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    if UNIX_OPEN_FLAGS != 0 {
        opts.custom_flags(UNIX_OPEN_FLAGS);
    }
    #[cfg(windows)]
    {
        opts.access_mode(GENERIC_READ | FILE_READ_ATTRIBUTES);
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts
        .open(path)
        .map_err(|_| Error::new("invalid", "Target file could not be opened safely."))?;
    let fmeta = file
        .metadata()
        .map_err(|_| Error::new("invalid", "Target file metadata could not be verified."))?;
    if !fmeta.is_file() || fmeta.len() != lmeta.len() {
        return Err(Error::new("invalid", "Target file changed during open."));
    }
    #[cfg(unix)]
    if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() || fmeta.nlink() != 1 {
        return Err(Error::new(
            "invalid",
            "Target file identity changed or has extra links.",
        ));
    }
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(&file)
            .map_err(|_| Error::new("invalid", "Target file metadata could not be verified."))?;
        if (info.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
            || info.number_of_links() != 1
            || info.file_size() != lmeta.len()
        {
            return Err(Error::new(
                "invalid",
                "Target file identity changed or has extra links.",
            ));
        }
        return Ok((file, windows_file_identity(&fmeta, &info)));
    }
    #[cfg(not(windows))]
    Ok((file, file_identity_from_meta(&fmeta)))
}

pub fn read_regular_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, Error> {
    let (file, identity) = open_regular_file_nofollow(path)?;
    if identity.size > max_bytes as u64 {
        return Err(Error::new(
            "too-large",
            "File exceeds maximum allowed size.",
        ));
    }
    let mut out = Vec::with_capacity((identity.size as usize).min(max_bytes));
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|_| Error::new("read", "Failed to read file."))?;
    if out.len() > max_bytes {
        return Err(Error::new(
            "too-large",
            "File exceeds maximum allowed size.",
        ));
    }
    Ok(out)
}

fn configure_write_options(create_new: bool) -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.write(true);
    if create_new {
        opts.create_new(true);
    }
    #[cfg(unix)]
    {
        opts.mode(0o600);
        if UNIX_OPEN_FLAGS != 0 {
            opts.custom_flags(UNIX_OPEN_FLAGS);
        }
    }
    #[cfg(windows)]
    {
        opts.access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES);
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts
}

fn stat_existing_regular_target(target: &Path) -> Result<Option<FileIdentity>, Error> {
    match fs::symlink_metadata(target) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Error::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        )),
        Ok(_) => stat_regular_nofollow(target).map(Some).map_err(|_| {
            Error::new(
                "destination-changed",
                "Cannot overwrite a symbolic link, directory, or multi-link file.",
            )
        }),
    }
}

fn verify_existing_write_handle(file: &File, expected: &FileIdentity) -> Result<(), Error> {
    let fmeta = file.metadata().map_err(|_| {
        Error::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        )
    })?;
    if !fmeta.is_file() {
        return Err(Error::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        ));
    }
    #[cfg(unix)]
    if fmeta.nlink() != 1 || file_identity_from_meta(&fmeta).entry != expected.entry {
        return Err(Error::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        ));
    }
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file).map_err(|_| {
            Error::new(
                "destination-changed",
                "Cannot overwrite a symbolic link, directory, or multi-link file.",
            )
        })?;
        if (info.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
            || info.number_of_links() != 1
            || windows_entry_identity(&fmeta, &info) != expected.entry
        {
            return Err(Error::new(
                "destination-changed",
                "Cannot overwrite a symbolic link, directory, or multi-link file.",
            ));
        }
    }
    Ok(())
}

fn map_write_open_err(err: io::Error) -> Error {
    match err.kind() {
        io::ErrorKind::AlreadyExists => Error::new(
            "EEXIST",
            "That name is already taken. The existing file was kept.",
        ),
        io::ErrorKind::NotFound => Error::new("ENOENT", "The destination folder is not available."),
        io::ErrorKind::PermissionDenied => {
            Error::new("EACCES", "Permission denied writing attachment.")
        }
        _ => Error::new("write-failed", "Could not save attachment."),
    }
}

pub fn write_file_nofollow_tracking_create(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    exclusive: bool,
) -> Result<(PathBuf, FileIdentity, bool), Error> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains(['/', '\\', '\0'])
    {
        return Err(Error::new("invalid", "Invalid destination filename."));
    }
    let (real_dir, _) = inspect_regular_dir(dir)?;
    let target = real_dir.join(filename);
    if !exclusive {
        let _ = stat_existing_regular_target(&target)?;
    }

    let (mut file, created_new) = match configure_write_options(true).open(&target) {
        Ok(file) => (file, true),
        Err(err) if !exclusive && err.kind() == io::ErrorKind::AlreadyExists => {
            match stat_existing_regular_target(&target)? {
                None => {
                    let file = configure_write_options(true)
                        .open(&target)
                        .map_err(map_write_open_err)?;
                    (file, true)
                }
                Some(existing_id) => {
                    let existing = configure_write_options(false)
                        .open(&target)
                        .map_err(map_write_open_err)?;
                    verify_existing_write_handle(&existing, &existing_id)?;
                    existing
                        .set_len(0)
                        .map_err(|_| Error::new("write-failed", "Could not write attachment."))?;
                    (existing, false)
                }
            }
        }
        Err(err) => return Err(map_write_open_err(err)),
    };

    if file.write_all(bytes).and_then(|()| file.flush()).is_err() {
        let handle_id = if created_new {
            file.metadata()
                .ok()
                .and_then(|m| file_identity_from_open_file(&file, &m).ok())
        } else {
            None
        };
        drop(file);
        if let Some(id) = handle_id {
            let _ = remove_matching_regular_file(&target, &id);
        }
        return Err(Error::new("write-failed", "Could not write attachment."));
    }

    let handle_meta = file
        .metadata()
        .map_err(|_| Error::new("write-failed", "Saved file metadata could not be verified."))?;
    let handle_id = file_identity_from_open_file(&file, &handle_meta)?;
    drop(file);

    let lstat_id = stat_regular_nofollow(&target).map_err(|_| {
        Error::new(
            "destination-changed",
            "The reviewed file path changed during save.",
        )
    })?;
    if handle_id.entry != lstat_id.entry || lstat_id.size != bytes.len() as u64 {
        return Err(Error::new(
            "destination-changed",
            "The reviewed file path changed during save.",
        ));
    }
    Ok((target, handle_id, created_new))
}

pub fn write_file_nofollow(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    exclusive: bool,
) -> Result<(PathBuf, FileIdentity), Error> {
    let (target, handle_id, _) =
        write_file_nofollow_tracking_create(dir, filename, bytes, exclusive)?;
    Ok((target, handle_id))
}

pub fn remove_matching_regular_file(path: &Path, created: &FileIdentity) -> Result<(), Error> {
    let current = stat_regular_nofollow(path)?;
    if current.entry != created.entry {
        return Err(Error::new(
            "destination-changed",
            "File identity changed before cleanup.",
        ));
    }
    fs::remove_file(path).map_err(|_| Error::new("write-failed", "Failed to remove partial file."))
}

#[cfg(test)]
mod tests {
    use super::*;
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
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {}
                Err(err) => panic!("unexpected symlink_file error: {err}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn w19_rust2_create_private_dir_nofollow_tightens_existing_permissive_dir() {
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

        let foreign_err = verify_private_dir_unix(&real, meta.uid().wrapping_add(1)).unwrap_err();
        assert_eq!(foreign_err.code, "destination-changed");
    }

    #[test]
    fn w19_rust2_deferred_truncate_preserves_raced_hardlink_and_supports_clean_overwrite() {
        let dir = TempDirGuard::new("deferred-truncate");
        let (path, original_id, created) =
            write_file_nofollow_tracking_create(dir.path(), "report.txt", b"original-secret", true)
                .unwrap();
        assert!(created);

        // Clean non-exclusive overwrite truncates to shorter content cleanly.
        let (path2, id2, created2) =
            write_file_nofollow_tracking_create(dir.path(), "report.txt", b"short", false).unwrap();
        assert!(!created2);
        assert_eq!(path2, path);
        assert_eq!(id2.size, 5);
        assert_eq!(fs::read(&path).unwrap(), b"short");

        // Raced hardlink opened without O_TRUNC must be rejected by verify_existing_write_handle
        // without truncating the underlying file.
        let alias = dir.path().join("alias.txt");
        fs::hard_link(&path, &alias).unwrap();

        let err = write_file_nofollow_tracking_create(dir.path(), "alias.txt", b"x", false)
            .unwrap_err();
        assert_eq!(err.code, "destination-changed");
        assert_eq!(fs::read(&path).unwrap(), b"short");

        let opened = configure_write_options(false).open(&alias).unwrap();
        let handle_err = verify_existing_write_handle(&opened, &original_id).unwrap_err();
        assert_eq!(handle_err.code, "destination-changed");
        drop(opened);
        assert_eq!(
            fs::read(&path).unwrap(),
            b"short",
            "opening without O_TRUNC must not truncate a hardlinked target before verification"
        );
    }

    #[test]
    fn w19_rust2_strip_windows_verbatim_handles_drive_and_unc_prefixes() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\MorrowFixture\Mail").as_deref(),
            Some(r"C:\MorrowFixture\Mail")
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\fileserver\share\Mail").as_deref(),
            Some(r"\\fileserver\share\Mail")
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\unc\fileserver\share\Mail").as_deref(),
            Some(r"\\fileserver\share\Mail")
        );
        assert_eq!(strip_windows_verbatim_str(r"C:\MorrowFixture\Mail"), None);
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly",
            target_os = "linux"
        ))]
        assert_ne!(O_NONBLOCK_FLAG, 0);
    }
}
