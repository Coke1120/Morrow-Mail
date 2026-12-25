use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    future::poll_fn,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering},
        Condvar, Mutex,
    },
    task::{Poll, Waker},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use morrow_ipc_dispatcher::dedicated::parse_update_prepared;
use morrow_receipt_pdf::local_link;
#[cfg(target_os = "macos")]
use morrow_updater_policy::execution::verify_and_assess_macos_bundle;
#[cfg(test)]
use morrow_updater_policy::execution::{
    ensure_or_preserve_quarantine_with_runner, verify_and_assess_macos_bundle_with_runner,
    CommandOutcome, CommandRunner,
};
use morrow_updater_policy::{
    download::{allowed_url, redirect_url, REQUEST_HEADERS},
    execution::{
        ensure_clean_path, extract_zip, recover_interrupted_swap, ExecutionStatus,
        MANUAL_TRUST_MESSAGE,
    },
    launcher::{validate_parent, Metadata as LauncherMetadata, PathKind},
    manifest::{
        verify_manifest, verify_sha512_file, verify_windows_feed, verify_windows_manifest,
        windows_manifest_url, Manifest, Options as ManifestOptions, ARCHIVE_LIMIT, MANIFEST_LIMIT,
        RELEASE_ROOT, WINDOWS_MANIFEST_NAME, WINDOWS_SETUP_NAME, WINDOWS_SIGNATURE_NAME,
    },
    quiescence,
};
#[cfg(test)]
use morrow_updater_policy::manifest::{
    verify_manifest_with_key, verify_windows_manifest_with_key, TrustedKey,
};
#[cfg(test)]
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::quit::UpdateQuiescenceHandshake;

use super::{
    app_package_version, PlatformEffects, MAIL_DB, READER_STATE_FILE, SETTINGS_FILE,
    SHELL_STATE_FILE,
};

const MAX_JOURNAL_BYTES: u64 = 16 * 1024;
const MAX_INFO_PLIST_BYTES: u64 = 64 * 1024;
const MACOS_APP_ID: &str = "com.coke1120.morrow-mail";
const MACOS_ZIP_BUNDLE_NAME: &str = "Morrow Mail.app";
const PENDING_INSTALL_COMMIT_FILE: &str = "pending-install-commit.json";
const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(8);
const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
const COMMIT_CANCEL_WATCH_INTERVAL: Duration = Duration::from_millis(250);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REDIRECTS: u8 = 4;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn now_timestamp_label() -> String {
    jiff::Timestamp::now().to_string()
}

#[derive(Default)]
pub struct RecoveryScan {
    pub records: Option<Value>,
    pub diagnostic: Option<String>,
}

fn read_bounded_journal_json(journal_path: &Path) -> Option<(SystemTime, Value)> {
    let meta = fs::symlink_metadata(journal_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_JOURNAL_BYTES {
        return None;
    }
    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
    let file = fs::File::open(journal_path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_JOURNAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return None;
    }
    let value = serde_json::from_slice(&bytes).ok()?;
    Some((modified, value))
}

pub fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    morrow_fs_guard::strip_windows_verbatim(path)
}

pub fn scan_startup_recovery(base_dir: &Path, platform: &str) -> RecoveryScan {
    let Ok(canon_base) = fs::canonicalize(base_dir).map(strip_windows_verbatim) else {
        return RecoveryScan::default();
    };
    let Ok(entries) = fs::read_dir(&canon_base) else {
        return RecoveryScan::default();
    };
    let mut records: Vec<(SystemTime, String, PathBuf, Value)> = Vec::new();
    for entry in entries.flatten().take(100) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".morrow-update-") {
            continue;
        }
        let staging = canon_base.join(name_str);
        let Ok(meta) = fs::symlink_metadata(&staging) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Some((modified, journal)) = read_bounded_journal_json(&staging.join("journal.json"))
        {
            records.push((modified, name_str.to_owned(), staging, journal));
        }
    }
    if records.is_empty() {
        return RecoveryScan::default();
    }
    records.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut json_records = Vec::with_capacity(records.len());
    let mut diagnostic = None;

    for (index, (_, name_str, staging, journal)) in records.into_iter().enumerate() {
        let state = journal["state"].as_str().unwrap_or_default().to_owned();
        let version = journal["version"].as_str().unwrap_or_default().to_owned();
        let mut msg = None;
        if state == "swapping" {
            let target_str = journal["target"].as_str().unwrap_or_default();
            let target_path = strip_windows_verbatim(PathBuf::from(target_str));
            let target_name = target_path.file_name().and_then(|s| s.to_str());
            let valid_target = target_path.is_absolute()
                && !target_path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
                && target_path.parent().is_some_and(|p| {
                    fs::canonicalize(p)
                        .map(strip_windows_verbatim)
                        .ok()
                        .as_ref()
                        == Some(&canon_base)
                })
                && target_name.is_some_and(|name| {
                    !name.is_empty()
                        && !matches!(
                            name,
                            MAIL_DB
                                | SETTINGS_FILE
                                | SHELL_STATE_FILE
                                | READER_STATE_FILE
                                | local_link::KEY_FILE
                        )
                });
            if valid_target {
                let resolved_target = canon_base.join(target_name.unwrap_or_default());
                match recover_interrupted_swap(&resolved_target, &staging, platform) {
                    Ok(outcome) => {
                        let recovered = outcome.status == ExecutionStatus::RecoveredRollback;
                        if index == 0 {
                            msg = Some(if recovered {
                                format!(
                                    "Recovered interrupted update swap (version {}) from {}.",
                                    outcome.version,
                                    staging.display()
                                )
                            } else {
                                format!(
                                    "Update recovery checked ({:?}) at {}.",
                                    outcome.status,
                                    staging.display()
                                )
                            });
                        }
                        json_records.push(json!({
                            "staging": name_str,
                            "state": "rolled-back",
                            "version": outcome.version,
                            "recovered": recovered,
                            "reason": outcome.reason,
                        }));
                    }
                    Err(err) => {
                        if index == 0 {
                            msg = Some(format!(
                                "An update transaction needs review (swapping). Recovery files are retained at {}. ({err})",
                                staging.display()
                            ));
                        }
                        json_records.push(json!({
                            "staging": name_str,
                            "state": state,
                            "version": version,
                            "recovered": false,
                            "code": err.code,
                            "error": err.to_string(),
                        }));
                    }
                }
            } else {
                if index == 0 {
                    msg = Some(format!(
                        "An update transaction needs review (swapping). Recovery files are retained at {}.",
                        staging.display()
                    ));
                }
                json_records.push(json!({
                    "staging": name_str,
                    "state": state,
                    "version": version,
                    "recovered": false,
                    "error": "Target outside isolated profile directory",
                }));
            }
        } else {
            if index == 0
                && matches!(
                    state.as_str(),
                    "failed" | "recovery-required" | "installing" | "staging" | "rolled-back"
                )
            {
                msg = Some(format!(
                    "An update transaction needs review ({state}). Recovery files are retained at {}.",
                    staging.display()
                ));
            }
            json_records.push(json!({
                "staging": name_str,
                "state": state,
                "version": version,
                "recovered": false,
            }));
        }
        if diagnostic.is_none() {
            diagnostic = msg;
        }
    }

    RecoveryScan {
        records: (!json_records.is_empty()).then_some(json!(json_records)),
        diagnostic,
    }
}

pub(crate) fn is_reparse_or_symlink_meta(meta: &fs::Metadata) -> bool {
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

pub(crate) fn apply_nofollow_to_open_options(opts: &mut OpenOptions) {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0x0100);
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0o400000);
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0o100000);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let _ = opts;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallEnv {
    Disabled { reason: &'static str },
    WindowsPortable,
    PackagedMacApp {
        bundle_path: PathBuf,
        arch: &'static str,
    },
    PackagedWindowsNsis {
        install_dir: PathBuf,
        exe_path: PathBuf,
    },
}

impl InstallEnv {
    pub(crate) fn is_enabled(&self) -> bool {
        matches!(
            self,
            Self::PackagedMacApp { .. } | Self::PackagedWindowsNsis { .. }
        )
    }

    pub(crate) fn disabled_reason(&self) -> &'static str {
        match self {
            Self::Disabled { reason } => reason,
            Self::WindowsPortable => {
                "Portable builds cannot auto-update. Download the latest release manually."
            }
            Self::PackagedMacApp { .. } | Self::PackagedWindowsNsis { .. } => "",
        }
    }
}

fn open_regular_file_nofollow_local(path: &Path) -> io::Result<(File, fs::Metadata)> {
    let lmeta = fs::symlink_metadata(path)?;
    if is_reparse_or_symlink_meta(&lmeta) || !lmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing symlink or non-regular file.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if lmeta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Refusing multi-linked file.",
            ));
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    apply_nofollow_to_open_options(&mut opts);
    let file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if is_reparse_or_symlink_meta(&fmeta) || !fmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing symlink or non-regular open file.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fmeta.nlink() != 1 || fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "File changed during open.",
            ));
        }
    }
    Ok((file, fmeta))
}

fn info_plist_is_production_bundle(plist_path: &Path) -> bool {
    let Ok((mut file, meta)) = open_regular_file_nofollow_local(plist_path) else {
        return false;
    };
    if meta.len() > MAX_INFO_PLIST_BYTES {
        return false;
    }
    let mut bytes = Vec::new();
    if Read::by_ref(&mut file)
        .take(MAX_INFO_PLIST_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_INFO_PLIST_BYTES
    {
        return false;
    }
    if let Ok(text) = std::str::from_utf8(&bytes) {
        if let Some(after_key) = text.split("<key>CFBundleIdentifier</key>").nth(1) {
            let trimmed = after_key.trim_start();
            if let Some(rest) = trimmed.strip_prefix("<string>") {
                if let Some((value, _)) = rest.split_once("</string>") {
                    return value.trim() == MACOS_APP_ID;
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(plist_str) = plist_path.to_str() {
            if let Ok(output) = std::process::Command::new("/usr/bin/plutil")
                .args(["-convert", "json", "-o", "-", plist_str])
                .output()
            {
                if output.status.success() {
                    if let Ok(parsed) = serde_json::from_slice::<Value>(&output.stdout) {
                        return parsed["CFBundleIdentifier"].as_str() == Some(MACOS_APP_ID);
                    }
                }
            }
        }
    }
    false
}

pub(crate) fn detect_install_env(
    platform: &str,
    live_sqlite: bool,
    sandboxed: bool,
    exe_path: Option<&Path>,
    portable_env: Option<&str>,
) -> InstallEnv {
    if !live_sqlite || sandboxed {
        return InstallEnv::Disabled {
            reason: "Sandbox updater is isolated in development/live profile mode.",
        };
    }
    let Some(exe) = exe_path else {
        return InstallEnv::Disabled {
            reason: "Auto-update is only available in packaged builds.",
        };
    };

    if platform == "darwin" {
        let Some(macos_dir) = exe.parent().filter(|p| p.ends_with("Contents/MacOS")) else {
            return InstallEnv::Disabled {
                reason: "Auto-update is only available in packaged builds.",
            };
        };
        let Some(contents_dir) = macos_dir.parent() else {
            return InstallEnv::Disabled {
                reason: "Auto-update is only available in packaged builds.",
            };
        };
        let Some(bundle_path) = contents_dir.parent() else {
            return InstallEnv::Disabled {
                reason: "Auto-update is only available in packaged builds.",
            };
        };
        let Some(bundle_name) = bundle_path.file_name().and_then(|s| s.to_str()) else {
            return InstallEnv::Disabled {
                reason: "Auto-update is only available in packaged builds.",
            };
        };
        if !bundle_name.ends_with(".app") || bundle_name == ".app" {
            return InstallEnv::Disabled {
                reason: "Auto-update is only available in packaged builds.",
            };
        }
        let Ok(canon_bundle) = fs::canonicalize(bundle_path).map(strip_windows_verbatim) else {
            return InstallEnv::Disabled {
                reason: "Auto-update is only available in packaged builds.",
            };
        };
        if ensure_clean_path(&canon_bundle).is_err()
            || !info_plist_is_production_bundle(&canon_bundle.join("Contents").join("Info.plist"))
        {
            return InstallEnv::Disabled {
                reason: "Auto-update is only available in packaged builds.",
            };
        }
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        return InstallEnv::PackagedMacApp {
            bundle_path: canon_bundle,
            arch,
        };
    }

    if platform == "win32" {
        let exe_dir = exe.parent();
        let exe_name = exe.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if portable_env.is_some_and(|v| !v.trim().is_empty())
            || exe_name.eq_ignore_ascii_case("Morrow-Mail.exe")
            || exe_dir.is_some_and(|d| d.join("morrow-portable-data").is_dir())
        {
            return InstallEnv::WindowsPortable;
        }
        if let Some(dir) = exe_dir {
            let uninstaller = dir.join("Uninstall.exe");
            let uninstaller_ok = fs::symlink_metadata(&uninstaller)
                .is_ok_and(|m| m.is_file() && !is_reparse_or_symlink_meta(&m));
            let in_target_dir = dir
                .components()
                .any(|c| matches!(c, Component::Normal(part) if part.to_string_lossy().eq_ignore_ascii_case("target")));
            let has_packaged_exe = dir.join("Morrow Mail.exe").is_file()
                || exe_name.eq_ignore_ascii_case("morrow-desktop-windows.exe")
                || exe_name.eq_ignore_ascii_case("Morrow Mail.exe");
            if uninstaller_ok && has_packaged_exe && !in_target_dir {
                let canon_dir = fs::canonicalize(dir)
                    .map(strip_windows_verbatim)
                    .unwrap_or_else(|_| dir.to_path_buf());
                let canon_exe = fs::canonicalize(exe)
                    .map(strip_windows_verbatim)
                    .unwrap_or_else(|_| exe.to_path_buf());
                return InstallEnv::PackagedWindowsNsis {
                    install_dir: canon_dir,
                    exe_path: canon_exe,
                };
            }
        }
        return InstallEnv::Disabled {
            reason: "Auto-update is only available in packaged builds.",
        };
    }

    InstallEnv::Disabled {
        reason: "Auto-update is not available on this platform.",
    }
}

#[derive(Default)]
pub(crate) struct UpdaterWakeState {
    pub(crate) manual_check: bool,
    pub(crate) state_changed: bool,
    pub(crate) stop: bool,
}

#[derive(Default)]
pub(crate) struct UpdaterWake {
    pub(crate) state: Mutex<UpdaterWakeState>,
    pub(crate) cv: Condvar,
    stop_flag: AtomicBool,
    abort_epoch: AtomicU64,
    async_wakers: Mutex<Vec<Waker>>,
}

impl UpdaterWake {
    fn wake_async_waiters(&self) {
        let wakers = {
            let mut guard = match self.async_wakers.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            std::mem::take(&mut *guard)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    pub(crate) fn notify_manual_check(&self) {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.manual_check = true;
        self.cv.notify_all();
    }

    pub(crate) fn notify_state_changed(&self) {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.state_changed = true;
        self.cv.notify_all();
    }

    pub(crate) fn notify_check_abort(&self) {
        self.abort_epoch.fetch_add(1, AtomicOrdering::SeqCst);
        self.wake_async_waiters();
    }

    pub(crate) fn notify_stop(&self) {
        {
            let mut guard = match self.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.stop = true;
            self.cv.notify_all();
        }
        self.stop_flag.store(true, AtomicOrdering::SeqCst);
        self.wake_async_waiters();
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stop_flag.load(AtomicOrdering::SeqCst)
    }

    pub(crate) fn current_check_epoch(&self) -> u64 {
        self.abort_epoch.load(AtomicOrdering::SeqCst)
    }

    pub(crate) fn is_cancelled(&self, expected_epoch: Option<u64>) -> bool {
        self.is_stopped() || expected_epoch.is_some_and(|e| self.current_check_epoch() != e)
    }

    pub(crate) async fn wait_cancelled(&self, expected_epoch: Option<u64>) {
        poll_fn(|cx| {
            if self.is_cancelled(expected_epoch) {
                return Poll::Ready(());
            }
            {
                let mut guard = match self.async_wakers.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if self.is_cancelled(expected_epoch) {
                    return Poll::Ready(());
                }
                let waker = cx.waker();
                if !guard.iter().any(|existing| existing.will_wake(waker)) {
                    guard.push(waker.clone());
                }
            }
            if self.is_cancelled(expected_epoch) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

#[derive(Clone)]
pub(crate) struct RemoteCandidate {
    pub(crate) version: String,
    pub(crate) artifact_path: PathBuf,
    pub(crate) expected_digest: String,
    pub(crate) expected_size: u64,
}

pub(crate) struct PreflightPlan {
    pub(crate) nonce: String,
    pub(crate) candidate: RemoteCandidate,
    pub(crate) profile_dir: PathBuf,
    pub(crate) install_env: InstallEnv,
    #[cfg(test)]
    pub(crate) test_spctl_ok: Option<bool>,
    #[cfg(test)]
    pub(crate) test_xattrs: Option<
        std::sync::Arc<Mutex<std::collections::HashMap<String, String>>>,
    >,
}

pub(crate) enum PrepareStep {
    Immediate(Value),
    RunPreflight(PreflightPlan),
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestUpdaterOverride {
    pub(crate) base_url: String,
    pub(crate) current_version: String,
    pub(crate) trusted_key_spki: Option<Vec<u8>>,
    pub(crate) spctl_ok: Option<bool>,
    pub(crate) xattrs: std::sync::Arc<Mutex<std::collections::HashMap<String, String>>>,
}

#[cfg(test)]
struct TestMacRunner {
    spctl_ok: bool,
    xattrs: std::sync::Arc<Mutex<std::collections::HashMap<String, String>>>,
}

#[cfg(test)]
impl CommandRunner for TestMacRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[&str],
        _timeout_ms: u64,
    ) -> Result<CommandOutcome, morrow_updater_policy::Error> {
        let ok = |stdout: Vec<u8>| {
            Ok(CommandOutcome {
                exit_code: Some(0),
                signal: None,
                timed_out: false,
                stdout,
                stderr: Vec::new(),
            })
        };
        match (program, args) {
            ("/usr/bin/xattr", ["-px", "com.apple.quarantine", path]) => {
                if let Some(hex) = self
                    .xattrs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(*path)
                    .cloned()
                {
                    ok(hex.into_bytes())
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
                self.xattrs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert((*path).to_owned(), (*hex).to_owned());
                ok(Vec::new())
            }
            ("/usr/bin/plutil", _) => {
                let plist_path = args.last().copied().unwrap_or("");
                let raw = fs::read_to_string(plist_path).unwrap_or_default();
                let extract = |key: &str| -> String {
                    raw.split(&format!("<key>{key}</key>"))
                        .nth(1)
                        .and_then(|s| s.trim_start().strip_prefix("<string>"))
                        .and_then(|s| s.split_once("</string>"))
                        .map_or_else(String::new, |(v, _)| v.trim().to_owned())
                };
                let json = json!({
                    "CFBundleIdentifier": extract("CFBundleIdentifier"),
                    "CFBundleShortVersionString": extract("CFBundleShortVersionString"),
                    "CFBundleExecutable": extract("CFBundleExecutable"),
                    "LSMinimumSystemVersion": extract("LSMinimumSystemVersion"),
                });
                ok(json.to_string().into_bytes())
            }
            ("/usr/bin/sw_vers", _) => ok(b"15.0\n".to_vec()),
            ("/usr/bin/codesign", _) => ok(Vec::new()),
            ("/usr/sbin/spctl", _) => {
                if self.spctl_ok {
                    ok(b"accepted\nsource=Notarized Developer ID\n".to_vec())
                } else {
                    Ok(CommandOutcome {
                        exit_code: Some(1),
                        signal: None,
                        timed_out: false,
                        stdout: Vec::new(),
                        stderr: b"rejected\nsource=Unnotarized Developer ID\n".to_vec(),
                    })
                }
            }
            _ => Ok(CommandOutcome {
                exit_code: Some(1),
                signal: None,
                timed_out: false,
                stdout: Vec::new(),
                stderr: b"Unexpected command runner call".to_vec(),
            }),
        }
    }
}

pub struct LiveUpdater {
    platform: &'static str,
    nonce_prefix: &'static str,
    manual_message: &'static str,
    profile_dir: Option<PathBuf>,
    current_version: &'static str,
    install_env: InstallEnv,
    last_checked_at: Option<Value>,
    last_attempt_at: Option<Value>,
    checking: bool,
    available: bool,
    downloading: bool,
    downloaded: bool,
    version: Option<String>,
    progress: u64,
    error: Option<String>,
    installing: bool,
    gate_closed: bool,
    manual_available: bool,
    manual_required: bool,
    disabled_reason: &'static str,
    recovery: Option<Value>,
    quiescence: UpdateQuiescenceHandshake,
    nonce_seq: u64,
    pending_candidate: Option<RemoteCandidate>,
    committed_install_path: Option<PathBuf>,
    last_progress_broadcast_pct: u64,
    #[cfg(test)]
    test_override: Option<TestUpdaterOverride>,
}

impl LiveUpdater {
    pub fn new(
        platform: &'static str,
        nonce_prefix: &'static str,
        manual_message: &'static str,
        scan: RecoveryScan,
        override_diagnostic: Option<String>,
    ) -> Self {
        let install_env = InstallEnv::Disabled {
            reason: "Sandbox updater is isolated in development/live profile mode.",
        };
        let disabled_reason = install_env.disabled_reason();
        Self {
            platform,
            nonce_prefix,
            manual_message,
            profile_dir: None,
            current_version: app_package_version(),
            install_env,
            last_checked_at: None,
            last_attempt_at: None,
            checking: false,
            available: false,
            downloading: false,
            downloaded: false,
            version: None,
            progress: 0,
            error: override_diagnostic.or(scan.diagnostic),
            installing: false,
            gate_closed: false,
            manual_available: true,
            manual_required: false,
            disabled_reason,
            recovery: scan.records,
            quiescence: UpdateQuiescenceHandshake::default(),
            nonce_seq: 0,
            pending_candidate: None,
            committed_install_path: None,
            last_progress_broadcast_pct: 0,
            #[cfg(test)]
            test_override: None,
        }
    }

    pub fn with_live_profile(
        mut self,
        profile_dir: PathBuf,
        live_sqlite: bool,
        sandboxed: bool,
    ) -> Self {
        let exe_path = env::current_exe().ok();
        let portable_env = env::var("PORTABLE_EXECUTABLE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                env::var("PORTABLE_EXECUTABLE_FILE")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let install_env = detect_install_env(
            self.platform,
            live_sqlite,
            sandboxed,
            exe_path.as_deref(),
            portable_env.as_deref(),
        );
        self.disabled_reason = install_env.disabled_reason();
        self.profile_dir = Some(profile_dir);
        self.install_env = install_env;
        self
    }

    #[cfg(test)]
    pub(crate) fn configure_test_packaged(
        &mut self,
        install_env: InstallEnv,
        base_url: String,
        current_version: String,
        trusted_key: Option<TrustedKey>,
        spctl_ok: Option<bool>,
    ) {
        self.disabled_reason = install_env.disabled_reason();
        self.install_env = install_env;
        let xattrs = self
            .test_override
            .as_ref()
            .map(|o| std::sync::Arc::clone(&o.xattrs))
            .unwrap_or_else(|| {
                std::sync::Arc::new(Mutex::new(std::collections::HashMap::new()))
            });
        self.test_override = Some(TestUpdaterOverride {
            base_url,
            current_version,
            trusted_key_spki: trusted_key.map(|k| k.as_spki().to_vec()),
            spctl_ok,
            xattrs,
        });
    }

    pub fn is_enabled(&self) -> bool {
        self.install_env.is_enabled()
    }

    pub fn gate_closed(&self) -> bool {
        self.gate_closed
    }

    pub(crate) fn is_watching_commit_cancel(&self) -> bool {
        self.committed_install_path.is_some() && self.gate_closed
    }

    pub(crate) fn is_quiescent_or_installing(&self) -> bool {
        self.gate_closed || self.installing
    }

    pub(crate) fn abort_background_check(&mut self) {
        self.checking = false;
        self.downloading = false;
    }

    pub(crate) fn reconcile_cancelled_quit(&mut self) -> bool {
        let Some(ref commit_path) = self.committed_install_path else {
            return false;
        };
        if !self.gate_closed {
            return false;
        }
        if matches!(fs::symlink_metadata(commit_path), Err(err) if err.kind() == io::ErrorKind::NotFound)
        {
            self.committed_install_path = None;
            self.gate_closed = false;
            self.installing = false;
            let _ = self.quiescence.resume();
            return true;
        }
        false
    }

    pub(crate) fn cancel_pending_install(&mut self) -> Option<String> {
        if let Some(commit_path) = self.committed_install_path.take() {
            if let Ok(meta) = fs::symlink_metadata(&commit_path) {
                if !is_reparse_or_symlink_meta(&meta) && meta.is_file() {
                    let _ = fs::remove_file(&commit_path);
                }
            }
        }
        self.gate_closed = false;
        self.installing = false;
        self.quiescence.resume()
    }

    pub fn startup_ready(&self) -> bool {
        self.quiescence.startup_ready()
    }

    pub fn mark_startup_ready(&mut self) {
        self.quiescence.mark_startup_ready();
    }

    pub fn seed_smoke_update_ready(&mut self, version: &str) {
        self.available = true;
        self.downloaded = true;
        self.version = Some(version.to_owned());
        self.progress = 100;
        self.error = None;
    }

    pub(crate) fn verified_cached_artifact_path(&self) -> Option<PathBuf> {
        let candidate = self.pending_candidate.as_ref()?;
        let meta = fs::symlink_metadata(&candidate.artifact_path).ok()?;
        if is_reparse_or_symlink_meta(&meta) || !meta.is_file() {
            return None;
        }
        Some(candidate.artifact_path.clone())
    }

    pub fn snapshot(&self) -> Value {
        let enabled = self.is_enabled();
        let disabled_reason = if enabled {
            Value::Null
        } else {
            json!(self.disabled_reason)
        };
        json!({
            "platform": self.platform,
            "checking": self.checking,
            "lastCheckedAt": self.last_checked_at,
            "lastAttemptAt": self.last_attempt_at,
            "available": self.available,
            "downloading": self.downloading,
            "downloaded": self.downloaded,
            "version": self.version,
            "progress": self.progress,
            "error": self.error,
            "installing": self.installing,
            "enabled": enabled,
            "needsToken": false,
            "channel": "stable",
            "requiresExplicitInstall": true,
            "manualAvailable": self.manual_available,
            "manualRequired": self.manual_required,
            "disabledReason": disabled_reason,
            "startupReady": self.quiescence.startup_ready(),
            "gateClosed": self.gate_closed,
            "recovery": self.recovery,
        })
    }

    pub fn check(&mut self) -> Value {
        let (reply, _) = self.begin_check();
        reply
    }

    pub(crate) fn begin_check(&mut self) -> (Value, bool) {
        let _ = self.reconcile_cancelled_quit();
        if !self.is_enabled() {
            let now = json!(now_timestamp_label());
            self.last_attempt_at = Some(now.clone());
            self.last_checked_at = Some(now);
            self.manual_available = true;
            let snap = self.snapshot();
            return (
                json!({
                    "value": snap,
                    "updateState": snap,
                }),
                false,
            );
        }
        if self.checking || self.downloading || self.installing || self.gate_closed {
            let snap = self.snapshot();
            return (
                json!({
                    "value": snap,
                    "updateState": snap,
                }),
                false,
            );
        }
        self.checking = true;
        self.error = None;
        self.last_attempt_at = Some(json!(now_timestamp_label()));
        let snap = self.snapshot();
        (
            json!({
                "value": snap,
                "updateState": snap,
            }),
            true,
        )
    }

    pub(crate) fn begin_background_check(&mut self) -> Option<(BackgroundCheckContext, Value)> {
        let _ = self.reconcile_cancelled_quit();
        if !self.is_enabled() || self.downloading || self.installing || self.gate_closed {
            return None;
        }
        let profile_dir = self.profile_dir.clone()?;
        self.checking = true;
        self.error = None;
        if self.last_attempt_at.is_none() {
            self.last_attempt_at = Some(json!(now_timestamp_label()));
        }
        #[cfg(test)]
        let test_override = self.test_override.clone();
        #[cfg(test)]
        let current_version = test_override
            .as_ref()
            .map_or_else(|| self.current_version.to_owned(), |t| t.current_version.clone());
        #[cfg(not(test))]
        let current_version = self.current_version.to_owned();
        let snap = self.snapshot();
        Some((
            BackgroundCheckContext {
                install_env: self.install_env.clone(),
                profile_dir,
                current_version,
                #[cfg(test)]
                test_override,
            },
            snap,
        ))
    }

    pub(crate) fn on_up_to_date(&mut self) -> Option<Value> {
        if self.is_quiescent_or_installing() {
            self.abort_background_check();
            return None;
        }
        let now = json!(now_timestamp_label());
        self.last_checked_at = Some(now.clone());
        self.last_attempt_at = Some(now);
        self.checking = false;
        self.downloading = false;
        self.available = false;
        self.downloaded = false;
        self.version = None;
        self.progress = 0;
        self.pending_candidate = None;
        self.error = None;
        Some(self.snapshot())
    }

    pub(crate) fn on_check_error(&mut self, msg: String, manual_required: bool) -> Option<Value> {
        if self.is_quiescent_or_installing() {
            self.abort_background_check();
            return None;
        }
        self.last_attempt_at = Some(json!(now_timestamp_label()));
        self.checking = false;
        self.downloading = false;
        self.manual_available = true;
        if manual_required {
            self.manual_required = true;
        }
        self.error = Some(msg);
        Some(self.snapshot())
    }

    pub(crate) fn on_update_discovered(&mut self, version: String) -> Option<Value> {
        if self.is_quiescent_or_installing() {
            self.abort_background_check();
            return None;
        }
        let now = json!(now_timestamp_label());
        self.last_checked_at = Some(now.clone());
        self.last_attempt_at = Some(now);
        self.checking = false;
        self.available = true;
        self.downloading = true;
        self.downloaded = false;
        self.version = Some(version);
        self.progress = 0;
        self.last_progress_broadcast_pct = 0;
        self.error = None;
        Some(self.snapshot())
    }

    pub(crate) fn on_download_progress(&mut self, pct: u64) -> Option<Value> {
        if self.is_quiescent_or_installing() {
            self.abort_background_check();
            return None;
        }
        let clamped = pct.min(99);
        if clamped < self.last_progress_broadcast_pct.saturating_add(5) && clamped > 0 {
            return None;
        }
        self.last_progress_broadcast_pct = clamped;
        self.progress = clamped;
        Some(self.snapshot())
    }

    pub(crate) fn on_download_complete(&mut self, candidate: RemoteCandidate) -> Option<Value> {
        if self.is_quiescent_or_installing() {
            self.abort_background_check();
            return None;
        }
        self.checking = false;
        self.downloading = false;
        self.available = true;
        self.downloaded = true;
        self.version = Some(candidate.version.clone());
        self.progress = 100;
        self.last_progress_broadcast_pct = 100;
        self.error = None;
        self.manual_required = false;
        self.pending_candidate = Some(candidate);
        Some(self.snapshot())
    }

    pub fn manual(&mut self) -> Value {
        self.manual_required = true;
        self.manual_available = true;
        self.error = Some(self.manual_message.to_owned());
        let snap = self.snapshot();
        json!({
            "value": snap,
            "updateState": snap,
        })
    }

    pub fn manual_live(&mut self, open_result: Result<(), String>) -> Value {
        self.manual_required = true;
        self.manual_available = true;
        self.error = open_result.err();
        let snap = self.snapshot();
        json!({
            "value": snap,
            "updateState": snap,
        })
    }

    pub fn install(&mut self) -> Value {
        let _ = self.reconcile_cancelled_quit();
        if let Err(err) = quiescence::begin_prepare(self.gate_closed, 0.0, Some(30_000.0)) {
            return json!({ "error": err.to_string() });
        }
        if let Err(err) = quiescence::renderer_can_prepare(true, self.installing) {
            return json!({ "error": err.to_string() });
        }
        if self.is_enabled() && (!self.downloaded || self.pending_candidate.is_none()) {
            return json!({ "error": "No downloaded update is ready to install." });
        }
        self.nonce_seq = self.nonce_seq.saturating_add(1).max(1);
        let nonce = format!("{}-{}", self.nonce_prefix, self.nonce_seq);
        if let Err(msg) = self.quiescence.begin(nonce.clone()) {
            self.error = Some(msg.to_owned());
            return json!({ "error": msg });
        }
        self.gate_closed = true;
        self.installing = true;
        self.error = None;
        let snap = self.snapshot();
        json!({
            "value": snap,
            "updatePrepareForInstall": { "nonce": nonce },
            "updateState": snap,
        })
    }

    pub fn prepared(&mut self, payload: &Value) -> Value {
        self.prepared_with_active(payload, 0)
    }

    pub(crate) fn prepared_with_active(&mut self, payload: &Value, active_spokes: usize) -> Value {
        let Ok((nonce, ok)) = parse_update_prepared(payload) else {
            return json!({ "error": "Invalid payload" });
        };
        let Some(outcome) = self.quiescence.on_prepared(&nonce, ok) else {
            return json!({ "value": Value::Null });
        };
        let resumed = self.quiescence.resume();
        self.gate_closed = false;
        self.installing = false;
        self.error = match outcome {
            Ok(()) => match quiescence::drain(active_spokes, 0.0, 30_000.0) {
                Ok(quiescence::Drain::Ready) => {
                    self.manual_available = true;
                    Some("No verified update archive is staged in sandbox mode.".to_owned())
                }
                Ok(quiescence::Drain::Wait) | Err(_) => Some(
                    "Mail or settings operations are still running. Update cancelled; retry when they finish."
                        .to_owned(),
                ),
            },
            Err(msg) => Some(msg.to_owned()),
        };
        let snap = self.snapshot();
        let mut reply = json!({
            "value": Value::Null,
            "updateState": snap,
        });
        if let Some(resume_nonce) = resumed {
            reply["updateResume"] = json!({ "nonce": resume_nonce });
        }
        reply
    }

    pub(crate) fn begin_prepare_commit(
        &mut self,
        payload: &Value,
        active_spokes: usize,
    ) -> PrepareStep {
        let _ = self.reconcile_cancelled_quit();
        if !self.is_enabled() {
            return PrepareStep::Immediate(self.prepared_with_active(payload, active_spokes));
        }
        let Ok((nonce, ok)) = parse_update_prepared(payload) else {
            return PrepareStep::Immediate(json!({ "error": "Invalid payload" }));
        };
        let Some(outcome) = self.quiescence.on_prepared(&nonce, ok) else {
            return PrepareStep::Immediate(json!({ "value": Value::Null }));
        };
        match outcome {
            Err(msg) => {
                self.committed_install_path = None;
                self.gate_closed = false;
                self.installing = false;
                let resumed = self.quiescence.resume().unwrap_or(nonce);
                self.error = Some(msg.to_owned());
                let snap = self.snapshot();
                PrepareStep::Immediate(json!({
                    "value": Value::Null,
                    "updateState": snap,
                    "updateResume": { "nonce": resumed },
                }))
            }
            Ok(()) => {
                if !matches!(
                    quiescence::drain(active_spokes, 0.0, 30_000.0),
                    Ok(quiescence::Drain::Ready)
                ) {
                    self.committed_install_path = None;
                    self.gate_closed = false;
                    self.installing = false;
                    let resumed = self.quiescence.resume().unwrap_or(nonce);
                    self.error = Some(
                        "Mail or settings operations are still running. Update cancelled; retry when they finish."
                            .to_owned(),
                    );
                    let snap = self.snapshot();
                    return PrepareStep::Immediate(json!({
                        "value": Value::Null,
                        "updateState": snap,
                        "updateResume": { "nonce": resumed },
                    }));
                }
                let (Some(candidate), Some(profile_dir)) =
                    (self.pending_candidate.clone(), self.profile_dir.clone())
                else {
                    self.committed_install_path = None;
                    self.gate_closed = false;
                    self.installing = false;
                    let resumed = self.quiescence.resume().unwrap_or(nonce);
                    self.error = Some("No verified update archive is staged.".to_owned());
                    let snap = self.snapshot();
                    return PrepareStep::Immediate(json!({
                        "value": Value::Null,
                        "updateState": snap,
                        "updateResume": { "nonce": resumed },
                    }));
                };
                PrepareStep::RunPreflight(PreflightPlan {
                    nonce,
                    candidate,
                    profile_dir,
                    install_env: self.install_env.clone(),
                    #[cfg(test)]
                    test_spctl_ok: self.test_override.as_ref().and_then(|o| o.spctl_ok),
                    #[cfg(test)]
                    test_xattrs: self
                        .test_override
                        .as_ref()
                        .map(|o| std::sync::Arc::clone(&o.xattrs)),
                })
            }
        }
    }

    pub(crate) fn finish_preflight(
        &mut self,
        nonce: &str,
        result: Result<PathBuf, (String, bool)>,
    ) -> Value {
        match result {
            Ok(commit_path) => {
                self.gate_closed = true;
                self.installing = true;
                self.committed_install_path = Some(commit_path);
                self.error = None;
                let snap = self.snapshot();
                json!({
                    "value": Value::Null,
                    "updateQuitAndInstall": true,
                    "updateState": snap,
                })
            }
            Err((msg, manual_req)) => {
                self.committed_install_path = None;
                self.gate_closed = false;
                self.installing = false;
                self.manual_available = true;
                if manual_req {
                    self.manual_required = true;
                }
                self.error = Some(msg);
                let resumed = self
                    .quiescence
                    .resume()
                    .unwrap_or_else(|| nonce.to_owned());
                let snap = self.snapshot();
                json!({
                    "value": Value::Null,
                    "updateState": snap,
                    "updateResume": { "nonce": resumed },
                })
            }
        }
    }
}

pub(crate) struct BackgroundCheckContext {
    pub(crate) install_env: InstallEnv,
    pub(crate) profile_dir: PathBuf,
    pub(crate) current_version: String,
    #[cfg(test)]
    pub(crate) test_override: Option<TestUpdaterOverride>,
}

pub(crate) struct SignedWindowsManifest {
    pub(crate) manifest: Manifest,
    pub(crate) manifest_bytes: Vec<u8>,
    pub(crate) sig_bytes: Vec<u8>,
}

pub(crate) struct DiscoveredArtifact {
    pub(crate) version: String,
    pub(crate) url: String,
    pub(crate) expected_size: u64,
    pub(crate) expected_digest: String,
    pub(crate) filename: String,
    pub(crate) macos_manifest: Option<Manifest>,
    pub(crate) windows_manifest: Option<SignedWindowsManifest>,
}

pub fn persist_verified_windows_manifest_files(
    version_dir: &Path,
    manifest_bytes: &[u8],
    sig_bytes: &[u8],
) -> Result<(), String> {
    let canon_dir = ensure_private_dir(version_dir)?;
    morrow_fs_guard::write_file_atomic_nofollow(&canon_dir, WINDOWS_MANIFEST_NAME, manifest_bytes)
        .map_err(|_| "Failed persisting Windows update manifest.".to_owned())?;
    morrow_fs_guard::write_file_atomic_nofollow(&canon_dir, WINDOWS_SIGNATURE_NAME, sig_bytes)
        .map_err(|_| "Failed persisting Windows update signature.".to_owned())?;
    Ok(())
}

pub(crate) enum DiscoveredUpdate {
    UpToDate,
    Available(Box<DiscoveredArtifact>),
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_or_symlink_meta(&meta) || !meta.is_dir() {
                return Err("Update directory path is unsafe.".to_owned());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if (meta.mode() & 0o077) != 0 {
                    return Err("Update directory has overly permissive permissions.".to_owned());
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder
                .create(path)
                .map_err(|_| "Could not create private update directory.".to_owned())?;
        }
        Err(_) => return Err("Could not inspect update directory.".to_owned()),
    }
    fs::canonicalize(path)
        .map(strip_windows_verbatim)
        .map_err(|_| "Could not resolve update directory.".to_owned())
}

fn verify_sha256_file_exact(path: &Path, expected_size: u64, expected_sha256: &str) -> bool {
    let Ok((mut file, meta)) = open_regular_file_nofollow_local(path) else {
        return false;
    };
    if meta.len() != expected_size {
        return false;
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let Ok(n) = file.read(&mut buf) else {
            return false;
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > expected_size {
            return false;
        }
        hasher.update(&buf[..n]);
    }
    if total != expected_size {
        return false;
    }
    let actual_hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut diff = 0u8;
    if actual_hex.len() != expected_sha256.len() {
        return false;
    }
    for (a, b) in actual_hex.bytes().zip(expected_sha256.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn write_private_json_atomic(dir: &Path, filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let canon_dir = ensure_private_dir(dir)?;
    let seq = TMP_FILE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let tmp_path = canon_dir.join(format!(".{filename}.{}.{seq}.tmp", std::process::id()));
    let dest_path = canon_dir.join(filename);

    if let Ok(meta) = fs::symlink_metadata(&dest_path) {
        if is_reparse_or_symlink_meta(&meta) || !meta.is_file() {
            return Err("Refusing to overwrite symlinked pending install commit.".to_owned());
        }
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    apply_nofollow_to_open_options(&mut opts);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|_| "Could not stage pending install commit.".to_owned())?;
    if file.write_all(bytes).and_then(|()| file.sync_all()).is_err() {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err("Failed flushing pending install commit.".to_owned());
    }
    drop(file);
    if fs::rename(&tmp_path, &dest_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err("Failed finalizing pending install commit.".to_owned());
    }
    fs::canonicalize(&dest_path)
        .map(strip_windows_verbatim)
        .map_err(|_| "Could not resolve pending install commit.".to_owned())
}

fn resolve_request_url(
    raw_url: &str,
    redirect: bool,
    #[cfg(test)] test_override: Option<&TestUpdaterOverride>,
) -> Result<Url, String> {
    #[cfg(test)]
    if let Some(ov) = test_override {
        let rewritten = if let Some(rel) = raw_url.strip_prefix(RELEASE_ROOT) {
            format!("{}/{}", ov.base_url.trim_end_matches('/'), rel)
        } else {
            raw_url.to_owned()
        };
        let parsed = Url::parse(&rewritten).map_err(|_| "Invalid test update URL.".to_owned())?;
        let base_parsed =
            Url::parse(&ov.base_url).map_err(|_| "Invalid test update base URL.".to_owned())?;
        if parsed.scheme() == base_parsed.scheme()
            && parsed.host_str() == base_parsed.host_str()
            && parsed.port() == base_parsed.port()
        {
            return Ok(parsed);
        }
    }
    let _ = redirect;
    allowed_url(raw_url, redirect).map_err(|e| e.to_string())
}

fn resolve_redirect_hop(
    current: &Url,
    location: Option<&str>,
    followed: u8,
    #[cfg(test)] test_override: Option<&TestUpdaterOverride>,
) -> Result<Url, String> {
    #[cfg(test)]
    if let Some(ov) = test_override {
        if followed < MAX_REDIRECTS {
            if let Some(loc) = location {
                if let Ok(next) = current.join(loc) {
                    if let Ok(base) = Url::parse(&ov.base_url) {
                        if next.scheme() == base.scheme()
                            && next.host_str() == base.host_str()
                            && next.port() == base.port()
                        {
                            return Ok(next);
                        }
                    }
                }
            }
        }
    }
    redirect_url(current, location, followed).map_err(|e| e.to_string())
}

async fn send_get_with_redirects(
    client: &Client,
    initial_url: &str,
    timeout: Duration,
    #[cfg(test)] test_override: Option<&TestUpdaterOverride>,
) -> Result<reqwest::Response, String> {
    #[cfg(test)]
    let mut url = resolve_request_url(initial_url, false, test_override)?;
    #[cfg(not(test))]
    let mut url = resolve_request_url(initial_url, false)?;

    for followed in 0..=MAX_REDIRECTS {
        let mut req = client.get(url.clone()).timeout(timeout);
        for &(k, v) in &REQUEST_HEADERS {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| "Update check request failed.".to_owned())?;
        if matches!(
            resp.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok());
            #[cfg(test)]
            {
                url = resolve_redirect_hop(&url, loc, followed, test_override)?;
            }
            #[cfg(not(test))]
            {
                url = resolve_redirect_hop(&url, loc, followed)?;
            }
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!("Update server returned status {}.", resp.status()));
        }
        return Ok(resp);
    }
    Err("Too many update redirects.".to_owned())
}

async fn fetch_bounded_bytes(
    client: &Client,
    url: &str,
    limit: usize,
    #[cfg(test)] test_override: Option<&TestUpdaterOverride>,
) -> Result<Vec<u8>, String> {
    #[cfg(test)]
    let mut resp = send_get_with_redirects(client, url, FETCH_TIMEOUT, test_override).await?;
    #[cfg(not(test))]
    let mut resp = send_get_with_redirects(client, url, FETCH_TIMEOUT).await?;

    let mut out = Vec::with_capacity(limit.min(8192));
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| "Failed reading update metadata.".to_owned())?
    {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err("Update metadata exceeds size limit.".to_owned());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub(crate) fn fetch_and_verify_manifest(
    app_runtime: &super::app_runtime::AppRuntime,
    ctx: &BackgroundCheckContext,
    wake: &UpdaterWake,
    check_epoch: Option<u64>,
) -> Result<DiscoveredUpdate, String> {
    if wake.is_cancelled(check_epoch) {
        return Err("Update check cancelled.".to_owned());
    }

    app_runtime.block_on(async {
        let work = async {
            #[cfg(test)]
            let client: Client = if ctx.test_override.is_some() {
                Client::builder()
                    .redirect(Policy::none())
                    .connect_timeout(FETCH_TIMEOUT)
                    .timeout(FETCH_TIMEOUT)
                    .user_agent("MorrowUpdater")
                    .build()
                    .map_err(|_| "Could not configure update HTTP client.".to_owned())?
            } else {
                (**app_runtime.updater_http()).clone()
            };
            #[cfg(not(test))]
            let client: Client = (**app_runtime.updater_http()).clone();

        match &ctx.install_env {
            InstallEnv::PackagedMacApp { arch, .. } => {
                let json_url = format!("{RELEASE_ROOT}latest/download/update-manifest-macos-{arch}.json");
                let sig_url = format!("{json_url}.sig");
                #[cfg(test)]
                let ov = ctx.test_override.as_ref();
                #[cfg(test)]
                let manifest_bytes =
                    fetch_bounded_bytes(&client, &json_url, MANIFEST_LIMIT, ov).await?;
                #[cfg(not(test))]
                let manifest_bytes =
                    fetch_bounded_bytes(&client, &json_url, MANIFEST_LIMIT).await?;

                #[cfg(test)]
                let sig_bytes = fetch_bounded_bytes(&client, &sig_url, 1024, ov).await?;
                #[cfg(not(test))]
                let sig_bytes = fetch_bounded_bytes(&client, &sig_url, 1024).await?;

                let sig_str = std::str::from_utf8(&sig_bytes)
                    .map_err(|_| "Invalid update manifest signature encoding.".to_owned())?
                    .trim()
                    .to_owned();

                let options = ManifestOptions {
                    platform: "darwin",
                    arch,
                    current_version: &ctx.current_version,
                    expected_version: None,
                    highest_accepted_version: None,
                };
                #[cfg(test)]
                let verified_res = match ov
                    .and_then(|o| o.trusted_key_spki.as_deref())
                    .and_then(TrustedKey::from_ed25519_spki)
                {
                    Some(key) => verify_manifest_with_key(&manifest_bytes, &sig_str, options, &key),
                    None => verify_manifest(&manifest_bytes, &sig_str, options),
                };
                #[cfg(not(test))]
                let verified_res = verify_manifest(&manifest_bytes, &sig_str, options);

                match verified_res {
                    Ok(manifest) => {
                        let version = manifest.version().to_owned();
                        let filename = manifest
                            .url()
                            .rsplit('/')
                            .next()
                            .unwrap_or("Morrow-Mail-mac.zip")
                            .to_owned();
                        Ok(DiscoveredUpdate::Available(Box::new(DiscoveredArtifact {
                            url: manifest.url().to_owned(),
                            expected_size: manifest.size(),
                            expected_digest: manifest.sha256().to_owned(),
                            version,
                            filename,
                            macos_manifest: Some(manifest),
                            windows_manifest: None,
                        })))
                    }
                    Err(err) if err.code == Some("UPDATE_NOT_NEWER") => {
                        Ok(DiscoveredUpdate::UpToDate)
                    }
                    Err(err) => Err(err.to_string()),
                }
            }
            InstallEnv::PackagedWindowsNsis { .. } => {
                let yml_url = format!("{RELEASE_ROOT}latest/download/latest.yml");
                #[cfg(test)]
                let ov = ctx.test_override.as_ref();
                #[cfg(test)]
                let yml_bytes = fetch_bounded_bytes(&client, &yml_url, MANIFEST_LIMIT, ov).await?;
                #[cfg(not(test))]
                let yml_bytes = fetch_bounded_bytes(&client, &yml_url, MANIFEST_LIMIT).await?;

                let feed = match verify_windows_feed(&yml_bytes, &ctx.current_version) {
                    Ok(feed) => feed,
                    Err(err) if err.code == Some("UPDATE_NOT_NEWER") => {
                        return Ok(DiscoveredUpdate::UpToDate);
                    }
                    Err(err) => return Err(err.to_string()),
                };

                let json_url = windows_manifest_url(feed.version()).map_err(|e| e.to_string())?;
                let sig_url = format!("{json_url}.sig");
                #[cfg(test)]
                let manifest_bytes =
                    fetch_bounded_bytes(&client, &json_url, MANIFEST_LIMIT, ov).await?;
                #[cfg(not(test))]
                let manifest_bytes =
                    fetch_bounded_bytes(&client, &json_url, MANIFEST_LIMIT).await?;

                #[cfg(test)]
                let sig_bytes = fetch_bounded_bytes(&client, &sig_url, 1024, ov).await?;
                #[cfg(not(test))]
                let sig_bytes = fetch_bounded_bytes(&client, &sig_url, 1024).await?;

                let sig_str = std::str::from_utf8(&sig_bytes)
                    .map_err(|_| "Invalid update manifest signature encoding.".to_owned())?
                    .trim()
                    .to_owned();

                let options = ManifestOptions {
                    platform: "win32",
                    arch: "x64",
                    current_version: &ctx.current_version,
                    expected_version: Some(feed.version()),
                    highest_accepted_version: None,
                };
                #[cfg(test)]
                let verified_res = match ov
                    .and_then(|o| o.trusted_key_spki.as_deref())
                    .and_then(TrustedKey::from_ed25519_spki)
                {
                    Some(key) => {
                        verify_windows_manifest_with_key(&manifest_bytes, &sig_str, options, &key)
                    }
                    None => verify_windows_manifest(&manifest_bytes, &sig_str, options),
                };
                #[cfg(not(test))]
                let verified_res = verify_windows_manifest(&manifest_bytes, &sig_str, options);

                match verified_res {
                    Ok(manifest) => {
                        if manifest.url() != feed.url() || manifest.size() != feed.size() {
                            return Err(
                                "Windows update manifest does not match release feed.".to_owned()
                            );
                        }
                        Ok(DiscoveredUpdate::Available(Box::new(DiscoveredArtifact {
                            version: feed.version().to_owned(),
                            url: feed.url().to_owned(),
                            expected_size: feed.size(),
                            expected_digest: feed.sha512().to_owned(),
                            filename: WINDOWS_SETUP_NAME.to_owned(),
                            macos_manifest: None,
                            windows_manifest: Some(SignedWindowsManifest {
                                manifest,
                                manifest_bytes,
                                sig_bytes,
                            }),
                        })))
                    }
                    Err(err) if err.code == Some("UPDATE_NOT_NEWER") => {
                        Ok(DiscoveredUpdate::UpToDate)
                    }
                    Err(err) => Err(err.to_string()),
                }
            }
            InstallEnv::Disabled { .. } | InstallEnv::WindowsPortable => {
                Ok(DiscoveredUpdate::UpToDate)
            }
        }
        };
        tokio::select! {
            biased;
            _ = wake.wait_cancelled(check_epoch) => Err("Update check cancelled.".to_owned()),
            res = work => res,
        }
    })
}

fn verify_downloaded_file_for_update(
    path: &Path,
    expected_size: u64,
    expected_digest: &str,
    macos_manifest: Option<&Manifest>,
    windows_manifest: Option<&SignedWindowsManifest>,
) -> Result<(), String> {
    if let Some(manifest) = macos_manifest {
        morrow_updater_policy::execution::verify_artifact_file(path, manifest)
            .map_err(|e| e.to_string())
    } else {
        verify_sha512_file(path, expected_size, expected_digest).map_err(|e| e.to_string())?;
        if let Some(win) = windows_manifest {
            morrow_updater_policy::execution::verify_artifact_file(path, &win.manifest)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

fn apply_quarantine_for_artifact(
    path: &Path,
    #[cfg(test)] test_override: Option<&TestUpdaterOverride>,
) -> Result<(), String> {
    #[cfg(test)]
    if let Some(ov) = test_override {
        if let Some(flag) = ov.spctl_ok {
            let mut runner = TestMacRunner {
                spctl_ok: flag,
                xattrs: std::sync::Arc::clone(&ov.xattrs),
            };
            return ensure_or_preserve_quarantine_with_runner(Some(path), path, 0, &mut runner)
                .map(|_| ())
                .map_err(|e| e.to_string());
        }
    }
    #[cfg(target_os = "macos")]
    {
        morrow_updater_policy::execution::ensure_or_preserve_quarantine(Some(path), path)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

pub(crate) fn download_or_reuse_candidate(
    app_runtime: &super::app_runtime::AppRuntime,
    ctx: &BackgroundCheckContext,
    artifact: DiscoveredArtifact,
    wake: &UpdaterWake,
    check_epoch: Option<u64>,
    should_abort: &dyn Fn() -> bool,
    on_progress: &mut dyn FnMut(u64),
) -> Result<RemoteCandidate, String> {
    let DiscoveredArtifact {
        version,
        url,
        expected_size,
        expected_digest,
        filename,
        macos_manifest,
        windows_manifest,
    } = artifact;
    if should_abort() {
        return Err("Update download cancelled.".to_owned());
    }
    if expected_size == 0 || expected_size > ARCHIVE_LIMIT {
        return Err("Update archive size out of bounds.".to_owned());
    }
    let updates_dir = ensure_private_dir(&ctx.profile_dir.join("updates"))?;
    let version_dir = ensure_private_dir(&updates_dir.join(format!("v{version}")))?;
    let artifact_path = version_dir.join(&filename);

    if let Ok(meta) = fs::symlink_metadata(&artifact_path) {
        if is_reparse_or_symlink_meta(&meta) || !meta.is_file() {
            return Err("Cached update archive path is unsafe.".to_owned());
        }
        if verify_downloaded_file_for_update(
            &artifact_path,
            expected_size,
            &expected_digest,
            macos_manifest.as_ref(),
            windows_manifest.as_ref(),
        )
        .is_ok()
        {
            if should_abort() {
                return Err("Update download cancelled.".to_owned());
            }
            if macos_manifest.is_some() {
                #[cfg(test)]
                apply_quarantine_for_artifact(&artifact_path, ctx.test_override.as_ref())?;
                #[cfg(not(test))]
                apply_quarantine_for_artifact(&artifact_path)?;
            }
            if let Some(win) = windows_manifest.as_ref() {
                persist_verified_windows_manifest_files(
                    &version_dir,
                    &win.manifest_bytes,
                    &win.sig_bytes,
                )?;
            }
            let canon_art = fs::canonicalize(&artifact_path)
                .map(strip_windows_verbatim)
                .map_err(|_| "Could not resolve cached update archive.".to_owned())?;
            return Ok(RemoteCandidate {
                version,
                artifact_path: canon_art,
                expected_digest,
                expected_size,
            });
        }
        if should_abort() {
            return Err("Update download cancelled.".to_owned());
        }
        let _ = fs::remove_file(&artifact_path);
    }

    if should_abort() {
        return Err("Update download cancelled.".to_owned());
    }
    let part_path = version_dir.join(format!("{filename}.part"));
    if let Ok(meta) = fs::symlink_metadata(&part_path) {
        if is_reparse_or_symlink_meta(&meta) || !meta.is_file() {
            return Err("Staged update partial file path is unsafe.".to_owned());
        }
        let _ = fs::remove_file(&part_path);
    }

    app_runtime.handle().block_on(async {
        #[cfg(test)]
        let client: Client = if ctx.test_override.is_some() {
            Client::builder()
                .redirect(Policy::none())
                .connect_timeout(FETCH_TIMEOUT)
                .timeout(DOWNLOAD_TIMEOUT)
                .user_agent("MorrowUpdater")
                .build()
                .map_err(|_| "Could not configure download client.".to_owned())?
        } else {
            (**app_runtime.updater_http()).clone()
        };
        #[cfg(not(test))]
        let client: Client = (**app_runtime.updater_http()).clone();

        #[cfg(test)]
        let resp_fut =
            send_get_with_redirects(&client, &url, DOWNLOAD_TIMEOUT, ctx.test_override.as_ref());
        #[cfg(not(test))]
        let resp_fut = send_get_with_redirects(&client, &url, DOWNLOAD_TIMEOUT);

        let mut resp = tokio::select! {
            biased;
            _ = wake.wait_cancelled(check_epoch) => {
                return Err("Update download cancelled.".to_owned());
            }
            res = resp_fut => res?,
        };

        if should_abort() {
            return Err("Update download cancelled.".to_owned());
        }

        if let Some(content_len) = resp.content_length() {
            if content_len != expected_size {
                return Err("Update download Content-Length mismatch.".to_owned());
            }
        }

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        apply_nofollow_to_open_options(&mut opts);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&part_path)
            .map_err(|_| "Could not create staged update file.".to_owned())?;

        let mut total: u64 = 0;
        loop {
            if should_abort() {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return Err("Update download cancelled.".to_owned());
            }
            let next_chunk = tokio::select! {
                biased;
                _ = wake.wait_cancelled(check_epoch) => {
                    drop(file);
                    let _ = fs::remove_file(&part_path);
                    return Err("Update download cancelled.".to_owned());
                }
                chunk = resp.chunk() => chunk,
            };
            match next_chunk {
                Ok(Some(chunk)) => {
                    if should_abort() {
                        drop(file);
                        let _ = fs::remove_file(&part_path);
                        return Err("Update download cancelled.".to_owned());
                    }
                    total = total
                        .checked_add(chunk.len() as u64)
                        .ok_or_else(|| "Update download size overflow.".to_owned())?;
                    if total > expected_size || total > ARCHIVE_LIMIT {
                        drop(file);
                        let _ = fs::remove_file(&part_path);
                        return Err("Update download exceeded expected size.".to_owned());
                    }
                    if file.write_all(&chunk).is_err() {
                        drop(file);
                        let _ = fs::remove_file(&part_path);
                        return Err("Failed writing update download to disk.".to_owned());
                    }
                    let pct = total.saturating_mul(100) / expected_size.max(1);
                    on_progress(pct);
                }
                Ok(None) => break,
                Err(_) => {
                    drop(file);
                    let _ = fs::remove_file(&part_path);
                    return Err("Update download stream interrupted.".to_owned());
                }
            }
        }
        if should_abort() {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err("Update download cancelled.".to_owned());
        }
        if file.sync_all().is_err() {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err("Failed flushing downloaded update.".to_owned());
        }
        drop(file);
        Ok::<(), String>(())
    })?;

    if should_abort() {
        let _ = fs::remove_file(&part_path);
        return Err("Update download cancelled.".to_owned());
    }

    if let Err(err) = verify_downloaded_file_for_update(
        &part_path,
        expected_size,
        &expected_digest,
        macos_manifest.as_ref(),
        windows_manifest.as_ref(),
    ) {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    if should_abort() {
        let _ = fs::remove_file(&part_path);
        return Err("Update download cancelled.".to_owned());
    }

    if fs::rename(&part_path, &artifact_path).is_err() {
        let _ = fs::remove_file(&part_path);
        return Err("Failed committing downloaded update file.".to_owned());
    }

    if macos_manifest.is_some() {
        #[cfg(test)]
        apply_quarantine_for_artifact(&artifact_path, ctx.test_override.as_ref())?;
        #[cfg(not(test))]
        apply_quarantine_for_artifact(&artifact_path)?;
    }
    if let Some(win) = windows_manifest.as_ref() {
        persist_verified_windows_manifest_files(
            &version_dir,
            &win.manifest_bytes,
            &win.sig_bytes,
        )?;
    }

    let canon_art = fs::canonicalize(&artifact_path)
        .map(strip_windows_verbatim)
        .map_err(|_| "Could not resolve downloaded update archive.".to_owned())?;
    Ok(RemoteCandidate {
        version,
        artifact_path: canon_art,
        expected_digest,
        expected_size,
    })
}

fn probe_process_uid_in(dir: &Path) -> Result<u32, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let canon_dir = ensure_private_dir(dir)?;
        let seq = TMP_FILE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let probe = canon_dir.join(format!(".uid-probe.{}.{seq}", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        apply_nofollow_to_open_options(&mut opts);
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let file = opts
            .open(&probe)
            .map_err(|_| "Could not probe effective UID.".to_owned())?;
        let uid = file
            .metadata()
            .map(|m| m.uid())
            .map_err(|_| "Could not read probe metadata.".to_owned());
        drop(file);
        let _ = fs::remove_file(&probe);
        uid
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(0)
    }
}

fn launcher_stat_for_parent(dir: &Path) -> Result<LauncherMetadata, String> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|_| "Could not inspect installation parent directory.".to_owned())?;
    let kind = if is_reparse_or_symlink_meta(&meta) {
        PathKind::Symlink
    } else if meta.is_dir() {
        PathKind::Directory
    } else {
        PathKind::Other
    };
    #[cfg(unix)]
    let (uid, gid, mode) = {
        use std::os::unix::fs::MetadataExt as _;
        (meta.uid(), meta.gid(), meta.mode())
    };
    #[cfg(not(unix))]
    let (uid, gid, mode) = (0u32, 0u32, 0o700u32);
    Ok(LauncherMetadata {
        kind,
        uid,
        gid,
        mode,
    })
}

fn read_macos_acl_text(parent: &Path) -> String {
    #[cfg(all(target_os = "macos", not(test)))]
    if let Some(p_str) = parent.to_str() {
        if let Ok(out) = std::process::Command::new("/bin/ls")
            .args(["-led", p_str])
            .output()
        {
            return String::from_utf8_lossy(&out.stdout).into_owned();
        }
    }
    let _ = parent;
    String::new()
}

pub(crate) fn execute_preflight(plan: &PreflightPlan) -> Result<PathBuf, (String, bool)> {
    let updates_dir = ensure_private_dir(&plan.profile_dir.join("updates")).map_err(|e| (e, false))?;
    match &plan.install_env {
        InstallEnv::PackagedMacApp {
            bundle_path,
            arch,
        } => {
            ensure_clean_path(bundle_path).map_err(|e| (e.to_string(), false))?;
            let canon_target = fs::canonicalize(bundle_path)
                .map(strip_windows_verbatim)
                .map_err(|_| ("Could not resolve installation bundle.".to_owned(), false))?;
            let parent_dir = canon_target
                .parent()
                .ok_or_else(|| ("Installation bundle has no parent directory.".to_owned(), false))?;
            let real_parent = fs::canonicalize(parent_dir)
                .map(strip_windows_verbatim)
                .map_err(|_| ("Could not resolve installation directory.".to_owned(), false))?;
            let uid = probe_process_uid_in(&updates_dir).map_err(|e| (e, false))?;
            let parent_stat = launcher_stat_for_parent(&real_parent).map_err(|e| (e, false))?;
            let parent_str = parent_dir
                .to_str()
                .ok_or_else(|| ("Invalid installation directory path.".to_owned(), false))?;
            let real_parent_str = real_parent
                .to_str()
                .ok_or_else(|| ("Invalid installation directory path.".to_owned(), false))?;
            let acl = read_macos_acl_text(&real_parent);
            if let Err(err) =
                validate_parent(parent_str, real_parent_str, parent_stat, "darwin", uid, &acl)
            {
                let manual = err.code == Some("UPDATE_MANUAL_LOCATION");
                return Err((err.to_string(), manual));
            }

            let staging_dir = real_parent.join(format!(".morrow-update-v{}", plan.candidate.version));
            if let Ok(meta) = fs::symlink_metadata(&staging_dir) {
                if is_reparse_or_symlink_meta(&meta) || !meta.is_dir() {
                    return Err(("Unsafe existing update staging path.".to_owned(), false));
                }
                let _ = fs::remove_dir_all(&staging_dir);
            }
            let canon_staging = ensure_private_dir(&staging_dir).map_err(|e| (e, false))?;

            if !verify_sha256_file_exact(
                &plan.candidate.artifact_path,
                plan.candidate.expected_size,
                &plan.candidate.expected_digest,
            ) {
                return Err(("Downloaded macOS update archive checksum mismatch.".to_owned(), false));
            }

            let extracted_root = canon_staging.join("extracted");
            if let Ok(meta) = fs::symlink_metadata(&extracted_root) {
                if is_reparse_or_symlink_meta(&meta) || !meta.is_dir() {
                    let _ = fs::remove_dir_all(&canon_staging);
                    return Err(("Unsafe existing update extracted directory.".to_owned(), false));
                }
                let _ = fs::remove_dir_all(&extracted_root);
            }
            let extracted_bundle = extract_zip(
                &plan.candidate.artifact_path,
                &extracted_root,
                MACOS_ZIP_BUNDLE_NAME,
            )
            .map_err(|e| {
                let _ = fs::remove_dir_all(&canon_staging);
                (e.to_string(), false)
            })?;
            let candidate_app = canon_staging.join("candidate.app");
            if let Err(err) = fs::rename(&extracted_bundle, &candidate_app) {
                let _ = fs::remove_dir_all(&canon_staging);
                return Err((format!("Failed staging macOS update bundle: {err}"), false));
            }
            let _ = fs::remove_dir(&extracted_root);

            let verify_res: Result<(), (String, bool)> = {
                let map_verify_err = |err: morrow_updater_policy::Error| {
                    let is_manual_trust = err.code == Some("UPDATE_MANUAL_TRUST");
                    if is_manual_trust {
                        (MANUAL_TRUST_MESSAGE.to_owned(), true)
                    } else {
                        (err.to_string(), false)
                    }
                };
                #[cfg(test)]
                if let Some(flag) = plan.test_spctl_ok {
                    let xattrs = plan.test_xattrs.clone().unwrap_or_else(|| {
                        std::sync::Arc::new(Mutex::new(std::collections::HashMap::new()))
                    });
                    let mut runner = TestMacRunner {
                        spctl_ok: flag,
                        xattrs,
                    };
                    verify_and_assess_macos_bundle_with_runner(
                        &candidate_app,
                        &plan.candidate.version,
                        arch,
                        Some(&plan.candidate.artifact_path),
                        now_epoch_ms() / 1000,
                        &mut runner,
                    )
                    .map_err(map_verify_err)
                } else {
                    #[cfg(target_os = "macos")]
                    {
                        verify_and_assess_macos_bundle(
                            &candidate_app,
                            &plan.candidate.version,
                            arch,
                            Some(&plan.candidate.artifact_path),
                        )
                        .map_err(map_verify_err)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        Err((
                            "macOS bundle verification is only available on macOS.".to_owned(),
                            false,
                        ))
                    }
                }
                #[cfg(not(test))]
                {
                    #[cfg(target_os = "macos")]
                    {
                        verify_and_assess_macos_bundle(
                            &candidate_app,
                            &plan.candidate.version,
                            arch,
                            Some(&plan.candidate.artifact_path),
                        )
                        .map_err(map_verify_err)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = (&candidate_app, arch, map_verify_err);
                        Err((
                            "macOS bundle verification is only available on macOS.".to_owned(),
                            false,
                        ))
                    }
                }
            };

            if let Err((msg, is_manual_trust)) = verify_res {
                let _ = fs::remove_dir_all(&canon_staging);
                return Err((msg, is_manual_trust));
            }

            let commit_payload = json!({
                "schemaVersion": 1,
                "pid": std::process::id(),
                "platform": "darwin",
                "version": plan.candidate.version,
                "targetPath": canon_target.to_string_lossy(),
                "stagingDir": canon_staging.to_string_lossy(),
                "artifactPath": plan.candidate.artifact_path.to_string_lossy(),
                "expectedDigest": plan.candidate.expected_digest,
                "expectedSize": plan.candidate.expected_size,
                "createdAtMs": now_epoch_ms(),
            });
            let commit_bytes = serde_json::to_vec_pretty(&commit_payload)
                .map_err(|_| ("Failed encoding pending install commit.".to_owned(), false))?;
            write_private_json_atomic(&updates_dir, PENDING_INSTALL_COMMIT_FILE, &commit_bytes)
                .map_err(|e| (e, false))
        }
        InstallEnv::PackagedWindowsNsis {
            install_dir,
            exe_path,
        } => {
            let uninstaller = install_dir.join("Uninstall.exe");
            let u_meta = fs::symlink_metadata(&uninstaller)
                .map_err(|_| ("Missing Uninstall.exe beside running executable.".to_owned(), false))?;
            if is_reparse_or_symlink_meta(&u_meta) || !u_meta.is_file() {
                return Err(("Invalid Uninstall.exe beside running executable.".to_owned(), false));
            }
            let staging_dir = ensure_private_dir(&updates_dir.join(format!("v{}", plan.candidate.version)))
                .map_err(|e| (e, false))?;
            verify_sha512_file(
                &plan.candidate.artifact_path,
                plan.candidate.expected_size,
                &plan.candidate.expected_digest,
            )
            .map_err(|e| (e.to_string(), false))?;
            let canon_target = fs::canonicalize(exe_path)
                .map(strip_windows_verbatim)
                .unwrap_or_else(|_| exe_path.clone());
            let commit_payload = json!({
                "schemaVersion": 1,
                "pid": std::process::id(),
                "platform": "win32",
                "version": plan.candidate.version,
                "targetPath": canon_target.to_string_lossy(),
                "stagingDir": staging_dir.to_string_lossy(),
                "artifactPath": plan.candidate.artifact_path.to_string_lossy(),
                "expectedDigest": plan.candidate.expected_digest,
                "expectedSize": plan.candidate.expected_size,
                "createdAtMs": now_epoch_ms(),
            });
            let commit_bytes = serde_json::to_vec_pretty(&commit_payload)
                .map_err(|_| ("Failed encoding pending install commit.".to_owned(), false))?;
            write_private_json_atomic(&updates_dir, PENDING_INSTALL_COMMIT_FILE, &commit_bytes)
                .map_err(|e| (e, false))
        }
        InstallEnv::Disabled { .. } | InstallEnv::WindowsPortable => Err((
            "Auto-update is not enabled in this environment.".to_owned(),
            false,
        )),
    }
}

pub(crate) fn run_updater_loop<E: PlatformEffects>(core: super::LiveCore<E>) {
    enum LoopAction {
        Stop,
        RunCheck,
        ContinueWatch,
    }

    let mut next_check_at = Instant::now() + INITIAL_CHECK_DELAY;
    loop {
        let watching_cancel = if core.with_state(|state| state.updater.is_watching_commit_cancel()) {
            core.reconcile_update_gate()
        } else {
            false
        };

        let now = Instant::now();
        let wait_dur = if watching_cancel {
            COMMIT_CANCEL_WATCH_INTERVAL
        } else {
            next_check_at.saturating_duration_since(now)
        };

        let action = {
            let mut guard = match core.updater_wake.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if guard.stop {
                LoopAction::Stop
            } else if guard.manual_check {
                guard.manual_check = false;
                guard.state_changed = false;
                LoopAction::RunCheck
            } else if !watching_cancel && wait_dur.is_zero() {
                guard.state_changed = false;
                LoopAction::RunCheck
            } else if guard.state_changed {
                guard.state_changed = false;
                LoopAction::ContinueWatch
            } else {
                let (mut next_guard, _) = match core.updater_wake.cv.wait_timeout(guard, wait_dur)
                {
                    Ok(res) => res,
                    Err(p) => p.into_inner(),
                };
                if next_guard.stop {
                    LoopAction::Stop
                } else if next_guard.manual_check {
                    next_guard.manual_check = false;
                    next_guard.state_changed = false;
                    LoopAction::RunCheck
                } else if next_guard.state_changed {
                    next_guard.state_changed = false;
                    LoopAction::ContinueWatch
                } else if Instant::now() >= next_check_at {
                    LoopAction::RunCheck
                } else {
                    LoopAction::ContinueWatch
                }
            }
        };

        match action {
            LoopAction::Stop => break,
            LoopAction::ContinueWatch => continue,
            LoopAction::RunCheck => {
                if !core.with_state(|state| state.updater.is_watching_commit_cancel()) {
                    let _ = execute_single_check_cycle(&core);
                }
                next_check_at = Instant::now() + PERIODIC_CHECK_INTERVAL;
            }
        }
    }
}

pub(crate) fn execute_single_check_cycle<E: PlatformEffects>(core: &super::LiveCore<E>) -> bool {
    let check_epoch = core.updater_wake.current_check_epoch();
    let Some((ctx, snap_checking)) =
        core.with_state(|state| state.updater.begin_background_check())
    else {
        return false;
    };
    core.with_session(|session| {
        let _ = session.broadcast("host:updateState", snap_checking);
    });
    core.notify_event_wake();

    let should_abort = || -> bool {
        core.updater_wake.is_cancelled(Some(check_epoch))
            || core.with_state(|state| state.updater.is_quiescent_or_installing())
    };

    let discovered =
        fetch_and_verify_manifest(&core.app_runtime, &ctx, &core.updater_wake, Some(check_epoch));
    if should_abort() {
        core.with_state(|state| state.updater.abort_background_check());
        return false;
    }

    match discovered {
        Err(err_msg) => {
            let Some(snap) =
                core.with_state(|state| state.updater.on_check_error(err_msg, false))
            else {
                return false;
            };
            core.with_session(|session| {
                let _ = session.broadcast("host:updateState", snap);
            });
            core.notify_event_wake();
            false
        }
        Ok(DiscoveredUpdate::UpToDate) => {
            let Some(snap) = core.with_state(|state| state.updater.on_up_to_date()) else {
                return false;
            };
            core.with_session(|session| {
                let _ = session.broadcast("host:updateState", snap);
            });
            core.notify_event_wake();
            true
        }
        Ok(DiscoveredUpdate::Available(artifact)) => {
            let Some(snap_avail) =
                core.with_state(|state| state.updater.on_update_discovered(artifact.version.clone()))
            else {
                return false;
            };
            core.with_session(|session| {
                let _ = session.broadcast("host:updateState", snap_avail);
            });
            core.notify_event_wake();

            let download_res = download_or_reuse_candidate(
                &core.app_runtime,
                &ctx,
                *artifact,
                &core.updater_wake,
                Some(check_epoch),
                &should_abort,
                &mut |pct| {
                    if let Some(snap_prog) =
                        core.with_state(|state| state.updater.on_download_progress(pct))
                    {
                        core.with_session(|session| {
                            let _ = session.broadcast("host:updateState", snap_prog);
                        });
                        core.notify_event_wake();
                    }
                },
            );

            if should_abort() {
                core.with_state(|state| state.updater.abort_background_check());
                return false;
            }

            match download_res {
                Ok(candidate) => {
                    let Some(snap_done) =
                        core.with_state(|state| state.updater.on_download_complete(candidate))
                    else {
                        return false;
                    };
                    core.with_session(|session| {
                        let _ = session.broadcast("host:updateState", snap_done);
                    });
                    core.notify_event_wake();
                    true
                }
                Err(err_msg) => {
                    let manual_req = err_msg == MANUAL_TRUST_MESSAGE;
                    let Some(snap_err) =
                        core.with_state(|state| state.updater.on_check_error(err_msg, manual_req))
                    else {
                        return false;
                    };
                    core.with_session(|session| {
                        let _ = session.broadcast("host:updateState", snap_err);
                    });
                    core.notify_event_wake();
                    false
                }
            }
        }
    }
}
