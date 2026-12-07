use crate::{lower_hex, Error, Result, JS_SPACE};
use base64::{engine::general_purpose, Engine};
use regex::Regex;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde_json::value::RawValue;
use std::{cmp::Ordering, collections::BTreeMap, sync::LazyLock};

pub const MANIFEST_LIMIT: usize = 16_384;
pub const ARCHIVE_LIMIT: u64 = 750 * 1024 * 1024;
pub const RELEASE_ROOT: &str = "https://github.com/Coke1120/Morrow-Mail/releases/";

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

fn version_parts(version: &str) -> Result<[&str; 3]> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
