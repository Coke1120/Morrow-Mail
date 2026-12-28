use crate::{
    content_key, export, import,
    mime::{
        envelope_metadata, frame_mboxrd_message, new_uuid, parse_archive, recognize_eml_headers,
        sha256_hex, SourceHint, RAW_LIMIT,
    },
    reader,
    store::{
        apply_o_nofollow, canonical_dir_for_sqlite, check_dir_no_symlink,
        check_regular_single_link, ensure_safe_path_shape,
        is_valid_job_id, open_existing_regular_nofollow, sync_dir, ImportErrorRecord,
        ImportFileRecord, ImportJobRecord, ImportSnapshot, LocalStore, StoreError, ACCOUNT_ID,
    },
};
use morrow_fs_guard::sqlite::{
    open_sqlite_guarded, verify_sqlite_sidecars, SqliteOpenOptions, SqliteSidecarMode,
    DEFAULT_DELETE_PENDING_RETRY_BUDGET,
};
use morrow_ipc_dispatcher::{
    domain::{error_envelope, wrap_live_result},
    event_bus::DocumentId,
    spoke::SpokeHost,
    Window,
};
use morrow_storage_core::{MailDbEngine, ReadLane};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferFetchRequest {
    pub account_id: String,
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: Option<String>,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferFetchError {
    Offline,
    Failed { code: &'static str, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRemoveRequest {
    pub account_id: String,
    pub email_id: String,
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: Option<String>,
    pub rfc_message_id: Option<String>,
    pub source_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferRemoveOutcome {
    Removed {
        cache_refresh_pending: bool,
        detail: String,
    },
    NotRemoved {
        detail: String,
    },
    Unknown {
        detail: String,
    },
}

/// Live transport hook supplied by the desktop runtime for archive transfers and original EML export.
pub trait TransferTransport {
    fn export_document(&self) -> Option<DocumentId> {
        None
    }

    fn verify_regular_dir(&self, _dir: &Path) -> Result<(), String> {
        Ok(())
    }

    fn verify_regular_single_link(
        &self,
        _path: &Path,
        _expected_size: Option<u64>,
    ) -> Result<(), String> {
        Ok(())
    }

    fn fetch_raw(&mut self, req: &TransferFetchRequest) -> Result<Vec<u8>, TransferFetchError>;
    fn remove_source(&mut self, req: &TransferRemoveRequest) -> TransferRemoveOutcome;
}

struct OfflineTransferTransport;

impl TransferTransport for OfflineTransferTransport {
    fn fetch_raw(&mut self, _req: &TransferFetchRequest) -> Result<Vec<u8>, TransferFetchError> {
        Err(TransferFetchError::Offline)
    }

    fn remove_source(&mut self, _req: &TransferRemoveRequest) -> TransferRemoveOutcome {
        TransferRemoveOutcome::NotRemoved {
            detail: "Local copy saved. The server original could not be moved to Trash while offline; check the account and retry explicitly.".to_owned(),
        }
    }
}
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const CHUNK_SIZE: usize = 64 * 1024;
const LINE_LIMIT: usize = 256 * 1024;

struct ActiveImportSnapshot {
    job: ImportJobRecord,
    phase_bytes: u64,
    cancel_requested: bool,
}

struct ActiveImport {
    job_id: String,
    cancel: Arc<AtomicBool>,
    snapshot: Mutex<ActiveImportSnapshot>,
}

impl ActiveImport {
    fn new(job: ImportJobRecord) -> Self {
        let job_id = job.id.clone();
        Self {
            job_id,
            cancel: Arc::new(AtomicBool::new(false)),
            snapshot: Mutex::new(ActiveImportSnapshot {
                job,
                phase_bytes: 0,
                cancel_requested: false,
            }),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn set_snapshot(&self, job: &ImportJobRecord, phase_bytes: u64) {
        let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        guard.job = job.clone();
        guard.phase_bytes = phase_bytes;
    }

    fn set_phase_bytes(&self, phase_bytes: u64) {
        let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        guard.phase_bytes = phase_bytes;
    }

    fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        guard.cancel_requested = true;
    }
}

#[derive(Default)]
struct ImportRegistry {
    active_by_profile: HashMap<PathBuf, Arc<ActiveImport>>,
    pending_folder_emit: HashSet<PathBuf>,
    epoch_by_profile: HashMap<PathBuf, u64>,
}

impl ImportRegistry {
    fn profile_epoch(&self, canon_profile: &Path) -> u64 {
        self.epoch_by_profile.get(canon_profile).copied().unwrap_or(0)
    }

    fn bump_epoch(&mut self, canon_profile: &Path) {
        let entry = self
            .epoch_by_profile
            .entry(canon_profile.to_path_buf())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    fn remove_if_matching(&mut self, canon_profile: &Path, active: &Arc<ActiveImport>) -> bool {
        let matches = self
            .active_by_profile
            .get(canon_profile)
            .is_some_and(|existing| Arc::ptr_eq(existing, active));
        if matches {
            self.active_by_profile.remove(canon_profile);
            self.bump_epoch(canon_profile);
        }
        matches
    }
}

static ACTIVE_IMPORTS: OnceLock<Mutex<ImportRegistry>> = OnceLock::new();

fn import_registry() -> std::sync::MutexGuard<'static, ImportRegistry> {
    ACTIVE_IMPORTS
        .get_or_init(|| Mutex::new(ImportRegistry::default()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

struct ActiveImportGuard {
    canon_profile: PathBuf,
    active: Arc<ActiveImport>,
    disarmed: bool,
}

impl ActiveImportGuard {
    fn new(canon_profile: PathBuf, active: Arc<ActiveImport>) -> Self {
        Self {
            canon_profile,
            active,
            disarmed: false,
        }
    }

    fn finish(&mut self) {
        if self.disarmed {
            return;
        }
        self.disarmed = true;
        let mut reg = import_registry();
        reg.remove_if_matching(&self.canon_profile, &self.active);
        reg.pending_folder_emit.insert(self.canon_profile.clone());
    }
}

impl Drop for ActiveImportGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

fn cancel_error() -> HandlerError {
    HandlerError::new(
        "mbox_cancelled",
        "Import cancelled. Previously committed messages were retained.",
    )
}

type HandlerResult = Result<Value, HandlerError>;

#[derive(Debug)]
struct HandlerError {
    code: &'static str,
    message: String,
}

impl HandlerError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<StoreError> for HandlerError {
    fn from(err: StoreError) -> Self {
        Self::new(err.code, err.message)
    }
}

impl From<rusqlite::Error> for HandlerError {
    fn from(err: rusqlite::Error) -> Self {
        Self::new("local_archive", err.to_string())
    }
}

fn wrap_outcome(result: HandlerResult) -> Value {
    match result {
        Ok(data) => wrap_live_result(Ok(data)),
        Err(err) => wrap_live_result(Err(error_envelope(err.code, &err.message))),
    }
}

/// Handles IPC channels owned by this domain spoke.
/// Returns `None` when the channel belongs elsewhere or is not yet migrated.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if channel == "mail:exportLocalMessage" {
        return dispatch_export_eml_with_transport(host, payload, &mut OfflineTransferTransport);
    }
    let window = host.window();
    if window == Window::Reader {
        let seed_acct = host
            .reader_seed()
            .and_then(|seed| seed["accountId"].as_str())
            .unwrap_or("");
        let seed_msg = host
            .reader_seed()
            .and_then(|seed| seed["messageId"].as_str())
            .unwrap_or("");
        if seed_acct.is_empty() || seed_msg.is_empty() {
            return matches!(channel, "mail:localFolders" | "mail:moveLocalMessage").then(|| {
                wrap_outcome(Err(HandlerError::new(
                    "invalid",
                    "Reader window is not bound.",
                )))
            });
        }
        return match channel {
            "mail:localFolders" => Some(wrap_outcome(handle_local_folders(host, payload))),
            "mail:moveLocalMessage" => {
                if seed_acct != ACCOUNT_ID
                    || payload["accountId"].as_str() != Some(ACCOUNT_ID)
                    || !reader_move_matches_seed(payload, seed_msg)
                {
                    return Some(wrap_outcome(Err(HandlerError::new(
                        "invalid",
                        "Action does not belong to this reader.",
                    ))));
                }
                Some(wrap_outcome(handle_move_local_message(host, payload)))
            }
            _ => None,
        };
    }
    if window != Window::Main {
        return None;
    }
    let result = match channel {
        "mail:mboxPick" => handle_pick(host, payload, import::Format::Mbox),
        "mail:emlPick" => handle_pick(host, payload, import::Format::Eml),
        "mail:mboxJobs" => handle_mbox_jobs(host),
        "mail:mboxStatus" => handle_mbox_status(host, payload),
        "mail:mboxStart" => handle_mbox_start(host, payload),
        "mail:mboxCancel" => handle_mbox_cancel(host, payload),
        "mail:mboxDiscard" => handle_mbox_discard(host, payload),
        "mail:manageLocalFolder" => handle_manage_local_folder(host, payload),
        "mail:transferToLocal" => {
            let mut offline = OfflineTransferTransport;
            handle_transfer_to_local(host, payload, &mut offline)
        }
        "mail:moveLocalMessage" => handle_move_local_message(host, payload),
        "mail:exportLocalMbox" => handle_export_local_mbox(host, payload),
        "mail:getIncompleteBodyTarget" => handle_incomplete_body_target(host, payload),
        _ => return None,
    };
    Some(wrap_outcome(result))
}

fn reader_move_matches_seed(payload: &Value, seed_msg: &str) -> bool {
    if let Some(items) = payload.get("items") {
        let Some(arr) = items.as_array() else {
            return false;
        };
        if arr.len() != 1 {
            return false;
        }
        if arr[0]["emailId"].as_str() != Some(seed_msg) {
            return false;
        }
        if let Some(extra) = payload
            .get("emailId")
            .or_else(|| payload.get("messageId"))
            .and_then(Value::as_str)
        {
            if extra != seed_msg {
                return false;
            }
        }
        return true;
    }
    payload["emailId"]
        .as_str()
        .or_else(|| payload["messageId"].as_str())
        == Some(seed_msg)
}

fn handle_local_folders(host: &dyn SpokeHost, payload: &Value) -> HandlerResult {
    if let Some(account) = payload.get("accountId").and_then(Value::as_str) {
        if !account.is_empty() && account != ACCOUNT_ID {
            return Err(HandlerError::new(
                "email-gone",
                "That local message does not belong to this mailbox.",
            ));
        }
    }
    let profile_dir = require_profile_dir(host)?;
    let Some(store) = LocalStore::open_readonly(&profile_dir)? else {
        return Ok(Value::Null);
    };
    Ok(store.account()?)
}

/// Dispatches `mail:transferToLocal` on `Window::Main` with a live transport backend.
/// Preserves strict `Window::Main`-only isolation (returns `None` for all other windows).
pub fn dispatch_transfer_to_local_with_transport(
    host: &mut dyn SpokeHost,
    payload: &Value,
    transport: &mut dyn TransferTransport,
) -> Option<Value> {
    if host.window() != Window::Main {
        return None;
    }
    Some(wrap_outcome(handle_transfer_to_local(
        host, payload, transport,
    )))
}

fn require_profile_dir(host: &dyn SpokeHost) -> Result<PathBuf, HandlerError> {
    host.profile_dir()
        .map(Path::to_path_buf)
        .ok_or_else(|| HandlerError::new("local_archive", "Profile directory is unavailable."))
}

fn emit_local_folders(host: &mut dyn SpokeHost, store: &LocalStore) {
    if let Ok(account) = store.account() {
        host.emit_event("mail:localFoldersUpdated", json!({ "account": account }));
        host.emit_event("mail:emailsUpdated", json!({ "accountId": ACCOUNT_ID }));
    }
}

fn handle_pick(host: &dyn SpokeHost, payload: &Value, format: import::Format) -> HandlerResult {
    let profile_dir = require_profile_dir(host)?;
    let eml = format == import::Format::Eml;
    if payload["cancelled"].as_bool() == Some(true) || payload["canceled"].as_bool() == Some(true) {
        return Ok(json!({ "cancelled": true }));
    }
    let raw_paths = payload.get("paths").or_else(|| payload.get("filePaths"));
    let Some(path_array) = raw_paths.and_then(Value::as_array) else {
        if raw_paths.is_none_or(Value::is_null) {
            return Ok(json!({ "cancelled": true }));
        }
        return Err(HandlerError::new(
            "mbox_files",
            format!(
                "Choose 1–20 {} files.",
                if eml { "EML" } else { "MBOX mailbox" }
            ),
        ));
    };

    let mut path_strings = Vec::with_capacity(path_array.len());
    let mut stamps = Vec::with_capacity(path_array.len());
    let mut candidates = Vec::with_capacity(path_array.len());
    for item in path_array {
        let Some(p) = item.as_str().filter(|s| !s.is_empty()) else {
            return Err(HandlerError::new(
                "mbox_read",
                "A selected file could not be inspected. Choose files that are still available.",
            ));
        };
        let path = Path::new(p);
        let (observed, stamp) = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                (import::ObservedFile::Regular(meta.len()), file_stamp(&meta))
            }
            Ok(_) => (import::ObservedFile::Other, String::new()),
            Err(_) => (import::ObservedFile::Unavailable, String::new()),
        };
        let canonical_str = fs::canonicalize(path)
            .map(|pb| pb.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_owned());
        path_strings.push((
            canonical_str,
            path.file_name()
                .map_or_else(|| p.to_owned(), |n| n.to_string_lossy().into_owned()),
            stamp,
        ));
        stamps.push(p.to_owned());
        candidates.push(import::Candidate {
            path: p.to_owned(),
            observed,
        });
    }

    let selected =
        import::select(format, &candidates).map_err(|err| map_import_select_error(err, eml))?;
    let mut files = Vec::with_capacity(selected.len());
    let mut seen_idx = HashSet::new();
    for (sel_path, size) in selected {
        if let Some(pos) = stamps.iter().position(|orig| orig == sel_path) {
            if seen_idx.insert(pos) {
                let (source, name, source_stamp) = path_strings[pos].clone();
                files.push(ImportFileRecord {
                    source,
                    name,
                    size,
                    source_stamp,
                    offset: 0,
                    snapshot: None,
                    processed: None,
                });
            }
        }
    }

    let store = LocalStore::open(&profile_dir)?;
    let job = ImportJobRecord {
        id: new_uuid(),
        status: "review".to_owned(),
        format: if eml { "eml".into() } else { "mbox".into() },
        destination: None,
        variant: None,
        files,
        imported: 0,
        skipped: 0,
        failed: 0,
        expunged: 0,
        detail: if eml {
            "Review the files and destination before importing."
        } else {
            "Review the files, format and destination before importing."
        }
        .to_owned(),
        errors: Vec::new(),
    };
    store.job_write(&job)?;
    Ok(public_job(&job, &profile_dir.join("mbox-imports")))
}

fn handle_mbox_jobs(host: &mut dyn SpokeHost) -> HandlerResult {
    let profile_dir = require_profile_dir(host)?;
    let store = LocalStore::open(&profile_dir)?;
    let canon_profile = canonical_dir_for_sqlite(&profile_dir)?;
    let root = profile_dir.join("mbox-imports");
    let (active_before, mut epoch_before, should_emit) = {
        let mut reg = import_registry();
        (
            reg.active_by_profile.get(&canon_profile).cloned(),
            reg.profile_epoch(&canon_profile),
            reg.pending_folder_emit.remove(&canon_profile),
        )
    };
    let mut emitted_folders = false;
    if should_emit {
        emit_local_folders(host, &store);
        emitted_folders = true;
    }

    let mut jobs = store.job_list()?;
    let mut out = Vec::with_capacity(jobs.len());
    for job in &mut jobs {
        if matches!(
            job.status.as_str(),
            "staging" | "verifying" | "importing"
        ) {
            if let Some(entry) = active_before.as_ref().filter(|e| e.job_id == job.id) {
                out.push(public_job_from_active(entry, &root));
                continue;
            }
            loop {
                let (active_now, epoch_now, emit_now) = {
                    let mut reg = import_registry();
                    (
                        reg.active_by_profile.get(&canon_profile).cloned(),
                        reg.profile_epoch(&canon_profile),
                        reg.pending_folder_emit.remove(&canon_profile),
                    )
                };
                if emit_now && !emitted_folders {
                    emit_local_folders(host, &store);
                    emitted_folders = true;
                }
                if let Some(entry) = active_now.as_ref().filter(|e| e.job_id == job.id) {
                    out.push(public_job_from_active(entry, &root));
                    break;
                }
                if epoch_now != epoch_before {
                    epoch_before = epoch_now;
                    *job = store.job_read(&job.id)?;
                    if !matches!(
                        job.status.as_str(),
                        "staging" | "verifying" | "importing"
                    ) {
                        out.push(public_job(job, &root));
                        break;
                    }
                    continue;
                }
                job.status = "interrupted".to_owned();
                job.detail = if job.format == "eml" {
                    "Import was interrupted. Continue starts with the next unprocessed file."
                } else {
                    "Import was interrupted. Continue verifies the saved snapshot before using its committed offset."
                }
                .to_owned();
                store.job_write(job)?;
                out.push(public_job(job, &root));
                break;
            }
        } else {
            if active_before.as_ref().is_some_and(|e| e.job_id == job.id) && !emitted_folders {
                emit_local_folders(host, &store);
                emitted_folders = true;
            }
            out.push(public_job(job, &root));
        }
    }
    Ok(Value::Array(out))
}

fn handle_mbox_status(host: &mut dyn SpokeHost, payload: &Value) -> HandlerResult {
    let profile_dir = require_profile_dir(host)?;
    let job_id = payload["jobId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HandlerError::new("local_archive", "That import is no longer available."))?;
    ensure_safe_path_shape(&profile_dir)?;
    let root = profile_dir.join("mbox-imports");
    if fs::symlink_metadata(&profile_dir).is_ok() {
        check_dir_no_symlink(&profile_dir)?;
        let canon_profile = canonical_dir_for_sqlite(&profile_dir)?;
        let active = {
            let reg = import_registry();
            reg.active_by_profile.get(&canon_profile).cloned()
        };
        if let Some(entry) = active.filter(|e| e.job_id == job_id) {
            return Ok(public_job_from_active(&entry, &root));
        }
    }

    let store = LocalStore::open(&profile_dir)?;
    let canon_profile = canonical_dir_for_sqlite(&profile_dir)?;
    let (active_check, mut epoch_before, should_emit) = {
        let mut reg = import_registry();
        (
            reg.active_by_profile.get(&canon_profile).cloned(),
            reg.profile_epoch(&canon_profile),
            reg.pending_folder_emit.remove(&canon_profile),
        )
    };
    let mut emitted_folders = false;
    if should_emit {
        emit_local_folders(host, &store);
        emitted_folders = true;
    }
    if let Some(entry) = active_check.filter(|e| e.job_id == job_id) {
        return Ok(public_job_from_active(&entry, &root));
    }

    let mut job = store.job_read(job_id)?;
    while matches!(job.status.as_str(), "staging" | "verifying" | "importing") {
        let (active_now, epoch_now, emit_now) = {
            let mut reg = import_registry();
            (
                reg.active_by_profile.get(&canon_profile).cloned(),
                reg.profile_epoch(&canon_profile),
                reg.pending_folder_emit.remove(&canon_profile),
            )
        };
        if emit_now && !emitted_folders {
            emit_local_folders(host, &store);
            emitted_folders = true;
        }
        if let Some(entry) = active_now.filter(|e| e.job_id == job_id) {
            return Ok(public_job_from_active(&entry, &root));
        }
        if epoch_now != epoch_before {
            epoch_before = epoch_now;
            job = store.job_read(job_id)?;
            continue;
        }
        job.status = "interrupted".to_owned();
        job.detail = "Import stopped before saving its final status. Counts reflect the last durable checkpoint. Check storage before continuing.".to_owned();
        store.job_write(&job)?;
        break;
    }
    Ok(public_job(&job, &root))
}

fn handle_mbox_start(host: &mut dyn SpokeHost, payload: &Value) -> HandlerResult {
    let profile_dir = require_profile_dir(host)?;
    let store = LocalStore::open(&profile_dir)?;
    let canon_profile = canonical_dir_for_sqlite(&profile_dir)?;
    let job_id = payload["jobId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HandlerError::new("local_archive", "That import is no longer available."))?;
    let mut job = store.job_read(job_id)?;

    if matches!(
        job.status.as_str(),
        "completed" | "completed_with_errors" | "discarded" | "discarding"
    ) {
        return Err(HandlerError::new(
            "mbox_finished",
            if job.status == "discarding" {
                "Snapshot removal has started. Finish removing it or select the original files for a new import."
            } else {
                "This job is finished. Select files again for a separate import."
            },
        ));
    }

    let format = parse_format(&job.format);
    let saved_target = job
        .destination
        .as_deref()
        .filter(|_| job.status != "review")
        .map(|dest| import::Target {
            destination: dest,
            variant: job.variant.as_deref().and_then(parse_variant),
        });
    let dest_arg = payload["folderId"].as_str();
    let var_arg = payload["variant"].as_str();
    let target =
        import::target(format, saved_target, dest_arg, var_arg).map_err(map_import_target_error)?;
    let destination = target.destination.to_owned();
    let variant = target.variant;

    store.ensure_folder(&destination)?;
    let root = profile_dir.join("mbox-imports");
    job.destination = Some(destination);
    job.variant = variant.map(|v| match v {
        import::Variant::Mboxrd => "mboxrd".to_owned(),
        import::Variant::Mboxo => "mboxo".to_owned(),
    });
    job.status = "staging".to_owned();
    job.detail = if format == import::Format::Eml {
        "Saving complete EML originals one file at a time.".to_owned()
    } else {
        "Making a private source snapshot. No messages from this file are acknowledged yet."
            .to_owned()
    };

    let active = {
        let mut reg = import_registry();
        if let Some(existing) = reg.active_by_profile.get(&canon_profile) {
            if existing.job_id == job_id {
                return Ok(public_job_from_active(existing, &root));
            }
            return Err(HandlerError::new(
                "mbox_busy",
                "Another import is already running. Wait for it to finish or stop it first.",
            ));
        }
        let active = Arc::new(ActiveImport::new(job.clone()));
        reg.active_by_profile
            .insert(canon_profile.clone(), Arc::clone(&active));
        reg.bump_epoch(&canon_profile);
        active
    };

    if let Err(err) = store.job_write(&job) {
        let mut reg = import_registry();
        reg.remove_if_matching(&canon_profile, &active);
        return Err(err.into());
    }
    drop(store);

    let response = public_job_with_runtime(&job, &root, true, 0, false);
    let thread_profile = profile_dir.clone();
    let thread_canon = canon_profile.clone();
    let thread_root = root;
    let thread_job = job.clone();
    let thread_active = Arc::clone(&active);
    if let Err(err) = std::thread::Builder::new()
        .name("morrow-mbox-import".to_owned())
        .spawn(move || {
            run_background_import(
                thread_profile,
                thread_canon,
                thread_root,
                thread_job,
                format,
                variant,
                thread_active,
            );
        })
    {
        let mut reg = import_registry();
        reg.remove_if_matching(&canon_profile, &active);
        drop(reg);
        if let Ok(store) = LocalStore::open(&profile_dir) {
            job.status = "failed".to_owned();
            job.detail = "Could not start the background import worker.".to_owned();
            let _ = store.job_write(&job);
        }
        return Err(HandlerError::new("mbox_import", err.to_string()));
    }

    Ok(response)
}

#[cfg(test)]
struct TestImportGate {
    entered_tx: std::sync::mpsc::Sender<()>,
    release_rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

#[cfg(test)]
fn test_import_gates(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<PathBuf, Arc<TestImportGate>>> {
    static GATES: std::sync::OnceLock<
        Mutex<std::collections::HashMap<PathBuf, Arc<TestImportGate>>>,
    > = std::sync::OnceLock::new();
    GATES
        .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

fn run_background_import(
    profile_dir: PathBuf,
    canon_profile: PathBuf,
    root: PathBuf,
    mut job: ImportJobRecord,
    format: import::Format,
    variant: Option<import::Variant>,
    active: Arc<ActiveImport>,
) {
    let mut guard = ActiveImportGuard::new(canon_profile.clone(), Arc::clone(&active));
    #[cfg(test)]
    let test_gate = test_import_gates().get(&canon_profile).cloned();
    #[cfg(test)]
    if let Some(gate) = test_gate {
        let _ = gate.entered_tx.send(());
        let _ = gate
            .release_rx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .recv_timeout(std::time::Duration::from_secs(30));
    }
    let Ok(mut store) = LocalStore::open(&profile_dir) else {
        return;
    };
    let run_outcome = if format == import::Format::Eml {
        run_eml_import(&mut store, &mut job, &active)
    } else {
        run_mbox_import(
            &mut store,
            &mut job,
            &root,
            variant.unwrap_or(import::Variant::Mboxrd),
            &active,
        )
    };

    match run_outcome {
        Ok(()) => {
            job.status = if job.failed > 0 {
                "completed_with_errors"
            } else {
                "completed"
            }
            .to_owned();
            job.detail = if job.failed > 0 {
                if format == import::Format::Eml {
                    "Finished with failed files. The source files were unchanged."
                } else {
                    "Finished with failed entries. Their bytes remain in the retained source snapshots; review the error offsets."
                }
            } else {
                "Import complete. Local messages and attachments are saved; sources were unchanged."
            }
            .to_owned();
            let _ = store.job_write(&job);
        }
        Err(err) => {
            if let Ok(latest) = store.job_read(&job.id) {
                job = latest;
            }
            job.status = match err.code {
                "mbox_cancelled" => "cancelled",
                "mbox_budget" => "paused",
                _ => "failed",
            }
            .to_owned();
            job.detail = if err.code.starts_with("mbox_") {
                err.message
            } else if format == import::Format::Eml {
                "Storage or read failed. Continue to retry from the last durable file boundary; original files must still be available.".to_owned()
            } else {
                "Storage or read failed. Keep the archive and snapshots. Continue verifies durable progress before retrying.".to_owned()
            };
            let _ = store.job_write(&job);
        }
    }

    drop(store);
    guard.finish();
}

fn handle_mbox_cancel(host: &dyn SpokeHost, payload: &Value) -> HandlerResult {
    let profile_dir = require_profile_dir(host)?;
    let job_id = payload["jobId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HandlerError::new("local_archive", "That import is no longer available."))?;
    ensure_safe_path_shape(&profile_dir)?;
    let root = profile_dir.join("mbox-imports");
    if fs::symlink_metadata(&profile_dir).is_ok() {
        check_dir_no_symlink(&profile_dir)?;
        let canon_profile = canonical_dir_for_sqlite(&profile_dir)?;
        let active = {
            let reg = import_registry();
            reg.active_by_profile.get(&canon_profile).cloned()
        };
        if let Some(entry) = active.filter(|e| e.job_id == job_id) {
            entry.request_cancel();
            return Ok(public_job_from_active(&entry, &root));
        }
    }

    let store = LocalStore::open(&profile_dir)?;
    let canon_profile = canonical_dir_for_sqlite(&profile_dir)?;
    let (active_check, mut epoch_before) = {
        let reg = import_registry();
        (
            reg.active_by_profile.get(&canon_profile).cloned(),
            reg.profile_epoch(&canon_profile),
        )
    };
    if let Some(entry) = active_check.filter(|e| e.job_id == job_id) {
        entry.request_cancel();
        return Ok(public_job_from_active(&entry, &root));
    }

    let mut job = store.job_read(job_id)?;
    while matches!(
        job.status.as_str(),
        "staging" | "verifying" | "importing" | "paused" | "interrupted"
    ) {
        let (active_now, epoch_now) = {
            let reg = import_registry();
            (
                reg.active_by_profile.get(&canon_profile).cloned(),
                reg.profile_epoch(&canon_profile),
            )
        };
        if let Some(entry) = active_now.filter(|e| e.job_id == job_id) {
            entry.request_cancel();
            return Ok(public_job_from_active(&entry, &root));
        }
        if epoch_now != epoch_before {
            epoch_before = epoch_now;
            job = store.job_read(job_id)?;
            continue;
        }
        job.status = "cancelled".to_owned();
        job.detail = "Import cancelled. Previously committed messages were retained.".to_owned();
        store.job_write(&job)?;
        break;
    }
    Ok(public_job(&job, &root))
}

fn handle_mbox_discard(host: &dyn SpokeHost, payload: &Value) -> HandlerResult {
    if payload["confirmed"].as_bool() != Some(true) {
        return Err(HandlerError::new(
            "confirmation_required",
            "Review removal of private import snapshots first. Local messages and original sources are retained.",
        ));
    }
    let profile_dir = require_profile_dir(host)?;
    let store = LocalStore::open(&profile_dir)?;
    let canon_profile = canonical_dir_for_sqlite(&profile_dir)?;
    let job_id = payload["jobId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HandlerError::new("local_archive", "That import is no longer available."))?;
    {
        let reg = import_registry();
        if reg
            .active_by_profile
            .get(&canon_profile)
            .is_some_and(|entry| entry.job_id == job_id)
        {
            return Err(HandlerError::new(
                "mbox_busy",
                "Stop the running import before removing its snapshots.",
            ));
        }
    }
    let mut job = store.job_read(job_id)?;
    if job.format == "eml" {
        return Err(HandlerError::new(
            "mbox_format",
            "EML import does not create private snapshots.",
        ));
    }
    let root = profile_dir.join("mbox-imports");
    if job.status == "discarded" {
        return Ok(public_job(&job, &root));
    }
    job.status = "discarding".to_owned();
    job.detail =
        "Snapshot removal started. If it was interrupted, choose Remove snapshots again to finish."
            .to_owned();
    store.job_write(&job)?;

    if !is_valid_job_id(&job.id) {
        return Err(HandlerError::new(
            "mbox_discard",
            "Invalid import job identifier.",
        ));
    }
    if fs::symlink_metadata(&root).is_ok() {
        check_dir_no_symlink(&root)?;
        let job_dir = root.join(&job.id);
        if fs::symlink_metadata(&job_dir).is_ok() {
            check_dir_no_symlink(&job_dir)?;
            fs::remove_dir_all(&job_dir)
                .map_err(|e| HandlerError::new("mbox_discard", e.to_string()))?;
        }
        sync_dir(&root);
    }
    job.status = "discarded".to_owned();
    job.detail =
        "Private import snapshots removed. Local messages and original source files were retained."
            .to_owned();
    store.job_write(&job)?;
    Ok(public_job(&job, &root))
}

fn handle_manage_local_folder(host: &mut dyn SpokeHost, payload: &Value) -> HandlerResult {
    let profile_dir = require_profile_dir(host)?;
    let mut store = LocalStore::open(&profile_dir)?;
    let action = payload["action"].as_str().unwrap_or("");
    let result = store.manage_folder(
        action,
        payload["folderId"].as_str(),
        payload["parentId"].as_str(),
        payload["name"].as_str(),
    )?;
    emit_local_folders(host, &store);
    Ok(result)
}

fn handle_move_local_message(host: &mut dyn SpokeHost, payload: &Value) -> HandlerResult {
    let mode = payload["mode"].as_str().unwrap_or("");
    if !matches!(mode, "copy" | "move") {
        return Err(HandlerError::new("invalid", "Choose Copy or Move locally."));
    }
    if payload["accountId"].as_str() != Some(ACCOUNT_ID) {
        return Err(HandlerError::new("invalid", "Choose Local Folders."));
    }
    let destination = payload["folderId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HandlerError::new(
                "local_archive",
                "That local folder is no longer available. Choose a folder again.",
            )
        })?;
    let ids = if let Some(items) = payload.get("items").and_then(Value::as_array) {
        items
            .iter()
            .filter_map(|item| item["emailId"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    } else if let Some(single) = payload["emailId"]
        .as_str()
        .or_else(|| payload["messageId"].as_str())
    {
        vec![single.to_owned()]
    } else {
        Vec::new()
    };
    if ids.is_empty() || ids.len() > 200 || ids.iter().any(|id| !id.starts_with("local-message:")) {
        return Err(HandlerError::new(
            "invalid",
            "Choose up to 200 local messages.",
        ));
    }

    let profile_dir = require_profile_dir(host)?;
    let mut store = LocalStore::open(&profile_dir)?;
    let result = store.move_or_copy_messages(mode, destination, &ids)?;
    emit_local_folders(host, &store);
    Ok(result)
}

fn handle_transfer_to_local(
    host: &mut dyn SpokeHost,
    payload: &Value,
    transport: &mut dyn TransferTransport,
) -> HandlerResult {
    let mode = payload["mode"].as_str().unwrap_or("");
    if !matches!(mode, "copy" | "move") {
        return Err(HandlerError::new(
            "invalid",
            "Choose Copy or Move to Local Folders.",
        ));
    }
    let account_id = payload["accountId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HandlerError::new(
                "email-gone",
                "That server message is no longer in this mailbox.",
            )
        })?;
    let email_id = payload["emailId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HandlerError::new(
                "email-gone",
                "That server message is no longer in this mailbox.",
            )
        })?;
    let destination = payload["folderId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HandlerError::new(
                "local_archive",
                "That local folder is no longer available. Choose a folder again.",
            )
        })?;

    let profile_dir = require_profile_dir(host)?;
    let (source, source_key, resolved_gmail_id) = with_mail_read_if_present(host, |mail_db| {
        Ok((|| -> Result<_, HandlerError> {
            let source = lookup_transfer_source(mail_db, account_id, email_id)?;
            let source_key = compute_transfer_source_key(mail_db, &source)?;
            let resolved_gmail_id = resolve_transfer_gmail_id(mail_db, &source)?;
            Ok((source, source_key, resolved_gmail_id))
        })())
    })
    .map_err(|err| {
        if matches!(
            err.code,
            "local_archive"
                | "mail_shutdown"
                | "mail_closed"
                | "mail_cancelled"
                | "mail_sidecar"
                | "mail_journal"
        ) {
            err
        } else {
            HandlerError::new(
                "email-gone",
                "That server message is no longer in this mailbox.",
            )
        }
    })?
    .ok_or_else(|| {
        HandlerError::new(
            "email-gone",
            "That server message is no longer in this mailbox.",
        )
    })??;
    let move_mode = mode == "move";

    let (prior_source, mut receipt, mut mutated) = {
        let mut store = LocalStore::open(&profile_dir)?;
        store.ensure_folder(destination)?;
        let prior_source = store.source_receipt(&source_key)?;
        let mut saved = store.receipt(&source_key, destination)?;
        let mut mutated = false;
        if saved.is_none() {
            if let Some(prior) = &prior_source {
                let raw = store.raw(&prior.message_id)?;
                let archive = parse_archive(
                    &raw,
                    &SourceHint {
                        date: source.date_iso.clone(),
                        date_source: source.date_source.clone().unwrap_or_default(),
                        folder_id: source.folder_path.clone(),
                        account_email: source.account_email.clone(),
                        replied: source.replied,
                        forwarded: source.forwarded,
                        imported_from_mbox: false,
                    },
                )
                .map_err(|e| HandlerError::new(e.code, e.message))?;
                saved = Some(store.save_message(
                    &source_key,
                    destination,
                    &archive,
                    source.unread,
                    source.starred,
                    None,
                )?);
                mutated = true;
            }
        }
        if let Some(existing) = saved {
            store.verify_in_folder(&existing.message_id, destination)?;
            (prior_source, Some(existing), mutated)
        } else {
            (prior_source, None, mutated)
        }
    };

    if receipt.is_none() {
        let max_bytes = if source.mail_transport == "gmail_api" {
            35 * 1024 * 1024
        } else {
            64 * 1024 * 1024
        };
        let raw = transport
            .fetch_raw(&TransferFetchRequest {
                account_id: source.account_id.clone(),
                folder_path: source.folder_path.clone(),
                uid: source.uid,
                uid_validity: source.uid_validity,
                gmail_id: resolved_gmail_id.clone(),
                max_bytes,
            })
            .map_err(|err| match err {
                TransferFetchError::Offline => HandlerError::new(
                    "local_copy",
                    "This server message cannot be downloaded offline. Connect to the mail server or copy while online.",
                ),
                TransferFetchError::Failed { code, message } => HandlerError::new(code, message),
            })?;
        let archive = parse_archive(
            &raw,
            &SourceHint {
                date: source.date_iso.clone(),
                date_source: source.date_source.clone().unwrap_or_default(),
                folder_id: source.folder_path.clone(),
                account_email: source.account_email.clone(),
                replied: source.replied,
                forwarded: source.forwarded,
                imported_from_mbox: false,
            },
        )
        .map_err(|e| HandlerError::new(e.code, e.message))?;
        let mut store = LocalStore::open(&profile_dir)?;
        let saved = store.save_message(
            &source_key,
            destination,
            &archive,
            source.unread,
            source.starred,
            None,
        )?;
        store.verify_in_folder(&saved.message_id, destination)?;
        receipt = Some(saved);
        mutated = true;
    }

    let mut receipt = receipt.unwrap();
    {
        let store = LocalStore::open(&profile_dir)?;
        store.verify_in_folder(&receipt.message_id, destination)?;
        if move_mode {
            if let Some(prior) = &prior_source {
                if matches!(prior.status.as_str(), "moved" | "remote_unknown")
                    && receipt.status != prior.status
                {
                    receipt = store.set_receipt(
                        &source_key,
                        destination,
                        &prior.status,
                        &prior.detail,
                    )?;
                    mutated = true;
                }
            }
        }
        if !move_mode || matches!(receipt.status.as_str(), "moved" | "remote_unknown") {
            if mutated {
                emit_local_folders(host, &store);
            }
            return Ok(json!({
                "localId": receipt.message_id,
                "status": receipt.status,
                "detail": receipt.detail,
            }));
        }
        // Persist remote_unknown BEFORE network mutation so an interrupted move never auto-retries.
        store.set_receipt(
            &source_key,
            destination,
            "remote_unknown",
            "Removing source message/label on server; check the mailbox before retrying if interrupted.",
        )?;
    }

    let outcome = transport.remove_source(&TransferRemoveRequest {
        account_id: source.account_id.clone(),
        email_id: email_id.to_owned(),
        folder_path: source.folder_path.clone(),
        uid: source.uid,
        uid_validity: source.uid_validity,
        gmail_id: resolved_gmail_id,
        rfc_message_id: source.rfc_message_id.clone(),
        source_key: source_key.clone(),
    });

    let store = LocalStore::open(&profile_dir)?;
    match outcome {
        TransferRemoveOutcome::Removed {
            cache_refresh_pending,
            detail,
        } => {
            let updated = store.set_receipt(&source_key, destination, "moved", &detail)?;
            emit_local_folders(host, &store);
            host.emit_event(
                "mail:emailsUpdated",
                json!({ "accountId": source.account_id }),
            );
            Ok(json!({
                "localId": updated.message_id,
                "status": updated.status,
                "cacheRefreshPending": cache_refresh_pending,
                "detail": updated.detail,
            }))
        }
        TransferRemoveOutcome::NotRemoved { detail } => {
            let updated = store.set_receipt(&source_key, destination, "remote_failed", &detail)?;
            emit_local_folders(host, &store);
            Ok(json!({
                "localId": updated.message_id,
                "status": updated.status,
                "detail": updated.detail,
            }))
        }
        TransferRemoveOutcome::Unknown { detail } => {
            let updated = store.set_receipt(&source_key, destination, "remote_unknown", &detail)?;
            emit_local_folders(host, &store);
            Ok(json!({
                "localId": updated.message_id,
                "status": updated.status,
                "detail": updated.detail,
            }))
        }
    }
}

const EML_REVEAL_TTL: Duration = Duration::from_secs(300);
const EML_BATCH_TTL: Duration = Duration::from_secs(1800);

#[derive(Clone, PartialEq, Eq)]
struct EmlScope {
    profile: PathBuf,
    window: Window,
    document: Option<DocumentId>,
}

struct EmlEntry<T> {
    id: String,
    scope: EmlScope,
    issued: Instant,
    value: T,
}

fn eml_entry<T>(
    entries: &mut VecDeque<EmlEntry<T>>,
    ttl: Duration,
    scope: &EmlScope,
    id: &Value,
) -> Option<usize> {
    let id = id.as_str()?;
    entries.retain(|entry| entry.issued.elapsed() < ttl);
    entries
        .iter()
        .position(|entry| entry.id == id && entry.scope == *scope)
}

#[derive(Clone)]
struct EmlItem {
    account_id: String,
    email_id: String,
    account_label: String,
    subject: String,
    from: String,
    date: Option<String>,
    cached_size: Option<usize>,
    max_bytes: usize,
}

impl EmlItem {
    fn review(&self, index: usize) -> Value {
        json!({
            "index": index, "accountId": self.account_id, "accountLabel": self.account_label,
            "emailId": self.email_id, "subject": self.subject, "from": self.from, "date": self.date,
            "cachedSize": self.cached_size, "maxBytes": self.max_bytes,
            "proposedFilename": format!("{}.eml", export::sanitize_eml_stem(&self.subject)),
        })
    }
}

struct BatchEmlSession {
    items: Vec<EmlItem>,
    directory: Option<PathBuf>,
}

static EML_BATCHES: Mutex<VecDeque<EmlEntry<BatchEmlSession>>> = Mutex::new(VecDeque::new());
static EML_REVEALS: Mutex<VecDeque<EmlEntry<PathBuf>>> = Mutex::new(VecDeque::new());

fn remember_eml<T>(
    registry: &Mutex<VecDeque<EmlEntry<T>>>,
    capacity: usize,
    ttl: Duration,
    scope: &EmlScope,
    value: T,
) -> String {
    let mut entries = registry.lock().unwrap_or_else(|p| p.into_inner());
    entries.retain(|entry| entry.issued.elapsed() < ttl);
    if entries.len() >= capacity {
        entries.pop_front();
    }
    let id = new_uuid();
    entries.push_back(EmlEntry {
        id: id.clone(),
        scope: scope.clone(),
        issued: Instant::now(),
        value,
    });
    id
}

fn eml_error(message: impl Into<String>) -> HandlerError {
    HandlerError::new("local_export", message)
}

fn eml_ids(payload: &Value, default_local: bool) -> Result<(&str, &str), HandlerError> {
    let account = match payload.get("accountId") {
        None if default_local => Some(ACCOUNT_ID),
        Some(account) => account.as_str().filter(|id| !id.is_empty()),
        None => None,
    };
    account
        .zip(payload["emailId"].as_str().filter(|id| !id.is_empty()))
        .ok_or_else(|| eml_error("That message is no longer available."))
}

pub fn dispatch_export_eml_with_transport(
    host: &mut dyn SpokeHost,
    payload: &Value,
    transport: &mut dyn TransferTransport,
) -> Option<Value> {
    let window = host.window();
    if !matches!(window, Window::Main | Window::Reader) {
        return None;
    }
    let action = payload
        .get("action")
        .map_or(Some("saveSingle"), Value::as_str);
    if window == Window::Reader {
        match action {
            Some("saveSingle") => {
                let matches_seed = eml_ids(payload, true).is_ok_and(|(account, email)| {
                    host.reader_seed().is_some_and(|seed| {
                        seed["accountId"].as_str() == Some(account)
                            && seed["messageId"].as_str() == Some(email)
                    })
                });
                if !matches_seed {
                    return Some(json!({ "error": "Unknown message" }));
                }
            }
            Some("reveal") => {}
            _ => return None,
        }
    }
    Some(wrap_outcome(require_profile_dir(host).and_then(
        |profile| {
            let scope = EmlScope {
                profile,
                window,
                document: transport.export_document(),
            };
            match action {
                Some("saveSingle") => handle_save_eml(host, &scope, payload, transport),
                Some("reviewBatch") => handle_review_eml_batch(host, &scope, payload, transport),
                Some("chooseBatchFolder" | "exportBatchItem") => handle_eml_batch(
                    host,
                    &scope,
                    payload,
                    action == Some("chooseBatchFolder"),
                    transport,
                ),
                Some("reveal") => handle_reveal_eml(&scope, payload, transport),
                _ => Err(eml_error("Unknown EML export action.")),
            }
        },
    )))
}

fn load_eml_item(
    host: &dyn SpokeHost,
    profile: &Path,
    account: &str,
    email: &str,
    transport: &dyn TransferTransport,
) -> Result<EmlItem, HandlerError> {
    let (account_label, subject, from, date, cached_size, max_bytes) = if account == ACCOUNT_ID {
        let original = LocalStore::open_readonly(profile)?
            .filter(|_| email.starts_with("local-message:"))
            .ok_or_else(|| eml_error("That local message is no longer available."))?
            .original_metadata(email)?
            .ok_or_else(|| eml_error("That local message is no longer available."))?;
        (
            "Local Folders".to_owned(),
            original.subject,
            original.from,
            original.date,
            Some(original.size),
            RAW_LIMIT,
        )
    } else {
        with_eml_mail_read(host, profile, transport, |db| {
            let source = lookup_transfer_source(db, account, email)?;
            let (label, subject, from): (String, String, String) = db.query_row(
                "SELECT COALESCE(NULLIF(a.label, ''), a.email), m.subject, m.from_addr
                 FROM messages m JOIN accounts a ON a.id = m.account_id
                 WHERE m.id = ?1 AND a.id = ?2",
                params![email, account],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let max_bytes = transfer_eml_limit(&source);
            Ok((label, subject, from, source.date_iso, None, max_bytes))
        })?
    };
    Ok(EmlItem {
        account_id: account.to_owned(),
        email_id: email.to_owned(),
        account_label,
        subject,
        from,
        date,
        cached_size,
        max_bytes,
    })
}

fn with_eml_mail_read<T, F>(
    host: &dyn SpokeHost,
    profile: &Path,
    transport: &dyn TransferTransport,
    f: F,
) -> Result<T, HandlerError>
where
    F: FnOnce(&Connection) -> Result<T, HandlerError>,
{
    let safe_dir = verify_sqlite_sidecars(
        profile,
        "mail.sqlite",
        SqliteSidecarMode::LiveSqlite,
        DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    )
    .map_err(|err| match err.code {
        "mail_sidecar" | "mail_journal" => HandlerError::new(err.code, err.message),
        _ => eml_error(err.message),
    })?;
    transport.verify_regular_dir(&safe_dir).map_err(eml_error)?;
    let path = safe_dir.join("mail.sqlite");
    if path.exists() {
        check_eml_path(&path, None, transport)?;
    }
    with_mail_read_if_present(host, f)?
        .ok_or_else(|| eml_error("That server message is no longer available."))
}

fn transfer_eml_limit(source: &TransferSourceRow) -> usize {
    if source.mail_transport == "gmail_api" {
        35 * 1024 * 1024
    } else {
        64 * 1024 * 1024
    }
}

fn fetch_eml(
    host: &dyn SpokeHost,
    profile: &Path,
    account: &str,
    email: &str,
    transport: &mut dyn TransferTransport,
) -> Result<Vec<u8>, HandlerError> {
    let (raw, max_bytes, hint) = if account == ACCOUNT_ID {
        if !email.starts_with("local-message:") {
            return Err(eml_error("That local message is no longer available."));
        }
        let store = LocalStore::open_readonly(profile)?
            .ok_or_else(|| eml_error("That local message is no longer available."))?;
        let meta = store
            .original_metadata(email)?
            .ok_or_else(|| eml_error("That local message is no longer available."))?;
        if meta.size > RAW_LIMIT {
            return Err(eml_error(
                "Original EML exceeds the 64 MiB Local Folders limit.",
            ));
        }
        (store.raw(email)?, RAW_LIMIT, SourceHint::default())
    } else {
        let (source, gmail_id) = with_eml_mail_read(host, profile, transport, |db| {
            let source = lookup_transfer_source(db, account, email)?;
            let gmail_id = resolve_transfer_gmail_id(db, &source)?;
            Ok((source, gmail_id))
        })?;
        let max_bytes = transfer_eml_limit(&source);
        let raw = transport
            .fetch_raw(&TransferFetchRequest {
                account_id: source.account_id,
                folder_path: source.folder_path.clone(),
                uid: source.uid,
                uid_validity: source.uid_validity,
                gmail_id,
                max_bytes,
            })
            .map_err(|err| match err {
                TransferFetchError::Offline => {
                    eml_error("Connect to the mailbox to download the original EML.")
                }
                TransferFetchError::Failed { code, message } => HandlerError::new(code, message),
            })?;
        (
            raw,
            max_bytes,
            SourceHint {
                date: source.date_iso,
                date_source: source.date_source.unwrap_or_default(),
                folder_id: source.folder_path,
                account_email: source.account_email,
                replied: source.replied,
                forwarded: source.forwarded,
                imported_from_mbox: false,
            },
        )
    };
    if raw.len() > max_bytes {
        return Err(eml_error(format!(
            "Original EML exceeds the {} MiB limit.",
            max_bytes / (1024 * 1024)
        )));
    }
    if !recognize_eml_headers(&raw, true) {
        return Err(eml_error("A complete original MIME message is required."));
    }
    parse_archive(&raw, &hint).map_err(|e| HandlerError::new(e.code, e.message))?;
    Ok(raw)
}

fn handle_review_eml_batch(
    host: &dyn SpokeHost,
    scope: &EmlScope,
    payload: &Value,
    transport: &dyn TransferTransport,
) -> HandlerResult {
    let selection = payload["items"]
        .as_array()
        .filter(|items| (2..=50).contains(&items.len()))
        .ok_or_else(|| eml_error("Select between 2 and 50 messages to export."))?;
    let mut seen = HashSet::new();
    let items = selection
        .iter()
        .map(|item| {
            let (account, email) = eml_ids(item, false)?;
            if !seen.insert((account, email)) {
                return Err(eml_error("The selected messages must be unique."));
            }
            load_eml_item(host, &scope.profile, account, email, transport)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let total: usize = items.iter().filter_map(|item| item.cached_size).sum();
    let review: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(index, item)| item.review(index))
        .collect();
    let session_id = remember_eml(
        &EML_BATCHES,
        4,
        EML_BATCH_TTL,
        scope,
        BatchEmlSession {
            items,
            directory: None,
        },
    );
    Ok(json!({ "sessionId": session_id, "items": review, "totalKnownBytes": total }))
}

fn handle_eml_batch(
    host: &dyn SpokeHost,
    scope: &EmlScope,
    payload: &Value,
    choose_folder: bool,
    transport: &mut dyn TransferTransport,
) -> HandlerResult {
    if choose_folder && eml_cancelled(payload) {
        return Ok(json!({ "cancelled": true }));
    }
    let (directory, index, item) = {
        let mut entries = EML_BATCHES.lock().unwrap_or_else(|p| p.into_inner());
        let pos = eml_entry(&mut entries, EML_BATCH_TTL, scope, &payload["sessionId"])
            .ok_or_else(|| eml_error("This export review expired. Review the selection again."))?;
        let entry = entries.remove(pos).unwrap();
        entries.push_back(entry);
        let session = &mut entries.back_mut().unwrap().value;
        if choose_folder {
            let directory = Path::new(
                payload["directory"]
                    .as_str()
                    .ok_or_else(|| eml_error("Choose an export folder first."))?,
            );
            verify_eml_dir(directory, transport)?;
            session.directory = Some(directory.to_owned());
            return Ok(json!({ "ready": true, "directory": directory }));
        }
        let directory = session
            .directory
            .clone()
            .ok_or_else(|| eml_error("Choose an export folder first."))?;
        let index = payload["index"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|i| *i < session.items.len())
            .ok_or_else(|| eml_error("Unknown export item."))?;
        (directory, index, session.items[index].clone())
    };
    let raw = fetch_eml(host, &scope.profile, &item.account_id, &item.email_id, transport)?;
    let path = write_eml_batch_item(
        &directory,
        &export::sanitize_eml_stem(&item.subject),
        &raw,
        transport,
    )?;
    let token = remember_eml(&EML_REVEALS, 32, EML_REVEAL_TTL, scope, path.clone());
    Ok(json!({
        "index": index, "status": "saved", "filename": path.file_name().and_then(|s| s.to_str()),
        "bytes": raw.len(), "path": path, "savedLocation": eml_location(token),
    }))
}

fn eml_location(token: String) -> Value {
    json!({ "token": token, "expiresInMs": EML_REVEAL_TTL.as_millis() })
}

fn handle_reveal_eml(
    scope: &EmlScope,
    payload: &Value,
    transport: &dyn TransferTransport,
) -> HandlerResult {
    let unavailable = || {
        eml_error("This save location is no longer available. The file may have moved or changed.")
    };
    let path = {
        let mut entries = EML_REVEALS.lock().unwrap_or_else(|p| p.into_inner());
        let pos = eml_entry(&mut entries, EML_REVEAL_TTL, scope, &payload["token"])
            .ok_or_else(unavailable)?;
        let entry = entries.remove(pos).unwrap();
        let path = entry.value.clone();
        entries.push_back(entry);
        path
    };
    verify_eml_dir(path.parent().ok_or_else(unavailable)?, transport).map_err(|_| unavailable())?;
    check_eml_path(&path, None, transport).map_err(|_| unavailable())?;
    Ok(json!({ "revealed": true }))
}

fn is_eml_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x0400 != 0 {
            // FILE_ATTRIBUTE_REPARSE_POINT
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn verify_dir_ancestors_no_symlink(directory: &Path) -> Result<(), String> {
    for ancestor in directory.ancestors().filter(|path| path.is_absolute()) {
        check_dir_no_symlink(ancestor)
            .map_err(|_| "Refusing to write inside a symbolic link directory.".to_owned())?;
        #[cfg(windows)]
        if is_eml_link(&fs::symlink_metadata(ancestor).map_err(|e| e.to_string())?) {
            return Err("Refusing to write inside a symbolic link directory.".to_owned());
        }
    }
    Ok(())
}

fn verify_eml_dir(directory: &Path, transport: &dyn TransferTransport) -> Result<(), HandlerError> {
    ensure_safe_path_shape(directory)?;
    verify_dir_ancestors_no_symlink(directory).map_err(eml_error)?;
    transport.verify_regular_dir(directory).map_err(eml_error)
}

fn check_eml_file(file: &File) -> Result<(), HandlerError> {
    let metadata = file.metadata().map_err(|e| eml_error(e.to_string()))?;
    check_regular_single_link(&metadata)?;
    if is_eml_link(&metadata) {
        return Err(eml_error("Refusing to use a symbolic or hard link."));
    }
    Ok(())
}

fn eml_nofollow(options: &mut OpenOptions) {
    apply_o_nofollow(options);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
}

fn check_eml_path(
    path: &Path,
    expected_size: Option<u64>,
    transport: &dyn TransferTransport,
) -> Result<(), HandlerError> {
    let meta = fs::symlink_metadata(path).map_err(|e| eml_error(e.to_string()))?;
    check_regular_single_link(&meta)?;
    if is_eml_link(&meta) {
        return Err(eml_error("Refusing to use a symbolic or hard link."));
    }
    if expected_size.is_some_and(|size| size != meta.len()) {
        return Err(eml_error("The saved message file changed."));
    }
    transport
        .verify_regular_single_link(path, expected_size)
        .map_err(eml_error)
}

struct UnlinkOnErrorGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl Drop for UnlinkOnErrorGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(self.path);
        }
    }
}

fn write_eml_batch_item(
    directory: &Path,
    stem: &str,
    raw: &[u8],
    transport: &dyn TransferTransport,
) -> Result<PathBuf, HandlerError> {
    verify_eml_dir(directory, transport)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    eml_nofollow(&mut options);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    for attempt in 0..=999 {
        let filename = if attempt == 0 {
            format!("{stem}.eml")
        } else {
            format!("{stem} ({attempt}).eml")
        };
        let path = directory.join(filename);
        let has_collision = || match fs::symlink_metadata(&path) {
            Ok(meta) if is_eml_link(&meta) => Err(eml_error(
                "Refusing to write where a symbolic link exists in the destination folder.",
            )),
            Ok(_) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(eml_error(err.to_string())),
        };
        if has_collision()? {
            continue;
        }
        let mut file = match options.open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                has_collision()?;
                continue;
            }
            Err(err) => return Err(eml_error(err.to_string())),
        };
        let mut cleanup = UnlinkOnErrorGuard {
            path: &path,
            armed: true,
        };
        let result = check_eml_file(&file).and_then(|()| {
            file.write_all(raw)
                .and_then(|()| file.sync_all())
                .map_err(|e| eml_error(e.to_string()))
        });
        drop(file);
        result?;
        verify_eml_dir(directory, transport)?;
        check_eml_path(&path, Some(raw.len() as u64), transport)?;
        cleanup.armed = false;
        drop(cleanup);
        sync_dir(directory);
        return Ok(path);
    }
    Err(eml_error(
        "This folder has too many files with the same message name. Choose another folder.",
    ))
}

fn eml_cancelled(payload: &Value) -> bool {
    payload["cancelled"].as_bool() == Some(true) || payload["canceled"].as_bool() == Some(true)
}

fn create_private_staged_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

fn handle_save_eml(
    host: &dyn SpokeHost,
    scope: &EmlScope,
    payload: &Value,
    transport: &mut dyn TransferTransport,
) -> HandlerResult {
    let (account, email) = eml_ids(payload, true)?;
    let dest = payload
        .get("filePath")
        .or_else(|| payload.get("destination"))
        .or_else(|| payload.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let Some(dest_path) = dest.filter(|_| !eml_cancelled(payload)) else {
        return Ok(json!({ "cancelled": true }));
    };
    let raw = fetch_eml(host, &scope.profile, account, email, transport)?;

    let target = Path::new(dest_path);
    ensure_safe_path_shape(target).map_err(|_| {
        HandlerError::new(
            "local_export",
            "The message could not be saved safely to that destination.",
        )
    })?;
    let parent = target.parent().ok_or_else(|| {
        HandlerError::new(
            "local_export",
            "The message could not be saved safely to that destination.",
        )
    })?;
    verify_eml_dir(parent, transport)?;
    let check_target_safe = || -> Result<(), HandlerError> {
        match fs::symlink_metadata(target) {
            Ok(_) => check_eml_path(target, None, transport)
                .map_err(|_| {
                    HandlerError::new(
                        "local_export",
                        "Refusing to write to a symbolic or hard link.",
                    )
                })
                .and_then(|()| {
                    Err(HandlerError::new(
                        "local_export",
                        "That destination already exists. Choose a new filename.",
                    ))
                }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(HandlerError::new("local_export", err.to_string())),
        }
    };
    check_target_safe()?;

    let staged_dir = parent.join(format!(".morrow-eml-{}", new_uuid()));
    create_private_staged_dir(&staged_dir)
        .map_err(|e| HandlerError::new("local_export", e.to_string()))?;
    let _cleanup = StagedDirGuard(staged_dir.clone());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| HandlerError::new("local_export", e.to_string()))?;
    }
    let temp_archive = staged_dir.join("message.eml");

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    eml_nofollow(&mut opts);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&temp_archive)
        .map_err(|e| HandlerError::new("local_export", e.to_string()))?;
    check_eml_file(&file)?;
    file.write_all(&raw)
        .and_then(|()| file.sync_all())
        .map_err(|e| HandlerError::new("local_export", e.to_string()))?;
    drop(file);
    verify_eml_dir(parent, transport)?;
    transport
        .verify_regular_dir(&staged_dir)
        .map_err(eml_error)?;
    check_eml_path(&temp_archive, Some(raw.len() as u64), transport)?;

    check_target_safe()?;
    match fs::hard_link(&temp_archive, target) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(HandlerError::new(
                "local_export",
                "That destination already exists. Choose a new filename.",
            ));
        }
        Err(err) => return Err(HandlerError::new("local_export", err.to_string())),
    }
    sync_dir(parent);
    let token = remember_eml(&EML_REVEALS, 32, EML_REVEAL_TTL, scope, target.to_owned());
    Ok(json!({
        "saved": true, "filename": target.file_name().and_then(|s| s.to_str()),
        "path": target, "savedLocation": eml_location(token),
    }))
}

fn handle_export_local_mbox(host: &dyn SpokeHost, payload: &Value) -> HandlerResult {
    if payload["accountId"].as_str() != Some(ACCOUNT_ID) {
        return Err(HandlerError::new(
            "invalid",
            "Choose messages from Local Folders.",
        ));
    }
    let profile_dir = require_profile_dir(host)?;
    let store = LocalStore::open(&profile_dir)?;
    let action = payload["action"].as_str().unwrap_or("");
    let raw_sources = payload
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            HandlerError::new(
                "local_mbox_export",
                "Select 1–50 messages from Local Folders.",
            )
        })?;

    let mut sources = Vec::with_capacity(raw_sources.len());
    let mut originals = Vec::with_capacity(raw_sources.len());
    for item in raw_sources {
        let source = export::Source {
            id: item["id"].as_str().unwrap_or("").to_owned(),
            folder_id: item["folderId"].as_str().unwrap_or("").to_owned(),
        };
        let orig = store.export_original_for(&source.id)?;
        sources.push(source);
        originals.push(orig);
    }

    let review = export::review(&sources, &originals).map_err(map_export_error)?;
    if action == "review" {
        return Ok(json!({
            "items": review.items(),
            "proof": review.proof(),
            "totalBytes": review.total_bytes(),
            "overLimit": false,
        }));
    }
    if action != "save" {
        return Err(HandlerError::new(
            "invalid",
            "Review the selection before saving.",
        ));
    }

    let proof = payload["proof"].as_str().unwrap_or("");
    let plan = review.authorize(proof).map_err(map_export_error)?;
    if payload["cancelled"].as_bool() == Some(true) || payload["canceled"].as_bool() == Some(true) {
        return Ok(json!({ "cancelled": true }));
    }
    let dest = payload
        .get("filePath")
        .or_else(|| payload.get("destination"))
        .or_else(|| payload.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let Some(dest_path) = dest else {
        return Ok(json!({ "cancelled": true }));
    };

    // Re-check review before staging bytes (TOCTOU guard matching mbox-export.js line 83).
    let rechecked_originals: Vec<_> = sources
        .iter()
        .map(|s| store.export_original_for(&s.id))
        .collect::<Result<_, _>>()?;
    let rechecked = export::review(&sources, &rechecked_originals).map_err(map_export_error)?;
    if rechecked.proof() != proof {
        return Err(HandlerError::new(
            "local_mbox_export",
            "The selected originals changed. Review your selection again.",
        ));
    }

    let destination = Path::new(dest_path);
    ensure_safe_path_shape(destination).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        )
    })?;
    let parent = destination.parent().ok_or_else(|| {
        HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        )
    })?;
    verify_dir_ancestors_no_symlink(parent).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        )
    })?;
    match fs::symlink_metadata(destination) {
        Ok(_) => {
            return Err(HandlerError::new(
                "local_mbox_export",
                "That destination already exists. Choose a new filename.",
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(HandlerError::new(
                "local_mbox_export",
                "The archive could not be saved safely. Choose a different local destination.",
            ));
        }
    }
    let staged_dir = parent.join(format!(".morrow-mbox-{}", new_uuid()));
    create_private_staged_dir(&staged_dir).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The selected originals or destination could not be accessed.",
        )
    })?;
    let _cleanup = StagedDirGuard(staged_dir.clone());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_dir, fs::Permissions::from_mode(0o700)).map_err(|_| {
            HandlerError::new(
                "local_mbox_export",
                "The selected originals or destination could not be accessed.",
            )
        })?;
    }
    let temp_archive = staged_dir.join("archive");

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    eml_nofollow(&mut opts);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut temp_file = opts.open(&temp_archive).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The selected originals or destination could not be accessed.",
        )
    })?;
    check_eml_file(&temp_file).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        )
    })?;

    for (index, source) in sources.iter().enumerate() {
        let latest = store.export_original_for(&source.id)?;
        let raw = store.raw(&source.id)?;
        let framed = plan
            .frame(index, latest.as_ref(), &raw)
            .map_err(map_export_error)?;
        let _ = framed.body();
        let bytes = frame_mboxrd_message(&raw).ok_or_else(|| {
            HandlerError::new(
                "local_mbox_export",
                format!(
                    "Message {} cannot round-trip through mboxrd. Save its original EML separately or select other messages.",
                    index + 1
                ),
            )
        })?;
        temp_file.write_all(&bytes).map_err(|_| {
            HandlerError::new(
                "local_mbox_export",
                "The selected originals or destination could not be accessed.",
            )
        })?;
    }
    temp_file.sync_all().map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The selected originals or destination could not be accessed.",
        )
    })?;
    temp_file.seek(SeekFrom::Start(0)).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The selected originals or destination could not be accessed.",
        )
    })?;

    verify_staged_mbox_export(&plan, &temp_file)?;
    drop(temp_file);

    verify_dir_ancestors_no_symlink(&staged_dir).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        )
    })?;
    let temp_meta = fs::symlink_metadata(&temp_archive).map_err(|_| {
        HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        )
    })?;
    if check_regular_single_link(&temp_meta).is_err() || is_eml_link(&temp_meta) {
        return Err(HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        ));
    }

    match fs::hard_link(&temp_archive, destination) {
        Ok(()) => {
            sync_dir(parent);
            Ok(json!({ "saved": true, "count": sources.len() }))
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(HandlerError::new(
            "local_mbox_export",
            "That destination already exists. Choose a new filename.",
        )),
        Err(_) => Err(HandlerError::new(
            "local_mbox_export",
            "The archive could not be saved safely. Choose a different local destination.",
        )),
    }
}

fn handle_incomplete_body_target(host: &dyn SpokeHost, payload: &Value) -> HandlerResult {
    let Some(account_id) = payload["accountId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512)
    else {
        return Ok(Value::Null);
    };
    let Some(result) = with_mail_read_if_present(host, |mail_db| {
        let account_exists: Option<i64> = mail_db
            .query_row(
                "SELECT 1 FROM accounts WHERE id = ?1",
                params![account_id],
                |row| row.get(0),
            )
            .optional()?;
        if account_exists.is_none() {
            return Ok(Value::Null);
        }
        let has_retry_blocked = table_has_column(mail_db, "messages", "body_retry_blocked")?;
        let sql = if has_retry_blocked {
            "SELECT id FROM messages
             WHERE account_id = ?1 AND uid > 0
               AND COALESCE(is_draft, 0) = 0
               AND COALESCE(draft_pending, 0) = 0
               AND COALESCE(body_complete, 0) != 1
               AND COALESCE(body_retry_blocked, 0) = 0
             ORDER BY list_sort_ts DESC, id DESC LIMIT 1"
        } else {
            "SELECT id FROM messages
             WHERE account_id = ?1 AND uid > 0
               AND COALESCE(is_draft, 0) = 0
               AND COALESCE(draft_pending, 0) = 0
               AND COALESCE(body_complete, 0) != 1
             ORDER BY list_sort_ts DESC, id DESC LIMIT 1"
        };
        let message_id: Option<String> = mail_db
            .query_row(sql, params![account_id], |row| row.get(0))
            .optional()?;
        Ok(match message_id {
            Some(id) => json!({ "accountId": account_id, "messageId": id }),
            None => Value::Null,
        })
    })?
    else {
        return Ok(Value::Null);
    };
    Ok(result)
}

fn run_eml_import(
    store: &mut LocalStore,
    job: &mut ImportJobRecord,
    active: &ActiveImport,
) -> Result<(), HandlerError> {
    if active.is_cancelled() {
        return Err(cancel_error());
    }
    let started = Instant::now();
    job.status = "importing".to_owned();
    job.detail = "Saving complete EML originals one file at a time.".to_owned();
    store.job_write(job)?;
    active.set_snapshot(job, 0);

    let destination = job
        .destination
        .clone()
        .ok_or_else(|| HandlerError::new("mbox_checkpoint", "Destination folder missing."))?;
    for index in 0..job.files.len() {
        if job.files[index].processed == Some(true) {
            continue;
        }
        if active.is_cancelled() {
            return Err(cancel_error());
        }
        let source_path = PathBuf::from(&job.files[index].source);
        let source_size = job.files[index].size;
        let expected_stamp = job.files[index].source_stamp.clone();
        match read_eml_bytes(&source_path, source_size, &expected_stamp, active) {
            EmlReadResult::Cancelled => return Err(cancel_error()),
            EmlReadResult::Bytes(raw) => {
                if active.is_cancelled() {
                    return Err(cancel_error());
                }
                let key = content_key(&raw);
                let mut archived_ok = true;
                if let Some(existing) = store.receipt(&key, &destination)? {
                    store.verify(&existing.message_id)?;
                    job.skipped += 1;
                } else {
                    match parse_archive(
                        &raw,
                        &SourceHint {
                            date: None,
                            date_source: "unknown".to_owned(),
                            folder_id: String::new(),
                            account_email: String::new(),
                            replied: None,
                            forwarded: None,
                            imported_from_mbox: false,
                        },
                    ) {
                        Ok(archive) => {
                            job.imported += 1;
                            job.files[index].offset = source_size;
                            job.files[index].processed = Some(true);
                            store.save_message(
                                &key,
                                &destination,
                                &archive,
                                true,
                                false,
                                Some(job),
                            )?;
                            archived_ok = false;
                        }
                        Err(err) => {
                            push_job_error(job, index, 0, source_size, &err.message);
                        }
                    }
                }
                if archived_ok {
                    job.files[index].offset = source_size;
                    job.files[index].processed = Some(true);
                    store.job_write(job)?;
                }
            }
            EmlReadResult::Failure(msg) => {
                push_job_error(job, index, 0, source_size, &msg);
                job.files[index].offset = source_size;
                job.files[index].processed = Some(true);
                store.job_write(job)?;
            }
        }
        active.set_snapshot(job, 0);
        let has_remaining = job.files.iter().any(|f| f.processed != Some(true));
        if active.is_cancelled() && has_remaining {
            return Err(cancel_error());
        }
        if started.elapsed().as_millis() > 10 * 60 * 1000 && has_remaining {
            return Err(HandlerError::new(
                "mbox_budget",
                "Import paused at its time limit. Continue starts with the next unprocessed file.",
            ));
        }
    }
    Ok(())
}

enum EmlReadResult {
    Bytes(Vec<u8>),
    Failure(String),
    Cancelled,
}

fn read_eml_bytes(
    path: &Path,
    expected_size: u64,
    expected_stamp: &str,
    active: &ActiveImport,
) -> EmlReadResult {
    let Ok(source) = import::EmlSource::new(expected_size, expected_stamp) else {
        let msg = if expected_size == 0 {
            "Invalid or incomplete EML headers. The source file was unchanged."
        } else {
            "EML exceeds the 32 MiB message limit."
        };
        return EmlReadResult::Failure(msg.to_owned());
    };
    let Ok((mut file, fmeta)) = open_existing_regular_nofollow(path) else {
        return EmlReadResult::Failure(
            "The selected EML changed or became unavailable. Select it again to import the current file.".to_owned(),
        );
    };
    if source.check(fmeta.is_file(), &file_stamp(&fmeta)).is_err() {
        return EmlReadResult::Failure(
            "The selected EML changed or became unavailable. Select it again to import the current file.".to_owned(),
        );
    }
    let mut raw = Vec::with_capacity(expected_size as usize);
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut pos: u64 = 0;
    loop {
        if active.is_cancelled() {
            return EmlReadResult::Cancelled;
        }
        let Ok(n) = file.read(&mut buf) else {
            return EmlReadResult::Failure(
                "The selected EML changed or became unavailable. Select it again to import the current file.".to_owned(),
            );
        };
        if n == 0 {
            break;
        }
        if pos + (n as u64) > expected_size {
            return EmlReadResult::Failure(
                "The selected EML changed or became unavailable. Select it again to import the current file.".to_owned(),
            );
        }
        raw.extend_from_slice(&buf[..n]);
        pos += n as u64;
        active.set_phase_bytes(pos);
    }
    if raw.len() as u64 != expected_size {
        return EmlReadResult::Failure(
            "The selected EML changed or became unavailable. Select it again to import the current file.".to_owned(),
        );
    }
    let Ok(after_meta) = fs::symlink_metadata(path) else {
        return EmlReadResult::Failure(
            "The selected EML changed or became unavailable. Select it again to import the current file.".to_owned(),
        );
    };
    if source
        .check(after_meta.is_file(), &file_stamp(&after_meta))
        .is_err()
    {
        return EmlReadResult::Failure(
            "The selected EML changed or became unavailable. Select it again to import the current file.".to_owned(),
        );
    }
    let preview_end = raw.len().min(crate::HEADER_LIMIT);
    if !recognize_eml_headers(&raw[..preview_end], preview_end == raw.len()) {
        return EmlReadResult::Failure(
            "Invalid or incomplete EML headers. The source file was unchanged.".to_owned(),
        );
    }
    EmlReadResult::Bytes(raw)
}

fn run_mbox_import(
    store: &mut LocalStore,
    job: &mut ImportJobRecord,
    root: &Path,
    variant: import::Variant,
    active: &ActiveImport,
) -> Result<(), HandlerError> {
    let destination = job
        .destination
        .clone()
        .ok_or_else(|| HandlerError::new("mbox_checkpoint", "Destination folder missing."))?;
    let started = Instant::now();
    let starting_bytes: u64 = job.files.iter().map(|f| f.offset).sum();

    for index in 0..job.files.len() {
        if active.is_cancelled() {
            return Err(cancel_error());
        }
        store.ensure_folder(&destination)?;
        if job.files[index].offset == job.files[index].size && job.files[index].snapshot.is_some() {
            continue;
        }
        if job.files[index].snapshot.is_none() {
            stage_snapshot(store, job, root, index, active)?;
        }
        let (handle, verified_stamp) = verify_snapshot_file(store, job, root, index, active)?;
        if active.is_cancelled() {
            return Err(cancel_error());
        }
        let start_offset = job.files[index].offset;
        job.status = "importing".to_owned();
        job.detail =
            "Importing complete messages one at a time. Counts acknowledge durable commits."
                .to_owned();
        store.job_write(job)?;
        active.set_snapshot(job, 0);

        let lines = PhysicalLines::with_cancel(&handle, &active.cancel);
        for entry_res in reader::entries(lines, start_offset, variant) {
            if active.is_cancelled() {
                return Err(cancel_error());
            }
            let entry = entry_res.map_err(map_reader_error)?;
            let current_meta = handle
                .metadata()
                .map_err(|_| HandlerError::new("mbox_snapshot", "The saved snapshot changed during import. The current message was not acknowledged."))?;
            if file_stamp(&current_meta) != verified_stamp {
                return Err(HandlerError::new(
                    "mbox_snapshot",
                    "The saved snapshot changed during import. The current message was not acknowledged.",
                ));
            }
            if active.is_cancelled() {
                return Err(cancel_error());
            }
            let entry_end = entry.end;
            commit_mbox_entry(store, job, index, &destination, entry)?;
            active.set_snapshot(job, entry_end.saturating_sub(start_offset));
            if active.is_cancelled()
                && (index + 1 < job.files.len() || job.files[index].offset < job.files[index].size)
            {
                return Err(cancel_error());
            }
            let checkpoints: Vec<_> = job.files.iter().map(file_to_checkpoint).collect();
            if let Ok(prog) = import::progress(import::Format::Mbox, &checkpoints) {
                if prog.should_pause(
                    import::Format::Mbox,
                    starting_bytes,
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                ) == Ok(true)
                {
                    return Err(HandlerError::new(
                        "mbox_budget",
                        "Import paused at its byte/time budget. Continue verifies the snapshot and resumes after the last committed message.",
                    ));
                }
            }
        }

        if job.files[index].offset != job.files[index].size {
            return Err(HandlerError::new(
                "mbox_snapshot",
                "The saved snapshot ended before all input was committed. The last durable checkpoint was retained.",
            ));
        }
    }
    Ok(())
}

fn commit_mbox_entry(
    store: &mut LocalStore,
    job: &mut ImportJobRecord,
    index: usize,
    destination: &str,
    entry: reader::Entry,
) -> Result<(), HandlerError> {
    if let Some(failure) = entry.failure {
        push_job_error(job, index, entry.start, entry.end, failure.message());
        job.files[index].offset = entry.end;
        store.job_write(job)?;
        return Ok(());
    }
    let Some(raw) = entry.raw else {
        push_job_error(job, index, entry.start, entry.end, "Missing message bytes.");
        job.files[index].offset = entry.end;
        store.job_write(job)?;
        return Ok(());
    };
    let flags = match envelope_metadata(&raw) {
        Ok(f) => f,
        Err(err) => {
            push_job_error(job, index, entry.start, entry.end, &err.message);
            job.files[index].offset = entry.end;
            store.job_write(job)?;
            return Ok(());
        }
    };
    if flags.expunged {
        job.skipped += 1;
        job.expunged += 1;
        job.files[index].offset = entry.end;
        store.job_write(job)?;
        return Ok(());
    }
    if flags.partial {
        push_job_error(
            job,
            index,
            entry.start,
            entry.end,
            "Thunderbird marks this message incomplete (Partial). Download/export the complete message and import again; original retained in the source snapshot.",
        );
        job.files[index].offset = entry.end;
        store.job_write(job)?;
        return Ok(());
    }

    let key = content_key(&raw);
    if let Some(prior) = store.receipt(&key, destination)? {
        store.verify(&prior.message_id)?;
        job.skipped += 1;
        job.files[index].offset = entry.end;
        store.job_write(job)?;
        return Ok(());
    }

    match parse_archive(
        &raw,
        &SourceHint {
            date: (!flags.original_date.is_empty()).then_some(flags.original_date.clone()),
            date_source: if flags.original_date.is_empty() {
                "unknown".to_owned()
            } else {
                "header".to_owned()
            },
            folder_id: String::new(),
            account_email: String::new(),
            replied: flags.replied,
            forwarded: flags.forwarded,
            imported_from_mbox: true,
        },
    ) {
        Ok(archive) => {
            job.imported += 1;
            job.files[index].offset = entry.end;
            store.save_message(
                &key,
                destination,
                &archive,
                flags.unread,
                flags.is_starred,
                Some(job),
            )?;
        }
        Err(err) => {
            push_job_error(job, index, entry.start, entry.end, &err.message);
            job.files[index].offset = entry.end;
            store.job_write(job)?;
        }
    }
    Ok(())
}

fn stage_snapshot(
    store: &LocalStore,
    job: &mut ImportJobRecord,
    root: &Path,
    index: usize,
    active: &ActiveImport,
) -> Result<(), HandlerError> {
    if active.is_cancelled() {
        return Err(cancel_error());
    }
    job.status = "staging".to_owned();
    job.detail =
        "Making a private source snapshot. No messages from this file are acknowledged yet."
            .to_owned();
    store.job_write(job)?;
    active.set_snapshot(job, 0);

    if !is_valid_job_id(&job.id) {
        return Err(HandlerError::new(
            "mbox_write",
            "Invalid import job identifier.",
        ));
    }
    if fs::symlink_metadata(root).is_err() {
        fs::create_dir_all(root).map_err(|e| HandlerError::new("mbox_write", e.to_string()))?;
    }
    check_dir_no_symlink(root)?;
    let job_dir = root.join(&job.id);
    if fs::symlink_metadata(&job_dir).is_err() {
        fs::create_dir(&job_dir).map_err(|e| HandlerError::new("mbox_write", e.to_string()))?;
    }
    check_dir_no_symlink(&job_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&job_dir, fs::Permissions::from_mode(0o700));
    }
    if let Some(parent) = root.parent() {
        sync_dir(parent);
    }
    sync_dir(root);

    let temp = job_dir.join(format!("{index}.mbox.partial"));
    let target = job_dir.join(format!("{index}.mbox"));
    let _ = fs::remove_file(&temp);

    let source_path = Path::new(&job.files[index].source);
    let source_size = job.files[index].size;
    let source_stamp = &job.files[index].source_stamp;

    let (mut input, imeta) = open_existing_regular_nofollow(source_path).map_err(|_| {
        HandlerError::new(
            "mbox_changed",
            "The selected source changed or was replaced. Select a quiescent export again; it was not imported.",
        )
    })?;
    if !imeta.is_file() || file_stamp(&imeta) != *source_stamp {
        return Err(HandlerError::new(
            "mbox_changed",
            "The selected source changed or was replaced. Select a quiescent export again; it was not imported.",
        ));
    }

    let mut out_opts = OpenOptions::new();
    out_opts.write(true).create_new(true);
    apply_o_nofollow(&mut out_opts);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        out_opts.mode(0o600);
    }
    let mut output = out_opts.open(&temp).map_err(|_| {
        HandlerError::new(
            "mbox_write",
            "Snapshot write made no progress. Check free space and permissions.",
        )
    })?;

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut pos: u64 = 0;
    let mut buf = vec![0u8; CHUNK_SIZE];
    while pos < source_size {
        if active.is_cancelled() {
            drop(output);
            let _ = fs::remove_file(&temp);
            return Err(cancel_error());
        }
        let to_read =
            usize::try_from((source_size - pos).min(CHUNK_SIZE as u64)).unwrap_or(CHUNK_SIZE);
        let n = input.read(&mut buf[..to_read]).map_err(|_| {
            let _ = fs::remove_file(&temp);
            HandlerError::new(
                "mbox_changed",
                "The source was truncated while making its snapshot. Select a stopped/exported mailbox again.",
            )
        })?;
        if n == 0 {
            let _ = fs::remove_file(&temp);
            return Err(HandlerError::new(
                "mbox_changed",
                "The source was truncated while making its snapshot. Select a stopped/exported mailbox again.",
            ));
        }
        hasher.update(&buf[..n]);
        output.write_all(&buf[..n]).map_err(|_| {
            let _ = fs::remove_file(&temp);
            HandlerError::new(
                "mbox_write",
                "Snapshot write made no progress. Check free space and permissions.",
            )
        })?;
        pos += n as u64;
        active.set_phase_bytes(pos);
    }

    let after_in = input.metadata().ok().map(|m| file_stamp(&m));
    let after_lstat = fs::symlink_metadata(source_path)
        .ok()
        .map(|m| file_stamp(&m));
    if after_in.as_deref() != Some(source_stamp.as_str())
        || after_lstat.as_deref() != Some(source_stamp.as_str())
    {
        let _ = fs::remove_file(&temp);
        return Err(HandlerError::new(
            "mbox_changed",
            "The source changed or was replaced during snapshot creation. Its snapshot was rejected; select a quiescent export again.",
        ));
    }

    if active.is_cancelled() {
        drop(output);
        let _ = fs::remove_file(&temp);
        return Err(cancel_error());
    }
    output
        .sync_all()
        .map_err(|e| HandlerError::new("mbox_write", e.to_string()))?;
    drop(output);
    if active.is_cancelled() {
        let _ = fs::remove_file(&temp);
        return Err(cancel_error());
    }
    fs::rename(&temp, &target).map_err(|e| HandlerError::new("mbox_write", e.to_string()))?;
    sync_dir(&job_dir);

    let digest = hasher.finalize();
    let mut sha = String::with_capacity(64);
    for b in digest {
        sha.push_str(&format!("{b:02x}"));
    }
    let snap_meta = fs::symlink_metadata(&target)
        .map_err(|e| HandlerError::new("mbox_write", e.to_string()))?;
    job.files[index].snapshot = Some(ImportSnapshot {
        sha,
        stamp: file_stamp(&snap_meta),
    });
    store.job_write(job)?;
    active.set_snapshot(job, pos);
    Ok(())
}

fn verify_snapshot_file(
    store: &LocalStore,
    job: &mut ImportJobRecord,
    root: &Path,
    index: usize,
    active: &ActiveImport,
) -> Result<(File, String), HandlerError> {
    if active.is_cancelled() {
        return Err(cancel_error());
    }
    job.status = "verifying".to_owned();
    job.detail =
        "Verifying the entire saved snapshot before reading its committed offset.".to_owned();
    store.job_write(job)?;
    active.set_snapshot(job, 0);

    let target = root.join(&job.id).join(format!("{index}.mbox"));
    let (mut file, meta) = open_existing_regular_nofollow(&target).map_err(|_| {
        HandlerError::new(
            "mbox_snapshot",
            "Snapshot verification failed. Progress and local mail were retained; no old offset was trusted.",
        )
    })?;
    let before = file_stamp(&meta);

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut pos: u64 = 0;
    loop {
        if active.is_cancelled() {
            return Err(cancel_error());
        }
        let n = file.read(&mut buf).map_err(|_| {
            HandlerError::new(
                "mbox_snapshot",
                "Snapshot verification failed. Progress and local mail were retained; no old offset was trusted.",
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        pos += n as u64;
        active.set_phase_bytes(pos);
    }
    let after = file
        .metadata()
        .map(|m| file_stamp(&m))
        .map_err(|_| HandlerError::new("mbox_snapshot", "Snapshot verification failed."))?;
    let digest = hasher.finalize();
    let mut sha = String::with_capacity(64);
    for b in digest {
        sha.push_str(&format!("{b:02x}"));
    }

    let snap_ref = job.files[index].snapshot.as_ref().ok_or_else(|| {
        HandlerError::new(
            "mbox_snapshot",
            "Snapshot verification failed. Progress and local mail were retained; no old offset was trusted.",
        )
    })?;
    let cp = file_to_checkpoint(&job.files[index]);
    let verified = import::verify_snapshot(
        cp,
        &snap_ref.sha,
        import::SnapshotEvidence {
            size: pos,
            sha: &sha,
            before: &before,
            after: &after,
        },
    )
    .map_err(|_| {
        HandlerError::new(
            "mbox_snapshot",
            "Snapshot verification failed. Progress and local mail were retained; no old offset was trusted.",
        )
    })?;
    let resume_offset = verified.offset;
    let verified_stamp = before.clone();

    if let Some(snap) = &mut job.files[index].snapshot {
        snap.stamp = verified_stamp.clone();
    }
    store.job_write(job)?;
    active.set_snapshot(job, pos);
    file.seek(SeekFrom::Start(resume_offset)).map_err(|_| {
        HandlerError::new(
            "mbox_snapshot",
            "Snapshot verification failed. Progress and local mail were retained; no old offset was trusted.",
        )
    })?;
    Ok((file, verified_stamp))
}

struct PhysicalLines<'a> {
    file: &'a File,
    buf: Vec<u8>,
    finished: bool,
    cancel: Option<&'a AtomicBool>,
}

impl<'a> PhysicalLines<'a> {
    fn new(file: &'a File) -> Self {
        Self {
            file,
            buf: Vec::with_capacity(CHUNK_SIZE),
            finished: false,
            cancel: None,
        }
    }

    fn with_cancel(file: &'a File, cancel: &'a AtomicBool) -> Self {
        Self {
            file,
            buf: Vec::with_capacity(CHUNK_SIZE),
            finished: false,
            cancel: Some(cancel),
        }
    }
}

impl Iterator for PhysicalLines<'_> {
    type Item = Result<Vec<u8>, reader::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                self.finished = true;
                return Some(Err(reader::Error::Cancelled));
            }
            if let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=nl).collect();
                return if line.len() > LINE_LIMIT {
                    self.finished = true;
                    Some(Err(reader::Error::Line))
                } else {
                    Some(Ok(line))
                };
            }
            if self.buf.len() > LINE_LIMIT {
                self.finished = true;
                return Some(Err(reader::Error::Line));
            }
            if self.finished {
                if self.buf.is_empty() {
                    return None;
                }
                let tail = std::mem::take(&mut self.buf);
                return Some(Ok(tail));
            }
            let mut chunk = [0u8; CHUNK_SIZE];
            match self.file.read(&mut chunk) {
                Ok(0) => {
                    self.finished = true;
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => {
                    self.finished = true;
                    return Some(Err(reader::Error::Input));
                }
            }
        }
    }
}

struct StagedDirGuard(PathBuf);

impl Drop for StagedDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn map_storage_error(err: morrow_storage_core::StorageError) -> HandlerError {
    match err.code {
        "mail_shutdown" | "mail_closed" | "mail_cancelled" => {
            HandlerError::new(err.code, err.message)
        }
        "mail_db" | "mail_busy" => HandlerError::new("local_archive", err.to_string()),
        other => HandlerError::new(other, err.message),
    }
}

fn with_mail_read_if_present<T, F>(
    host: &dyn SpokeHost,
    f: F,
) -> Result<Option<T>, HandlerError>
where
    F: FnOnce(&Connection) -> Result<T, HandlerError>,
{
    if let Some(engine) = host
        .storage_handle()
        .as_ref()
        .and_then(MailDbEngine::from_storage_handle)
    {
        let cancel = host.request_cancel_token();
        let out = engine
            .read(ReadLane::Pooled, cancel.as_ref(), |conn| Ok(f(conn)))
            .map_err(map_storage_error)??;
        return Ok(Some(out));
    }
    let profile_dir = require_profile_dir(host)?;
    let Some(mail_db) = open_readonly_mail_db(&profile_dir)? else {
        return Ok(None);
    };
    f(&mail_db).map(Some)
}

fn map_mail_fs_guard_error(err: morrow_fs_guard::FsGuardError) -> HandlerError {
    match err.code {
        "mail_sidecar" | "mail_journal" => HandlerError::new(err.code, err.message),
        _ => HandlerError::new("local_archive", err.message),
    }
}

fn open_readonly_mail_db(profile_dir: &Path) -> Result<Option<Connection>, HandlerError> {
    check_dir_no_symlink(profile_dir)?;
    let safe_dir = canonical_dir_for_sqlite(profile_dir)?;
    let mail_db_path = safe_dir.join("mail.sqlite");
    verify_sqlite_sidecars(
        &safe_dir,
        "mail.sqlite",
        SqliteSidecarMode::LiveSqlite,
        DEFAULT_DELETE_PENDING_RETRY_BUDGET,
    )
    .map_err(map_mail_fs_guard_error)?;
    match fs::symlink_metadata(&mail_db_path) {
        Ok(meta) => check_regular_single_link(&meta)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(HandlerError::new("local_archive", err.to_string())),
    }
    let _ = open_existing_regular_nofollow(&mail_db_path)?;
    let opts = SqliteOpenOptions::read_only(SqliteSidecarMode::LiveSqlite, 5_000);
    let mail_db = open_sqlite_guarded(&safe_dir, "mail.sqlite", &opts)
        .map_err(map_mail_fs_guard_error)?;
    Ok(Some(mail_db))
}

struct TransferSourceRow {
    account_id: String,
    account_created_at: Value,
    username: String,
    imap_host: String,
    imap_port: i64,
    imap_tls: i64,
    mail_transport: String,
    gmail_generation: Option<i64>,
    account_email: String,
    folder_path: String,
    uid: i64,
    uid_validity: i64,
    rfc_message_id: Option<String>,
    gmail_id: Option<String>,
    date_iso: Option<String>,
    date_source: Option<String>,
    unread: bool,
    starred: bool,
    replied: Option<bool>,
    forwarded: Option<bool>,
}

fn sqlite_created_at_to_json(val: rusqlite::types::Value) -> Value {
    match val {
        rusqlite::types::Value::Integer(n) => json!(n),
        rusqlite::types::Value::Real(f) => json!(f),
        rusqlite::types::Value::Text(s) => Value::String(s),
        rusqlite::types::Value::Null | rusqlite::types::Value::Blob(_) => Value::Null,
    }
}

fn lookup_transfer_source(
    mail_db: &Connection,
    account_id: &str,
    email_id: &str,
) -> Result<TransferSourceRow, HandlerError> {
    let row = mail_db
        .query_row(
            "SELECT m.account_id, m.folder_path, m.uid, m.uid_validity, m.rfc_message_id,
                    m.gmail_id, m.date_iso, m.date_source, m.unread, m.starred, m.replied, m.forwarded,
                    m.is_draft, m.draft_pending,
                    a.created_at, a.username, a.imap_host, a.imap_port, a.imap_tls, a.mail_transport,
                    a.gmail_generation, a.email
             FROM messages m
             JOIN accounts a ON a.id = m.account_id
             WHERE m.id = ?1",
            params![email_id],
            |row| {
                let row_acct: String = row.get(0)?;
                let is_draft: i64 = row.get::<_, Option<i64>>(12)?.unwrap_or(0);
                let draft_pending: i64 = row.get::<_, Option<i64>>(13)?.unwrap_or(0);
                let account_created_at =
                    sqlite_created_at_to_json(row.get::<_, rusqlite::types::Value>(14)?);
                Ok((
                    row_acct,
                    is_draft,
                    draft_pending,
                    TransferSourceRow {
                        account_id: row.get(0)?,
                        account_created_at,
                        username: row.get::<_, Option<String>>(15)?.unwrap_or_default(),
                        imap_host: row.get::<_, Option<String>>(16)?.unwrap_or_default(),
                        imap_port: row.get::<_, Option<i64>>(17)?.unwrap_or(0),
                        imap_tls: row.get::<_, Option<i64>>(18)?.unwrap_or(0),
                        mail_transport: row.get::<_, Option<String>>(19)?.unwrap_or_default(),
                        gmail_generation: row.get(20)?,
                        account_email: row.get::<_, Option<String>>(21)?.unwrap_or_default(),
                        folder_path: row.get(1)?,
                        uid: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        uid_validity: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        rfc_message_id: row.get(4)?,
                        gmail_id: row.get(5)?,
                        date_iso: row.get(6)?,
                        date_source: row.get(7)?,
                        unread: row.get::<_, Option<i64>>(8)?.unwrap_or(0) == 1,
                        starred: row.get::<_, Option<i64>>(9)?.unwrap_or(0) == 1,
                        replied: row.get::<_, Option<i64>>(10)?.map(|v| v != 0),
                        forwarded: row.get::<_, Option<i64>>(11)?.map(|v| v != 0),
                    },
                ))
            },
        )
        .optional()?;
    let Some((row_acct, is_draft, draft_pending, source)) = row else {
        return Err(HandlerError::new(
            "email-gone",
            "That server message is no longer in this mailbox.",
        ));
    };
    if row_acct != account_id {
        return Err(HandlerError::new(
            "email-gone",
            "That server message is no longer in this mailbox.",
        ));
    }
    if is_draft != 0 || draft_pending != 0 || !(source.uid > 0 && source.uid_validity > 0) {
        return Err(HandlerError::new(
            "unsupported",
            "Sync and choose a saved server message. Drafts cannot be archived here.",
        ));
    }
    Ok(source)
}

fn resolve_transfer_gmail_id(
    mail_db: &Connection,
    source: &TransferSourceRow,
) -> Result<Option<String>, HandlerError> {
    if source
        .gmail_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Ok(source.gmail_id.clone());
    }
    if source.mail_transport != "gmail_api" {
        return Ok(None);
    }
    let has_aliases: bool = mail_db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'gmail_aliases')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_aliases {
        return Ok(None);
    }
    Ok(mail_db
        .query_row(
            "SELECT provider_id FROM gmail_aliases WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4",
            params![source.account_id, source.folder_path, source.uid, source.uid_validity],
            |r| r.get(0),
        )
        .optional()?)
}

fn compute_transfer_source_key(
    mail_db: &Connection,
    source: &TransferSourceRow,
) -> Result<String, HandlerError> {
    let gmail_id = resolve_transfer_gmail_id(mail_db, source)?;
    let tail = if let Some(gid) = gmail_id {
        json!(["gmail", gid, source.folder_path])
    } else {
        json!([
            source.folder_path,
            source.uid_validity,
            source.uid,
            source.rfc_message_id
        ])
    };
    let key_payload = json!([
        source.account_id,
        source.account_created_at,
        source.username,
        source.imap_host,
        source.imap_port,
        source.imap_tls,
        source.mail_transport,
        source.gmail_generation,
        tail
    ]);
    let encoded = serde_json::to_vec(&key_payload)
        .map_err(|e| HandlerError::new("local_copy", e.to_string()))?;
    Ok(sha256_hex(&encoded))
}

const TABLE_COLUMN_CACHE_LIMIT: usize = 64;
type TableColumnCacheKey = (String, i64, &'static str);
type TableColumnCacheMap = HashMap<TableColumnCacheKey, HashSet<String>>;

thread_local! {
    static TABLE_COLUMN_CACHE: std::cell::RefCell<TableColumnCacheMap> =
        std::cell::RefCell::new(HashMap::new());
}

fn allowlisted_table_name(table: &str) -> Option<&'static str> {
    match table {
        "messages" => Some("messages"),
        _ => None,
    }
}

fn query_table_columns(
    conn: &Connection,
    table: &'static str,
) -> Result<HashSet<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    let mut cols = HashSet::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        cols.insert(name);
    }
    Ok(cols)
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool, rusqlite::Error> {
    let Some(safe_table) = allowlisted_table_name(table) else {
        return Err(rusqlite::Error::InvalidParameterName(table.to_owned()));
    };
    let db_path = conn.path().filter(|p| !p.is_empty()).map(str::to_owned);
    let cache_key = match db_path {
        Some(path) => {
            let schema_version: i64 =
                conn.pragma_query_value(None, "schema_version", |row| row.get(0))?;
            Some((path, schema_version, safe_table))
        }
        None => None,
    };
    if let Some(ref key) = cache_key {
        if let Some(found) = TABLE_COLUMN_CACHE
            .with(|cache| cache.borrow().get(key).map(|cols| cols.contains(col)))
        {
            return Ok(found);
        }
    }
    let cols = query_table_columns(conn, safe_table)?;
    let found = cols.contains(col);
    if let Some(key) = cache_key {
        TABLE_COLUMN_CACHE.with(|cache| {
            let mut map = cache.borrow_mut();
            if map.len() >= TABLE_COLUMN_CACHE_LIMIT {
                map.clear();
            }
            map.insert(key, cols);
        });
    }
    Ok(found)
}

fn file_to_checkpoint(file: &ImportFileRecord) -> import::FileCheckpoint {
    import::FileCheckpoint {
        size: file.size,
        offset: file.offset,
        staged: file.snapshot.is_some(),
        processed: file.processed.unwrap_or(false),
    }
}

fn parse_format(raw: &str) -> import::Format {
    if raw == "eml" {
        import::Format::Eml
    } else {
        import::Format::Mbox
    }
}

fn parse_variant(raw: &str) -> Option<import::Variant> {
    match raw {
        "mboxrd" => Some(import::Variant::Mboxrd),
        "mboxo" => Some(import::Variant::Mboxo),
        _ => None,
    }
}

fn public_job_from_active(active: &ActiveImport, root: &Path) -> Value {
    let guard = active.snapshot.lock().unwrap_or_else(|p| p.into_inner());
    public_job_with_runtime(
        &guard.job,
        root,
        true,
        guard.phase_bytes,
        guard.cancel_requested,
    )
}

fn public_job(job: &ImportJobRecord, root: &Path) -> Value {
    public_job_with_runtime(job, root, false, 0, false)
}

fn public_job_with_runtime(
    job: &ImportJobRecord,
    _root: &Path,
    running: bool,
    phase_bytes: u64,
    cancel_requested: bool,
) -> Value {
    let total_bytes: u64 = job.files.iter().map(|f| f.size).sum();
    let consumed_bytes: u64 = job.files.iter().map(|f| f.offset).sum();
    let files: Vec<Value> = job
        .files
        .iter()
        .map(|f| {
            json!({
                "name": f.name,
                "size": f.size,
                "offset": f.offset,
                "staged": f.snapshot.is_some(),
            })
        })
        .collect();
    let can_continue = !running
        && !matches!(
            job.status.as_str(),
            "review" | "completed" | "completed_with_errors" | "discarding" | "discarded"
        );
    let detail = if running && cancel_requested {
        "Stopping at a safe checkpoint. Previously committed messages stay saved."
    } else {
        job.detail.as_str()
    };
    json!({
        "id": job.id,
        "status": job.status,
        "destination": job.destination,
        "variant": job.variant,
        "format": job.format,
        "space": Value::Null,
        "files": files,
        "totalBytes": total_bytes,
        "consumedBytes": consumed_bytes,
        "imported": job.imported,
        "skipped": job.skipped,
        "failed": job.failed,
        "expunged": job.expunged,
        "detail": detail,
        "errors": job.errors,
        "phaseBytes": phase_bytes,
        "canContinue": can_continue,
        "running": running,
    })
}

fn push_job_error(job: &mut ImportJobRecord, file_idx: usize, start: u64, end: u64, detail: &str) {
    job.failed += 1;
    if job.errors.len() < 50 {
        job.errors.push(ImportErrorRecord {
            file: job.files[file_idx].name.clone(),
            start,
            end,
            detail: detail.to_owned(),
        });
    }
}

fn map_import_select_error(err: import::Error, eml: bool) -> HandlerError {
    match err {
        import::Error::Files => HandlerError::new(
            "mbox_files",
            format!(
                "Choose 1–20 {} files.",
                if eml { "EML" } else { "MBOX mailbox" }
            ),
        ),
        import::Error::Format => HandlerError::new(
            "mbox_format",
            if eml {
                "Choose regular EML files with an .eml extension."
            } else {
                "Choose regular mailbox files (not .msf/.sbd indexes or links)."
            },
        ),
        import::Error::Read => HandlerError::new(
            "mbox_read",
            "A selected file could not be inspected. Choose files that are still available.",
        ),
        import::Error::Size => HandlerError::new(
            "mbox_size",
            "The selected sources exceed the 100 GiB import-job limit. Import smaller batches.",
        ),
        _ => HandlerError::new("mbox_import", "Could not inspect selected files."),
    }
}

fn map_import_target_error(err: import::Error) -> HandlerError {
    match err {
        import::Error::Variant => {
            HandlerError::new("mbox_variant", "Choose mboxrd or mboxo explicitly.")
        }
        import::Error::Frozen => HandlerError::new(
            "mbox_frozen",
            "A started import keeps its reviewed destination and format. Select files again to change them.",
        ),
        _ => HandlerError::new("mbox_checkpoint", "Invalid import target configuration."),
    }
}

fn map_reader_error(err: reader::Error) -> HandlerError {
    let message = match err {
        reader::Error::Line => {
            "A line exceeds the 256 KiB import limit. Import stopped without guessing its boundaries."
        }
        reader::Error::Headers => {
            "Message headers exceed the 256 KiB import limit. Import stopped; source bytes were retained."
        }
        reader::Error::Variant => {
            "Content-Length framing (mboxcl/mboxcl2) is unsupported. Export as mboxrd or mboxo first."
        }
        reader::Error::Format => {
            "Expected a ctime-style From separator at the start of the mailbox. EML, Maildir and other MBOX variants are unsupported."
        }
        reader::Error::Ambiguous => {
            "A possible From separator has malformed or truncated headers. Import stopped before the ambiguous message; no boundary was guessed."
        }
        reader::Error::Input => "Snapshot read failed.",
        reader::Error::Cancelled => "Import cancelled. Previously committed messages were retained.",
    };
    HandlerError::new(err.code(), message)
}

fn verify_staged_mbox_export(
    plan: &export::SavePlan<'_, '_>,
    temp_file: &File,
) -> Result<(), HandlerError> {
    let lines = PhysicalLines::new(temp_file);
    let verified_inputs = reader::entries(lines, 0, import::Variant::Mboxrd).map(|entry_res| {
        let entry = entry_res?;
        let entry_raw = entry.raw.ok_or(reader::Error::Format)?;
        let meta = envelope_metadata(&entry_raw).map_err(|_| reader::Error::Format)?;
        let flags_clear = !meta.partial && !meta.expunged;
        Ok((entry_raw, flags_clear))
    });
    plan.verify(verified_inputs).map_err(map_export_error)
}

fn map_export_error(err: export::Error) -> HandlerError {
    let msg = match err {
        export::Error::Selection => "Select 1–50 messages from Local Folders.".to_owned(),
        export::Error::Originals | export::Error::Unavailable | export::Error::Changed => {
            "A selected original is unavailable or changed. Review your selection again.".to_owned()
        }
        export::Error::Limit => {
            "Export supports up to 32 MiB per message and 64 MiB of originals per archive.".to_owned()
        }
        export::Error::ReviewChanged => {
            "The selected originals changed. Review your selection again.".to_owned()
        }
        export::Error::Unsupported(index) => format!(
            "Message {} cannot round-trip through mboxrd. Save its original EML separately or select other messages.",
            index + 1
        ),
    };
    HandlerError::new("local_mbox_export", msg)
}

#[cfg(unix)]
fn unix_timestamp_ms(secs: i64, nsecs: i64) -> i64 {
    secs.saturating_mul(1000).saturating_add(nsecs / 1_000_000)
}

fn file_stamp(meta: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mtime_ms = unix_timestamp_ms(meta.mtime(), meta.mtime_nsec());
        let ctime_ms = unix_timestamp_ms(meta.ctime(), meta.ctime_nsec());
        json!([meta.dev(), meta.ino(), meta.size(), mtime_ms, ctime_ms]).to_string()
    }
    #[cfg(not(unix))]
    {
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as i64);
        json!([0, 0, meta.len(), mtime_ms, 0]).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ARCHIVE_ID, TRASH_ID};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempProfile {
        dir: PathBuf,
    }

    impl TempProfile {
        fn new(label: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-mbox-ipc-test-{}-{}-{}",
                std::process::id(),
                n,
                label
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }
    }

    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    struct TestHost {
        profile: PathBuf,
        events: Vec<(String, Value)>,
    }

    impl TestHost {
        fn new(profile: &Path) -> Self {
            Self {
                profile: profile.to_path_buf(),
                events: Vec::new(),
            }
        }

        fn call(&mut self, channel: &str, payload: Value) -> Value {
            dispatch(self, channel, &payload).expect("channel should be handled")
        }
    }

    fn call_mbox_start_and_wait(host: &mut TestHost, payload: Value) -> Value {
        let started = host.call("mail:mboxStart", payload);
        if started["value"]["success"] != true {
            return started;
        }
        assert_eq!(started["value"]["data"]["running"], true);
        let job_id = started["value"]["data"]["id"]
            .as_str()
            .expect("started job must include id")
            .to_owned();
        let deadline = Instant::now() + std::time::Duration::from_secs(45);
        loop {
            let status = host.call("mail:mboxStatus", json!({ "jobId": &job_id }));
            assert_eq!(status["value"]["success"], true);
            if status["value"]["data"]["running"] == false {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for mbox import job {job_id}: {status}"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    impl SpokeHost for TestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
        }
        fn window(&self) -> Window {
            Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, channel: &str, payload: Value) {
            self.events.push((channel.to_owned(), payload));
        }
        fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    #[test]
    fn mbox_and_eml_import_lifecycle_and_resume_cancel_discard() {
        let profile = TempProfile::new("lifecycle");
        let mut host = TestHost::new(&profile.dir);

        let mbox_file = profile.dir.join("sample.mbox");
        let mbox_bytes = concat!(
            "From sender@fixture.invalid Thu Jan  1 00:00:00 1970\n",
            "From: Alice <alice@example.invalid>\n",
            "Subject: First MBOX\n",
            "Date: Mon, 01 Jan 2024 12:00:00 +0000\n",
            "\n",
            "Hello body\n",
            ">From escaped line\n",
            "From second@fixture.invalid Thu Jan  1 00:00:01 1970\n",
            "From: Bob <bob@example.invalid>\n",
            "Subject: Second MBOX\n",
            "\n",
            "Second body\n"
        );
        fs::write(&mbox_file, mbox_bytes).unwrap();

        // Pick MBOX & start import.
        let picked = host.call("mail:mboxPick", json!({ "paths": [mbox_file] }));
        assert_eq!(picked["value"]["success"], true);
        let job_id = picked["value"]["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(picked["value"]["data"]["status"], "review");

        let started = call_mbox_start_and_wait(
            &mut host,
            json!({ "jobId": job_id, "folderId": ARCHIVE_ID, "variant": "mboxrd" }),
        );
        assert_eq!(started["value"]["success"], true);
        assert_eq!(started["value"]["data"]["status"], "completed");
        assert_eq!(started["value"]["data"]["imported"], 2);
        assert!(!host.events.is_empty());

        // Discard requires explicit confirmation, then removes snapshot dir.
        let unconfirmed = host.call("mail:mboxDiscard", json!({ "jobId": job_id }));
        assert_eq!(unconfirmed["value"]["success"], false);
        assert_eq!(
            unconfirmed["value"]["error"]["code"],
            "confirmation_required"
        );

        let discarded = host.call(
            "mail:mboxDiscard",
            json!({ "jobId": job_id, "confirmed": true }),
        );
        assert_eq!(discarded["value"]["success"], true);
        assert_eq!(discarded["value"]["data"]["status"], "discarded");
        assert!(!profile.dir.join("mbox-imports").join(&job_id).exists());

        // Interrupted checkpoint recovery + resume skips already-committed message and cancels cleanly before start.
        let picked2 = host.call("mail:mboxPick", json!({ "paths": [mbox_file] }));
        let job2_id = picked2["value"]["data"]["id"].as_str().unwrap().to_owned();
        let store = LocalStore::open(&profile.dir).unwrap();
        let mut job2 = store.job_read(&job2_id).unwrap();
        job2.status = "importing".to_owned();
        job2.destination = Some(ARCHIVE_ID.to_owned());
        job2.variant = Some("mboxrd".to_owned());
        store.job_write(&job2).unwrap();
        drop(store);

        let jobs = host.call("mail:mboxJobs", Value::Null);
        assert_eq!(jobs["value"]["success"], true);
        let listed = jobs["value"]["data"].as_array().unwrap();
        assert!(listed
            .iter()
            .any(|j| j["id"] == job2_id && j["status"] == "interrupted"));

        let cancelled = host.call("mail:mboxCancel", json!({ "jobId": job2_id }));
        assert_eq!(cancelled["value"]["data"]["status"], "cancelled");

        // EML pick + start deduplicates against already-imported content_key.
        let eml_file = profile.dir.join("dup.eml");
        fs::write(
            &eml_file,
            "From: Alice <alice@example.invalid>\r\nSubject: First MBOX\r\nDate: Mon, 01 Jan 2024 12:00:00 +0000\r\n\r\nHello body\r\n",
        )
        .unwrap();
        let eml_pick = host.call("mail:emlPick", json!({ "paths": [eml_file] }));
        let eml_id = eml_pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        let eml_start = call_mbox_start_and_wait(
            &mut host,
            json!({ "jobId": eml_id, "folderId": ARCHIVE_ID }),
        );
        assert_eq!(eml_start["value"]["data"]["status"], "completed");
        assert_eq!(eml_start["value"]["data"]["imported"], 1);
        let eml_discard = host.call(
            "mail:mboxDiscard",
            json!({ "jobId": eml_id, "confirmed": true }),
        );
        assert_eq!(eml_discard["value"]["error"]["code"], "mbox_format");
    }

    #[test]
    fn local_folder_crud_and_message_move_copy() {
        let profile = TempProfile::new("folders");
        let mut host = TestHost::new(&profile.dir);

        let created = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "create", "name": "Projects" }),
        );
        assert_eq!(created["value"]["success"], true);
        let folder_id = created["value"]["data"]["id"].as_str().unwrap().to_owned();

        let renamed = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "rename", "folderId": folder_id, "name": "Projects 2026" }),
        );
        assert_eq!(renamed["value"]["success"], true);

        let sys_delete = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "delete", "folderId": ARCHIVE_ID }),
        );
        assert_eq!(sys_delete["value"]["success"], false);

        // Import one EML into created folder, copy to Archive, verify non-empty delete refused, then move & delete.
        let eml_file = profile.dir.join("item.eml");
        fs::write(
            &eml_file,
            "From: a@example.invalid\nSubject: Local Move\n\nBody\n",
        )
        .unwrap();
        let pick = host.call("mail:emlPick", json!({ "paths": [eml_file] }));
        let job_id = pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        call_mbox_start_and_wait(&mut host, json!({ "jobId": job_id, "folderId": folder_id }));

        let store = LocalStore::open(&profile.dir).unwrap();
        let account = store.account().unwrap();
        let proj = account["folders"]["primary"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == folder_id)
            .unwrap();
        assert_eq!(proj["totalCount"], 1);
        drop(store);

        let non_empty_del = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "delete", "folderId": folder_id }),
        );
        assert_eq!(non_empty_del["value"]["success"], false);

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let msg_id: String = conn
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1",
                params![folder_id],
                |r| r.get(0),
            )
            .unwrap();
        drop(conn);

        let copied = host.call(
            "mail:moveLocalMessage",
            json!({ "mode": "copy", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": msg_id }),
        );
        assert_eq!(copied["value"]["success"], true);

        let moved = host.call(
            "mail:moveLocalMessage",
            json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": ARCHIVE_ID, "emailId": msg_id }),
        );
        assert_eq!(moved["value"]["success"], true);

        let deleted = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "delete", "folderId": folder_id }),
        );
        assert_eq!(deleted["value"]["success"], true);
    }

    #[cfg(unix)]
    #[test]
    fn batch_eml_rejects_link_candidates_and_parents_without_overwriting() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let profile = TempProfile::new("eml-batch-paths");
        let dir = profile.dir.canonicalize().unwrap();
        let real = dir.join("existing.eml");
        fs::write(&real, b"retain").unwrap();
        fs::hard_link(&real, dir.join("Original.eml")).unwrap();
        let suffix = dir.join("Original (1).eml");
        symlink(&real, &suffix).unwrap();
        assert!(write_eml_batch_item(&dir, "Original", b"new", &OfflineTransferTransport).is_err());
        assert_eq!(fs::read(&real).unwrap(), b"retain");
        assert!(!dir.join("Original (2).eml").exists());
        fs::remove_file(&suffix).unwrap();
        assert_eq!(
            write_eml_batch_item(&dir, "Original", b"new", &OfflineTransferTransport).unwrap(),
            suffix
        );
        assert_eq!(
            fs::metadata(&suffix).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let subdir = dir.join("sub");
        fs::create_dir(&subdir).unwrap();
        let link = dir.join("link");
        symlink(&dir, &link).unwrap();
        assert!(write_eml_batch_item(
            &link.join("sub"),
            "Refused",
            b"new",
            &OfflineTransferTransport
        )
        .is_err());
        assert!(write_eml_batch_item(
            &subdir.join(".."),
            "Refused",
            b"new",
            &OfflineTransferTransport
        )
        .is_err());
        assert!(!subdir.join("Refused.eml").exists());

        let incomplete = dir.join("failed.eml");
        fs::write(&incomplete, b"partial").unwrap();
        drop(UnlinkOnErrorGuard {
            path: &incomplete,
            armed: true,
        });
        assert!(!incomplete.exists());
    }

    #[test]
    fn export_local_message_and_mboxrd_roundtrip() {
        let profile = TempProfile::new("export");
        let mut host = TestHost::new(&profile.dir);

        let eml_file = profile.dir.join("msg.eml");
        let raw_eml = b"From: sender@example.invalid\nSubject: Exportable\n\nFrom body line\n>>From double quote\n";
        fs::write(&eml_file, raw_eml).unwrap();
        let pick = host.call("mail:emlPick", json!({ "paths": [eml_file] }));
        let job_id = pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        call_mbox_start_and_wait(&mut host, json!({ "jobId": job_id, "folderId": ARCHIVE_ID }));

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let msg_id: String = conn
            .query_row("SELECT id FROM messages LIMIT 1", [], |r| r.get(0))
            .unwrap();
        drop(conn);

        let export_dir = profile.dir.canonicalize().unwrap();
        let out_eml = export_dir.join("exported.eml");
        let eml_res = host.call(
            "mail:exportLocalMessage",
            json!({ "accountId": ACCOUNT_ID, "emailId": msg_id, "filePath": out_eml }),
        );
        assert_eq!(eml_res["value"]["success"], true);
        assert_eq!(fs::read(&out_eml).unwrap(), raw_eml);

        // Existing destination is never overwritten and leaves no staging dirs behind.
        fs::write(&out_eml, b"stale-eml-bytes").unwrap();
        let eml_overwrite_res = host.call(
            "mail:exportLocalMessage",
            json!({ "accountId": ACCOUNT_ID, "emailId": msg_id, "filePath": out_eml }),
        );
        assert_eq!(eml_overwrite_res["value"]["success"], false);
        assert_eq!(fs::read(&out_eml).unwrap(), b"stale-eml-bytes");
        assert!(!fs::read_dir(&export_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with(".morrow-eml-")));

        let review = host.call(
            "mail:exportLocalMbox",
            json!({
                "accountId": ACCOUNT_ID,
                "action": "review",
                "sources": [{ "id": msg_id, "folderId": ARCHIVE_ID }]
            }),
        );
        assert_eq!(review["value"]["success"], true);
        let proof = review["value"]["data"]["proof"]
            .as_str()
            .unwrap()
            .to_owned();

        let bad_save = host.call(
            "mail:exportLocalMbox",
            json!({
                "accountId": ACCOUNT_ID,
                "action": "save",
                "proof": "bad-proof",
                "sources": [{ "id": msg_id, "folderId": ARCHIVE_ID }],
                "filePath": profile.dir.join("bad.mbox")
            }),
        );
        assert_eq!(bad_save["value"]["success"], false);

        let out_mbox = export_dir.join("archive.mbox");
        let saved = host.call(
            "mail:exportLocalMbox",
            json!({
                "accountId": ACCOUNT_ID,
                "action": "save",
                "proof": proof,
                "sources": [{ "id": msg_id, "folderId": ARCHIVE_ID }],
                "filePath": out_mbox
            }),
        );
        assert_eq!(saved["value"]["success"], true);
        assert_eq!(saved["value"]["data"]["count"], 1);
        let exported = fs::read(&out_mbox).unwrap();
        let f = File::open(&out_mbox).unwrap();
        let roundtrip: Vec<_> = reader::entries(PhysicalLines::new(&f), 0, import::Variant::Mboxrd)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(roundtrip.len(), 1);
        assert_eq!(roundtrip[0].raw.as_deref(), Some(raw_eml.as_slice()));
        assert!(!exported.is_empty());
    }

    #[test]
    fn transfer_to_local_offline_boundary_and_existing_receipt() {
        let profile = TempProfile::new("transfer");
        let mut host = TestHost::new(&profile.dir);

        let mail_db = Connection::open(profile.dir.join("mail.sqlite")).unwrap();
        mail_db
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER NOT NULL, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, mail_transport TEXT, gmail_generation INTEGER, email TEXT);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, date_iso TEXT, date_source TEXT, unread INTEGER, starred INTEGER, replied INTEGER, forwarded INTEGER, is_draft INTEGER, draft_pending INTEGER, body_complete INTEGER, body_retry_blocked INTEGER, list_sort_ts INTEGER);",
            )
            .unwrap();
        mail_db
            .execute(
                "INSERT INTO accounts VALUES('acct-1',1700000000,'u','imap.invalid',993,1,'imap',NULL,'u@example.invalid')",
                [],
            )
            .unwrap();
        mail_db
            .execute(
                "INSERT INTO messages VALUES('m1','acct-1','INBOX',42,99,NULL,NULL,'2026-01-01T00:00:00Z','header',1,0,0,0,0,0,0,0,100)",
                [],
            )
            .unwrap();
        mail_db
            .execute(
                "INSERT INTO messages VALUES('m-draft','acct-1','Drafts',0,0,'<draft@example.invalid>',NULL,'2026-01-01T00:00:00Z','header',0,0,0,0,1,0,1,0,90)",
                [],
            )
            .unwrap();

        let source = lookup_transfer_source(&mail_db, "acct-1", "m1").unwrap();
        let computed_key = compute_transfer_source_key(&mail_db, &source).unwrap();
        let expected_node_key = sha256_hex(
            serde_json::to_string(&json!([
                "acct-1",
                1700000000_i64,
                "u",
                "imap.invalid",
                993,
                1,
                "imap",
                Value::Null,
                ["INBOX", 99, 42, Value::Null]
            ]))
            .unwrap()
            .as_bytes(),
        );
        assert_eq!(computed_key, expected_node_key);

        let draft_res = host.call(
            "mail:transferToLocal",
            json!({ "mode": "copy", "accountId": "acct-1", "emailId": "m-draft", "folderId": ARCHIVE_ID }),
        );
        assert_eq!(draft_res["value"]["error"]["code"], "unsupported");

        let offline_res = host.call(
            "mail:transferToLocal",
            json!({ "mode": "copy", "accountId": "acct-1", "emailId": "m1", "folderId": ARCHIVE_ID }),
        );
        assert_eq!(offline_res["value"]["error"]["code"], "local_copy");
    }

    #[test]
    fn reader_window_blocks_management_channels_and_enforces_export_seed() {
        let profile = TempProfile::new("reader-window");
        let raw_eml =
            b"From: Alice <alice@example.invalid>\r\nSubject: Seeded\r\n\r\nHello\r\n".to_vec();
        let seed_archive = parse_archive(
            &raw_eml,
            &SourceHint {
                date: Some("2026-01-01T00:00:00Z".into()),
                date_source: "header".into(),
                folder_id: "local:inbox".into(),
                account_email: "local@example.invalid".into(),
                replied: None,
                forwarded: None,
                imported_from_mbox: false,
            },
        )
        .unwrap();
        let stored_id = {
            let mut store = LocalStore::open(&profile.dir).unwrap();
            store
                .save_message("seed-k1", ARCHIVE_ID, &seed_archive, false, false, None)
                .unwrap()
                .message_id
        };

        struct ScopedReaderHost {
            dir: PathBuf,
            seed: Option<Value>,
        }
        impl SpokeHost for ScopedReaderHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir)
            }
            fn window(&self) -> Window {
                Window::Reader
            }
            fn reader_seed(&self) -> Option<&Value> {
                self.seed.as_ref()
            }
            fn emit_event(&mut self, _channel: &str, _payload: Value) {}
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        }

        let mut reader_host = ScopedReaderHost {
            dir: profile.dir.clone(),
            seed: Some(json!({ "accountId": ACCOUNT_ID, "messageId": stored_id })),
        };
        for channel in [
            "mail:mboxPick",
            "mail:emlPick",
            "mail:mboxJobs",
            "mail:mboxStatus",
            "mail:mboxStart",
            "mail:mboxCancel",
            "mail:mboxDiscard",
            "mail:manageLocalFolder",
            "mail:transferToLocal",
            "mail:exportLocalMbox",
            "mail:getIncompleteBodyTarget",
        ] {
            assert!(
                dispatch(&mut reader_host, channel, &json!({})).is_none(),
                "Reader window must reject {channel}"
            );
        }
        // Main window leaves mail:localFolders to desktop-runtime's baseline handler.
        let mut main_host = TestHost::new(&profile.dir);
        assert!(dispatch(&mut main_host, "mail:localFolders", &json!({})).is_none());

        // Reader allows read-only mail:localFolders without creating missing sqlite or when seeded.
        let empty_profile = TempProfile::new("reader-no-db");
        let mut reader_no_db = ScopedReaderHost {
            dir: empty_profile.dir.clone(),
            seed: Some(json!({ "accountId": "acct-1", "messageId": "m-1" })),
        };
        let lf_empty = dispatch(&mut reader_no_db, "mail:localFolders", &json!({})).unwrap();
        assert_eq!(lf_empty["value"]["success"], true);
        assert!(lf_empty["value"]["data"].is_null());
        assert!(!empty_profile.dir.join("local-folders.sqlite").exists());

        let lf_ok = dispatch(&mut reader_host, "mail:localFolders", &json!({})).unwrap();
        assert_eq!(lf_ok["value"]["success"], true);
        assert_eq!(lf_ok["value"]["data"]["id"], ACCOUNT_ID);

        // Reader allows seed-scoped mail:moveLocalMessage and rejects cross/multi-item moves.
        let cross_move = dispatch(
            &mut reader_host,
            "mail:moveLocalMessage",
            &json!({
                "mode": "copy",
                "accountId": ACCOUNT_ID,
                "folderId": TRASH_ID,
                "items": [{ "emailId": "local-message:other" }],
            }),
        )
        .unwrap();
        assert_eq!(cross_move["value"]["success"], false);
        assert_eq!(cross_move["value"]["error"]["code"], "invalid");

        let multi_move = dispatch(
            &mut reader_host,
            "mail:moveLocalMessage",
            &json!({
                "mode": "copy",
                "accountId": ACCOUNT_ID,
                "folderId": TRASH_ID,
                "items": [{ "emailId": stored_id }, { "emailId": "local-message:other" }],
            }),
        )
        .unwrap();
        assert_eq!(multi_move["value"]["success"], false);
        assert_eq!(multi_move["value"]["error"]["code"], "invalid");

        let ok_move = dispatch(
            &mut reader_host,
            "mail:moveLocalMessage",
            &json!({
                "mode": "copy",
                "accountId": ACCOUNT_ID,
                "folderId": TRASH_ID,
                "items": [{ "emailId": stored_id }],
            }),
        )
        .unwrap();
        assert_eq!(ok_move["value"]["success"], true);

        let out_wrong = profile.dir.join("wrong.eml");
        let mismatch = dispatch(
            &mut reader_host,
            "mail:exportLocalMessage",
            &json!({ "accountId": ACCOUNT_ID, "emailId": "local-message:other", "filePath": out_wrong }),
        )
        .unwrap();
        assert_eq!(mismatch["error"], "Unknown message");
        assert!(!out_wrong.exists());

        let out_ok = profile.dir.canonicalize().unwrap().join("seed.eml");
        let allowed = dispatch(
            &mut reader_host,
            "mail:exportLocalMessage",
            &json!({ "accountId": ACCOUNT_ID, "emailId": stored_id, "filePath": out_ok }),
        )
        .unwrap();
        assert_eq!(allowed["value"]["success"], true);
        assert_eq!(fs::read(&out_ok).unwrap(), raw_eml);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_hardlink_guards_reject_unsafe_paths_and_dbs() {
        use std::os::unix::fs::symlink;

        let profile = TempProfile::new("links");
        let real_target = profile.dir.join("real.txt");
        fs::write(&real_target, b"real").unwrap();
        let sym_db = profile.dir.join("local-folders.sqlite");
        symlink(&real_target, &sym_db).unwrap();
        assert!(LocalStore::open(&profile.dir).is_err());
        let _ = fs::remove_file(&sym_db);

        let hard_mail_db = profile.dir.join("mail.sqlite");
        fs::hard_link(&real_target, &hard_mail_db).unwrap();
        assert!(open_readonly_mail_db(&profile.dir).is_err());
        let _ = fs::remove_file(&hard_mail_db);

        let mut host = TestHost::new(&profile.dir);
        let sym_out = profile.dir.join("sym-export.eml");
        symlink(&real_target, &sym_out).unwrap();
        let raw_eml = b"From: Alice <alice@example.invalid>\r\nSubject: X\r\n\r\nBody\r\n".to_vec();
        let archive = parse_archive(
            &raw_eml,
            &SourceHint {
                date: Some("2026-01-01T00:00:00Z".into()),
                date_source: "header".into(),
                folder_id: "local:inbox".into(),
                account_email: "local@example.invalid".into(),
                replied: None,
                forwarded: None,
                imported_from_mbox: false,
            },
        )
        .unwrap();
        let saved_id = LocalStore::open(&profile.dir)
            .unwrap()
            .save_message("sym-k1", ARCHIVE_ID, &archive, false, false, None)
            .unwrap()
            .message_id;
        let export_res = host.call(
            "mail:exportLocalMessage",
            json!({ "accountId": ACCOUNT_ID, "emailId": saved_id, "filePath": sym_out }),
        );
        assert_eq!(export_res["value"]["success"], false);
        assert_eq!(fs::read(&real_target).unwrap(), b"real");

        let hard_out = profile.dir.join("hard-export.eml");
        fs::hard_link(&real_target, &hard_out).unwrap();
        let hard_res = host.call(
            "mail:exportLocalMessage",
            json!({ "accountId": ACCOUNT_ID, "emailId": saved_id, "filePath": hard_out }),
        );
        assert_eq!(hard_res["value"]["success"], false);
        assert_eq!(fs::read(&real_target).unwrap(), b"real");

        use std::os::unix::fs::PermissionsExt;
        let export_dir = profile.dir.canonicalize().unwrap();
        let existing_out = export_dir.join("existing-export.eml");
        fs::write(&existing_out, b"previous-content").unwrap();
        let replace_res = host.call(
            "mail:exportLocalMessage",
            json!({ "accountId": ACCOUNT_ID, "emailId": saved_id, "filePath": existing_out }),
        );
        assert_eq!(replace_res["value"]["success"], false);
        assert_eq!(fs::read(&existing_out).unwrap(), b"previous-content");

        let fresh_out = export_dir.join("fresh-export.eml");
        let fresh_res = host.call(
            "mail:exportLocalMessage",
            json!({ "accountId": ACCOUNT_ID, "emailId": saved_id, "filePath": fresh_out }),
        );
        assert_eq!(fresh_res["value"]["success"], true);
        assert_eq!(fs::read(&fresh_out).unwrap(), raw_eml);
        assert_eq!(
            fs::symlink_metadata(&fresh_out)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let leftover_stage = fs::read_dir(&export_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with(".morrow-eml-"));
        assert!(!leftover_stage);
    }

    #[test]
    fn get_incomplete_body_target_validates_mail_db() {
        let profile = TempProfile::new("incomplete");
        let mut host = TestHost::new(&profile.dir);

        assert_eq!(
            host.call(
                "mail:getIncompleteBodyTarget",
                json!({ "accountId": "acct-1" })
            )["value"]["data"],
            Value::Null
        );

        let mail_db = Connection::open(profile.dir.join("mail.sqlite")).unwrap();
        mail_db
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, uid INTEGER, is_draft INTEGER, draft_pending INTEGER, body_complete INTEGER, body_retry_blocked INTEGER, list_sort_ts INTEGER);",
            )
            .unwrap();
        mail_db
            .execute("INSERT INTO accounts VALUES('acct-1')", [])
            .unwrap();
        mail_db
            .execute(
                "INSERT INTO messages VALUES('m-incomplete','acct-1',10,0,0,0,0,500)",
                [],
            )
            .unwrap();
        mail_db
            .execute(
                "INSERT INTO messages VALUES('m-blocked','acct-1',11,0,0,0,1,900)",
                [],
            )
            .unwrap();

        let found = host.call(
            "mail:getIncompleteBodyTarget",
            json!({ "accountId": "acct-1" }),
        );
        assert_eq!(
            found["value"]["data"],
            json!({ "accountId": "acct-1", "messageId": "m-incomplete" })
        );
    }

    #[test]
    fn online_transfer_to_local_verifies_destination_and_blocks_retry_on_unknown_removal() {
        use std::cell::Cell;
        let profile = TempProfile::new("online-transfer");
        let mail_db = Connection::open(profile.dir.join("mail.sqlite")).unwrap();
        mail_db
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER NOT NULL, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, mail_transport TEXT, gmail_generation INTEGER, email TEXT);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, date_iso TEXT, date_source TEXT, unread INTEGER, starred INTEGER, replied INTEGER, forwarded INTEGER, is_draft INTEGER, draft_pending INTEGER, body_complete INTEGER, body_retry_blocked INTEGER, list_sort_ts INTEGER);
                 INSERT INTO accounts VALUES('acct-1',1700000000,'u','imap.invalid',993,1,'imap',NULL,'u@example.invalid');
                 INSERT INTO messages VALUES('m1','acct-1','INBOX',42,99,'<m1@example.invalid>',NULL,'2026-01-01T00:00:00Z','header',1,0,0,0,0,0,0,0,100);
                 INSERT INTO messages VALUES('m2','acct-1','INBOX',43,99,'<m2@example.invalid>',NULL,'2026-01-01T00:00:00Z','header',0,0,0,0,0,0,0,0,101);",
            )
            .unwrap();
        drop(mail_db);

        struct OnlineMockHost {
            dir: PathBuf,
            window: Window,
            seed: Option<Value>,
            events: Vec<String>,
        }
        impl SpokeHost for OnlineMockHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir)
            }
            fn window(&self) -> Window {
                self.window
            }
            fn reader_seed(&self) -> Option<&Value> {
                self.seed.as_ref()
            }
            fn emit_event(&mut self, channel: &str, _payload: Value) {
                self.events.push(channel.to_owned());
            }
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        }

        struct MockTransport {
            raw: Vec<u8>,
            remove_calls: Cell<usize>,
            next_outcome: Cell<u8>,
        }
        impl TransferTransport for MockTransport {
            fn fetch_raw(
                &mut self,
                _req: &TransferFetchRequest,
            ) -> Result<Vec<u8>, TransferFetchError> {
                Ok(self.raw.clone())
            }
            fn remove_source(&mut self, _req: &TransferRemoveRequest) -> TransferRemoveOutcome {
                self.remove_calls.set(self.remove_calls.get() + 1);
                match self.next_outcome.get() {
                    0 => TransferRemoveOutcome::NotRemoved {
                        detail: "Not removed before send".into(),
                    },
                    1 => TransferRemoveOutcome::Unknown {
                        detail: "Outcome ambiguous".into(),
                    },
                    _ => TransferRemoveOutcome::Removed {
                        cache_refresh_pending: false,
                        detail: "Source moved".into(),
                    },
                }
            }
        }

        let raw = b"From: a@example.invalid\r\nSubject: Online\r\n\r\nBody\r\n".to_vec();
        let mut host = OnlineMockHost {
            dir: profile.dir.clone(),
            window: Window::Main,
            seed: None,
            events: Vec::new(),
        };
        let mut transport = MockTransport {
            raw,
            remove_calls: Cell::new(0),
            next_outcome: Cell::new(0),
        };

        // 1. NotRemoved retains local copy and allows explicit retry; later Removed succeeds.
        let r1 = dispatch_transfer_to_local_with_transport(
            &mut host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "m1", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(r1["value"]["data"]["status"], "remote_failed");
        transport.next_outcome.set(2);
        let r1_retry = dispatch_transfer_to_local_with_transport(
            &mut host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "m1", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(r1_retry["value"]["data"]["status"], "moved");
        assert_eq!(transport.remove_calls.get(), 2);

        // 2. Re-running an already moved message does NOT call remove again.
        let r1_again = dispatch_transfer_to_local_with_transport(
            &mut host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "m1", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(r1_again["value"]["data"]["status"], "moved");
        assert_eq!(transport.remove_calls.get(), 2);

        // 3. Unknown outcome persists remote_unknown and permanently blocks automatic retry.
        transport.next_outcome.set(1);
        let r2 = dispatch_transfer_to_local_with_transport(
            &mut host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "m2", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(r2["value"]["data"]["status"], "remote_unknown");
        assert_eq!(transport.remove_calls.get(), 3);
        transport.next_outcome.set(2);
        let r2_blocked = dispatch_transfer_to_local_with_transport(
            &mut host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "m2", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(r2_blocked["value"]["data"]["status"], "remote_unknown");
        assert_eq!(transport.remove_calls.get(), 3);

        // 4. Reader and non-Main windows remain strictly rejected (Window::Main-only).
        host.window = Window::Reader;
        host.seed = Some(json!({ "accountId": "acct-1", "messageId": "m2" }));
        assert!(
            dispatch_transfer_to_local_with_transport(
                &mut host,
                &json!({ "mode": "copy", "accountId": "acct-1", "emailId": "m2", "folderId": ARCHIVE_ID }),
                &mut transport,
            )
            .is_none(),
            "Reader window must not be admitted for mail:transferToLocal"
        );

        host.window = Window::Compose;
        assert!(
            dispatch_transfer_to_local_with_transport(
                &mut host,
                &json!({ "mode": "copy", "accountId": "acct-1", "emailId": "m2", "folderId": ARCHIVE_ID }),
                &mut transport,
            )
            .is_none(),
            "Compose window must return None for mail:transferToLocal"
        );
    }

    #[test]
    fn multi_label_gmail_moves_from_inbox_and_work_each_remove_corresponding_label() {
        use std::cell::RefCell;

        let profile = TempProfile::new("gmail-multi-label");
        let mail_db = Connection::open(profile.dir.join("mail.sqlite")).unwrap();
        mail_db
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER NOT NULL, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, mail_transport TEXT, gmail_generation INTEGER, email TEXT);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, date_iso TEXT, date_source TEXT, unread INTEGER, starred INTEGER, replied INTEGER, forwarded INTEGER, is_draft INTEGER, draft_pending INTEGER, body_complete INTEGER, body_retry_blocked INTEGER, list_sort_ts INTEGER);
                 INSERT INTO accounts VALUES('g1',1700000000,'u@gmail.com','imap.gmail.com',993,1,'gmail_api',1,'u@gmail.com');
                 INSERT INTO messages VALUES('m-inbox','g1','INBOX',10,1,'<gm1@example.invalid>','gm-1','2026-01-01T00:00:00Z','header',1,0,0,0,0,0,1,0,100);
                 INSERT INTO messages VALUES('m-work','g1','Work',11,1,'<gm1@example.invalid>','gm-1','2026-01-01T00:00:00Z','header',1,0,0,0,0,0,1,0,100);",
            )
            .unwrap();
        let inbox_src = lookup_transfer_source(&mail_db, "g1", "m-inbox").unwrap();
        let work_src = lookup_transfer_source(&mail_db, "g1", "m-work").unwrap();
        assert_ne!(
            compute_transfer_source_key(&mail_db, &inbox_src).unwrap(),
            compute_transfer_source_key(&mail_db, &work_src).unwrap()
        );
        drop(mail_db);

        struct MockHost {
            dir: PathBuf,
        }
        impl SpokeHost for MockHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir)
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _channel: &str, _payload: Value) {}
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        }

        struct RecordingTransport {
            raw: Vec<u8>,
            removed_folders: RefCell<Vec<String>>,
        }
        impl TransferTransport for RecordingTransport {
            fn fetch_raw(
                &mut self,
                _req: &TransferFetchRequest,
            ) -> Result<Vec<u8>, TransferFetchError> {
                Ok(self.raw.clone())
            }
            fn remove_source(&mut self, req: &TransferRemoveRequest) -> TransferRemoveOutcome {
                self.removed_folders
                    .borrow_mut()
                    .push(req.folder_path.clone());
                TransferRemoveOutcome::Removed {
                    cache_refresh_pending: false,
                    detail: format!("Removed {}", req.folder_path),
                }
            }
        }

        let mut host = MockHost {
            dir: profile.dir.clone(),
        };
        let mut transport = RecordingTransport {
            raw: b"From: a@example.invalid\r\nSubject: Multi\r\n\r\nBody\r\n".to_vec(),
            removed_folders: RefCell::new(Vec::new()),
        };

        let r_inbox = dispatch_transfer_to_local_with_transport(
            &mut host,
            &json!({ "mode": "move", "accountId": "g1", "emailId": "m-inbox", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(r_inbox["value"]["data"]["status"], "moved");

        let r_work = dispatch_transfer_to_local_with_transport(
            &mut host,
            &json!({ "mode": "move", "accountId": "g1", "emailId": "m-work", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(r_work["value"]["data"]["status"], "moved");

        assert_eq!(
            *transport.removed_folders.borrow(),
            vec!["INBOX".to_owned(), "Work".to_owned()]
        );
    }

    #[test]
    fn r11_stale_transfers_receipt_after_move_and_trash_reconciles_recopy_reimport_and_transfer() {
        let profile = TempProfile::new("r11-stale-transfers");
        let mut host = TestHost::new(&profile.dir);

        let custom = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "create", "name": "Custom" }),
        )["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let other = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "create", "name": "Other" }),
        )["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let eml_path = profile.dir.join("reimport.eml");
        fs::write(
            &eml_path,
            b"From: a@example.invalid\r\nSubject: Reimportable\r\n\r\nBody\r\n",
        )
        .unwrap();
        let pick1 = host.call("mail:emlPick", json!({ "paths": [&eml_path] }));
        let job1 = pick1["value"]["data"]["id"].as_str().unwrap().to_owned();
        let start1 = call_mbox_start_and_wait(&mut host, json!({ "jobId": job1, "folderId": &custom }));
        assert_eq!(start1["value"]["data"]["imported"], 1);
        assert_eq!(start1["value"]["data"]["skipped"], 0);

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let m1_id: String = conn
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1",
                params![&custom],
                |r| r.get(0),
            )
            .unwrap();
        drop(conn);

        // 1. Copy M1 -> Other (M2), trash M2, then re-copy M1 -> Other MUST create a new copy in Other.
        let cp1 = host.call(
            "mail:moveLocalMessage",
            json!({ "mode": "copy", "accountId": ACCOUNT_ID, "folderId": &other, "emailId": &m1_id }),
        );
        assert_eq!(cp1["value"]["success"], true);
        let m2_id = cp1["value"]["data"][0]["message_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            host.call(
                "mail:moveLocalMessage",
                json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": &m2_id }),
            )["value"]["success"],
            true
        );

        let cp2 = host.call(
            "mail:moveLocalMessage",
            json!({ "mode": "copy", "accountId": ACCOUNT_ID, "folderId": &other, "emailId": &m1_id }),
        );
        assert_eq!(cp2["value"]["success"], true);
        let m3_id = cp2["value"]["data"][0]["message_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(m3_id, m2_id);

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let other_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE folder_id = ?1",
                params![&other],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(other_count, 1);
        drop(conn);

        // 2. Move M1 from Custom -> Trash, then re-import the same EML into Custom MUST import instead of skipping.
        assert_eq!(
            host.call(
                "mail:moveLocalMessage",
                json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": &m1_id }),
            )["value"]["success"],
            true
        );
        let pick2 = host.call("mail:emlPick", json!({ "paths": [&eml_path] }));
        let job2 = pick2["value"]["data"]["id"].as_str().unwrap().to_owned();
        let start2 = call_mbox_start_and_wait(&mut host, json!({ "jobId": job2, "folderId": &custom }));
        assert_eq!(start2["value"]["data"]["imported"], 1);
        assert_eq!(start2["value"]["data"]["skipped"], 0);

        // 3. Server transfer: copy srv-1 to Archive -> move local copy to Trash -> move srv-1 to Archive.
        seed_transfer_mail_db(&profile.dir, &["srv-1", "srv-2"]);
        let mut xfer_host = MockTransferHost {
            dir: profile.dir.clone(),
        };
        let mut transport = ToggleTransport::new(
            b"From: s@example.invalid\r\nSubject: Server\r\n\r\nServer body\r\n".to_vec(),
        );

        let copy_srv1 = dispatch_transfer_to_local_with_transport(
            &mut xfer_host,
            &json!({ "mode": "copy", "accountId": "acct-1", "emailId": "srv-1", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(copy_srv1["value"]["data"]["status"], "copied");
        let archived_id = copy_srv1["value"]["data"]["localId"]
            .as_str()
            .unwrap()
            .to_owned();

        // Trash the local archive copy.
        assert_eq!(
            host.call(
                "mail:moveLocalMessage",
                json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": &archived_id }),
            )["value"]["success"],
            true
        );

        // Moving srv-1 offline must fail WITHOUT deleting server source!
        transport.offline.set(true);
        let offline_move = dispatch_transfer_to_local_with_transport(
            &mut xfer_host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "srv-1", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(offline_move["value"]["success"], false);
        assert_eq!(offline_move["value"]["error"]["code"], "local_copy");
        assert_eq!(transport.remove_calls.get(), 0);

        // Moving srv-1 online creates a fresh Archive copy BEFORE calling remove_source.
        transport.offline.set(false);
        let online_move = dispatch_transfer_to_local_with_transport(
            &mut xfer_host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "srv-1", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(online_move["value"]["data"]["status"], "moved");
        assert_eq!(transport.remove_calls.get(), 1);
        let fresh_id = online_move["value"]["data"]["localId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(fresh_id, archived_id);

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let fresh_folder: String = conn
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                params![&fresh_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fresh_folder, ARCHIVE_ID);

        // 4. Pre-fix stale receipt row in DB (status='copied' pointing to a trashed message) is ignored.
        conn.execute(
            "INSERT INTO transfers(source_key, destination, message_id, status, detail) VALUES('legacy-stale', ?1, ?2, 'copied', '')",
            params![&custom, &archived_id],
        )
        .unwrap();
        drop(conn);
        let store = LocalStore::open(&profile.dir).unwrap();
        assert!(store.receipt("legacy-stale", &custom).unwrap().is_none());
        assert!(store.source_receipt("legacy-stale").unwrap().is_none());
        drop(store);

        // 5. remote_unknown moved to Trash preserves anti-retry guard and restores Archive copy without calling remove_source again.
        transport.unknown_remove.set(true);
        let unk = dispatch_transfer_to_local_with_transport(
            &mut xfer_host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "srv-2", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(unk["value"]["data"]["status"], "remote_unknown");
        assert_eq!(transport.remove_calls.get(), 2);
        let unk_id = unk["value"]["data"]["localId"].as_str().unwrap().to_owned();

        assert_eq!(
            host.call(
                "mail:moveLocalMessage",
                json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": &unk_id }),
            )["value"]["success"],
            true
        );

        transport.unknown_remove.set(false);
        let retry_unk = dispatch_transfer_to_local_with_transport(
            &mut xfer_host,
            &json!({ "mode": "move", "accountId": "acct-1", "emailId": "srv-2", "folderId": ARCHIVE_ID }),
            &mut transport,
        )
        .unwrap();
        assert_eq!(retry_unk["value"]["data"]["status"], "remote_unknown");
        assert_eq!(transport.remove_calls.get(), 2);
        let restored_unk_id = retry_unk["value"]["data"]["localId"]
            .as_str()
            .unwrap()
            .to_owned();
        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let restored_folder: String = conn
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                params![&restored_unk_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(restored_folder, ARCHIVE_ID);
    }

    #[test]
    fn r11_eml_import_rejects_message_over_256_attachments() {
        let profile = TempProfile::new("r11-over-256-eml");
        let mut host = TestHost::new(&profile.dir);
        let eml_path = profile.dir.join("over256.eml");
        let mut raw = String::from(
            "From: a@example.invalid\r\nSubject: Over256\r\nContent-Type: multipart/mixed; boundary=\"b258\"\r\n\r\n",
        );
        for i in 0..258 {
            raw.push_str(&format!(
                "--b258\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"a{i}.bin\"\r\n\r\nX\r\n"
            ));
        }
        raw.push_str("--b258--\r\n");
        fs::write(&eml_path, raw.as_bytes()).unwrap();

        let pick = host.call("mail:emlPick", json!({ "paths": [&eml_path] }));
        let job_id = pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        let start = call_mbox_start_and_wait(
            &mut host,
            json!({ "jobId": job_id, "folderId": ARCHIVE_ID }),
        );
        assert_eq!(start["value"]["success"], true);
        assert_eq!(start["value"]["data"]["imported"], 0);
        assert_eq!(start["value"]["data"]["failed"], 1);
        assert!(!start["value"]["data"]["errors"].as_array().unwrap().is_empty());

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let msg_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        let att_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM attachments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg_count, 0);
        assert_eq!(att_count, 0);
    }

    struct MockTransferHost {
        dir: PathBuf,
    }

    impl SpokeHost for MockTransferHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn window(&self) -> Window {
            Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, _channel: &str, _payload: Value) {}
        fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    struct ToggleTransport {
        raw: Vec<u8>,
        offline: std::cell::Cell<bool>,
        unknown_remove: std::cell::Cell<bool>,
        remove_calls: std::cell::Cell<usize>,
    }

    impl ToggleTransport {
        fn new(raw: Vec<u8>) -> Self {
            Self {
                raw,
                offline: std::cell::Cell::new(false),
                unknown_remove: std::cell::Cell::new(false),
                remove_calls: std::cell::Cell::new(0),
            }
        }
    }

    impl TransferTransport for ToggleTransport {
        fn fetch_raw(
            &mut self,
            _req: &TransferFetchRequest,
        ) -> Result<Vec<u8>, TransferFetchError> {
            if self.offline.get() {
                Err(TransferFetchError::Offline)
            } else {
                Ok(self.raw.clone())
            }
        }
        fn remove_source(&mut self, _req: &TransferRemoveRequest) -> TransferRemoveOutcome {
            self.remove_calls.set(self.remove_calls.get() + 1);
            if self.unknown_remove.get() {
                TransferRemoveOutcome::Unknown {
                    detail: "Outcome unknown".into(),
                }
            } else {
                TransferRemoveOutcome::Removed {
                    cache_refresh_pending: false,
                    detail: "Removed".into(),
                }
            }
        }
    }

    fn seed_transfer_mail_db(profile_dir: &Path, email_ids: &[&str]) {
        let mail_db = Connection::open(profile_dir.join("mail.sqlite")).unwrap();
        mail_db
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER NOT NULL, username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, mail_transport TEXT, gmail_generation INTEGER, email TEXT);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, date_iso TEXT, date_source TEXT, unread INTEGER, starred INTEGER, replied INTEGER, forwarded INTEGER, is_draft INTEGER, draft_pending INTEGER, body_complete INTEGER, body_retry_blocked INTEGER, list_sort_ts INTEGER);
                 INSERT INTO accounts VALUES('acct-1',1700000000,'u','imap.invalid',993,1,'imap',NULL,'u@example.invalid');",
            )
            .unwrap();
        for (idx, email_id) in email_ids.iter().enumerate() {
            let uid = 50 + i64::try_from(idx).unwrap();
            let sort_ts = 100 + i64::try_from(idx).unwrap();
            mail_db
                .execute(
                    "INSERT INTO messages VALUES(?1,'acct-1','INBOX',?2,99,?3,NULL,'2026-01-01T00:00:00Z','header',1,0,0,0,0,0,1,0,?4)",
                    params![email_id, uid, format!("<{email_id}@example.invalid>"), sort_ts],
                )
                .unwrap();
        }
    }

    #[test]
    fn r11_save_message_preserves_finalized_receipt_after_trash_and_recopy() {
        let profile = TempProfile::new("r11-save-message-finalized");
        let mut host = TestHost::new(&profile.dir);
        seed_transfer_mail_db(&profile.dir, &["srv-unk", "srv-moved"]);

        let mut xfer_host = MockTransferHost {
            dir: profile.dir.clone(),
        };
        let mut transport = ToggleTransport::new(
            b"From: s@example.invalid\r\nSubject: Server\r\n\r\nServer body\r\n".to_vec(),
        );

        for (idx, (email_id, unknown, expected_status, expected_detail)) in [
            ("srv-unk", true, "remote_unknown", "Outcome unknown"),
            ("srv-moved", false, "moved", "Removed"),
        ]
        .into_iter()
        .enumerate()
        {
            transport.unknown_remove.set(unknown);
            let moved = dispatch_transfer_to_local_with_transport(
                &mut xfer_host,
                &json!({ "mode": "move", "accountId": "acct-1", "emailId": email_id, "folderId": ARCHIVE_ID }),
                &mut transport,
            )
            .unwrap();
            assert_eq!(moved["value"]["data"]["status"], expected_status);
            assert_eq!(moved["value"]["data"]["detail"], expected_detail);
            assert_eq!(transport.remove_calls.get(), idx + 1);
            let orig_id = moved["value"]["data"]["localId"].as_str().unwrap().to_owned();

            assert_eq!(
                host.call(
                    "mail:moveLocalMessage",
                    json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": &orig_id }),
                )["value"]["success"],
                true
            );

            let recopy = dispatch_transfer_to_local_with_transport(
                &mut xfer_host,
                &json!({ "mode": "copy", "accountId": "acct-1", "emailId": email_id, "folderId": ARCHIVE_ID }),
                &mut transport,
            )
            .unwrap();
            assert_eq!(recopy["value"]["data"]["status"], expected_status);
            assert_eq!(recopy["value"]["data"]["detail"], expected_detail);
            assert_ne!(recopy["value"]["data"]["localId"].as_str().unwrap(), orig_id);
            assert_eq!(transport.remove_calls.get(), idx + 1);

            transport.unknown_remove.set(false);
            let remove_again = dispatch_transfer_to_local_with_transport(
                &mut xfer_host,
                &json!({ "mode": "move", "accountId": "acct-1", "emailId": email_id, "folderId": ARCHIVE_ID }),
                &mut transport,
            )
            .unwrap();
            assert_eq!(remove_again["value"]["data"]["status"], expected_status);
            assert_eq!(remove_again["value"]["data"]["detail"], expected_detail);
            assert_eq!(transport.remove_calls.get(), idx + 1);
        }
    }

    #[test]
    fn r11_move_copied_message_into_folder_with_trashed_finalized_receipt_preserves_guard() {
        let profile = TempProfile::new("r11-reconcile-trashed-finalized");
        let mut host = TestHost::new(&profile.dir);
        let custom = host.call(
            "mail:manageLocalFolder",
            json!({ "action": "create", "name": "Custom" }),
        )["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        seed_transfer_mail_db(&profile.dir, &["srv-unk", "srv-moved"]);

        let mut xfer_host = MockTransferHost {
            dir: profile.dir.clone(),
        };
        let mut transport = ToggleTransport::new(
            b"From: s@example.invalid\r\nSubject: Server\r\n\r\nServer body\r\n".to_vec(),
        );

        for (idx, (email_id, unknown, expected_status, expected_detail)) in [
            ("srv-unk", true, "remote_unknown", "Outcome unknown"),
            ("srv-moved", false, "moved", "Removed"),
        ]
        .into_iter()
        .enumerate()
        {
            transport.unknown_remove.set(unknown);
            let moved = dispatch_transfer_to_local_with_transport(
                &mut xfer_host,
                &json!({ "mode": "move", "accountId": "acct-1", "emailId": email_id, "folderId": ARCHIVE_ID }),
                &mut transport,
            )
            .unwrap();
            assert_eq!(moved["value"]["data"]["status"], expected_status);
            assert_eq!(transport.remove_calls.get(), idx + 1);
            let archived_id = moved["value"]["data"]["localId"].as_str().unwrap().to_owned();

            let copied_to_custom = dispatch_transfer_to_local_with_transport(
                &mut xfer_host,
                &json!({ "mode": "copy", "accountId": "acct-1", "emailId": email_id, "folderId": &custom }),
                &mut transport,
            )
            .unwrap();
            assert_eq!(copied_to_custom["value"]["data"]["status"], "copied");
            let custom_id = copied_to_custom["value"]["data"]["localId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(transport.remove_calls.get(), idx + 1);

            assert_eq!(
                host.call(
                    "mail:moveLocalMessage",
                    json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": &archived_id }),
                )["value"]["success"],
                true
            );

            assert_eq!(
                host.call(
                    "mail:moveLocalMessage",
                    json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": ARCHIVE_ID, "emailId": &custom_id }),
                )["value"]["success"],
                true
            );

            let mail_db = Connection::open(profile.dir.join("mail.sqlite")).unwrap();
            let source = lookup_transfer_source(&mail_db, "acct-1", email_id).unwrap();
            let source_key = compute_transfer_source_key(&mail_db, &source).unwrap();
            drop(mail_db);

            let store = LocalStore::open(&profile.dir).unwrap();
            let receipt = store.receipt(&source_key, ARCHIVE_ID).unwrap().unwrap();
            assert_eq!(receipt.message_id, custom_id);
            assert_eq!(receipt.status, expected_status);
            assert_eq!(receipt.detail, expected_detail);
            drop(store);

            assert_eq!(
                host.call(
                    "mail:moveLocalMessage",
                    json!({ "mode": "move", "accountId": ACCOUNT_ID, "folderId": TRASH_ID, "emailId": &custom_id }),
                )["value"]["success"],
                true
            );

            transport.unknown_remove.set(false);
            let retry = dispatch_transfer_to_local_with_transport(
                &mut xfer_host,
                &json!({ "mode": "move", "accountId": "acct-1", "emailId": email_id, "folderId": ARCHIVE_ID }),
                &mut transport,
            )
            .unwrap();
            assert_eq!(retry["value"]["data"]["status"], expected_status);
            assert_eq!(retry["value"]["data"]["detail"], expected_detail);
            assert_eq!(transport.remove_calls.get(), idx + 1);
        }
    }

    #[test]
    fn async_mbox_and_eml_import_emit_live_progress_without_interrupted_status() {
        let profile = TempProfile::new("async-progress");
        let mut host = TestHost::new(&profile.dir);

        // Build a multi-message MBOX (>256 KiB) so staging/verifying/importing span multiple 64 KiB chunks.
        let mbox_file = profile.dir.join("multi.mbox");
        let pad = "A".repeat(8 * 1024);
        let mut mbox_bytes = String::new();
        for i in 0..32 {
            mbox_bytes.push_str(&format!(
                "From sender{i}@fixture.invalid Thu Jan  1 00:00:{:02} 1970\nFrom: Sender {i} <s{i}@example.invalid>\nSubject: Async MBOX {i}\nMessage-ID: <mbox-{i}@example.invalid>\n\nBody {i}\n{pad}\n",
                i % 60
            ));
        }
        fs::write(&mbox_file, mbox_bytes.as_bytes()).unwrap();

        let picked = host.call("mail:mboxPick", json!({ "paths": [&mbox_file] }));
        let mbox_job_id = picked["value"]["data"]["id"].as_str().unwrap().to_owned();
        let started = host.call(
            "mail:mboxStart",
            json!({ "jobId": &mbox_job_id, "folderId": ARCHIVE_ID, "variant": "mboxrd" }),
        );
        assert_eq!(started["value"]["success"], true);
        assert_eq!(started["value"]["data"]["running"], true);

        let mut saw_running_status = false;
        let mut saw_nonzero_phase_bytes = false;
        let mut saw_running_in_jobs = false;
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let st = host.call("mail:mboxStatus", json!({ "jobId": &mbox_job_id }));
            assert_eq!(st["value"]["success"], true);
            let data = &st["value"]["data"];
            assert_ne!(
                data["status"], "interrupted",
                "active MBOX import must never be rewritten to interrupted: {data}"
            );
            if data["running"] == true {
                saw_running_status = true;
                if data["phaseBytes"].as_u64().unwrap_or(0) > 0 {
                    saw_nonzero_phase_bytes = true;
                }
                let jobs = host.call("mail:mboxJobs", Value::Null);
                let active_row = jobs["value"]["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|j| j["id"] == mbox_job_id)
                    .unwrap();
                assert_ne!(active_row["status"], "interrupted");
                if active_row["running"] == true {
                    saw_running_in_jobs = true;
                }
            } else {
                assert_eq!(data["status"], "completed");
                assert_eq!(data["imported"], 32);
                assert_eq!(data["failed"], 0);
                break;
            }
            assert!(Instant::now() < deadline, "MBOX async import timed out");
            if !saw_running_status || !saw_nonzero_phase_bytes || !saw_running_in_jobs {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        assert!(saw_running_status, "expected to observe running=true on MBOX poll");
        assert!(saw_running_in_jobs, "expected to observe running=true in mboxJobs");
        assert!(saw_nonzero_phase_bytes, "expected phaseBytes > 0 during MBOX phases");
        assert!(
            host.events
                .iter()
                .any(|(ch, _)| ch == "mail:localFoldersUpdated"),
            "expected mail:localFoldersUpdated after MBOX completion"
        );
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!profile
                .dir
                .join(format!("local-folders.sqlite{suffix}"))
                .exists());
        }

        // Multi-file EML async import also reports running=true without false interrupted state.
        let mut eml_paths = Vec::new();
        let eml_pad = "B".repeat(90 * 1024);
        for i in 0..10 {
            let p = profile.dir.join(format!("msg-{i}.eml"));
            fs::write(
                &p,
                format!(
                    "From: Eml{i} <e{i}@example.invalid>\r\nSubject: Async EML {i}\r\nMessage-ID: <eml-{i}@example.invalid>\r\n\r\nEML {i}\r\n{eml_pad}\r\n"
                ),
            )
            .unwrap();
            eml_paths.push(p);
        }
        let eml_pick = host.call("mail:emlPick", json!({ "paths": eml_paths }));
        let eml_job_id = eml_pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        let eml_started = host.call(
            "mail:mboxStart",
            json!({ "jobId": &eml_job_id, "folderId": ARCHIVE_ID }),
        );
        assert_eq!(eml_started["value"]["success"], true);
        assert_eq!(eml_started["value"]["data"]["running"], true);

        let mut saw_eml_running = false;
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let st = host.call("mail:mboxStatus", json!({ "jobId": &eml_job_id }));
            let data = &st["value"]["data"];
            assert_ne!(
                data["status"], "interrupted",
                "active EML import must never be rewritten to interrupted: {data}"
            );
            if data["running"] == true {
                saw_eml_running = true;
            } else {
                assert_eq!(data["status"], "completed");
                assert_eq!(data["imported"], 10);
                break;
            }
            assert!(Instant::now() < deadline, "EML async import timed out");
            if !saw_eml_running {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        assert!(saw_eml_running, "expected to observe running=true on EML poll");
    }

    #[test]
    fn async_mbox_and_eml_cancel_mid_import_stops_safely_and_resumes_without_duplicates() {
        let profile = TempProfile::new("async-cancel-resume");
        let mut host = TestHost::new(&profile.dir);

        // 1. MBOX cooperative cancel after durable progress + resume without duplicates.
        let mbox_file = profile.dir.join("cancel.mbox");
        let mut mbox_bytes = String::new();
        let body_pad = "C".repeat(4 * 1024);
        for i in 0..80 {
            mbox_bytes.push_str(&format!(
                "From sender{i}@fixture.invalid Thu Jan  1 00:00:{:02} 1970\nFrom: Sender {i} <s{i}@example.invalid>\nSubject: Cancel MBOX {i}\nMessage-ID: <cm-{i}@example.invalid>\n\nItem {i}\n{body_pad}\n",
                i % 60
            ));
        }
        fs::write(&mbox_file, mbox_bytes.as_bytes()).unwrap();

        let picked = host.call("mail:mboxPick", json!({ "paths": [&mbox_file] }));
        let job_id = picked["value"]["data"]["id"].as_str().unwrap().to_owned();
        let started = host.call(
            "mail:mboxStart",
            json!({ "jobId": &job_id, "folderId": ARCHIVE_ID, "variant": "mboxrd" }),
        );
        assert_eq!(started["value"]["data"]["running"], true);

        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let mut cancel_issued = false;
        let final_after_cancel = loop {
            let st = host.call("mail:mboxStatus", json!({ "jobId": &job_id }));
            let data = &st["value"]["data"];
            if !cancel_issued
                && data["running"] == true
                && data["status"] == "importing"
                && data["imported"].as_u64().unwrap_or(0) >= 1
            {
                let cancel_res = host.call("mail:mboxCancel", json!({ "jobId": &job_id }));
                assert_eq!(cancel_res["value"]["success"], true);
                assert_eq!(cancel_res["value"]["data"]["running"], true);
                assert_eq!(
                    cancel_res["value"]["data"]["detail"],
                    "Stopping at a safe checkpoint. Previously committed messages stay saved."
                );
                cancel_issued = true;
            }
            if data["running"] == false {
                break st;
            }
            assert!(Instant::now() < deadline, "timed out waiting for MBOX cancel");
            if !cancel_issued {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        assert!(cancel_issued, "expected to issue mboxCancel mid-import while running");
        let cancelled_data = &final_after_cancel["value"]["data"];
        assert_eq!(cancelled_data["status"], "cancelled");
        assert_eq!(cancelled_data["canContinue"], true);
        let committed_before_cancel = cancelled_data["imported"].as_u64().unwrap();
        assert!((1..80).contains(&committed_before_cancel));
        assert!(!profile
            .dir
            .join("mbox-imports")
            .join(&job_id)
            .join("0.mbox.partial")
            .exists());

        let resumed = call_mbox_start_and_wait(&mut host, json!({ "jobId": &job_id }));
        assert_eq!(resumed["value"]["success"], true);
        assert_eq!(resumed["value"]["data"]["status"], "completed");
        assert_eq!(resumed["value"]["data"]["imported"], 80);
        assert_eq!(resumed["value"]["data"]["skipped"], 0);
        assert_eq!(resumed["value"]["data"]["failed"], 0);

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 80);
        drop(conn);

        // 2. EML cooperative cancel across multiple files + resume without duplicates.
        let mut eml_paths = Vec::new();
        let eml_cancel_pad = "E".repeat(256 * 1024);
        for i in 0..20 {
            let p = profile.dir.join(format!("c-{i}.eml"));
            fs::write(
                &p,
                format!(
                    "From: C{i} <c{i}@example.invalid>\r\nSubject: Cancel EML {i}\r\nMessage-ID: <ce-{i}@example.invalid>\r\n\r\nBody {i}\r\n{eml_cancel_pad}\r\n"
                ),
            )
            .unwrap();
            eml_paths.push(p);
        }
        let eml_pick = host.call("mail:emlPick", json!({ "paths": eml_paths }));
        assert_eq!(eml_pick["value"]["success"], true);
        let eml_job_id = eml_pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        let eml_started = host.call(
            "mail:mboxStart",
            json!({ "jobId": &eml_job_id, "folderId": ARCHIVE_ID }),
        );
        assert_eq!(eml_started["value"]["data"]["running"], true);

        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let mut eml_cancel_issued = false;
        let eml_cancelled = loop {
            let st = host.call("mail:mboxStatus", json!({ "jobId": &eml_job_id }));
            let data = &st["value"]["data"];
            if !eml_cancel_issued
                && data["running"] == true
                && data["imported"].as_u64().unwrap_or(0) >= 1
            {
                let cancel_res = host.call("mail:mboxCancel", json!({ "jobId": &eml_job_id }));
                assert_eq!(cancel_res["value"]["data"]["running"], true);
                eml_cancel_issued = true;
            }
            if data["running"] == false {
                break st;
            }
            assert!(Instant::now() < deadline, "timed out waiting for EML cancel");
            if !eml_cancel_issued {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        assert!(eml_cancel_issued, "expected to issue mboxCancel mid-EML import");
        assert_eq!(eml_cancelled["value"]["data"]["status"], "cancelled");
        assert_eq!(eml_cancelled["value"]["data"]["canContinue"], true);
        let eml_before = eml_cancelled["value"]["data"]["imported"].as_u64().unwrap();
        assert!((1..20).contains(&eml_before));

        let eml_resumed = call_mbox_start_and_wait(&mut host, json!({ "jobId": &eml_job_id }));
        assert_eq!(eml_resumed["value"]["data"]["status"], "completed");
        assert_eq!(eml_resumed["value"]["data"]["imported"], 20);
        assert_eq!(eml_resumed["value"]["data"]["skipped"], 0);
    }

    #[test]
    fn concurrent_mbox_start_and_discard_reject_with_mbox_busy_while_running() {
        let profile = TempProfile::new("async-busy");
        let mut host = TestHost::new(&profile.dir);

        let mbox1 = profile.dir.join("busy1.mbox");
        let mbox2 = profile.dir.join("busy2.mbox");
        let mut raw1 = String::new();
        for i in 0..40 {
            raw1.push_str(&format!(
                "From b{i}@fixture.invalid Thu Jan  1 00:00:{:02} 1970\nSubject: Busy {i}\nMessage-ID: <b-{i}@example.invalid>\n\nBody {i}\n",
                i % 60
            ));
        }
        fs::write(&mbox1, raw1.as_bytes()).unwrap();
        fs::write(
            &mbox2,
            b"From second@fixture.invalid Thu Jan  1 00:00:00 1970\nSubject: Second\n\nBody\n",
        )
        .unwrap();

        let job1 = host.call("mail:mboxPick", json!({ "paths": [&mbox1] }))["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let job2 = host.call("mail:mboxPick", json!({ "paths": [&mbox2] }))["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Hold the background import worker open until all busy assertions complete.
        let canon_profile = canonical_dir_for_sqlite(&profile.dir).unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        struct GateCleanup {
            key: PathBuf,
            release: Option<std::sync::mpsc::Sender<()>>,
        }
        impl Drop for GateCleanup {
            fn drop(&mut self) {
                test_import_gates().remove(&self.key);
                if let Some(tx) = self.release.take() {
                    let _ = tx.send(());
                }
            }
        }
        test_import_gates().insert(
            canon_profile.clone(),
            Arc::new(TestImportGate {
                entered_tx,
                release_rx: Mutex::new(release_rx),
            }),
        );
        let mut gate_guard = GateCleanup {
            key: canon_profile,
            release: Some(release_tx),
        };

        let started = host.call(
            "mail:mboxStart",
            json!({ "jobId": &job1, "folderId": ARCHIVE_ID, "variant": "mboxrd" }),
        );
        assert_eq!(started["value"]["data"]["running"], true);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("background import worker should reach test gate");

        // Same job_id is idempotent while running.
        let dup_start = host.call(
            "mail:mboxStart",
            json!({ "jobId": &job1, "folderId": ARCHIVE_ID, "variant": "mboxrd" }),
        );
        assert_eq!(dup_start["value"]["success"], true);
        assert_eq!(dup_start["value"]["data"]["id"], job1);
        assert_eq!(dup_start["value"]["data"]["running"], true);

        // Different job_id on the same profile rejects with mbox_busy.
        let busy_start = host.call(
            "mail:mboxStart",
            json!({ "jobId": &job2, "folderId": ARCHIVE_ID, "variant": "mboxrd" }),
        );
        assert_eq!(busy_start["value"]["success"], false);
        assert_eq!(busy_start["value"]["error"]["code"], "mbox_busy");

        // Discard while running rejects with mbox_busy.
        let busy_discard = host.call(
            "mail:mboxDiscard",
            json!({ "jobId": &job1, "confirmed": true }),
        );
        assert_eq!(busy_discard["value"]["success"], false);
        assert_eq!(busy_discard["value"]["error"]["code"], "mbox_busy");

        // Release worker and confirm it completes cleanly.
        if let Some(tx) = gate_guard.release.take() {
            let _ = tx.send(());
        }
        drop(gate_guard);

        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let st = host.call("mail:mboxStatus", json!({ "jobId": &job1 }));
            if st["value"]["data"]["running"] == false {
                assert_eq!(st["value"]["data"]["status"], "completed");
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        let discarded = host.call(
            "mail:mboxDiscard",
            json!({ "jobId": &job1, "confirmed": true }),
        );
        assert_eq!(discarded["value"]["success"], true);
        assert_eq!(discarded["value"]["data"]["status"], "discarded");
    }

    #[test]
    fn stale_sqlite_active_status_without_in_memory_worker_recovers_to_interrupted() {
        let profile = TempProfile::new("crash-recovery");
        let mut host = TestHost::new(&profile.dir);

        let mbox = profile.dir.join("crash.mbox");
        fs::write(
            &mbox,
            b"From c@fixture.invalid Thu Jan  1 00:00:00 1970\nSubject: Crash\n\nBody\n",
        )
        .unwrap();
        let job_staging_id = host.call("mail:mboxPick", json!({ "paths": [&mbox] }))["value"]
            ["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let job_importing_id = host.call("mail:mboxPick", json!({ "paths": [&mbox] }))["value"]
            ["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let store = LocalStore::open(&profile.dir).unwrap();
        let mut job_staging = store.job_read(&job_staging_id).unwrap();
        job_staging.status = "staging".to_owned();
        job_staging.destination = Some(ARCHIVE_ID.to_owned());
        job_staging.variant = Some("mboxrd".to_owned());
        store.job_write(&job_staging).unwrap();

        let mut job_importing = store.job_read(&job_importing_id).unwrap();
        job_importing.status = "importing".to_owned();
        job_importing.destination = Some(ARCHIVE_ID.to_owned());
        job_importing.variant = Some("mboxrd".to_owned());
        store.job_write(&job_importing).unwrap();
        drop(store);

        let status_res = host.call("mail:mboxStatus", json!({ "jobId": &job_staging_id }));
        assert_eq!(status_res["value"]["success"], true);
        assert_eq!(status_res["value"]["data"]["status"], "interrupted");
        assert_eq!(status_res["value"]["data"]["running"], false);
        assert_eq!(status_res["value"]["data"]["canContinue"], true);

        let jobs_res = host.call("mail:mboxJobs", Value::Null);
        assert_eq!(jobs_res["value"]["success"], true);
        let recovered = jobs_res["value"]["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == job_importing_id)
            .unwrap();
        assert_eq!(recovered["status"], "interrupted");
        assert_eq!(recovered["running"], false);
        assert_eq!(recovered["canContinue"], true);
    }

    #[test]
    fn job_read_rejects_mismatched_and_traversal_ids() {
        let dir = std::env::temp_dir().join(format!("morrow-job-id-{}", new_uuid()));
        fs::create_dir_all(&dir).unwrap();
        let store = LocalStore::open(&dir).unwrap();
        let valid_id = new_uuid();
        assert!(is_valid_job_id(&valid_id));
        assert!(!is_valid_job_id("../escape"));
        assert!(!is_valid_job_id("a/b"));
        assert!(!is_valid_job_id(&valid_id.to_uppercase()));

        let mut forged = ImportJobRecord {
            id: "../outside".to_owned(),
            status: "review".to_owned(),
            format: "mbox".to_owned(),
            destination: None,
            variant: None,
            files: Vec::new(),
            imported: 0,
            skipped: 0,
            failed: 0,
            expunged: 0,
            detail: String::new(),
            errors: Vec::new(),
        };
        let state = serde_json::to_string(&forged).unwrap();
        let sha = sha256_hex(state.as_bytes());
        store
            .conn_for_test()
            .execute(
                "INSERT INTO mbox_import_jobs VALUES(?1,?2,?3,?4)",
                rusqlite::params![valid_id, state, sha, 0i64],
            )
            .unwrap();
        assert!(store.job_read(&valid_id).is_err());
        forged.id = valid_id.clone();
        store.job_write(&forged).unwrap();
        assert_eq!(store.job_read(&valid_id).unwrap().id, valid_id);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn handle_mbox_discard_rejects_symlink_root_and_job_dir() {
        let dir = std::env::temp_dir().join(format!("morrow-discard-guard-{}", new_uuid()));
        let victim = std::env::temp_dir().join(format!("morrow-discard-victim-{}", new_uuid()));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&victim).unwrap();
        let sentinel = victim.join("keep.txt");
        fs::write(&sentinel, b"do not delete").unwrap();

        let store = LocalStore::open(&dir).unwrap();
        let job_id = new_uuid();
        store
            .job_write(&ImportJobRecord {
                id: job_id.clone(),
                status: "completed".to_owned(),
                format: "mbox".to_owned(),
                destination: None,
                variant: None,
                files: Vec::new(),
                imported: 0,
                skipped: 0,
                failed: 0,
                expunged: 0,
                detail: String::new(),
                errors: Vec::new(),
            })
            .unwrap();

        let root = dir.join("mbox-imports");
        fs::create_dir_all(&root).unwrap();
        let job_dir = root.join(&job_id);
        std::os::unix::fs::symlink(&victim, &job_dir).unwrap();

        let mut host = TestHost::new(&dir);
        let res = host.call(
            "mail:mboxDiscard",
            json!({ "jobId": &job_id, "confirmed": true }),
        );
        assert_eq!(res["value"]["success"], false);
        assert!(sentinel.exists(), "victim file behind symlink must survive");

        fs::remove_file(&job_dir).unwrap();
        fs::remove_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&victim, &root).unwrap();
        let res_root = host.call(
            "mail:mboxDiscard",
            json!({ "jobId": &job_id, "confirmed": true }),
        );
        assert_eq!(res_root["value"]["success"], false);
        assert!(
            sentinel.exists(),
            "victim file behind symlink root must survive"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&victim);
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_sidecar_checks_and_version_before_journal_mode() {
        use std::os::unix::fs::symlink;

        let profile = TempProfile::new("sidecar-version");
        let db_path = profile.dir.join("local-folders.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "user_version", 2).unwrap();
        drop(conn);

        assert!(LocalStore::open(&profile.dir).is_err());
        let check = Connection::open(&db_path).unwrap();
        let mode: String = check
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"));
        drop(check);

        let target = profile.dir.join("outside.wal");
        fs::write(&target, b"dummy").unwrap();
        let wal = profile.dir.join("local-folders.sqlite-wal");
        let _ = fs::remove_file(&wal);
        symlink(&target, &wal).unwrap();
        assert!(LocalStore::open(&profile.dir).is_err());
        fs::remove_file(&wal).unwrap();

        let mail_db = profile.dir.join("mail.sqlite");
        let mconn = Connection::open(&mail_db).unwrap();
        mconn.execute("CREATE TABLE t (id INTEGER)", []).unwrap();
        drop(mconn);
        let mail_wal = profile.dir.join("mail.sqlite-wal");
        symlink(&target, &mail_wal).unwrap();
        assert!(open_readonly_mail_db(&profile.dir).is_err());
        fs::remove_file(&mail_wal).unwrap();
        fs::hard_link(&target, &mail_wal).unwrap();
        assert!(open_readonly_mail_db(&profile.dir).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn file_stamp_saturates_extreme_timestamps() {
        assert_eq!(unix_timestamp_ms(10, 5_000_000), 10_005);
        assert_eq!(unix_timestamp_ms(i64::MAX, 999_000_000), i64::MAX);
        assert_eq!(unix_timestamp_ms(i64::MIN, 0), i64::MIN);
    }

    #[cfg(unix)]
    #[test]
    fn save_eml_rejects_ancestor_symlink_and_private_staged_dir_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let profile = TempProfile::new("save-eml-ancestor");
        let base = profile.dir.canonicalize().unwrap();
        let staged = base.join(".morrow-staged-check");
        create_private_staged_dir(&staged).unwrap();
        assert_eq!(
            fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir(&staged).unwrap();

        let mut host = TestHost::new(&profile.dir);
        let eml_file = base.join("msg.eml");
        fs::write(&eml_file, b"From: a@example.invalid\nSubject: Hi\n\nBody\n").unwrap();
        let pick = host.call("mail:emlPick", json!({ "paths": [eml_file] }));
        let job_id = pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        call_mbox_start_and_wait(&mut host, json!({ "jobId": job_id, "folderId": ARCHIVE_ID }));
        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let msg_id: String = conn
            .query_row("SELECT id FROM messages LIMIT 1", [], |r| r.get(0))
            .unwrap();
        drop(conn);

        let real_dir = base.join("real");
        let nested = real_dir.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let link = base.join("ancestor-link");
        symlink(&real_dir, &link).unwrap();
        let res = host.call(
            "mail:exportLocalMessage",
            json!({
                "accountId": ACCOUNT_ID,
                "emailId": msg_id,
                "filePath": link.join("nested").join("out.eml"),
            }),
        );
        assert_eq!(res["value"]["success"], false);
        assert!(!nested.join("out.eml").exists());
    }

    #[cfg(unix)]
    #[test]
    fn export_local_mbox_rejects_ancestor_symlink_and_allows_regular_dir() {
        use std::os::unix::fs::symlink;

        let profile = TempProfile::new("export-mbox-ancestor");
        let base = profile.dir.canonicalize().unwrap();
        let mut host = TestHost::new(&profile.dir);

        let raw_eml = b"From: a@example.invalid\r\nSubject: Hi\r\n\r\nBody\r\n".to_vec();
        let eml_file = base.join("msg.eml");
        fs::write(&eml_file, &raw_eml).unwrap();
        let pick = host.call("mail:emlPick", json!({ "paths": [eml_file] }));
        let job_id = pick["value"]["data"]["id"].as_str().unwrap().to_owned();
        call_mbox_start_and_wait(&mut host, json!({ "jobId": job_id, "folderId": ARCHIVE_ID }));
        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        let msg_id: String = conn
            .query_row("SELECT id FROM messages LIMIT 1", [], |r| r.get(0))
            .unwrap();
        drop(conn);

        let review = host.call(
            "mail:exportLocalMbox",
            json!({
                "accountId": ACCOUNT_ID,
                "action": "review",
                "sources": [{ "id": msg_id, "folderId": ARCHIVE_ID }]
            }),
        );
        assert_eq!(review["value"]["success"], true);
        let proof = review["value"]["data"]["proof"]
            .as_str()
            .unwrap()
            .to_owned();

        let real_dir = base.join("real");
        let sub_dir = real_dir.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        let alias = base.join("alias");
        symlink(&real_dir, &alias).unwrap();

        let rejected = host.call(
            "mail:exportLocalMbox",
            json!({
                "accountId": ACCOUNT_ID,
                "action": "save",
                "proof": proof,
                "sources": [{ "id": msg_id, "folderId": ARCHIVE_ID }],
                "filePath": alias.join("sub").join("archive.mbox"),
            }),
        );
        assert_eq!(rejected["value"]["success"], false);
        assert_eq!(rejected["value"]["error"]["code"], "local_mbox_export");
        assert!(!sub_dir.join("archive.mbox").exists());
        assert!(!fs::read_dir(&sub_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with(".morrow-mbox-")));

        let ok_path = sub_dir.join("archive.mbox");
        let saved = host.call(
            "mail:exportLocalMbox",
            json!({
                "accountId": ACCOUNT_ID,
                "action": "save",
                "proof": proof,
                "sources": [{ "id": msg_id, "folderId": ARCHIVE_ID }],
                "filePath": ok_path,
            }),
        );
        assert_eq!(saved["value"]["success"], true);
        assert_eq!(saved["value"]["data"]["count"], 1);
        assert!(ok_path.exists());
    }

    #[test]
    fn local_eml_export_allows_messages_between_32_and_64_mib() {
        let profile = TempProfile::new("local-eml-33mib");
        let mut host = TestHost::new(&profile.dir);

        let header = b"From: sender@example.invalid\r\nSubject: Large Local Archive\r\n\r\n";
        let target_len = crate::MESSAGE_LIMIT + 1024;
        let mut large_raw = Vec::with_capacity(target_len);
        large_raw.extend_from_slice(header);
        large_raw.resize(target_len, b'a');
        assert!(large_raw.len() > crate::MESSAGE_LIMIT);
        assert!(large_raw.len() <= crate::mime::RAW_LIMIT);

        let small_raw = b"From: sender@example.invalid\r\nSubject: Small Companion\r\n\r\nhi\r\n";
        let large_archive = parse_archive(&large_raw, &SourceHint::default()).unwrap();
        let small_archive = parse_archive(small_raw, &SourceHint::default()).unwrap();

        let (large_id, small_id) = {
            let mut store = LocalStore::open(&profile.dir).unwrap();
            let large_id = store
                .save_message("large-local-k1", ARCHIVE_ID, &large_archive, false, false, None)
                .unwrap()
                .message_id;
            let small_id = store
                .save_message("small-local-k2", ARCHIVE_ID, &small_archive, false, false, None)
                .unwrap()
                .message_id;
            (large_id, small_id)
        };

        let export_dir = profile.dir.canonicalize().unwrap();
        let single_out = export_dir.join("large-single.eml");
        let single_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "accountId": ACCOUNT_ID,
                "emailId": large_id,
                "filePath": single_out,
            }),
        );
        assert_eq!(
            single_res["value"]["success"], true,
            "single EML export failed: {single_res}"
        );
        assert_eq!(fs::read(&single_out).unwrap(), large_raw);

        let review_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "action": "reviewBatch",
                "items": [
                    { "accountId": ACCOUNT_ID, "emailId": large_id },
                    { "accountId": ACCOUNT_ID, "emailId": small_id }
                ]
            }),
        );
        assert_eq!(
            review_res["value"]["success"], true,
            "reviewBatch failed: {review_res}"
        );
        assert_eq!(
            review_res["value"]["data"]["items"][0]["maxBytes"],
            crate::mime::RAW_LIMIT
        );
        assert_eq!(
            review_res["value"]["data"]["items"][0]["cachedSize"],
            large_raw.len()
        );
        let session_id = review_res["value"]["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();

        let batch_dir = export_dir.join("batch-out");
        fs::create_dir_all(&batch_dir).unwrap();
        let choose_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "action": "chooseBatchFolder",
                "sessionId": session_id,
                "directory": batch_dir,
            }),
        );
        assert_eq!(choose_res["value"]["success"], true);

        let batch_item_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "action": "exportBatchItem",
                "sessionId": session_id,
                "index": 0,
            }),
        );
        assert_eq!(
            batch_item_res["value"]["success"], true,
            "exportBatchItem failed: {batch_item_res}"
        );
        let batch_path = PathBuf::from(batch_item_res["value"]["data"]["path"].as_str().unwrap());
        assert_eq!(fs::read(&batch_path).unwrap(), large_raw);
    }

    #[test]
    fn local_eml_export_rejects_messages_exceeding_64_mib_raw_limit() {
        let profile = TempProfile::new("local-eml-over-64mib");
        let mut host = TestHost::new(&profile.dir);

        let raw_a = b"From: sender@example.invalid\r\nSubject: Over 64 MiB\r\n\r\nbody\r\n";
        let raw_b = b"From: sender@example.invalid\r\nSubject: Companion\r\n\r\nbody\r\n";
        let archive_a = parse_archive(raw_a, &SourceHint::default()).unwrap();
        let archive_b = parse_archive(raw_b, &SourceHint::default()).unwrap();

        let (over_id, ok_id) = {
            let mut store = LocalStore::open(&profile.dir).unwrap();
            let over_id = store
                .save_message("over-64mib-k1", ARCHIVE_ID, &archive_a, false, false, None)
                .unwrap()
                .message_id;
            let ok_id = store
                .save_message("over-64mib-k2", ARCHIVE_ID, &archive_b, false, false, None)
                .unwrap()
                .message_id;
            (over_id, ok_id)
        };

        let conn = Connection::open(profile.dir.join("local-folders.sqlite")).unwrap();
        conn.execute(
            "UPDATE messages SET raw_size = ?1 WHERE id = ?2",
            params![(crate::mime::RAW_LIMIT + 1) as i64, over_id],
        )
        .unwrap();
        drop(conn);

        let export_dir = profile.dir.canonicalize().unwrap();
        let single_out = export_dir.join("over-64mib.eml");
        let single_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "accountId": ACCOUNT_ID,
                "emailId": over_id,
                "filePath": single_out,
            }),
        );
        assert_eq!(single_res["value"]["success"], false);
        let single_msg = single_res["value"]["error"]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            single_msg.contains("64 MiB"),
            "expected 64 MiB error message, got: {single_msg}"
        );
        assert!(!single_out.exists());

        let review_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "action": "reviewBatch",
                "items": [
                    { "accountId": ACCOUNT_ID, "emailId": over_id },
                    { "accountId": ACCOUNT_ID, "emailId": ok_id }
                ]
            }),
        );
        assert_eq!(review_res["value"]["success"], true);
        let session_id = review_res["value"]["data"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();

        let batch_dir = export_dir.join("batch-over-64mib");
        fs::create_dir_all(&batch_dir).unwrap();
        let choose_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "action": "chooseBatchFolder",
                "sessionId": session_id,
                "directory": batch_dir,
            }),
        );
        assert_eq!(choose_res["value"]["success"], true);

        let batch_item_res = host.call(
            "mail:exportLocalMessage",
            json!({
                "action": "exportBatchItem",
                "sessionId": session_id,
                "index": 0,
            }),
        );
        assert_eq!(batch_item_res["value"]["success"], false);
        let batch_msg = batch_item_res["value"]["error"]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            batch_msg.contains("64 MiB"),
            "expected 64 MiB error message, got: {batch_msg}"
        );
        assert_eq!(fs::read_dir(&batch_dir).unwrap().count(), 0);
    }

    #[test]
    fn w15_open_readonly_mail_db_sets_busy_timeout_and_caches_table_columns() {
        let profile = TempProfile::new("w15-readonly-busy-and-cache");
        let mail_db_path = profile.dir.join("mail.sqlite");
        {
            let writer = Connection::open(&mail_db_path).unwrap();
            writer
                .execute_batch(
                    "PRAGMA journal_mode = DELETE;
                     CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT);",
                )
                .unwrap();
        }

        let ro = open_readonly_mail_db(&profile.dir).unwrap().unwrap();
        let busy_ms: i64 = ro
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(busy_ms, 5_000, "readonly mail_db must set 5000ms busy_timeout");

        assert!(!table_has_column(&ro, "messages", "body_retry_blocked").unwrap());
        assert!(table_has_column(&ro, "messages", "account_id").unwrap());
        drop(ro);

        // Mutate schema (bumps schema_version) and verify cache invalidates cleanly.
        {
            let writer = Connection::open(&mail_db_path).unwrap();
            writer
                .execute_batch("ALTER TABLE messages ADD COLUMN body_retry_blocked INTEGER DEFAULT 0;")
                .unwrap();
        }
        let ro2 = open_readonly_mail_db(&profile.dir).unwrap().unwrap();
        assert!(
            table_has_column(&ro2, "messages", "body_retry_blocked").unwrap(),
            "cache must invalidate when schema_version changes"
        );
        assert!(
            table_has_column(&ro2, "non_allowlisted_table", "id").is_err(),
            "non-allowlisted table must be rejected"
        );
        // Verify file DB populated thread-local cache and :memory: bypasses it.
        let cached_for_file = TABLE_COLUMN_CACHE.with(|cache| {
            let map = cache.borrow();
            map.keys()
                .any(|(path, _, table)| path.ends_with("mail.sqlite") && *table == "messages")
        });
        assert!(cached_for_file, "file-backed DB schema must be cached");

        let cache_len_before_mem = TABLE_COLUMN_CACHE.with(|cache| cache.borrow().len());
        let mem = Connection::open_in_memory().unwrap();
        mem.execute_batch("CREATE TABLE messages (id TEXT PRIMARY KEY);")
            .unwrap();
        assert!(table_has_column(&mem, "messages", "id").unwrap());
        let cache_len_after_mem = TABLE_COLUMN_CACHE.with(|cache| cache.borrow().len());
        assert_eq!(
            cache_len_before_mem, cache_len_after_mem,
            ":memory: DB must skip TABLE_COLUMN_CACHE"
        );
    }

    #[test]
    fn w4b_live_mail_db_engine_read_and_shutdown_cancel_passthrough() {
        use morrow_ipc_dispatcher::cancel::CancelToken;
        use morrow_ipc_dispatcher::runtime_seam::StorageHandle;
        use morrow_storage_core::MailDbConfig;

        struct LiveEngineHost {
            base: TestHost,
            storage: StorageHandle,
            cancel: Option<CancelToken>,
        }

        impl SpokeHost for LiveEngineHost {
            fn profile_dir(&self) -> Option<&Path> {
                self.base.profile_dir()
            }
            fn window(&self) -> Window {
                self.base.window()
            }
            fn reader_seed(&self) -> Option<&Value> {
                self.base.reader_seed()
            }
            fn emit_event(&mut self, channel: &str, payload: Value) {
                self.base.emit_event(channel, payload);
            }
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                self.base.read_secret(account)
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.base.write_secret(account, secret_json)
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                self.base.delete_secret(account)
            }
            fn diagnostics_note(&mut self, stage: &str, message: &str) {
                self.base.diagnostics_note(stage, message);
            }
            fn storage_handle(&self) -> Option<StorageHandle> {
                Some(self.storage.clone())
            }
            fn request_cancel_token(&self) -> Option<CancelToken> {
                self.cancel.clone()
            }
        }

        let profile = TempProfile::new("w4b-live-engine");
        seed_transfer_mail_db(&profile.dir, &["srv-1"]);
        let engine = Arc::new(
            MailDbEngine::open(MailDbConfig::new(&profile.dir, "mail.sqlite"))
                .expect("MailDbEngine should open"),
        );
        let mut host = LiveEngineHost {
            base: TestHost::new(&profile.dir),
            storage: Arc::clone(&engine).into_storage_handle(),
            cancel: None,
        };

        let live_read = dispatch(
            &mut host,
            "mail:getIncompleteBodyTarget",
            &json!({ "accountId": "acct-1", "emailId": "srv-1" }),
        )
        .unwrap();
        assert_eq!(live_read["value"]["success"], true, "{live_read}");

        let cancelled_token = CancelToken::new_root();
        cancelled_token.cancel();
        host.cancel = Some(cancelled_token);
        let cancelled_res = dispatch(
            &mut host,
            "mail:transferToLocal",
            &json!({
                "accountId": "acct-1",
                "emailId": "srv-1",
                "folderId": "local:inbox",
                "mode": "copy"
            }),
        )
        .unwrap();
        assert_eq!(cancelled_res["value"]["success"], false);
        assert_eq!(
            cancelled_res["value"]["error"]["code"], "mail_cancelled",
            "transferToLocal must preserve mail_cancelled: {cancelled_res}"
        );

        host.cancel = None;
        engine.shutdown().expect("MailDbEngine shutdown");
        assert!(engine.stats().is_shut_down);

        let shutdown_res = dispatch(
            &mut host,
            "mail:transferToLocal",
            &json!({
                "accountId": "acct-1",
                "emailId": "srv-1",
                "folderId": "local:inbox",
                "mode": "copy"
            }),
        )
        .unwrap();
        assert_eq!(shutdown_res["value"]["success"], false);
        assert_eq!(
            shutdown_res["value"]["error"]["code"], "mail_shutdown",
            "transferToLocal must preserve mail_shutdown: {shutdown_res}"
        );
    }

    #[test]
    fn w8c_streaming_export_verify_preserves_happy_and_error_paths() {
        let profile = TempProfile::new("w8c-streaming-export-verify");
        let dir = &profile.dir;
        let first_raw = b"From: alice@example.invalid\r\nSubject: First\r\n\r\nBody 1\r\n";
        let second_raw = b"From: bob@example.invalid\r\nSubject: Second\r\n\r\nFrom body\r\n";
        let sources = [
            export::Source {
                id: "local-message:1".to_owned(),
                folder_id: "local:inbox".to_owned(),
            },
            export::Source {
                id: "local-message:2".to_owned(),
                folder_id: "local:inbox".to_owned(),
            },
        ];
        let originals = [
            Some(export::Original {
                folder_id: "local:inbox".to_owned(),
                size: first_raw.len() as u64,
                raw_sha: crate::sha256(first_raw),
                from: "alice@example.invalid".to_owned(),
                subject: "First".to_owned(),
                date: None,
            }),
            Some(export::Original {
                folder_id: "local:inbox".to_owned(),
                size: second_raw.len() as u64,
                raw_sha: crate::sha256(second_raw),
                from: "bob@example.invalid".to_owned(),
                subject: "Second".to_owned(),
                date: None,
            }),
        ];
        let review = export::review(&sources, &originals).expect("review");
        let plan = review.authorize(review.proof()).expect("authorize");

        let write_staged = |name: &str, content: &[u8]| -> File {
            let path = dir.join(name);
            fs::write(&path, content).expect("write staged");
            File::open(&path).expect("open staged")
        };

        let mut valid_bytes = frame_mboxrd_message(first_raw).expect("frame first");
        valid_bytes.extend_from_slice(&frame_mboxrd_message(second_raw).expect("frame second"));
        let valid_file = write_staged("valid.mbox", &valid_bytes);
        verify_staged_mbox_export(&plan, &valid_file).expect("valid streaming verify");

        let corrupt_first = write_staged("corrupt-first.mbox", b"Not-An-Envelope\nSubject: Bad\n\nBody\n");
        let err_first = verify_staged_mbox_export(&plan, &corrupt_first)
            .expect_err("corrupt first entry must fail");
        assert_eq!(err_first.code, "local_mbox_export");
        assert!(
            err_first.message.contains("Message 1 cannot round-trip through mboxrd."),
            "{}",
            err_first.message
        );

        let bad_meta_second = b"From: bob@example.invalid\r\nX-Mozilla-Status: ZZZZ\r\nSubject: Second\r\n\r\nBody\r\n";
        let mut invalid_flags_bytes = frame_mboxrd_message(first_raw).expect("frame first");
        invalid_flags_bytes.extend_from_slice(&frame_mboxrd_message(bad_meta_second).expect("frame bad meta"));
        let invalid_flags_file = write_staged("invalid-meta.mbox", &invalid_flags_bytes);
        let err_second_meta = verify_staged_mbox_export(&plan, &invalid_flags_file)
            .expect_err("invalid envelope metadata must fail at index 1");
        assert_eq!(err_second_meta.code, "local_mbox_export");
        assert!(
            err_second_meta.message.contains("Message 2 cannot round-trip through mboxrd."),
            "{}",
            err_second_meta.message
        );

        let expunged_second = b"From: bob@example.invalid\r\nX-Mozilla-Status: 0008\r\nSubject: Second\r\n\r\nBody\r\n";
        let expunged_originals = [
            originals[0].as_ref().map(|o| export::Original {
                folder_id: o.folder_id.clone(),
                size: o.size,
                raw_sha: o.raw_sha.clone(),
                from: o.from.clone(),
                subject: o.subject.clone(),
                date: o.date.clone(),
            }),
            Some(export::Original {
                folder_id: "local:inbox".to_owned(),
                size: expunged_second.len() as u64,
                raw_sha: crate::sha256(expunged_second),
                from: "bob@example.invalid".to_owned(),
                subject: "Second".to_owned(),
                date: None,
            }),
        ];
        let expunged_review = export::review(&sources, &expunged_originals).expect("expunged review");
        let expunged_plan = expunged_review.authorize(expunged_review.proof()).expect("expunged auth");
        let mut expunged_bytes = frame_mboxrd_message(first_raw).expect("frame first");
        expunged_bytes.extend_from_slice(&frame_mboxrd_message(expunged_second).expect("frame expunged"));
        let expunged_file = write_staged("expunged.mbox", &expunged_bytes);
        let err_expunged = verify_staged_mbox_export(&expunged_plan, &expunged_file)
            .expect_err("non-clear flags must fail at index 1");
        assert_eq!(err_expunged.code, "local_mbox_export");
        assert!(
            err_expunged.message.contains("Message 2 cannot round-trip through mboxrd."),
            "{}",
            err_expunged.message
        );

        let mut trailing_bytes = valid_bytes.clone();
        trailing_bytes.extend_from_slice(&frame_mboxrd_message(first_raw).expect("frame extra"));
        let trailing_file = write_staged("trailing-extra.mbox", &trailing_bytes);
        let err_trailing = verify_staged_mbox_export(&plan, &trailing_file)
            .expect_err("extra trailing entry must fail at index 2");
        assert_eq!(err_trailing.code, "local_mbox_export");
        assert!(
            err_trailing.message.contains("Message 3 cannot round-trip through mboxrd."),
            "{}",
            err_trailing.message
        );
    }
}
