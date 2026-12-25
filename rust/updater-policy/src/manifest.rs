use crate::{lower_hex, Error, Result, JS_SPACE};
use base64::{engine::general_purpose, Engine};
use regex::Regex;
use ring::{
    digest::{Context as DigestContext, SHA512},
    signature::{UnparsedPublicKey, ED25519},
};
use serde_json::{value::RawValue, Value};
use std::{cmp::Ordering, collections::BTreeMap, io::Read, path::Path, sync::LazyLock};

pub const MANIFEST_LIMIT: usize = 16_384;
pub const ARCHIVE_LIMIT: u64 = 750 * 1024 * 1024;
pub const RELEASE_ROOT: &str = "https://github.com/Coke1120/Morrow-Mail/releases/";
pub const WINDOWS_SETUP_NAME: &str = "Morrow-Mail-Setup.exe";
pub const WINDOWS_MANIFEST_NAME: &str = "update-manifest-windows-x64.json";
pub const WINDOWS_SIGNATURE_NAME: &str = "update-manifest-windows-x64.json.sig";

const INVALID_VERSION: Error = Error::new("A stable update version is required.");
const INVALID_SIGNATURE: Error = Error::new("Invalid update signature.");
const INVALID_SCHEMA: Error = Error::new("Invalid update manifest schema.");
const INVALID_ARTIFACT: Error = Error::new("Invalid signed update artifact.");
const PLATFORM_MISMATCH: Error = Error::new("Update platform or architecture mismatch.");
const ED25519_SPKI_PREFIX: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";

/// The existing `host/update-trust.js` identity, in SPKI DER form.
pub const PRODUCTION_KEY: TrustedKey = TrustedKey([
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00, 0x9d, 0x09, 0x60, 0xcd,
    0x5d, 0xba, 0x2e, 0x47, 0x36, 0x45, 0xec, 0x87, 0x3c, 0xc0, 0xd2, 0x6c, 0x23, 0xd8, 0x06, 0x0e,
    0xce, 0xbc, 0xc7, 0x1b, 0x9c, 0xbc, 0xb6, 0x01, 0x1d, 0xcc, 0x3b, 0xaf,
]);

pub struct TrustedKey([u8; 44]);

impl TrustedKey {
    /// Construct from an Ed25519 SPKI already selected by the trusted caller.
    pub fn from_ed25519_spki(der: &[u8]) -> Option<Self> {
        let bytes = der.try_into().ok()?;
        der.starts_with(ED25519_SPKI_PREFIX).then_some(Self(bytes))
    }

    pub fn as_spki(&self) -> &[u8] {
        &self.0
    }
}

pub struct Options<'a> {
    pub platform: &'a str,
    pub arch: &'a str,
    pub current_version: &'a str,
    pub expected_version: Option<&'a str>,
    pub highest_accepted_version: Option<&'a str>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Manifest {
    version: String,
    arch: String,
    url: String,
    size: u64,
    sha256: String,
}

impl Manifest {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn arch(&self) -> &str {
        &self.arch
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn check_artifact_size(&self, is_file: bool, size: u64) -> Result<()> {
        if !is_file || size != self.size {
            return Err(Error::new("Update artifact size mismatch."));
        }
        Ok(())
    }

    pub fn check_artifact_digest(&self, bytes_read: u64, sha256: &str) -> Result<()> {
        if bytes_read != self.size || sha256 != self.sha256 {
            return Err(Error::new("Update artifact checksum mismatch."));
        }
        Ok(())
    }
}

pub(crate) fn stable_parts(version: &str) -> Option<[&str; 3]> {
    let mut parts = version.split('.');
    let components = [parts.next()?, parts.next()?, parts.next()?];
    let valid = parts.next().is_none()
        && components.iter().all(|part| {
            !part.is_empty()
                && (part.len() == 1 || !part.starts_with('0'))
                && part.bytes().all(|b| b.is_ascii_digit())
        });
    valid.then_some(components)
}

pub(crate) fn version_parts(version: &str) -> Result<[&str; 3]> {
    if version.len() > 80 {
        return Err(INVALID_VERSION);
    }
    stable_parts(version).ok_or(INVALID_VERSION)
}

pub fn compare_versions(left: &str, right: &str) -> Result<Ordering> {
    for (left, right) in version_parts(left)?.into_iter().zip(version_parts(right)?) {
        let order = left.len().cmp(&right.len()).then_with(|| left.cmp(right));
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

pub fn mac_zip_name(arch: &str) -> Result<&'static str> {
    match arch {
        "arm64" => Ok("Morrow-Mail-arm64-mac.zip"),
        "x64" => Ok("Morrow-Mail-x64-mac.zip"),
        _ => Err(Error::new("Unsupported update architecture.")),
    }
}

pub fn artifact_url(version: &str, arch: &str) -> Result<String> {
    version_parts(version)?;
    Ok(format!(
        "{RELEASE_ROOT}download/v{version}/{}",
        mac_zip_name(arch)?
    ))
}

pub fn manifest_url(version: &str, arch: &str) -> Result<String> {
    version_parts(version)?;
    mac_zip_name(arch)?;
    Ok(format!(
        "{RELEASE_ROOT}download/v{version}/update-manifest-macos-{arch}.json"
    ))
}

pub fn verify_manifest(bytes: &[u8], signature: &str, options: Options<'_>) -> Result<Manifest> {
    verify_manifest_with_key(bytes, signature, options, &PRODUCTION_KEY)
}

/// Verify with a key explicitly selected by the caller, such as an ephemeral fixture key.
pub fn verify_manifest_with_key(
    bytes: &[u8],
    signature: &str,
    options: Options<'_>,
    key: &TrustedKey,
) -> Result<Manifest> {
    if bytes.is_empty() || bytes.len() > MANIFEST_LIMIT {
        return Err(Error::new("Invalid update manifest size."));
    }
    let signature = decode_signature(signature)?;
    UnparsedPublicKey::new(&ED25519, &key.0[ED25519_SPKI_PREFIX.len()..])
        .verify(bytes, &signature)
        .map_err(|_| Error::new("Update signature verification failed."))?;

    let text = std::str::from_utf8(bytes).map_err(|_| {
        Error::coded(
            "The encoded data was not valid for encoding utf-8",
            "ERR_ENCODING_INVALID_ENCODED_DATA",
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Raw numbers preserve JSON.parse's IEEE-754 conversion, including overflow.
    let raw: &RawValue =
        serde_json::from_str(text).map_err(|_| Error::new("Invalid update manifest JSON."))?;
    let fields: BTreeMap<String, &RawValue> =
        serde_json::from_str(raw.get()).map_err(|_| INVALID_SCHEMA)?;
    if !fields.keys().map(String::as_str).eq([
        "arch",
        "platform",
        "schemaVersion",
        "sha256",
        "size",
        "url",
        "version",
    ]) {
        return Err(INVALID_SCHEMA);
    }
    let number = |name: &str| fields[name].get().parse::<f64>().ok();
    let string = |name: &str| serde_json::from_str::<String>(fields[name].get()).ok();
    let arch = string("arch")
        .filter(|arch| matches!(arch.as_str(), "arm64" | "x64"))
        .ok_or(PLATFORM_MISMATCH)?;
    if number("schemaVersion") != Some(1.0)
        || string("platform").as_deref() != Some("darwin")
        || options.platform != "darwin"
        || options.arch != arch
    {
        return Err(PLATFORM_MISMATCH);
    }
    let version = string("version");
    if let Some(expected) = options.expected_version.filter(|v| !v.is_empty()) {
        if version.as_deref() != Some(expected) {
            return Err(Error::new("Update version mismatch."));
        }
    }
    let version = version.ok_or(INVALID_VERSION)?;
    let url = artifact_url(&version, &arch)?;
    if string("url").as_deref() != Some(&url) {
        return Err(INVALID_ARTIFACT);
    }
    let size = number("size")
        .filter(|size| (1.0..=ARCHIVE_LIMIT as f64).contains(size) && size.fract() == 0.0)
        .ok_or(INVALID_ARTIFACT)? as u64;
    let sha256 = string("sha256")
        .filter(|digest| lower_hex(digest, 64))
        .ok_or(INVALID_ARTIFACT)?;

    match compare_versions(&version, options.current_version)? {
        Ordering::Less => {
            return Err(Error::coded(
                "Update downgrade rejected.",
                "UPDATE_DOWNGRADE",
            ))
        }
        Ordering::Equal => {
            return Err(Error::coded(
                "This signed release is already installed.",
                "UPDATE_NOT_NEWER",
            ))
        }
        Ordering::Greater => {}
    }
    if let Some(highest) = options.highest_accepted_version.filter(|v| !v.is_empty()) {
        if compare_versions(&version, highest)? != Ordering::Greater {
            return Err(Error::coded("Update replay rejected.", "UPDATE_REPLAY"));
        }
    }
    Ok(Manifest {
        version,
        arch,
        url,
        size,
        sha256,
    })
}

fn decode_signature(signature: &str) -> Result<Vec<u8>> {
    static SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"\A[{JS_SPACE}]*([A-Za-z0-9+/]{{86}}==)[{JS_SPACE}]*\z"
        ))
        .unwrap()
    });
    const BASE64: general_purpose::GeneralPurpose = general_purpose::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        general_purpose::PAD.with_decode_allow_trailing_bits(true),
    );
    if signature.encode_utf16().take(101).count() > 100 {
        return Err(INVALID_SIGNATURE);
    }
    let captures = SIGNATURE.captures(signature).ok_or(INVALID_SIGNATURE)?;
    BASE64.decode(&captures[1]).map_err(|_| INVALID_SIGNATURE)
}

#[derive(Debug, Eq, PartialEq)]
pub struct WindowsFeed {
    version: String,
    path: String,
    url: String,
    size: u64,
    sha512: String,
}

impl WindowsFeed {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sha512(&self) -> &str {
        &self.sha512
    }
}

pub fn windows_setup_url(version: &str) -> Result<String> {
    version_parts(version)?;
    Ok(format!("{RELEASE_ROOT}download/v{version}/{WINDOWS_SETUP_NAME}"))
}

pub fn windows_manifest_url(version: &str) -> Result<String> {
    version_parts(version)?;
    Ok(format!(
        "{RELEASE_ROOT}download/v{version}/{WINDOWS_MANIFEST_NAME}"
    ))
}

/// Verify a signed Windows x64 update manifest using the pinned production Ed25519 public key.
pub fn verify_windows_manifest(
    bytes: &[u8],
    signature: &str,
    options: Options<'_>,
) -> Result<Manifest> {
    verify_windows_manifest_with_key(bytes, signature, options, &PRODUCTION_KEY)
}

/// Verify a signed Windows x64 update manifest with an explicitly selected Ed25519 public key,
/// enforcing Ed25519 signature authenticity, target (`win32`/`x64`) and URL binding, SHA-256/size
/// bounds, anti-downgrade (`current_version`), and anti-replay (`highest_accepted_version`).
pub fn verify_windows_manifest_with_key(
    bytes: &[u8],
    signature: &str,
    options: Options<'_>,
    key: &TrustedKey,
) -> Result<Manifest> {
    if bytes.is_empty() || bytes.len() > MANIFEST_LIMIT {
        return Err(Error::new("Invalid update manifest size."));
    }
    let signature = decode_signature(signature)?;
    UnparsedPublicKey::new(&ED25519, &key.0[ED25519_SPKI_PREFIX.len()..])
        .verify(bytes, &signature)
        .map_err(|_| Error::new("Update signature verification failed."))?;

    let text = std::str::from_utf8(bytes).map_err(|_| {
        Error::coded(
            "The encoded data was not valid for encoding utf-8",
            "ERR_ENCODING_INVALID_ENCODED_DATA",
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let raw: &RawValue =
        serde_json::from_str(text).map_err(|_| Error::new("Invalid update manifest JSON."))?;
    let fields: BTreeMap<String, &RawValue> =
        serde_json::from_str(raw.get()).map_err(|_| INVALID_SCHEMA)?;
    if !fields.keys().map(String::as_str).eq([
        "arch",
        "platform",
        "schemaVersion",
        "sha256",
        "size",
        "url",
        "version",
    ]) {
        return Err(INVALID_SCHEMA);
    }
    let number = |name: &str| fields[name].get().parse::<f64>().ok();
    let string = |name: &str| serde_json::from_str::<String>(fields[name].get()).ok();
    let arch = string("arch")
        .filter(|arch| arch.as_str() == "x64")
        .ok_or(PLATFORM_MISMATCH)?;
    if number("schemaVersion") != Some(1.0)
        || string("platform").as_deref() != Some("win32")
        || options.platform != "win32"
        || options.arch != arch
    {
        return Err(PLATFORM_MISMATCH);
    }
    let version = string("version");
    if let Some(expected) = options.expected_version.filter(|v| !v.is_empty()) {
        if version.as_deref() != Some(expected) {
            return Err(Error::new("Update version mismatch."));
        }
    }
    let version = version.ok_or(INVALID_VERSION)?;
    let url = windows_setup_url(&version)?;
    if string("url").as_deref() != Some(&url) {
        return Err(INVALID_ARTIFACT);
    }
    let size = number("size")
        .filter(|size| (1.0..=ARCHIVE_LIMIT as f64).contains(size) && size.fract() == 0.0)
        .ok_or(INVALID_ARTIFACT)? as u64;
    let sha256 = string("sha256")
        .filter(|digest| lower_hex(digest, 64))
        .ok_or(INVALID_ARTIFACT)?;

    match compare_versions(&version, options.current_version)? {
        Ordering::Less => {
            return Err(Error::coded(
                "Update downgrade rejected.",
                "UPDATE_DOWNGRADE",
            ))
        }
        Ordering::Equal => {
            return Err(Error::coded(
                "This signed release is already installed.",
                "UPDATE_NOT_NEWER",
            ))
        }
        Ordering::Greater => {}
    }
    if let Some(highest) = options.highest_accepted_version.filter(|v| !v.is_empty()) {
        if compare_versions(&version, highest)? != Ordering::Greater {
            return Err(Error::coded("Update replay rejected.", "UPDATE_REPLAY"));
        }
    }
    Ok(Manifest {
        version,
        arch,
        url,
        size,
        sha256,
    })
}

fn decode_sha512_b64(encoded: &str) -> Result<[u8; 64]> {
    if encoded.len() != 88
        || !encoded.ends_with("==")
        || !encoded[..86]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return Err(INVALID_ARTIFACT);
    }
    let decoded = general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| INVALID_ARTIFACT)?;
    decoded.try_into().map_err(|_| INVALID_ARTIFACT)
}

#[derive(Default)]
struct RawFeedFile {
    url: Option<String>,
    sha512: Option<String>,
    size: Option<u64>,
}

fn unquote_yaml_scalar(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return Ok(trimmed[1..trimmed.len() - 1].replace("''", "'"));
    }
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        return serde_json::from_str::<String>(trimmed).map_err(|_| INVALID_SCHEMA);
    }
    if trimmed.starts_with('\'') || trimmed.starts_with('"') {
        return Err(INVALID_SCHEMA);
    }
    let without_comment = match trimmed.find(" #") {
        Some(idx) => trimmed[..idx].trim_end(),
        None => trimmed,
    };
    Ok(without_comment.to_owned())
}

fn parse_yaml_kv(line: &str) -> Result<(&str, &str)> {
    let (key, val) = line.split_once(':').ok_or(INVALID_SCHEMA)?;
    let key = key.trim();
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(INVALID_SCHEMA);
    }
    Ok((key, val))
}

fn assign_yaml_file_field(entry: &mut RawFeedFile, key: &str, raw_val: &str) -> Result<()> {
    let val = unquote_yaml_scalar(raw_val)?;
    match key {
        "url" => {
            if entry.url.is_some() {
                return Err(INVALID_SCHEMA);
            }
            entry.url = Some(val);
        }
        "sha512" => {
            if entry.sha512.is_some() {
                return Err(INVALID_SCHEMA);
            }
            entry.sha512 = Some(val);
        }
        "size" => {
            if entry.size.is_some() {
                return Err(INVALID_SCHEMA);
            }
            let parsed = val.parse::<u64>().map_err(|_| INVALID_ARTIFACT)?;
            entry.size = Some(parsed);
        }
        _ => {}
    }
    Ok(())
}

struct ParsedFeedFields {
    version: String,
    path: String,
    sha512: String,
    top_size: Option<u64>,
    files: Option<Vec<RawFeedFile>>,
}

fn parse_concise_windows_yaml(text: &str) -> Result<ParsedFeedFields> {
    let mut top: BTreeMap<String, String> = BTreeMap::new();
    let mut files: Option<Vec<RawFeedFile>> = None;
    let mut in_files = false;

    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "---" || trimmed == "..." {
            continue;
        }
        if line.starts_with('\t') {
            return Err(INVALID_SCHEMA);
        }
        let indent = line.bytes().take_while(|b| *b == b' ').count();
        if indent == 0 {
            in_files = false;
            let (key, rest) = parse_yaml_kv(trimmed)?;
            if key == "files" {
                if files.is_some() || !rest.trim().is_empty() {
                    return Err(INVALID_SCHEMA);
                }
                files = Some(Vec::new());
                in_files = true;
            } else {
                if top.contains_key(key) {
                    return Err(INVALID_SCHEMA);
                }
                let val = unquote_yaml_scalar(rest)?;
                top.insert(key.to_owned(), val);
            }
        } else {
            if !in_files {
                return Err(INVALID_SCHEMA);
            }
            let list = files.as_mut().ok_or(INVALID_SCHEMA)?;
            if trimmed == "-" {
                list.push(RawFeedFile::default());
            } else if let Some(after_dash) = trimmed.strip_prefix("- ") {
                let mut entry = RawFeedFile::default();
                let (k, v) = parse_yaml_kv(after_dash.trim_start())?;
                assign_yaml_file_field(&mut entry, k, v)?;
                list.push(entry);
            } else {
                let entry = list.last_mut().ok_or(INVALID_SCHEMA)?;
                let (k, v) = parse_yaml_kv(trimmed)?;
                assign_yaml_file_field(entry, k, v)?;
            }
        }
    }

    let version = top.get("version").ok_or(INVALID_VERSION)?.clone();
    let path = top.get("path").ok_or(INVALID_SCHEMA)?.clone();
    let sha512 = top.get("sha512").ok_or(INVALID_SCHEMA)?.clone();
    let top_size = match top.get("size") {
        None => None,
        Some(s) => Some(s.parse::<u64>().map_err(|_| INVALID_ARTIFACT)?),
    };
    Ok(ParsedFeedFields {
        version,
        path,
        sha512,
        top_size,
        files,
    })
}

/// Verify a Windows `latest.yml` feed (JSON or concise YAML), enforcing stable `major.minor.patch`,
/// downgrade/same-version rejection, `Morrow-Mail-Setup.exe` path, size bounds, and canonical 64-byte base64 SHA-512.
pub fn verify_windows_feed(yml_bytes: &[u8], current_version: &str) -> Result<WindowsFeed> {
    if yml_bytes.is_empty() || yml_bytes.len() > MANIFEST_LIMIT {
        return Err(Error::new("Invalid update manifest size."));
    }
    let text = std::str::from_utf8(yml_bytes).map_err(|_| {
        Error::coded(
            "The encoded data was not valid for encoding utf-8",
            "ERR_ENCODING_INVALID_ENCODED_DATA",
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    let parsed = if let Ok(json_val) = serde_json::from_str::<Value>(text) {
        let obj = json_val.as_object().ok_or(INVALID_SCHEMA)?;
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .ok_or(INVALID_VERSION)?
            .to_owned();
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .ok_or(INVALID_SCHEMA)?
            .to_owned();
        let sha512 = obj
            .get("sha512")
            .and_then(Value::as_str)
            .ok_or(INVALID_SCHEMA)?
            .to_owned();
        let top_size = match obj.get("size") {
            None => None,
            Some(v) => Some(v.as_u64().ok_or(INVALID_ARTIFACT)?),
        };
        let files = if let Some(files_val) = obj.get("files") {
            let arr = files_val.as_array().ok_or(INVALID_SCHEMA)?;
            let mut parsed_files = Vec::with_capacity(arr.len());
            for item in arr {
                let fobj = item.as_object().ok_or(INVALID_SCHEMA)?;
                parsed_files.push(RawFeedFile {
                    url: fobj.get("url").and_then(Value::as_str).map(str::to_owned),
                    sha512: fobj
                        .get("sha512")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    size: fobj.get("size").and_then(Value::as_u64),
                });
            }
            Some(parsed_files)
        } else {
            None
        };
        ParsedFeedFields {
            version,
            path,
            sha512,
            top_size,
            files,
        }
    } else {
        parse_concise_windows_yaml(text)?
    };
    let ParsedFeedFields {
        version,
        path,
        sha512,
        top_size,
        files,
    } = parsed;

    version_parts(&version)?;
    if path != WINDOWS_SETUP_NAME {
        return Err(INVALID_ARTIFACT);
    }
    decode_sha512_b64(&sha512)?;

    let size = match files {
        Some(entries) => {
            if entries.len() != 1 {
                return Err(INVALID_SCHEMA);
            }
            let entry = &entries[0];
            if entry.url.as_deref() != Some(WINDOWS_SETUP_NAME)
                || entry.sha512.as_deref() != Some(sha512.as_str())
            {
                return Err(INVALID_ARTIFACT);
            }
            let entry_size = entry.size.ok_or(INVALID_ARTIFACT)?;
            if top_size.is_some_and(|ts| ts != entry_size) {
                return Err(INVALID_ARTIFACT);
            }
            entry_size
        }
        None => top_size.ok_or(INVALID_SCHEMA)?,
    };

    if !(1..=ARCHIVE_LIMIT).contains(&size) {
        return Err(INVALID_ARTIFACT);
    }

    match compare_versions(&version, current_version)? {
        Ordering::Less => {
            return Err(Error::coded(
                "Update downgrade rejected.",
                "UPDATE_DOWNGRADE",
            ))
        }
        Ordering::Equal => {
            return Err(Error::coded(
                "This signed release is already installed.",
                "UPDATE_NOT_NEWER",
            ))
        }
        Ordering::Greater => {}
    }

    let url = windows_setup_url(&version)?;
    Ok(WindowsFeed {
        version,
        path,
        url,
        size,
        sha512,
    })
}

/// Stream-verify an update artifact file against its expected byte length and standard base64 SHA-512 digest,
/// opening with `O_NOFOLLOW` / regular non-symlink / reparse-point checks.
pub fn verify_sha512_file(path: &Path, expected_size: u64, expected_sha512_b64: &str) -> Result<()> {
    if !(1..=ARCHIVE_LIMIT).contains(&expected_size) {
        return Err(Error::new("Update artifact size mismatch."));
    }
    let expected_digest = decode_sha512_b64(expected_sha512_b64)?;
    let (mut file, meta) = crate::execution::open_regular_file_nofollow(path)?;
    if meta.len() != expected_size || meta.len() > ARCHIVE_LIMIT {
        return Err(Error::new("Update artifact size mismatch."));
    }

    let mut ctx = DigestContext::new(&SHA512);
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| Error::new("Failed reading update artifact."))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| Error::new("Update artifact size mismatch."))?;
        if total > ARCHIVE_LIMIT {
            return Err(Error::new("Update artifact size mismatch."));
        }
        ctx.update(&buf[..n]);
    }
    if total != expected_size {
        return Err(Error::new("Update artifact size mismatch."));
    }
    let actual = ctx.finish();
    if actual.as_ref().len() != expected_digest.len() {
        return Err(Error::new("Update artifact checksum mismatch."));
    }
    let mut diff = 0u8;
    for (&a, &b) in actual.as_ref().iter().zip(&expected_digest) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(Error::new("Update artifact checksum mismatch."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn versions_compare_entire_decimal_components() {
        let large = format!("1.{}.0", "9".repeat(76));
        let larger = format!("1.1{}.0", "0".repeat(75));
        assert_eq!(compare_versions(&large, &larger), Ok(Ordering::Greater));
        assert_eq!(
            compare_versions("1.9007199254740993.0", "1.9007199254740992.0"),
            Ok(Ordering::Greater)
        );
        assert_eq!(
            compare_versions(&(large + "0"), "0.0.0"),
            Err(INVALID_VERSION)
        );
    }

    #[test]
    fn ed25519_spki_requires_the_expected_header_and_length() {
        let spki = PRODUCTION_KEY.as_spki();
        assert!(TrustedKey::from_ed25519_spki(spki).is_some());
        assert!(TrustedKey::from_ed25519_spki(&spki[1..]).is_none());
        assert!(TrustedKey::from_ed25519_spki(&spki[..43]).is_none());
    }

    #[test]
    fn verifies_windows_feed_and_sha512_file() {
        let payload = b"morrow-setup-exe-fixture-bytes";
        let digest = ring::digest::digest(&SHA512, payload);
        let sha512 = general_purpose::STANDARD.encode(digest.as_ref());

        let json_feed = serde_json::json!({
            "version": "2.3.0",
            "files": [{ "url": "Morrow-Mail-Setup.exe", "sha512": sha512, "size": payload.len() }],
            "path": "Morrow-Mail-Setup.exe",
            "sha512": sha512,
            "releaseDate": "2026-12-10T00:00:00.000Z"
        })
        .to_string();
        let parsed_json = verify_windows_feed(json_feed.as_bytes(), "2.2.0").unwrap();
        assert_eq!(parsed_json.version(), "2.3.0");
        assert_eq!(parsed_json.size(), payload.len() as u64);
        assert_eq!(
            parsed_json.url(),
            "https://github.com/Coke1120/Morrow-Mail/releases/download/v2.3.0/Morrow-Mail-Setup.exe"
        );

        let yaml_feed = format!(
            "version: 2.3.0\nfiles:\n  - url: Morrow-Mail-Setup.exe\n    sha512: {sha512}\n    size: {}\npath: Morrow-Mail-Setup.exe\nsha512: {sha512}\nreleaseDate: '2026-12-10T00:00:00.000Z'\n",
            payload.len()
        );
        let parsed_yaml = verify_windows_feed(yaml_feed.as_bytes(), "2.2.0").unwrap();
        assert_eq!(parsed_yaml, parsed_json);

        // Downgrade & same-version & bad path / bad base64 checks
        assert_eq!(
            verify_windows_feed(yaml_feed.as_bytes(), "2.4.0")
                .unwrap_err()
                .code,
            Some("UPDATE_DOWNGRADE")
        );
        assert_eq!(
            verify_windows_feed(yaml_feed.as_bytes(), "2.3.0")
                .unwrap_err()
                .code,
            Some("UPDATE_NOT_NEWER")
        );
        let bad_path = yaml_feed.replace("path: Morrow-Mail-Setup.exe", "path: evil.exe");
        assert!(verify_windows_feed(bad_path.as_bytes(), "2.2.0").is_err());

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("morrow-win-sha-{}-{nanos}", std::process::id()));
        let canonical_root = {
            fs::create_dir_all(&root).unwrap();
            fs::canonicalize(&root).unwrap()
        };
        let setup_path = canonical_root.join("Morrow-Mail-Setup.exe");
        fs::write(&setup_path, payload).unwrap();
        verify_sha512_file(&setup_path, payload.len() as u64, &sha512).unwrap();

        let mut bad_bytes = payload.to_vec();
        bad_bytes[0] ^= 0xff;
        fs::write(&setup_path, &bad_bytes).unwrap();
        assert!(verify_sha512_file(&setup_path, payload.len() as u64, &sha512).is_err());
        let _ = fs::remove_dir_all(&canonical_root);
    }

    #[test]
    fn verifies_signed_windows_manifest_and_rejects_tamper_downgrade_replay_and_cross_platform() {
        use ring::{
            rand::SystemRandom,
            signature::{Ed25519KeyPair, KeyPair},
        };

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let mut spki = ED25519_SPKI_PREFIX.to_vec();
        spki.extend_from_slice(key_pair.public_key().as_ref());
        let trusted_key = TrustedKey::from_ed25519_spki(&spki).unwrap();

        let other_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let other_key_pair = Ed25519KeyPair::from_pkcs8(other_pkcs8.as_ref()).unwrap();
        let mut other_spki = ED25519_SPKI_PREFIX.to_vec();
        other_spki.extend_from_slice(other_key_pair.public_key().as_ref());
        let wrong_key = TrustedKey::from_ed25519_spki(&other_spki).unwrap();

        let sha256 = "a".repeat(64);
        let manifest_bytes = format!(
            "{}\n",
            serde_json::json!({
                "schemaVersion": 1,
                "version": "2.3.0",
                "platform": "win32",
                "arch": "x64",
                "url": "https://github.com/Coke1120/Morrow-Mail/releases/download/v2.3.0/Morrow-Mail-Setup.exe",
                "size": 4096,
                "sha256": sha256,
            })
        )
        .into_bytes();
        let sig_b64 = general_purpose::STANDARD.encode(key_pair.sign(&manifest_bytes).as_ref());

        let ok = verify_windows_manifest_with_key(
            &manifest_bytes,
            &sig_b64,
            Options {
                platform: "win32",
                arch: "x64",
                current_version: "2.2.0",
                expected_version: Some("2.3.0"),
                highest_accepted_version: Some("2.2.5"),
            },
            &trusted_key,
        )
        .unwrap();
        assert_eq!(ok.version(), "2.3.0");
        assert_eq!(ok.arch(), "x64");
        assert_eq!(ok.size(), 4096);
        assert_eq!(
            ok.url(),
            "https://github.com/Coke1120/Morrow-Mail/releases/download/v2.3.0/Morrow-Mail-Setup.exe"
        );

        // Missing / empty signature fails closed.
        assert!(verify_windows_manifest_with_key(
            &manifest_bytes,
            "",
            Options {
                platform: "win32",
                arch: "x64",
                current_version: "2.2.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &trusted_key,
        )
        .is_err());

        // Wrong key and production key fail closed.
        assert!(verify_windows_manifest_with_key(
            &manifest_bytes,
            &sig_b64,
            Options {
                platform: "win32",
                arch: "x64",
                current_version: "2.2.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &wrong_key,
        )
        .is_err());
        assert!(verify_windows_manifest(
            &manifest_bytes,
            &sig_b64,
            Options {
                platform: "win32",
                arch: "x64",
                current_version: "2.2.0",
                expected_version: None,
                highest_accepted_version: None,
            },
        )
        .is_err());

        // Tampered manifest bytes fail signature verification.
        let mut tampered = manifest_bytes.clone();
        tampered.push(b' ');
        assert!(verify_windows_manifest_with_key(
            &tampered,
            &sig_b64,
            Options {
                platform: "win32",
                arch: "x64",
                current_version: "2.2.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &trusted_key,
        )
        .is_err());

        // Downgrade, same-version, replay, and expected_version mismatch fail closed.
        assert_eq!(
            verify_windows_manifest_with_key(
                &manifest_bytes,
                &sig_b64,
                Options {
                    platform: "win32",
                    arch: "x64",
                    current_version: "2.4.0",
                    expected_version: None,
                    highest_accepted_version: None,
                },
                &trusted_key,
            )
            .unwrap_err()
            .code,
            Some("UPDATE_DOWNGRADE")
        );
        assert_eq!(
            verify_windows_manifest_with_key(
                &manifest_bytes,
                &sig_b64,
                Options {
                    platform: "win32",
                    arch: "x64",
                    current_version: "2.3.0",
                    expected_version: None,
                    highest_accepted_version: None,
                },
                &trusted_key,
            )
            .unwrap_err()
            .code,
            Some("UPDATE_NOT_NEWER")
        );
        assert_eq!(
            verify_windows_manifest_with_key(
                &manifest_bytes,
                &sig_b64,
                Options {
                    platform: "win32",
                    arch: "x64",
                    current_version: "2.2.0",
                    expected_version: None,
                    highest_accepted_version: Some("2.3.0"),
                },
                &trusted_key,
            )
            .unwrap_err()
            .code,
            Some("UPDATE_REPLAY")
        );
        assert!(verify_windows_manifest_with_key(
            &manifest_bytes,
            &sig_b64,
            Options {
                platform: "win32",
                arch: "x64",
                current_version: "2.2.0",
                expected_version: Some("2.4.0"),
                highest_accepted_version: None,
            },
            &trusted_key,
        )
        .is_err());

        // Cross-platform macOS manifest signed by the same key must be rejected on Windows.
        let mac_manifest = format!(
            "{}\n",
            serde_json::json!({
                "schemaVersion": 1,
                "version": "2.3.0",
                "platform": "darwin",
                "arch": "arm64",
                "url": "https://github.com/Coke1120/Morrow-Mail/releases/download/v2.3.0/Morrow-Mail-arm64-mac.zip",
                "size": 4096,
                "sha256": sha256,
            })
        )
        .into_bytes();
        let mac_sig = general_purpose::STANDARD.encode(key_pair.sign(&mac_manifest).as_ref());
        assert!(verify_windows_manifest_with_key(
            &mac_manifest,
            &mac_sig,
            Options {
                platform: "win32",
                arch: "x64",
                current_version: "2.2.0",
                expected_version: None,
                highest_accepted_version: None,
            },
            &trusted_key,
        )
        .is_err());
    }
}
