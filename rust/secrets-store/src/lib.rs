#![deny(unsafe_code)]

//! Native OS credential adapters (`Security.framework` on macOS, DPAPI on Windows),
//! collision-free storage naming, and credential policy contracts.
//!
//! No secrets are passed via child process `argv`, logged, or included in error text.

#[allow(unsafe_code)]
mod os_ffi;
pub mod vault;

#[cfg(target_os = "macos")]
pub use vault::{MacKeychainVaultStore, OsKeychainVaultBackend};
pub use vault::{
    MasterKeyVaultStore, VaultKeyBackend, MACOS_MASTER_KEY_ACCOUNT, MACOS_MASTER_KEY_SERVICE,
};

use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use zeroize::Zeroizing;

pub const SERVICE: &str = "morrow-mail";
pub const MEMORY_SERVICE: &str = "memory";
pub const MAX_SECRET_BYTES: usize = 1024 * 1024;
pub const MAX_CIPHERTEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_LEGACY_FILENAME_BYTES: usize = 255;
const TOMBSTONE_V1_MAGIC: &[u8; 8] = b"MMTOMB1\0";
const TOMBSTONE_V1_BYTES: usize = 40;
const TOMBSTONE_V2_MAGIC: &[u8; 8] = b"MMTOMB2\0";
const TOMBSTONE_BYTES: usize = 73;
const TOMBSTONE_MODE_LEGACY_ONLY: u8 = 0x00;
const TOMBSTONE_MODE_RETIRING_V2: u8 = 0x01;
const TOMBSTONE_MODE_RETIRING_UNREADABLE: u8 = 0x02;

#[cfg(windows)]
const WINDOWS_TRANSIENT_LOCK_BACKOFF_MS: [u64; 5] = [2, 4, 8, 16, 32];

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Eq, Hash, PartialEq)]
pub struct SecretKey(String);

#[derive(Debug, Eq, PartialEq)]
pub struct InvalidKey;

impl SecretKey {
    /// Accepts legacy IDs verbatim, including an empty ID. NUL cannot be passed
    /// in a native command argument or CFString key safely.
    pub fn new(account: String) -> Result<Self, InvalidKey> {
        if account.contains('\0') {
            return Err(InvalidKey);
        }
        Ok(Self(account))
    }

    pub fn account(&self) -> &str {
        &self.0
    }

    /// Compatibility lookup only. Historical filenames can collide and cannot
    /// serve as a unique identity or as a naming scheme for a new store.
    /// Delegate non-ASCII IDs to the Windows host: PowerShell's regex uses
    /// culture-sensitive case folding.
    pub fn legacy_dpapi_filename(&self) -> Option<String> {
        self.legacy_dpapi_filename_for(SERVICE)
    }

    /// Compatibility lookup for a specific service prefix. Strictly read-only.
    pub fn legacy_dpapi_filename_for(&self, service: &str) -> Option<String> {
        if !self.0.is_ascii() || !service.is_ascii() {
            return None;
        }
        let extra_quotes = self.0.bytes().filter(|&b| b == b'\'').count();
        let filename_len = service
            .len()
            .saturating_add(1)
            .saturating_add(self.0.len())
            .saturating_add(extra_quotes);
        if filename_len > MAX_LEGACY_FILENAME_BYTES {
            return None;
        }
        // PowerShell receives two apostrophes for each apostrophe in the ID.
        Some(
            format!("{service}:{}", self.0.replace('\'', "''"))
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || "._-".contains(ch) {
                        ch
                    } else {
                        '_'
                    }
                })
                .collect(),
        )
    }

    /// Collision-free DPAPI storage filename under the default `morrow-mail` service.
    pub fn dpapi_filename(&self) -> String {
        self.dpapi_filename_for(SERVICE)
    }

    fn dpapi_v2_hex_for(&self, service: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"morrow-secrets-store:dpapi-v2\0");
        hasher.update((service.len() as u64).to_le_bytes());
        hasher.update(service.as_bytes());
        hasher.update((self.0.len() as u64).to_le_bytes());
        hasher.update(self.0.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    /// Collision-free DPAPI storage filename using a length-prefixed SHA-256 digest
    /// of `(service, account)`. Safe across punctuation, non-ASCII UTF-8, Windows
    /// reserved device names, and long account identifiers.
    pub fn dpapi_filename_for(&self, service: &str) -> String {
        format!("v2-{}.dpapi", self.dpapi_v2_hex_for(service))
    }

    pub(crate) fn dpapi_tombstone_filename_for(&self, service: &str) -> String {
        format!(".v2-{}.tombstone", self.dpapi_v2_hex_for(service))
    }
}

/// Owns the existing serialized record (password text or OAuth JSON) verbatim.
/// Debugging never includes the value. Zeroization applies to this owned buffer.
#[derive(Clone)]
pub struct VaultRecord(Zeroizing<String>);

impl VaultRecord {
    pub fn from_storage(serialized: String) -> Self {
        Self(Zeroizing::new(serialized))
    }

    pub fn from_zeroizing(serialized: Zeroizing<String>) -> Self {
        Self(serialized)
    }

    /// Use only at the credential boundary. This does not copy the record.
    pub fn as_storage(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for VaultRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultRecord([redacted])")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreErrorKind {
    InvalidService,
    InvalidKey,
    SecretTooLarge,
    InvalidUtf8,
    Unavailable,
    AccessDenied,
    CorruptRecord,
    UnsafePath,
    Io,
    UnsupportedPlatform,
}

/// Redacted storage error. Never contains credential values, account names, or raw paths.
#[derive(Clone, PartialEq, Eq)]
pub struct StoreError {
    kind: StoreErrorKind,
    os_status: Option<i32>,
    context: &'static str,
}

impl StoreError {
    pub const fn new(kind: StoreErrorKind, context: &'static str) -> Self {
        Self {
            kind,
            os_status: None,
            context,
        }
    }

    pub const fn with_status(kind: StoreErrorKind, os_status: i32, context: &'static str) -> Self {
        Self {
            kind,
            os_status: Some(os_status),
            context,
        }
    }

    pub const fn kind(&self) -> StoreErrorKind {
        self.kind
    }

    pub const fn os_status(&self) -> Option<i32> {
        self.os_status
    }
}

impl fmt::Debug for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreError")
            .field("kind", &self.kind)
            .field("os_status", &self.os_status)
            .field("context", &self.context)
            .finish()
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.os_status {
            Some(status) => write!(f, "{} (status {status})", self.context),
            None => f.write_str(self.context),
        }
    }
}

impl std::error::Error for StoreError {}

/// Uniform credential storage interface implemented by native OS backends.
pub trait SecretStore {
    fn service(&self) -> &str;
    fn get(&self, key: &SecretKey) -> Result<Option<VaultRecord>, StoreError>;
    fn set(&self, key: &SecretKey, record: &VaultRecord) -> Result<(), StoreError>;
    fn delete(&self, key: &SecretKey) -> Result<bool, StoreError>;
}

pub(crate) fn validate_service(service: &str) -> Result<(), StoreError> {
    if service.is_empty()
        || service.len() > 256
        || service.contains('\0')
        || service.contains('/')
        || service.contains('\\')
    {
        return Err(StoreError::new(
            StoreErrorKind::InvalidService,
            "Invalid credential store service identifier",
        ));
    }
    Ok(())
}

pub(crate) fn decode_utf8_record(bytes: Zeroizing<Vec<u8>>) -> Result<VaultRecord, StoreError> {
    if bytes.len() > MAX_SECRET_BYTES {
        return Err(StoreError::new(
            StoreErrorKind::SecretTooLarge,
            "Credential record exceeds maximum allowed size",
        ));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        StoreError::new(
            StoreErrorKind::InvalidUtf8,
            "Credential record is not valid UTF-8",
        )
    })?;
    Ok(VaultRecord::from_zeroizing(Zeroizing::new(text.to_owned())))
}

/// Native macOS Keychain adapter using Security.framework `SecItem*` C APIs directly
/// (never spawning the `security` CLI or passing secrets on process `argv`).
#[cfg(target_os = "macos")]
#[derive(Debug, Clone)]
pub struct KeychainStore {
    service: String,
}

#[cfg(target_os = "macos")]
impl KeychainStore {
    pub fn new(service: impl Into<String>) -> Result<Self, StoreError> {
        let service = service.into();
        validate_service(&service)?;
        Ok(Self { service })
    }

    pub fn default_store() -> Self {
        Self {
            service: SERVICE.to_owned(),
        }
    }
}

#[cfg(target_os = "macos")]
impl SecretStore for KeychainStore {
    fn service(&self) -> &str {
        &self.service
    }

    fn get(&self, key: &SecretKey) -> Result<Option<VaultRecord>, StoreError> {
        match os_ffi::keychain_get(&self.service, key.account())? {
            Some(bytes) => decode_utf8_record(bytes).map(Some),
            None => Ok(None),
        }
    }

    fn set(&self, key: &SecretKey, record: &VaultRecord) -> Result<(), StoreError> {
        let bytes = record.as_storage().as_bytes();
        if bytes.len() > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "Credential record exceeds maximum allowed size",
            ));
        }
        os_ffi::keychain_set(&self.service, key.account(), bytes)
    }

    fn delete(&self, key: &SecretKey) -> Result<bool, StoreError> {
        os_ffi::keychain_delete(&self.service, key.account())
    }
}

/// Sealing codec abstraction used by `FileSecretStore` (backed by Windows DPAPI or AEAD vault in production).
pub trait SealCodec {
    fn seal(&self, plaintext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError>;
    fn unseal(&self, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError>;

    fn seal_for(
        &self,
        _service: &str,
        _account: &str,
        plaintext: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        self.seal(plaintext)
    }

    fn unseal_for(
        &self,
        _service: &str,
        _account: &str,
        ciphertext: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        self.unseal(ciphertext)
    }
}

#[cfg(windows)]
#[derive(Debug, Default, Clone, Copy)]
pub struct DpapiCodec;

#[cfg(windows)]
impl SealCodec for DpapiCodec {
    fn seal(&self, plaintext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        os_ffi::dpapi_protect(plaintext)
    }

    fn unseal(&self, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
        os_ffi::dpapi_unprotect(ciphertext)
    }
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub(crate) fn validate_dir_shape(dir: &Path) -> Result<(), StoreError> {
    if dir.as_os_str().is_empty()
        || dir
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Invalid secret store directory path",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn current_uid() -> Result<u32, StoreError> {
    static CURRENT_UID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    if let Some(&uid) = CURRENT_UID.get() {
        return Ok(uid);
    }
    let (sock, _peer) = std::os::unix::net::UnixStream::pair().map_err(|_| {
        StoreError::new(
            StoreErrorKind::Io,
            "Unable to determine current user identifier",
        )
    })?;
    let stat = rustix::fs::fstat(&sock).map_err(|_| {
        StoreError::new(
            StoreErrorKind::Io,
            "Unable to inspect current user identifier",
        )
    })?;
    let uid = stat.st_uid;
    let _ = CURRENT_UID.set(uid);
    Ok(uid)
}

#[cfg(unix)]
fn sync_parent_dir(dir: &Path) -> Result<(), StoreError> {
    use rustix::fs::{open, Mode, OFlags};

    let dir_fd = open(
        dir,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .map_err(|_| {
        StoreError::new(
            StoreErrorKind::Io,
            "Unable to open secret store directory for durability sync",
        )
    })?;
    File::from(dir_fd).sync_all().map_err(|_| {
        StoreError::new(
            StoreErrorKind::Io,
            "Unable to sync secret store directory",
        )
    })
}

pub(crate) fn verify_safe_dir_metadata(meta: &fs::Metadata) -> Result<(), StoreError> {
    if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(meta) {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Secret store directory must be a regular non-symlink directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let uid = current_uid()?;
        if meta.uid() != uid || (meta.mode() & 0o077) != 0 {
            return Err(StoreError::new(
                StoreErrorKind::UnsafePath,
                "Secret store directory failed ownership or permission invariants",
            ));
        }
    }
    Ok(())
}

pub(crate) fn verify_safe_existing_dir(dir: &Path) -> Result<(), StoreError> {
    validate_dir_shape(dir)?;
    let meta = fs::symlink_metadata(dir).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            StoreError::new(
                StoreErrorKind::Unavailable,
                "Secret store directory missing",
            )
        } else {
            StoreError::new(
                StoreErrorKind::UnsafePath,
                "Secret store directory metadata unavailable",
            )
        }
    })?;
    verify_safe_dir_metadata(&meta)
}

pub(crate) fn create_safe_dir_all(dir: &Path) -> Result<(), StoreError> {
    validate_dir_shape(dir)?;
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            verify_safe_dir_metadata(&meta)?;
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(StoreError::new(
                StoreErrorKind::Io,
                "Unable to inspect secret store directory",
            ));
        }
    }

    let mut missing = Vec::new();
    let mut cursor = dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
                    return Err(StoreError::new(
                        StoreErrorKind::UnsafePath,
                        "Secret store ancestor cannot be a symlink or non-directory",
                    ));
                }
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = cursor.parent().map(Path::to_path_buf) else {
                    return Err(StoreError::new(
                        StoreErrorKind::UnsafePath,
                        "Secret store root path does not exist",
                    ));
                };
                missing.push(cursor);
                cursor = parent;
            }
            Err(_) => {
                return Err(StoreError::new(
                    StoreErrorKind::Io,
                    "Unable to inspect secret store ancestor",
                ));
            }
        }
    }

    for part in missing.into_iter().rev() {
        #[cfg(unix)]
        let create_res = {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new().mode(0o700).create(&part)
        };
        #[cfg(not(unix))]
        let create_res = fs::DirBuilder::new().create(&part);
        match create_res {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => {
                return Err(StoreError::new(
                    StoreErrorKind::Io,
                    "Unable to create secret store directory",
                ));
            }
        }
        verify_safe_existing_dir(&part)?;
    }

    verify_safe_existing_dir(dir)
}

#[cfg(unix)]
fn open_regular_file_for_read_bounded(
    dir: &Path,
    filename: &str,
    max_bytes: usize,
) -> Result<Option<File>, StoreError> {
    use rustix::{
        fs::{open, openat, Mode, OFlags},
        io::Errno,
    };
    use std::os::unix::fs::MetadataExt as _;

    let path = dir.join(filename);
    let link_meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(StoreError::new(
                StoreErrorKind::Io,
                "Unable to stat secret file",
            ))
        }
    };
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Secret file must be a regular non-symlink file",
        ));
    }

    let dir_fd = open(
        dir,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .map_err(|_| {
        StoreError::new(
            StoreErrorKind::UnsafePath,
            "Unable to open secret store directory safely",
        )
    })?;
    let uid = current_uid()?;
    let dir_stat = rustix::fs::fstat(&dir_fd).map_err(|_| {
        StoreError::new(
            StoreErrorKind::UnsafePath,
            "Unable to inspect secret store directory",
        )
    })?;
    if dir_stat.st_uid != uid || (dir_stat.st_mode & 0o077) != 0 {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Secret store directory failed ownership or permission invariants",
        ));
    }
    let owned = match openat(
        &dir_fd,
        filename,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => {
            return Err(StoreError::new(
                StoreErrorKind::UnsafePath,
                "Secret file symlink rejected",
            ))
        }
        Err(_) => {
            return Err(StoreError::new(
                StoreErrorKind::UnsafePath,
                "Unable to open secret file safely",
            ))
        }
    };
    let file = File::from(owned);
    let meta = file
        .metadata()
        .map_err(|_| StoreError::new(StoreErrorKind::Io, "Unable to read secret file metadata"))?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != uid || (meta.mode() & 0o077) != 0 {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Secret file failed regular-file, ownership, or permission invariants",
        ));
    }
    if meta.len() == 0 || meta.len() > max_bytes as u64 {
        return Err(StoreError::new(
            StoreErrorKind::CorruptRecord,
            "Secret file size is out of bounds",
        ));
    }
    Ok(Some(file))
}

#[cfg(windows)]
fn open_regular_file_for_read_bounded(
    dir: &Path,
    filename: &str,
    max_bytes: usize,
) -> Result<Option<File>, StoreError> {
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
    use cap_std::fs::{Dir, MetadataExt as _, OpenOptions as CapOpenOptions, OpenOptionsExt as _};
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let path = dir.join(filename);
    let link_meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(StoreError::new(
                StoreErrorKind::Io,
                "Unable to stat secret file",
            ))
        }
    };
    if link_meta.file_type().is_symlink()
        || !link_meta.file_type().is_file()
        || link_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Secret file must be a regular non-reparse file",
        ));
    }

    let dir_file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)
        .map_err(|_| {
            StoreError::new(
                StoreErrorKind::UnsafePath,
                "Unable to open secret store directory safely",
            )
        })?;
    let dir_meta = dir_file.metadata().map_err(|_| {
        StoreError::new(
            StoreErrorKind::UnsafePath,
            "Unable to inspect secret store directory",
        )
    })?;
    if !dir_meta.is_dir() || dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Secret store directory must not be a reparse point",
        ));
    }

    let cap_dir = Dir::from_std_file(dir_file);
    let file = match cap_dir.open_with(
        filename,
        CapOpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .follow(FollowSymlinks::No)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT),
    ) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(StoreError::new(
                StoreErrorKind::UnsafePath,
                "Unable to open secret file safely",
            ))
        }
    };
    let meta = file
        .metadata()
        .map_err(|_| StoreError::new(StoreErrorKind::Io, "Unable to read secret file metadata"))?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.nlink() != 1
    {
        return Err(StoreError::new(
            StoreErrorKind::UnsafePath,
            "Secret file failed regular-file invariants",
        ));
    }
    if meta.len() == 0 || meta.len() > max_bytes as u64 {
        return Err(StoreError::new(
            StoreErrorKind::CorruptRecord,
            "Secret file size is out of bounds",
        ));
    }
    Ok(Some(file.into_std()))
}

pub(crate) fn read_regular_file_bounded(
    dir: &Path,
    filename: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, StoreError> {
    let Some(file) = open_regular_file_for_read_bounded(dir, filename, max_bytes)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    let read_res = file.take((max_bytes + 1) as u64).read_to_end(&mut bytes);
    if read_res.is_err() {
        return Err(StoreError::new(
            StoreErrorKind::Io,
            "Unable to read sealed secret file",
        ));
    }
    if bytes.is_empty() || bytes.len() > max_bytes {
        return Err(StoreError::new(
            StoreErrorKind::CorruptRecord,
            "Sealed secret file size is out of bounds",
        ));
    }
    Ok(Some(bytes))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TombstoneState {
    LegacyV1,
    V2LegacyOnly,
    V2RetiringHash([u8; 32]),
    V2RetiringUnreadable,
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn encode_tombstone_v1(service: &str, account: &str) -> [u8; TOMBSTONE_V1_BYTES] {
    let mut out = [0u8; TOMBSTONE_V1_BYTES];
    out[..TOMBSTONE_V1_MAGIC.len()].copy_from_slice(TOMBSTONE_V1_MAGIC);
    let mut hasher = Sha256::new();
    hasher.update(b"morrow-secrets-store:dpapi-v2-tombstone\0");
    hasher.update((service.len() as u64).to_le_bytes());
    hasher.update(service.as_bytes());
    hasher.update((account.len() as u64).to_le_bytes());
    hasher.update(account.as_bytes());
    out[TOMBSTONE_V1_MAGIC.len()..].copy_from_slice(&hasher.finalize());
    out
}

fn encode_tombstone_v2(
    service: &str,
    account: &str,
    mode: u8,
    retired_v2_sha256: [u8; 32],
) -> [u8; TOMBSTONE_BYTES] {
    let mut out = [0u8; TOMBSTONE_BYTES];
    out[0..8].copy_from_slice(TOMBSTONE_V2_MAGIC);
    out[8] = mode;
    out[9..41].copy_from_slice(&retired_v2_sha256);
    let mut hasher = Sha256::new();
    hasher.update(b"morrow-secrets-store:dpapi-v2-tombstone-v2\0");
    hasher.update([mode]);
    hasher.update(retired_v2_sha256);
    hasher.update((service.len() as u64).to_le_bytes());
    hasher.update(service.as_bytes());
    hasher.update((account.len() as u64).to_le_bytes());
    hasher.update(account.as_bytes());
    out[41..73].copy_from_slice(&hasher.finalize());
    out
}

fn inspect_tombstone(
    dir: &Path,
    service: &str,
    key: &SecretKey,
) -> Result<Option<TombstoneState>, StoreError> {
    let tomb_name = key.dpapi_tombstone_filename_for(service);
    let Some(bytes) = read_regular_file_bounded(dir, &tomb_name, TOMBSTONE_BYTES)? else {
        return Ok(None);
    };
    if bytes.len() == TOMBSTONE_V1_BYTES {
        let expected = encode_tombstone_v1(service, key.account());
        if bytes.as_slice() == expected.as_slice() {
            return Ok(Some(TombstoneState::LegacyV1));
        }
        return Err(StoreError::new(
            StoreErrorKind::CorruptRecord,
            "Legacy secret tombstone record is invalid",
        ));
    }
    if bytes.len() == TOMBSTONE_BYTES {
        let mode = bytes[8];
        let mut retired_v2_sha256 = [0u8; 32];
        retired_v2_sha256.copy_from_slice(&bytes[9..41]);
        let expected = encode_tombstone_v2(service, key.account(), mode, retired_v2_sha256);
        if bytes.as_slice() != expected.as_slice() {
            return Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Legacy secret tombstone record is invalid",
            ));
        }
        return match mode {
            TOMBSTONE_MODE_LEGACY_ONLY => {
                if retired_v2_sha256 != [0u8; 32] {
                    return Err(StoreError::new(
                        StoreErrorKind::CorruptRecord,
                        "Legacy secret tombstone record is invalid",
                    ));
                }
                Ok(Some(TombstoneState::V2LegacyOnly))
            }
            TOMBSTONE_MODE_RETIRING_V2 => {
                Ok(Some(TombstoneState::V2RetiringHash(retired_v2_sha256)))
            }
            TOMBSTONE_MODE_RETIRING_UNREADABLE => {
                if retired_v2_sha256 != [0u8; 32] {
                    return Err(StoreError::new(
                        StoreErrorKind::CorruptRecord,
                        "Legacy secret tombstone record is invalid",
                    ));
                }
                Ok(Some(TombstoneState::V2RetiringUnreadable))
            }
            _ => Err(StoreError::new(
                StoreErrorKind::CorruptRecord,
                "Legacy secret tombstone record is invalid",
            )),
        };
    }
    Err(StoreError::new(
        StoreErrorKind::CorruptRecord,
        "Legacy secret tombstone record is invalid",
    ))
}

#[cfg(windows)]
fn is_windows_transient_lock_error(err: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        )
}

#[cfg(not(windows))]
fn remove_file_if_present(path: &Path, err_context: &'static str) -> Result<bool, StoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(StoreError::new(StoreErrorKind::Io, err_context)),
    }
}

#[cfg(windows)]
fn remove_file_if_present(path: &Path, err_context: &'static str) -> Result<bool, StoreError> {
    let mut attempt = 0usize;
    loop {
        match fs::remove_file(path) {
            Ok(()) => return Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err)
                if is_windows_transient_lock_error(&err)
                    && attempt < WINDOWS_TRANSIENT_LOCK_BACKOFF_MS.len() =>
            {
                std::thread::sleep(std::time::Duration::from_millis(
                    WINDOWS_TRANSIENT_LOCK_BACKOFF_MS[attempt],
                ));
                attempt += 1;
                if !verify_safe_target_for_write_or_delete(path)? {
                    return Ok(false);
                }
            }
            Err(_) => return Err(StoreError::new(StoreErrorKind::Io, err_context)),
        }
    }
}

#[cfg(not(windows))]
fn rename_secret_file(tmp: &Path, dest: &Path) -> Result<(), StoreError> {
    fs::rename(tmp, dest).map_err(|_| {
        StoreError::new(
            StoreErrorKind::Io,
            "Unable to atomically publish sealed secret file",
        )
    })
}

#[cfg(windows)]
fn rename_secret_file(tmp: &Path, dest: &Path) -> Result<(), StoreError> {
    let mut attempt = 0usize;
    loop {
        match fs::rename(tmp, dest) {
            Ok(()) => return Ok(()),
            Err(err)
                if is_windows_transient_lock_error(&err)
                    && attempt < WINDOWS_TRANSIENT_LOCK_BACKOFF_MS.len() =>
            {
                std::thread::sleep(std::time::Duration::from_millis(
                    WINDOWS_TRANSIENT_LOCK_BACKOFF_MS[attempt],
                ));
                attempt += 1;
                let _ = verify_safe_target_for_write_or_delete(dest)?;
            }
            Err(_) => {
                return Err(StoreError::new(
                    StoreErrorKind::Io,
                    "Unable to atomically publish sealed secret file",
                ))
            }
        }
    }
}

fn read_regular_secret_bytes(dir: &Path, filename: &str) -> Result<Option<Vec<u8>>, StoreError> {
    read_regular_file_bounded(dir, filename, MAX_CIPHERTEXT_BYTES)
}

pub(crate) fn verify_safe_target_for_write_or_delete(dest: &Path) -> Result<bool, StoreError> {
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
                return Err(StoreError::new(
                    StoreErrorKind::UnsafePath,
                    "Destination secret entry must be a regular non-symlink file",
                ));
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(StoreError::new(
            StoreErrorKind::Io,
            "Unable to inspect destination secret entry",
        )),
    }
}

pub(crate) fn write_atomic_secret_file(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let dest = dir.join(filename);
    verify_safe_target_for_write_or_delete(&dest)?;

    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}.{}.{seq}.tmp",
        filename.trim_start_matches('.'),
        std::process::id()
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
        opts.custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let mut file = opts.open(&tmp).map_err(|_| {
        StoreError::new(
            StoreErrorKind::Io,
            "Unable to create temporary sealed secret file",
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if file
            .set_permissions(fs::Permissions::from_mode(0o600))
            .is_err()
        {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::new(
                StoreErrorKind::Io,
                "Unable to restrict temporary sealed secret file permissions",
            ));
        }
        let Ok(meta) = file.metadata() else {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::new(
                StoreErrorKind::Io,
                "Unable to inspect temporary sealed secret file",
            ));
        };
        let Ok(uid) = current_uid() else {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::new(
                StoreErrorKind::Io,
                "Unable to determine current user identifier",
            ));
        };
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != uid
            || (meta.mode() & 0o777) != 0o600
        {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::new(
                StoreErrorKind::UnsafePath,
                "Temporary sealed secret file failed regular-file invariants",
            ));
        }
    }
    #[cfg(windows)]
    {
        let Ok(meta) = file.metadata() else {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::new(
                StoreErrorKind::Io,
                "Unable to inspect temporary sealed secret file",
            ));
        };
        if !meta.is_file() || is_reparse_point(&meta) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::new(
                StoreErrorKind::UnsafePath,
                "Temporary sealed secret file failed regular-file invariants",
            ));
        }
    }
    if file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(StoreError::new(
            StoreErrorKind::Io,
            "Unable to write temporary sealed secret file",
        ));
    }
    drop(file);
    if let Err(err) = rename_secret_file(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    #[cfg(unix)]
    sync_parent_dir(dir)?;
    Ok(())
}

/// Collision-free file-backed credential store with strict symlink/reparse-point
/// guards and configurable read-only `legacy_dpapi_filename` compatibility fallback.
#[derive(Debug, Clone)]
pub struct FileSecretStore<C> {
    dir: PathBuf,
    service: String,
    codec: C,
    legacy_filename_fallback: bool,
}

impl<C: SealCodec> FileSecretStore<C> {
    pub fn open_or_create(
        dir: impl AsRef<Path>,
        service: impl Into<String>,
        codec: C,
    ) -> Result<Self, StoreError> {
        let service = service.into();
        validate_service(&service)?;
        let dir = dir.as_ref().to_path_buf();
        create_safe_dir_all(&dir)?;
        Ok(Self {
            dir,
            service,
            codec,
            legacy_filename_fallback: true,
        })
    }

    pub fn open_existing(
        dir: impl AsRef<Path>,
        service: impl Into<String>,
        codec: C,
    ) -> Result<Self, StoreError> {
        let service = service.into();
        validate_service(&service)?;
        let dir = dir.as_ref().to_path_buf();
        verify_safe_existing_dir(&dir)?;
        Ok(Self {
            dir,
            service,
            codec,
            legacy_filename_fallback: true,
        })
    }

    pub fn open_or_create_strict(
        dir: impl AsRef<Path>,
        service: impl Into<String>,
        codec: C,
    ) -> Result<Self, StoreError> {
        Self::open_or_create(dir, service, codec).map(Self::without_legacy_fallback)
    }

    pub fn open_existing_strict(
        dir: impl AsRef<Path>,
        service: impl Into<String>,
        codec: C,
    ) -> Result<Self, StoreError> {
        Self::open_existing(dir, service, codec).map(Self::without_legacy_fallback)
    }

    pub fn without_legacy_fallback(mut self) -> Self {
        self.legacy_filename_fallback = false;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Migrates an existing strictly read-only legacy DPAPI file (if present and no
    /// collision-free `v2` file exists yet) into the collision-free `v2` filename.
    /// Leaves the legacy file untouched.
    pub fn migrate_legacy(&self, key: &SecretKey) -> Result<bool, StoreError> {
        if !self.legacy_filename_fallback {
            return Ok(false);
        }
        verify_safe_existing_dir(&self.dir)?;
        if inspect_tombstone(&self.dir, &self.service, key)?.is_some() {
            return Ok(false);
        }
        let v2_name = key.dpapi_filename_for(&self.service);
        if verify_safe_target_for_write_or_delete(&self.dir.join(&v2_name))? {
            return Ok(false);
        }
        let Some(legacy_name) = key.legacy_dpapi_filename_for(&self.service) else {
            return Ok(false);
        };
        let Some(sealed) = read_regular_secret_bytes(&self.dir, &legacy_name)? else {
            return Ok(false);
        };
        let plaintext = self
            .codec
            .unseal_for(&self.service, key.account(), &sealed)?;
        let record = decode_utf8_record(plaintext)?;
        let re_sealed =
            self.codec
                .seal_for(&self.service, key.account(), record.as_storage().as_bytes())?;
        write_atomic_secret_file(&self.dir, &v2_name, &re_sealed)?;
        Ok(true)
    }
}

impl<C: SealCodec> SecretStore for FileSecretStore<C> {
    fn service(&self) -> &str {
        &self.service
    }

    fn get(&self, key: &SecretKey) -> Result<Option<VaultRecord>, StoreError> {
        verify_safe_existing_dir(&self.dir)?;
        let tomb_state = if self.legacy_filename_fallback {
            inspect_tombstone(&self.dir, &self.service, key)?
        } else {
            None
        };
        if matches!(tomb_state, Some(TombstoneState::LegacyV1)) {
            return Ok(None);
        }

        let v2_name = key.dpapi_filename_for(&self.service);
        match read_regular_secret_bytes(&self.dir, &v2_name) {
            Ok(Some(sealed)) => {
                if matches!(
                    tomb_state,
                    Some(TombstoneState::V2RetiringHash(retired))
                        if retired == sha256_bytes(&sealed)
                ) {
                    return Ok(None);
                }
                let plaintext = self
                    .codec
                    .unseal_for(&self.service, key.account(), &sealed)?;
                return decode_utf8_record(plaintext).map(Some);
            }
            Err(err)
                if err.kind() == StoreErrorKind::CorruptRecord
                    && matches!(tomb_state, Some(TombstoneState::V2RetiringUnreadable)) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
            Ok(None) => {}
        }

        if !self.legacy_filename_fallback || tomb_state.is_some() {
            return Ok(None);
        }
        let Some(legacy_name) = key.legacy_dpapi_filename_for(&self.service) else {
            return Ok(None);
        };
        if let Some(sealed) = read_regular_secret_bytes(&self.dir, &legacy_name)? {
            let plaintext = self
                .codec
                .unseal_for(&self.service, key.account(), &sealed)?;
            return decode_utf8_record(plaintext).map(Some);
        }
        Ok(None)
    }

    fn set(&self, key: &SecretKey, record: &VaultRecord) -> Result<(), StoreError> {
        let bytes = record.as_storage().as_bytes();
        if bytes.len() > MAX_SECRET_BYTES {
            return Err(StoreError::new(
                StoreErrorKind::SecretTooLarge,
                "Credential record exceeds maximum allowed size",
            ));
        }
        verify_safe_existing_dir(&self.dir)?;
        let tomb_name = key.dpapi_tombstone_filename_for(&self.service);
        let tomb_path = self.dir.join(&tomb_name);
        let had_tomb = verify_safe_target_for_write_or_delete(&tomb_path)?;

        let v2_name = key.dpapi_filename_for(&self.service);
        let sealed = self.codec.seal_for(&self.service, key.account(), bytes)?;
        let new_sha = sha256_bytes(&sealed);

        if had_tomb {
            match inspect_tombstone(&self.dir, &self.service, key) {
                Ok(Some(TombstoneState::LegacyV1)) => {
                    let downgraded = encode_tombstone_v2(
                        &self.service,
                        key.account(),
                        TOMBSTONE_MODE_LEGACY_ONLY,
                        [0u8; 32],
                    );
                    write_atomic_secret_file(&self.dir, &tomb_name, &downgraded)?;
                }
                Ok(Some(TombstoneState::V2RetiringHash(retired))) if retired == new_sha => {
                    let downgraded = encode_tombstone_v2(
                        &self.service,
                        key.account(),
                        TOMBSTONE_MODE_LEGACY_ONLY,
                        [0u8; 32],
                    );
                    write_atomic_secret_file(&self.dir, &tomb_name, &downgraded)?;
                }
                Ok(_) => {}
                Err(err) if err.kind() == StoreErrorKind::CorruptRecord => {}
                Err(err) => return Err(err),
            }
        }

        // Publish v2 before unlinking the tombstone so a crash/ENOSPC cannot expose legacy.
        write_atomic_secret_file(&self.dir, &v2_name, &sealed)?;

        if had_tomb && verify_safe_target_for_write_or_delete(&tomb_path)? {
            let _ = remove_file_if_present(&tomb_path, "Unable to remove legacy secret tombstone")?;
        }
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<bool, StoreError> {
        verify_safe_existing_dir(&self.dir)?;
        let v2_name = key.dpapi_filename_for(&self.service);
        let v2_path = self.dir.join(&v2_name);
        let mut had_v2 = verify_safe_target_for_write_or_delete(&v2_path)?;
        if !self.legacy_filename_fallback {
            if !had_v2 {
                return Ok(false);
            }
            return remove_file_if_present(&v2_path, "Unable to delete sealed secret file");
        }

        let tomb_name = key.dpapi_tombstone_filename_for(&self.service);
        let tomb_path = self.dir.join(&tomb_name);
        let tomb_entry_exists = verify_safe_target_for_write_or_delete(&tomb_path)?;
        let tomb_state = match inspect_tombstone(&self.dir, &self.service, key) {
            Ok(state) => state,
            Err(err) if err.kind() == StoreErrorKind::CorruptRecord => None,
            Err(err) => return Err(err),
        };

        let mut is_condemned = false;
        let mut was_live_v2 = false;
        let mut retiring_mode = (TOMBSTONE_MODE_RETIRING_UNREADABLE, [0u8; 32]);
        if had_v2 {
            match read_regular_secret_bytes(&self.dir, &v2_name) {
                Ok(Some(v2_bytes)) => {
                    let v2_sha = sha256_bytes(&v2_bytes);
                    if matches!(tomb_state, Some(TombstoneState::LegacyV1))
                        || matches!(
                            tomb_state,
                            Some(TombstoneState::V2RetiringHash(retired)) if retired == v2_sha
                        )
                    {
                        is_condemned = true;
                        was_live_v2 = false;
                    } else {
                        is_condemned = false;
                        was_live_v2 = true;
                        retiring_mode = (TOMBSTONE_MODE_RETIRING_V2, v2_sha);
                    }
                }
                Ok(None) => {
                    had_v2 = false;
                }
                Err(_) => {
                    if matches!(
                        tomb_state,
                        Some(TombstoneState::LegacyV1 | TombstoneState::V2RetiringUnreadable)
                    ) {
                        is_condemned = true;
                        was_live_v2 = false;
                    } else {
                        is_condemned = false;
                        was_live_v2 = true;
                        retiring_mode = (TOMBSTONE_MODE_RETIRING_UNREADABLE, [0u8; 32]);
                    }
                }
            }
        }

        let has_legacy_file = key
            .legacy_dpapi_filename_for(&self.service)
            .map(|legacy_name| verify_safe_target_for_write_or_delete(&self.dir.join(legacy_name)))
            .transpose()?
            .unwrap_or(false);

        if has_legacy_file {
            let existed_before_delete = was_live_v2 || tomb_state.is_none();
            if had_v2 {
                if !is_condemned {
                    // Persist a target-bound retiring tombstone before unlinking v2 so
                    // neither v2 nor legacy can resurrect on crash or AV lock.
                    let retiring_tomb = encode_tombstone_v2(
                        &self.service,
                        key.account(),
                        retiring_mode.0,
                        retiring_mode.1,
                    );
                    write_atomic_secret_file(&self.dir, &tomb_name, &retiring_tomb)?;
                }
                let _ = remove_file_if_present(&v2_path, "Unable to delete sealed secret file")?;
                let legacy_only_tomb = encode_tombstone_v2(
                    &self.service,
                    key.account(),
                    TOMBSTONE_MODE_LEGACY_ONLY,
                    [0u8; 32],
                );
                let _ = write_atomic_secret_file(&self.dir, &tomb_name, &legacy_only_tomb);
            } else {
                match tomb_state {
                    Some(TombstoneState::V2LegacyOnly | TombstoneState::LegacyV1) => {}
                    Some(
                        TombstoneState::V2RetiringHash(_) | TombstoneState::V2RetiringUnreadable,
                    ) => {
                        let legacy_only_tomb = encode_tombstone_v2(
                            &self.service,
                            key.account(),
                            TOMBSTONE_MODE_LEGACY_ONLY,
                            [0u8; 32],
                        );
                        let _ = write_atomic_secret_file(&self.dir, &tomb_name, &legacy_only_tomb);
                    }
                    None => {
                        let legacy_only_tomb = encode_tombstone_v2(
                            &self.service,
                            key.account(),
                            TOMBSTONE_MODE_LEGACY_ONLY,
                            [0u8; 32],
                        );
                        write_atomic_secret_file(&self.dir, &tomb_name, &legacy_only_tomb)?;
                    }
                }
            }
            return Ok(existed_before_delete);
        }

        let existed_before_delete = was_live_v2 || (tomb_entry_exists && tomb_state.is_none());
        if had_v2 {
            let _ = remove_file_if_present(&v2_path, "Unable to delete sealed secret file")?;
        }
        if tomb_entry_exists {
            let _ = remove_file_if_present(&tomb_path, "Unable to delete legacy secret tombstone")?;
        }
        Ok(existed_before_delete)
    }
}

/// Native Windows DPAPI credential store using `CryptProtectData` / `CryptUnprotectData`
/// (`CRYPTPROTECT_UI_FORBIDDEN`), collision-free hashed filenames, and strictly read-only
/// `legacy_dpapi_filename` compatibility fallback.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub struct DpapiStore(FileSecretStore<DpapiCodec>);

#[cfg(windows)]
impl DpapiStore {
    pub fn default_dir() -> Result<PathBuf, StoreError> {
        let local_app_data = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
            StoreError::new(
                StoreErrorKind::Unavailable,
                "LOCALAPPDATA environment variable is unavailable",
            )
        })?;
        let base = PathBuf::from(local_app_data);
        validate_dir_shape(&base)?;
        Ok(base.join(SERVICE).join("secrets"))
    }

    pub fn open_or_create(
        dir: impl AsRef<Path>,
        service: impl Into<String>,
    ) -> Result<Self, StoreError> {
        FileSecretStore::open_or_create(dir, service, DpapiCodec).map(Self)
    }

    pub fn open_existing(
        dir: impl AsRef<Path>,
        service: impl Into<String>,
    ) -> Result<Self, StoreError> {
        FileSecretStore::open_existing(dir, service, DpapiCodec).map(Self)
    }

    pub fn dir(&self) -> &Path {
        self.0.dir()
    }

    pub fn migrate_legacy(&self, key: &SecretKey) -> Result<bool, StoreError> {
        self.0.migrate_legacy(key)
    }
}

#[cfg(windows)]
impl SecretStore for DpapiStore {
    fn service(&self) -> &str {
        self.0.service()
    }

    fn get(&self, key: &SecretKey) -> Result<Option<VaultRecord>, StoreError> {
        self.0.get(key)
    }

    fn set(&self, key: &SecretKey, record: &VaultRecord) -> Result<(), StoreError> {
        self.0.set(key, record)
    }

    fn delete(&self, key: &SecretKey) -> Result<bool, StoreError> {
        self.0.delete(key)
    }
}

#[derive(Default)]
pub struct MemoryStore(HashMap<SecretKey, VaultRecord>);

impl MemoryStore {
    pub fn set(&mut self, key: SecretKey, record: VaultRecord) {
        self.0.insert(key, record);
    }

    pub fn get(&self, key: &SecretKey) -> Option<&VaultRecord> {
        self.0.get(key)
    }

    pub fn delete(&mut self, key: &SecretKey) -> Option<VaultRecord> {
        self.0.remove(key)
    }
}

#[derive(Clone, Copy)]
pub enum Backend {
    Keychain,
    Dpapi,
}

pub enum ReadOutcome {
    Exit(Option<i32>),
    Unavailable,
    Timeout,
    OutputLimit,
    Cancelled,
    Conflict,
}

/// Redacted read result. A present result can contain an empty secret.
pub fn classify_read(backend: Backend, outcome: ReadOutcome) -> Result<bool, &'static str> {
    match (backend, outcome) {
        (_, ReadOutcome::Exit(Some(0))) => Ok(true),
        (Backend::Keychain, ReadOutcome::Exit(Some(44)))
        | (Backend::Dpapi, ReadOutcome::Exit(Some(2))) => Ok(false),
        (_, ReadOutcome::Timeout) => Err("secure_storage_timeout"),
        (_, ReadOutcome::OutputLimit) => Err("secure_storage_output"),
        (_, ReadOutcome::Cancelled) => Err("ABORT_ERR"),
        (_, ReadOutcome::Conflict) => Err("conflict"),
        _ => Err("secure_storage_unavailable"),
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum AccessDecision {
    MissingRefreshToken,
    Cached,
    Refresh,
}

/// Apply after the host checks the provider, purpose, resource, and client binding.
/// Presence means a non-empty token. Times are epoch milliseconds.
pub fn access_decision(
    now_ms: i64,
    expires_at_ms: Option<i64>,
    has_access_token: bool,
    has_refresh_token: bool,
    force_refresh: bool,
    repair_required: bool,
) -> AccessDecision {
    if !has_refresh_token {
        return AccessDecision::MissingRefreshToken;
    }
    if !force_refresh
        && !repair_required
        && has_access_token
        && expires_at_ms.is_some_and(|expiry| expiry != 0 && now_ms < expiry.saturating_sub(60_000))
    {
        return AccessDecision::Cached;
    }
    AccessDecision::Refresh
}

/// Classify an unsuccessful refresh with the same precedence as the host.
/// Provider-supplied messages and unexpected codes never appear in the result.
pub fn refresh_failure(status: Option<u16>, provider_error: Option<&str>) -> (&'static str, bool) {
    match (status, provider_error) {
        (Some(429), _) => ("rate_limit", true),
        (None | Some(408 | 500..), _) | (_, Some("server_error" | "temporarily_unavailable")) => {
            ("oauth_refresh_unavailable", true)
        }
        (
            Some(0..=199 | 300..),
            Some("invalid_grant" | "interaction_required" | "login_required" | "consent_required"),
        ) => ("needs_auth", false),
        (
            Some(0..=199 | 300..),
            Some("invalid_client" | "unauthorized_client" | "invalid_scope"),
        ) => ("oauth_configuration", false),
        _ => ("oauth_refresh_response", true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[derive(Debug)]
    struct SyntheticXorCodec;

    impl SealCodec for SyntheticXorCodec {
        fn seal(&self, plaintext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
            let mut out = Vec::with_capacity(4 + plaintext.len());
            out.extend_from_slice(b"SYN1");
            out.extend(plaintext.iter().map(|b| b ^ 0x5A));
            Ok(Zeroizing::new(out))
        }

        fn unseal(&self, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, StoreError> {
            let Some(payload) = ciphertext.strip_prefix(b"SYN1") else {
                return Err(StoreError::new(
                    StoreErrorKind::CorruptRecord,
                    "synthetic codec header mismatch",
                ));
            };
            let out: Vec<u8> = payload.iter().map(|b| b ^ 0x5A).collect();
            Ok(Zeroizing::new(out))
        }
    }

    fn write_fixture_file(path: &Path, bytes: &[u8]) {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    #[test]
    fn legacy_collision_does_not_alias_memory_records() {
        let mut store = MemoryStore::default();
        let key = || SecretKey::new("id:calendar".into()).unwrap();
        let other = || SecretKey::new("id_calendar".into()).unwrap();
        assert_eq!(
            key().legacy_dpapi_filename(),
            other().legacy_dpapi_filename()
        );
        store.set(key(), VaultRecord::from_storage(String::new()));
        store.set(other(), VaultRecord::from_storage("fixture".into()));
        assert!(store.get(&key()).unwrap().as_storage().is_empty());
        store.delete(&key());
        assert!(store.get(&key()).is_none());
        assert!(store.get(&other()).is_some());
    }

    #[test]
    fn extreme_expiry_does_not_overflow() {
        assert_eq!(
            access_decision(i64::MIN, Some(i64::MIN), true, true, false, false),
            AccessDecision::Refresh
        );
    }

    #[test]
    fn collision_free_dpapi_filenames_distinguish_all_variants() {
        let ids = [
            "",
            "id:calendar",
            "id_calendar",
            "a/b'",
            "a_b__",
            "a'b",
            "a''b",
            "a/b'😀",
            "İ",
            "CON",
        ];
        let mut seen = HashSet::new();
        for id in ids {
            let key = SecretKey::new(id.into()).unwrap();
            let name = key.dpapi_filename();
            assert!(name.starts_with("v2-") && name.ends_with(".dpapi"));
            assert_eq!(name.len(), 73);
            assert!(seen.insert(name), "collision detected for synthetic id");
        }
        let k = SecretKey::new("id:calendar".into()).unwrap();
        assert_ne!(
            k.dpapi_filename_for("morrow-mail"),
            k.dpapi_filename_for("other-service")
        );
    }

    #[test]
    fn error_and_record_redaction_never_leak_secrets() {
        let secret = "super-secret-synthetic-token";
        let record = VaultRecord::from_storage(secret.to_owned());
        assert_eq!(format!("{record:?}"), "VaultRecord([redacted])");

        let bad_utf8 = Zeroizing::new(vec![0xff, 0xfe, 0x61, 0x62]);
        let err = decode_utf8_record(bad_utf8).unwrap_err();
        assert_eq!(err.kind(), StoreErrorKind::InvalidUtf8);
        assert!(!format!("{err:?}").contains("ab"));
        assert!(!format!("{err}").contains("ab"));
    }

    #[test]
    fn file_store_legacy_fallback_migration_and_guards() {
        let dir = private_tempdir();
        let store =
            FileSecretStore::open_or_create(dir.path(), SERVICE, SyntheticXorCodec).unwrap();

        let colon = SecretKey::new("id:calendar".into()).unwrap();
        let underscore = SecretKey::new("id_calendar".into()).unwrap();
        store
            .set(&colon, &VaultRecord::from_storage("colon-secret".into()))
            .unwrap();
        store
            .set(
                &underscore,
                &VaultRecord::from_storage("underscore-secret".into()),
            )
            .unwrap();
        assert_eq!(
            store.get(&colon).unwrap().unwrap().as_storage(),
            "colon-secret"
        );
        assert_eq!(
            store.get(&underscore).unwrap().unwrap().as_storage(),
            "underscore-secret"
        );
        assert!(store.delete(&colon).unwrap());
        assert!(store.get(&colon).unwrap().is_none());
        assert_eq!(
            store.get(&underscore).unwrap().unwrap().as_storage(),
            "underscore-secret"
        );

        // Strictly read-only legacy fallback & explicit migration without modifying legacy file.
        let legacy_key = SecretKey::new("legacy:account".into()).unwrap();
        let legacy_name = legacy_key.legacy_dpapi_filename().unwrap();
        let legacy_path = dir.path().join(&legacy_name);
        let legacy_blob = SyntheticXorCodec.seal(b"legacy-token").unwrap();
        write_fixture_file(&legacy_path, &legacy_blob);
        assert_eq!(
            store.get(&legacy_key).unwrap().unwrap().as_storage(),
            "legacy-token"
        );
        assert!(store.migrate_legacy(&legacy_key).unwrap());
        assert!(!store.migrate_legacy(&legacy_key).unwrap());
        assert!(dir.path().join(legacy_key.dpapi_filename()).is_file());
        assert_eq!(
            fs::read(&legacy_path).unwrap().as_slice(),
            legacy_blob.as_slice()
        );

        // Corrupt v2 file fails closed without falling back to legacy.
        let v2_path = dir.path().join(legacy_key.dpapi_filename());
        fs::write(&v2_path, b"corrupt-bytes").unwrap();
        let err = store.get(&legacy_key).unwrap_err();
        assert_eq!(err.kind(), StoreErrorKind::CorruptRecord);

        // ParentDir traversal is rejected.
        let parent_err = FileSecretStore::open_or_create(
            dir.path().join("../escape"),
            SERVICE,
            SyntheticXorCodec,
        )
        .unwrap_err();
        assert_eq!(parent_err.kind(), StoreErrorKind::UnsafePath);
    }

    #[test]
    fn file_store_long_account_legacy_lookup_returns_ok_none_without_enametoolong() {
        let dir = private_tempdir();
        let store =
            FileSecretStore::open_or_create(dir.path(), SERVICE, SyntheticXorCodec).unwrap();

        let boundary_243 = SecretKey::new("a".repeat(243)).unwrap();
        assert_eq!(
            boundary_243
                .legacy_dpapi_filename_for(SERVICE)
                .map(|s| s.len()),
            Some(255)
        );
        assert!(store.get(&boundary_243).unwrap().is_none());

        let long_244 = SecretKey::new("a".repeat(244)).unwrap();
        assert!(long_244.legacy_dpapi_filename_for(SERVICE).is_none());
        assert!(store.get(&long_244).unwrap().is_none());
        assert!(!store.migrate_legacy(&long_244).unwrap());

        let quoted_243 = SecretKey::new(format!("{}'", "a".repeat(242))).unwrap();
        assert!(quoted_243.legacy_dpapi_filename_for(SERVICE).is_none());
        assert!(store.get(&quoted_243).unwrap().is_none());

        store
            .set(&long_244, &VaultRecord::from_storage("long-secret".into()))
            .unwrap();
        assert_eq!(
            store.get(&long_244).unwrap().unwrap().as_storage(),
            "long-secret"
        );
        assert!(store.delete(&long_244).unwrap());
        assert!(store.get(&long_244).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn file_store_rejects_symlinks_and_loose_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let dir = private_tempdir();
        let store =
            FileSecretStore::open_or_create(dir.path(), SERVICE, SyntheticXorCodec).unwrap();

        let sym_target = dir.path().join("outside-target");
        write_fixture_file(&sym_target, &SyntheticXorCodec.seal(b"trap").unwrap());
        let sym_key = SecretKey::new("symlink-key".into()).unwrap();
        symlink(&sym_target, dir.path().join(sym_key.dpapi_filename())).unwrap();
        let sym_err = store.get(&sym_key).unwrap_err();
        assert_eq!(sym_err.kind(), StoreErrorKind::UnsafePath);
        assert_eq!(
            store.delete(&sym_key).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );

        // Group/other readable secret file must be rejected on Unix.
        let loose_key = SecretKey::new("loose-perm-key".into()).unwrap();
        let loose_path = dir.path().join(loose_key.dpapi_filename());
        write_fixture_file(&loose_path, &SyntheticXorCodec.seal(b"secret").unwrap());
        fs::set_permissions(&loose_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store.get(&loose_key).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_store_rejects_loose_existing_directory_and_creates_private_0700_dirs() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let root = tempfile::tempdir().unwrap();
        let loose_dir = root.path().join("loose-existing");
        fs::create_dir(&loose_dir).unwrap();
        fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o777)).unwrap();

        assert_eq!(
            FileSecretStore::open_existing(&loose_dir, SERVICE, SyntheticXorCodec)
                .unwrap_err()
                .kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            FileSecretStore::open_or_create(&loose_dir, SERVICE, SyntheticXorCodec)
                .unwrap_err()
                .kind(),
            StoreErrorKind::UnsafePath
        );

        let nested_parent = root.path().join("nested-parent");
        let nested_leaf = nested_parent.join("secrets");
        let store =
            FileSecretStore::open_or_create(&nested_leaf, SERVICE, SyntheticXorCodec).unwrap();
        let expected_uid = current_uid().unwrap();
        for created in [&nested_parent, &nested_leaf] {
            let meta = fs::symlink_metadata(created).unwrap();
            assert_eq!(meta.uid(), expected_uid);
            assert_eq!(meta.mode() & 0o777, 0o700);
        }

        let key = SecretKey::new("dir-mode-guard".into()).unwrap();
        store
            .set(&key, &VaultRecord::from_storage("dir-secret".into()))
            .unwrap();
        assert_eq!(
            store.get(&key).unwrap().unwrap().as_storage(),
            "dir-secret"
        );

        // Loosening an existing store directory to 0o777 must fail closed across operations.
        fs::set_permissions(&nested_leaf, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            store.get(&key).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store
                .set(&key, &VaultRecord::from_storage("blocked".into()))
                .unwrap_err()
                .kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store.delete(&key).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        fs::set_permissions(&nested_leaf, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            store.get(&key).unwrap().unwrap().as_storage(),
            "dir-secret"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_keychain_synthetic_roundtrip_and_cleanup() {
        if std::env::var("MORROW_MAIL_SECRETS").is_ok_and(|value| value.trim() == "memory") {
            return;
        }
        struct Cleanup<'a> {
            store: &'a KeychainStore,
            keys: Vec<SecretKey>,
        }
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                for key in &self.keys {
                    let _ = self.store.delete(key);
                }
            }
        }

        let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let service = format!("morrow-mail-sec02-test-{}-{seq}", std::process::id());
        let store = KeychainStore::new(service).unwrap();

        let key_main = SecretKey::new("synthetic:account'1@example.com".into()).unwrap();
        let key_empty = SecretKey::new("synthetic-empty".into()).unwrap();
        let mut cleanup = Cleanup {
            store: &store,
            keys: vec![
                SecretKey::new(key_main.account().to_owned()).unwrap(),
                SecretKey::new(key_empty.account().to_owned()).unwrap(),
            ],
        };

        // Ensure clean initial state.
        let _ = store.delete(&key_main);
        let _ = store.delete(&key_empty);
        assert!(store.get(&key_main).unwrap().is_none());
        assert!(!store.delete(&key_main).unwrap());

        // Empty secret roundtrip.
        store
            .set(&key_empty, &VaultRecord::from_storage(String::new()))
            .unwrap();
        assert_eq!(store.get(&key_empty).unwrap().unwrap().as_storage(), "");

        // Initial write + read + update (SecItemUpdate path) + delete.
        let first = r#"{"refreshToken":"synthetic-sec02-v1","note":"line\nquote'"}"#;
        store
            .set(&key_main, &VaultRecord::from_storage(first.to_owned()))
            .unwrap();
        assert_eq!(store.get(&key_main).unwrap().unwrap().as_storage(), first);

        let updated = r#"{"refreshToken":"synthetic-sec02-v2","unicode":"鑰匙"}"#;
        store
            .set(&key_main, &VaultRecord::from_storage(updated.to_owned()))
            .unwrap();
        assert_eq!(store.get(&key_main).unwrap().unwrap().as_storage(), updated);

        assert!(store.delete(&key_main).unwrap());
        assert!(store.get(&key_main).unwrap().is_none());
        assert!(!store.delete(&key_main).unwrap());

        assert!(store.delete(&key_empty).unwrap());
        cleanup.keys.clear();
    }

    #[cfg(windows)]
    #[test]
    fn windows_dpapi_real_roundtrip_migration_and_tamper_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let store = DpapiStore::open_or_create(dir.path(), SERVICE).unwrap();

        let k1 = SecretKey::new("id:calendar".into()).unwrap();
        let k2 = SecretKey::new("id_calendar".into()).unwrap();
        assert!(store.get(&k1).unwrap().is_none());

        store
            .set(&k1, &VaultRecord::from_storage(String::new()))
            .unwrap();
        assert_eq!(store.get(&k1).unwrap().unwrap().as_storage(), "");

        let payload1 = r#"{"refreshToken":"synthetic-win-1"}"#;
        let payload2 = r#"{"refreshToken":"synthetic-win-2"}"#;
        store
            .set(&k1, &VaultRecord::from_storage(payload1.to_owned()))
            .unwrap();
        store
            .set(&k2, &VaultRecord::from_storage(payload2.to_owned()))
            .unwrap();
        assert_eq!(store.get(&k1).unwrap().unwrap().as_storage(), payload1);
        assert_eq!(store.get(&k2).unwrap().unwrap().as_storage(), payload2);

        // Corrupt 1 bit of ciphertext -> must fail closed.
        let p1 = dir.path().join(k1.dpapi_filename());
        let mut raw = fs::read(&p1).unwrap();
        let mid = raw.len() / 2;
        raw[mid] ^= 0x01;
        fs::write(&p1, &raw).unwrap();
        assert_eq!(
            store.get(&k1).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert!(store.delete(&k1).unwrap());
        assert!(store.get(&k1).unwrap().is_none());

        // Legacy DPAPI file read-only compatibility & migration.
        let legacy_key = SecretKey::new("legacy:win@example.com".into()).unwrap();
        let legacy_name = legacy_key.legacy_dpapi_filename().unwrap();
        let legacy_path = dir.path().join(&legacy_name);
        let sealed_legacy = DpapiCodec.seal(b"legacy-win-secret").unwrap();
        fs::write(&legacy_path, &*sealed_legacy).unwrap();
        assert_eq!(
            store.get(&legacy_key).unwrap().unwrap().as_storage(),
            "legacy-win-secret"
        );
        assert!(store.migrate_legacy(&legacy_key).unwrap());
        assert!(!store.migrate_legacy(&legacy_key).unwrap());
        assert!(dir.path().join(legacy_key.dpapi_filename()).is_file());
        assert_eq!(
            fs::read(&legacy_path).unwrap().as_slice(),
            sealed_legacy.as_slice()
        );

        let colliding_key = SecretKey::new("legacy_win@example.com".into()).unwrap();
        assert_eq!(colliding_key.legacy_dpapi_filename(), Some(legacy_name));
        assert!(store.delete(&legacy_key).unwrap());
        assert!(!store.delete(&legacy_key).unwrap());
        assert!(store.get(&legacy_key).unwrap().is_none());
        assert!(!store.migrate_legacy(&legacy_key).unwrap());
        assert_eq!(
            store.get(&colliding_key).unwrap().unwrap().as_storage(),
            "legacy-win-secret"
        );

        store
            .set(
                &legacy_key,
                &VaultRecord::from_storage("reconnected-win".into()),
            )
            .unwrap();
        assert_eq!(
            store.get(&legacy_key).unwrap().unwrap().as_storage(),
            "reconnected-win"
        );
        assert!(!dir
            .path()
            .join(legacy_key.dpapi_tombstone_filename_for(SERVICE))
            .exists());
        assert_eq!(
            store.get(&colliding_key).unwrap().unwrap().as_storage(),
            "legacy-win-secret"
        );
        assert_eq!(
            fs::read(&legacy_path).unwrap().as_slice(),
            sealed_legacy.as_slice()
        );
    }

    #[test]
    fn file_store_delete_blocks_legacy_resurrection_and_allows_recreate() {
        // T1: migrate_legacy / set -> delete -> get == None (read-only legacy preserved).
        let dir_t1 = private_tempdir();
        let store_t1 =
            FileSecretStore::open_or_create(dir_t1.path(), SERVICE, SyntheticXorCodec).unwrap();
        let key_t1 = SecretKey::new("t1:user@example.com".into()).unwrap();
        let legacy_path_t1 = dir_t1.path().join(key_t1.legacy_dpapi_filename().unwrap());
        let legacy_blob_t1 = SyntheticXorCodec.seal(b"legacy-token-t1").unwrap();
        let legacy_sha_t1 = Sha256::digest(&*legacy_blob_t1);
        write_fixture_file(&legacy_path_t1, &legacy_blob_t1);

        assert!(store_t1.migrate_legacy(&key_t1).unwrap());
        assert!(store_t1.delete(&key_t1).unwrap());
        assert!(store_t1.get(&key_t1).unwrap().is_none());
        assert!(!store_t1.delete(&key_t1).unwrap());
        assert!(!store_t1.migrate_legacy(&key_t1).unwrap());
        let reopened =
            FileSecretStore::open_existing(dir_t1.path(), SERVICE, SyntheticXorCodec).unwrap();
        assert!(reopened.get(&key_t1).unwrap().is_none());
        assert_eq!(
            Sha256::digest(fs::read(&legacy_path_t1).unwrap()),
            legacy_sha_t1
        );
        assert_eq!(
            fs::read(&legacy_path_t1).unwrap().as_slice(),
            legacy_blob_t1.as_slice()
        );

        // T3: recreate after tombstone -> tombstone cleared -> re-delete -> legacy stays blocked.
        store_t1
            .set(&key_t1, &VaultRecord::from_storage("fresh-t3".into()))
            .unwrap();
        let tomb_path_t1 = dir_t1
            .path()
            .join(key_t1.dpapi_tombstone_filename_for(SERVICE));
        assert!(!tomb_path_t1.exists());
        assert_eq!(
            store_t1.get(&key_t1).unwrap().unwrap().as_storage(),
            "fresh-t3"
        );
        assert!(store_t1.delete(&key_t1).unwrap());
        assert!(store_t1.get(&key_t1).unwrap().is_none());
        assert!(tomb_path_t1.is_file());
        assert_eq!(
            Sha256::digest(fs::read(&legacy_path_t1).unwrap()),
            legacy_sha_t1
        );

        // Strict handle `set` also clears an existing tombstone.
        let strict_t1 =
            FileSecretStore::open_existing_strict(dir_t1.path(), SERVICE, SyntheticXorCodec)
                .unwrap();
        strict_t1
            .set(&key_t1, &VaultRecord::from_storage("strict-t3".into()))
            .unwrap();
        assert!(!tomb_path_t1.exists());
        assert_eq!(
            store_t1.get(&key_t1).unwrap().unwrap().as_storage(),
            "strict-t3"
        );
        assert!(store_t1.delete(&key_t1).unwrap());
        assert!(store_t1.get(&key_t1).unwrap().is_none());

        // T2: pure legacy account deleted directly without prior set/migrate_legacy.
        let dir_t2 = private_tempdir();
        let store_t2 =
            FileSecretStore::open_or_create(dir_t2.path(), SERVICE, SyntheticXorCodec).unwrap();
        let key_t2 = SecretKey::new("t2:only-legacy".into()).unwrap();
        let legacy_path_t2 = dir_t2.path().join(key_t2.legacy_dpapi_filename().unwrap());
        let legacy_blob_t2 = SyntheticXorCodec.seal(b"legacy-only-t2").unwrap();
        let legacy_sha_t2 = Sha256::digest(&*legacy_blob_t2);
        write_fixture_file(&legacy_path_t2, &legacy_blob_t2);
        assert!(!dir_t2.path().join(key_t2.dpapi_filename()).exists());

        assert!(store_t2.delete(&key_t2).unwrap());
        assert!(store_t2.get(&key_t2).unwrap().is_none());
        assert!(!store_t2.migrate_legacy(&key_t2).unwrap());
        assert!(!store_t2.delete(&key_t2).unwrap());
        assert_eq!(
            Sha256::digest(fs::read(&legacy_path_t2).unwrap()),
            legacy_sha_t2
        );
    }

    #[test]
    fn file_store_tombstone_isolates_colliding_keys_and_skips_non_legacy() {
        // T4 Scenario A: set -> delete on colliding key preserves shared legacy file for peer.
        let dir_a = private_tempdir();
        let store_a =
            FileSecretStore::open_or_create(dir_a.path(), SERVICE, SyntheticXorCodec).unwrap();
        let colon = SecretKey::new("id:calendar".into()).unwrap();
        let underscore = SecretKey::new("id_calendar".into()).unwrap();
        let legacy_name = colon.legacy_dpapi_filename().unwrap();
        assert_eq!(
            underscore.legacy_dpapi_filename().as_deref(),
            Some(legacy_name.as_str())
        );
        let legacy_path = dir_a.path().join(&legacy_name);
        let legacy_blob = SyntheticXorCodec.seal(b"legacy-underscore").unwrap();
        write_fixture_file(&legacy_path, &legacy_blob);

        store_a
            .set(&colon, &VaultRecord::from_storage("colon-v2".into()))
            .unwrap();
        assert!(store_a.delete(&colon).unwrap());
        assert!(store_a.get(&colon).unwrap().is_none());
        assert!(!store_a.migrate_legacy(&colon).unwrap());
        assert_eq!(
            store_a.get(&underscore).unwrap().unwrap().as_storage(),
            "legacy-underscore"
        );
        assert!(store_a.migrate_legacy(&underscore).unwrap());
        assert_eq!(
            store_a.get(&underscore).unwrap().unwrap().as_storage(),
            "legacy-underscore"
        );
        assert_eq!(
            fs::read(&legacy_path).unwrap().as_slice(),
            legacy_blob.as_slice()
        );

        // T4 Scenario B: direct delete on colliding key without prior set/migrate.
        let dir_b = private_tempdir();
        let store_b =
            FileSecretStore::open_or_create(dir_b.path(), SERVICE, SyntheticXorCodec).unwrap();
        let acc_colon = SecretKey::new("acc:gmail".into()).unwrap();
        let acc_under = SecretKey::new("acc_gmail".into()).unwrap();
        let gmail_legacy_path = dir_b
            .path()
            .join(acc_colon.legacy_dpapi_filename().unwrap());
        let gmail_blob = SyntheticXorCodec.seal(b"legacy-gmail").unwrap();
        write_fixture_file(&gmail_legacy_path, &gmail_blob);

        assert!(store_b.delete(&acc_colon).unwrap());
        assert!(store_b.get(&acc_colon).unwrap().is_none());
        assert!(!store_b.migrate_legacy(&acc_colon).unwrap());
        assert_eq!(
            store_b.get(&acc_under).unwrap().unwrap().as_storage(),
            "legacy-gmail"
        );
        assert!(store_b.migrate_legacy(&acc_under).unwrap());
        assert_eq!(
            fs::read(&gmail_legacy_path).unwrap().as_slice(),
            gmail_blob.as_slice()
        );

        // T5: deleting keys without a legacy file writes zero tombstone files.
        let dir_t5 = private_tempdir();
        let store_t5 =
            FileSecretStore::open_or_create(dir_t5.path(), SERVICE, SyntheticXorCodec).unwrap();
        let plain = SecretKey::new("plain-no-legacy".into()).unwrap();
        let long_key = SecretKey::new("a".repeat(244)).unwrap();
        for key in [&plain, &long_key] {
            assert!(!store_t5.delete(key).unwrap());
            store_t5
                .set(key, &VaultRecord::from_storage("ephemeral".into()))
                .unwrap();
            assert!(store_t5.delete(key).unwrap());
            assert!(store_t5.get(key).unwrap().is_none());
        }
        let tombstones: Vec<String> = fs::read_dir(dir_t5.path())
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                name.ends_with(".tombstone").then_some(name)
            })
            .collect();
        assert!(tombstones.is_empty(), "unexpected tombstone files created");
    }

    #[test]
    fn file_store_tombstone_wins_over_interrupted_v2() {
        // T7: interrupted delete() -> Tombstone-Wins (Ok(None)) for both MMTOMB2 retiring
        // tombstones and legacy MMTOMB1 tombstones, and retry delete() cleans up v2 and
        // converges tombstone to MMTOMB2(LEGACY_ONLY).
        let dir = private_tempdir();
        let store =
            FileSecretStore::open_or_create(dir.path(), SERVICE, SyntheticXorCodec).unwrap();
        let key = SecretKey::new("t7:crashed-delete".into()).unwrap();
        let legacy_path = dir.path().join(key.legacy_dpapi_filename().unwrap());
        write_fixture_file(&legacy_path, &SyntheticXorCodec.seal(b"legacy-t7").unwrap());

        let v2_name = key.dpapi_filename();
        let tomb_name = key.dpapi_tombstone_filename_for(SERVICE);
        assert!(!tomb_name.starts_with("v2-"));
        assert!(tomb_name.starts_with(".v2-") && tomb_name.ends_with(".tombstone"));

        let v2_sealed = SyntheticXorCodec.seal(b"stale-v2-t7").unwrap();
        let v2_sha = sha256_bytes(&v2_sealed);

        // (a) MMTOMB2(RETIRING_V2, sha256(v2_old)) + v2_old
        write_atomic_secret_file(dir.path(), &v2_name, &v2_sealed).unwrap();
        let retiring_v2 =
            encode_tombstone_v2(SERVICE, key.account(), TOMBSTONE_MODE_RETIRING_V2, v2_sha);
        write_atomic_secret_file(dir.path(), &tomb_name, &retiring_v2).unwrap();

        assert!(store.get(&key).unwrap().is_none());
        assert!(!store.migrate_legacy(&key).unwrap());
        assert!(!store.delete(&key).unwrap());
        assert!(!dir.path().join(&v2_name).exists());
        assert_eq!(
            inspect_tombstone(dir.path(), SERVICE, &key).unwrap(),
            Some(TombstoneState::V2LegacyOnly)
        );

        // (b) Backward-compatible MMTOMB1 (40B) + v2_old
        write_atomic_secret_file(dir.path(), &v2_name, &v2_sealed).unwrap();
        let tomb_v1 = encode_tombstone_v1(SERVICE, key.account());
        write_atomic_secret_file(dir.path(), &tomb_name, &tomb_v1).unwrap();

        assert!(store.get(&key).unwrap().is_none());
        assert!(!store.migrate_legacy(&key).unwrap());
        assert!(!store.delete(&key).unwrap());
        assert!(!dir.path().join(&v2_name).exists());
        assert_eq!(
            inspect_tombstone(dir.path(), SERVICE, &key).unwrap(),
            Some(TombstoneState::V2LegacyOnly)
        );

        // (c) MMTOMB2(RETIRING_UNREADABLE) + corrupt 0-byte v2
        write_atomic_secret_file(dir.path(), &v2_name, b"").unwrap();
        let retiring_unreadable = encode_tombstone_v2(
            SERVICE,
            key.account(),
            TOMBSTONE_MODE_RETIRING_UNREADABLE,
            [0u8; 32],
        );
        write_atomic_secret_file(dir.path(), &tomb_name, &retiring_unreadable).unwrap();

        assert!(store.get(&key).unwrap().is_none());
        assert!(!store.migrate_legacy(&key).unwrap());
        assert!(!store.delete(&key).unwrap());
        assert!(!dir.path().join(&v2_name).exists());
        assert_eq!(
            inspect_tombstone(dir.path(), SERVICE, &key).unwrap(),
            Some(TombstoneState::V2LegacyOnly)
        );

        // Re-seed MMTOMB1 simultaneous state and verify `set` upgrades and clears tombstone cleanly.
        write_atomic_secret_file(dir.path(), &v2_name, &v2_sealed).unwrap();
        write_atomic_secret_file(dir.path(), &tomb_name, &tomb_v1).unwrap();
        store
            .set(&key, &VaultRecord::from_storage("fresh-t7".into()))
            .unwrap();
        assert!(!dir.path().join(&tomb_name).exists());
        assert_eq!(store.get(&key).unwrap().unwrap().as_storage(), "fresh-t7");
    }

    #[cfg(unix)]
    #[test]
    fn file_store_tombstone_enforces_nofollow_hardlink_perms_and_integrity() {
        use std::os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _};

        // T6: mode 0o600, nlink == 1, reject symlink/hardlink/0o644, fail-closed on swap/corrupt.
        let dir = private_tempdir();
        let store =
            FileSecretStore::open_or_create(dir.path(), SERVICE, SyntheticXorCodec).unwrap();
        let key_a = SecretKey::new("t6:a".into()).unwrap();
        let key_b = SecretKey::new("t6:b".into()).unwrap();
        let legacy_a = dir.path().join(key_a.legacy_dpapi_filename().unwrap());
        let legacy_b = dir.path().join(key_b.legacy_dpapi_filename().unwrap());
        write_fixture_file(&legacy_a, &SyntheticXorCodec.seal(b"legacy-a").unwrap());
        write_fixture_file(&legacy_b, &SyntheticXorCodec.seal(b"legacy-b").unwrap());

        assert!(store.delete(&key_a).unwrap());
        assert!(store.delete(&key_b).unwrap());
        let tomb_a = dir.path().join(key_a.dpapi_tombstone_filename_for(SERVICE));
        let tomb_b = dir.path().join(key_b.dpapi_tombstone_filename_for(SERVICE));
        let meta_a = fs::symlink_metadata(&tomb_a).unwrap();
        assert!(meta_a.is_file());
        assert_eq!(meta_a.nlink(), 1);
        assert_eq!(meta_a.mode() & 0o777, 0o600);
        assert_eq!(meta_a.len(), TOMBSTONE_BYTES as u64);

        // Symlink tombstone -> UnsafePath across get, migrate_legacy, delete, set.
        fs::remove_file(&tomb_b).unwrap();
        symlink(&tomb_a, &tomb_b).unwrap();
        assert_eq!(
            store.get(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store.migrate_legacy(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store.delete(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store
                .set(&key_b, &VaultRecord::from_storage("blocked".into()))
                .unwrap_err()
                .kind(),
            StoreErrorKind::UnsafePath
        );

        // Hardlink tombstone (nlink == 2) -> UnsafePath on get, migrate_legacy, delete.
        fs::remove_file(&tomb_b).unwrap();
        fs::hard_link(&tomb_a, &tomb_b).unwrap();
        assert_eq!(
            store.get(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store.migrate_legacy(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store.delete(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );

        // Loose permissions (0o644) -> UnsafePath on get, migrate_legacy, delete.
        fs::remove_file(&tomb_b).unwrap();
        let valid_b = encode_tombstone_v2(
            SERVICE,
            key_b.account(),
            TOMBSTONE_MODE_LEGACY_ONLY,
            [0u8; 32],
        );
        write_fixture_file(&tomb_b, &valid_b);
        fs::set_permissions(&tomb_b, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            store.get(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store.migrate_legacy(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );
        assert_eq!(
            store.delete(&key_b).unwrap_err().kind(),
            StoreErrorKind::UnsafePath
        );

        // Cross-key tombstone swap -> CorruptRecord (no legacy fallback), repairable via delete.
        fs::set_permissions(&tomb_b, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&tomb_b, fs::read(&tomb_a).unwrap()).unwrap();
        assert_eq!(
            store.get(&key_b).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert_eq!(
            store.migrate_legacy(&key_b).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert!(store.delete(&key_b).unwrap());
        assert!(store.get(&key_b).unwrap().is_none());

        // Truncated 0-byte tombstone -> CorruptRecord, repairable via set.
        fs::write(&tomb_b, b"").unwrap();
        assert_eq!(
            store.get(&key_b).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert_eq!(
            store.migrate_legacy(&key_b).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        store
            .set(&key_b, &VaultRecord::from_storage("repaired-b".into()))
            .unwrap();
        assert!(!tomb_b.exists());
        assert_eq!(
            store.get(&key_b).unwrap().unwrap().as_storage(),
            "repaired-b"
        );

        // Garbage / oversized tombstone -> CorruptRecord, repairable via delete.
        assert!(store.delete(&key_b).unwrap());
        fs::write(&tomb_b, [b'X'; TOMBSTONE_BYTES + 1]).unwrap();
        assert_eq!(
            store.get(&key_b).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert_eq!(
            store.migrate_legacy(&key_b).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );
        assert!(store.delete(&key_b).unwrap());
        assert!(store.get(&key_b).unwrap().is_none());
    }

    #[test]
    fn file_store_interrupted_set_does_not_mask_new_v2_or_misreport_delete() {
        let dir = private_tempdir();
        let store =
            FileSecretStore::open_or_create(dir.path(), SERVICE, SyntheticXorCodec).unwrap();
        let key = SecretKey::new("t9:interrupted-set".into()).unwrap();
        let legacy_path = dir.path().join(key.legacy_dpapi_filename().unwrap());
        write_fixture_file(&legacy_path, &SyntheticXorCodec.seal(b"legacy-t9").unwrap());

        // (a) Interrupted set() leaving MMTOMB2(LEGACY_ONLY) beside new v2.
        assert!(store.delete(&key).unwrap());
        let tomb_name = key.dpapi_tombstone_filename_for(SERVICE);
        let tomb_path = dir.path().join(&tomb_name);
        let legacy_only_tomb = fs::read(&tomb_path).unwrap();
        assert_eq!(legacy_only_tomb.len(), TOMBSTONE_BYTES);

        store
            .set(&key, &VaultRecord::from_storage("new-v2".into()))
            .unwrap();
        assert!(!tomb_path.exists());

        write_atomic_secret_file(dir.path(), &tomb_name, &legacy_only_tomb).unwrap();
        assert_eq!(store.get(&key).unwrap().unwrap().as_storage(), "new-v2");
        assert!(store.delete(&key).unwrap());
        assert!(store.get(&key).unwrap().is_none());
        assert!(!store.delete(&key).unwrap());

        // Interrupted set() leaving an older MMTOMB2(RETIRING_V2, sha256(older_v2)) beside new v2.
        let older_sealed = SyntheticXorCodec.seal(b"older-v2").unwrap();
        let older_retiring_tomb = encode_tombstone_v2(
            SERVICE,
            key.account(),
            TOMBSTONE_MODE_RETIRING_V2,
            sha256_bytes(&older_sealed),
        );
        store
            .set(
                &key,
                &VaultRecord::from_storage("new-v2-after-retiring".into()),
            )
            .unwrap();
        write_atomic_secret_file(dir.path(), &tomb_name, &older_retiring_tomb).unwrap();
        assert_eq!(
            store.get(&key).unwrap().unwrap().as_storage(),
            "new-v2-after-retiring"
        );
        assert!(store.delete(&key).unwrap());
        assert!(store.get(&key).unwrap().is_none());
        assert!(!store.delete(&key).unwrap());

        // (b) Deterministic same-ciphertext re-set after interrupted delete():
        // seed (V_same, MMTOMB2(RETIRING_V2, sha256(V_same)), L), then set("same-secret").
        let v2_name = key.dpapi_filename();
        let same_sealed = SyntheticXorCodec.seal(b"same-secret").unwrap();
        let same_retiring_tomb = encode_tombstone_v2(
            SERVICE,
            key.account(),
            TOMBSTONE_MODE_RETIRING_V2,
            sha256_bytes(&same_sealed),
        );
        write_atomic_secret_file(dir.path(), &v2_name, &same_sealed).unwrap();
        write_atomic_secret_file(dir.path(), &tomb_name, &same_retiring_tomb).unwrap();
        assert!(store.get(&key).unwrap().is_none());

        store
            .set(&key, &VaultRecord::from_storage("same-secret".into()))
            .unwrap();
        assert!(!tomb_path.exists());
        assert_eq!(
            store.get(&key).unwrap().unwrap().as_storage(),
            "same-secret"
        );

        // Simulate crash right after set()'s pre-downgrade + v2 publish (before unlink(T)):
        // tombstone is now LEGACY_ONLY so same-secret is never masked.
        write_atomic_secret_file(dir.path(), &tomb_name, &legacy_only_tomb).unwrap();
        assert_eq!(
            store.get(&key).unwrap().unwrap().as_storage(),
            "same-secret"
        );

        // (c) Tombstone security checks MUST still run fail-closed even when valid v2 exists.
        // Corrupt / malformed MMTOMB2 bytes (wrong mode, non-zero hash for LEGACY_ONLY, truncated).
        let bad_mode = encode_tombstone_v2(SERVICE, key.account(), 0x7F, [0u8; 32]);
        write_atomic_secret_file(dir.path(), &tomb_name, &bad_mode).unwrap();
        assert_eq!(
            store.get(&key).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );

        let nonzero_legacy_only = encode_tombstone_v2(
            SERVICE,
            key.account(),
            TOMBSTONE_MODE_LEGACY_ONLY,
            [0xAB; 32],
        );
        write_atomic_secret_file(dir.path(), &tomb_name, &nonzero_legacy_only).unwrap();
        assert_eq!(
            store.get(&key).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );

        let nonzero_unreadable = encode_tombstone_v2(
            SERVICE,
            key.account(),
            TOMBSTONE_MODE_RETIRING_UNREADABLE,
            [0xCD; 32],
        );
        write_atomic_secret_file(dir.path(), &tomb_name, &nonzero_unreadable).unwrap();
        assert_eq!(
            store.get(&key).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );

        write_atomic_secret_file(dir.path(), &tomb_name, b"short").unwrap();
        assert_eq!(
            store.get(&key).unwrap_err().kind(),
            StoreErrorKind::CorruptRecord
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt as _};

            let peer_key = SecretKey::new("t9:peer".into()).unwrap();
            let peer_tomb = dir
                .path()
                .join(peer_key.dpapi_tombstone_filename_for(SERVICE));
            let peer_bytes = encode_tombstone_v2(
                SERVICE,
                peer_key.account(),
                TOMBSTONE_MODE_LEGACY_ONLY,
                [0u8; 32],
            );
            write_fixture_file(&peer_tomb, &peer_bytes);

            // Symlink tombstone with live v2 present -> UnsafePath.
            fs::remove_file(&tomb_path).unwrap();
            symlink(&peer_tomb, &tomb_path).unwrap();
            assert_eq!(
                store.get(&key).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );

            // Hardlink tombstone (nlink == 2) with live v2 present -> UnsafePath.
            fs::remove_file(&tomb_path).unwrap();
            fs::hard_link(&peer_tomb, &tomb_path).unwrap();
            assert_eq!(
                store.get(&key).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );

            // Loose permissions (0o644) tombstone with live v2 present -> UnsafePath.
            fs::remove_file(&tomb_path).unwrap();
            write_fixture_file(&tomb_path, &legacy_only_tomb);
            fs::set_permissions(&tomb_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                store.get(&key).unwrap_err().kind(),
                StoreErrorKind::UnsafePath
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn file_store_windows_read_handle_allows_concurrent_set_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            FileSecretStore::open_or_create(dir.path(), SERVICE, SyntheticXorCodec).unwrap();
        let key = SecretKey::new("win:concurrent-share".into()).unwrap();
        let filename = key.dpapi_filename_for(SERVICE);

        store
            .set(&key, &VaultRecord::from_storage("v1-secret".into()))
            .unwrap();

        // Hold an active reader handle opened through `open_regular_file_for_read_bounded`
        // while `set()` atomically replaces the file via rename.
        let mut reader_during_set =
            open_regular_file_for_read_bounded(dir.path(), &filename, MAX_CIPHERTEXT_BYTES)
                .unwrap()
                .expect("expected existing secret file handle");

        store
            .set(&key, &VaultRecord::from_storage("v2-secret".into()))
            .unwrap();

        let mut old_bytes = Vec::new();
        reader_during_set.read_to_end(&mut old_bytes).unwrap();
        assert_eq!(
            SyntheticXorCodec.unseal(&old_bytes).unwrap().as_slice(),
            b"v1-secret".as_slice()
        );
        drop(reader_during_set);

        assert_eq!(store.get(&key).unwrap().unwrap().as_storage(), "v2-secret");

        // Hold an active reader handle while `delete()` unlinks the file.
        let mut reader_during_delete =
            open_regular_file_for_read_bounded(dir.path(), &filename, MAX_CIPHERTEXT_BYTES)
                .unwrap()
                .expect("expected updated secret file handle");

        assert!(store.delete(&key).unwrap());

        let mut deleted_bytes = Vec::new();
        reader_during_delete
            .read_to_end(&mut deleted_bytes)
            .unwrap();
        assert_eq!(
            SyntheticXorCodec.unseal(&deleted_bytes).unwrap().as_slice(),
            b"v2-secret".as_slice()
        );
        drop(reader_during_delete);

        assert!(store.get(&key).unwrap().is_none());
    }
}
