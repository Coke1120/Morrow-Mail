use crate::{
    inflate,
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
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;

const STAGING_PREFIX: &str = ".morrow-update-";
const PRE_SWAP_FAILURE_REASONS: &[&str] = &[
    "artifact-verification-failed",
    "archive-extraction-failed",
    "candidate-staging-failed",
];
const PRE_SWAP_STAGING_FILES: &[&str] = &["journal.json", "artifact.part", "artifact.zip"];
const PRE_SWAP_STAGING_DIRS: &[&str] = &["extracted"];
const SWAP_TRACE_ENTRIES: &[&str] = &[
    "previous.app",
    "failed-candidate.app",
    "candidate.app",
    "receipt.json",
    "candidate.pid",
];
const POST_STAGING_SWAP_TRACES: &[&str] = &[
    "previous.app",
    "failed-candidate.app",
    "receipt.json",
    "candidate.pid",
];
const MAX_CLEANUP_DEPTH: usize = 64;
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
const RECOVERY_LOCKED: Error =
    Error::new("Update transaction may have started; recovery files retained.");
const INVALID_ZIP: Error = Error::new("Invalid signed update archive.");
pub const MANUAL_TRUST_MESSAGE: &str = "macOS has not approved this update for automatic installation. Use Show downloaded update to review it in Finder and follow macOS security prompts.";
const MACOS_APP_ID: &str = "com.coke1120.morrow-mail";
#[cfg(target_os = "macos")]
const COMMAND_OUTPUT_LIMIT: u64 = 1024 * 1024;
const SPCTL_TIMEOUT_MS: u64 = 30_000;
const TOOL_TIMEOUT_MS: u64 = 60_000;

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
        let _ = normalized_canonical(path)?;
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

#[cfg(unix)]
fn current_process_uid(dir: &Path) -> Result<u32> {
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".morrow-uid-probe.{}.{seq}", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
        .map_err(|_| UNSAFE_STAGING_PERMS)?;
    let uid_res = file.metadata().map(|meta| meta.uid());
    drop(file);
    let _ = fs::remove_file(&probe);
    uid_res.map_err(|_| UNSAFE_STAGING_PERMS)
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
        let meta = crate::launcher::Metadata {
            kind: crate::launcher::PathKind::Directory,
            uid: lstat.uid(),
            gid: lstat.gid(),
            mode: lstat.mode(),
        };
        let parent_str = parent.to_str().ok_or(UNSAFE_PATH)?;
        // Reject untrusted group/world-writable parents before creating any probe file.
        if (meta.mode & 0o022) != 0 && !trusted_parent(parent_str, meta, platform, 0) {
            return Err(Error::coded(
                "The installation folder is shared with untrusted writers. Use Show downloaded update for manual installation; no system permissions will be changed.",
                "UPDATE_MANUAL_LOCATION",
            ));
        }
        let uid = current_process_uid(parent)?;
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
        let _ = (lstat, platform, trusted_parent);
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
        if meta.uid() != expected_uid || (meta.mode() & 0o077) != 0 || meta.nlink() != 1 {
            return Err(UNSAFE_STAGING_PERMS);
        }
    }
    #[cfg(not(unix))]
    let _ = expected_uid;
    Ok(meta)
}

fn create_private_dir_0700(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|_| UNSAFE_STAGING_PERMS)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| UNSAFE_STAGING_PERMS)?;
    Ok(())
}

fn apply_nofollow_flags(opts: &mut OpenOptions) {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    opts.custom_flags(0x0100 | 0x0004); // O_NOFOLLOW | O_NONBLOCK
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    opts.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ))]
    opts.custom_flags(0o100000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    #[cfg(windows)]
    opts.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
}

pub(crate) fn open_regular_file_nofollow(path: &Path) -> Result<(File, fs::Metadata)> {
    ensure_clean_path(path)?;
    let lmeta = fs::symlink_metadata(path).map_err(|_| UNSAFE_PATH)?;
    if is_reparse_or_symlink(&lmeta) || !lmeta.is_file() {
        return Err(UNSAFE_PATH);
    }
    #[cfg(unix)]
    if lmeta.nlink() != 1 {
        return Err(UNSAFE_PATH);
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    apply_nofollow_flags(&mut opts);

    let file = opts.open(path).map_err(|_| UNSAFE_PATH)?;
    let fmeta = file.metadata().map_err(|_| UNSAFE_PATH)?;
    if is_reparse_or_symlink(&fmeta) || !fmeta.is_file() || fmeta.len() != lmeta.len() {
        return Err(UNSAFE_PATH);
    }
    #[cfg(unix)]
    if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() || fmeta.nlink() != 1 {
        return Err(UNSAFE_PATH);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if fmeta.creation_time() != lmeta.creation_time() {
            return Err(UNSAFE_PATH);
        }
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
    let (file, fmeta) = open_regular_file_nofollow(&journal_path)?;
    #[cfg(unix)]
    if fmeta.uid() != expected_uid || (fmeta.mode() & 0o077) != 0 || fmeta.nlink() != 1 {
        return Err(UNSAFE_STAGING_PERMS);
    }
    #[cfg(not(unix))]
    let _ = fmeta;
    let mut bytes = Vec::with_capacity(JOURNAL_LIMIT as usize + 1);
    file.take(JOURNAL_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNSAFE_STAGING_PERMS)?;
    if bytes.len() as u64 > JOURNAL_LIMIT {
        return Err(UNSAFE_STAGING_PERMS);
    }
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
    #[cfg(not(unix))]
    let _ = meta;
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

fn contains_unsafe_zip_control_or_bidi(text: &str) -> bool {
    text.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{061c}'
                    | '\u{200e}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            )
    })
}

fn safe_zip_path(raw: &str, bundle_name: &str) -> Result<(String, bool)> {
    if raw.is_empty()
        || raw.contains('\\')
        || raw.contains(':')
        || raw.starts_with('/')
        || contains_unsafe_zip_control_or_bidi(raw)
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
    #[cfg(unix)]
    mode: u32,
    entry_type: u32,
    is_dir: bool,
    method: u16,
    offset: u64,
    start: u64,
    compressed: u64,
    data_end: u64,
    size: u64,
    crc: u32,
}

struct CrcWriter<W> {
    inner: W,
    crc: u32,
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc = crc32_update(self.crc, &buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Extract a stored-mode (method 0) or deflated (method 8) ZIP archive into a fresh private directory
/// with traversal, symlink-escape, AppleDouble, setuid, overlap, bounded DEFLATE, and CRC-32 guards.
pub fn extract_zip(archive: &Path, destination: &Path, bundle_name: &str) -> Result<PathBuf> {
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

        let allowed_flags = if method == 8 { 0x80e } else { 0x808 };
        if cursor + 46 + nl + el + cl > directory.len()
            || (flags & !allowed_flags) != 0
            || !matches!(method, 0 | 8)
            || (method == 0 && compressed != size)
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
            #[cfg(unix)]
            mode,
            entry_type,
            is_dir,
            method,
            offset,
            start,
            compressed,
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

    create_private_dir_0700(destination)?;

    let extract_res = (|| -> Result<PathBuf> {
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
                if entry.method == 8 {
                    file.seek(SeekFrom::Start(entry.start))
                        .map_err(|_| INVALID_ZIP)?;
                    inflate::inflate_raw_bounded(&mut file, entry.compressed, 0)
                        .map_err(|_| INVALID_ZIP)?;
                }
                continue;
            }

            file.seek(SeekFrom::Start(entry.start))
                .map_err(|_| INVALID_ZIP)?;

            if entry.entry_type == 0xa000 {
                let target_bytes = if entry.method == 8 {
                    let bytes =
                        inflate::inflate_raw_bounded(&mut file, entry.compressed, entry.size)
                            .map_err(|_| INVALID_ZIP)?;
                    let crc_acc = crc32_update(0xffff_ffff, &bytes);
                    if (crc_acc ^ 0xffff_ffff) != entry.crc {
                        return Err(INVALID_ZIP);
                    }
                    bytes
                } else {
                    let mut remaining = entry.size;
                    let mut crc_acc = 0xffff_ffffu32;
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
                    target_bytes
                };

                let link_target = std::str::from_utf8(&target_bytes).map_err(|_| INVALID_ZIP)?;
                if link_target.is_empty()
                    || link_target.starts_with('/')
                    || link_target.contains('\\')
                    || link_target.contains(':')
                    || contains_unsafe_zip_control_or_bidi(link_target)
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

            if entry.method == 8 {
                let mut crc_writer = CrcWriter {
                    inner: &mut out_file,
                    crc: 0xffff_ffff,
                };
                let written = inflate::inflate_raw_bounded_to_writer(
                    &mut file,
                    entry.compressed,
                    entry.size,
                    &mut crc_writer,
                )
                .map_err(|_| INVALID_ZIP)?;
                if written != entry.size || (crc_writer.crc ^ 0xffff_ffff) != entry.crc {
                    return Err(INVALID_ZIP);
                }
            } else {
                let mut remaining = entry.size;
                let mut crc_acc = 0xffff_ffffu32;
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
        }

        let bundle_dir = destination.join(bundle_name);
        #[cfg(unix)]
        {
            for (link_path, link_target) in &pending_links {
                std::os::unix::fs::symlink(link_target, link_path).map_err(|_| INVALID_ZIP)?;
            }
            if !pending_links.is_empty() {
                let canonical_bundle =
                    normalized_canonical(&bundle_dir).map_err(|_| INVALID_ZIP)?;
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
    })();

    if extract_res.is_err() {
        let _ = cleanup_unswapped_path_nofollow(destination);
    }
    extract_res
}

/// Backward-compatible alias for `extract_zip` supporting stored (method 0) and deflated (method 8) archives.
pub fn extract_stored_zip(
    archive: &Path,
    destination: &Path,
    bundle_name: &str,
) -> Result<PathBuf> {
    extract_zip(archive, destination, bundle_name)
}

fn replace_and_verify<F>(
    target: &Path,
    staged: &Path,
    staging: &Path,
    manifest: &Manifest,
    health_check: F,
) -> Result<ExecutionOutcome>
where
    F: FnMut(&Path, &Manifest) -> HealthStatus,
{
    replace_and_verify_with_rename(
        target,
        staged,
        staging,
        manifest,
        health_check,
        |from, to| fs::rename(from, to),
    )
}

fn replace_and_verify_with_rename<F, R>(
    target: &Path,
    staged: &Path,
    staging: &Path,
    manifest: &Manifest,
    mut health_check: F,
    mut rename_fn: R,
) -> Result<ExecutionOutcome>
where
    F: FnMut(&Path, &Manifest) -> HealthStatus,
    R: FnMut(&Path, &Path) -> io::Result<()>,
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

    if rename_fn(target, &backup).is_err() {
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
        rename_fn(staged, target).map_err(|_| Error::new("Failed moving candidate to target."))
    })();

    if let Err(err) = move_in_result {
        // Restore original bundle before returning error; retain "swapping" if rollback fails.
        let rollback_res = assert_dir_identity(parent, parent_id)
            .and_then(|()| assert_dir_identity(staging, staging_id))
            .and_then(|()| assert_dir_identity(&backup, original_id))
            .and_then(|()| assert_absent(target))
            .and_then(|()| rename_fn(&backup, target).map_err(|_| RECOVERY_REQUIRED));
        if rollback_res.is_ok() {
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
        let _ = write_journal(
            staging,
            JournalEntry {
                state: "swapping",
                version: manifest.version(),
                target,
                sha256: manifest.sha256(),
                size: manifest.size(),
                bytes_written: manifest.size(),
                reason: Some("pre-launch-rollback-failed"),
            },
        );
        return Err(RECOVERY_REQUIRED);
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

            write_journal(
                staging,
                JournalEntry {
                    state: "swapping",
                    version: manifest.version(),
                    target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: Some("rollback-in-progress"),
                },
            )
            .map_err(|_| RECOVERY_REQUIRED)?;

            rename_fn(target, &failed_candidate).map_err(|_| RECOVERY_REQUIRED)?;
            assert_absent(target).map_err(|_| RECOVERY_REQUIRED)?;
            rename_fn(&backup, target).map_err(|_| RECOVERY_REQUIRED)?;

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

fn is_journal_tmp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(".journal.json.") else {
        return false;
    };
    let Some(middle) = rest.strip_suffix(".tmp") else {
        return false;
    };
    let Some((pid, seq)) = middle.split_once('.') else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
}

fn remove_regular_file_nofollow(path: &Path, expected_uid: u32) -> Result<()> {
    ensure_clean_path(path).map_err(|_| UNSAFE_STAGING_PERMS)?;
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) || !meta.is_file() {
                return Err(UNSAFE_STAGING_PERMS);
            }
            #[cfg(unix)]
            if meta.uid() != expected_uid || meta.nlink() != 1 {
                return Err(UNSAFE_STAGING_PERMS);
            }
            #[cfg(not(unix))]
            let _ = expected_uid;
            fs::remove_file(path).map_err(|_| UNSAFE_STAGING_PERMS)
        }
        Err(_) => Err(UNSAFE_STAGING_PERMS),
    }
}

fn cleanup_unswapped_tree_nofollow_inner(dir: &Path, depth: usize) -> Result<()> {
    if depth >= MAX_CLEANUP_DEPTH {
        return Err(UNSAFE_STAGING_PERMS);
    }
    for entry in fs::read_dir(dir).map_err(|_| UNSAFE_STAGING_PERMS)? {
        let entry = entry.map_err(|_| UNSAFE_STAGING_PERMS)?;
        let child_path = entry.path();
        let meta = fs::symlink_metadata(&child_path).map_err(|_| UNSAFE_STAGING_PERMS)?;
        if is_reparse_or_symlink(&meta) {
            #[cfg(windows)]
            return Err(UNSAFE_STAGING_PERMS);
            #[cfg(not(windows))]
            {
                // Internal relative bundle symlinks are unlinked without following targets.
                fs::remove_file(&child_path).map_err(|_| UNSAFE_STAGING_PERMS)?;
                continue;
            }
        }
        if meta.is_dir() {
            cleanup_unswapped_tree_nofollow_inner(&child_path, depth + 1)?;
        } else if meta.is_file() {
            fs::remove_file(&child_path).map_err(|_| UNSAFE_STAGING_PERMS)?;
        } else {
            return Err(UNSAFE_STAGING_PERMS);
        }
    }
    fs::remove_dir(dir).map_err(|_| UNSAFE_STAGING_PERMS)
}

fn cleanup_unswapped_path_nofollow(path: &Path) -> Result<()> {
    ensure_clean_path(path).map_err(|_| UNSAFE_STAGING_PERMS)?;
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) {
                return Err(UNSAFE_STAGING_PERMS);
            }
            if meta.is_dir() {
                cleanup_unswapped_tree_nofollow_inner(path, 0)
            } else if meta.is_file() {
                fs::remove_file(path).map_err(|_| UNSAFE_STAGING_PERMS)
            } else {
                Err(UNSAFE_STAGING_PERMS)
            }
        }
        Err(_) => Err(UNSAFE_STAGING_PERMS),
    }
}

fn remove_unswapped_tree_nofollow(root: &Path, expected_uid: u32) -> Result<()> {
    ensure_clean_path(root).map_err(|_| UNSAFE_STAGING_PERMS)?;
    let meta = fs::symlink_metadata(root).map_err(|_| UNSAFE_STAGING_PERMS)?;
    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err(UNSAFE_STAGING_PERMS);
    }
    #[cfg(unix)]
    if meta.uid() != expected_uid {
        return Err(UNSAFE_STAGING_PERMS);
    }
    remove_unswapped_tree_nofollow_inner(root, expected_uid, 0)
}

fn remove_unswapped_tree_nofollow_inner(dir: &Path, expected_uid: u32, depth: usize) -> Result<()> {
    if depth >= MAX_CLEANUP_DEPTH {
        return Err(UNSAFE_STAGING_PERMS);
    }
    #[cfg(not(unix))]
    let _ = expected_uid;
    for entry in fs::read_dir(dir).map_err(|_| UNSAFE_STAGING_PERMS)? {
        let entry = entry.map_err(|_| UNSAFE_STAGING_PERMS)?;
        let child_path = entry.path();
        let meta = fs::symlink_metadata(&child_path).map_err(|_| UNSAFE_STAGING_PERMS)?;
        #[cfg(unix)]
        if meta.uid() != expected_uid {
            return Err(UNSAFE_STAGING_PERMS);
        }
        if is_reparse_or_symlink(&meta) {
            #[cfg(windows)]
            return Err(UNSAFE_STAGING_PERMS);
            #[cfg(not(windows))]
            {
                // Internal relative bundle symlinks are unlinked without following targets.
                fs::remove_file(&child_path).map_err(|_| UNSAFE_STAGING_PERMS)?;
                continue;
            }
        }
        if meta.is_dir() {
            remove_unswapped_tree_nofollow_inner(&child_path, expected_uid, depth + 1)?;
        } else if meta.is_file() {
            fs::remove_file(&child_path).map_err(|_| UNSAFE_STAGING_PERMS)?;
        } else {
            return Err(UNSAFE_STAGING_PERMS);
        }
    }
    fs::remove_dir(dir).map_err(|_| UNSAFE_STAGING_PERMS)
}

struct StagingInspectOutcome {
    staging_id: DirIdentity,
    has_part: bool,
    has_post_part_residual: bool,
    tmp_files: Vec<PathBuf>,
}

fn inspect_active_staging_dir(staging: &Path, uid: u32) -> Result<StagingInspectOutcome> {
    ensure_private_dir(staging, uid)?;
    let staging_id = capture_dir_identity(staging)?;

    for entry_name in POST_STAGING_SWAP_TRACES {
        match fs::symlink_metadata(staging.join(entry_name)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(meta) if is_reparse_or_symlink(&meta) => return Err(UNSAFE_STAGING_PERMS),
            Ok(_) | Err(_) => return Err(RECOVERY_LOCKED),
        }
    }

    let mut has_part = false;
    let mut has_post_part_residual = false;
    let mut tmp_files = Vec::new();
    for entry in fs::read_dir(staging).map_err(|_| UNSAFE_STAGING_PERMS)? {
        let entry = entry.map_err(|_| UNSAFE_STAGING_PERMS)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Err(RECOVERY_LOCKED);
        };
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path).map_err(|_| UNSAFE_STAGING_PERMS)?;
        if is_reparse_or_symlink(&meta) {
            return Err(UNSAFE_STAGING_PERMS);
        }
        #[cfg(unix)]
        if meta.uid() != uid || (meta.is_file() && meta.nlink() != 1) {
            return Err(UNSAFE_STAGING_PERMS);
        }
        match name {
            "journal.json" => {
                if !meta.is_file() {
                    return Err(UNSAFE_STAGING_PERMS);
                }
            }
            "artifact.part" => {
                if !meta.is_file() {
                    return Err(UNSAFE_STAGING_PERMS);
                }
                has_part = true;
            }
            "artifact.zip" => {
                if !meta.is_file() {
                    return Err(UNSAFE_STAGING_PERMS);
                }
                has_post_part_residual = true;
            }
            "extracted" | "candidate.app" => {
                if !meta.is_dir() {
                    return Err(UNSAFE_STAGING_PERMS);
                }
                has_post_part_residual = true;
            }
            _ if is_journal_tmp_name(name) => {
                if !meta.is_file() || meta.len() > JOURNAL_LIMIT {
                    return Err(UNSAFE_STAGING_PERMS);
                }
                tmp_files.push(entry_path);
            }
            _ => return Err(RECOVERY_LOCKED),
        }
    }

    #[cfg(not(unix))]
    let _ = uid;
    assert_dir_identity(staging, staging_id)?;
    Ok(StagingInspectOutcome {
        staging_id,
        has_part,
        has_post_part_residual,
        tmp_files,
    })
}

fn verify_pre_swap_failed_staging(
    staging: &Path,
    journal: &Value,
    manifest: &Manifest,
    target: &Path,
    uid: u32,
) -> Result<bool> {
    if journal["state"].as_str() != Some("failed")
        || journal["version"].as_str() != Some(manifest.version())
        || journal["target"].as_str() != Some(&target.to_string_lossy())
    {
        return Ok(false);
    }

    let Some(reason) = journal["reason"].as_str() else {
        return Ok(false);
    };
    if !PRE_SWAP_FAILURE_REASONS.contains(&reason) {
        return Ok(false);
    }

    for entry_name in SWAP_TRACE_ENTRIES {
        match fs::symlink_metadata(staging.join(entry_name)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(meta) if is_reparse_or_symlink(&meta) => return Err(UNSAFE_STAGING_PERMS),
            Ok(_) | Err(_) => return Ok(false),
        }
    }

    let entries = fs::read_dir(staging).map_err(|_| UNSAFE_STAGING_PERMS)?;
    for entry in entries {
        let entry = entry.map_err(|_| UNSAFE_STAGING_PERMS)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Ok(false);
        };
        let meta = fs::symlink_metadata(entry.path()).map_err(|_| UNSAFE_STAGING_PERMS)?;
        if is_reparse_or_symlink(&meta) {
            return Err(UNSAFE_STAGING_PERMS);
        }
        #[cfg(unix)]
        if meta.uid() != uid || (meta.is_file() && meta.nlink() != 1) {
            return Err(UNSAFE_STAGING_PERMS);
        }
        if PRE_SWAP_STAGING_FILES.contains(&name) {
            if !meta.is_file() {
                return Err(UNSAFE_STAGING_PERMS);
            }
        } else if PRE_SWAP_STAGING_DIRS.contains(&name) {
            if !meta.is_dir() {
                return Err(UNSAFE_STAGING_PERMS);
            }
        } else if is_journal_tmp_name(name) {
            if !meta.is_file() || meta.len() > JOURNAL_LIMIT {
                return Err(UNSAFE_STAGING_PERMS);
            }
        } else {
            return Ok(false);
        }
    }

    #[cfg(not(unix))]
    let _ = uid;
    Ok(true)
}

fn reset_staging_entries(
    staging: &Path,
    target: &Path,
    manifest: &Manifest,
    uid: u32,
    staging_id: DirIdentity,
    tmp_files: &[PathBuf],
    cleanup_dirs: &[&str],
) -> Result<()> {
    assert_dir_identity(staging, staging_id)?;
    for tmp_path in tmp_files {
        remove_regular_file_nofollow(tmp_path, uid)?;
    }
    for name in ["artifact.part", "artifact.zip"] {
        remove_regular_file_nofollow(&staging.join(name), uid)?;
    }
    for dir_name in cleanup_dirs {
        let dir_path = staging.join(dir_name);
        match fs::symlink_metadata(&dir_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => remove_unswapped_tree_nofollow(&dir_path, uid)?,
            Err(_) => return Err(UNSAFE_STAGING_PERMS),
        }
    }
    assert_dir_identity(staging, staging_id)?;
    write_journal(
        staging,
        JournalEntry {
            state: "staging",
            version: manifest.version(),
            target,
            sha256: manifest.sha256(),
            size: manifest.size(),
            bytes_written: 0,
            reason: None,
        },
    )
}

fn reset_pre_swap_staging(
    staging: &Path,
    target: &Path,
    manifest: &Manifest,
    uid: u32,
) -> Result<()> {
    let staging_id = capture_dir_identity(staging)?;
    let mut tmp_files = Vec::new();
    for entry in fs::read_dir(staging).map_err(|_| UNSAFE_STAGING_PERMS)? {
        let entry = entry.map_err(|_| UNSAFE_STAGING_PERMS)?;
        let file_name = entry.file_name();
        if let Some(name) = file_name.to_str() {
            if is_journal_tmp_name(name) {
                tmp_files.push(entry.path());
            }
        }
    }
    reset_staging_entries(
        staging,
        target,
        manifest,
        uid,
        staging_id,
        &tmp_files,
        &["extracted"],
    )
}

fn record_pre_swap_failure(
    staging: &Path,
    manifest: &Manifest,
    target: &Path,
    bytes_written: u64,
    reason: &str,
    cleanup_paths: &[&Path],
) {
    for path in cleanup_paths {
        let _ = cleanup_unswapped_path_nofollow(path);
    }
    let _ = write_journal(
        staging,
        JournalEntry {
            state: "failed",
            version: manifest.version(),
            target,
            sha256: manifest.sha256(),
            size: manifest.size(),
            bytes_written,
            reason: Some(reason),
        },
    );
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
    let mut part_lmeta: Option<fs::Metadata> = None;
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
        if state == "failed" {
            // Only clear provably pre-swap failures; post-swap or ambiguous failures keep the lock.
            if !verify_pre_swap_failed_staging(&staging, &journal, &manifest, req.target, uid)? {
                return Err(RECOVERY_LOCKED);
            }
            capture_dir_identity(req.target)?;
            reset_pre_swap_staging(&staging, req.target, &manifest, uid)?;
        } else if state != "staging"
            || journal["version"].as_str() != Some(manifest.version())
            || journal["sha256"].as_str() != Some(manifest.sha256())
            || journal["size"].as_u64() != Some(manifest.size())
            || journal["target"].as_str() != Some(&req.target.to_string_lossy())
        {
            return Err(RECOVERY_LOCKED);
        } else {
            capture_dir_identity(req.target)?;
            let inspected = inspect_active_staging_dir(&staging, uid)?;
            if inspected.has_post_part_residual {
                reset_staging_entries(
                    &staging,
                    req.target,
                    &manifest,
                    uid,
                    inspected.staging_id,
                    &inspected.tmp_files,
                    &["extracted", "candidate.app"],
                )?;
            } else {
                assert_dir_identity(&staging, inspected.staging_id)?;
                for tmp_path in &inspected.tmp_files {
                    remove_regular_file_nofollow(tmp_path, uid)?;
                }
                if inspected.has_part {
                    let part_path = staging.join("artifact.part");
                    let meta = ensure_private_file(&part_path, uid, manifest.size())?;
                    resume_offset = meta.len();
                    part_lmeta = Some(meta);
                }
            }
        }
    } else {
        create_private_dir_0700(&staging)?;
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
    let mut part_file = if let Some(expected_meta) = part_lmeta {
        let mut part_opts = OpenOptions::new();
        part_opts.write(true);
        apply_nofollow_flags(&mut part_opts);
        let file = part_opts
            .open(&part_path)
            .map_err(|_| UNSAFE_STAGING_PERMS)?;
        let fmeta = file.metadata().map_err(|_| UNSAFE_STAGING_PERMS)?;
        if is_reparse_or_symlink(&fmeta) || !fmeta.is_file() || fmeta.len() != resume_offset {
            return Err(UNSAFE_STAGING_PERMS);
        }
        #[cfg(unix)]
        if fmeta.dev() != expected_meta.dev()
            || fmeta.ino() != expected_meta.ino()
            || fmeta.uid() != uid
            || (fmeta.mode() & 0o077) != 0
            || fmeta.nlink() != 1
        {
            return Err(UNSAFE_STAGING_PERMS);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            if fmeta.creation_time() != expected_meta.creation_time() {
                return Err(UNSAFE_STAGING_PERMS);
            }
        }
        #[cfg(not(any(unix, windows)))]
        let _ = expected_meta;
        file
    } else {
        let mut part_opts = OpenOptions::new();
        part_opts.write(true).create_new(true);
        #[cfg(unix)]
        part_opts.mode(0o600);
        part_opts
            .open(&part_path)
            .map_err(|_| UNSAFE_STAGING_PERMS)?
    };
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
        record_pre_swap_failure(
            &staging,
            &manifest,
            req.target,
            written,
            "artifact-verification-failed",
            &[&part_path],
        );
        return Err(err);
    }

    let artifact_bin = staging.join("artifact.zip");
    assert_absent(&artifact_bin)?;
    if fs::rename(&part_path, &artifact_bin).is_err() {
        record_pre_swap_failure(
            &staging,
            &manifest,
            req.target,
            written,
            "candidate-staging-failed",
            &[&part_path],
        );
        return Err(UNSAFE_STAGING_PERMS);
    }

    let extracted_root = staging.join("extracted");
    assert_absent(&extracted_root)?;
    let extracted_bundle = match extract_zip(&artifact_bin, &extracted_root, &bundle_name) {
        Ok(bundle) => bundle,
        Err(err) => {
            record_pre_swap_failure(
                &staging,
                &manifest,
                req.target,
                written,
                "archive-extraction-failed",
                &[&extracted_root, &artifact_bin],
            );
            return Err(err);
        }
    };
    let staged_candidate = staging.join("candidate.app");
    assert_absent(&staged_candidate)?;
    if fs::rename(&extracted_bundle, &staged_candidate).is_err() {
        record_pre_swap_failure(
            &staging,
            &manifest,
            req.target,
            written,
            "candidate-staging-failed",
            &[&extracted_root, &artifact_bin],
        );
        return Err(UNSAFE_STAGING_PERMS);
    }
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandOutcome {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait CommandRunner {
    fn run(&mut self, program: &str, args: &[&str], timeout_ms: u64) -> Result<CommandOutcome>;
}

#[cfg(target_os = "macos")]
struct OsCommandRunner;

#[cfg(target_os = "macos")]
fn read_bounded_stream<R: Read>(mut reader: R) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = reader
        .by_ref()
        .take(COMMAND_OUTPUT_LIMIT + 1)
        .read_to_end(&mut out);
    out.truncate(COMMAND_OUTPUT_LIMIT as usize);
    out
}

#[cfg(target_os = "macos")]
impl CommandRunner for OsCommandRunner {
    fn run(&mut self, program: &str, args: &[&str], timeout_ms: u64) -> Result<CommandOutcome> {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        for key in ["HOME", "TMPDIR", "LANG", "LC_ALL"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|_| Error::new("Failed invoking macOS verification tool."))?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_handle = std::thread::spawn(move || {
            stdout_pipe.map(read_bounded_stream).unwrap_or_default()
        });
        let err_handle = std::thread::spawn(move || {
            stderr_pipe.map(read_bounded_stream).unwrap_or_default()
        });

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let stdout = out_handle.join().unwrap_or_default();
                    let stderr = err_handle.join().unwrap_or_default();
                    return Ok(CommandOutcome {
                        exit_code: status.code(),
                        signal: status.signal(),
                        timed_out: false,
                        stdout,
                        stderr,
                    });
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Ok(CommandOutcome {
                            exit_code: None,
                            signal: None,
                            timed_out: true,
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::new("Failed waiting for macOS verification tool."));
                }
            }
        }
    }
}

/// Classify `spctl --assess` result: only exit 0 or an explicit non-timed-out/non-signaled exit 3 is tolerated;
/// timeouts, signals, or any other exit status fail closed with `UPDATE_MANUAL_TRUST`.
pub fn classify_spctl_outcome(outcome: &CommandOutcome) -> Result<()> {
    if !outcome.timed_out
        && outcome.signal.is_none()
        && matches!(outcome.exit_code, Some(0 | 3))
    {
        return Ok(());
    }
    Err(Error::coded(MANUAL_TRUST_MESSAGE, "UPDATE_MANUAL_TRUST"))
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.is_empty() || hex.len() > 32_768 || (hex.len() & 1) != 0 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for idx in (0..bytes.len()).step_by(2) {
        let hi = hex_nibble(bytes[idx])?;
        let lo = hex_nibble(bytes[idx + 1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn is_valid_quarantine_hex(hex: &str) -> bool {
    let Some(raw) = decode_hex_bytes(hex) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return false;
    };
    let Some(flags) = text.split(';').next() else {
        return false;
    };
    (4..=8).contains(&flags.len()) && flags.bytes().all(|b| b.is_ascii_hexdigit())
}

fn synthesize_quarantine_hex(now_epoch_secs: u64) -> String {
    let raw = format!("0081;{now_epoch_secs:08x};Morrow Mail;");
    lower_hex_encode(raw.as_bytes())
}

fn read_quarantine_hex<R: CommandRunner>(path: &Path, runner: &mut R) -> Result<Option<String>> {
    let path_str = path.to_str().ok_or(UNSAFE_PATH)?;
    let outcome = runner.run("/usr/bin/xattr", &["-px", "com.apple.quarantine", path_str], TOOL_TIMEOUT_MS)?;
    if !outcome.timed_out && outcome.signal.is_none() && outcome.exit_code == Some(0) {
        let raw_stdout = std::str::from_utf8(&outcome.stdout)
            .map_err(|_| Error::new("Invalid quarantine metadata."))?;
        let hex: String = raw_stdout
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !is_valid_quarantine_hex(&hex) {
            return Err(Error::new("Invalid quarantine metadata."));
        }
        return Ok(Some(hex));
    }
    if !outcome.timed_out && outcome.signal.is_none() && outcome.exit_code == Some(1) {
        let stderr = String::from_utf8_lossy(&outcome.stderr);
        if !stderr.contains("No such file") && !stderr.contains("Permission denied") {
            return Ok(None);
        }
    }
    Err(Error::new("Failed reading quarantine metadata."))
}

fn write_quarantine_hex<R: CommandRunner>(path: &Path, hex: &str, runner: &mut R) -> Result<()> {
    if !is_valid_quarantine_hex(hex) {
        return Err(Error::new("Invalid quarantine metadata."));
    }
    let path_str = path.to_str().ok_or(UNSAFE_PATH)?;
    let outcome = runner.run(
        "/usr/bin/xattr",
        &["-wx", "com.apple.quarantine", hex, path_str],
        TOOL_TIMEOUT_MS,
    )?;
    if outcome.timed_out || outcome.signal.is_some() || outcome.exit_code != Some(0) {
        return Err(Error::new("Failed preserving quarantine metadata."));
    }
    Ok(())
}

/// Ensure active `com.apple.quarantine` provenance on the archive and extracted bundle,
/// preserving any existing valid quarantine flags untouched and never weakening or stripping them.
pub fn ensure_or_preserve_quarantine_with_runner<R: CommandRunner>(
    source_archive: Option<&Path>,
    destination: &Path,
    now_epoch_secs: u64,
    runner: &mut R,
) -> Result<String> {
    ensure_clean_path(destination)?;
    let dest_meta = fs::symlink_metadata(destination).map_err(|_| UNSAFE_PATH)?;
    if is_reparse_or_symlink(&dest_meta) || (!dest_meta.is_dir() && !dest_meta.is_file()) {
        return Err(UNSAFE_PATH);
    }

    if let Some(archive) = source_archive {
        let _ = open_regular_file_nofollow(archive)?;
        let hex = match read_quarantine_hex(archive, runner)? {
            Some(existing) => existing,
            None => {
                let synth = synthesize_quarantine_hex(now_epoch_secs);
                write_quarantine_hex(archive, &synth, runner)?;
                synth
            }
        };
        if let Some(existing_dest) = read_quarantine_hex(destination, runner)? {
            return Ok(existing_dest);
        }
        write_quarantine_hex(destination, &hex, runner)?;
        Ok(hex)
    } else {
        if let Some(existing_dest) = read_quarantine_hex(destination, runner)? {
            return Ok(existing_dest);
        }
        let synth = synthesize_quarantine_hex(now_epoch_secs);
        write_quarantine_hex(destination, &synth, runner)?;
        Ok(synth)
    }
}

#[cfg(target_os = "macos")]
pub fn ensure_or_preserve_quarantine(
    source_archive: Option<&Path>,
    destination: &Path,
) -> Result<String> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut runner = OsCommandRunner;
    ensure_or_preserve_quarantine_with_runner(source_archive, destination, now_secs, &mut runner)
}

fn parse_macos_version_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut nums = [0u32; 3];
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 5 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums[idx] = part.parse::<u32>().ok()?;
    }
    Some((nums[0], nums[1], nums[2]))
}

fn verify_macho_header(exe_path: &Path, expected_arch: &str) -> Result<()> {
    let expected_cputype: u32 = match expected_arch {
        "arm64" => 0x0100_000c,
        "x64" => 0x0100_0007,
        _ => return Err(Error::new("Unsupported update architecture.")),
    };
    let (mut file, meta) = open_regular_file_nofollow(exe_path)?;
    if meta.len() < 32 {
        return Err(Error::new("Invalid application executable."));
    }
    let mut header = [0u8; 32];
    file.read_exact(&mut header)
        .map_err(|_| Error::new("Invalid application executable."))?;
    let magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let (cputype, filetype) = match magic {
        0xfeed_facf => (
            u32::from_le_bytes(header[4..8].try_into().unwrap()),
            u32::from_le_bytes(header[12..16].try_into().unwrap()),
        ),
        0xcffa_edfe => (
            u32::from_be_bytes(header[4..8].try_into().unwrap()),
            u32::from_be_bytes(header[12..16].try_into().unwrap()),
        ),
        _ => return Err(Error::new("Unsupported application Mach-O architecture.")),
    };
    if cputype != expected_cputype || filetype != 2 {
        return Err(Error::new(
            "Application architecture or executable type mismatch.",
        ));
    }
    Ok(())
}

/// Verify quarantine provenance, `Info.plist` metadata, OS compatibility, 64-bit Mach-O binary header,
/// `codesign --verify --deep --strict`, and `spctl --assess` policy outcome using an injectable runner.
pub fn verify_and_assess_macos_bundle_with_runner<R: CommandRunner>(
    bundle_path: &Path,
    expected_version: &str,
    expected_arch: &str,
    source_archive_for_quarantine: Option<&Path>,
    now_epoch_secs: u64,
    runner: &mut R,
) -> Result<()> {
    if !matches!(expected_arch, "arm64" | "x64") {
        return Err(Error::new("Unsupported update architecture."));
    }
    manifest::version_parts(expected_version)?;
    ensure_clean_path(bundle_path)?;
    let bundle_meta = fs::symlink_metadata(bundle_path).map_err(|_| UNSAFE_PATH)?;
    if is_reparse_or_symlink(&bundle_meta) || !bundle_meta.is_dir() {
        return Err(UNSAFE_PATH);
    }

    let plist_path = bundle_path.join("Contents").join("Info.plist");
    let _ = open_regular_file_nofollow(&plist_path)?;

    ensure_or_preserve_quarantine_with_runner(
        source_archive_for_quarantine,
        bundle_path,
        now_epoch_secs,
        runner,
    )?;

    let plist_str = plist_path.to_str().ok_or(UNSAFE_PATH)?;
    let plutil_out = runner.run(
        "/usr/bin/plutil",
        &["-convert", "json", "-o", "-", plist_str],
        TOOL_TIMEOUT_MS,
    )?;
    if plutil_out.timed_out || plutil_out.signal.is_some() || plutil_out.exit_code != Some(0) {
        return Err(Error::new("Invalid macOS Info.plist metadata."));
    }
    let plist: Value = serde_json::from_slice(&plutil_out.stdout)
        .map_err(|_| Error::new("Invalid macOS Info.plist metadata."))?;

    if plist["CFBundleIdentifier"].as_str() != Some(MACOS_APP_ID)
        || plist["CFBundleShortVersionString"].as_str() != Some(expected_version)
    {
        return Err(Error::new("Application identity or version mismatch."));
    }

    let executable = plist["CFBundleExecutable"]
        .as_str()
        .ok_or_else(|| Error::new("Invalid application executable."))?;
    if executable.is_empty()
        || matches!(executable, "." | "..")
        || executable.contains('/')
        || executable.contains('\\')
        || executable.contains('\0')
    {
        return Err(Error::new("Invalid application executable."));
    }

    let arch_key = if expected_arch == "x64" {
        "x86_64"
    } else {
        expected_arch
    };
    let min_os_raw = plist["LSMinimumSystemVersionByArchitecture"][arch_key]
        .as_str()
        .or_else(|| plist["LSMinimumSystemVersion"].as_str())
        .ok_or_else(|| Error::new("Invalid macOS compatibility metadata."))?;
    let required_os = parse_macos_version_tuple(min_os_raw)
        .ok_or_else(|| Error::new("Invalid macOS compatibility metadata."))?;

    let sw_vers_out = runner.run("/usr/bin/sw_vers", &["-productVersion"], TOOL_TIMEOUT_MS)?;
    if sw_vers_out.timed_out || sw_vers_out.signal.is_some() || sw_vers_out.exit_code != Some(0) {
        return Err(Error::new("Failed querying macOS version."));
    }
    let cur_os_str = std::str::from_utf8(&sw_vers_out.stdout)
        .map_err(|_| Error::new("Invalid macOS compatibility metadata."))?;
    let current_os = parse_macos_version_tuple(cur_os_str)
        .ok_or_else(|| Error::new("Invalid macOS compatibility metadata."))?;
    if required_os > current_os {
        return Err(Error::coded(
            "This update requires a newer macOS version. No app files were replaced.",
            "UPDATE_INCOMPATIBLE_OS",
        ));
    }

    let exe_path = bundle_path
        .join("Contents")
        .join("MacOS")
        .join(executable);
    verify_macho_header(&exe_path, expected_arch)?;

    let bundle_str = bundle_path.to_str().ok_or(UNSAFE_PATH)?;
    let codesign_out = runner.run(
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", "--verbose=2", bundle_str],
        TOOL_TIMEOUT_MS,
    )?;
    if codesign_out.timed_out || codesign_out.signal.is_some() || codesign_out.exit_code != Some(0) {
        return Err(Error::new("Application code signature verification failed."));
    }

    let spctl_outcome = match runner.run(
        "/usr/sbin/spctl",
        &["--assess", "--type", "execute", "--verbose=4", bundle_str],
        SPCTL_TIMEOUT_MS,
    ) {
        Ok(outcome) => outcome,
        Err(_) => return Err(Error::coded(MANUAL_TRUST_MESSAGE, "UPDATE_MANUAL_TRUST")),
    };
    classify_spctl_outcome(&spctl_outcome)
}

#[cfg(target_os = "macos")]
pub fn verify_and_assess_macos_bundle(
    bundle_path: &Path,
    expected_version: &str,
    expected_arch: &str,
    source_archive_for_quarantine: Option<&Path>,
) -> Result<()> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut runner = OsCommandRunner;
    verify_and_assess_macos_bundle_with_runner(
        bundle_path,
        expected_version,
        expected_arch,
        source_archive_for_quarantine,
        now_secs,
        &mut runner,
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

    #[test]
    fn classifies_spctl_and_validates_macos_bundle_with_runner() {
        assert_eq!(
            classify_spctl_outcome(&CommandOutcome {
                exit_code: Some(0),
                signal: None,
                timed_out: false,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
            Ok(())
        );
        assert_eq!(
            classify_spctl_outcome(&CommandOutcome {
                exit_code: Some(3),
                signal: None,
                timed_out: false,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
            Ok(())
        );
        for bad in [
            CommandOutcome {
                exit_code: Some(3),
                signal: None,
                timed_out: true,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            CommandOutcome {
                exit_code: None,
                signal: Some(15),
                timed_out: false,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            CommandOutcome {
                exit_code: Some(1),
                signal: None,
                timed_out: false,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        ] {
            assert_eq!(
                classify_spctl_outcome(&bad).unwrap_err().code,
                Some("UPDATE_MANUAL_TRUST")
            );
        }

        struct StubRunner {
            xattr_map: std::collections::HashMap<String, String>,
            current_os: String,
            codesign_rc: i32,
            spctl_outcome: CommandOutcome,
        }
        impl CommandRunner for StubRunner {
            fn run(
                &mut self,
                program: &str,
                args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutcome> {
                match (program, args) {
                    ("/usr/bin/xattr", ["-px", "com.apple.quarantine", path]) => {
                        if let Some(hex) = self.xattr_map.get(*path) {
                            Ok(CommandOutcome {
                                exit_code: Some(0),
                                signal: None,
                                timed_out: false,
                                stdout: hex.as_bytes().to_vec(),
                                stderr: Vec::new(),
                            })
                        } else {
                            Ok(CommandOutcome {
                                exit_code: Some(1),
                                signal: None,
                                timed_out: false,
                                stdout: Vec::new(),
                                stderr: b"No such xattr: com.apple.quarantine".to_vec(),
                            })
                        }
                    }
                    ("/usr/bin/xattr", ["-wx", "com.apple.quarantine", hex, path]) => {
                        self.xattr_map.insert((*path).to_owned(), (*hex).to_owned());
                        Ok(CommandOutcome {
                            exit_code: Some(0),
                            signal: None,
                            timed_out: false,
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                        })
                    }
                    ("/usr/bin/plutil", ["-convert", "json", "-o", "-", _]) => {
                        let json = br#"{"CFBundleIdentifier":"com.coke1120.morrow-mail","CFBundleShortVersionString":"2.3.0","CFBundleExecutable":"Morrow Mail","LSMinimumSystemVersion":"13.0"}"#;
                        Ok(CommandOutcome {
                            exit_code: Some(0),
                            signal: None,
                            timed_out: false,
                            stdout: json.to_vec(),
                            stderr: Vec::new(),
                        })
                    }
                    ("/usr/bin/sw_vers", ["-productVersion"]) => Ok(CommandOutcome {
                        exit_code: Some(0),
                        signal: None,
                        timed_out: false,
                        stdout: self.current_os.as_bytes().to_vec(),
                        stderr: Vec::new(),
                    }),
                    ("/usr/bin/codesign", _) => Ok(CommandOutcome {
                        exit_code: Some(self.codesign_rc),
                        signal: None,
                        timed_out: false,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    }),
                    ("/usr/sbin/spctl", _) => Ok(self.spctl_outcome.clone()),
                    _ => unreachable!("unexpected tool {program}"),
                }
            }
        }

        let root = test_root("macos-assess");
        let zip_path = root.join("Morrow-Mail-arm64-mac.zip");
        fs::write(&zip_path, b"zip-bytes").unwrap();
        let bundle = root.join("Morrow Mail.app");
        fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        fs::write(bundle.join("Contents/Info.plist"), b"plist").unwrap();
        let mut macho = [0u8; 32];
        macho[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        macho[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        macho[12..16].copy_from_slice(&2u32.to_le_bytes());
        fs::write(bundle.join("Contents/MacOS/Morrow Mail"), macho).unwrap();

        let existing_q = lower_hex_encode(b"00c1;69000000;Safari;");
        let mut runner = StubRunner {
            xattr_map: [(zip_path.to_str().unwrap().to_owned(), existing_q.clone())]
                .into_iter()
                .collect(),
            current_os: "14.5\n".to_owned(),
            codesign_rc: 0,
            spctl_outcome: CommandOutcome {
                exit_code: Some(3),
                signal: None,
                timed_out: false,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        };
        verify_and_assess_macos_bundle_with_runner(
            &bundle,
            "2.3.0",
            "arm64",
            Some(&zip_path),
            1_700_000_000,
            &mut runner,
        )
        .unwrap();
        // Existing quarantine preserved intact onto bundle without weakening
        assert_eq!(
            runner.xattr_map.get(bundle.to_str().unwrap()),
            Some(&existing_q)
        );

        // Incompatible OS rejected with UPDATE_INCOMPATIBLE_OS
        runner.current_os = "12.6\n".to_owned();
        assert_eq!(
            verify_and_assess_macos_bundle_with_runner(
                &bundle,
                "2.3.0",
                "arm64",
                Some(&zip_path),
                1_700_000_000,
                &mut runner,
            )
            .unwrap_err()
            .code,
            Some("UPDATE_INCOMPATIBLE_OS")
        );

        // spctl timeout returns UPDATE_MANUAL_TRUST
        runner.current_os = "14.5\n".to_owned();
        runner.spctl_outcome = CommandOutcome {
            exit_code: None,
            signal: None,
            timed_out: true,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert_eq!(
            verify_and_assess_macos_bundle_with_runner(
                &bundle,
                "2.3.0",
                "arm64",
                Some(&zip_path),
                1_700_000_000,
                &mut runner,
            )
            .unwrap_err()
            .code,
            Some("UPDATE_MANUAL_TRUST")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn verifies_real_ditto_codesigned_macos_bundle_and_quarantine() {
        use std::process::Command;
        let root = test_root("real-ditto-macos");
        let stage_src = root.join("src");
        let app_src = stage_src.join("Morrow Mail.app");
        let macos_dir = app_src.join("Contents/MacOS");
        let res_dir = app_src.join("Contents/Resources");
        fs::create_dir_all(&macos_dir).unwrap();
        fs::create_dir_all(&res_dir).unwrap();

        let self_bin = std::env::current_exe().unwrap();
        fs::copy(&self_bin, macos_dir.join("Morrow Mail")).unwrap();
        fs::set_permissions(
            macos_dir.join("Morrow Mail"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(res_dir.join("readme.txt"), "Morrow Mail deflated resource payload\n".repeat(40))
            .unwrap();
        std::os::unix::fs::symlink("readme.txt", res_dir.join("readme-link.txt")).unwrap();
        fs::write(
            app_src.join("Contents/Info.plist"),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.coke1120.morrow-mail</string>
  <key>CFBundleExecutable</key><string>Morrow Mail</string>
  <key>CFBundleShortVersionString</key><string>2.9.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
</dict>
</plist>"#,
        )
        .unwrap();

        let sign_status = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", app_src.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(sign_status.success());

        let zip_path = root.join("Morrow-Mail-ditto.zip");
        let ditto_status = Command::new("/usr/bin/ditto")
            .args([
                "-c",
                "-k",
                "--keepParent",
                "--norsrc",
                "--noextattr",
                app_src.to_str().unwrap(),
                zip_path.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(ditto_status.success());

        let extract_dest = root.join("extracted");
        let extracted_app = extract_zip(&zip_path, &extract_dest, "Morrow Mail.app").unwrap();
        assert_eq!(
            fs::read_link(extracted_app.join("Contents/Resources/readme-link.txt")).unwrap(),
            PathBuf::from("readme.txt")
        );

        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        // No initial quarantine on zip -> active 0081;...;Morrow Mail; written to both zip & bundle, codesign & spctl pass
        verify_and_assess_macos_bundle(&extracted_app, "2.9.0", arch, Some(&zip_path)).unwrap();

        let mut os_runner = OsCommandRunner;
        let zip_q = read_quarantine_hex(&zip_path, &mut os_runner)
            .unwrap()
            .expect("zip quarantine set");
        let app_q = read_quarantine_hex(&extracted_app, &mut os_runner)
            .unwrap()
            .expect("app quarantine set");
        assert_eq!(zip_q, app_q);
        let decoded = String::from_utf8(decode_hex_bytes(&app_q).unwrap()).unwrap();
        assert!(decoded.starts_with("0081;") && decoded.ends_with(";Morrow Mail;"), "{decoded}");

        let _ = fs::remove_dir_all(&root);
    }

    fn test_process_uid(dir: &Path) -> u32 {
        #[cfg(unix)]
        {
            current_process_uid(dir).unwrap_or(0)
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            0
        }
    }

    fn run_test_update(
        target: &Path,
        artifact_source: &Path,
        manifest_bytes: &[u8],
        signature: &str,
        trusted_key: &TrustedKey,
    ) -> Result<ExecutionOutcome> {
        execute_signed_update(
            &ExecutionRequest {
                target,
                artifact_source,
                manifest_bytes,
                signature,
                trusted_key,
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
                interrupt_after_bytes: None,
            },
            |_, _| HealthStatus::Healthy,
        )
    }

    #[test]
    fn retries_same_version_after_pre_swap_checksum_failure() {
        let root = test_root("retry-after-checksum-fail");
        let target = root.join("Morrow Mail.app");
        fs::create_dir_all(target.join("Contents")).unwrap();
        fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();

        let good_zip =
            build_stored_zip(&[("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644)]);
        let mut wrong_zip = good_zip.clone();
        wrong_zip[0] ^= 0xff;
        let zip_path = root.join("update-2.0.0.zip");
        fs::write(&zip_path, &wrong_zip).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &good_zip);

        let err = run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap_err();
        assert!(err.to_string().contains("checksum"), "{err}");

        let staging = root.join(".morrow-update-v2.0.0");
        let journal = read_journal(&staging, test_process_uid(&root)).unwrap();
        assert_eq!(journal["state"].as_str(), Some("failed"));
        assert_eq!(
            journal["reason"].as_str(),
            Some("artifact-verification-failed")
        );
        assert!(fs::symlink_metadata(staging.join("previous.app")).is_err());

        fs::write(&zip_path, &good_zip).unwrap();
        let outcome = run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap();
        assert_eq!(outcome.status, ExecutionStatus::Installed);
        assert_eq!(
            fs::read(target.join("Contents/version.txt")).unwrap(),
            b"2.0.0"
        );
        let journal = read_journal(&staging, test_process_uid(&root)).unwrap();
        assert_eq!(journal["state"].as_str(), Some("installed"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn retries_same_version_after_pre_swap_extract_failure() {
        let root = test_root("retry-after-extract-fail");
        let target = root.join("Morrow Mail.app");
        fs::create_dir_all(target.join("Contents")).unwrap();
        fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();

        let bad_zip = build_stored_zip(&[("Morrow Mail.app/../escaped.txt", b"pwn", 0o100644)]);
        let bad_zip_path = root.join("bad-2.0.0.zip");
        fs::write(&bad_zip_path, &bad_zip).unwrap();
        let (bad_manifest, bad_sig, bad_key) = sign_manifest_fixture("2.0.0", &bad_zip);

        let err =
            run_test_update(&target, &bad_zip_path, &bad_manifest, &bad_sig, &bad_key).unwrap_err();
        assert_eq!(err, INVALID_ZIP);

        let staging = root.join(".morrow-update-v2.0.0");
        let journal = read_journal(&staging, test_process_uid(&root)).unwrap();
        assert_eq!(journal["state"].as_str(), Some("failed"));
        assert_eq!(
            journal["reason"].as_str(),
            Some("archive-extraction-failed")
        );
        assert!(fs::symlink_metadata(staging.join("artifact.zip")).is_err());

        // Also ensure leftover pre-swap artifact.zip in staging is cleaned on retry.
        fs::write(staging.join("artifact.zip"), b"stale").unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            staging.join("artifact.zip"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        let good_zip =
            build_stored_zip(&[("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644)]);
        let good_zip_path = root.join("good-2.0.0.zip");
        fs::write(&good_zip_path, &good_zip).unwrap();
        let (good_manifest, good_sig, good_key) = sign_manifest_fixture("2.0.0", &good_zip);

        let outcome =
            run_test_update(&target, &good_zip_path, &good_manifest, &good_sig, &good_key)
                .unwrap();
        assert_eq!(outcome.status, ExecutionStatus::Installed);
        assert_eq!(
            fs::read(target.join("Contents/version.txt")).unwrap(),
            b"2.0.0"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_lock_still_blocks_post_swap_failed_and_active_transaction_states() {
        let root = test_root("recovery-lock-states");
        let good_zip =
            build_stored_zip(&[("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644)]);
        let zip_path = root.join("good-2.0.0.zip");
        fs::write(&zip_path, &good_zip).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &good_zip);
        let manifest = manifest::verify_manifest_with_key(
            &manifest_bytes,
            &sig,
            manifest::Options {
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &key,
        )
        .unwrap();

        let make_case = |label: &str| {
            let case_dir = root.join(label);
            let target = case_dir.join("Morrow Mail.app");
            let staging = case_dir.join(".morrow-update-v2.0.0");
            fs::create_dir_all(target.join("Contents")).unwrap();
            fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();
            fs::create_dir_all(&staging).unwrap();
            #[cfg(unix)]
            {
                fs::set_permissions(&case_dir, fs::Permissions::from_mode(0o700)).unwrap();
                fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
            }
            (target, staging)
        };

        // 1. Post-swap failed with previous.app or candidate.app must stay locked.
        for (label, trace_dir) in [
            ("failed-with-backup", "previous.app"),
            ("failed-with-candidate", "candidate.app"),
        ] {
            let (target, staging) = make_case(label);
            fs::create_dir_all(staging.join(trace_dir).join("Contents")).unwrap();
            fs::write(
                staging.join(trace_dir).join("Contents/version.txt"),
                b"1.0.0",
            )
            .unwrap();
            write_journal(
                &staging,
                JournalEntry {
                    state: "failed",
                    version: manifest.version(),
                    target: &target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: Some("artifact-verification-failed"),
                },
            )
            .unwrap();
            let err =
                run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap_err();
            assert!(err.to_string().contains("recovery files retained"), "{err}");
            assert!(staging.join(trace_dir).is_dir());
        }

        // 2. Swap-phase failed reason (rename-target-to-backup-failed) must stay locked.
        {
            let (target, staging) = make_case("failed-rename-backup");
            write_journal(
                &staging,
                JournalEntry {
                    state: "failed",
                    version: manifest.version(),
                    target: &target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: Some("rename-target-to-backup-failed"),
                },
            )
            .unwrap();
            let err =
                run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap_err();
            assert!(err.to_string().contains("recovery files retained"), "{err}");
        }

        // 3. swapping, launched, and rolled-back must remain blocked by recovery lock.
        for (label, state) in [
            ("state-swapping", "swapping"),
            ("state-launched", "launched"),
            ("state-rolled-back", "rolled-back"),
        ] {
            let (target, staging) = make_case(label);
            write_journal(
                &staging,
                JournalEntry {
                    state,
                    version: manifest.version(),
                    target: &target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: None,
                },
            )
            .unwrap();
            let err =
                run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap_err();
            if state == "swapping" {
                assert_eq!(err, RECOVERY_REQUIRED);
            } else {
                assert!(err.to_string().contains("recovery files retained"), "{err}");
            }
            assert_eq!(
                fs::read(target.join("Contents/version.txt")).unwrap(),
                b"1.0.0"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r13_s7_retries_same_version_after_post_rename_pre_staged_crashes() {
        let root = test_root("r13-s7-post-rename-pre-staged");
        let good_zip = build_stored_zip(&[
            ("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644),
            (
                "Morrow Mail.app/Contents/Resources/readme.txt",
                b"hello",
                0o100644,
            ),
        ]);
        let zip_path = root.join("good-2.0.0.zip");
        fs::write(&zip_path, &good_zip).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &good_zip);
        let manifest = manifest::verify_manifest_with_key(
            &manifest_bytes,
            &sig,
            manifest::Options {
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &key,
        )
        .unwrap();

        for label in [
            "w1-zip-only",
            "w2-zip-and-extracted",
            "w3-zip-candidate-and-tmp",
            "w4-part-and-zip-coexist",
        ] {
            let case_dir = root.join(label);
            let target = case_dir.join("Morrow Mail.app");
            let staging = case_dir.join(".morrow-update-v2.0.0");
            fs::create_dir_all(target.join("Contents")).unwrap();
            fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();
            fs::create_dir_all(&staging).unwrap();
            #[cfg(unix)]
            {
                fs::set_permissions(&case_dir, fs::Permissions::from_mode(0o700)).unwrap();
                fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
            }
            write_journal(
                &staging,
                JournalEntry {
                    state: "staging",
                    version: manifest.version(),
                    target: &target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: None,
                },
            )
            .unwrap();
            fs::write(staging.join("artifact.zip"), &good_zip).unwrap();
            #[cfg(unix)]
            fs::set_permissions(
                staging.join("artifact.zip"),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();

            match label {
                "w1-zip-only" => {}
                "w2-zip-and-extracted" => {
                    let res_dir = staging.join("extracted/Morrow Mail.app/Contents/Resources");
                    fs::create_dir_all(&res_dir).unwrap();
                    fs::write(res_dir.join("readme.txt"), b"partial").unwrap();
                    #[cfg(unix)]
                    std::os::unix::fs::symlink("readme.txt", res_dir.join("readme-link.txt"))
                        .unwrap();
                }
                "w3-zip-candidate-and-tmp" => {
                    let cand_contents = staging.join("candidate.app/Contents");
                    fs::create_dir_all(&cand_contents).unwrap();
                    fs::write(cand_contents.join("version.txt"), b"2.0.0").unwrap();
                    fs::write(staging.join(".journal.json.4242.1.tmp"), b"{}").unwrap();
                }
                "w4-part-and-zip-coexist" => {
                    fs::write(staging.join("artifact.part"), &good_zip).unwrap();
                    #[cfg(unix)]
                    fs::set_permissions(
                        staging.join("artifact.part"),
                        fs::Permissions::from_mode(0o600),
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }

            // Keep an open file handle to the old artifact.zip until after the inode assertion
            // so filesystems such as Linux ext4 cannot immediately reuse the unlinked inode.
            #[cfg(unix)]
            let (old_zip_guard, old_zip_ino) = {
                let file = fs::File::open(staging.join("artifact.zip")).unwrap();
                let ino = file.metadata().unwrap().ino();
                (file, ino)
            };

            let outcome = run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key)
                .unwrap_or_else(|e| panic!("{label} retry failed: {e}"));
            assert_eq!(outcome.status, ExecutionStatus::Installed, "{label}");
            assert_eq!(
                fs::read(target.join("Contents/version.txt")).unwrap(),
                b"2.0.0",
                "{label}"
            );
            assert_eq!(
                fs::read(staging.join("previous.app/Contents/version.txt")).unwrap(),
                b"1.0.0",
                "{label}"
            );
            let journal = read_journal(&staging, test_process_uid(&case_dir)).unwrap();
            assert_eq!(journal["state"].as_str(), Some("installed"), "{label}");
            assert!(fs::symlink_metadata(staging.join(".journal.json.4242.1.tmp")).is_err());
            assert!(fs::symlink_metadata(staging.join("extracted")).is_err());
            assert!(fs::symlink_metadata(staging.join("artifact.part")).is_err());
            assert!(fs::symlink_metadata(staging.join("candidate.app")).is_err());
            #[cfg(unix)]
            {
                assert_ne!(
                    fs::symlink_metadata(staging.join("artifact.zip"))
                        .unwrap()
                        .ino(),
                    old_zip_ino,
                    "{label}"
                );
                drop(old_zip_guard);
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r13_s7_pre_swap_staging_cleanup_fails_closed_on_swap_traces_unknown_entries_or_symlinks() {
        let root = test_root("r13-s7-fail-closed");
        let good_zip =
            build_stored_zip(&[("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644)]);
        let zip_path = root.join("good-2.0.0.zip");
        fs::write(&zip_path, &good_zip).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &good_zip);
        let manifest = manifest::verify_manifest_with_key(
            &manifest_bytes,
            &sig,
            manifest::Options {
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &key,
        )
        .unwrap();

        let make_staging_case = |label: &str| {
            let case_dir = root.join(label);
            let target = case_dir.join("Morrow Mail.app");
            let staging = case_dir.join(".morrow-update-v2.0.0");
            fs::create_dir_all(target.join("Contents")).unwrap();
            fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();
            fs::create_dir_all(&staging).unwrap();
            #[cfg(unix)]
            {
                fs::set_permissions(&case_dir, fs::Permissions::from_mode(0o700)).unwrap();
                fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
            }
            write_journal(
                &staging,
                JournalEntry {
                    state: "staging",
                    version: manifest.version(),
                    target: &target,
                    sha256: manifest.sha256(),
                    size: manifest.size(),
                    bytes_written: manifest.size(),
                    reason: None,
                },
            )
            .unwrap();
            fs::write(staging.join("artifact.zip"), &good_zip).unwrap();
            (case_dir, target, staging)
        };

        // 1. Any post-staging swap trace blocks cleanup and preserves trace + artifact.zip.
        for trace in POST_STAGING_SWAP_TRACES {
            let (_case_dir, target, staging) = make_staging_case(&format!("trace-{trace}"));
            let trace_path = staging.join(trace);
            if trace.ends_with(".app") {
                fs::create_dir_all(trace_path.join("Contents")).unwrap();
                fs::write(trace_path.join("Contents/marker.txt"), b"trace").unwrap();
            } else {
                fs::write(&trace_path, b"trace").unwrap();
            }
            let err = run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap_err();
            assert_eq!(err, RECOVERY_LOCKED, "trace={trace}");
            assert!(fs::symlink_metadata(&trace_path).is_ok(), "trace={trace}");
            assert!(
                fs::symlink_metadata(staging.join("artifact.zip")).is_ok(),
                "trace={trace}"
            );
            assert_eq!(
                fs::read(target.join("Contents/version.txt")).unwrap(),
                b"1.0.0"
            );
        }

        // 2. Unknown file in staging fails closed without deleting unexpected.bin or artifact.zip.
        {
            let (_case_dir, target, staging) = make_staging_case("unknown-entry");
            let unknown_path = staging.join("unexpected.bin");
            fs::write(&unknown_path, b"keep-me").unwrap();
            let err = run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap_err();
            assert_eq!(err, RECOVERY_LOCKED);
            assert_eq!(fs::read(&unknown_path).unwrap(), b"keep-me");
            assert!(fs::symlink_metadata(staging.join("artifact.zip")).is_ok());
        }

        // 3. Symlinks in staging reject with UNSAFE_STAGING_PERMS and leave external decoys untouched.
        #[cfg(unix)]
        {
            let decoy_dir = root.join("external-decoy-dir");
            fs::create_dir_all(&decoy_dir).unwrap();
            fs::write(decoy_dir.join("keep.txt"), b"decoy-dir-content").unwrap();
            let decoy_file = root.join("external-decoy-file.bin");
            fs::write(&decoy_file, b"decoy-file-content").unwrap();

            for (label, entry_name, is_file) in [
                ("sym-artifact-zip", "artifact.zip", true),
                ("sym-extracted", "extracted", false),
                ("sym-candidate", "candidate.app", false),
            ] {
                let (_case_dir, target, staging) = make_staging_case(label);
                if entry_name == "artifact.zip" {
                    fs::remove_file(staging.join("artifact.zip")).unwrap();
                }
                let entry_path = staging.join(entry_name);
                if is_file {
                    std::os::unix::fs::symlink(&decoy_file, &entry_path).unwrap();
                } else {
                    std::os::unix::fs::symlink(&decoy_dir, &entry_path).unwrap();
                }
                let err =
                    run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap_err();
                assert_eq!(err, UNSAFE_STAGING_PERMS, "{label}");
                assert_eq!(
                    fs::read(&decoy_file).unwrap(),
                    b"decoy-file-content",
                    "{label}"
                );
                assert_eq!(
                    fs::read(decoy_dir.join("keep.txt")).unwrap(),
                    b"decoy-dir-content",
                    "{label}"
                );
            }

            // Internal symlink inside extracted/ must unlink only the link without touching decoy_dir.
            let tree_dir = root.join("inner-symlink-tree");
            fs::create_dir_all(&tree_dir).unwrap();
            std::os::unix::fs::symlink(&decoy_dir, tree_dir.join("escape-link")).unwrap();
            remove_unswapped_tree_nofollow(&tree_dir, test_process_uid(&root)).unwrap();
            assert!(fs::symlink_metadata(&tree_dir).is_err());
            assert_eq!(
                fs::read(decoy_dir.join("keep.txt")).unwrap(),
                b"decoy-dir-content"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r13_s7_pre_launch_rollback_failure_retains_swapping_state_for_recovery() {
        let root = test_root("r13-s7-rollback-fail");
        let good_zip =
            build_stored_zip(&[("Morrow Mail.app/Contents/version.txt", b"2.0.0", 0o100644)]);
        let zip_path = root.join("good-2.0.0.zip");
        fs::write(&zip_path, &good_zip).unwrap();
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &good_zip);
        let manifest = manifest::verify_manifest_with_key(
            &manifest_bytes,
            &sig,
            manifest::Options {
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &key,
        )
        .unwrap();

        let setup_case = |label: &str| {
            let case_dir = root.join(label);
            let target = case_dir.join("Morrow Mail.app");
            let staging = case_dir.join(".morrow-update-v2.0.0");
            let staged = staging.join("candidate.app");
            fs::create_dir_all(target.join("Contents")).unwrap();
            fs::write(target.join("Contents/version.txt"), b"1.0.0").unwrap();
            fs::create_dir_all(staged.join("Contents")).unwrap();
            fs::write(staged.join("Contents/version.txt"), b"2.0.0").unwrap();
            #[cfg(unix)]
            {
                fs::set_permissions(&case_dir, fs::Permissions::from_mode(0o700)).unwrap();
                fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
            }
            (case_dir, target, staging, staged)
        };

        // 1a. move-in fails AND rollback fails -> keeps state == "swapping", then recover_interrupted_swap restores 1.0.0.
        for via_execute in [false, true] {
            let label = if via_execute {
                "fail-both-execute-recover"
            } else {
                "fail-both-direct-recover"
            };
            let (case_dir, target, staging, staged) = setup_case(label);
            let mut step = 0usize;
            let err = replace_and_verify_with_rename(
                &target,
                &staged,
                &staging,
                &manifest,
                |_, _| HealthStatus::Healthy,
                |from, to| {
                    step += 1;
                    match step {
                        1 => fs::rename(from, to),
                        2 => Err(io::Error::other("injected move-in failure")),
                        3 => Err(io::Error::other("injected rollback failure")),
                        _ => unreachable!("unexpected rename step {step}"),
                    }
                },
            )
            .unwrap_err();
            assert_eq!(err, RECOVERY_REQUIRED);
            assert_eq!(err.code, Some("UPDATE_RECOVERY_REQUIRED"));
            assert!(fs::symlink_metadata(&target).is_err());
            assert_eq!(
                fs::read(staging.join("previous.app/Contents/version.txt")).unwrap(),
                b"1.0.0"
            );

            let uid = test_process_uid(&case_dir);
            let journal = read_journal(&staging, uid).unwrap();
            assert_eq!(journal["state"].as_str(), Some("swapping"));
            assert_eq!(
                journal["reason"].as_str(),
                Some("pre-launch-rollback-failed")
            );

            let recovered = if via_execute {
                run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap()
            } else {
                recover_interrupted_swap(&target, &staging, "darwin").unwrap()
            };
            assert_eq!(recovered.status, ExecutionStatus::RecoveredRollback);
            assert_eq!(
                fs::read(target.join("Contents/version.txt")).unwrap(),
                b"1.0.0"
            );
            let post_journal = read_journal(&staging, uid).unwrap();
            assert_eq!(post_journal["state"].as_str(), Some("rolled-back"));
            assert_eq!(
                post_journal["reason"].as_str(),
                Some("interrupted-swap-recovered")
            );
        }

        // 2. Control: move-in fails AND rollback succeeds -> restores target and writes state == "rolled-back".
        {
            let (case_dir, target, staging, staged) = setup_case("control-rollback-ok");
            let mut step = 0usize;
            let err = replace_and_verify_with_rename(
                &target,
                &staged,
                &staging,
                &manifest,
                |_, _| HealthStatus::Healthy,
                |from, to| {
                    step += 1;
                    match step {
                        1 | 3 => fs::rename(from, to),
                        2 => Err(io::Error::other("injected move-in failure")),
                        _ => unreachable!("unexpected rename step {step}"),
                    }
                },
            )
            .unwrap_err();
            assert_eq!(err.to_string(), "Failed moving candidate to target.");
            assert_eq!(
                fs::read(target.join("Contents/version.txt")).unwrap(),
                b"1.0.0"
            );
            let journal = read_journal(&staging, test_process_uid(&case_dir)).unwrap();
            assert_eq!(journal["state"].as_str(), Some("rolled-back"));
            assert_eq!(journal["reason"].as_str(), Some("pre-launch-swap-error"));
        }

        // 3. Unhealthy candidate rollback fails after moving candidate out of target ->
        //    journal must transition to state == "swapping" ("rollback-in-progress") so
        //    recover_interrupted_swap / next execute_signed_update automatically restores 1.0.0.
        for via_execute in [false, true] {
            let label = if via_execute {
                "unhealthy-interrupted-rollback-execute"
            } else {
                "unhealthy-interrupted-rollback-direct"
            };
            let (case_dir, target, staging, staged) = setup_case(label);
            let mut step = 0usize;
            let err = replace_and_verify_with_rename(
                &target,
                &staged,
                &staging,
                &manifest,
                |_, _| HealthStatus::Unhealthy("smoke-failed".to_owned()),
                |from, to| {
                    step += 1;
                    match step {
                        1..=3 => fs::rename(from, to),
                        4 => Err(io::Error::other("injected unhealthy rollback failure")),
                        _ => unreachable!("unexpected rename step {step}"),
                    }
                },
            )
            .unwrap_err();
            assert_eq!(err, RECOVERY_REQUIRED);
            assert_eq!(err.code, Some("UPDATE_RECOVERY_REQUIRED"));
            assert!(fs::symlink_metadata(&target).is_err());
            assert_eq!(
                fs::read(staging.join("previous.app/Contents/version.txt")).unwrap(),
                b"1.0.0"
            );
            assert_eq!(
                fs::read(staging.join("failed-candidate.app/Contents/version.txt")).unwrap(),
                b"2.0.0"
            );

            let uid = test_process_uid(&case_dir);
            let journal = read_journal(&staging, uid).unwrap();
            assert_eq!(journal["state"].as_str(), Some("swapping"));
            assert_eq!(journal["reason"].as_str(), Some("rollback-in-progress"));

            let recovered = if via_execute {
                run_test_update(&target, &zip_path, &manifest_bytes, &sig, &key).unwrap()
            } else {
                recover_interrupted_swap(&target, &staging, "darwin").unwrap()
            };
            assert_eq!(recovered.status, ExecutionStatus::RecoveredRollback);
            assert_eq!(
                fs::read(target.join("Contents/version.txt")).unwrap(),
                b"1.0.0"
            );
            let post_journal = read_journal(&staging, uid).unwrap();
            assert_eq!(post_journal["state"].as_str(), Some("rolled-back"));
            assert_eq!(
                post_journal["reason"].as_str(),
                Some("interrupted-swap-recovered")
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn validate_parent_dir_rejects_untrusted_writable_dir_before_probe() {
        let root = std::env::temp_dir().join(format!(
            "morrow-updater-validate-parent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let dir = root.join("shared");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        let canonical = normalized_canonical(&dir).unwrap();

        let err = validate_parent_dir(&canonical, "darwin").unwrap_err();
        assert_eq!(err.code, Some("UPDATE_MANUAL_LOCATION"));
        assert!(
            fs::read_dir(&canonical).unwrap().next().is_none(),
            "expected no probe file to be created in untrusted parent"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn w19_rejects_hardlinked_files_and_nonblocking_fifo_open() {
        let root = test_root("w19-hardlink-fifo");
        let uid = current_process_uid(&root).unwrap();

        // 1. Hardlinked regular file rejected by open_regular_file_nofollow, ensure_private_file,
        //    read_journal, and remove_regular_file_nofollow.
        let staging = root.join(".morrow-update-v2.0.0");
        fs::create_dir(&staging).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();

        let journal = staging.join("journal.json");
        fs::write(&journal, br#"{"state":"staging"}"#).unwrap();
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = root.join("journal-hardlink.json");
        fs::hard_link(&journal, &alias).unwrap();

        assert_eq!(open_regular_file_nofollow(&journal).unwrap_err(), UNSAFE_PATH);
        assert_eq!(
            ensure_private_file(&journal, uid, JOURNAL_LIMIT).unwrap_err(),
            UNSAFE_STAGING_PERMS
        );
        assert_eq!(read_journal(&staging, uid).unwrap_err(), UNSAFE_STAGING_PERMS);
        assert_eq!(
            remove_regular_file_nofollow(&journal, uid).unwrap_err(),
            UNSAFE_STAGING_PERMS
        );

        // 2. Hardlinked artifact.part rejected by inspect_active_staging_dir.
        fs::remove_file(&alias).unwrap();
        let part = staging.join("artifact.part");
        fs::write(&part, b"partial").unwrap();
        fs::set_permissions(&part, fs::Permissions::from_mode(0o600)).unwrap();
        let part_alias = root.join("part-hardlink");
        fs::hard_link(&part, &part_alias).unwrap();
        assert_eq!(
            inspect_active_staging_dir(&staging, uid).err(),
            Some(UNSAFE_STAGING_PERMS)
        );

        // 3. apply_nofollow_flags must set O_NONBLOCK so opening a FIFO never hangs.
        let fifo = root.join("raced.fifo");
        let status = std::process::Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let mut opts = OpenOptions::new();
            opts.read(true);
            apply_nofollow_flags(&mut opts);
            let res = opts.open(&fifo_clone).map(|_| ());
            let _ = tx.send(res);
        });
        let opened = rx.recv_timeout(std::time::Duration::from_millis(400));
        if opened.is_err() {
            // Unblock the hung reader thread so cleanup does not stall.
            let _ = OpenOptions::new().write(true).open(&fifo);
            let _ = handle.join();
            panic!("apply_nofollow_flags blocked on FIFO open (missing O_NONBLOCK)");
        }
        let _ = handle.join();
        assert!(opened.unwrap().is_ok());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn w19_zip_rejects_c1_bidi_and_cleans_destination_on_mid_extract_failure() {
        let root = test_root("w19-zip-hardening");

        for bad_name in [
            "Morrow Mail.app/Contents/c1-\u{0085}.txt",
            "Morrow Mail.app/Contents/bidi-\u{202e}txt.exe",
            "Morrow Mail.app/Contents/lrm-\u{200e}.txt",
            "Morrow Mail.app/Contents/rlm-\u{200f}.txt",
            "Morrow Mail.app/Contents/alm-\u{061c}.txt",
            "Morrow Mail.app/Contents/fsi-\u{2066}.txt",
            "Morrow Mail.app/Contents/bom-\u{feff}.txt",
        ] {
            assert_eq!(
                safe_zip_path(bad_name, "Morrow Mail.app").unwrap_err(),
                INVALID_ZIP,
                "expected safe_zip_path to reject {bad_name:?}"
            );
        }

        // Mid-extraction CRC-32 failure after writing a valid first entry must remove destination.
        let mut corrupt_zip = build_stored_zip(&[
            ("Morrow Mail.app/Contents/ok.txt", b"ok-first", 0o100644),
            ("Morrow Mail.app/Contents/bad.txt", b"corrupt-me", 0o100644),
        ]);
        let needle = b"corrupt-me";
        let pos = corrupt_zip
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        corrupt_zip[pos] ^= 0xff;
        let corrupt_path = root.join("corrupt.zip");
        fs::write(&corrupt_path, &corrupt_zip).unwrap();
        let dest_crc = root.join("dest-crc");
        assert_eq!(
            extract_zip(&corrupt_path, &dest_crc, "Morrow Mail.app").unwrap_err(),
            INVALID_ZIP
        );
        assert!(
            fs::symlink_metadata(&dest_crc).is_err(),
            "failed extract_zip must remove partial destination directory"
        );

        // Symlink target with BiDi override must be rejected and leave no destination residue.
        let bidi_link_zip = build_stored_zip(&[
            ("Morrow Mail.app/Contents/ok.txt", b"ok", 0o100644),
            (
                "Morrow Mail.app/Contents/link",
                "ok\u{202e}.txt".as_bytes(),
                0o120777,
            ),
        ]);
        let bidi_path = root.join("bidi-link.zip");
        fs::write(&bidi_path, &bidi_link_zip).unwrap();
        let dest_bidi = root.join("dest-bidi");
        assert_eq!(
            extract_zip(&bidi_path, &dest_bidi, "Morrow Mail.app").unwrap_err(),
            INVALID_ZIP
        );
        assert!(
            fs::symlink_metadata(&dest_bidi).is_err(),
            "failed extract_zip on BiDi symlink must remove partial destination directory"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn w19_record_pre_swap_failure_cleans_symlinks_without_following_targets() {
        let root = test_root("w19-pre-swap-cleanup");
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("keep.txt");
        fs::write(&sentinel, b"do-not-delete").unwrap();

        let target = root.join("Morrow Mail.app");
        fs::create_dir(&target).unwrap();
        let staging = root.join(".morrow-update-v2.0.0");
        fs::create_dir(&staging).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();

        let extracted = staging.join("extracted");
        fs::create_dir_all(extracted.join("Morrow Mail.app/Contents")).unwrap();
        std::os::unix::fs::symlink(&outside, extracted.join("Morrow Mail.app/Contents/ext_dir"))
            .unwrap();
        std::os::unix::fs::symlink(
            &sentinel,
            extracted.join("Morrow Mail.app/Contents/ext_file"),
        )
        .unwrap();

        let zip_bytes = build_stored_zip(&[("Morrow Mail.app/Contents/v.txt", b"2.0.0", 0o100644)]);
        let (manifest_bytes, sig, key) = sign_manifest_fixture("2.0.0", &zip_bytes);
        let manifest = manifest::verify_manifest_with_key(
            &manifest_bytes,
            &sig,
            manifest::Options {
                platform: "darwin",
                arch: "arm64",
                current_version: "1.0.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &key,
        )
        .unwrap();

        record_pre_swap_failure(
            &staging,
            &manifest,
            &target,
            zip_bytes.len() as u64,
            "archive-extraction-failed",
            &[&extracted],
        );

        assert!(fs::symlink_metadata(&extracted).is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-delete");
        let uid = current_process_uid(&root).unwrap();
        let journal = read_journal(&staging, uid).unwrap();
        assert_eq!(journal["state"].as_str(), Some("failed"));
        assert_eq!(
            journal["reason"].as_str(),
            Some("archive-extraction-failed")
        );

        let _ = fs::remove_dir_all(&root);
    }
}
