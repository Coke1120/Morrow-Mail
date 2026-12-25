#![forbid(unsafe_code)]

use std::{
    cmp::Ordering,
    fs,
    io::{self, Read as _, Write as _},
    path::Path,
};

use morrow_updater_policy::{
    execution::verify_artifact_file,
    manifest::{
        compare_versions, verify_windows_manifest_with_key, Manifest, Options as ManifestOptions,
        TrustedKey, MANIFEST_LIMIT, PRODUCTION_KEY, WINDOWS_MANIFEST_NAME, WINDOWS_SIGNATURE_NAME,
    },
};
use serde_json::{json, Value};

pub const WINDOWS_REPLAY_FLOOR_FILE: &str = "windows-update-replay-floor.json";
const MAX_SIG_BYTES: u64 = 128;
const MAX_REPLAY_FLOOR_BYTES: u64 = 1024;

fn has_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn open_file_nofollow(path: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        const O_NOFOLLOW_MACOS: i32 = 0x0100;
        opts.custom_flags(O_NOFOLLOW_MACOS);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
        const O_NOFOLLOW_LINUX: i32 = 0o100000;
        #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
        const O_NOFOLLOW_LINUX: i32 = 0o400000;
        opts.custom_flags(O_NOFOLLOW_LINUX);
    }
    opts.open(path)
}

fn read_bounded_regular_file(
    path: &Path,
    max_bytes: u64,
    require_private_unix: bool,
    label: &str,
) -> Result<Vec<u8>, String> {
    let lmeta = fs::symlink_metadata(path).map_err(|_| format!("Missing {label}"))?;
    if !lmeta.is_file() || has_reparse_or_symlink(&lmeta) {
        return Err(format!("Unsafe {label} file type"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if require_private_unix && (lmeta.nlink() != 1 || (lmeta.mode() & 0o077) != 0) {
            return Err(format!("Unsafe {label} permissions"));
        }
    }
    #[cfg(not(unix))]
    let _ = require_private_unix;

    if lmeta.len() == 0 || lmeta.len() > max_bytes {
        return Err(format!("{label} size out of bounds"));
    }
    let file = open_file_nofollow(path).map_err(|_| format!("Failed opening {label}"))?;
    let fmeta = file
        .metadata()
        .map_err(|_| format!("Failed reading {label} metadata"))?;
    if !fmeta.is_file() || has_reparse_or_symlink(&fmeta) || fmeta.len() != lmeta.len() {
        return Err(format!("{label} identity mismatch"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(lmeta.len()).unwrap_or(0));
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| format!("Failed reading {label}"))?;
    if bytes.is_empty() || bytes.len() as u64 > max_bytes {
        return Err(format!("{label} size out of bounds"));
    }
    Ok(bytes)
}

/// Read the persisted anti-replay high-water-mark version from `updates/windows-update-replay-floor.json`.
/// Returns `Ok(None)` only when the file does not exist; any corrupt, symlinked, or malformed file fails closed.
pub fn read_replay_floor(updates_dir: &Path) -> Result<Option<String>, String> {
    let floor_path = updates_dir.join(WINDOWS_REPLAY_FLOOR_FILE);
    match fs::symlink_metadata(&floor_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Failed inspecting Windows update replay floor".to_owned()),
        Ok(_) => {}
    }
    let bytes = read_bounded_regular_file(
        &floor_path,
        MAX_REPLAY_FLOOR_BYTES,
        true,
        "Windows update replay floor",
    )?;
    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "Invalid Windows update replay floor JSON".to_owned())?;
    if parsed["schemaVersion"].as_u64() != Some(1) {
        return Err("Unsupported Windows update replay floor schema".to_owned());
    }
    let version = parsed["highestAcceptedVersion"]
        .as_str()
        .ok_or_else(|| "Missing highestAcceptedVersion in Windows update replay floor".to_owned())?;
    compare_versions(version, "0.0.0").map_err(|e| e.to_string())?;
    Ok(Some(version.to_owned()))
}

/// Monotonically advance `updates/windows-update-replay-floor.json` after a verified update is dispatched.
pub fn record_replay_floor(updates_dir: &Path, version: &str) -> Result<(), String> {
    compare_versions(version, "0.0.0").map_err(|e| e.to_string())?;
    if let Some(existing) = read_replay_floor(updates_dir)? {
        if compare_versions(version, &existing).map_err(|e| e.to_string())? != Ordering::Greater {
            return Ok(());
        }
    }
    let dir_meta = fs::symlink_metadata(updates_dir)
        .map_err(|_| "Missing updates directory for replay floor".to_owned())?;
    if !dir_meta.is_dir() || has_reparse_or_symlink(&dir_meta) {
        return Err("Unsafe updates directory for replay floor".to_owned());
    }

    let payload = json!({
        "schemaVersion": 1,
        "highestAcceptedVersion": version,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|_| "Failed serializing Windows update replay floor".to_owned())?;
    let tmp_name = format!(
        ".{WINDOWS_REPLAY_FLOOR_FILE}.tmp.{}",
        std::process::id()
    );
    let tmp_path = updates_dir.join(tmp_name);
    let _ = fs::remove_file(&tmp_path);

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|_| "Failed creating Windows update replay floor temp file".to_owned())?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| {
            let _ = fs::remove_file(&tmp_path);
            "Failed writing Windows update replay floor".to_owned()
        })?;
    drop(file);

    let floor_path = updates_dir.join(WINDOWS_REPLAY_FLOOR_FILE);
    if let Ok(meta) = fs::symlink_metadata(&floor_path) {
        if !meta.is_file() || has_reparse_or_symlink(&meta) {
            let _ = fs::remove_file(&tmp_path);
            return Err("Refusing to overwrite unsafe Windows update replay floor".to_owned());
        }
        let _ = fs::remove_file(&floor_path);
    }
    fs::rename(&tmp_path, &floor_path).map_err(|_| {
        let _ = fs::remove_file(&tmp_path);
        "Failed persisting Windows update replay floor".to_owned()
    })
}

/// Fail-closed Ed25519 `.sig` + manifest + anti-replay + SHA-256 artifact verification
/// using the pinned production Ed25519 public key.
#[allow(dead_code)]
pub fn verify_staged_windows_signature(
    updates_dir: &Path,
    staging_dir: &Path,
    artifact_path: &Path,
    current_app_version: &str,
    expected_version: &str,
) -> Result<Manifest, String> {
    verify_staged_windows_signature_with_key(
        updates_dir,
        staging_dir,
        artifact_path,
        current_app_version,
        expected_version,
        &PRODUCTION_KEY,
    )
}

/// Fail-closed Ed25519 `.sig` + manifest + anti-replay + SHA-256 artifact verification
/// with an explicitly selected trusted Ed25519 public key (for unit tests with ephemeral keys).
pub fn verify_staged_windows_signature_with_key(
    updates_dir: &Path,
    staging_dir: &Path,
    artifact_path: &Path,
    current_app_version: &str,
    expected_version: &str,
    key: &TrustedKey,
) -> Result<Manifest, String> {
    let manifest_path = staging_dir.join(WINDOWS_MANIFEST_NAME);
    let sig_path = staging_dir.join(WINDOWS_SIGNATURE_NAME);

    let manifest_bytes = read_bounded_regular_file(
        &manifest_path,
        MANIFEST_LIMIT as u64,
        false,
        "Windows update manifest",
    )?;
    let sig_bytes = read_bounded_regular_file(
        &sig_path,
        MAX_SIG_BYTES,
        false,
        "Windows update signature (.sig)",
    )?;
    let sig_text = std::str::from_utf8(&sig_bytes)
        .map_err(|_| "Invalid UTF-8 in Windows update signature (.sig)".to_owned())?;

    let highest_accepted = read_replay_floor(updates_dir)?;
    let manifest = verify_windows_manifest_with_key(
        &manifest_bytes,
        sig_text,
        ManifestOptions {
            platform: "win32",
            arch: "x64",
            current_version: current_app_version,
            expected_version: Some(expected_version),
            highest_accepted_version: highest_accepted.as_deref(),
        },
        key,
    )
    .map_err(|e| e.to_string())?;

    verify_artifact_file(artifact_path, &manifest).map_err(|e| e.to_string())?;
    Ok(manifest)
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use super::*;

    /// Ephemeral test-only Ed25519 SPKI public key (corresponding private key discarded; never production).
    pub const TEST_ED25519_SPKI: [u8; 44] = [
        48, 42, 48, 5, 6, 3, 43, 101, 112, 3, 33, 0, 138, 102, 144, 154, 6, 195, 81, 190, 190, 41,
        164, 35, 111, 37, 177, 105, 104, 136, 45, 108, 19, 178, 13, 19, 213, 47, 119, 53, 177, 198,
        97, 63,
    ];
    pub const SYNTHETIC_INSTALLER_BYTES: &[u8] = b"synthetic-nsis-installer-payload";
    pub const MANIFEST_V230_JSON: &str = "{\"schemaVersion\":1,\"version\":\"2.3.0\",\"platform\":\"win32\",\"arch\":\"x64\",\"url\":\"https://github.com/Coke1120/Morrow-Mail/releases/download/v2.3.0/Morrow-Mail-Setup.exe\",\"size\":32,\"sha256\":\"6c0565a6aca4764e3d6f951437864f1d0c46ecf2b8f1bc90fcbb801e642a45ff\"}\n";
    pub const MANIFEST_V230_SIG: &str =
        "DkxQHFYNlk/vP6K4B6ak0de9RI/2lrCUrFWRENhhTKEqTTC4UiRYYkr6nKwwuPkFMb6FCe15sTcGCecbXg8pAg==\n";
    pub const MANIFEST_V220_JSON: &str = "{\"schemaVersion\":1,\"version\":\"2.2.0\",\"platform\":\"win32\",\"arch\":\"x64\",\"url\":\"https://github.com/Coke1120/Morrow-Mail/releases/download/v2.2.0/Morrow-Mail-Setup.exe\",\"size\":32,\"sha256\":\"6c0565a6aca4764e3d6f951437864f1d0c46ecf2b8f1bc90fcbb801e642a45ff\"}\n";
    pub const MANIFEST_V220_SIG: &str =
        "HAzAuJEn3GbSaBNnr4p7X/ooM/8BANQrlrMoUYyQQe46CZlblodHuDBSwYdrLz/RuiOC20pi7hEt4xmVyxAPCA==\n";
    pub const MANIFEST_V240_JSON: &str = "{\"schemaVersion\":1,\"version\":\"2.4.0\",\"platform\":\"win32\",\"arch\":\"x64\",\"url\":\"https://github.com/Coke1120/Morrow-Mail/releases/download/v2.4.0/Morrow-Mail-Setup.exe\",\"size\":32,\"sha256\":\"6c0565a6aca4764e3d6f951437864f1d0c46ecf2b8f1bc90fcbb801e642a45ff\"}\n";
    pub const MANIFEST_V240_SIG: &str =
        "NkeECfn2QCSIWHuj36ON/ZbvtKlPU5jx2IA/aBhI9s7+DQhE/cd0ZvkKW6zdUkwUxvT3EFJnmPImuet9mLonBA==\n";
    pub const MANIFEST_DARWIN_V230_JSON: &str = "{\"schemaVersion\":1,\"version\":\"2.3.0\",\"platform\":\"darwin\",\"arch\":\"arm64\",\"url\":\"https://github.com/Coke1120/Morrow-Mail/releases/download/v2.3.0/Morrow-Mail-arm64-mac.zip\",\"size\":32,\"sha256\":\"6c0565a6aca4764e3d6f951437864f1d0c46ecf2b8f1bc90fcbb801e642a45ff\"}\n";
    pub const MANIFEST_DARWIN_V230_SIG: &str =
        "L64AQG00NHHiYeFpN/GZedMGYQT81/t771bUVf15mADeHo4KrVYliceJQfo8JxyHJN9gA71oSfybIzuICFSUBg==\n";

    pub fn test_trusted_key() -> TrustedKey {
        TrustedKey::from_ed25519_spki(&TEST_ED25519_SPKI).expect("valid test SPKI")
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::*;
    use super::*;
    use morrow_updater_policy::manifest::WINDOWS_SETUP_NAME;

    fn setup_stage(
        manifest_json: Option<&str>,
        sig: Option<&str>,
        installer_bytes: &[u8],
    ) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = tempfile::Builder::new()
            .prefix("morrow-win-sig-")
            .tempdir()
            .unwrap();
        let updates_dir = root.path().join("updates");
        let staging_dir = updates_dir.join("v2.3.0");
        fs::create_dir_all(&staging_dir).unwrap();
        let artifact_path = staging_dir.join(WINDOWS_SETUP_NAME);
        fs::write(&artifact_path, installer_bytes).unwrap();
        if let Some(m) = manifest_json {
            fs::write(staging_dir.join(WINDOWS_MANIFEST_NAME), m).unwrap();
        }
        if let Some(s) = sig {
            fs::write(staging_dir.join(WINDOWS_SIGNATURE_NAME), s).unwrap();
        }
        (root, updates_dir, staging_dir, artifact_path)
    }

    #[test]
    fn valid_ed25519_signature_and_artifact_pass() {
        let (_root, updates_dir, staging_dir, artifact_path) = setup_stage(
            Some(MANIFEST_V230_JSON),
            Some(MANIFEST_V230_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        let key = test_trusted_key();
        let verified = verify_staged_windows_signature_with_key(
            &updates_dir,
            &staging_dir,
            &artifact_path,
            "2.2.0",
            "2.3.0",
            &key,
        )
        .unwrap();
        assert_eq!(verified.version(), "2.3.0");
        assert_eq!(verified.arch(), "x64");
        assert_eq!(verified.size(), SYNTHETIC_INSTALLER_BYTES.len() as u64);
    }

    #[test]
    fn missing_sig_or_manifest_fails_closed() {
        let key = test_trusted_key();
        let (_r1, u1, s1, a1) =
            setup_stage(Some(MANIFEST_V230_JSON), None, SYNTHETIC_INSTALLER_BYTES);
        let err = verify_staged_windows_signature_with_key(&u1, &s1, &a1, "2.2.0", "2.3.0", &key)
            .unwrap_err();
        assert!(err.contains("Missing"), "unexpected error: {err}");

        let (_r2, u2, s2, a2) =
            setup_stage(None, Some(MANIFEST_V230_SIG), SYNTHETIC_INSTALLER_BYTES);
        let err = verify_staged_windows_signature_with_key(&u2, &s2, &a2, "2.2.0", "2.3.0", &key)
            .unwrap_err();
        assert!(err.contains("Missing"), "unexpected error: {err}");
    }

    #[test]
    fn tampered_sig_manifest_artifact_or_wrong_key_fails_closed() {
        let key = test_trusted_key();

        // Tampered signature
        let bad_sig = format!("A{}", &MANIFEST_V230_SIG[1..]);
        let (_r1, u1, s1, a1) =
            setup_stage(Some(MANIFEST_V230_JSON), Some(&bad_sig), SYNTHETIC_INSTALLER_BYTES);
        assert!(verify_staged_windows_signature_with_key(&u1, &s1, &a1, "2.2.0", "2.3.0", &key)
            .is_err());

        // Tampered manifest bytes
        let tampered_manifest = format!("{MANIFEST_V230_JSON} ");
        let (_r2, u2, s2, a2) = setup_stage(
            Some(&tampered_manifest),
            Some(MANIFEST_V230_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        assert!(verify_staged_windows_signature_with_key(&u2, &s2, &a2, "2.2.0", "2.3.0", &key)
            .is_err());

        // Production key rejects test-signed manifest
        let (_r3, u3, s3, a3) = setup_stage(
            Some(MANIFEST_V230_JSON),
            Some(MANIFEST_V230_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        assert!(verify_staged_windows_signature(&u3, &s3, &a3, "2.2.0", "2.3.0").is_err());

        // Tampered installer payload fails SHA-256 binding
        let (_r4, u4, s4, a4) = setup_stage(
            Some(MANIFEST_V230_JSON),
            Some(MANIFEST_V230_SIG),
            b"tampered-nsis-installer-payload!",
        );
        let err = verify_staged_windows_signature_with_key(&u4, &s4, &a4, "2.2.0", "2.3.0", &key)
            .unwrap_err();
        assert!(err.contains("checksum"), "unexpected error: {err}");
    }

    #[test]
    fn downgrade_replay_version_mismatch_and_cross_platform_fail_closed() {
        let key = test_trusted_key();

        // Downgrade (2.2.0 vs running 2.3.0)
        let (_r1, u1, s1, a1) = setup_stage(
            Some(MANIFEST_V220_JSON),
            Some(MANIFEST_V220_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        let err = verify_staged_windows_signature_with_key(&u1, &s1, &a1, "2.3.0", "2.2.0", &key)
            .unwrap_err();
        assert!(err.contains("downgrade"), "unexpected error: {err}");

        // Version mismatch (signed 2.4.0 vs expected 2.3.0)
        let (_r2, u2, s2, a2) = setup_stage(
            Some(MANIFEST_V240_JSON),
            Some(MANIFEST_V240_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        let err = verify_staged_windows_signature_with_key(&u2, &s2, &a2, "2.2.0", "2.3.0", &key)
            .unwrap_err();
        assert!(err.contains("mismatch"), "unexpected error: {err}");

        // Replay against persisted high-water mark (2.3.0 already accepted)
        let (_r3, u3, s3, a3) = setup_stage(
            Some(MANIFEST_V230_JSON),
            Some(MANIFEST_V230_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        record_replay_floor(&u3, "2.3.0").unwrap();
        let err = verify_staged_windows_signature_with_key(&u3, &s3, &a3, "2.2.0", "2.3.0", &key)
            .unwrap_err();
        assert!(err.contains("replay"), "unexpected error: {err}");

        // Newer version 2.4.0 passes replay floor 2.3.0
        let (_r4, u4, s4, a4) = setup_stage(
            Some(MANIFEST_V240_JSON),
            Some(MANIFEST_V240_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        record_replay_floor(&u4, "2.3.0").unwrap();
        let ok = verify_staged_windows_signature_with_key(&u4, &s4, &a4, "2.2.0", "2.4.0", &key)
            .unwrap();
        assert_eq!(ok.version(), "2.4.0");

        // Cross-platform macOS manifest signed by same key fails target binding
        let (_r5, u5, s5, a5) = setup_stage(
            Some(MANIFEST_DARWIN_V230_JSON),
            Some(MANIFEST_DARWIN_V230_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        let err = verify_staged_windows_signature_with_key(&u5, &s5, &a5, "2.2.0", "2.3.0", &key)
            .unwrap_err();
        assert!(err.contains("platform"), "unexpected error: {err}");
    }
}
