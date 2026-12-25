#![forbid(unsafe_code)]

use std::{
    cmp::Ordering,
    fs,
    io,
    path::Path,
};

use morrow_fs_guard::{
    read_private_file_bounded, read_regular_file_bounded, write_file_atomic_nofollow,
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
const MAX_SIG_BYTES: usize = 128;
const MAX_REPLAY_FLOOR_BYTES: usize = 1024;

fn read_verified_file(
    path: &Path,
    max_bytes: usize,
    require_private: bool,
    label: &str,
) -> Result<Vec<u8>, String> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(format!("Missing {label}"));
        }
        Err(_) => return Err(format!("Failed inspecting {label}")),
        Ok(_) => {}
    }
    let bytes = if require_private {
        read_private_file_bounded(path, max_bytes)
    } else {
        read_regular_file_bounded(path, max_bytes)
    }
    .map_err(|e| format!("Failed reading {label}: {}", e.message))?;
    if bytes.is_empty() {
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
    let bytes = read_verified_file(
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

/// Monotonically advance `updates/windows-update-replay-floor.json` using atomic no-follow replacement.
pub fn record_replay_floor(updates_dir: &Path, version: &str) -> Result<(), String> {
    compare_versions(version, "0.0.0").map_err(|e| e.to_string())?;
    if let Some(existing) = read_replay_floor(updates_dir)? {
        if compare_versions(version, &existing).map_err(|e| e.to_string())? != Ordering::Greater {
            return Ok(());
        }
    }

    let payload = json!({
        "schemaVersion": 1,
        "highestAcceptedVersion": version,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|_| "Failed serializing Windows update replay floor".to_owned())?;
    write_file_atomic_nofollow(updates_dir, WINDOWS_REPLAY_FLOOR_FILE, &bytes)
        .map(|_| ())
        .map_err(|e| format!("Failed persisting Windows update replay floor: {}", e.message))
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

    let manifest_bytes = read_verified_file(
        &manifest_path,
        MANIFEST_LIMIT,
        false,
        "Windows update manifest",
    )?;
    let sig_bytes = read_verified_file(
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

    #[test]
    fn replay_floor_atomic_overwrite_is_monotonic_and_rejects_symlinks() {
        let (_root, updates_dir, _staging_dir, _artifact_path) = setup_stage(
            Some(MANIFEST_V230_JSON),
            Some(MANIFEST_V230_SIG),
            SYNTHETIC_INSTALLER_BYTES,
        );
        assert_eq!(read_replay_floor(&updates_dir).unwrap(), None);

        record_replay_floor(&updates_dir, "2.2.0").unwrap();
        assert_eq!(
            read_replay_floor(&updates_dir).unwrap().as_deref(),
            Some("2.2.0")
        );

        // Atomic overwrite advances monotonically without deleting the old file first.
        record_replay_floor(&updates_dir, "2.3.0").unwrap();
        assert_eq!(
            read_replay_floor(&updates_dir).unwrap().as_deref(),
            Some("2.3.0")
        );

        // Lower version does not regress the floor.
        record_replay_floor(&updates_dir, "2.1.0").unwrap();
        assert_eq!(
            read_replay_floor(&updates_dir).unwrap().as_deref(),
            Some("2.3.0")
        );

        #[cfg(unix)]
        {
            let floor_path = updates_dir.join(WINDOWS_REPLAY_FLOOR_FILE);
            let decoy = updates_dir.join("decoy.json");
            fs::write(&decoy, b"{}").unwrap();
            fs::remove_file(&floor_path).unwrap();
            std::os::unix::fs::symlink(&decoy, &floor_path).unwrap();
            assert!(read_replay_floor(&updates_dir).is_err());
            assert!(record_replay_floor(&updates_dir, "2.4.0").is_err());
        }
    }
}
