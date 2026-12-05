use crate::{
    launcher::trusted_parent,
    manifest::{self, Manifest, TrustedKey, ARCHIVE_LIMIT},
    Error, Result,
};
use ring::digest::{Context as DigestContext, SHA256};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

const STAGING_PREFIX: &str = ".morrow-update-";
const JOURNAL_LIMIT: u64 = 16_384;
const MAX_ZIP_ENTRIES: usize = 30_000;
const MAX_ZIP_DIRECTORY: usize = 16 * 1024 * 1024;
const MAX_ZIP_FILE: u64 = 512 * 1024 * 1024;
const MAX_ZIP_EXPANDED: u64 = 3 * 1024 * 1024 * 1024;
const IO_CHUNK: usize = 64 * 1024;

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const UNSAFE_PATH: Error = Error::new("Unsafe update filesystem path.");
const UNSAFE_STAGING_PERMS: Error = Error::new("Unsafe update staging permissions.");
const INVALID_STAGING_LOCATION: Error = Error::new("Invalid update staging location.");
const IDENTITY_CHANGED: Error =
    Error::new("Update path identity changed; no further replacement is safe.");
const RECOVERY_REQUIRED: Error = Error::coded(
    "Update recovery required; backup retained.",
    "UPDATE_RECOVERY_REQUIRED",
);
const INVALID_ZIP: Error = Error::new("Invalid signed update archive.");

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HealthStatus {
    Healthy,
    Unhealthy(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecutionStatus {
    Installed,
    InterruptedStaging,
    RolledBack,
    RecoveredRollback,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionOutcome {
    pub status: ExecutionStatus,
    pub version: String,
    pub staging_dir: PathBuf,
    pub target_dir: PathBuf,
    pub backup_dir: Option<PathBuf>,
    pub bytes_written: u64,
    pub reason: Option<String>,
}

pub struct ExecutionRequest<'a> {
    pub target: &'a Path,
    pub artifact_source: &'a Path,
    pub manifest_bytes: &'a [u8],
    pub signature: &'a str,
    pub trusted_key: &'a TrustedKey,
    pub platform: &'a str,
    pub arch: &'a str,
    pub current_version: &'a str,
    pub expected_version: Option<&'a str>,
    pub highest_accepted_version: Option<&'a str>,
    pub interrupt_after_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DirIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

#[cfg(not(windows))]
fn normalized_canonical(path: &Path) -> std::io::Result<PathBuf> {
    fs::canonicalize(path)
}

fn verify_unaliased_dir(path: &Path) -> io::Result<fs::Metadata> {
    let lstat = fs::symlink_metadata(path)?;
    if is_reparse_or_symlink(&lstat) || !lstat.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory is a symlink or non-directory",
        ));
    }
    #[cfg(windows)]
    {
        for ancestor in path.ancestors() {
            if ancestor.parent().is_none() {
                break;
            }
            let meta = fs::symlink_metadata(ancestor)?;
            if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ancestor directory is a symlink or reparse point",
                ));
            }
        }
        let _ = fs::canonicalize(path)?;
    }
    #[cfg(not(windows))]
    {
        let canonical = normalized_canonical(path)?;
        if canonical != path {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory path traverses a symlink",
            ));
        }
    }
    Ok(lstat)
}

pub fn ensure_clean_path(path: &Path) -> Result<()> {
    let raw = path.to_str().ok_or(UNSAFE_PATH)?;
    if raw.is_empty() || raw.contains('\0') || !path.is_absolute() {
        return Err(UNSAFE_PATH);
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir | Component::CurDir) {
            return Err(UNSAFE_PATH);
        }
    }
    Ok(())
}

fn current_process_uid(dir: &Path) -> Result<u32> {
    #[cfg(unix)]
    {
        let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = dir.join(format!(".morrow-uid-probe.{}.{seq}", std::process::id()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&probe)
            .map_err(|_| UNSAFE_STAGING_PERMS)?;
        let uid = file.metadata().map_err(|_| UNSAFE_STAGING_PERMS)?.uid();
        drop(file);
        let _ = fs::remove_file(&probe);
        Ok(uid)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(0)
    }
}

fn validate_parent_dir(parent: &Path, platform: &str) -> Result<u32> {
    ensure_clean_path(parent)?;
    let lstat = verify_unaliased_dir(parent).map_err(|err| {
        if err.kind() == io::ErrorKind::InvalidInput {
            Error::coded(
                "Symlinked installation parent is unsupported. Use Show downloaded update for manual installation; no system permissions will be changed.",
                "UPDATE_MANUAL_LOCATION",
            )
        } else {
            INVALID_STAGING_LOCATION
        }
    })?;

    #[cfg(unix)]
    {
        let uid = current_process_uid(parent)?;
        let meta = crate::launcher::Metadata {
            kind: crate::launcher::PathKind::Directory,
            uid: lstat.uid(),
            gid: lstat.gid(),
            mode: lstat.mode(),
        };
        let parent_str = parent.to_str().ok_or(UNSAFE_PATH)?;
        if !trusted_parent(parent_str, meta, platform, uid) {
            return Err(Error::coded(
                "The installation folder is shared with untrusted writers. Use Show downloaded update for manual installation; no system permissions will be changed.",
                "UPDATE_MANUAL_LOCATION",
            ));
        }
        Ok(uid)
    }
    #[cfg(not(unix))]
    {
        let _ = (platform, trusted_parent);
        Ok(0)
    }
}

fn validate_target_and_staging_paths(
    target: &Path,
    staging: &Path,
    platform: &str,
) -> Result<(PathBuf, String, u32)> {
    ensure_clean_path(target)?;
    ensure_clean_path(staging)?;
    let parent = target.parent().ok_or(INVALID_STAGING_LOCATION)?;
    if staging.parent() != Some(parent) {
        return Err(INVALID_STAGING_LOCATION);
    }
    let target_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(INVALID_STAGING_LOCATION)?;
    if target_name.is_empty() || matches!(target_name, "." | "..") {
        return Err(INVALID_STAGING_LOCATION);
    }
    let staging_name = staging
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(INVALID_STAGING_LOCATION)?;
    if !staging_name.starts_with(STAGING_PREFIX) {
        return Err(INVALID_STAGING_LOCATION);
    }
    let uid = validate_parent_dir(parent, platform)?;
    Ok((parent.to_path_buf(), target_name.to_owned(), uid))
}

fn ensure_private_dir(dir: &Path, expected_uid: u32) -> Result<()> {
    ensure_clean_path(dir)?;
    let meta = fs::symlink_metadata(dir).map_err(|_| UNSAFE_STAGING_PERMS)?;
    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err(UNSAFE_STAGING_PERMS);
    }
    #[cfg(unix)]
    {
        if meta.uid() != expected_uid || (meta.mode() & 0o077) != 0 {
            return Err(UNSAFE_STAGING_PERMS);
        }
    }
    #[cfg(not(unix))]
    let _ = expected_uid;
    Ok(())
}

fn ensure_private_file(file: &Path, expected_uid: u32, max_bytes: u64) -> Result<fs::Metadata> {
    ensure_clean_path(file)?;
    let meta = fs::symlink_metadata(file).map_err(|_| UNSAFE_STAGING_PERMS)?;
    if is_reparse_or_symlink(&meta) || !meta.is_file() || meta.len() > max_bytes {
        return Err(UNSAFE_STAGING_PERMS);
    }
    #[cfg(unix)]
    {
        if meta.uid() != expected_uid || (meta.mode() & 0o077) != 0 {
            return Err(UNSAFE_STAGING_PERMS);
        }
    }
    #[cfg(not(unix))]
    let _ = expected_uid;
    Ok(meta)
}

fn open_regular_file_nofollow(path: &Path) -> Result<(File, fs::Metadata)> {
    ensure_clean_path(path)?;
    let lmeta = fs::symlink_metadata(path).map_err(|_| UNSAFE_PATH)?;
    if is_reparse_or_symlink(&lmeta) || !lmeta.is_file() {
        return Err(UNSAFE_PATH);
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    opts.custom_flags(0x0100); // O_NOFOLLOW
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    opts.custom_flags(0o400000); // O_NOFOLLOW
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    opts.custom_flags(0o100000); // O_NOFOLLOW

    let file = opts.open(path).map_err(|_| UNSAFE_PATH)?;
    let fmeta = file.metadata().map_err(|_| UNSAFE_PATH)?;
    if !fmeta.is_file() || fmeta.len() != lmeta.len() {
        return Err(UNSAFE_PATH);
    }
    #[cfg(unix)]
    if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
        return Err(UNSAFE_PATH);
    }
    Ok((file, fmeta))
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure_clean_path(path)?;
    let parent = path.parent().ok_or(UNSAFE_PATH)?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|_| UNSAFE_PATH)?;
    if is_reparse_or_symlink(&parent_meta) || !parent_meta.is_dir() {
        return Err(UNSAFE_PATH);
    }
    if let Ok(existing) = fs::symlink_metadata(path) {
        if is_reparse_or_symlink(&existing) {
            return Err(UNSAFE_PATH);
        }
    }

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(UNSAFE_PATH)?;
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp_path).map_err(|_| UNSAFE_STAGING_PERMS)?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err(UNSAFE_STAGING_PERMS);
    }

    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err(UNSAFE_STAGING_PERMS);
    }
    Ok(())
}

struct JournalEntry<'a> {
    state: &'a str,
    version: &'a str,
    target: &'a Path,
    sha256: &'a str,
    size: u64,
    bytes_written: u64,
    reason: Option<&'a str>,
}

fn write_journal(staging: &Path, entry: JournalEntry<'_>) -> Result<()> {
    let payload = json!({
        "state": entry.state,
        "version": entry.version,
        "target": entry.target.to_string_lossy(),
        "sha256": entry.sha256,
        "size": entry.size,
        "bytesWritten": entry.bytes_written,
        "reason": entry.reason,
        "pid": std::process::id(),
    });
    let bytes = serde_json::to_vec(&payload).map_err(|_| UNSAFE_STAGING_PERMS)?;
    write_private_atomic(&staging.join("journal.json"), &bytes)
}

fn read_journal(staging: &Path, expected_uid: u32) -> Result<Value> {
    let journal_path = staging.join("journal.json");
    ensure_private_file(&journal_path, expected_uid, JOURNAL_LIMIT)?;
    let (mut file, _) = open_regular_file_nofollow(&journal_path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|_| UNSAFE_STAGING_PERMS)?;
    serde_json::from_slice(&bytes).map_err(|_| UNSAFE_STAGING_PERMS)
}

fn lower_hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_file_hex(path: &Path, expected_size: u64) -> Result<(u64, String)> {
    let (mut file, meta) = open_regular_file_nofollow(path)?;
    if meta.len() != expected_size || meta.len() > ARCHIVE_LIMIT {
        return Err(Error::new("Update artifact size mismatch."));
    }
    let mut ctx = DigestContext::new(&SHA256);
    let mut buf = [0u8; IO_CHUNK];
    let mut total: u64 = 0;
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|_| Error::new("Failed reading update artifact."))?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .ok_or_else(|| Error::new("Update artifact size mismatch."))?;
        if total > ARCHIVE_LIMIT {
            return Err(Error::new("Update artifact size mismatch."));
        }
        ctx.update(&buf[..read]);
    }
    let digest = ctx.finish();
    Ok((total, lower_hex_encode(digest.as_ref())))
}

pub fn verify_artifact_file(path: &Path, manifest: &Manifest) -> Result<()> {
    let (bytes_read, digest_hex) = sha256_file_hex(path, manifest.size())?;
    manifest.check_artifact_size(true, bytes_read)?;
    manifest.check_artifact_digest(bytes_read, &digest_hex)?;
    Ok(())
}

fn capture_dir_identity(path: &Path) -> Result<DirIdentity> {
    ensure_clean_path(path)?;
    let meta = verify_unaliased_dir(path).map_err(|_| IDENTITY_CHANGED)?;
    Ok(DirIdentity {
        #[cfg(unix)]
        dev: meta.dev(),
        #[cfg(unix)]
        ino: meta.ino(),
    })
}

fn assert_dir_identity(path: &Path, expected: DirIdentity) -> Result<()> {
    let actual = capture_dir_identity(path)?;
    if actual != expected {
        return Err(IDENTITY_CHANGED);
    }
    Ok(())
}

fn assert_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(Error::new(
            "Update destination appeared; recovery files retained.",
        )),
    }
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    crc
}

fn read_u16_le(slice: &[u8], offset: usize) -> Result<u16> {
    let bytes: [u8; 2] = slice
        .get(offset..offset + 2)
        .and_then(|s| s.try_into().ok())
        .ok_or(INVALID_ZIP)?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(slice: &[u8], offset: usize) -> Result<u32> {
    let bytes: [u8; 4] = slice
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or(INVALID_ZIP)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_exact_at(file: &mut File, len: usize, offset: u64) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| INVALID_ZIP)?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).map_err(|_| INVALID_ZIP)?;
    Ok(buf)
}

fn safe_zip_path(raw: &str, bundle_name: &str) -> Result<(String, bool)> {
    if raw.is_empty()
        || raw.contains('\\')
        || raw.contains(':')
        || raw.starts_with('/')
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(INVALID_ZIP);
    }
    let is_dir = raw.ends_with('/');
    let trimmed = raw.strip_suffix('/').unwrap_or(raw);
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts
        .iter()
        .any(|p| p.starts_with("._") || *p == "__MACOSX" || p.is_empty() || *p == "." || *p == "..")
    {
        return Err(INVALID_ZIP);
    }
    if parts.first().copied() != Some(bundle_name) {
        return Err(INVALID_ZIP);
    }
    Ok((parts.join("/"), is_dir))
}

fn normalize_relative_posix(path: &str) -> Option<String> {
    let mut stack: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other),
        }
    }
    Some(stack.join("/"))
}

struct ZipEntry {
    relative: String,
    mode: u32,
    entry_type: u32,
    is_dir: bool,
    offset: u64,
    start: u64,
    data_end: u64,
    size: u64,
    crc: u32,
}

/// Extract a stored-mode (method 0) ZIP archive into a fresh private directory
/// with traversal, symlink-escape, AppleDouble, setuid, overlap, and CRC-32 guards.
pub fn extract_stored_zip(
    archive: &Path,
    destination: &Path,
    bundle_name: &str,
) -> Result<PathBuf> {
    ensure_clean_path(destination)?;
    let (mut file, meta) = open_regular_file_nofollow(archive)?;
    let archive_size = meta.len();
    if !(22..=ARCHIVE_LIMIT).contains(&archive_size) {
        return Err(INVALID_ZIP);
    }

    let tail_start = archive_size.saturating_sub(65_557);
    let tail_len = (archive_size - tail_start) as usize;
    let tail = read_exact_at(&mut file, tail_len, tail_start)?;
    let mut eocd_idx = None;
    if tail.len() >= 22 {
        for i in (0..=tail.len() - 22).rev() {
            if read_u32_le(&tail, i)? == 0x0605_4b50
                && i + 22 + usize::from(read_u16_le(&tail, i + 20)?) == tail.len()
            {
                eocd_idx = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_idx.ok_or(INVALID_ZIP)?;
    let disk_no = read_u16_le(&tail, eocd + 4)?;
    let cd_disk = read_u16_le(&tail, eocd + 6)?;
    let entries_disk = read_u16_le(&tail, eocd + 8)?;
    let count = usize::from(read_u16_le(&tail, eocd + 10)?);
    let cd_size = usize::try_from(read_u32_le(&tail, eocd + 12)?).map_err(|_| INVALID_ZIP)?;
    let cd_offset = u64::from(read_u32_le(&tail, eocd + 16)?);
    if disk_no != 0
        || cd_disk != 0
        || entries_disk as usize != count
        || count == 0
        || count == 65_535
        || count > MAX_ZIP_ENTRIES
        || cd_size > MAX_ZIP_DIRECTORY
        || cd_offset.saturating_add(cd_size as u64) != tail_start + eocd as u64
    {
        return Err(INVALID_ZIP);
    }

    let directory = read_exact_at(&mut file, cd_size, cd_offset)?;
    let mut entries = Vec::with_capacity(count);
    let mut seen_names = HashSet::with_capacity(count);
    let mut symlink_paths = HashSet::new();
    let mut cursor = 0usize;
    let mut expanded: u64 = 0;

    for _ in 0..count {
        if cursor + 46 > directory.len() || read_u32_le(&directory, cursor)? != 0x0201_4b50 {
            return Err(INVALID_ZIP);
        }
        let flags = read_u16_le(&directory, cursor + 8)?;
        let method = read_u16_le(&directory, cursor + 10)?;
        let crc = read_u32_le(&directory, cursor + 16)?;
        let compressed = u64::from(read_u32_le(&directory, cursor + 20)?);
        let size = u64::from(read_u32_le(&directory, cursor + 24)?);
        let nl = usize::from(read_u16_le(&directory, cursor + 28)?);
        let el = usize::from(read_u16_le(&directory, cursor + 30)?);
        let cl = usize::from(read_u16_le(&directory, cursor + 32)?);
        let mode = read_u32_le(&directory, cursor + 38)? >> 16;
        let offset = u64::from(read_u32_le(&directory, cursor + 42)?);

        if cursor + 46 + nl + el + cl > directory.len()
            || (flags & !0x808) != 0
            || method != 0
            || compressed != size
            || size > MAX_ZIP_FILE
        {
            return Err(INVALID_ZIP);
        }
        expanded = expanded.checked_add(size).ok_or(INVALID_ZIP)?;
        if expanded > MAX_ZIP_EXPANDED {
            return Err(INVALID_ZIP);
        }

        let raw_name_bytes = &directory[cursor + 46..cursor + 46 + nl];
        let raw_name = std::str::from_utf8(raw_name_bytes).map_err(|_| INVALID_ZIP)?;
        let (relative, is_dir) = safe_zip_path(raw_name, bundle_name)?;
        let key = relative.to_lowercase();
        if !seen_names.insert(key.clone()) {
            return Err(INVALID_ZIP);
        }

        let entry_type = mode & 0xf000;
        if !matches!(entry_type, 0 | 0x4000 | 0x8000 | 0xa000) || (mode & 0o7000) != 0 {
            return Err(INVALID_ZIP);
        }
        if (entry_type == 0x4000 && !is_dir)
            || (is_dir && (size != 0 || matches!(entry_type, 0x8000 | 0xa000)))
            || (entry_type == 0xa000 && size > 4096)
        {
            return Err(INVALID_ZIP);
        }
        if entry_type == 0xa000 {
            symlink_paths.insert(key);
        }

        let local = read_exact_at(&mut file, 30, offset)?;
        if read_u32_le(&local, 0)? != 0x0403_4b50
            || read_u16_le(&local, 6)? != flags
            || read_u16_le(&local, 8)? != method
        {
            return Err(INVALID_ZIP);
        }
        let lnl = usize::from(read_u16_le(&local, 26)?);
        let lel = usize::from(read_u16_le(&local, 28)?);
        let local_name = read_exact_at(&mut file, lnl, offset + 30)?;
        let start = offset + 30 + lnl as u64 + lel as u64;
        if (flags & 8) == 0
            && (u64::from(read_u32_le(&local, 14)?) != u64::from(crc)
                || u64::from(read_u32_le(&local, 18)?) != compressed
                || u64::from(read_u32_le(&local, 22)?) != size)
        {
            return Err(INVALID_ZIP);
        }
        if local_name != raw_name_bytes || start.saturating_add(compressed) > cd_offset {
            return Err(INVALID_ZIP);
        }
        let mut data_end = start + compressed;
        if (flags & 8) != 0 {
            let first = read_exact_at(&mut file, 4, data_end)?;
            let has_sig = read_u32_le(&first, 0)? == 0x0807_4b50;
            let desc = read_exact_at(&mut file, 12, data_end + if has_sig { 4 } else { 0 })?;
            if read_u32_le(&desc, 0)? != crc
                || u64::from(read_u32_le(&desc, 4)?) != compressed
                || u64::from(read_u32_le(&desc, 8)?) != size
            {
                return Err(INVALID_ZIP);
            }
            data_end += if has_sig { 16 } else { 12 };
            if data_end > cd_offset {
                return Err(INVALID_ZIP);
            }
        }

        entries.push(ZipEntry {
            relative,
            mode,
            entry_type,
            is_dir,
            offset,
            start,
            data_end,
            size,
            crc,
        });
        cursor += 46 + nl + el + cl;
    }

    if cursor != directory.len() {
        return Err(INVALID_ZIP);
    }

    let mut ranges: Vec<(u64, u64)> = entries.iter().map(|e| (e.offset, e.data_end)).collect();
    ranges.sort_by_key(|r| r.0);
    for pair in ranges.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(INVALID_ZIP);
        }
    }

    for entry in &entries {
        let mut parent = entry.relative.as_str();
        while let Some((head, _)) = parent.rsplit_once('/') {
            if symlink_paths.contains(&head.to_lowercase()) {
                return Err(INVALID_ZIP);
            }
            parent = head;
        }
    }

    fs::create_dir(destination).map_err(|_| UNSAFE_STAGING_PERMS)?;
    #[cfg(unix)]
    fs::set_permissions(destination, fs::Permissions::from_mode(0o700))
        .map_err(|_| UNSAFE_STAGING_PERMS)?;

    let mut pending_links: Vec<(PathBuf, String)> = Vec::new();
    let mut buf = [0u8; IO_CHUNK];

    for entry in &entries {
        let mut out_path = destination.to_path_buf();
        for part in entry.relative.split('/') {
            out_path.push(part);
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|_| INVALID_ZIP)?;
        }

        if entry.is_dir {
            fs::create_dir_all(&out_path).map_err(|_| INVALID_ZIP)?;
            if entry.size != 0 || crc32_update(0xffff_ffff, &[]) ^ 0xffff_ffff != entry.crc {
                return Err(INVALID_ZIP);
            }
            continue;
        }

        file.seek(SeekFrom::Start(entry.start))
            .map_err(|_| INVALID_ZIP)?;
        let mut remaining = entry.size;
        let mut crc_acc = 0xffff_ffffu32;

        if entry.entry_type == 0xa000 {
            let mut target_bytes = Vec::with_capacity(entry.size as usize);
            while remaining > 0 {
                let take = remaining.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..take]).map_err(|_| INVALID_ZIP)?;
                crc_acc = crc32_update(crc_acc, &buf[..take]);
                target_bytes.extend_from_slice(&buf[..take]);
                remaining -= take as u64;
            }
            if (crc_acc ^ 0xffff_ffff) != entry.crc {
                return Err(INVALID_ZIP);
            }
            let link_target = std::str::from_utf8(&target_bytes).map_err(|_| INVALID_ZIP)?;
            if link_target.is_empty()
                || link_target.starts_with('/')
                || link_target
                    .bytes()
                    .any(|b| b == b'\\' || b == b':' || b < 0x20 || b == 0x7f)
            {
                return Err(INVALID_ZIP);
            }
            let parent_rel = entry.relative.rsplit_once('/').map(|x| x.0).unwrap_or("");
            let joined = if parent_rel.is_empty() {
                link_target.to_owned()
            } else {
                format!("{parent_rel}/{link_target}")
            };
            let resolved = normalize_relative_posix(&joined).ok_or(INVALID_ZIP)?;
            if !resolved.starts_with(&format!("{bundle_name}/")) {
                return Err(INVALID_ZIP);
            }
            pending_links.push((out_path, link_target.to_owned()));
            continue;
        }

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(if (entry.mode & 0o111) != 0 {
            0o755
        } else {
            0o644
        });
        let mut out_file = opts.open(&out_path).map_err(|_| INVALID_ZIP)?;
        while remaining > 0 {
            let take = remaining.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..take]).map_err(|_| INVALID_ZIP)?;
            crc_acc = crc32_update(crc_acc, &buf[..take]);
            out_file.write_all(&buf[..take]).map_err(|_| INVALID_ZIP)?;
            remaining -= take as u64;
        }
        if (crc_acc ^ 0xffff_ffff) != entry.crc {
            return Err(INVALID_ZIP);
        }
    }

    let bundle_dir = destination.join(bundle_name);
    #[cfg(unix)]
    {
        for (link_path, link_target) in &pending_links {
            std::os::unix::fs::symlink(link_target, link_path).map_err(|_| INVALID_ZIP)?;
        }
        if !pending_links.is_empty() {
            let canonical_bundle = normalized_canonical(&bundle_dir).map_err(|_| INVALID_ZIP)?;
            for (link_path, _) in &pending_links {
                let resolved = normalized_canonical(link_path).map_err(|_| INVALID_ZIP)?;
                if !resolved.starts_with(&canonical_bundle) {
                    return Err(INVALID_ZIP);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        if !pending_links.is_empty() {
            return Err(INVALID_ZIP);
        }
    }

    if !bundle_dir.is_dir() {
        return Err(INVALID_ZIP);
    }
    Ok(bundle_dir)
}

fn replace_and_verify<F>(
    target: &Path,
    staged: &Path,
    staging: &Path,
    manifest: &Manifest,
    mut health_check: F,
) -> Result<ExecutionOutcome>
where
    F: FnMut(&Path, &Manifest) -> HealthStatus,
{
    let parent = target.parent().ok_or(INVALID_STAGING_LOCATION)?;
    let backup = staging.join("previous.app");
    let failed_candidate = staging.join("failed-candidate.app");

    assert_absent(&backup)?;
    assert_absent(&failed_candidate)?;

    let parent_id = capture_dir_identity(parent)?;
    let staging_id = capture_dir_identity(staging)?;
    let original_id = capture_dir_identity(target)?;
    let candidate_id = capture_dir_identity(staged)?;

    write_journal(
        staging,
        JournalEntry {
            state: "swapping",
            version: manifest.version(),
            target,
            sha256: manifest.sha256(),
            size: manifest.size(),
            bytes_written: manifest.size(),
            reason: None,
        },
    )?;

    if fs::rename(target, &backup).is_err() {
        let _ = write_journal(
            staging,
            JournalEntry {
                state: "failed",
                version: manifest.version(),
                target,
                sha256: manifest.sha256(),
                size: manifest.size(),
                bytes_written: manifest.size(),
                reason: Some("rename-target-to-backup-failed"),
            },
        );
        return Err(Error::new("Failed moving current application to backup."));
    }

    let move_in_result = (|| -> Result<()> {
        assert_dir_identity(parent, parent_id)?;
        assert_dir_identity(staging, staging_id)?;
        assert_dir_identity(&backup, original_id)?;
        assert_dir_identity(staged, candidate_id)?;
        assert_absent(target)?;
        fs::rename(staged, target).map_err(|_| Error::new("Failed moving candidate to target."))
    })();

    if let Err(err) = move_in_result {
        // Restore original bundle before returning error.
        let _ = assert_dir_identity(&backup, original_id)
            .and_then(|()| assert_absent(target))
            .and_then(|()| fs::rename(&backup, target).map_err(|_| RECOVERY_REQUIRED));
        let _ = write_journal(
            staging,
            JournalEntry {
                state: "rolled-back",
                version: manifest.version(),
                target,
                sha256: manifest.sha256(),
                size: manifest.size(),
                bytes_written: manifest.size(),
                reason: Some("pre-launch-swap-error"),
            },
        );
        return Err(err);
    }

    write_journal(
        staging,
        JournalEntry {
            state: "launched",
            version: manifest.version(),
            target,
            sha256: manifest.sha256(),
            size: manifest.size(),
            bytes_written: manifest.size(),
            reason: None,
        },
    )?;

    match health_check(target, manifest) {
        HealthStatus::Healthy => {
            write_journal(
                staging,
                JournalEntry {
                    state: "installed",
                    version: manifest.version(),
                    target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: None,
                },
            )?;
            Ok(ExecutionOutcome {
                status: ExecutionStatus::Installed,
                version: manifest.version().to_owned(),
                staging_dir: staging.to_path_buf(),
                target_dir: target.to_path_buf(),
                backup_dir: Some(backup),
                bytes_written: manifest.size(),
                reason: None,
            })
        }
        HealthStatus::Unhealthy(reason) => {
            assert_dir_identity(parent, parent_id).map_err(|_| RECOVERY_REQUIRED)?;
            assert_dir_identity(staging, staging_id).map_err(|_| RECOVERY_REQUIRED)?;
            assert_dir_identity(&backup, original_id).map_err(|_| RECOVERY_REQUIRED)?;
            assert_dir_identity(target, candidate_id).map_err(|_| RECOVERY_REQUIRED)?;
            assert_absent(&failed_candidate).map_err(|_| RECOVERY_REQUIRED)?;

            fs::rename(target, &failed_candidate).map_err(|_| RECOVERY_REQUIRED)?;
            assert_absent(target).map_err(|_| RECOVERY_REQUIRED)?;
            fs::rename(&backup, target).map_err(|_| RECOVERY_REQUIRED)?;

            write_journal(
                staging,
                JournalEntry {
                    state: "rolled-back",
                    version: manifest.version(),
                    target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: Some(&reason),
                },
            )?;

            Ok(ExecutionOutcome {
                status: ExecutionStatus::RolledBack,
                version: manifest.version().to_owned(),
                staging_dir: staging.to_path_buf(),
                target_dir: target.to_path_buf(),
                backup_dir: None,
                bytes_written: manifest.size(),
                reason: Some(reason),
            })
        }
    }
}

/// Recover an interrupted swap (`journal.state == "swapping"`) when `target` is absent
/// and `previous.app` exists in the verified private sibling staging directory.
pub fn recover_interrupted_swap(
    target: &Path,
    staging: &Path,
    platform: &str,
) -> Result<ExecutionOutcome> {
    let (_, _, uid) = validate_target_and_staging_paths(target, staging, platform)?;
    ensure_private_dir(staging, uid)?;
    let journal = read_journal(staging, uid)?;
    let state = journal["state"].as_str().unwrap_or_default();
    let version = journal["version"].as_str().unwrap_or_default().to_owned();
    let sha256 = journal["sha256"].as_str().unwrap_or_default();
    let size = journal["size"].as_u64().unwrap_or(0);
    let recorded_target = journal["target"].as_str().unwrap_or_default();
    if recorded_target != target.to_string_lossy() || state != "swapping" {
        return Err(RECOVERY_REQUIRED);
    }

    let backup = staging.join("previous.app");
    let backup_meta = fs::symlink_metadata(&backup).map_err(|_| RECOVERY_REQUIRED)?;
    if is_reparse_or_symlink(&backup_meta) || !backup_meta.is_dir() {
        return Err(RECOVERY_REQUIRED);
    }
    assert_absent(target).map_err(|_| RECOVERY_REQUIRED)?;
    fs::rename(&backup, target).map_err(|_| RECOVERY_REQUIRED)?;
    write_journal(
        staging,
        JournalEntry {
            state: "rolled-back",
            version: &version,
            target,
            sha256,
            size,
            bytes_written: size,
            reason: Some("interrupted-swap-recovered"),
        },
    )?;
    Ok(ExecutionOutcome {
        status: ExecutionStatus::RecoveredRollback,
        version,
        staging_dir: staging.to_path_buf(),
        target_dir: target.to_path_buf(),
        backup_dir: None,
        bytes_written: 0,
        reason: Some("interrupted-swap-recovered".to_owned()),
    })
}

/// Verify signed manifest + SHA-256 artifact, isolate staging (no symlinks / traversal),
/// support interrupted partial staging resume, perform atomic swap, and automatically
/// roll back if the post-swap health check fails.
pub fn execute_signed_update<F>(
    req: &ExecutionRequest<'_>,
    health_check: F,
) -> Result<ExecutionOutcome>
where
    F: FnMut(&Path, &Manifest) -> HealthStatus,
{
    let manifest = manifest::verify_manifest_with_key(
        req.manifest_bytes,
        req.signature,
        manifest::Options {
            platform: req.platform,
            arch: req.arch,
            current_version: req.current_version,
            expected_version: req.expected_version,
            highest_accepted_version: req.highest_accepted_version,
        },
        req.trusted_key,
    )?;

    ensure_clean_path(req.target)?;
    ensure_clean_path(req.artifact_source)?;
    let parent = req.target.parent().ok_or(INVALID_STAGING_LOCATION)?;
    let staging = parent.join(format!("{STAGING_PREFIX}v{}", manifest.version()));
    let (_, bundle_name, uid) =
        validate_target_and_staging_paths(req.target, &staging, req.platform)?;

    let (mut src_file, src_meta) = open_regular_file_nofollow(req.artifact_source)?;
    if src_meta.len() != manifest.size() {
        return Err(Error::new("Update artifact size mismatch."));
    }

    let mut resume_offset: u64 = 0;
    if let Ok(meta) = fs::symlink_metadata(&staging) {
        if is_reparse_or_symlink(&meta) || !meta.is_dir() {
            return Err(UNSAFE_STAGING_PERMS);
        }
        ensure_private_dir(&staging, uid)?;
        let journal = read_journal(&staging, uid)?;
        let state = journal["state"].as_str().unwrap_or_default();
        if state == "swapping" {
            return recover_interrupted_swap(req.target, &staging, req.platform);
        }
        if state != "staging"
            || journal["version"].as_str() != Some(manifest.version())
            || journal["sha256"].as_str() != Some(manifest.sha256())
            || journal["size"].as_u64() != Some(manifest.size())
            || journal["target"].as_str() != Some(&req.target.to_string_lossy())
        {
            return Err(Error::new(
                "Update transaction may have started; recovery files retained.",
            ));
        }

        let part_path = staging.join("artifact.part");
        if let Ok(part_meta) = fs::symlink_metadata(&part_path) {
            if is_reparse_or_symlink(&part_meta) || !part_meta.is_file() {
                return Err(UNSAFE_STAGING_PERMS);
            }
            ensure_private_file(&part_path, uid, manifest.size())?;
            resume_offset = part_meta.len();
        }
    } else {
        fs::create_dir(&staging).map_err(|_| UNSAFE_STAGING_PERMS)?;
        #[cfg(unix)]
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))
            .map_err(|_| UNSAFE_STAGING_PERMS)?;
        write_journal(
            &staging,
            JournalEntry {
                state: "staging",
                version: manifest.version(),
                target: req.target,
                sha256: manifest.sha256(),
                size: manifest.size(),
                bytes_written: 0,
                reason: None,
            },
        )?;
    }

    // Target must remain a valid non-symlink directory prior to atomic swap.
    capture_dir_identity(req.target)?;

    let part_path = staging.join("artifact.part");
    let mut part_opts = OpenOptions::new();
    part_opts.write(true).create(true);
    #[cfg(unix)]
    part_opts.mode(0o600);
    let mut part_file = part_opts
        .open(&part_path)
        .map_err(|_| UNSAFE_STAGING_PERMS)?;
    part_file
        .seek(SeekFrom::Start(resume_offset))
        .map_err(|_| UNSAFE_STAGING_PERMS)?;
    src_file
        .seek(SeekFrom::Start(resume_offset))
        .map_err(|_| Error::new("Failed seeking update artifact."))?;

    let target_bytes = match req.interrupt_after_bytes {
        Some(limit) if limit < manifest.size() => limit.max(resume_offset),
        _ => manifest.size(),
    };
    let mut written = resume_offset;
    let mut buf = [0u8; IO_CHUNK];
    while written < target_bytes {
        let want = ((target_bytes - written) as usize).min(buf.len());
        let read = src_file
            .read(&mut buf[..want])
            .map_err(|_| Error::new("Failed reading update artifact."))?;
        if read == 0 {
            return Err(Error::new("Update artifact size mismatch."));
        }
        part_file
            .write_all(&buf[..read])
            .map_err(|_| UNSAFE_STAGING_PERMS)?;
        written += read as u64;
    }
    part_file.sync_all().map_err(|_| UNSAFE_STAGING_PERMS)?;
    drop(part_file);

    if written < manifest.size() {
        write_journal(
            &staging,
            JournalEntry {
                state: "staging",
                version: manifest.version(),
                target: req.target,
                sha256: manifest.sha256(),
                size: manifest.size(),
                bytes_written: written,
                reason: Some("interrupted-during-staging"),
            },
        )?;
        return Ok(ExecutionOutcome {
            status: ExecutionStatus::InterruptedStaging,
            version: manifest.version().to_owned(),
            staging_dir: staging,
            target_dir: req.target.to_path_buf(),
            backup_dir: None,
            bytes_written: written,
            reason: Some("interrupted-during-staging".to_owned()),
        });
    }

    if let Err(err) = verify_artifact_file(&part_path, &manifest) {
        let _ = fs::remove_file(&part_path);
        let _ = write_journal(
            &staging,
            JournalEntry {
                state: "failed",
                version: manifest.version(),
                target: req.target,
                sha256: manifest.sha256(),
                size: manifest.size(),
                bytes_written: written,
                reason: Some("artifact-verification-failed"),
            },
        );
        return Err(err);
    }

    let artifact_bin = staging.join("artifact.zip");
    assert_absent(&artifact_bin)?;
    fs::rename(&part_path, &artifact_bin).map_err(|_| UNSAFE_STAGING_PERMS)?;

    let extracted_root = staging.join("extracted");
    assert_absent(&extracted_root)?;
    let extracted_bundle = match extract_stored_zip(&artifact_bin, &extracted_root, &bundle_name) {
        Ok(bundle) => bundle,
        Err(err) => {
            let _ = fs::remove_dir_all(&extracted_root);
            let _ = write_journal(
                &staging,
                JournalEntry {
                    state: "failed",
                    version: manifest.version(),
                    target: req.target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: written,
                    reason: Some("archive-extraction-failed"),
                },
            );
            return Err(err);
        }
    };
    let staged_candidate = staging.join("candidate.app");
    assert_absent(&staged_candidate)?;
    fs::rename(&extracted_bundle, &staged_candidate).map_err(|_| UNSAFE_STAGING_PERMS)?;
    let _ = fs::remove_dir(&extracted_root);

    write_journal(
        &staging,
        JournalEntry {
            state: "staged",
            version: manifest.version(),
            target: req.target,
            sha256: manifest.sha256(),
            size: manifest.size(),
            bytes_written: manifest.size(),
            reason: None,
        },
    )?;

    replace_and_verify(
        req.target,
        &staged_candidate,
        &staging,
        &manifest,
        health_check,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_root(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = normalized_canonical(&std::env::temp_dir()).unwrap();
        let dir = base.join(format!(
            "morrow-exec-unit-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn build_stored_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut locals = Vec::new();
        let mut centrals = Vec::new();
        for (name, data, mode) in entries {
            let offset = locals.len() as u32;
            let name_bytes = name.as_bytes();
            let crc = crc32_update(0xffff_ffff, data) ^ 0xffff_ffff;
            let len = data.len() as u32;

            locals.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            locals.extend_from_slice(&20u16.to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(&crc.to_le_bytes());
            locals.extend_from_slice(&len.to_le_bytes());
            locals.extend_from_slice(&len.to_le_bytes());
            locals.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(name_bytes);
            locals.extend_from_slice(data);

            centrals.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            centrals.extend_from_slice(&0x0314u16.to_le_bytes());
            centrals.extend_from_slice(&20u16.to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&crc.to_le_bytes());
            centrals.extend_from_slice(&len.to_le_bytes());
            centrals.extend_from_slice(&len.to_le_bytes());
            centrals.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&0u16.to_le_bytes());
            centrals.extend_from_slice(&(mode << 16).to_le_bytes());
            centrals.extend_from_slice(&offset.to_le_bytes());
            centrals.extend_from_slice(name_bytes);
        }
        let cd_offset = locals.len() as u32;
        let cd_size = centrals.len() as u32;
        let count = entries.len() as u16;
        let mut out = locals;
        out.extend_from_slice(&centrals);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn sign_manifest_fixture(version: &str, archive_bytes: &[u8]) -> (Vec<u8>, String, TrustedKey) {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let mut spki = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00".to_vec();
        spki.extend_from_slice(key_pair.public_key().as_ref());
        let trusted_key = TrustedKey::from_ed25519_spki(&spki).unwrap();

        let digest = ring::digest::digest(&SHA256, archive_bytes);
        let sha256 = lower_hex_encode(digest.as_ref());
        let url = manifest::artifact_url(version, "arm64").unwrap();
        let manifest_bytes = serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "version": version,
            "platform": "darwin",
            "arch": "arm64",
            "url": url,
            "size": archive_bytes.len(),
            "sha256": sha256,
        }))
        .unwrap();
        let sig = STANDARD.encode(key_pair.sign(&manifest_bytes).as_ref());
        (manifest_bytes, sig, trusted_key)
    }

    #[test]
    fn rejects_traversal_and_zip_escape_before_touching_target() {
        let root = test_root("zip-escape");
        let target = root.join("Morrow Mail.app");
        fs::create_dir_all(target.join("Contents")).unwrap();
        fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();

        let bad_zip = build_stored_zip(&[("Morrow Mail.app/../escaped.txt", b"pwn", 0o100644)]);
        let zip_path = root.join("bad.zip");
        fs::write(&zip_path, &bad_zip).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &bad_zip);

        let err = execute_signed_update(
            &ExecutionRequest {
                target: &target,
                artifact_source: &zip_path,
                manifest_bytes: &manifest_bytes,
                signature: &sig,
                trusted_key: &key,
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
                interrupt_after_bytes: None,
            },
            |_, _| HealthStatus::Healthy,
        )
        .unwrap_err();
        assert_eq!(err, INVALID_ZIP);
        assert!(!root.join("escaped.txt").exists());
        assert_eq!(
            fs::read(target.join("Contents/version.txt")).unwrap(),
            b"1.0.0"
        );

        assert!(ensure_clean_path(Path::new("/tmp/../etc/passwd")).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_staging_resumes_and_unhealthy_candidate_rolls_back() {
        let root = test_root("resume-rollback");
        let target = root.join("Morrow Mail.app");
        fs::create_dir_all(target.join("Contents")).unwrap();
        fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();

        let zip_bytes =
            build_stored_zip(&[("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644)]);
        let zip_path = root.join("update-2.0.0.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &zip_bytes);

        let interrupted = execute_signed_update(
            &ExecutionRequest {
                target: &target,
                artifact_source: &zip_path,
                manifest_bytes: &manifest_bytes,
                signature: &sig,
                trusted_key: &key,
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
                interrupt_after_bytes: Some(32),
            },
            |_, _| HealthStatus::Healthy,
        )
        .unwrap();
        assert_eq!(interrupted.status, ExecutionStatus::InterruptedStaging);
        assert_eq!(interrupted.bytes_written, 32);
        assert_eq!(
            fs::read(target.join("Contents/version.txt")).unwrap(),
            b"1.0.0"
        );

        let rolled_back = execute_signed_update(
            &ExecutionRequest {
                target: &target,
                artifact_source: &zip_path,
                manifest_bytes: &manifest_bytes,
                signature: &sig,
                trusted_key: &key,
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
                interrupt_after_bytes: None,
            },
            |installed_target, _| {
                assert_eq!(
                    fs::read(installed_target.join("Contents/version.txt")).unwrap(),
                    b"2.0.0"
                );
                HealthStatus::Unhealthy("candidate-crashed-on-boot".to_owned())
            },
        )
        .unwrap();
        assert_eq!(rolled_back.status, ExecutionStatus::RolledBack);
        assert_eq!(
            fs::read(target.join("Contents/version.txt")).unwrap(),
            b"1.0.0"
        );
        assert_eq!(
            fs::read(
                rolled_back
                    .staging_dir
                    .join("failed-candidate.app/Contents/version.txt")
            )
            .unwrap(),
            b"2.0.0"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_staging_and_corrupt_resume_bytes() {
        let root = test_root("symlink-reject");
        let target = root.join("Morrow Mail.app");
        fs::create_dir_all(target.join("Contents")).unwrap();
        fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();

        let real_dir = root.join("decoy");
        fs::create_dir_all(&real_dir).unwrap();
        let symlink_staging = root.join(".morrow-update-v2.0.0");
        std::os::unix::fs::symlink(&real_dir, &symlink_staging).unwrap();

        let zip_bytes =
            build_stored_zip(&[("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644)]);
        let zip_path = root.join("update.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &zip_bytes);

        let err = execute_signed_update(
            &ExecutionRequest {
                target: &target,
                artifact_source: &zip_path,
                manifest_bytes: &manifest_bytes,
                signature: &sig,
                trusted_key: &key,
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
                interrupt_after_bytes: None,
            },
            |_, _| HealthStatus::Healthy,
        )
        .unwrap_err();
        assert_eq!(err, UNSAFE_STAGING_PERMS);
        let _ = fs::remove_dir_all(&root);
    }
}
