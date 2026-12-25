use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use rustix::fs::OFlags;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

#[cfg(not(windows))]
use crate::identity::{entry_identity_from_meta, file_identity_from_meta};
use crate::identity::{file_identity_from_open_file, EntryIdentity, FileIdentity};
#[cfg(windows)]
use crate::identity::{
    open_nofollow_attributes_handle, windows_entry_identity, windows_file_identity,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, GENERIC_READ, GENERIC_WRITE,
};
use crate::path::{
    ensure_clean_absolute_path, strip_windows_verbatim, validate_single_filename,
};
use crate::FsGuardError;

#[cfg(unix)]
pub(crate) fn unix_open_flags() -> i32 {
    (OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32
}

/// Return the current process UID without creating any filesystem probe files.
#[cfg(unix)]
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

#[cfg(windows)]
pub(crate) fn is_windows_sharing_violation(err: &io::Error) -> bool {
    err.raw_os_error() == Some(32)
}

#[cfg(windows)]
fn map_stat_nofollow_io_err(err: &io::Error) -> FsGuardError {
    if is_windows_sharing_violation(err) {
        FsGuardError::transient(
            "saved-location-unavailable",
            "The file is transiently locked.",
        )
    } else {
        FsGuardError::new(
            "saved-location-unavailable",
            "The file is no longer available.",
        )
    }
}

/// Generate a cryptographically secure lowercase hex token of `byte_len * 2` characters.
pub fn random_hex_token(byte_len: usize) -> Result<String, FsGuardError> {
    let mut buf = vec![0u8; byte_len];
    getrandom::getrandom(&mut buf).map_err(|_| {
        FsGuardError::new(
            "entropy-unavailable",
            "Cryptographic random generator failed.",
        )
    })?;
    let mut out = String::with_capacity(byte_len * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in buf {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn map_dir_io_err(err: &io::Error) -> FsGuardError {
    match err.kind() {
        io::ErrorKind::NotFound => {
            FsGuardError::new("ENOENT", "The chosen folder is not available.")
        }
        io::ErrorKind::PermissionDenied => {
            FsGuardError::new("EACCES", "Permission denied for the chosen folder.")
        }
        _ => FsGuardError::new("destination-changed", "Choose an available folder."),
    }
}

/// Verify that `dir` is an absolute, clean, non-symlink/non-reparse directory
/// and return its normalized canonical path after confirming `lstat`↔`canonicalize`
/// identity consistency.
pub fn ensure_clean_dir_chain(dir: &Path) -> Result<PathBuf, FsGuardError> {
    ensure_clean_absolute_path(dir)?;
    let lmeta = fs::symlink_metadata(dir).map_err(|err| map_dir_io_err(&err))?;
    if lmeta.file_type().is_symlink() || !lmeta.is_dir() {
        return Err(FsGuardError::new(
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
            return Err(FsGuardError::new(
                "destination-changed",
                "Choose a regular folder, not a link.",
            ));
        }
        info
    };
    let real = strip_windows_verbatim(fs::canonicalize(dir).map_err(|err| map_dir_io_err(&err))?);
    let real_meta = fs::symlink_metadata(&real).map_err(|err| map_dir_io_err(&err))?;
    if real_meta.file_type().is_symlink() || !real_meta.is_dir() {
        return Err(FsGuardError::new(
            "destination-changed",
            "Choose an available folder.",
        ));
    }
    #[cfg(unix)]
    if real_meta.dev() != lmeta.dev() || real_meta.ino() != lmeta.ino() {
        return Err(FsGuardError::new(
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
            return Err(FsGuardError::new(
                "destination-changed",
                "Choose an available folder.",
            ));
        }
        if real_info.volume_serial_number() != dir_info.volume_serial_number()
            || real_info.file_index() != dir_info.file_index()
        {
            return Err(FsGuardError::new(
                "destination-changed",
                "The destination folder changed.",
            ));
        }
    }
    Ok(real)
}

/// Inspect a directory and return its canonical path and stable `EntryIdentity`.
pub fn inspect_regular_dir(dir: &Path) -> Result<(PathBuf, EntryIdentity), FsGuardError> {
    let real = ensure_clean_dir_chain(dir)?;
    let meta = fs::symlink_metadata(&real).map_err(|err| map_dir_io_err(&err))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(FsGuardError::new(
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
            return Err(FsGuardError::new(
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
fn verify_private_dir_unix(real: &Path, expected_uid: u32) -> Result<(), FsGuardError> {
    let meta = fs::symlink_metadata(real).map_err(|err| map_dir_io_err(&err))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(FsGuardError::new(
            "destination-changed",
            "Private directory is unsafe.",
        ));
    }
    if meta.uid() != expected_uid {
        return Err(FsGuardError::new(
            "destination-changed",
            "Private directory is owned by another user.",
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        fs::set_permissions(real, fs::Permissions::from_mode(0o700)).map_err(|_| {
            FsGuardError::new(
                "destination-changed",
                "Private directory permissions could not be tightened.",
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
            return Err(FsGuardError::new(
                "destination-changed",
                "Private directory permissions are unsafe.",
            ));
        }
    }
    Ok(())
}

/// Create (if absent) and verify a private directory (`0o700` + `uid == current_uid` on Unix,
/// non-reparse regular directory on Windows).
pub fn create_private_dir_nofollow(dir: &Path) -> Result<PathBuf, FsGuardError> {
    ensure_clean_absolute_path(dir)?;
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(FsGuardError::new(
                    "destination-changed",
                    "Private directory is unsafe.",
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let parent = dir
                .parent()
                .ok_or_else(|| FsGuardError::new("invalid", "Invalid private directory path."))?;
            ensure_clean_dir_chain(parent)?;
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                builder.mode(0o700);
            }
            builder.create(dir).or_else(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(FsGuardError::new(
                        "write-failed",
                        "Could not create private directory.",
                    ))
                }
            })?;
        }
        Err(_) => {
            return Err(FsGuardError::new(
                "destination-changed",
                "Private directory is unavailable.",
            ));
        }
    }
    let (real, _) = inspect_regular_dir(dir)?;
    #[cfg(unix)]
    {
        verify_private_dir_unix(&real, current_uid())?;
    }
    Ok(real)
}

/// Stat a path without following symlinks/reparse points and verify it is a single-link regular file.
pub fn stat_regular_nofollow(path: &Path) -> Result<FileIdentity, FsGuardError> {
    ensure_clean_absolute_path(path)?;
    let meta = fs::symlink_metadata(path).map_err(|err| {
        #[cfg(windows)]
        {
            map_stat_nofollow_io_err(&err)
        }
        #[cfg(not(windows))]
        {
            let _ = err;
            FsGuardError::new(
                "saved-location-unavailable",
                "The file is no longer available.",
            )
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(FsGuardError::new(
            "saved-location-unavailable",
            "The file is not a regular file.",
        ));
    }
    #[cfg(unix)]
    if meta.nlink() != 1 {
        return Err(FsGuardError::new(
            "saved-location-unavailable",
            "The file has unexpected extra links.",
        ));
    }
    #[cfg(windows)]
    {
        let handle =
            open_nofollow_attributes_handle(path, false).map_err(|err| map_stat_nofollow_io_err(&err))?;
        let info =
            winapi_util::file::information(&handle).map_err(|err| map_stat_nofollow_io_err(&err))?;
        if (info.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
        {
            return Err(FsGuardError::new(
                "saved-location-unavailable",
                "The file is not a regular file.",
            ));
        }
        if info.number_of_links() != 1 {
            return Err(FsGuardError::new(
                "saved-location-unavailable",
                "The file has unexpected extra links.",
            ));
        }
        return Ok(windows_file_identity(&meta, &info));
    }
    #[cfg(not(windows))]
    Ok(file_identity_from_meta(&meta))
}

/// Open a regular, non-symlink, single-link file for reading without blocking on FIFOs.
pub fn open_regular_file_nofollow(path: &Path) -> Result<(File, FileIdentity), FsGuardError> {
    ensure_clean_absolute_path(path)?;
    let lmeta = fs::symlink_metadata(path)
        .map_err(|_| FsGuardError::new("invalid", "Target file is not available."))?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return Err(FsGuardError::new(
            "invalid",
            "Symbolic links and non-regular files are not allowed.",
        ));
    }
    #[cfg(unix)]
    if lmeta.nlink() != 1 {
        return Err(FsGuardError::new(
            "invalid",
            "Target file identity changed or has extra links.",
        ));
    }
    #[cfg(windows)]
    let lstat_info = {
        let attr_handle = open_nofollow_attributes_handle(path, false)
            .map_err(|_| FsGuardError::new("invalid", "Target file is not available."))?;
        let info = winapi_util::file::information(&attr_handle)
            .map_err(|_| FsGuardError::new("invalid", "Target file metadata could not be verified."))?;
        if (info.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
            || info.number_of_links() != 1
        {
            return Err(FsGuardError::new(
                "invalid",
                "Target file identity changed or has extra links.",
            ));
        }
        info
    };
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(unix_open_flags());
    }
    #[cfg(windows)]
    {
        opts.access_mode(GENERIC_READ | FILE_READ_ATTRIBUTES);
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts
        .open(path)
        .map_err(|_| FsGuardError::new("invalid", "Target file could not be opened safely."))?;
    let fmeta = file
        .metadata()
        .map_err(|_| FsGuardError::new("invalid", "Target file metadata could not be verified."))?;
    if !fmeta.is_file() || fmeta.len() != lmeta.len() {
        return Err(FsGuardError::new(
            "invalid",
            "Target file changed during open.",
        ));
    }
    #[cfg(unix)]
    if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() || fmeta.nlink() != 1 {
        return Err(FsGuardError::new(
            "invalid",
            "Target file identity changed or has extra links.",
        ));
    }
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(&file)
            .map_err(|_| FsGuardError::new("invalid", "Target file metadata could not be verified."))?;
        if (info.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
            || info.number_of_links() != 1
            || info.file_size() != lmeta.len()
            || info.volume_serial_number() != lstat_info.volume_serial_number()
            || info.file_index() != lstat_info.file_index()
        {
            return Err(FsGuardError::new(
                "invalid",
                "Target file identity changed or has extra links.",
            ));
        }
        return Ok((file, windows_file_identity(&fmeta, &info)));
    }
    #[cfg(not(windows))]
    Ok((file, file_identity_from_meta(&fmeta)))
}

/// Open a private regular file, additionally verifying Unix `uid == current_uid` and `0o077 == 0`.
pub fn open_private_file_nofollow(path: &Path) -> Result<(File, FileIdentity), FsGuardError> {
    let (file, identity) = open_regular_file_nofollow(path)?;
    #[cfg(unix)]
    {
        let meta = file.metadata().map_err(|_| {
            FsGuardError::new("invalid", "Private file metadata could not be verified.")
        })?;
        if meta.uid() != current_uid() {
            return Err(FsGuardError::new(
                "invalid",
                "Private file is owned by another user.",
            ));
        }
        if (meta.mode() & 0o077) != 0 {
            return Err(FsGuardError::new(
                "invalid",
                "Private file permissions are too permissive.",
            ));
        }
    }
    Ok((file, identity))
}

fn read_open_file_bounded(
    file: File,
    identity: &FileIdentity,
    max_bytes: usize,
) -> Result<Vec<u8>, FsGuardError> {
    if identity.size > max_bytes as u64 {
        return Err(FsGuardError::new(
            "too-large",
            "File exceeds maximum allowed size.",
        ));
    }
    let mut out = Vec::with_capacity((identity.size as usize).min(max_bytes));
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|_| FsGuardError::new("read", "Failed to read file."))?;
    if out.len() > max_bytes {
        return Err(FsGuardError::new(
            "too-large",
            "File exceeds maximum allowed size.",
        ));
    }
    Ok(out)
}

/// Read a regular non-symlink single-link file up to `max_bytes`.
pub fn read_regular_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, FsGuardError> {
    let (file, identity) = open_regular_file_nofollow(path)?;
    read_open_file_bounded(file, &identity, max_bytes)
}

/// Read a private (`0o600`, `uid == current_uid`) regular file up to `max_bytes`.
pub fn read_private_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, FsGuardError> {
    let (file, identity) = open_private_file_nofollow(path)?;
    read_open_file_bounded(file, &identity, max_bytes)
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
        opts.custom_flags(unix_open_flags());
    }
    #[cfg(windows)]
    {
        opts.access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES);
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts
}

fn stat_existing_regular_target(target: &Path) -> Result<Option<FileIdentity>, FsGuardError> {
    match fs::symlink_metadata(target) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(FsGuardError::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        )),
        Ok(_) => stat_regular_nofollow(target).map(Some).map_err(|_| {
            FsGuardError::new(
                "destination-changed",
                "Cannot overwrite a symbolic link, directory, or multi-link file.",
            )
        }),
    }
}

fn verify_existing_write_handle(
    file: &File,
    expected: &FileIdentity,
) -> Result<(), FsGuardError> {
    let fmeta = file.metadata().map_err(|_| {
        FsGuardError::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        )
    })?;
    if !fmeta.is_file() {
        return Err(FsGuardError::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        ));
    }
    #[cfg(unix)]
    if fmeta.nlink() != 1 || file_identity_from_meta(&fmeta).entry != expected.entry {
        return Err(FsGuardError::new(
            "destination-changed",
            "Cannot overwrite a symbolic link, directory, or multi-link file.",
        ));
    }
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file).map_err(|_| {
            FsGuardError::new(
                "destination-changed",
                "Cannot overwrite a symbolic link, directory, or multi-link file.",
            )
        })?;
        if (info.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0
            || info.number_of_links() != 1
            || windows_entry_identity(&fmeta, &info) != expected.entry
        {
            return Err(FsGuardError::new(
                "destination-changed",
                "Cannot overwrite a symbolic link, directory, or multi-link file.",
            ));
        }
    }
    Ok(())
}

fn map_write_open_err(err: io::Error) -> FsGuardError {
    match err.kind() {
        io::ErrorKind::AlreadyExists => FsGuardError::new(
            "EEXIST",
            "That name is already taken. The existing file was kept.",
        ),
        io::ErrorKind::NotFound => {
            FsGuardError::new("ENOENT", "The destination folder is not available.")
        }
        io::ErrorKind::PermissionDenied => {
            FsGuardError::new("EACCES", "Permission denied writing file.")
        }
        _ => FsGuardError::new("write-failed", "Could not save file."),
    }
}

/// Remove `path` only if its current `lstat` identity matches `expected` and it is still a single-link regular file.
pub fn remove_matching_regular_file(
    path: &Path,
    expected: &FileIdentity,
) -> Result<(), FsGuardError> {
    let current = stat_regular_nofollow(path)?;
    if current.entry != expected.entry {
        return Err(FsGuardError::new(
            "destination-changed",
            "File identity changed before cleanup.",
        ));
    }
    fs::remove_file(path)
        .map_err(|_| FsGuardError::new("write-failed", "Failed to remove partial file."))
}

/// RAII cleanup guard for temporary files that verifies `FileIdentity` before unlinking.
#[derive(Debug)]
pub struct TempFileGuard {
    path: PathBuf,
    identity: FileIdentity,
    armed: bool,
}

impl TempFileGuard {
    pub fn new(path: PathBuf, identity: FileIdentity) -> Self {
        Self {
            path,
            identity,
            armed: true,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_matching_regular_file(&self.path, &self.identity);
        }
    }
}

/// Write a file without following symlinks, using deferred truncation (`set_len(0)` only after
/// verifying the opened handle's single-link identity) for non-exclusive overwrites.
pub fn write_file_nofollow_tracking_create(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    exclusive: bool,
) -> Result<(PathBuf, FileIdentity, bool), FsGuardError> {
    validate_single_filename(filename)?;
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
                        .map_err(|_| FsGuardError::new("write-failed", "Could not write file."))?;
                    (existing, false)
                }
            }
        }
        Err(err) => return Err(map_write_open_err(err)),
    };

    if file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
        .is_err()
    {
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
        return Err(FsGuardError::new("write-failed", "Could not write file."));
    }

    let handle_meta = file
        .metadata()
        .map_err(|_| FsGuardError::new("write-failed", "Saved file metadata could not be verified."))?;
    let handle_id = file_identity_from_open_file(&file, &handle_meta)?;
    drop(file);

    let lstat_id = stat_regular_nofollow(&target).map_err(|_| {
        FsGuardError::new(
            "destination-changed",
            "The reviewed file path changed during save.",
        )
    })?;
    if handle_id.entry != lstat_id.entry || lstat_id.size != bytes.len() as u64 {
        return Err(FsGuardError::new(
            "destination-changed",
            "The reviewed file path changed during save.",
        ));
    }
    Ok((target, handle_id, created_new))
}

/// Write a file without following symlinks, returning its path and verified `FileIdentity`.
pub fn write_file_nofollow(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    exclusive: bool,
) -> Result<(PathBuf, FileIdentity), FsGuardError> {
    let (target, handle_id, _) =
        write_file_nofollow_tracking_create(dir, filename, bytes, exclusive)?;
    Ok((target, handle_id))
}

#[cfg(unix)]
fn sync_parent_dir_unix(dir: &Path) -> Result<(), FsGuardError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.custom_flags(unix_open_flags());
    let dir_file = opts
        .open(dir)
        .map_err(|_| FsGuardError::new("write-failed", "Could not open parent directory to sync."))?;
    dir_file
        .sync_all()
        .map_err(|_| FsGuardError::new("write-failed", "Could not sync parent directory."))?;
    Ok(())
}

/// Atomically write `bytes` to `dir/filename` via a CSPRNG temporary file (`create_new`, `0o600`,
/// `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`), `write_all`, `sync_all`, `rename`, and Unix parent
/// directory `sync_all`. On error, `TempFileGuard` verifies `FileIdentity` before unlinking.
pub fn write_file_atomic_nofollow(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<(PathBuf, FileIdentity), FsGuardError> {
    validate_single_filename(filename)?;
    let (real_dir, _) = inspect_regular_dir(dir)?;
    let target = real_dir.join(filename);
    let _ = stat_existing_regular_target(&target)?;

    let mut temp_path = None;
    let mut temp_file = None;
    for _ in 0..8 {
        let token = random_hex_token(16)?;
        let candidate = real_dir.join(format!(".{filename}.tmp-{token}"));
        match configure_write_options(true).open(&candidate) {
            Ok(file) => {
                temp_path = Some(candidate);
                temp_file = Some(file);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(map_write_open_err(err)),
        }
    }

    let (temp_path, mut file) = match (temp_path, temp_file) {
        (Some(path), Some(file)) => (path, file),
        _ => {
            return Err(FsGuardError::new(
                "write-failed",
                "Could not allocate unique temporary file.",
            ));
        }
    };

    let init_meta = file.metadata().map_err(|_| {
        FsGuardError::new(
            "write-failed",
            "Temporary file metadata could not be verified.",
        )
    })?;
    let init_id = file_identity_from_open_file(&file, &init_meta)?;
    let mut guard = TempFileGuard::new(temp_path.clone(), init_id);

    file.write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
        .map_err(|_| FsGuardError::new("write-failed", "Could not write temporary file."))?;

    let final_meta = file.metadata().map_err(|_| {
        FsGuardError::new(
            "write-failed",
            "Temporary file metadata could not be verified.",
        )
    })?;
    let final_id = file_identity_from_open_file(&file, &final_meta)?;
    drop(file);

    // Re-check target immediately before rename so we never clobber a symlink/reparse/hardlink.
    let _ = stat_existing_regular_target(&target)?;
    fs::rename(&temp_path, &target)
        .map_err(|_| FsGuardError::new("write-failed", "Could not atomically replace file."))?;
    guard.disarm();

    #[cfg(unix)]
    sync_parent_dir_unix(&real_dir)?;

    let lstat_id = stat_regular_nofollow(&target).map_err(|_| {
        FsGuardError::new(
            "destination-changed",
            "The replaced file path changed during atomic save.",
        )
    })?;
    if final_id.entry != lstat_id.entry || lstat_id.size != bytes.len() as u64 {
        return Err(FsGuardError::new(
            "destination-changed",
            "The replaced file path changed during atomic save.",
        ));
    }
    Ok((target, lstat_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::{is_unc_or_network_path, strip_windows_verbatim_str};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-fs-guard-test-{label}-{}-{seq}",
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
                            perms.set_mode(0o600);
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
    fn open_read_write_and_atomic_replace_verify_identity_and_limits() {
        let dir = TempDirGuard::new("rw-atomic");
        let payload = b"hello-morrow-fs-guard";
        let (written_path, written_id) =
            write_file_nofollow(dir.path(), "payload.bin", payload, true).unwrap();
        assert_eq!(written_id.size, payload.len() as u64);
        assert_eq!(read_regular_file_bounded(&written_path, 64).unwrap(), payload);
        assert_eq!(
            read_regular_file_bounded(&written_path, 4).unwrap_err().code,
            "too-large"
        );

        let atomic_payload = b"atomic-replacement-bytes";
        let (atomic_path, atomic_id) =
            write_file_atomic_nofollow(dir.path(), "payload.bin", atomic_payload).unwrap();
        assert_eq!(atomic_path, written_path);
        assert_ne!(atomic_id.entry.ino, 0);
        assert_eq!(atomic_id.size, atomic_payload.len() as u64);
        assert_eq!(fs::read(&atomic_path).unwrap(), atomic_payload);
    }

    #[test]
    fn rejects_symlinks_and_hardlinks() {
        let dir = TempDirGuard::new("links");
        let (real_file, _) = write_file_nofollow(dir.path(), "real.txt", b"secret", true).unwrap();
        assert!(open_regular_file_nofollow(dir.path()).is_err());
        assert!(open_regular_file_nofollow(Path::new("relative.txt")).is_err());

        let hardlink = dir.path().join("alias.txt");
        fs::hard_link(&real_file, &hardlink).unwrap();
        assert!(open_regular_file_nofollow(&real_file).is_err());
        assert!(open_regular_file_nofollow(&hardlink).is_err());
        assert!(write_file_atomic_nofollow(dir.path(), "alias.txt", b"x").is_err());
        fs::remove_file(&hardlink).unwrap();

        let link_file = dir.path().join("link.txt");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_file, &link_file).unwrap();
            assert!(open_regular_file_nofollow(&link_file).is_err());
            assert!(write_file_atomic_nofollow(dir.path(), "link.txt", b"x").is_err());
        }
        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_file(&real_file, &link_file) {
                Ok(()) => {
                    assert!(open_regular_file_nofollow(&link_file).is_err());
                    assert!(write_file_atomic_nofollow(dir.path(), "link.txt", b"x").is_err());
                }
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {}
                Err(err) => panic!("unexpected symlink_file error: {err}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_nonblock_rejects_fifo_without_blocking() {
        let dir = TempDirGuard::new("fifo");
        let fifo = dir.path().join("pipe.fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let err = open_regular_file_nofollow(&fifo).unwrap_err();
        assert_eq!(err.code, "invalid");
        assert_ne!(unix_open_flags() & (OFlags::NONBLOCK.bits() as i32), 0);
        assert_ne!(unix_open_flags() & (OFlags::NOFOLLOW.bits() as i32), 0);
        assert_ne!(unix_open_flags() & (OFlags::CLOEXEC.bits() as i32), 0);
    }

    #[cfg(unix)]
    #[test]
    fn unix_private_dir_and_file_enforce_0700_0600_and_uid() {
        let dir = TempDirGuard::new("private-mode");
        let precreated = dir.path().join("private-sub");
        fs::create_dir(&precreated).unwrap();
        fs::set_permissions(&precreated, fs::Permissions::from_mode(0o777)).unwrap();

        let real = create_private_dir_nofollow(&precreated).unwrap();
        let meta = fs::symlink_metadata(&real).unwrap();
        assert_eq!(meta.mode() & 0o077, 0);
        assert_eq!(
            verify_private_dir_unix(&real, meta.uid().wrapping_add(1))
                .unwrap_err()
                .code,
            "destination-changed"
        );

        let (secret_path, _) = write_file_nofollow(&real, "token.txt", b"tok", true).unwrap();
        assert_eq!(read_private_file_bounded(&secret_path, 32).unwrap(), b"tok");
        fs::set_permissions(&secret_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            open_private_file_nofollow(&secret_path).unwrap_err().code,
            "invalid"
        );
    }

    #[test]
    fn deferred_truncate_preserves_raced_hardlink() {
        let dir = TempDirGuard::new("deferred-truncate");
        let (path, original_id, created) =
            write_file_nofollow_tracking_create(dir.path(), "report.txt", b"original-secret", true)
                .unwrap();
        assert!(created);

        let (path2, id2, created2) =
            write_file_nofollow_tracking_create(dir.path(), "report.txt", b"short", false).unwrap();
        assert!(!created2);
        assert_eq!(path2, path);
        assert_eq!(id2.size, 5);

        let alias = dir.path().join("alias.txt");
        fs::hard_link(&path, &alias).unwrap();
        assert_eq!(
            write_file_nofollow_tracking_create(dir.path(), "alias.txt", b"x", false)
                .unwrap_err()
                .code,
            "destination-changed"
        );
        let opened = configure_write_options(false).open(&alias).unwrap();
        assert_eq!(
            verify_existing_write_handle(&opened, &original_id)
                .unwrap_err()
                .code,
            "destination-changed"
        );
        drop(opened);
        assert_eq!(fs::read(&path).unwrap(), b"short");
    }

    #[test]
    fn temp_file_guard_verifies_identity_before_cleanup() {
        let dir = TempDirGuard::new("temp-guard");
        let (path_a, id_a) = write_file_nofollow(dir.path(), "tmp-a", b"aaa", true).unwrap();
        let guard = TempFileGuard::new(path_a.clone(), id_a);
        // Simulate external replacement at the same path with a different inode/identity.
        // Create `tmp-b` while `tmp-a` still exists so filesystems that aggressively
        // reuse freed inodes cannot hand `tmp-b` the same inode as `tmp-a`.
        let (path_b, _) = write_file_nofollow(dir.path(), "tmp-b", b"bbb", true).unwrap();
        fs::remove_file(&path_a).unwrap();
        fs::rename(&path_b, &path_a).unwrap();
        drop(guard);
        // Replacement file must survive because identity did not match!
        assert_eq!(fs::read(&path_a).unwrap(), b"bbb");
    }

    #[test]
    fn windows_verbatim_and_unc_detection_are_case_insensitive() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Morrow\Mail").as_deref(),
            Some(r"C:\Morrow\Mail")
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\fileserver\share\Mail").as_deref(),
            Some(r"\\fileserver\share\Mail")
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\unc\fileserver\share\Mail").as_deref(),
            Some(r"\\fileserver\share\Mail")
        );
        assert_eq!(strip_windows_verbatim_str(r"C:\Morrow\Mail"), None);

        assert!(is_unc_or_network_path(Path::new(r"\\fileserver\share\Mail")));
        assert!(is_unc_or_network_path(Path::new(
            r"\\?\UNC\fileserver\share\Mail"
        )));
        assert!(is_unc_or_network_path(Path::new(
            r"\\?\unc\fileserver\share\Mail"
        )));
        assert!(is_unc_or_network_path(Path::new(r"//fileserver/share/Mail")));
        assert!(!is_unc_or_network_path(Path::new(r"\\?\C:\Morrow\Mail")));
        assert!(!is_unc_or_network_path(Path::new(r"C:\Morrow\Mail")));
        assert!(!is_unc_or_network_path(Path::new("/Users/alice/Mail")));
    }

    #[cfg(unix)]
    #[test]
    fn current_uid_matches_process_file_owner_without_writing_probes() {
        let dir = TempDirGuard::new("uid-no-probe");
        let (path, _) = write_file_nofollow(dir.path(), "owned.txt", b"ok", true).unwrap();
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(current_uid(), meta.uid());
    }

    #[cfg(windows)]
    #[test]
    fn windows_sharing_violation_maps_to_transient_stat_error() {
        let sharing = io::Error::from_raw_os_error(32);
        let mapped = map_stat_nofollow_io_err(&sharing);
        assert_eq!(mapped.code, "saved-location-unavailable");
        assert!(mapped.transient);

        let not_found = io::Error::new(io::ErrorKind::NotFound, "missing");
        let mapped_missing = map_stat_nofollow_io_err(&not_found);
        assert_eq!(mapped_missing.code, "saved-location-unavailable");
        assert!(!mapped_missing.transient);
    }
}
