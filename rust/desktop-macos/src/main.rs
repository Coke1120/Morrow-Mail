#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/compose.rs"]
mod compose;
#[path = "../../desktop-fixture/dev_profile.rs"]
mod dev_profile;
mod live;
#[path = "../../startup-upgrade-fixture/src/run_directory.rs"]
mod run_directory;
mod single_instance;
#[path = "../../desktop-fixture/startup_upgrade.rs"]
mod startup_upgrade;
#[path = "../../desktop-fixture/templates.rs"]
mod templates;
#[path = "../../desktop-fixture/translate.rs"]
mod translate;

use compose::{ComposeWindows, Origin, MAX_COMPOSE_BYTES};
use dev_profile::{LaunchMode, ISOLATED_MAIL_FLAG, WRITER_SNAPSHOT_FLAG};
use live::{LiveProfile, WindowKind};
use morrow_desktop_runtime::{
    live_core::{
        async_ipc::{is_slow_spoke_channel, SpokePool, MAX_SPOKE_WORKERS},
        now_epoch_ms,
    },
    quit::{
        prompt as build_quit_prompt, QuitChoice as RuntimeQuitChoice, QuitPromptHandshake,
        QuitResolution,
    },
    windows::{place, Size},
};
use morrow_ipc_bridge::EventChannel;
use morrow_ipc_dispatcher::{
    dedicated::{
        classify_payload, parse_quit_scheduled_choice, parse_quit_scheduled_shown,
        QuitChoice as DedicatedQuitChoice,
    },
    max_payload_bytes, normalize_error, route,
    session::WindowKey,
    Operation, Owner, Rejection, Window,
};
use morrow_updater_policy::launcher::{
    child_environment, trusted_parent, validate_staging_location,
};
use serde_json::{json, Value};
use single_instance::{acquire_or_handoff, random_hex, AcquireOutcome, SingleInstanceGuard};
use startup_upgrade::acknowledge_batches;
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use templates::Desktop;
use translate::{reply_translate_boot, TranslateOrigin, TranslateWindows};

const STARTUP_UPGRADE: &str = "--startup-upgrade-fixture";
const LIVE_PROFILE: &str = "--live-profile";
const DEFAULT_LIVE_SMOKE: &str = "--default-live-smoke";
const LIVE_SMOKE_FLAG: &str = "--live-smoke";
const APPLY_STAGED_MACOS_UPDATE: &str = "--apply-staged-macos-update";
const CANDIDATE_PID_FILE: &str = "candidate-pid.json";
const UPGRADE_WRITER: &str = "morrow-startup-upgrade-fixture";
const PRECOMMIT: &str = "MORROW_STARTUP_FIXTURE_PRECOMMIT";
const UPDATE_RECEIPT_TIMEOUT: Duration = Duration::from_secs(20);
const OLD_PID_EXIT_TIMEOUT: Duration = Duration::from_secs(60);
const CANDIDATE_TERM_TIMEOUT: Duration = Duration::from_secs(3);
const CANDIDATE_KILL_TIMEOUT: Duration = Duration::from_secs(2);
const INSTANCE_LOCK_RELEASE_TIMEOUT: Duration = Duration::from_secs(3);
const UPDATE_TOOL_TIMEOUT_MS: u64 = 60_000;
const MAX_JOURNAL_BYTES: u64 = 16 * 1024;

#[allow(clippy::large_enum_variant)]
enum Backend {
    Fixture(Desktop),
    Live(Box<LiveProfile>),
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ReaderRequest {
    Versioned { id: u64, body: Value },
    Legacy(Value),
}

impl ReaderRequest {
    fn into_parts(self) -> (u64, Value) {
        match self {
            Self::Versioned { id, body } => (id.max(1), body),
            Self::Legacy(body) => (1, body),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "source", content = "request", rename_all = "camelCase")]
enum HostRequest {
    Main(Value),
    Reader(ReaderRequest),
    AiSetup(Value),
    AiSetupClosed,
    ReaderClosed,
    ReaderClosedId(u64),
    ReaderGenerationClosed(u64),
    Compose {
        id: u64,
        body: Value,
    },
    ComposeClosed(u64),
    Translate {
        id: u64,
        body: Value,
    },
    TranslateClosed(u64),
    ReceiptPdf(Value),
    ReceiptPdfClosed(u64),
    PlaceWindow {
        #[serde(default)]
        kind: Option<WindowKind>,
        width: f64,
        height: f64,
        displays: Value,
    },
    SaveWindowState {
        kind: WindowKind,
        patch: Value,
    },
    #[serde(rename_all = "camelCase")]
    PrepareReceiptPdf {
        account_id: String,
        email_id: String,
        presentation: String,
    },
    #[serde(rename_all = "camelCase")]
    StartReceiptPreview {
        byte_len: usize,
    },
    CancelReceiptPreview,
    OpenUrl {
        url: Option<String>,
    },
    OpenExternalLink {
        url: Option<String>,
    },
    BeforeQuit,
    #[serde(rename_all = "camelCase")]
    QuitPromptTimeout {
        nonce: String,
    },
    ConfirmQuitAnyway,
    CancelPendingUpdate,
    SmokeClipboard,
    SmokeExternalUrls,
    SmokeNotifications,
    SmokeSecretsService,
    #[serde(rename_all = "camelCase")]
    NotificationSupport {
        supported: bool,
    },
    #[serde(rename_all = "camelCase")]
    NotificationDeliveryResult {
        ok: bool,
        #[serde(default)]
        unsupported: bool,
    },
    #[serde(rename_all = "camelCase")]
    NotificationClicked {
        id: String,
    },
}

fn dispatch_subscription(
    window: Window,
    body: &Value,
    backend: &mut BackendRef<'_>,
    key: WindowKey,
) -> Option<Value> {
    let op = body.get("operation").and_then(Value::as_str)?;
    if !matches!(op, "subscribe" | "unsubscribe" | "navigate") {
        return None;
    }
    let body_len = serde_json::to_vec(body).map_or(usize::MAX, |v| v.len());
    if body_len > morrow_ipc_dispatcher::DEFAULT_MAX_PAYLOAD_BYTES {
        return Some(json!({ "error": "Invalid bridge request" }));
    }
    Some(match backend {
        BackendRef::Live(live) => live.reply_for_key(key, body),
        BackendRef::Fixture(_) => match op {
            "subscribe" => {
                let channel = body.get("channel").and_then(Value::as_str).unwrap_or("");
                if EventChannel::try_from(channel)
                    .is_ok_and(|ev| morrow_ipc_dispatcher::subscribe_allowed(window, ev))
                {
                    json!({ "value": { "subscriptionId": 1 } })
                } else {
                    json!({ "error": "Unsupported channel" })
                }
            }
            "unsubscribe" | "navigate" => json!({ "value": true }),
            _ => unreachable!(),
        },
    })
}

fn dispatch(window: Window, body: &Value, handle: impl FnOnce(Owner, &str) -> Value) -> Value {
    let Some(channel) = body["channel"]
        .as_str()
        .filter(|channel| channel.len() <= 180)
    else {
        return json!({ "error": "Unsupported channel" });
    };
    let body_len = serde_json::to_vec(body).map_or(usize::MAX, |v| v.len());
    if body_len > max_payload_bytes(channel) {
        return json!({ "error": "Invalid bridge request" });
    }
    let Ok(operation) = serde_json::from_value::<Operation>(body["operation"].clone()) else {
        return json!({ "error": "Invalid bridge request" });
    };
    let payload = match body.get("payload") {
        None | Some(Value::Null) => classify_payload(channel, None, 0),
        Some(value) => classify_payload(channel, Some(value), 1),
    };
    let payload = match payload {
        Ok(p) => p,
        Err(Rejection::InvalidPayload) => return json!({ "error": "Invalid payload" }),
        Err(Rejection::UnsupportedChannel) => return json!({ "error": "Unsupported channel" }),
    };
    match route(window, operation, channel, payload) {
        Ok(Owner::Event) => json!({ "value": EventChannel::try_from(channel).is_ok() }),
        Ok(owner) => {
            let mut reply = handle(owner, channel);
            if reply["value"]["success"] == false && reply["value"]["error"].is_object() {
                reply["value"] = json!(normalize_error(&reply["value"]["error"]));
            }
            reply
        }
        Err(Rejection::InvalidPayload) => json!({ "error": "Invalid payload" }),
        Err(Rejection::UnsupportedChannel) => json!({ "error": "Unsupported channel" }),
    }
}

#[allow(dead_code)]
fn serve(
    desktop: &mut Desktop,
    input: impl BufRead,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    let mut compose = ComposeWindows::default();
    let mut translate = TranslateWindows::default();
    let mut backend = BackendRef::Fixture(desktop);
    let shared_output: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(output)));
    serve_loop(
        &mut backend,
        &mut compose,
        &mut translate,
        false,
        None,
        input,
        shared_output,
    )
    .map(|_| ())
}

enum BackendRef<'a> {
    Fixture(&'a mut Desktop),
    Live(&'a mut LiveProfile),
}

fn write_reply(
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
    request_id: Option<u64>,
    mut response: Value,
) -> io::Result<()> {
    if let Some(id) = request_id {
        if let Some(obj) = response.as_object_mut() {
            obj.insert("requestId".to_owned(), json!(id));
        }
    }
    let mut guard = output
        .lock()
        .map_err(|_| io::Error::other("Host reply pipe poisoned"))?;
    writeln!(guard, "{response}")?;
    guard.flush()
}

fn spawn_live_slow_if_needed(
    spoke_pool: &SpokePool,
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
    request_id: Option<u64>,
    live: &LiveProfile,
    key: WindowKey,
    body: &Value,
    shell_save_authorized: bool,
) -> Option<Value> {
    if !is_slow_spoke_channel(key.window(), body) {
        return None;
    }
    let live_bg = live.clone();
    let out_bg = Arc::clone(output);
    let body_bg = body.clone();
    if let Err(err) = spoke_pool.spawn_for(key.window(), body, move || {
        let mut reply =
            live_bg.reply_for_key_with_shell_save_auth(key, &body_bg, shell_save_authorized);
        if reply["value"]["success"] == false && reply["value"]["error"].is_object() {
            reply["value"] = json!(normalize_error(&reply["value"]["error"]));
        }
        let _ = write_reply(&out_bg, request_id, reply);
    }) {
        return Some(json!({ "error": err }));
    }
    Some(Value::Null)
}

#[derive(Default)]
struct QuitGuard {
    confirmed: bool,
    handshake: Option<QuitPromptHandshake>,
    pending_update_install: bool,
    pending_update_nonce: Option<String>,
    queue_terminate_after_reply: bool,
}

fn emit_pending_update_resume(
    quit_guard: &mut QuitGuard,
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
) {
    if let Some(nonce) = quit_guard.pending_update_nonce.take() {
        let _ = write_host_action(
            output,
            json!({
                "hostAction": "deliverEvents",
                "windowTarget": "main",
                "windowId": Value::Null,
                "events": [{
                    "channel": "host:updateResume",
                    "payload": { "nonce": nonce },
                }],
            }),
        );
    }
}

fn validate_staged_macos_journal_version(
    journal_version: &str,
    candidate_app_version: &str,
) -> Result<(), String> {
    if morrow_updater_policy::manifest::compare_versions(journal_version, candidate_app_version)
        .map_err(|e| e.to_string())?
        != std::cmp::Ordering::Equal
    {
        return Err("Update journal version does not match staged candidate binary".to_owned());
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct StartupReceiptRecord {
    staging: PathBuf,
    receipt_path: PathBuf,
    nonce: String,
    target: String,
    version: String,
}

fn app_version() -> String {
    serde_json::from_str::<Value>(include_str!("../../../package.json"))
        .ok()
        .and_then(|v| v["version"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "0.0.0".to_owned())
}

fn current_macos_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

fn clean_child_env_map() -> BTreeMap<String, String> {
    env::vars().collect()
}

fn wait_command_output(
    mut child: std::process::Child,
    timeout_ms: u64,
) -> Result<std::process::Output, String> {
    use std::io::Read as _;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.by_ref().take(1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.by_ref().take(1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(std::process::Output {
                    status,
                    stdout: out_handle.join().unwrap_or_default(),
                    stderr: err_handle.join().unwrap_or_default(),
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Verification command timed out".to_owned());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed waiting for verification command: {err}"));
            }
        }
    }
}

fn verify_macos_plist_and_macho(bundle_path: &Path, expected_version: &str) -> Result<(), String> {
    live::ensure_clean_abs_path(bundle_path)?;
    let meta =
        fs::symlink_metadata(bundle_path).map_err(|_| "Missing application bundle".to_owned())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("Application bundle cannot be a symlink".to_owned());
    }
    let plist_path = bundle_path.join("Contents").join("Info.plist");
    let plist_meta =
        fs::symlink_metadata(&plist_path).map_err(|_| "Missing bundle Info.plist".to_owned())?;
    if plist_meta.file_type().is_symlink() || !plist_meta.is_file() {
        return Err("Bundle Info.plist must be a regular file".to_owned());
    }
    let plist_str = plist_path
        .to_str()
        .ok_or_else(|| "Invalid Info.plist path".to_owned())?;
    let env_map = clean_child_env_map();
    let child_env = child_environment(&env_map, false);
    let mut plutil_cmd = Command::new("/usr/bin/plutil");
    plutil_cmd
        .args(["-convert", "json", "-o", "-", plist_str])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for (k, v) in child_env {
        plutil_cmd.env(k, v);
    }
    let plutil_child = plutil_cmd
        .spawn()
        .map_err(|err| format!("Failed invoking plutil: {err}"))?;
    let plutil_out = wait_command_output(plutil_child, UPDATE_TOOL_TIMEOUT_MS)?;
    if !plutil_out.status.success() {
        return Err("Failed reading bundle Info.plist".to_owned());
    }
    let plist: Value = serde_json::from_slice(&plutil_out.stdout)
        .map_err(|_| "Invalid bundle Info.plist".to_owned())?;
    live::validate_plist_json(&plist, expected_version)?;
    let exe_path = bundle_path
        .join("Contents")
        .join("MacOS")
        .join("morrow-desktop-macos");
    live::verify_macho_64_executable(&exe_path, current_macos_arch())?;
    Ok(())
}

fn verify_macos_bundle_codesign(bundle_path: &Path, expected_version: &str) -> Result<(), String> {
    verify_macos_plist_and_macho(bundle_path, expected_version)?;
    let bundle_str = bundle_path
        .to_str()
        .ok_or_else(|| "Invalid bundle UTF-8 path".to_owned())?;
    let env_map = clean_child_env_map();
    let child_env = child_environment(&env_map, false);
    let mut sign_cmd = Command::new("/usr/bin/codesign");
    sign_cmd
        .args(["--verify", "--deep", "--strict", "--verbose=2", bundle_str])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for (k, v) in child_env {
        sign_cmd.env(k, v);
    }
    let sign_child = sign_cmd
        .spawn()
        .map_err(|err| format!("Failed invoking codesign: {err}"))?;
    let sign_out = wait_command_output(sign_child, UPDATE_TOOL_TIMEOUT_MS)?;
    if !sign_out.status.success() {
        return Err("Candidate bundle code signature verification failed".to_owned());
    }
    Ok(())
}

fn launch_macos_app_bundle(
    target_app: &Path,
    extra_args: &[String],
) -> Result<std::process::Child, String> {
    let env_map = clean_child_env_map();
    let child_env = child_environment(&env_map, false);
    let mut open_cmd = Command::new("/usr/bin/open");
    open_cmd
        .arg("-n")
        .arg(target_app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear();
    for (k, v) in child_env {
        open_cmd.env(k, v);
    }
    if !extra_args.is_empty() {
        open_cmd.arg("--args").args(extra_args);
    }
    open_cmd
        .spawn()
        .map_err(|err| format!("Failed launching macOS bundle: {err}"))
}

fn validate_macos_parent_dir(parent: &Path) -> Result<u32, String> {
    live::ensure_clean_abs_path(parent)?;
    let lstat = fs::symlink_metadata(parent).map_err(|_| "Invalid install parent".to_owned())?;
    if lstat.file_type().is_symlink() || !lstat.is_dir() {
        return Err("Installation parent cannot be a symlink".to_owned());
    }
    let canon = fs::canonicalize(parent).map_err(|_| "Invalid install parent".to_owned())?;
    if canon != parent {
        return Err("Installation parent traverses a symlink".to_owned());
    }
    let uid = live::current_uid();
    let meta = morrow_updater_policy::launcher::Metadata {
        kind: morrow_updater_policy::launcher::PathKind::Directory,
        uid: lstat.uid(),
        gid: lstat.gid(),
        mode: lstat.mode(),
    };
    let parent_str = parent
        .to_str()
        .ok_or_else(|| "Invalid parent UTF-8 path".to_owned())?;
    if !trusted_parent(parent_str, meta, "darwin", uid) {
        return Err("Installation folder is shared with untrusted writers".to_owned());
    }
    Ok(uid)
}

fn write_update_journal_with_profile(
    staging_dir: &Path,
    state: &str,
    version: &str,
    target: &Path,
    sha256: &str,
    size: u64,
    reason: Option<&str>,
    profile_dir: Option<&Path>,
) -> Result<(), String> {
    let mut payload = json!({
        "state": state,
        "version": version,
        "target": target.to_string_lossy(),
        "sha256": sha256,
        "size": size,
        "bytesWritten": size,
        "reason": reason,
        "pid": std::process::id(),
    });
    if let Some(dir) = profile_dir {
        payload["profileDir"] = json!(dir.to_string_lossy());
    }
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    live::write_private_atomic_file(&staging_dir.join("journal.json"), &bytes)
}

fn write_candidate_launch_claim(
    receipt: &StartupReceiptRecord,
    profile_dir: Option<&Path>,
) -> Result<(), String> {
    let uid = live::current_uid();
    live::verify_private_staging_dir(&receipt.staging, uid)?;
    let mut payload = json!({
        "schemaVersion": 1,
        "nonce": receipt.nonce,
        "target": receipt.target,
        "version": receipt.version,
        "pid": std::process::id(),
        "writtenAtMs": now_epoch_ms(),
    });
    if let Some(dir) = profile_dir {
        payload["profileDir"] = json!(dir.to_string_lossy());
    }
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    live::write_private_atomic_file(&receipt.staging.join(CANDIDATE_PID_FILE), &bytes)
}

fn write_startup_receipt(receipt: &StartupReceiptRecord) -> Result<(), String> {
    let uid = live::current_uid();
    live::verify_private_staging_dir(&receipt.staging, uid)?;
    let payload = json!({
        "schemaVersion": 1,
        "nonce": receipt.nonce,
        "target": receipt.target,
        "version": receipt.version,
        "pid": std::process::id(),
        "writtenAtMs": now_epoch_ms(),
    });
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    live::write_private_atomic_file(&receipt.receipt_path, &bytes)
}

fn dir_dev_ino(path: &Path) -> Result<(u64, u64), String> {
    let meta = fs::symlink_metadata(path).map_err(|_| "Missing update path".to_owned())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("Update path changed or became symlink".to_owned());
    }
    Ok((meta.dev(), meta.ino()))
}

fn assert_dir_dev_ino(path: &Path, expected: (u64, u64)) -> Result<(), String> {
    if dir_dev_ino(path)? != expected {
        return Err("Update path identity changed".to_owned());
    }
    Ok(())
}

fn assert_path_absent(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(format!("Unexpected path exists at {}", path.display())),
    }
}

fn pid_is_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid_handle) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid_handle),
        Err(rustix::io::Errno::SRCH)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateKillPlan {
    pids: Vec<u32>,
    profile_dir: Option<PathBuf>,
}

trait CandidateProcessOps {
    fn is_alive(&self, pid: u32) -> bool;
    fn send_signal(&self, pid: u32, signal: rustix::process::Signal) -> Result<bool, String>;
}

struct SystemProcessOps;

impl CandidateProcessOps for SystemProcessOps {
    fn is_alive(&self, pid: u32) -> bool {
        pid_is_alive(pid)
    }

    fn send_signal(&self, pid: u32, signal: rustix::process::Signal) -> Result<bool, String> {
        send_process_signal(pid, signal)
    }
}

fn send_process_signal(pid: u32, signal: rustix::process::Signal) -> Result<bool, String> {
    let Some(raw) = i32::try_from(pid).ok().filter(|&p| p > 1) else {
        return Ok(false);
    };
    let Some(pid_handle) = rustix::process::Pid::from_raw(raw) else {
        return Ok(false);
    };
    match rustix::process::kill_process(pid_handle, signal) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(err) => Err(format!("Failed signaling process {pid}: {err}")),
    }
}

fn terminate_pids_with_ops(
    pids: &[u32],
    term_timeout: Duration,
    kill_timeout: Duration,
    ops: &dyn CandidateProcessOps,
) -> Result<(), String> {
    let self_pid = std::process::id();
    let mut remaining: Vec<u32> = Vec::new();
    for &pid in pids {
        if pid > 1 && pid != self_pid && !remaining.contains(&pid) && ops.is_alive(pid) {
            remaining.push(pid);
        }
    }
    if remaining.is_empty() {
        return Ok(());
    }
    for &pid in &remaining {
        let _ = ops.send_signal(pid, rustix::process::Signal::TERM)?;
    }
    let term_deadline = Instant::now() + term_timeout;
    loop {
        remaining.retain(|&pid| ops.is_alive(pid));
        if remaining.is_empty() {
            return Ok(());
        }
        if Instant::now() >= term_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for &pid in &remaining {
        let _ = ops.send_signal(pid, rustix::process::Signal::KILL)?;
    }
    let kill_deadline = Instant::now() + kill_timeout;
    loop {
        remaining.retain(|&pid| ops.is_alive(pid));
        if remaining.is_empty() {
            return Ok(());
        }
        if Instant::now() >= kill_deadline {
            return Err("Unhealthy candidate process refused termination".to_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn parse_clean_profile_dir_value(raw: &Value) -> Option<PathBuf> {
    let text = raw.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let path = PathBuf::from(text);
    live::ensure_clean_abs_path(&path).ok()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return None;
    }
    fs::canonicalize(&path).ok()
}

#[allow(clippy::too_many_arguments)]
fn collect_unhealthy_candidate_pids_and_profile(
    staging_dir: &Path,
    uid: u32,
    expected_nonce: &str,
    expected_version: &str,
    canon_target_str: &str,
    old_pid: u32,
    launch_started_ms: u64,
    journal_profile_dir: Option<&Path>,
    fallback_default_profile: Option<&Path>,
) -> CandidateKillPlan {
    let self_pid = std::process::id();
    let mut pids: Vec<u32> = Vec::new();
    let mut resolved_profile: Option<PathBuf> = None;

    for filename in [CANDIDATE_PID_FILE, "receipt.json"] {
        if let Ok(record) =
            live::read_private_json_nofollow(&staging_dir.join(filename), uid, MAX_JOURNAL_BYTES)
        {
            let written_at_ok = record["writtenAtMs"].as_u64().is_some_and(|ts| {
                ts >= launch_started_ms.saturating_sub(2_000)
                    && ts <= now_epoch_ms().saturating_add(5_000)
            });
            let matches_launch = record["schemaVersion"].as_u64() == Some(1)
                && record["nonce"].as_str() == Some(expected_nonce)
                && record["version"].as_str() == Some(expected_version)
                && record["target"].as_str() == Some(canon_target_str)
                && written_at_ok;
            if !matches_launch {
                continue;
            }
            if let Some(pid) = record["pid"]
                .as_u64()
                .and_then(|p| u32::try_from(p).ok())
                .filter(|&p| p > 1 && p != old_pid && p != self_pid)
            {
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
            if resolved_profile.is_none() {
                resolved_profile = parse_clean_profile_dir_value(&record["profileDir"]);
            }
        }
    }

    if resolved_profile.is_none() {
        resolved_profile = journal_profile_dir.map(Path::to_path_buf);
    }
    if resolved_profile.is_none() {
        resolved_profile = fallback_default_profile.map(Path::to_path_buf);
    }

    if let Some(ref dir) = resolved_profile {
        if dir.is_dir() && single_instance::is_instance_lock_free(dir).ok() == Some(false) {
            if let Some(handoff_pid) = single_instance::read_handoff_pid(dir)
                .ok()
                .flatten()
                .filter(|&p| p > 1 && p != old_pid && p != self_pid)
            {
                if !pids.contains(&handoff_pid) {
                    pids.push(handoff_pid);
                }
            }
        }
    }

    CandidateKillPlan {
        pids,
        profile_dir: resolved_profile,
    }
}

#[allow(clippy::too_many_arguments)]
fn cleanup_unhealthy_candidate_and_wait_lock_with_ops(
    staging_dir: &Path,
    uid: u32,
    expected_nonce: &str,
    expected_version: &str,
    canon_target_str: &str,
    old_pid: u32,
    launch_started_ms: u64,
    journal_profile_dir: Option<&Path>,
    fallback_default_profile: Option<&Path>,
    term_timeout: Duration,
    kill_timeout: Duration,
    lock_timeout: Duration,
    ops: &dyn CandidateProcessOps,
) -> Result<(), String> {
    let plan = collect_unhealthy_candidate_pids_and_profile(
        staging_dir,
        uid,
        expected_nonce,
        expected_version,
        canon_target_str,
        old_pid,
        launch_started_ms,
        journal_profile_dir,
        fallback_default_profile,
    );
    terminate_pids_with_ops(&plan.pids, term_timeout, kill_timeout, ops)?;
    if let Some(ref profile_dir) = plan.profile_dir {
        if profile_dir.is_dir() {
            let released =
                single_instance::wait_for_instance_lock_released(profile_dir, lock_timeout)
                    .map_err(|err| format!("Failed checking instance lock release: {err}"))?;
            if !released {
                return Err(
                    "Single-instance lock remained held after unhealthy candidate termination"
                        .to_owned(),
                );
            }
            let _ = single_instance::remove_stale_handoff_if_lock_free(profile_dir);
        }
    }
    let _ = fs::remove_file(staging_dir.join(CANDIDATE_PID_FILE));
    Ok(())
}

fn maybe_spawn_macos_update_helper(profile_dir: &Path, executable: &Path) -> Result<(), String> {
    let Some((app_bundle, _parent)) = live::app_bundle_and_parent_from_exe(executable) else {
        return Ok(());
    };
    let Some(commit) = live::take_and_validate_macos_install_commit(
        profile_dir,
        &app_bundle,
        &app_version(),
        std::process::id(),
        now_epoch_ms(),
    )?
    else {
        return Ok(());
    };
    let parent = commit
        .target_path
        .parent()
        .ok_or_else(|| "Missing target bundle parent".to_owned())?;
    validate_macos_parent_dir(parent)?;
    let candidate_app = commit.staging_dir.join("candidate.app");
    verify_macos_bundle_codesign(&candidate_app, &commit.version)?;
    write_update_journal_with_profile(
        &commit.staging_dir,
        "staged",
        &commit.version,
        &commit.target_path,
        &commit.expected_digest,
        commit.expected_size,
        None,
        Some(profile_dir),
    )?;
    let update_helper = candidate_app
        .join("Contents")
        .join("MacOS")
        .join("morrow-desktop-macos");
    let helper_meta = fs::symlink_metadata(&update_helper)
        .map_err(|_| "Missing staged update helper".to_owned())?;
    if helper_meta.file_type().is_symlink() || !helper_meta.is_file() {
        return Err("Staged update helper is not a regular file".to_owned());
    }
    let env_map = clean_child_env_map();
    let child_env = child_environment(&env_map, false);
    let mut cmd = Command::new(update_helper);
    cmd.arg(APPLY_STAGED_MACOS_UPDATE)
        .arg(&commit.staging_dir)
        .arg(std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear();
    for (k, v) in child_env {
        cmd.env(k, v);
    }
    cmd.spawn()
        .map_err(|err| format!("Failed spawning staged macOS update helper: {err}"))?;
    Ok(())
}

fn apply_staged_macos_update(
    staging_dir_raw: &Path,
    old_pid: u32,
    executable: &Path,
) -> Result<(), String> {
    if old_pid <= 1 || old_pid == std::process::id() {
        return Err("Invalid parent PID for macOS update helper".to_owned());
    }
    live::ensure_clean_abs_path(staging_dir_raw)?;
    let staging_meta = fs::symlink_metadata(staging_dir_raw)
        .map_err(|_| "Missing update staging directory".to_owned())?;
    if staging_meta.file_type().is_symlink() || !staging_meta.is_dir() {
        return Err("Update staging directory cannot be a symlink".to_owned());
    }
    let staging_dir =
        fs::canonicalize(staging_dir_raw).map_err(|_| "Invalid staging directory".to_owned())?;
    let uid = live::current_uid();
    live::verify_private_staging_dir(&staging_dir, uid)?;

    let expected_self = staging_dir
        .join("candidate.app")
        .join("Contents")
        .join("MacOS")
        .join("morrow-desktop-macos");
    if fs::canonicalize(executable).ok().as_deref() != Some(expected_self.as_path()) {
        return Err("Update helper must run from staged candidate.app".to_owned());
    }

    let journal = live::read_private_json_nofollow(
        &staging_dir.join("journal.json"),
        uid,
        MAX_JOURNAL_BYTES,
    )?;
    if journal["state"].as_str() != Some("staged") {
        return Err("Update journal is not in staged state".to_owned());
    }
    let version = journal["version"]
        .as_str()
        .ok_or_else(|| "Missing version in update journal".to_owned())?
        .to_owned();
    validate_staged_macos_journal_version(&version, &app_version())?;
    let target_str = journal["target"]
        .as_str()
        .ok_or_else(|| "Missing target in update journal".to_owned())?;
    let target_raw = PathBuf::from(target_str);
    live::ensure_clean_abs_path(&target_raw)?;
    let target_meta =
        fs::symlink_metadata(&target_raw).map_err(|_| "Missing target application".to_owned())?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err("Target application cannot be a symlink".to_owned());
    }
    let target_app =
        fs::canonicalize(&target_raw).map_err(|_| "Invalid target application".to_owned())?;
    let canon_target_str = target_app
        .to_str()
        .ok_or_else(|| "Invalid target UTF-8 path".to_owned())?
        .to_owned();
    let canon_staging_str = staging_dir
        .to_str()
        .ok_or_else(|| "Invalid staging UTF-8 path".to_owned())?;
    validate_staging_location(canon_staging_str, &canon_target_str).map_err(|e| e.to_string())?;
    let parent = target_app
        .parent()
        .ok_or_else(|| "Missing target parent directory".to_owned())?;
    validate_macos_parent_dir(parent)?;

    let journal_profile_dir = parse_clean_profile_dir_value(&journal["profileDir"]);
    let sha256 = journal["sha256"].as_str().unwrap_or_default().to_owned();
    let size = journal["size"].as_u64().unwrap_or(0);
    let candidate_app = staging_dir.join("candidate.app");
    let previous_app = staging_dir.join("previous.app");
    let failed_candidate = staging_dir.join("failed-candidate.app");
    let receipt_path = staging_dir.join("receipt.json");
    let candidate_pid_path = staging_dir.join(CANDIDATE_PID_FILE);
    assert_path_absent(&previous_app)?;
    assert_path_absent(&failed_candidate)?;
    assert_path_absent(&receipt_path)?;
    assert_path_absent(&candidate_pid_path)?;
    verify_macos_bundle_codesign(&candidate_app, &version)?;

    let exit_deadline = Instant::now() + OLD_PID_EXIT_TIMEOUT;
    while pid_is_alive(old_pid) {
        if Instant::now() >= exit_deadline {
            let _ = write_update_journal_with_profile(
                &staging_dir,
                "failed",
                &version,
                &target_app,
                &sha256,
                size,
                Some("old-process-did-not-exit"),
                journal_profile_dir.as_deref(),
            );
            return Err("Timed out waiting for Morrow Mail to exit".to_owned());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let parent_id = dir_dev_ino(parent)?;
    let staging_id = dir_dev_ino(&staging_dir)?;
    let original_id = dir_dev_ino(&target_app)?;
    let candidate_id = dir_dev_ino(&candidate_app)?;

    write_update_journal_with_profile(
        &staging_dir,
        "swapping",
        &version,
        &target_app,
        &sha256,
        size,
        None,
        journal_profile_dir.as_deref(),
    )?;

    if fs::rename(&target_app, &previous_app).is_err() {
        let _ = write_update_journal_with_profile(
            &staging_dir,
            "failed",
            &version,
            &target_app,
            &sha256,
            size,
            Some("rename-target-to-backup-failed"),
            journal_profile_dir.as_deref(),
        );
        return Err("Failed moving current application to backup".to_owned());
    }

    let swap_in = (|| -> Result<(), String> {
        assert_dir_dev_ino(parent, parent_id)?;
        assert_dir_dev_ino(&staging_dir, staging_id)?;
        assert_dir_dev_ino(&previous_app, original_id)?;
        assert_dir_dev_ino(&candidate_app, candidate_id)?;
        assert_path_absent(&target_app)?;
        fs::rename(&candidate_app, &target_app)
            .map_err(|_| "Failed moving candidate to target".to_owned())
    })();
    if let Err(err) = swap_in {
        let _ = assert_dir_dev_ino(&previous_app, original_id)
            .and_then(|()| assert_path_absent(&target_app))
            .and_then(|()| fs::rename(&previous_app, &target_app).map_err(|e| e.to_string()));
        let _ = write_update_journal_with_profile(
            &staging_dir,
            "rolled-back",
            &version,
            &target_app,
            &sha256,
            size,
            Some("pre-launch-swap-error"),
            journal_profile_dir.as_deref(),
        );
        if let Ok(relaunch) = launch_macos_app_bundle(&target_app, &[]) {
            let _ = wait_command_output(relaunch, 5_000);
        }
        return Err(err);
    }

    write_update_journal_with_profile(
        &staging_dir,
        "launched",
        &version,
        &target_app,
        &sha256,
        size,
        None,
        journal_profile_dir.as_deref(),
    )?;

    let launch_started_ms = now_epoch_ms();
    let nonce = random_hex(32).map_err(|e| format!("Failed generating startup nonce: {e}"))?;
    let receipt_arg = format!("--morrow-update-receipt={}", receipt_path.display());
    let nonce_arg = format!("--morrow-update-nonce={nonce}");
    let mut launch_healthy = false;

    if let Ok(mut open_child) = launch_macos_app_bundle(&target_app, &[receipt_arg, nonce_arg]) {
        let deadline = Instant::now() + UPDATE_RECEIPT_TIMEOUT;
        let mut open_reaped = false;
        while Instant::now() < deadline {
            if !open_reaped {
                match open_child.try_wait() {
                    Ok(Some(status)) => {
                        open_reaped = true;
                        if !status.success() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
            if let Ok(receipt) =
                live::read_private_json_nofollow(&receipt_path, uid, MAX_JOURNAL_BYTES)
            {
                let receipt_pid = receipt["pid"]
                    .as_u64()
                    .and_then(|p| u32::try_from(p).ok())
                    .filter(|&p| p > 1 && p != std::process::id());
                let valid = receipt["schemaVersion"].as_u64() == Some(1)
                    && receipt["nonce"].as_str() == Some(nonce.as_str())
                    && receipt["version"].as_str() == Some(version.as_str())
                    && receipt["target"].as_str() == Some(canon_target_str.as_str())
                    && receipt_pid.is_some();
                if valid {
                    std::thread::sleep(Duration::from_millis(150));
                    if receipt_pid.is_some_and(pid_is_alive) {
                        launch_healthy = true;
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !open_reaped {
            if !launch_healthy {
                let _ = open_child.kill();
            }
            let _ = open_child.wait();
        }
    }

    if launch_healthy {
        let _ = fs::remove_file(&candidate_pid_path);
        write_update_journal_with_profile(
            &staging_dir,
            "installed",
            &version,
            &target_app,
            &sha256,
            size,
            None,
            journal_profile_dir.as_deref(),
        )?;
        return Ok(());
    }

    let fallback_default_profile = live::resolve_default_profile_dir().ok();
    if let Err(err) = cleanup_unhealthy_candidate_and_wait_lock_with_ops(
        &staging_dir,
        uid,
        &nonce,
        &version,
        &canon_target_str,
        old_pid,
        launch_started_ms,
        journal_profile_dir.as_deref(),
        fallback_default_profile.as_deref(),
        CANDIDATE_TERM_TIMEOUT,
        CANDIDATE_KILL_TIMEOUT,
        INSTANCE_LOCK_RELEASE_TIMEOUT,
        &SystemProcessOps,
    ) {
        let _ = write_update_journal_with_profile(
            &staging_dir,
            "recovery-required",
            &version,
            &target_app,
            &sha256,
            size,
            Some("candidate-termination-failed"),
            journal_profile_dir.as_deref(),
        );
        return Err(format!("UPDATE_RECOVERY_REQUIRED: {err}"));
    }

    assert_dir_dev_ino(parent, parent_id)?;
    assert_dir_dev_ino(&staging_dir, staging_id)?;
    assert_dir_dev_ino(&previous_app, original_id)?;
    assert_dir_dev_ino(&target_app, candidate_id)?;
    assert_path_absent(&failed_candidate)?;

    fs::rename(&target_app, &failed_candidate)
        .map_err(|_| "UPDATE_RECOVERY_REQUIRED: failed moving unhealthy candidate".to_owned())?;
    assert_path_absent(&target_app)?;
    fs::rename(&previous_app, &target_app)
        .map_err(|_| "UPDATE_RECOVERY_REQUIRED: failed restoring backup application".to_owned())?;
    write_update_journal_with_profile(
        &staging_dir,
        "rolled-back",
        &version,
        &target_app,
        &sha256,
        size,
        Some("UPDATE_MANUAL_TRUST"),
        journal_profile_dir.as_deref(),
    )?;
    if let Ok(relaunch) = launch_macos_app_bundle(&target_app, &[]) {
        let _ = wait_command_output(relaunch, 5_000);
    }
    Ok(())
}

fn write_host_action(output: &Arc<Mutex<Box<dyn Write + Send>>>, frame: Value) -> io::Result<()> {
    let mut guard = output
        .lock()
        .map_err(|_| io::Error::other("Host reply pipe poisoned"))?;
    writeln!(guard, "{frame}")?;
    guard.flush()
}

fn handle_quit_prompt_timeout(
    quit_guard: &mut QuitGuard,
    nonce: &str,
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
) -> Value {
    if quit_guard
        .handshake
        .as_mut()
        .is_some_and(|hs| hs.nonce() == nonce && hs.on_timeout().is_some())
    {
        quit_guard.handshake = None;
        emit_pending_update_resume(quit_guard, output);
    }
    json!({ "value": true })
}

fn handle_cancel_pending_update(
    backend: &BackendRef<'_>,
    quit_guard: &mut QuitGuard,
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
) -> Value {
    quit_guard.pending_update_install = false;
    if let BackendRef::Live(live) = backend {
        live::clear_pending_install_commit(live.directory());
    }
    emit_pending_update_resume(quit_guard, output);
    json!({ "value": true })
}

fn handle_before_quit(backend: &mut BackendRef<'_>, quit_guard: &mut QuitGuard) -> Value {
    if quit_guard.confirmed {
        return json!({ "value": { "allowQuit": true } });
    }
    let BackendRef::Live(live) = backend else {
        return json!({ "value": { "allowQuit": true } });
    };
    if quit_guard.handshake.is_some() {
        return json!({ "value": { "allowQuit": false, "alreadyPending": true } });
    }
    let list_reply = live.reply_for_key(
        WindowKey::Main,
        &json!({
            "operation": "invoke",
            "channel": "mail:listScheduled",
            "payload": {}
        }),
    );
    let filtered_rows;
    let prompt_input = if list_reply["value"]["success"] == true {
        if let Some(items) = list_reply["value"]["data"].as_array() {
            let active: Vec<Value> = items
                .iter()
                .filter(|row| matches!(row["status"].as_str(), Some("pending" | "sending")))
                .cloned()
                .collect();
            filtered_rows = Value::Array(active);
            Some(&filtered_rows)
        } else {
            None
        }
    } else {
        None
    };
    let Some(prompt) = build_quit_prompt(prompt_input) else {
        return json!({ "value": { "allowQuit": true } });
    };
    let Ok(nonce) = single_instance::random_hex(16) else {
        return json!({ "error": "Unable to generate quit prompt nonce" });
    };
    let Ok(handshake) = QuitPromptHandshake::start(nonce.clone()) else {
        return json!({ "error": "Unable to start quit prompt handshake" });
    };
    let mut prompt_val = match serde_json::to_value(&prompt) {
        Ok(val) => val,
        Err(_) => return json!({ "error": "Unable to serialize quit prompt" }),
    };
    if let Some(obj) = prompt_val.as_object_mut() {
        obj.insert("nonce".to_owned(), json!(nonce));
        if obj.get("uncertain").and_then(Value::as_bool) == Some(true) {
            obj.entry("title".to_owned())
                .or_insert_with(|| json!("Quit Morrow Mail?"));
            obj.entry("body".to_owned()).or_insert_with(|| {
                json!("Scheduled messages could not be checked right now. Any pending scheduled messages will not send while Morrow Mail is closed.")
            });
        }
    }
    quit_guard.handshake = Some(handshake);
    let mut value = json!({
        "allowQuit": false,
        "prompt": prompt_val,
    });
    if let Some(update_nonce) = quit_guard.pending_update_nonce.take() {
        value["updateResume"] = json!({ "nonce": update_nonce });
    }
    json!({ "value": value })
}

struct DispatchCtx<'a, 'b> {
    backend: &'a mut BackendRef<'b>,
    compose: &'a mut ComposeWindows,
    translate: &'a mut TranslateWindows,
    quit_guard: &'a mut QuitGuard,
    pending_startup_receipt: &'a mut Option<StartupReceiptRecord>,
    spoke_pool: &'a SpokePool,
    output: &'a Arc<Mutex<Box<dyn Write + Send>>>,
    smoke: bool,
    shell_save_authorized: bool,
}

fn try_dispatch_window(
    window: Window,
    key: WindowKey,
    body: &Value,
    request_id: Option<u64>,
    ctx: &mut DispatchCtx<'_, '_>,
) -> Option<Value> {
    if let Some(sub_reply) = dispatch_subscription(window, body, ctx.backend, key) {
        return Some(sub_reply);
    }
    let mut deferred = false;
    let reply = dispatch(window, body, |owner, channel| {
        if window == Window::Main && owner == Owner::Main {
            if channel == "app:quitScheduledShown" {
                if let Ok(nonce) =
                    parse_quit_scheduled_shown(body.get("payload").unwrap_or(&Value::Null))
                {
                    if let Some(hs) = ctx.quit_guard.handshake.as_mut() {
                        let _ = hs.on_shown(&nonce);
                    }
                }
                return json!({ "value": Value::Null });
            }
            if channel == "app:quitScheduledChoice" {
                if let Ok((nonce, choice)) =
                    parse_quit_scheduled_choice(body.get("payload").unwrap_or(&Value::Null))
                {
                    let rt_choice = match choice {
                        DedicatedQuitChoice::Quit => RuntimeQuitChoice::Quit,
                        DedicatedQuitChoice::Stay => RuntimeQuitChoice::Stay,
                        DedicatedQuitChoice::View => RuntimeQuitChoice::View,
                    };
                    if let Some(hs) = ctx.quit_guard.handshake.as_mut() {
                        if let Some(res) = hs.on_choice(&nonce, rt_choice) {
                            ctx.quit_guard.handshake = None;
                            if res == QuitResolution::Quit {
                                ctx.quit_guard.confirmed = true;
                                let _ = write_host_action(
                                    ctx.output,
                                    json!({ "hostAction": "terminateNow" }),
                                );
                            } else {
                                ctx.quit_guard.pending_update_install = false;
                                if let BackendRef::Live(live) = &*ctx.backend {
                                    live::clear_pending_install_commit(live.directory());
                                }
                                emit_pending_update_resume(ctx.quit_guard, ctx.output);
                            }
                        }
                    }
                }
                return json!({ "value": Value::Null });
            }
        }
        let allow_main_draft_epoch = !ctx.smoke && matches!(ctx.backend, BackendRef::Live(_));
        let local = match (window, owner) {
            (Window::Main, Owner::Translate) => {
                ctx.translate.reply(TranslateOrigin::Producer, body)
            }
            (Window::Main, Owner::Compose) => ctx.compose.reply_with_live_draft_authority(
                Origin::Main,
                body,
                allow_main_draft_epoch,
            ),
            (Window::Reader, Owner::Translate) => {
                ctx.translate.reply(TranslateOrigin::Producer, body)
            }
            (Window::Reader, Owner::Compose) => {
                ctx.compose
                    .reply_with_live_draft_authority(Origin::Reader, body, false)
            }
            (Window::Compose, Owner::Compose) => {
                if let WindowKey::Compose(id) = key {
                    ctx.compose.reply(Origin::Compose(id), body)
                } else {
                    None
                }
            }
            (Window::Compose, Owner::Translate) => {
                ctx.translate.reply(TranslateOrigin::Other, body)
            }
            (Window::Translate, Owner::Translate) => {
                if let WindowKey::Translate(id) = key {
                    ctx.translate.reply(TranslateOrigin::Translate(id), body)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(reply) = local {
            return reply;
        }
        match ctx.backend {
            BackendRef::Fixture(desktop) => match window {
                Window::Main => desktop.reply(&body.to_string()),
                Window::Reader => desktop.reply_reader(&body.to_string()),
                Window::AiSetup => json!({ "error": "Unsupported in fixture mode" }),
                Window::Compose => desktop.reply_compose(&body.to_string()),
                Window::Translate => reply_translate_boot(desktop, body),
                Window::ReceiptPdf => json!({ "error": "Unsupported channel" }),
            },
            BackendRef::Live(live) => {
                if let Some(status) = spawn_live_slow_if_needed(
                    ctx.spoke_pool,
                    ctx.output,
                    request_id,
                    live,
                    key,
                    body,
                    ctx.shell_save_authorized,
                ) {
                    if status.is_null() {
                        deferred = true;
                    }
                    return status;
                }
                let mut reply = live.reply_for_key_with_shell_save_auth(
                    key,
                    body,
                    ctx.shell_save_authorized,
                );
                if window == Window::Main && channel == "host:updateStartupReady" {
                    if let Some(receipt) = ctx.pending_startup_receipt.take() {
                        if let Err(err) = write_startup_receipt(&receipt) {
                            eprintln!("Failed writing update startup receipt: {err}");
                        }
                    }
                }
                if window == Window::Main && channel == "host:updatePrepared" {
                    let trigger_quit = reply
                        .as_object_mut()
                        .and_then(|obj| obj.remove("updateQuitAndInstall"))
                        .and_then(|v| v.as_bool())
                        == Some(true);
                    if !ctx.smoke && !live.is_sandboxed_effects() && trigger_quit {
                        ctx.quit_guard.pending_update_install = true;
                        ctx.quit_guard.pending_update_nonce = body
                            .get("payload")
                            .and_then(|p| p.get("nonce"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        ctx.quit_guard.queue_terminate_after_reply = true;
                    }
                }
                reply
            }
        }
    });
    if deferred {
        None
    } else {
        Some(reply)
    }
}

fn serve_loop(
    backend: &mut BackendRef<'_>,
    compose: &mut ComposeWindows,
    translate: &mut TranslateWindows,
    smoke: bool,
    mut pending_startup_receipt: Option<StartupReceiptRecord>,
    input: impl BufRead,
    output: Arc<Mutex<Box<dyn Write + Send>>>,
) -> io::Result<bool> {
    let mut spoke_pool = SpokePool::new(MAX_SPOKE_WORKERS);
    let mut quit_guard = QuitGuard::default();
    for request in input.lines() {
        let request = request?;
        let raw_value = serde_json::from_str::<Value>(&request).ok();
        let request_id = raw_value
            .as_ref()
            .and_then(|val| val.get("requestId"))
            .and_then(Value::as_u64);
        let shell_save_authorized = raw_value
            .as_ref()
            .and_then(|val| val.get("shellSaveAuthorized"))
            .and_then(Value::as_bool)
            == Some(true);
        let parsed = raw_value.and_then(|val| serde_json::from_value::<HostRequest>(val).ok());
        let response = match parsed {
            Some(HostRequest::Main(body)) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    pending_startup_receipt: &mut pending_startup_receipt,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                    shell_save_authorized,
                };
                let Some(reply) =
                    try_dispatch_window(Window::Main, WindowKey::Main, &body, request_id, &mut ctx)
                else {
                    continue;
                };
                reply
            }
            Some(HostRequest::Reader(reader_req)) if request.len() <= MAX_COMPOSE_BYTES => {
                let (reader_id, body) = reader_req.into_parts();
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    pending_startup_receipt: &mut pending_startup_receipt,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                    shell_save_authorized,
                };
                let Some(reply) = try_dispatch_window(
                    Window::Reader,
                    WindowKey::Reader(reader_id),
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::AiSetup(body)) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    pending_startup_receipt: &mut pending_startup_receipt,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                    shell_save_authorized: false,
                };
                let Some(reply) = try_dispatch_window(
                    Window::AiSetup,
                    WindowKey::AiSetup,
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::Compose { id, body }) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    pending_startup_receipt: &mut pending_startup_receipt,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                    shell_save_authorized: false,
                };
                let Some(reply) = try_dispatch_window(
                    Window::Compose,
                    WindowKey::Compose(id),
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::Translate { id, body }) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    pending_startup_receipt: &mut pending_startup_receipt,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                    shell_save_authorized: false,
                };
                let Some(reply) = try_dispatch_window(
                    Window::Translate,
                    WindowKey::Translate(id),
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::ReceiptPdf(body)) if request.len() <= MAX_COMPOSE_BYTES => {
                dispatch(Window::ReceiptPdf, &body, |owner, channel| match owner {
                    Owner::ReceiptPdf => match backend {
                        BackendRef::Fixture(_) => json!({ "pdfAction": channel }),
                        BackendRef::Live(live) => live.reply_receipt_pdf(channel),
                    },
                    _ => json!({ "error": "Unsupported channel" }),
                })
            }
            Some(HostRequest::ReceiptPdfClosed(id)) => {
                if let BackendRef::Live(live) = backend {
                    live.close_window(WindowKey::ReceiptPdf(id.max(1)));
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::AiSetupClosed) => {
                if let BackendRef::Live(live) = backend {
                    live.close_window(WindowKey::AiSetup);
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::PlaceWindow {
                kind,
                width,
                height,
                displays,
            }) => match backend {
                BackendRef::Fixture(_) => {
                    json!({ "value": place(&Value::Null, &displays, Some(Size { width, height })) })
                }
                BackendRef::Live(live) => {
                    live.place_window(kind.unwrap_or(WindowKind::Other), width, height, &displays)
                }
            },
            Some(HostRequest::SaveWindowState { kind, patch }) => match backend {
                BackendRef::Fixture(_) => json!({ "value": Value::Null }),
                BackendRef::Live(live) => live.save_window_state(kind, &patch),
            },
            Some(HostRequest::PrepareReceiptPdf {
                account_id,
                email_id,
                presentation,
            }) => match backend {
                BackendRef::Fixture(_) => json!({ "error": "Unsupported in fixture mode" }),
                BackendRef::Live(live) => {
                    live.prepare_receipt_pdf(&account_id, &email_id, &presentation)
                }
            },
            Some(HostRequest::StartReceiptPreview { byte_len }) => match backend {
                BackendRef::Fixture(_) => json!({ "value": { "id": 1 } }),
                BackendRef::Live(live) => live.start_receipt_preview(byte_len),
            },
            Some(HostRequest::CancelReceiptPreview) => {
                if let BackendRef::Live(live) = backend {
                    live.cancel_receipt_preview();
                }
                json!({ "value": null })
            }
            Some(HostRequest::OpenUrl { url }) => match backend {
                BackendRef::Fixture(_) => {
                    json!({ "error": "That local message link is unavailable." })
                }
                BackendRef::Live(live) => live.open_local_link_url(url.as_deref()),
            },
            Some(HostRequest::OpenExternalLink { url }) => {
                let raw = url.as_deref().unwrap_or("");
                match backend {
                    BackendRef::Fixture(_) => {
                        match morrow_ipc_dispatcher::spoke::validate_external_url(raw) {
                            Ok(_) => json!({ "value": true }),
                            Err(err) => json!({ "error": err }),
                        }
                    }
                    BackendRef::Live(live) => match live.open_external_url(raw) {
                        Ok(_) => json!({ "value": true }),
                        Err(err) => json!({ "error": err }),
                    },
                }
            }
            Some(HostRequest::BeforeQuit) => handle_before_quit(backend, &mut quit_guard),
            Some(HostRequest::QuitPromptTimeout { nonce }) => {
                handle_quit_prompt_timeout(&mut quit_guard, &nonce, &output)
            }
            Some(HostRequest::ConfirmQuitAnyway) => {
                quit_guard.handshake = None;
                quit_guard.confirmed = true;
                json!({ "value": true })
            }
            Some(HostRequest::CancelPendingUpdate) => {
                handle_cancel_pending_update(backend, &mut quit_guard, &output)
            }
            Some(HostRequest::SmokeClipboard) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.smoke_clipboard_text() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::SmokeExternalUrls) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.smoke_external_urls() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::SmokeNotifications) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.smoke_mail_notifications() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::SmokeSecretsService) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.secrets_service() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::NotificationSupport { supported }) => {
                if let BackendRef::Live(live) = backend {
                    live.set_notifications_supported(supported);
                }
                json!({ "value": true })
            }
            Some(HostRequest::NotificationDeliveryResult { ok, unsupported }) => {
                if let BackendRef::Live(live) = backend {
                    live.record_notification_delivery_result(ok, unsupported);
                }
                json!({ "value": true })
            }
            Some(HostRequest::NotificationClicked { id }) => {
                let matched = match backend {
                    BackendRef::Live(live) => live.activate_notification(&id),
                    BackendRef::Fixture(_) => false,
                };
                json!({ "value": matched })
            }
            Some(HostRequest::TranslateClosed(id)) => {
                translate.remove(id);
                if let BackendRef::Live(live) = backend {
                    live.close_window(WindowKey::Translate(id));
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::ReaderClosed) => {
                match backend {
                    BackendRef::Fixture(desktop) => desktop.close_reader(),
                    BackendRef::Live(live) => live.close_reader(),
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::ReaderClosedId(id)) => {
                match backend {
                    BackendRef::Fixture(desktop) => desktop.close_reader(),
                    BackendRef::Live(live) => live.close_reader_generation(id),
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::ReaderGenerationClosed(id)) => {
                if let BackendRef::Live(live) = backend {
                    live.close_window(WindowKey::Reader(id.max(1)));
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::ComposeClosed(id)) => {
                compose.remove(id);
                if let BackendRef::Live(live) = backend {
                    live.close_window(WindowKey::Compose(id));
                }
                serde_json::json!({ "value": null })
            }
            _ => serde_json::json!({ "error": "Invalid bridge request" }),
        };
        write_reply(&output, request_id, response)?;
        if quit_guard.queue_terminate_after_reply {
            quit_guard.queue_terminate_after_reply = false;
            write_host_action(&output, json!({ "hostAction": "terminateNow" }))?;
        }
    }
    spoke_pool.shutdown();
    Ok(quit_guard.pending_update_install)
}

fn upgrade_fixture(directory: &Path, bundle: Option<&Path>, smoke: bool) -> io::Result<()> {
    let (binary, owner) = match bundle {
        Some(macos) => (
            macos.join(UPGRADE_WRITER),
            run_directory::packaged(directory)?,
        ),
        None => {
            let target = Path::new(env!("CARGO_MANIFEST_DIR"))
                .canonicalize()?
                .with_file_name("startup-upgrade-fixture")
                .join("target");
            let owner = run_directory::source(directory, &target)?;
            (target.join("debug").join(UPGRADE_WRITER), owner)
        }
    };
    run_directory::check_backup(directory, &owner)?;
    if binary.canonicalize().ok().as_deref() != Some(binary.as_path())
        || !fs::symlink_metadata(&binary)?.is_file()
    {
        return Err(io::Error::other(format!(
            "Expected the canonical startup-upgrade fixture writer at {}",
            binary.display()
        )));
    }
    let handshake = smoke && env::var_os(PRECOMMIT).is_some_and(|value| value == "1");
    let mut command = Command::new(binary);
    command.current_dir(directory).env_clear();
    if handshake {
        command.env(PRECOMMIT, "1");
    } else {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
    }
    let mut child = command.spawn()?;
    let complete = if handshake {
        Ok(true)
    } else {
        acknowledge_batches(
            BufReader::new(child.stdout.take().expect("piped writer stdout")),
            child.stdin.take().expect("piped writer stdin"),
        )
    };
    if complete.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    if !complete? || !status.success() {
        return Err(io::Error::other(format!(
            "Startup-upgrade fixture writer did not complete ({status})"
        )));
    }
    Ok(())
}

fn split_url_scheme(arg: &str) -> Option<&str> {
    if arg.starts_with('/') || arg.starts_with('.') || arg.starts_with('-') {
        return None;
    }
    let colon = arg.find(':')?;
    let scheme = &arg[..colon];
    let valid_scheme = !scheme.is_empty()
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    valid_scheme.then_some(scheme)
}

trait GuardedChild {
    type Status;
    fn kill_child(&mut self) -> io::Result<()>;
    fn wait_child(&mut self) -> io::Result<Self::Status>;
}

impl GuardedChild for std::process::Child {
    type Status = std::process::ExitStatus;

    fn kill_child(&mut self) -> io::Result<()> {
        self.kill()
    }

    fn wait_child(&mut self) -> io::Result<Self::Status> {
        self.wait()
    }
}

struct ChildGuard<T: GuardedChild>(Option<T>);

impl<T: GuardedChild> ChildGuard<T> {
    fn new(child: T) -> Self {
        Self(Some(child))
    }

    fn kill(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill_child();
        }
    }

    fn wait(&mut self) -> io::Result<T::Status> {
        let mut child = self.0.take().expect("child already waited");
        child.wait_child()
    }
}

impl<T: GuardedChild> Drop for ChildGuard<T> {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill_child();
            let _ = child.wait_child();
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "usage: morrow-desktop-macos [REPO_ROOT] [--smoke | --dev-profile DIRECTORY | --isolated-mail-profile DIRECTORY | --live-profile DIRECTORY [--smoke] | --default-live-smoke | --live-smoke | --writer-snapshot [--smoke] | --startup-upgrade-fixture DIRECTORY [--smoke]] (REPO_ROOT required outside a bundle)";
    let executable = env::current_exe()?.canonicalize()?;
    let raw_cli: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
    if raw_cli.first().and_then(|s| s.to_str()) == Some(APPLY_STAGED_MACOS_UPDATE) {
        if raw_cli.len() != 3 {
            return Err(
                "usage: morrow-desktop-macos --apply-staged-macos-update STAGING_DIR OLD_PID"
                    .into(),
            );
        }
        let staging_dir = PathBuf::from(&raw_cli[1]);
        let old_pid: u32 = raw_cli[2]
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or("Invalid old PID for --apply-staged-macos-update")?;
        apply_staged_macos_update(&staging_dir, old_pid, &executable).map_err(io::Error::other)?;
        return Ok(());
    }
    let bundle_dir = executable
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"));
    let mut startup_links = Vec::new();
    let mut receipt_raw_args = Vec::new();
    let mut filtered_args = Vec::new();
    for raw in raw_cli {
        if let Some(text) = raw.to_str() {
            if bundle_dir.is_some() && text.starts_with("-psn_") {
                continue;
            }
            if text.starts_with("--morrow-update-receipt=")
                || text.starts_with("--morrow-update-nonce=")
            {
                receipt_raw_args.push(text.to_owned());
                continue;
            }
            if let Some(scheme) = split_url_scheme(text) {
                if scheme.eq_ignore_ascii_case("morrow-message") && startup_links.len() < 8 {
                    startup_links.push(text.to_owned());
                }
                continue;
            }
        }
        filtered_args.push(raw);
    }
    let pending_startup_receipt = if !receipt_raw_args.is_empty() {
        let Some((app_bundle, _)) = live::app_bundle_and_parent_from_exe(&executable) else {
            return Err("Update startup receipt requires a packaged application bundle".into());
        };
        let version = app_version();
        verify_macos_plist_and_macho(&app_bundle, &version).map_err(io::Error::other)?;
        let target_str = app_bundle
            .to_str()
            .ok_or("Invalid application bundle path")?
            .to_owned();
        let parsed_receipt = morrow_updater_policy::launcher::startup_arguments(
            &receipt_raw_args,
            &target_str,
            &version,
        )?
        .ok_or("Invalid update startup receipt arguments")?;
        Some(StartupReceiptRecord {
            staging: PathBuf::from(parsed_receipt.staging),
            receipt_path: PathBuf::from(parsed_receipt.receipt),
            nonce: parsed_receipt.nonce.to_owned(),
            target: target_str,
            version,
        })
    } else {
        None
    };
    if let Some(ref receipt) = pending_startup_receipt {
        if let Err(err) = write_candidate_launch_claim(receipt, None) {
            eprintln!("Failed writing update candidate PID claim: {err}");
        }
    }
    let mut args = filtered_args.into_iter().peekable();
    let root = if args.peek().is_some_and(|arg| {
        arg != "--smoke"
            && arg != "--dev-profile"
            && arg != ISOLATED_MAIL_FLAG
            && arg != LIVE_PROFILE
            && arg != DEFAULT_LIVE_SMOKE
            && arg != LIVE_SMOKE_FLAG
            && arg != WRITER_SNAPSHOT_FLAG
            && arg != STARTUP_UPGRADE
    }) {
        args.next().map(PathBuf::from)
    } else {
        bundle_dir.map(|dir| dir.join("../Resources"))
    };

    let (mut backend, smoke, writer) = if args.next_if(|arg| arg == LIVE_PROFILE).is_some() {
        let dir = PathBuf::from(args.next().ok_or(USAGE)?);
        let smoke = match args.next().as_deref() {
            None => false,
            Some(flag) if flag == "--smoke" && args.next().is_none() => true,
            _ => return Err(USAGE.into()),
        };
        let live = LiveProfile::new_with_mode(dir, smoke)?;
        (Backend::Live(Box::new(live)), smoke, false)
    } else if args
        .next_if(|arg| arg == DEFAULT_LIVE_SMOKE || arg == LIVE_SMOKE_FLAG)
        .is_some()
    {
        if args.next().is_some() {
            return Err(USAGE.into());
        }
        let dir = live::resolve_default_profile_dir()?;
        let live = LiveProfile::new_default(dir, true)?;
        (Backend::Live(Box::new(live)), true, false)
    } else if args.peek().is_none() {
        let dir = live::resolve_default_profile_dir()?;
        let live = LiveProfile::new_default(dir, false)?;
        (Backend::Live(Box::new(live)), false, false)
    } else {
        let upgrade = if args.next_if(|arg| arg == STARTUP_UPGRADE).is_some() {
            Some(PathBuf::from(args.next().ok_or(USAGE)?))
        } else {
            None
        };
        let mode = LaunchMode::parse(args).ok_or(USAGE)?;
        if upgrade.is_some()
            && matches!(
                mode,
                LaunchMode::DevProfile(_)
                    | LaunchMode::IsolatedMail(_)
                    | LaunchMode::WriterSnapshot { .. }
            )
        {
            return Err(USAGE.into());
        }
        let writer = matches!(mode, LaunchMode::WriterSnapshot { .. });
        if writer && bundle_dir.is_some() {
            return Err(USAGE.into());
        }
        let smoke = matches!(
            mode,
            LaunchMode::Smoke | LaunchMode::WriterSnapshot { smoke: true }
        );
        let root_check = root.as_deref().ok_or(USAGE)?.canonicalize()?;
        let templates = executable.with_file_name("morrow-template-list");
        if !templates.is_file() {
            return Err("Build both binaries in rust/desktop-macos".into());
        }
        let desktop = Desktop::new(templates, &root_check, mode)?;
        if let Some(directory) = upgrade {
            upgrade_fixture(&directory, bundle_dir, smoke)?;
        }
        (Backend::Fixture(desktop), smoke, writer)
    };

    let root = root.ok_or(USAGE)?.canonicalize()?;
    if !root.join("renderer/features-catalog.js").is_file() {
        return Err("Generate the features catalog before opening the renderer".into());
    }

    #[derive(Default)]
    struct HandoffPipe {
        pipe: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
        queued_activations: Vec<Vec<String>>,
    }

    fn filter_message_links(args: &[String]) -> Vec<String> {
        args.iter()
            .filter(|arg| {
                split_url_scheme(arg)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("morrow-message"))
            })
            .take(8)
            .cloned()
            .collect()
    }

    let handoff_pipe = Arc::new(Mutex::new(HandoffPipe::default()));
    let mut _instance_guard: Option<SingleInstanceGuard> = None;
    let mut data_store_uuid: Option<String> = None;
    if let Backend::Live(ref live) = backend {
        if !smoke {
            if let Some(ref receipt) = pending_startup_receipt {
                if let Err(err) = write_candidate_launch_claim(receipt, Some(live.directory())) {
                    eprintln!("Failed updating candidate PID profile claim: {err}");
                }
            }
            let si_pipe = Arc::clone(&handoff_pipe);
            match acquire_or_handoff(live.directory(), &startup_links, move |args| {
                let urls = filter_message_links(&args);
                let frame = json!({
                    "hostAction": "activateApp",
                    "urls": urls,
                });
                if let Ok(mut slot) = si_pipe.lock() {
                    if let Some(ref pipe) = slot.pipe {
                        let _ = write_host_action(pipe, frame);
                    } else if slot.queued_activations.len() < 8 {
                        slot.queued_activations.push(urls);
                    }
                }
            })? {
                AcquireOutcome::Primary(guard) => {
                    _instance_guard = Some(guard);
                }
                AcquireOutcome::SecondaryForwarded => return Ok(()),
            }
            data_store_uuid = Some(live::website_data_store_uuid(live.directory())?);
        }
    }

    let adapter = match bundle_dir {
        Some(dir) => dir.join("morrow-webview"),
        None => PathBuf::from(concat!(env!("OUT_DIR"), "/morrow-webview")),
    };
    let mut host = Command::new(adapter);
    host.arg(&root).stdin(Stdio::piped()).stdout(Stdio::piped());
    if smoke {
        host.arg(if matches!(backend, Backend::Live(_)) {
            "--live-smoke"
        } else if writer {
            "--writer-smoke"
        } else {
            "--smoke"
        });
    } else if matches!(backend, Backend::Live(_)) {
        host.arg("--live");
        if let Some(ref uuid) = data_store_uuid {
            host.arg("--data-store-id").arg(uuid);
        }
    }
    if startup_links.len() == 1 {
        host.arg(&startup_links[0]);
    } else if startup_links.len() > 1 {
        host.arg("morrow-message://invalid-multiple");
    }
    let mut child = host.spawn()?;
    if writer {
        println!("Synthetic writer snapshot ready");
    }
    let requests = BufReader::new(child.stdout.take().expect("piped host stdout"));
    let replies: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(
        child.stdin.take().expect("piped host stdin"),
    )));
    if let Ok(mut slot) = handoff_pipe.lock() {
        slot.pipe = Some(Arc::clone(&replies));
        for urls in slot.queued_activations.drain(..) {
            let _ = write_host_action(
                &replies,
                json!({ "hostAction": "activateApp", "urls": urls }),
            );
        }
    }
    let mut host = ChildGuard::new(child);
    let served = {
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend_ref = match &mut backend {
            Backend::Fixture(desktop) => BackendRef::Fixture(desktop),
            Backend::Live(live) => {
                live.attach_window_pipe(Arc::clone(&replies));
                if !smoke {
                    live.attach_host_pipe(Arc::clone(&replies));
                    let event_live = live.clone();
                    let event_pipe = Arc::clone(&replies);
                    live.set_event_wake(move || {
                        for (key, batch) in event_live.drain_all_events() {
                            if batch.is_empty() {
                                continue;
                            }
                            let (window_target, window_id) = match key {
                                WindowKey::Main => ("main", None),
                                WindowKey::Reader(id) => ("reader", Some(id)),
                                WindowKey::Compose(id) => ("compose", Some(id)),
                                WindowKey::Translate(id) => ("translate", Some(id)),
                                WindowKey::AiSetup | WindowKey::ReceiptPdf(_) => continue,
                            };
                            let frame = json!({
                                "hostAction": "deliverEvents",
                                "windowTarget": window_target,
                                "windowId": window_id,
                                "events": batch,
                            });
                            if let Ok(mut guard) = event_pipe.lock() {
                                let _ = writeln!(guard, "{frame}");
                                let _ = guard.flush();
                            }
                        }
                    });
                }
                BackendRef::Live(live)
            }
        };
        serve_loop(
            &mut backend_ref,
            &mut compose,
            &mut translate,
            smoke,
            pending_startup_receipt,
            requests,
            replies,
        )
    };
    if served.is_err() {
        host.kill();
    }
    let status = host.wait()?;
    let pending_update_install = served?;
    let mut live_profile_dir: Option<PathBuf> = None;
    let should_install_update = !smoke
        && pending_update_install
        && matches!(&backend, Backend::Live(live) if !live.is_sandboxed_effects());
    match &backend {
        Backend::Fixture(desktop) => {
            let (fixture_reads, rust_reads) = desktop.counts();
            if !status.success() || (smoke && !writer && (rust_reads != 4 || fixture_reads == 0)) {
                return Err(io::Error::other(format!(
                    "Native check failed (status={status}, fixture={}, Rust={})",
                    fixture_reads, rust_reads
                ))
                .into());
            }
            println!(
                "WKWebView closed; fixture replies={}, Rust Templates replies={}",
                fixture_reads, rust_reads
            );
        }
        Backend::Live(live) => {
            let live_reads = live.counts();
            if !status.success() || (smoke && live_reads == 0) {
                return Err(io::Error::other(format!(
                    "Native live check failed (status={status}, live={live_reads})"
                ))
                .into());
            }
            live_profile_dir = Some(live.directory().to_path_buf());
            println!("WKWebView closed; live Rust replies={live_reads}");
        }
    }
    drop(backend);
    drop(_instance_guard);
    if let Some(profile_dir) = live_profile_dir {
        if should_install_update {
            if let Err(err) = maybe_spawn_macos_update_helper(&profile_dir, &executable) {
                eprintln!("macOS update install skipped: {err}");
            }
        } else {
            live::clear_pending_install_commit(&profile_dir);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_public_error_envelope_without_changing_transport_errors() {
        let request = json!({ "operation": "invoke", "channel": "mail:previewAttachmentData" });
        let envelope = dispatch(Window::Reader, &request, |_, _| {
            json!({ "value": { "success": false, "error": {
                "code": "invalid_attachment", "message": "Attachment unavailable"
            } } })
        });
        assert_eq!(
            envelope,
            json!({ "value": { "success": false, "error": {
                "code": "invalid_attachment", "message": "Attachment unavailable",
                "status": 0, "retryable": false
            } } })
        );
        let rejection = dispatch(
            Window::Reader,
            &request,
            |_, _| json!({ "error": "Unsupported channel" }),
        );
        assert_eq!(rejection, json!({ "error": "Unsupported channel" }));
    }

    #[test]
    fn serve_loop_flushes_open_external_url_sideband_frame_before_dispatch_returns() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let s = String::from_utf8_lossy(&line).into_owned();
                    self.tx
                        .send(s)
                        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('acc-1', 'a@example.invalid', 'A', 'google');",
        )
        .unwrap();
        drop(db);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let live = LiveProfile::new_native_pipe_for_test(dir.path().to_path_buf()).unwrap();
        live.attach_host_pipe(Arc::clone(&shared_out));

        // Drive an immediate open_external_url through LiveProfile -> MacOsEffects -> PipeExternalUrlSink
        // while a blocking callback wait simulates OAuth loopback waiting on browser launch.
        let (cb_tx, cb_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let out_for_thread = Arc::clone(&shared_out);
        let worker = std::thread::spawn(move || {
            let core_live = live;
            assert_eq!(
                core_live
                    .open_external_url_for_test("https://accounts.google.com/o/oauth2/v2/auth"),
                Ok(morrow_desktop_runtime::live_core::ExternalUrlOutput::Launched)
            );
            // Wait until the reader confirms it received the sideband frame BEFORE returning final reply.
            cb_rx.recv().unwrap();
            let reply = core_live.reply_for_key(
                WindowKey::Main,
                &json!({ "channel": "app:getVersion", "payload": null }),
            );
            let mut g = out_for_thread.lock().unwrap();
            writeln!(g, "{reply}").unwrap();
            g.flush().unwrap();
            done_tx.send(()).unwrap();
        });

        // Reader receives the sideband frame BEFORE cb_tx unblocks the worker!
        let sideband_line = rx.recv().unwrap();
        let sideband: Value = serde_json::from_str(sideband_line.trim()).unwrap();
        assert_eq!(sideband["hostAction"], "openExternalUrl");
        assert_eq!(
            sideband["url"],
            "https://accounts.google.com/o/oauth2/v2/auth"
        );
        assert!(done_rx.try_recv().is_err());

        cb_tx.send(()).unwrap();
        let final_line = rx.recv().unwrap();
        let final_reply: Value = serde_json::from_str(final_line.trim()).unwrap();
        let expected_version: Value =
            serde_json::from_str::<Value>(include_str!("../../../package.json")).unwrap()
                ["version"]
                .clone();
        assert_eq!(final_reply["value"], expected_version);
        worker.join().unwrap();
    }

    #[test]
    fn serve_loop_flushes_mail_add_account_open_external_url_before_oauth_callback() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let s = String::from_utf8_lossy(&line).into_owned();
                    self.tx
                        .send(s)
                        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                label TEXT,
                profile TEXT,
                auth_kind TEXT NOT NULL DEFAULT 'oauth2',
                mail_transport TEXT NOT NULL DEFAULT 'gmail_api',
                auth_error TEXT
             );
             INSERT INTO accounts (id, email, label, profile, auth_kind, mail_transport, auth_error)
             VALUES ('acc-1', 'a@gmail.com', 'A', 'gmail', 'oauth2', 'gmail_api', 'Sign-in required');",
        )
        .unwrap();
        drop(db);
        fs::write(
            dir.path().join("google-oauth.json"),
            r#"{"installed":{"client_id":"demo.apps.googleusercontent.com","client_secret":"demo-secret"}}"#,
        )
        .unwrap();

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let mut live = LiveProfile::new_native_pipe_for_test(dir.path().to_path_buf()).unwrap();
        live.attach_host_pipe(Arc::clone(&shared_out));
        let mut backend = BackendRef::Live(&mut live);
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut quit_guard = QuitGuard::default();
        let mut pending_startup_receipt = None;
        let spoke_pool = SpokePool::new(2);
        let mut ctx = DispatchCtx {
            backend: &mut backend,
            compose: &mut compose,
            translate: &mut translate,
            quit_guard: &mut quit_guard,
            pending_startup_receipt: &mut pending_startup_receipt,
            spoke_pool: &spoke_pool,
            output: &shared_out,
            smoke: false,
            shell_save_authorized: false,
        };

        let req = json!({
            "operation": "invoke",
            "channel": "mail:addAccount",
            "payload": { "provider": "google", "expectedAccountId": "acc-1" }
        });
        assert!(
            try_dispatch_window(Window::Main, WindowKey::Main, &req, Some(77), &mut ctx).is_none()
        );

        // The openExternalUrl sideband frame must arrive immediately while mail:addAccount waits on loopback.
        let sideband_line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let sideband: Value = serde_json::from_str(sideband_line.trim()).unwrap();
        assert_eq!(sideband["hostAction"], "openExternalUrl");
        let auth_url = sideband["url"].as_str().unwrap();
        assert!(
            auth_url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
            "Unexpected OAuth authorize URL: {auth_url}"
        );

        // Cancel OAuth and send an HTTP loopback denial with the matching state so wait_for_code returns immediately.
        let cancel_req = json!({
            "operation": "invoke",
            "channel": "mail:cancelOAuth",
            "payload": {}
        });
        let _ = try_dispatch_window(
            Window::Main,
            WindowKey::Main,
            &cancel_req,
            Some(78),
            &mut ctx,
        );
        let port: u16 = auth_url
            .split("redirect_uri=")
            .nth(1)
            .and_then(|rest| rest.split('&').next())
            .and_then(|ru| ru.split("%3A").last())
            .and_then(|after_port| after_port.split("%2F").next())
            .and_then(|s| s.parse().ok())
            .expect("loopback redirect port in auth_url");
        let state = auth_url
            .split("&state=")
            .nth(1)
            .and_then(|rest| rest.split('&').next())
            .expect("OAuth state in auth_url");
        let mut sock = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        write!(
            sock,
            "GET /api/oauth/google/callback?error=access_denied&state={state} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        sock.flush().unwrap();
        drop(sock);

        let reply = loop {
            let line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let msg: Value = serde_json::from_str(line.trim()).unwrap();
            if msg["requestId"] == 77 {
                break msg;
            }
        };
        assert_eq!(reply["value"]["success"], false);
    }

    #[test]
    fn serve_loop_preserves_request_id_and_handles_concurrent_slow_and_fast_requests() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let s = String::from_utf8_lossy(&line).into_owned();
                    self.tx
                        .send(s)
                        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'a@example.invalid', 'A', 'custom');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');",
        )
        .unwrap();
        drop(db);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let mut live = LiveProfile::new_with_mode(dir.path().to_path_buf(), true).unwrap();
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);

        let slow_req = json!({
            "requestId": 101,
            "source": "main",
            "request": { "operation": "invoke", "channel": "mail:listFromNetwork", "payload": { "accountId": "syn-1", "folderId": "INBOX" } }
        });
        let fast_req = json!({
            "requestId": 102,
            "source": "main",
            "request": { "operation": "invoke", "channel": "mail:listAccounts" }
        });
        let input_data = format!("{slow_req}\n{fast_req}\n");
        let cursor = io::Cursor::new(input_data.into_bytes());
        serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            true,
            None,
            cursor,
            shared_out,
        )
        .unwrap();

        let lines: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        let fast_reply = lines.iter().find(|v| v["requestId"] == 102).unwrap();
        let slow_reply = lines.iter().find(|v| v["requestId"] == 101).unwrap();
        assert_eq!(fast_reply["value"]["success"], true);
        assert_eq!(fast_reply["value"]["data"][0]["id"], "syn-1");
        assert_eq!(slow_reply["value"]["success"], false);
    }

    #[test]
    fn child_guard_kills_and_reaps_unwaited_child_on_drop_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeChild {
            kills: Arc<AtomicUsize>,
            waits: Arc<AtomicUsize>,
        }
        impl GuardedChild for FakeChild {
            type Status = ();
            fn kill_child(&mut self) -> io::Result<()> {
                self.kills.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn wait_child(&mut self) -> io::Result<()> {
                self.waits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let kills = Arc::new(AtomicUsize::new(0));
        let waits = Arc::new(AtomicUsize::new(0));
        {
            let _guard = ChildGuard::new(FakeChild {
                kills: Arc::clone(&kills),
                waits: Arc::clone(&waits),
            });
        }
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert_eq!(waits.load(Ordering::SeqCst), 1);

        let mut waited_guard = ChildGuard::new(FakeChild {
            kills: Arc::clone(&kills),
            waits: Arc::clone(&waits),
        });
        waited_guard.wait().unwrap();
        drop(waited_guard);
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert_eq!(waits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn before_quit_and_quit_scheduled_handshake_block_until_confirmed_and_emit_terminate() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let _ = self.tx.send(String::from_utf8_lossy(&line).into_owned());
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE scheduled_sends (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                send_at INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                error TEXT,
                message_id TEXT,
                receipt_json TEXT,
                created_at INTEGER NOT NULL
            );
            INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
            VALUES ('sched-1', 'acc-1', '{\"subject\":\"Pending Invoice\"}', 1893456000000, 'pending', 1700000000000),
                   ('sched-failed', 'acc-1', '{\"subject\":\"Failed Item\"}', 1893456000000, 'failed', 1700000000000);",
        )
        .unwrap();
        drop(db);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let mut live = LiveProfile::new_with_mode(dir.path().to_path_buf(), true).unwrap();
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);

        let mut quit_guard = QuitGuard::default();
        let first_prompt = handle_before_quit(&mut backend, &mut quit_guard);
        assert_eq!(first_prompt["value"]["allowQuit"], false);
        assert_eq!(first_prompt["value"]["prompt"]["count"], 1);
        assert_eq!(
            first_prompt["value"]["prompt"]["items"][0]["subject"],
            "Pending Invoice"
        );
        let nonce1 = first_prompt["value"]["prompt"]["nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!nonce1.is_empty());

        // Second BeforeQuit while prompt is active preserves existing nonce.
        let dup_prompt = handle_before_quit(&mut backend, &mut quit_guard);
        assert_eq!(dup_prompt["value"]["allowQuit"], false);
        assert_eq!(dup_prompt["value"]["alreadyPending"], true);

        // Wrong nonce is ignored; Stay clears handshake without confirming quit.
        let stay_req = json!({
            "requestId": 1,
            "source": "main",
            "request": {
                "operation": "send",
                "channel": "app:quitScheduledChoice",
                "payload": { "nonce": "wrong-nonce", "choice": "quit" }
            }
        });
        let shown_req = json!({
            "requestId": 2,
            "source": "main",
            "request": {
                "operation": "send",
                "channel": "app:quitScheduledShown",
                "payload": { "nonce": nonce1 }
            }
        });
        let stay_valid_req = json!({
            "requestId": 3,
            "source": "main",
            "request": {
                "operation": "send",
                "channel": "app:quitScheduledChoice",
                "payload": { "nonce": nonce1, "choice": "stay" }
            }
        });
        let input_data = format!("{stay_req}\n{shown_req}\n{stay_valid_req}\n");
        serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            true,
            None,
            io::Cursor::new(input_data.into_bytes()),
            Arc::clone(&shared_out),
        )
        .unwrap();
        let stay_lines: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        assert_eq!(stay_lines.len(), 3);
        assert!(stay_lines.iter().all(|v| v["value"].is_null()));

        // Exercise full BeforeQuit -> shown -> quit inside one serve_loop session.
        let reqs = [
            json!({ "requestId": 10, "source": "beforeQuit" }),
            json!({
                "requestId": 11,
                "source": "openExternalLink",
                "request": { "url": "https://example.com/safe" }
            }),
            json!({
                "requestId": 12,
                "source": "openExternalLink",
                "request": { "url": "http://evil.invalid/bad" }
            }),
        ];
        let loop_input = reqs.iter().map(|v| format!("{v}\n")).collect::<String>();
        let mut backend2 = BackendRef::Live(&mut live);
        serve_loop(
            &mut backend2,
            &mut compose,
            &mut translate,
            true,
            None,
            io::Cursor::new(loop_input.into_bytes()),
            Arc::clone(&shared_out),
        )
        .unwrap();
        let batch1: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        let before_resp = batch1.iter().find(|v| v["requestId"] == 10).unwrap();
        assert_eq!(before_resp["value"]["allowQuit"], false);
        let nonce2 = before_resp["value"]["prompt"]["nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!nonce2.is_empty());
        assert_eq!(
            batch1.iter().find(|v| v["requestId"] == 11).unwrap()["value"],
            true
        );
        assert!(batch1.iter().find(|v| v["requestId"] == 12).unwrap()["error"].is_string());

        // Drive quit confirmation in a single serve_loop and verify terminateNow + allowQuit on re-check.
        let mut qg = QuitGuard::default();
        let bq = handle_before_quit(&mut backend2, &mut qg);
        let nonce3 = bq["value"]["prompt"]["nonce"].as_str().unwrap().to_owned();
        let r_shown = json!({
            "operation": "send",
            "channel": "app:quitScheduledShown",
            "payload": { "nonce": nonce3 }
        });
        let r_quit = json!({
            "operation": "send",
            "channel": "app:quitScheduledChoice",
            "payload": { "nonce": nonce3, "choice": "quit" }
        });
        let pool = SpokePool::new(1);
        {
            let mut ctx = DispatchCtx {
                backend: &mut backend2,
                compose: &mut compose,
                translate: &mut translate,
                quit_guard: &mut qg,
                pending_startup_receipt: &mut None,
                spoke_pool: &pool,
                output: &shared_out,
                smoke: true,
                shell_save_authorized: false,
            };
            let _ =
                try_dispatch_window(Window::Main, WindowKey::Main, &r_shown, Some(20), &mut ctx);
            let _ = try_dispatch_window(Window::Main, WindowKey::Main, &r_quit, Some(21), &mut ctx);
        }
        let frames: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        assert!(frames.iter().any(|f| f["hostAction"] == "terminateNow"));
        assert!(qg.confirmed);
        let after_confirm = handle_before_quit(&mut backend2, &mut qg);
        assert_eq!(after_confirm["value"]["allowQuit"], true);

        // Live non-smoke Main retains valid ordinaryDraftResume draftBodyEpoch; smoke & Reader strip it.
        let resume_open = json!({
            "operation": "invoke",
            "channel": "compose:open",
            "payload": {
                "ordinaryDraftResume": true,
                "draftId": "draft-live-1",
                "accountId": "acc-live",
                "draftBodyEpoch": 4,
                "body": "<p>Live</p>"
            }
        });
        let pull_seed = json!({ "operation": "invoke", "channel": "compose:pullSeed" });
        for (smoke_flag, origin_win, origin_key, expect_epoch) in [
            (false, Window::Main, WindowKey::Main, Some(4u64)),
            (true, Window::Main, WindowKey::Main, None),
            (false, Window::Reader, WindowKey::Reader(1), None),
        ] {
            let mut ctx = DispatchCtx {
                backend: &mut backend2,
                compose: &mut compose,
                translate: &mut translate,
                quit_guard: &mut qg,
                spoke_pool: &pool,
                output: &shared_out,
                smoke: smoke_flag,
                pending_startup_receipt: &mut None,
                shell_save_authorized: false,
            };
            let opened =
                try_dispatch_window(origin_win, origin_key, &resume_open, Some(30), &mut ctx)
                    .unwrap();
            let cid = opened["value"]["id"].as_u64().unwrap();
            let seed = try_dispatch_window(
                Window::Compose,
                WindowKey::Compose(cid),
                &pull_seed,
                Some(31),
                &mut ctx,
            )
            .unwrap();
            assert_eq!(seed["value"]["draftBodyEpoch"].as_u64(), expect_epoch);
        }
    }

    #[test]
    fn startup_receipt_writes_private_json_on_startup_ready() {
        let root = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let canon = fs::canonicalize(root.path()).unwrap();
        let staging = canon.join(".morrow-update-v2.2.0");
        fs::create_dir_all(&staging).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let receipt_path = staging.join("receipt.json");
        let nonce = "a".repeat(64);
        let record = StartupReceiptRecord {
            staging: staging.clone(),
            receipt_path: receipt_path.clone(),
            nonce: nonce.clone(),
            target: canon.join("Morrow Mail.app").to_string_lossy().into_owned(),
            version: app_version(),
        };
        write_startup_receipt(&record).unwrap();
        let loaded =
            live::read_private_json_nofollow(&receipt_path, live::current_uid(), 16_384).unwrap();
        assert_eq!(loaded["nonce"], nonce);
        assert_eq!(loaded["version"], app_version());
        assert_eq!(loaded["pid"], std::process::id());
    }

    #[test]
    fn macos_staged_journal_version_requires_exact_match_with_candidate_app() {
        let current = app_version();
        assert!(validate_staged_macos_journal_version(&current, &current).is_ok());
        assert!(validate_staged_macos_journal_version("0.0.1", "2.2.0").is_err());
        assert!(validate_staged_macos_journal_version("2.2.1", "2.2.0").is_err());
        assert!(validate_staged_macos_journal_version("2.2.0", "2.2.0").is_ok());
        assert!(validate_staged_macos_journal_version("invalid", "2.2.0").is_err());
    }

    #[test]
    fn update_quit_guard_gates_sandbox_resumes_inert_freeze_and_tracks_serve_loop_flag() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let _ = self.tx.send(String::from_utf8_lossy(&line).into_owned());
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE scheduled_sends (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                send_at INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                error TEXT,
                message_id TEXT,
                receipt_json TEXT,
                created_at INTEGER NOT NULL
            );
            INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
            VALUES ('sched-upd', 'acc-1', '{\"subject\":\"Pending Update\"}', 1893456000000, 'pending', 1700000000000);",
        )
        .unwrap();
        drop(db);

        let updates_dir = dir.path().join("updates");
        fs::create_dir_all(&updates_dir).unwrap();
        let commit_path = updates_dir.join(live::PENDING_INSTALL_COMMIT_FILE);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let mut live = LiveProfile::new_with_mode(dir.path().to_path_buf(), false).unwrap();
        assert!(live.is_sandboxed_effects());
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);
        let pool = SpokePool::new(1);

        // 1. Sandboxed effects must never arm pending_update_install even when smoke == false.
        let mut qg = QuitGuard::default();
        {
            let mut ctx = DispatchCtx {
                backend: &mut backend,
                compose: &mut compose,
                translate: &mut translate,
                quit_guard: &mut qg,
                pending_startup_receipt: &mut None,
                spoke_pool: &pool,
                output: &shared_out,
                smoke: false,
                shell_save_authorized: false,
            };
            let prep_req = json!({
                "operation": "send",
                "channel": "host:updatePrepared",
                "payload": { "nonce": "mac-upd-sandbox", "ok": true }
            });
            let reply =
                try_dispatch_window(Window::Main, WindowKey::Main, &prep_req, Some(1), &mut ctx)
                    .unwrap();
            assert!(reply.get("updateQuitAndInstall").is_none());
        }
        assert!(!qg.pending_update_install);
        assert!(qg.pending_update_nonce.is_none());
        assert!(!qg.queue_terminate_after_reply);

        // 2. BeforeQuit returns updateResume alongside prompt and clears nonce once.
        qg.pending_update_install = true;
        qg.pending_update_nonce = Some("mac-upd-1".to_owned());
        live::write_private_atomic_file(&commit_path, b"{\"schemaVersion\":1}").unwrap();
        let bq = handle_before_quit(&mut backend, &mut qg);
        assert_eq!(bq["value"]["allowQuit"], false);
        assert_eq!(bq["value"]["updateResume"], json!({ "nonce": "mac-upd-1" }));
        assert!(qg.pending_update_nonce.is_none());
        let prompt_nonce = bq["value"]["prompt"]["nonce"].as_str().unwrap().to_owned();

        // 3. Stay choice clears pending_update_install and removes pending-install-commit.json.
        {
            let mut ctx = DispatchCtx {
                backend: &mut backend,
                compose: &mut compose,
                translate: &mut translate,
                quit_guard: &mut qg,
                pending_startup_receipt: &mut None,
                spoke_pool: &pool,
                output: &shared_out,
                smoke: false,
                shell_save_authorized: false,
            };
            let stay = json!({
                "operation": "send",
                "channel": "app:quitScheduledChoice",
                "payload": { "nonce": prompt_nonce, "choice": "stay" }
            });
            let _ = try_dispatch_window(Window::Main, WindowKey::Main, &stay, Some(2), &mut ctx);
        }
        assert!(!qg.pending_update_install);
        assert!(!commit_path.exists());

        // 4. CancelPendingUpdate emits deliverEvents(host:updateResume), clears commit & flag.
        qg.pending_update_install = true;
        qg.pending_update_nonce = Some("mac-upd-2".to_owned());
        live::write_private_atomic_file(&commit_path, b"{\"schemaVersion\":1}").unwrap();
        let cancel_res = handle_cancel_pending_update(&backend, &mut qg, &shared_out);
        assert_eq!(cancel_res["value"], true);
        assert!(!qg.pending_update_install);
        assert!(qg.pending_update_nonce.is_none());
        assert!(!commit_path.exists());
        let cancel_frame: Value = serde_json::from_str(rx.recv().unwrap().trim()).unwrap();
        assert_eq!(cancel_frame["hostAction"], "deliverEvents");
        assert_eq!(cancel_frame["windowTarget"], "main");
        assert_eq!(
            cancel_frame["events"],
            json!([{ "channel": "host:updateResume", "payload": { "nonce": "mac-upd-2" } }])
        );

        // 5. QuitPromptTimeout emits deliverEvents(host:updateResume) if still unresumed.
        qg.handshake = Some(QuitPromptHandshake::start("quit-t1".to_owned()).unwrap());
        qg.pending_update_nonce = Some("mac-upd-3".to_owned());
        let timeout_res = handle_quit_prompt_timeout(&mut qg, "quit-t1", &shared_out);
        assert_eq!(timeout_res["value"], true);
        assert!(qg.handshake.is_none());
        assert!(qg.pending_update_nonce.is_none());
        let timeout_frame: Value = serde_json::from_str(rx.recv().unwrap().trim()).unwrap();
        assert_eq!(
            timeout_frame["events"],
            json!([{ "channel": "host:updateResume", "payload": { "nonce": "mac-upd-3" } }])
        );

        // 6. Ordinary serve_loop exit returns Ok(false) (never arms update helper on Cmd+Q).
        let version_req = json!({
            "requestId": 10,
            "source": "main",
            "request": { "operation": "invoke", "channel": "app:getVersion" }
        });
        let should_install = serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            false,
            None,
            io::Cursor::new(format!("{version_req}\n").into_bytes()),
            shared_out,
        )
        .unwrap();
        assert!(!should_install);
    }

    #[test]
    fn collect_unhealthy_candidate_validates_nonce_timestamp_and_handoff_pid() {
        let root = tempfile::Builder::new()
            .prefix("morrow-cand-filter-")
            .tempdir()
            .unwrap();
        let canon = fs::canonicalize(root.path()).unwrap();
        let staging = canon.join(".morrow-update-v2.3.1");
        let profile = canon.join("profile");
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&profile).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let nonce = "b".repeat(64);
        let target = "/Applications/Morrow Mail.app";
        let launch_started_ms = now_epoch_ms();

        // Stale or wrong-nonce claims must be ignored.
        live::write_private_atomic_file(
            &staging.join(CANDIDATE_PID_FILE),
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "nonce": "0".repeat(64),
                "target": target,
                "version": "2.3.1",
                "pid": 888,
                "writtenAtMs": launch_started_ms,
                "profileDir": profile,
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
        let wrong_nonce = collect_unhealthy_candidate_pids_and_profile(
            &staging,
            live::current_uid(),
            &nonce,
            "2.3.1",
            target,
            100,
            launch_started_ms,
            None,
            None,
        );
        assert!(wrong_nonce.pids.is_empty());

        // Matching claim resolves PID + profileDir while filtering old_pid/self_pid.
        live::write_private_atomic_file(
            &staging.join(CANDIDATE_PID_FILE),
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "nonce": nonce,
                "target": target,
                "version": "2.3.1",
                "pid": 456,
                "writtenAtMs": launch_started_ms,
                "profileDir": profile,
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
        let valid = collect_unhealthy_candidate_pids_and_profile(
            &staging,
            live::current_uid(),
            &nonce,
            "2.3.1",
            target,
            100,
            launch_started_ms,
            None,
            None,
        );
        assert_eq!(valid.pids, vec![456]);
        assert_eq!(valid.profile_dir, Some(profile));
    }

    #[test]
    fn terminate_pids_with_ops_uses_sigterm_and_escalates_to_sigkill() {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct MockProcessOps {
            alive: Mutex<HashMap<u32, bool>>,
            ignore_term: Mutex<Vec<u32>>,
            unkillable: Mutex<Vec<u32>>,
            signals: Mutex<Vec<(u32, rustix::process::Signal)>>,
            on_kill: Mutex<Option<Box<dyn FnMut(u32) + Send>>>,
        }

        impl CandidateProcessOps for MockProcessOps {
            fn is_alive(&self, pid: u32) -> bool {
                *self.alive.lock().unwrap().get(&pid).unwrap_or(&false)
            }

            fn send_signal(
                &self,
                pid: u32,
                signal: rustix::process::Signal,
            ) -> Result<bool, String> {
                self.signals.lock().unwrap().push((pid, signal));
                let alive = self.is_alive(pid);
                if !alive {
                    return Ok(false);
                }
                let term_ignored = self.ignore_term.lock().unwrap().contains(&pid);
                let stay_alive = self.unkillable.lock().unwrap().contains(&pid);
                let killed = match signal {
                    s if s == rustix::process::Signal::TERM => !term_ignored && !stay_alive,
                    s if s == rustix::process::Signal::KILL => !stay_alive,
                    _ => false,
                };
                if killed {
                    self.alive.lock().unwrap().insert(pid, false);
                    if let Some(cb) = self.on_kill.lock().unwrap().as_mut() {
                        cb(pid);
                    }
                }
                Ok(true)
            }
        }

        // 1. Cooperative process exits cleanly on SIGTERM without SIGKILL.
        let coop_ops = MockProcessOps {
            alive: Mutex::new(HashMap::from([(2001, true)])),
            ignore_term: Mutex::new(Vec::new()),
            unkillable: Mutex::new(Vec::new()),
            signals: Mutex::new(Vec::new()),
            on_kill: Mutex::new(None),
        };
        terminate_pids_with_ops(
            &[2001],
            Duration::from_millis(200),
            Duration::from_millis(200),
            &coop_ops,
        )
        .unwrap();
        assert_eq!(
            *coop_ops.signals.lock().unwrap(),
            vec![(2001, rustix::process::Signal::TERM)]
        );

        // 2. Process ignoring SIGTERM escalates to SIGKILL after term_timeout.
        let stub_ops = MockProcessOps {
            alive: Mutex::new(HashMap::from([(2002, true)])),
            ignore_term: Mutex::new(vec![2002]),
            unkillable: Mutex::new(Vec::new()),
            signals: Mutex::new(Vec::new()),
            on_kill: Mutex::new(None),
        };
        terminate_pids_with_ops(
            &[2002],
            Duration::from_millis(120),
            Duration::from_millis(200),
            &stub_ops,
        )
        .unwrap();
        assert_eq!(
            *stub_ops.signals.lock().unwrap(),
            vec![
                (2002, rustix::process::Signal::TERM),
                (2002, rustix::process::Signal::KILL),
            ]
        );

        // 3. Unkillable process returns Err cleanly.
        let stuck_ops = MockProcessOps {
            alive: Mutex::new(HashMap::from([(2003, true)])),
            ignore_term: Mutex::new(vec![2003]),
            unkillable: Mutex::new(vec![2003]),
            signals: Mutex::new(Vec::new()),
            on_kill: Mutex::new(None),
        };
        assert!(terminate_pids_with_ops(
            &[2003],
            Duration::from_millis(80),
            Duration::from_millis(80),
            &stuck_ops,
        )
        .is_err());

        // 4. Full rollback cleanup: hung candidate holds real morrow-instance.lock, hijacking
        //    relaunch into SecondaryForwarded until cleanup terminates it and waits for lock release.
        let root = tempfile::Builder::new()
            .prefix("morrow-mac-hang-rb-")
            .tempdir()
            .unwrap();
        let canon = fs::canonicalize(root.path()).unwrap();
        let profile_dir = canon.join("profile");
        let target_app = canon.join("Morrow Mail.app");
        let staging_dir = canon.join(".morrow-update-v2.3.1");
        fs::create_dir_all(&profile_dir).unwrap();
        fs::create_dir_all(&target_app).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let nonce = "c".repeat(64);
        let canon_target_str = target_app.to_string_lossy().into_owned();
        let launch_started_ms = now_epoch_ms();
        live::write_private_atomic_file(
            &staging_dir.join(CANDIDATE_PID_FILE),
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "nonce": nonce,
                "target": canon_target_str,
                "version": "2.3.1",
                "pid": 3001,
                "writtenAtMs": launch_started_ms,
                "profileDir": profile_dir,
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();

        let (tx_ready, rx_ready) = std::sync::mpsc::channel();
        let (tx_release, rx_release) = std::sync::mpsc::channel::<()>();
        let release_tx = Arc::new(Mutex::new(Some(tx_release)));
        let holder_released = Arc::new(AtomicBool::new(false));
        let holder_released_thread = Arc::clone(&holder_released);
        let profile_thread = profile_dir.clone();
        let holder = std::thread::spawn(move || {
            let guard = match acquire_or_handoff(&profile_thread, &[], |_| {}).unwrap() {
                AcquireOutcome::Primary(g) => g,
                AcquireOutcome::SecondaryForwarded => panic!("expected primary lock"),
            };
            tx_ready.send(()).unwrap();
            let _ = rx_release.recv();
            // Drop guard to release OS flock; simulate abrupt death leaving stale handoff behind.
            drop(guard);
            live::write_private_atomic_file(
                &profile_thread.join(single_instance::HANDOFF_FILE),
                b"{\"port\":12345,\"token\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"pid\":3001}",
            )
            .unwrap();
            holder_released_thread.store(true, Ordering::SeqCst);
        });
        rx_ready.recv_timeout(Duration::from_secs(2)).unwrap();

        // Confirm bug reproduction before cleanup: restored old app is hijacked!
        assert!(!single_instance::is_instance_lock_free(&profile_dir).unwrap());
        let hijacked = acquire_or_handoff(&profile_dir, &[], |_| {}).unwrap();
        assert!(matches!(hijacked, AcquireOutcome::SecondaryForwarded));

        let release_tx_cb = Arc::clone(&release_tx);
        let hang_ops = MockProcessOps {
            alive: Mutex::new(HashMap::from([(3001, true)])),
            ignore_term: Mutex::new(vec![3001]),
            unkillable: Mutex::new(Vec::new()),
            signals: Mutex::new(Vec::new()),
            on_kill: Mutex::new(Some(Box::new(move |_| {
                if let Some(tx) = release_tx_cb.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }))),
        };
        cleanup_unhealthy_candidate_and_wait_lock_with_ops(
            &staging_dir,
            live::current_uid(),
            &nonce,
            "2.3.1",
            &canon_target_str,
            1,
            launch_started_ms,
            Some(&profile_dir),
            None,
            Duration::from_millis(120),
            Duration::from_millis(200),
            Duration::from_secs(2),
            &hang_ops,
        )
        .unwrap();
        holder.join().unwrap();

        assert!(holder_released.load(Ordering::SeqCst));
        assert!(single_instance::is_instance_lock_free(&profile_dir).unwrap());
        assert!(!profile_dir.join(single_instance::HANDOFF_FILE).exists());
        assert!(!staging_dir.join(CANDIDATE_PID_FILE).exists());

        // Restored old app now acquires Primary lock instead of SecondaryForwarded!
        let restored = acquire_or_handoff(&profile_dir, &[], |_| {}).unwrap();
        assert!(matches!(restored, AcquireOutcome::Primary(_)));
    }

    #[test]
    fn serve_loop_enforces_shell_save_authorized_for_reader_timeline_export() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    self.tx
                        .send(String::from_utf8_lossy(&line).into_owned())
                        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'a@example.invalid', 'A', 'custom');
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, thread_id TEXT, subject TEXT, from_addr TEXT, date_iso TEXT, list_sort_ts INTEGER, unread INTEGER DEFAULT 0, body_complete INTEGER DEFAULT 1, text_body TEXT, html_body TEXT, attachments_json TEXT DEFAULT '[]', to_json TEXT DEFAULT '[]', cc_json TEXT DEFAULT '[]', is_draft INTEGER DEFAULT 0, draft_pending INTEGER DEFAULT 0, date_source TEXT, from_display_name TEXT, from_address TEXT, rfc_message_id TEXT, in_reply_to TEXT);
             INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr, date_iso, list_sort_ts, text_body)
             VALUES ('m-1', 'syn-1', 'INBOX', 't-1', 'Hello', 'a@example.invalid', '2026-12-10T00:00:00Z', 1765324800000, 'Body');",
        )
        .unwrap();
        drop(db);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let mut live = LiveProfile::new_with_mode(dir.path().to_path_buf(), true).unwrap();
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);

        let unauth_path = dir.path().join("unauth-reader-export.md");
        let auth_path = dir.path().join("auth-reader-export.md");
        let open_reader = json!({
            "requestId": 201,
            "source": "main",
            "request": { "operation": "invoke", "channel": "reader:open", "payload": { "accountId": "syn-1", "messageId": "m-1" } }
        });
        let reader_unauth = json!({
            "requestId": 202,
            "source": "reader",
            "request": {
                "operation": "invoke",
                "channel": "timeline:export",
                "payload": {
                    "id": "00000000-0000-4000-8000-000000000001",
                    "revision": 1,
                    "format": "markdown",
                    "confirmed": true,
                    "targetPath": &unauth_path,
                }
            }
        });
        let reader_auth = json!({
            "requestId": 203,
            "source": "reader",
            "shellSaveAuthorized": true,
            "request": {
                "operation": "invoke",
                "channel": "timeline:export",
                "payload": {
                    "id": "00000000-0000-4000-8000-000000000001",
                    "revision": 1,
                    "format": "markdown",
                    "confirmed": true,
                    "targetPath": &auth_path,
                }
            }
        });

        let input_data = format!("{open_reader}\n{reader_unauth}\n{reader_auth}\n");
        let cursor = io::Cursor::new(input_data.into_bytes());
        serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            true,
            None,
            cursor,
            shared_out,
        )
        .unwrap();

        let lines: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        let r201 = lines.iter().find(|v| v["requestId"] == 201).unwrap();
        let r202 = lines.iter().find(|v| v["requestId"] == 202).unwrap();
        let r203 = lines.iter().find(|v| v["requestId"] == 203).unwrap();
        assert_eq!(r201["value"]["ok"], true, "r201={r201}");
        assert_eq!(
            r202["value"]["error"]["code"], "invalid",
            "r202={r202}"
        );
        assert_eq!(
            r202["value"]["error"]["message"],
            "Timeline export path requires a shell save dialog.",
            "r202={r202}"
        );
        assert_eq!(
            r203["value"]["error"]["message"],
            "Action does not belong to this reader.",
            "r203={r203}"
        );
        assert!(!unauth_path.exists());
    }

    #[test]
    fn smoke_waits_for_deferred_preset_options_before_asserting_choices() {
        let smoke = include_str!("../../desktop-fixture/smoke.js");
        let wait_pos = smoke
            .find("await wait(() => profile.options.length > 0")
            .expect("smoke.js must wait for deferred loadPresets() to populate #profile");
        let assert_pos = smoke
            .find("Rendered preset choices differ from Electron")
            .expect("smoke.js must retain the preset parity assertion");
        assert!(
            wait_pos < assert_pos,
            "smoke.js must wait for #profile options before asserting preset parity"
        );
    }

    fn test_channel_writer() -> (
        Arc<Mutex<Box<dyn Write + Send>>>,
        std::sync::mpsc::Receiver<String>,
    ) {
        struct LineWriter {
            tx: std::sync::mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for LineWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    self.tx
                        .send(String::from_utf8_lossy(&line).into_owned())
                        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Arc::new(Mutex::new(Box::new(LineWriter {
                tx,
                pending: Vec::new(),
            }))),
            rx,
        )
    }

    #[test]
    fn receipt_pdf_and_default_channels_enforce_max_payload_bytes() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-slice4-cap-")
            .tempdir()
            .unwrap();
        let mut live = LiveProfile::new_default_memory_for_test(dir.path().to_path_buf(), true)
            .expect("live profile");
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);
        let (shared_out, rx) = test_channel_writer();

        let oversized_receipt = json!({
            "requestId": 301,
            "source": "receiptPdf",
            "request": {
                "operation": "invoke",
                "channel": "receipt-pdf:ready",
                "payload": "x".repeat(5000),
            }
        });
        let oversized_default = json!({
            "requestId": 302,
            "source": "main",
            "request": {
                "operation": "invoke",
                "channel": "config:setTheme",
                "payload": "x".repeat(5000),
            }
        });
        let input_data = format!("{oversized_receipt}\n{oversized_default}\n");
        serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            true,
            None,
            io::Cursor::new(input_data.into_bytes()),
            shared_out,
        )
        .unwrap();

        let lines: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        let r301 = lines.iter().find(|v| v["requestId"] == 301).unwrap();
        let r302 = lines.iter().find(|v| v["requestId"] == 302).unwrap();
        assert_eq!(r301["error"], "Invalid bridge request");
        assert_eq!(r302["error"], "Invalid bridge request");

        // Medium-tier channels accept >4KB payloads (e.g. 6KB) and reject >256KiB payloads.
        for (idx, ch) in [
            "calendar:list",
            "emailBrain:fixCategory",
            "emailBrain:fixItem",
            "mail:listFromCache",
        ]
        .iter()
        .enumerate()
        {
            let within_medium = json!({
                "operation": "invoke",
                "channel": ch,
                "payload": { "pad": "a".repeat(6000) }
            });
            let ok = dispatch(Window::Main, &within_medium, |_, _| {
                json!({ "value": { "ok": true } })
            });
            assert_eq!(ok["value"]["ok"], true, "expected >4KB allowed for {ch} (#{idx})");

            let over_medium = json!({
                "operation": "invoke",
                "channel": ch,
                "payload": { "pad": "a".repeat(morrow_ipc_dispatcher::MEDIUM_MAX_PAYLOAD_BYTES + 128) }
            });
            let rejected = dispatch(Window::Main, &over_medium, |_, _| {
                json!({ "value": { "ok": true } })
            });
            assert_eq!(
                rejected["error"], "Invalid bridge request",
                "expected >256KiB rejected for {ch}"
            );
        }
    }

    #[test]
    fn reader_generation_ids_isolate_reopened_reader_and_close_ai_setup_and_pdf() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-slice4-gen-")
            .tempdir()
            .unwrap();
        let mut live = LiveProfile::new_default_memory_for_test(dir.path().to_path_buf(), true)
            .expect("live profile");
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);
        let (shared_out, rx) = test_channel_writer();

        let sub_gen1 = json!({
            "requestId": 401,
            "source": "reader",
            "request": {
                "id": 1,
                "body": { "operation": "subscribe", "channel": "mail:bodyUpdated" }
            }
        });
        let sub_gen2 = json!({
            "requestId": 402,
            "source": "reader",
            "request": {
                "id": 2,
                "body": { "operation": "subscribe", "channel": "mail:bodyUpdated" }
            }
        });
        let close_gen1 = json!({
            "requestId": 403,
            "source": "readerGenerationClosed",
            "request": 1
        });
        let start_pdf = json!({
            "requestId": 404,
            "source": "startReceiptPreview",
            "request": { "byteLen": 128 }
        });
        let cancel_pdf = json!({
            "requestId": 405,
            "source": "cancelReceiptPreview"
        });
        let close_ai = json!({
            "requestId": 406,
            "source": "aiSetupClosed"
        });
        let close_gen2 = json!({
            "requestId": 407,
            "source": "readerClosedId",
            "request": 2
        });

        let input_data = format!(
            "{sub_gen1}\n{sub_gen2}\n{close_gen1}\n{start_pdf}\n{cancel_pdf}\n{close_ai}\n{close_gen2}\n"
        );
        serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            true,
            None,
            io::Cursor::new(input_data.into_bytes()),
            shared_out,
        )
        .unwrap();

        let lines: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        let r401 = lines.iter().find(|v| v["requestId"] == 401).unwrap();
        let r402 = lines.iter().find(|v| v["requestId"] == 402).unwrap();
        let r403 = lines.iter().find(|v| v["requestId"] == 403).unwrap();
        let r404 = lines.iter().find(|v| v["requestId"] == 404).unwrap();
        let r405 = lines.iter().find(|v| v["requestId"] == 405).unwrap();
        let r406 = lines.iter().find(|v| v["requestId"] == 406).unwrap();
        let r407 = lines.iter().find(|v| v["requestId"] == 407).unwrap();
        assert!(r401["value"]["subscriptionId"].as_u64().is_some(), "r401={r401}");
        assert!(r402["value"]["subscriptionId"].as_u64().is_some(), "r402={r402}");
        assert!(r403.get("error").is_none(), "r403={r403}");
        assert!(r404["value"]["id"].as_u64().is_some(), "r404={r404}");
        assert!(r405.get("error").is_none(), "r405={r405}");
        assert!(r406.get("error").is_none(), "r406={r406}");
        assert!(r407.get("error").is_none(), "r407={r407}");
    }
}
