use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use regex::Regex;
use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};
use zeroize::Zeroizing;

pub const PREFIX: &str = "morrow-message://open/v1/";
pub const KEY_FILE: &str = "local-message-link.key";
const KEY_BYTES: usize = 32;
const MAX_ENVELOPE_BYTES: usize = 600;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    InvalidProfileDir,
    InvalidInput,
    InvalidUri,
    KeyNotFound,
    InvalidKey,
    Storage,
    DecryptionFailed,
    InvalidPayload,
    ProofMismatch,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidProfileDir => "Invalid profile directory for local message link",
            Self::InvalidInput => "Invalid local message link target or proof",
            Self::InvalidUri => "Invalid local message link URI",
            Self::KeyNotFound => "Local message link key not found",
            Self::InvalidKey => "Invalid local message link key",
            Self::Storage => "This profile location cannot safely create local message links.",
            Self::DecryptionFailed => "Local message link authentication failed",
            Self::InvalidPayload => "Invalid local message link payload",
            Self::ProofMismatch => "Local message link proof mismatch",
        };
        f.write_str(message)
    }
}

impl std::error::Error for LinkError {}

struct KeyBytes(Zeroizing<[u8; KEY_BYTES]>);

impl fmt::Debug for KeyBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyBytes([REDACTED])")
    }
}

pub struct Envelope {
    bytes: Vec<u8>,
}

impl Envelope {
    pub fn parts(&self) -> (&[u8], &[u8], &[u8]) {
        let (nonce, remainder) = self.bytes.split_at(IV_BYTES);
        let (tag, ciphertext) = remainder.split_at(TAG_BYTES);
        (nonce, tag, ciphertext)
    }
}

pub fn parse(link: &str) -> Option<Envelope> {
    if link.len() > PREFIX.len() + MAX_ENVELOPE_BYTES * 2 {
        return None;
    }
    let token = link.strip_prefix(PREFIX)?;
    if token.is_empty()
        || token.len() > (MAX_ENVELOPE_BYTES * 4).div_ceil(3)
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
    if bytes.len() <= IV_BYTES + TAG_BYTES || bytes.len() > MAX_ENVELOPE_BYTES {
        return None;
    }
    if URL_SAFE_NO_PAD.encode(&bytes) != token {
        return None;
    }
    Some(Envelope { bytes })
}

fn identifier(text: &str) -> bool {
    static PROHIBITED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").unwrap());
    !text.is_empty() && text.len() <= 200 && !PROHIBITED.is_match(text)
}

fn valid_proof(proof: &str) -> bool {
    proof.len() == 64
        && proof
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub account_id: String,
    pub message_id: String,
}

#[cfg(windows)]
fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(OsString::from(format!(r"\\{rest}")));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(OsString::from(rest));
    }
    path
}

#[cfg(not(windows))]
fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    path
}

fn validate_profile_dir(profile_dir: &Path) -> Result<PathBuf, LinkError> {
    if profile_dir.as_os_str().is_empty()
        || profile_dir
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(LinkError::InvalidProfileDir);
    }
    let meta = fs::symlink_metadata(profile_dir).map_err(|_| LinkError::InvalidProfileDir)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(LinkError::InvalidProfileDir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(LinkError::InvalidProfileDir);
        }
    }
    let canonical = fs::canonicalize(profile_dir).map_err(|_| LinkError::InvalidProfileDir)?;
    let clean = strip_windows_verbatim(canonical);
    let canon_meta = fs::symlink_metadata(&clean).map_err(|_| LinkError::InvalidProfileDir)?;
    if !canon_meta.is_dir() || canon_meta.file_type().is_symlink() {
        return Err(LinkError::InvalidProfileDir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if canon_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(LinkError::InvalidProfileDir);
        }
    }
    Ok(clean)
}

fn aad_context(canonical_profile: &Path) -> Result<String, LinkError> {
    let dir_str = canonical_profile
        .to_str()
        .ok_or(LinkError::InvalidProfileDir)?;
    Ok(format!("{PREFIX}{dir_str}"))
}

#[cfg(unix)]
fn open_key_for_read(profile_dir: &Path) -> Result<File, LinkError> {
    use rustix::{
        fs::{open, openat, Mode, OFlags},
        io::Errno,
        process::getuid,
    };
    use std::os::unix::fs::MetadataExt as _;

    let key_path = profile_dir.join(KEY_FILE);
    let link_meta = match fs::symlink_metadata(&key_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(LinkError::KeyNotFound),
        Err(_) => return Err(LinkError::InvalidKey),
    };
    if link_meta.file_type().is_symlink()
        || !link_meta.file_type().is_file()
        || link_meta.nlink() != 1
    {
        return Err(LinkError::InvalidKey);
    }

    let dir_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let dir_fd = open(profile_dir, dir_flags, Mode::empty()).map_err(|err| match err {
        Errno::NOENT => LinkError::KeyNotFound,
        _ => LinkError::InvalidProfileDir,
    })?;
    let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let owned = openat(&dir_fd, KEY_FILE, file_flags, Mode::empty()).map_err(|err| match err {
        Errno::NOENT => LinkError::KeyNotFound,
        _ => LinkError::InvalidKey,
    })?;
    let file = File::from(owned);
    let meta = file.metadata().map_err(|_| LinkError::InvalidKey)?;
    if !meta.is_file()
        || meta.len() != KEY_BYTES as u64
        || meta.nlink() != 1
        || meta.dev() != link_meta.dev()
        || meta.ino() != link_meta.ino()
        || (meta.mode() & 0o077) != 0
        || meta.uid() != getuid().as_raw()
    {
        return Err(LinkError::InvalidKey);
    }
    Ok(file)
}

#[cfg(windows)]
fn open_key_for_read(profile_dir: &Path) -> Result<File, LinkError> {
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
    use cap_std::fs::{Dir, MetadataExt as _, OpenOptions as CapOpenOptions, OpenOptionsExt as _};
    use std::fs::OpenOptions;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let key_path = profile_dir.join(KEY_FILE);
    let link_meta = match fs::symlink_metadata(&key_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(LinkError::KeyNotFound),
        Err(_) => return Err(LinkError::InvalidKey),
    };
    if link_meta.file_type().is_symlink()
        || !link_meta.file_type().is_file()
        || link_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || link_meta.len() != KEY_BYTES as u64
    {
        return Err(LinkError::InvalidKey);
    }

    let dir_file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(profile_dir)
        .map_err(|_| LinkError::InvalidProfileDir)?;
    let dir_meta = dir_file
        .metadata()
        .map_err(|_| LinkError::InvalidProfileDir)?;
    if !dir_meta.is_dir() || dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(LinkError::InvalidProfileDir);
    }
    let dir = Dir::from_std_file(dir_file);
    let file = dir
        .open_with(
            KEY_FILE,
            CapOpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .follow(FollowSymlinks::No)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT),
        )
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                LinkError::KeyNotFound
            } else {
                LinkError::InvalidKey
            }
        })?;
    let meta = file.metadata().map_err(|_| LinkError::InvalidKey)?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.len() != KEY_BYTES as u64
        || meta.nlink() != 1
    {
        return Err(LinkError::InvalidKey);
    }
    let std_file = file.into_std();
    let std_meta = std_file.metadata().map_err(|_| LinkError::InvalidKey)?;
    if std_meta.creation_time() != link_meta.creation_time() {
        return Err(LinkError::InvalidKey);
    }
    Ok(std_file)
}

fn read_key(profile_dir: &Path) -> Result<KeyBytes, LinkError> {
    let mut file = open_key_for_read(profile_dir)?;
    let mut buf = Zeroizing::new([0u8; KEY_BYTES]);
    file.read_exact(&mut *buf)
        .map_err(|_| LinkError::InvalidKey)?;
    let mut trailing = [0u8; 1];
    if file
        .read(&mut trailing)
        .map_err(|_| LinkError::InvalidKey)?
        != 0
    {
        return Err(LinkError::InvalidKey);
    }
    Ok(KeyBytes(buf))
}

#[cfg(unix)]
fn publish_key_in_dir(
    profile_dir: &Path,
    candidate_name: &str,
    secret: &[u8; KEY_BYTES],
) -> Result<(), LinkError> {
    use rustix::{
        fs::{fsync, linkat, open, openat, unlinkat, AtFlags, Mode, OFlags},
        io::Errno,
        process::getuid,
    };
    use std::os::unix::fs::MetadataExt as _;

    let dir_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let dir_fd = open(profile_dir, dir_flags, Mode::empty()).map_err(|_| LinkError::Storage)?;
    let dir_file = File::from(dir_fd);
    let dir_meta = dir_file.metadata().map_err(|_| LinkError::Storage)?;
    if !dir_meta.is_dir() || dir_meta.uid() != getuid().as_raw() {
        return Err(LinkError::Storage);
    }

    let cand_flags =
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let owned = openat(
        &dir_file,
        candidate_name,
        cand_flags,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|_| LinkError::Storage)?;
    let mut file = File::from(owned);
    let cmeta = match file.metadata() {
        Ok(meta) => meta,
        Err(_) => {
            drop(file);
            let _ = unlinkat(&dir_file, candidate_name, AtFlags::empty());
            return Err(LinkError::Storage);
        }
    };
    if !cmeta.is_file()
        || cmeta.nlink() != 1
        || (cmeta.mode() & 0o077) != 0
        || cmeta.uid() != getuid().as_raw()
    {
        drop(file);
        let _ = unlinkat(&dir_file, candidate_name, AtFlags::empty());
        return Err(LinkError::Storage);
    }

    let write_res = file.write_all(secret).and_then(|()| file.sync_all());
    drop(file);
    if write_res.is_err() {
        let _ = unlinkat(&dir_file, candidate_name, AtFlags::empty());
        return Err(LinkError::Storage);
    }

    let link_res = linkat(
        &dir_file,
        candidate_name,
        &dir_file,
        KEY_FILE,
        AtFlags::empty(),
    );
    let _ = unlinkat(&dir_file, candidate_name, AtFlags::empty());
    match link_res {
        Ok(()) | Err(Errno::EXIST) => fsync(&dir_file).map_err(|_| LinkError::Storage),
        Err(_) => Err(LinkError::Storage),
    }
}

#[cfg(windows)]
fn publish_key_in_dir(
    profile_dir: &Path,
    candidate_name: &str,
    secret: &[u8; KEY_BYTES],
) -> Result<(), LinkError> {
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
    use cap_std::fs::{Dir, MetadataExt as _, OpenOptions as CapOpenOptions, OpenOptionsExt as _};
    use std::fs::OpenOptions;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let dir_file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(profile_dir)
        .map_err(|_| LinkError::Storage)?;
    let dir_meta = dir_file.metadata().map_err(|_| LinkError::Storage)?;
    if !dir_meta.is_dir() || dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(LinkError::Storage);
    }
    let dir = Dir::from_std_file(dir_file);
    let cap_file = dir
        .open_with(
            candidate_name,
            CapOpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .follow(FollowSymlinks::No)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT),
        )
        .map_err(|_| LinkError::Storage)?;
    let cmeta = match cap_file.metadata() {
        Ok(meta) => meta,
        Err(_) => {
            drop(cap_file);
            let _ = dir.remove_file(candidate_name);
            return Err(LinkError::Storage);
        }
    };
    if !cmeta.is_file()
        || cmeta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || cmeta.nlink() != 1
    {
        drop(cap_file);
        let _ = dir.remove_file(candidate_name);
        return Err(LinkError::Storage);
    }
    let mut file = cap_file.into_std();
    let write_res = file.write_all(secret).and_then(|()| file.sync_all());
    drop(file);
    if write_res.is_err() {
        let _ = dir.remove_file(candidate_name);
        return Err(LinkError::Storage);
    }

    let link_res = dir.hard_link(candidate_name, &dir, KEY_FILE);
    let _ = dir.remove_file(candidate_name);
    match link_res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => Err(LinkError::Storage),
    }
}

fn publish_key(profile_dir: &Path) -> Result<(), LinkError> {
    let mut suffix_bytes = [0u8; 16];
    getrandom::getrandom(&mut suffix_bytes).map_err(|_| LinkError::Storage)?;
    let mut suffix = String::with_capacity(32);
    for byte in suffix_bytes {
        suffix.push_str(&format!("{byte:02x}"));
    }

    let candidate_name = format!("{KEY_FILE}.{suffix}.tmp");
    let mut secret = Zeroizing::new([0u8; KEY_BYTES]);
    getrandom::getrandom(&mut *secret).map_err(|_| LinkError::Storage)?;

    publish_key_in_dir(profile_dir, &candidate_name, &secret)
}

fn mint_key(profile_dir: &Path) -> Result<KeyBytes, LinkError> {
    match read_key(profile_dir) {
        Ok(key) => Ok(key),
        Err(LinkError::KeyNotFound) => {
            publish_key(profile_dir)?;
            read_key(profile_dir)
        }
        Err(err) => Err(err),
    }
}

/// Seal a local message link using AES-256-GCM with profile-bound AAD, matching `host/local-message-link.js`.
pub fn seal(
    profile_dir: &Path,
    account_id: &str,
    message_id: &str,
    proof: &str,
    metadata_proof: bool,
) -> Result<String, LinkError> {
    if !identifier(account_id) || !identifier(message_id) || !valid_proof(proof) {
        return Err(LinkError::InvalidInput);
    }
    let canonical = validate_profile_dir(profile_dir)?;
    let aad = aad_context(&canonical)?;

    let mut fields = vec![account_id, message_id, proof];
    if metadata_proof {
        fields.push("metadata");
    }
    let plaintext =
        Zeroizing::new(serde_json::to_vec(&fields).map_err(|_| LinkError::InvalidInput)?);
    if plaintext.len() + IV_BYTES + TAG_BYTES > MAX_ENVELOPE_BYTES {
        return Err(LinkError::InvalidInput);
    }

    let key = mint_key(&canonical)?;
    let mut nonce_bytes = [0u8; IV_BYTES];
    getrandom::getrandom(&mut nonce_bytes).map_err(|_| LinkError::Storage)?;

    let cipher = Aes256Gcm::new_from_slice(&*key.0).map_err(|_| LinkError::InvalidKey)?;
    let ct_and_tag = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext.as_slice(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| LinkError::Storage)?;
    if ct_and_tag.len() < TAG_BYTES {
        return Err(LinkError::Storage);
    }
    let split_at = ct_and_tag.len() - TAG_BYTES;
    let (ciphertext, tag) = ct_and_tag.split_at(split_at);

    let mut envelope = Vec::with_capacity(IV_BYTES + TAG_BYTES + ciphertext.len());
    envelope.extend_from_slice(&nonce_bytes);
    envelope.extend_from_slice(tag);
    envelope.extend_from_slice(ciphertext);
    Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&envelope)))
}

/// Parse, authenticate, decrypt, and synchronously verify a `morrow-message://` local link.
pub fn resolve_link(
    profile_dir: &Path,
    link: &str,
    read_proof: impl FnOnce(&str, &str, bool) -> Option<String>,
) -> Result<Target, LinkError> {
    let envelope = parse(link).ok_or(LinkError::InvalidUri)?;
    let canonical = validate_profile_dir(profile_dir)?;
    let aad = aad_context(&canonical)?;
    let key = read_key(&canonical)?;

    let (nonce_bytes, tag_bytes, ciphertext) = envelope.parts();
    let mut ct_and_tag = Vec::with_capacity(ciphertext.len() + tag_bytes.len());
    ct_and_tag.extend_from_slice(ciphertext);
    ct_and_tag.extend_from_slice(tag_bytes);

    let cipher = Aes256Gcm::new_from_slice(&*key.0).map_err(|_| LinkError::InvalidKey)?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(nonce_bytes),
                Payload {
                    msg: &ct_and_tag,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| LinkError::DecryptionFailed)?,
    );

    resolve_authenticated_result(&plaintext, read_proof)
}

fn resolve_authenticated_result(
    plaintext: &[u8],
    read_proof: impl FnOnce(&str, &str, bool) -> Option<String>,
) -> Result<Target, LinkError> {
    if plaintext.len() > MAX_ENVELOPE_BYTES - IV_BYTES - TAG_BYTES {
        return Err(LinkError::InvalidPayload);
    }
    let text = std::str::from_utf8(plaintext).map_err(|_| LinkError::InvalidPayload)?;
    let fields =
        serde_json::from_str::<Vec<String>>(text).map_err(|_| LinkError::InvalidPayload)?;
    let (account_id, message_id, proof, metadata) = match fields.as_slice() {
        [account, message, proof] => (account, message, proof, false),
        [account, message, proof, kind] if kind == "metadata" => (account, message, proof, true),
        _ => return Err(LinkError::InvalidPayload),
    };
    if !identifier(account_id) || !identifier(message_id) || !valid_proof(proof) {
        return Err(LinkError::InvalidPayload);
    }
    if read_proof(account_id, message_id, metadata).as_deref() != Some(proof.as_str()) {
        return Err(LinkError::ProofMismatch);
    }
    Ok(Target {
        account_id: account_id.clone(),
        message_id: message_id.clone(),
    })
}

/// The host must pass only plaintext authenticated with the profile key and
/// profile-bound AAD. Read the current proof synchronously before returning it.
pub fn resolve_authenticated(
    plaintext: &[u8],
    read_proof: impl FnOnce(&str, &str, bool) -> Option<String>,
) -> Option<Target> {
    resolve_authenticated_result(plaintext, read_proof).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_profile(label: &str) -> PathBuf {
        let mut nonce = [0u8; 8];
        getrandom::getrandom(&mut nonce).unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("morrow-sec03-{label}-{stamp}-{hex}"));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn invalid_authenticated_identity_does_not_read_current_proof() {
        let value = serde_json::json!(["bad\u{200d}", "message", "a".repeat(64)]);
        let payload = serde_json::to_vec(&value).unwrap();
        assert!(resolve_authenticated(&payload, |_, _, _| panic!("unvalidated lookup")).is_none());
    }

    #[test]
    fn seal_and_resolve_roundtrip_and_tamper_rejection() {
        let dir = temp_profile("roundtrip");
        let proof = "a1".repeat(32);
        let link = seal(&dir, "acct@example.test", "msg-1", &proof, false).unwrap();
        assert!(link.starts_with(PREFIX));
        assert_eq!(
            resolve_link(&dir, &link, |acct, msg, meta| {
                assert_eq!(acct, "acct@example.test");
                assert_eq!(msg, "msg-1");
                assert!(!meta);
                Some(proof.clone())
            })
            .unwrap(),
            Target {
                account_id: "acct@example.test".to_string(),
                message_id: "msg-1".to_string(),
            }
        );

        let token = link.strip_prefix(PREFIX).unwrap();
        let mut raw = URL_SAFE_NO_PAD.decode(token).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        let tampered_ct = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&raw));
        assert_eq!(
            resolve_link(&dir, &tampered_ct, |_, _, _| panic!("tampered lookup")),
            Err(LinkError::DecryptionFailed)
        );

        raw[last] ^= 0x01;
        raw[IV_BYTES] ^= 0x01;
        let tampered_tag = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&raw));
        assert_eq!(
            resolve_link(&dir, &tampered_tag, |_, _, _| panic!("tampered tag lookup")),
            Err(LinkError::DecryptionFailed)
        );

        let other = temp_profile("other");
        let other_link = seal(&other, "acct@example.test", "msg-1", &proof, false).unwrap();
        assert_eq!(
            resolve_link(&dir, &other_link, |_, _, _| panic!("wrong key lookup")),
            Err(LinkError::DecryptionFailed)
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn rejects_parent_traversal_and_malformed_uris() {
        let dir = temp_profile("uri");
        let proof = "b2".repeat(32);
        let link = seal(&dir, "acct", "msg", &proof, true).unwrap();
        let traversal = dir.join("..").join(dir.file_name().unwrap());
        assert_eq!(
            resolve_link(&traversal, &link, |_, _, _| Some(proof.clone())),
            Err(LinkError::InvalidProfileDir)
        );
        for bad in [
            "",
            "https://example.test/open/v1/abc",
            "morrow-message://open/v2/abc",
            "morrow-message://open/v1/",
            &format!("{link}="),
            &format!("{link}\n"),
            &format!("{link}?x=1"),
            &format!("{link}#frag"),
            &format!("{PREFIX}{}", "A".repeat(900)),
        ] {
            assert_eq!(
                resolve_link(&dir, bad, |_, _, _| panic!("bad uri lookup")),
                Err(LinkError::InvalidUri)
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_rejects_symlink_permissive_mode_and_non_regular_key() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = temp_profile("unix-guards");
        let proof = "c3".repeat(32);
        let link = seal(&dir, "acct", "msg", &proof, false).unwrap();
        let key_path = dir.join(KEY_FILE);
        assert_eq!(
            fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            resolve_link(&dir, &link, |_, _, _| Some(proof.clone())),
            Err(LinkError::InvalidKey)
        );

        let target = dir.join("decoy.key");
        fs::rename(&key_path, &target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &key_path).unwrap();
        assert_eq!(
            resolve_link(&dir, &link, |_, _, _| Some(proof.clone())),
            Err(LinkError::InvalidKey)
        );

        fs::remove_file(&key_path).unwrap();
        fs::create_dir(&key_path).unwrap();
        assert_eq!(
            resolve_link(&dir, &link, |_, _, _| Some(proof.clone())),
            Err(LinkError::InvalidKey)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_and_debug_output_never_leak_key_or_plaintext() {
        let secret_key = KeyBytes(Zeroizing::new([0x5a; KEY_BYTES]));
        let dbg = format!("{secret_key:?}");
        assert!(!dbg.contains("5a") && !dbg.contains("90"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_rejects_hard_linked_key_and_cleans_candidate_files() {
        let dir = temp_profile("unix-hardlink");
        let proof = "d4".repeat(32);
        let link = seal(&dir, "acct", "msg", &proof, false).unwrap();

        // No temporary candidate files left behind after publish_key
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![KEY_FILE.to_string()]);

        // Hard-linked key (nlink == 2) must be rejected
        let alias = dir.join("alias.key");
        fs::hard_link(dir.join(KEY_FILE), &alias).unwrap();
        assert_eq!(
            resolve_link(&dir, &link, |_, _, _| Some(proof.clone())),
            Err(LinkError::InvalidKey)
        );
        fs::remove_file(&alias).unwrap();

        // Removing the alias restores nlink == 1 and allows seal/resolve again
        let link2 = seal(&dir, "acct", "msg-2", &proof, false).unwrap();
        assert_eq!(
            resolve_link(&dir, &link2, |_, _, _| Some(proof.clone())).unwrap(),
            Target {
                account_id: "acct".to_string(),
                message_id: "msg-2".to_string(),
            }
        );

        // Concurrent publish_key when key already exists preserves existing key and leaves no .tmp
        let before_key = fs::read(dir.join(KEY_FILE)).unwrap();
        publish_key(&dir).unwrap();
        assert_eq!(fs::read(dir.join(KEY_FILE)).unwrap(), before_key);
        let entries_after: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries_after, vec![KEY_FILE.to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }
}
