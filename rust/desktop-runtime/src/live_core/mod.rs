pub(crate) mod ai_draft_write;
pub(crate) mod ai_summary_translate;
pub mod app_runtime;
pub mod async_ipc;
pub(crate) mod bot_backend;
pub mod db;
pub mod delta_push;
pub mod fts_sync;
pub mod handlers;
pub mod html;
pub mod local_archive_read;
pub(crate) mod mail_schema;
pub mod recipient_index;
pub(crate) mod skill_scheduler;
pub mod updater;

#[cfg(test)]
use std::fs::OpenOptions;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, LazyLock, Mutex, MutexGuard, TryLockError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use morrow_attachment_store::body_progress::BodyProgress;
use morrow_ipc_dispatcher::{
    cancel::CancelToken,
    domain,
    runtime_seam::{DomainMutation, DomainMutationSink, StorageHandle},
    session::{IpcSession, WindowKey},
    spoke::SpokeHost,
    Window,
};
use morrow_storage_core::{JournalPolicy, MailDbConfig, MailDbEngine};
use morrow_mail_engine::transport::{IdleSignal, ImapIdleCancelHandle};
use morrow_receipt_pdf::{document, local_link, preview};
use morrow_secrets_store::{
    MemoryStore, SecretKey, SecretStore, StoreError, StoreErrorKind, VaultRecord, MEMORY_SERVICE,
};
use morrow_updater_policy::quiescence;
use regex::Regex;
use rusqlite::{Connection, InterruptHandle};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    private_checklist, settings,
    windows::{self, place, Size},
};

pub use html::receipt_render_script_blocked;
pub use updater::{
    now_epoch_ms, now_timestamp_label, scan_startup_recovery, LiveUpdater, RecoveryScan,
};

pub const MAIL_DB: &str = "mail.sqlite";
pub const LOCAL_FOLDERS_DB: &str = "local-folders.sqlite";
pub const TEMPLATES_DB: &str = "templates.sqlite";
pub const SETTINGS_FILE: &str = "settings.json";
pub const SHELL_STATE_FILE: &str = "window-state.json";
pub const READER_STATE_FILE: &str = "reader-window-state.json";
pub const CHECKLISTS_FILE: &str = "private-checklists.json";
pub const MAX_SETTINGS_BYTES: u64 = 64 * 1024;
pub const MAX_STATE_BYTES: u64 = 16 * 1024;
pub const MAX_CHECKLISTS_BYTES: u64 = 128 * 1024;
pub const LOCAL_LINK_UNAVAILABLE: &str = "That local message link is unavailable.";

pub struct ClipboardOutputWrapper;

#[derive(Default)]
pub struct MemorySandboxSecrets {
    memory: Mutex<MemoryStore>,
}

impl MemorySandboxSecrets {
    pub fn get_raw(&self, account: &str) -> Result<Option<String>, String> {
        let key =
            SecretKey::new(account.to_owned()).map_err(|_| "Invalid secret key".to_owned())?;
        let guard = self
            .memory
            .lock()
            .map_err(|_| "Sandbox secret store poisoned".to_owned())?;
        Ok(guard.get(&key).map(|r| r.as_storage().to_owned()))
    }

    pub fn set_raw(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        let key =
            SecretKey::new(account.to_owned()).map_err(|_| "Invalid secret key".to_owned())?;
        let mut guard = self
            .memory
            .lock()
            .map_err(|_| "Sandbox secret store poisoned".to_owned())?;
        guard.set(key, VaultRecord::from_storage(secret_json.to_owned()));
        Ok(())
    }

    pub fn delete_raw(&mut self, account: &str) -> Result<bool, String> {
        let key =
            SecretKey::new(account.to_owned()).map_err(|_| "Invalid secret key".to_owned())?;
        let mut guard = self
            .memory
            .lock()
            .map_err(|_| "Sandbox secret store poisoned".to_owned())?;
        Ok(guard.delete(&key).is_some())
    }
}

impl SecretStore for MemorySandboxSecrets {
    fn service(&self) -> &str {
        MEMORY_SERVICE
    }

    fn get(&self, key: &SecretKey) -> Result<Option<VaultRecord>, StoreError> {
        let guard = self.memory.lock().map_err(|_| {
            StoreError::new(StoreErrorKind::Unavailable, "Sandbox secret store poisoned")
        })?;
        Ok(guard.get(key).cloned())
    }

    fn set(&self, key: &SecretKey, record: &VaultRecord) -> Result<(), StoreError> {
        let owned_key = SecretKey::new(key.account().to_owned())
            .map_err(|_| StoreError::new(StoreErrorKind::InvalidKey, "Invalid secret key"))?;
        let mut guard = self.memory.lock().map_err(|_| {
            StoreError::new(StoreErrorKind::Unavailable, "Sandbox secret store poisoned")
        })?;
        guard.set(owned_key, record.clone());
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<bool, StoreError> {
        let mut guard = self.memory.lock().map_err(|_| {
            StoreError::new(StoreErrorKind::Unavailable, "Sandbox secret store poisoned")
        })?;
        Ok(guard.delete(key).is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardOutput {
    InMemory,
    NativePasteboard(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalUrlOutput {
    Recorded,
    Launched,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MailNotificationRequest {
    pub id: String,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationDelivery {
    Recorded,
    Dispatched,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationStatusState {
    Ready,
    Failed,
    Unsupported,
    StorageError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotificationTarget {
    pub(crate) account_id: String,
    pub(crate) folder_id: String,
    pub(crate) message_id: Option<String>,
}

/// Hard cap on neighbor cold `emailId` priority slots injected per account into
/// `run_background_body_fill_batch` (`P3-W2A-1` Track C).
pub(crate) const MAX_NEIGHBOR_PREFETCH_SLOTS: usize = 4;

#[derive(Debug, Clone, Default)]
pub(crate) struct BgAccountSyncState {
    pub(crate) last_poll_at_ms: u64,
    pub(crate) healthy: bool,
    pub(crate) consecutive_failures: u32,
    pub(crate) backoff_until_ms: u64,
    pub(crate) paused_until_ms: u64,
    pub(crate) needs_auth: bool,
    pub(crate) folder_cursor: usize,
    pub(crate) idle_requested_inbox: bool,
    pub(crate) body_caught_up: bool,
    pub(crate) next_body_fill_at_ms: u64,
    pub(crate) transient_body_failures: HashMap<String, u64>,
    pub(crate) priority_body_fill_ids: VecDeque<String>,
}

/// RAII guard tracking active foreground mail operations so background full-body
/// micro-batches yield cleanly between single messages.
pub(crate) struct ForegroundActivityGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ForegroundActivityGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

pub enum ExternalUrlDispatch {
    Output(ExternalUrlOutput),
    Deferred(Box<dyn FnOnce() -> Result<ExternalUrlOutput, String> + Send>),
}

pub trait PlatformEffects: Send + 'static {
    fn platform_tag(&self) -> &'static str;
    fn update_nonce_prefix(&self) -> &'static str;
    fn manual_update_message(&self) -> &'static str;
    fn write_clipboard(&mut self, text: &str) -> Result<ClipboardOutput, String>;
    fn smoke_clipboard_text(&self) -> Option<&str>;
    fn open_external_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String>;
    fn prepare_open_external_url(&mut self, url: &str) -> Result<ExternalUrlDispatch, String> {
        self.open_external_url(url).map(ExternalUrlDispatch::Output)
    }
    fn smoke_external_urls(&self) -> &[String];
    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf>;
    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File>;
    fn read_secret(&self, account: &str) -> Result<Option<String>, String>;
    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String>;
    fn delete_secret(&mut self, account: &str) -> Result<bool, String>;
    fn secrets_service(&self) -> &str;
    fn secrets_status(&self) -> Value;
    fn startup_recovery(&self, directory: &Path) -> RecoveryScan {
        scan_startup_recovery(directory, self.platform_tag())
    }
    fn startup_diagnostic_override(&self, _scan: &RecoveryScan) -> Option<String> {
        None
    }
    fn ensure_protocol_registered(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn arrange_reader_pair(&mut self) -> Value {
        json!({ "ok": false, "message": "Could not place the reader windows side by side." })
    }
    fn on_reader_open(&mut self, _seed: &Value) {}
    fn on_reader_close(&mut self) {}
    fn mail_notifications_supported(&self) -> bool {
        false
    }
    fn show_mail_notification(
        &mut self,
        _request: &MailNotificationRequest,
    ) -> Result<NotificationDelivery, String> {
        Ok(NotificationDelivery::Unsupported)
    }
    fn smoke_mail_notifications(&self) -> &[MailNotificationRequest] {
        &[]
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum WindowKind {
    Main,
    Reader,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptPhase {
    Pending,
    Delivered,
    Ready,
}

#[derive(Default)]
pub struct ReceiptState {
    generation: u64,
    active: Option<ReceiptPhase>,
}

impl ReceiptState {
    pub fn start(&mut self, byte_len: usize) -> Result<u64, &'static str> {
        if !preview::accepts_pdf_size(byte_len) {
            return Err("The message PDF is empty or too large to preview. Try a shorter message.");
        }
        if self.active.is_some() {
            return Err("Close the current PDF preview before opening another.");
        }
        self.generation = self.generation.saturating_add(1).max(1);
        self.active = Some(ReceiptPhase::Pending);
        Ok(self.generation)
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }

    pub fn reply(&mut self, channel: &str) -> Value {
        let Some(phase) = self.active else {
            return json!({ "error": "PDF preview is closed" });
        };
        match channel {
            "receipt-pdf:bytes" => {
                if phase == ReceiptPhase::Pending {
                    self.active = Some(ReceiptPhase::Delivered);
                    json!({ "pdfAction": channel })
                } else {
                    json!({ "pdfAction": channel, "alreadyDelivered": true })
                }
            }
            "receipt-pdf:ready" => {
                if phase != ReceiptPhase::Pending {
                    self.active = Some(ReceiptPhase::Ready);
                    json!({ "pdfAction": channel, "ready": true })
                } else {
                    json!({ "pdfAction": channel, "ready": false })
                }
            }
            "receipt-pdf:save" => {
                if phase == ReceiptPhase::Ready {
                    json!({ "pdfAction": channel })
                } else {
                    json!({ "value": {} })
                }
            }
            "receipt-pdf:cancel" => {
                self.cancel();
                json!({ "pdfAction": channel })
            }
            _ => json!({ "error": "Unsupported channel" }),
        }
    }
}

#[derive(Clone)]
pub struct SummaryPlan {
    pub req_id: String,
    pub from_reader: bool,
    pub window_key: WindowKey,
    pub account_id: String,
    pub email_id: String,
    pub body_epoch: i64,
    pub full_available: bool,
    pub full_reason: String,
    pub needs_review: bool,
    pub created_at_ms: u64,
    pub source_hash: String,
    pub backend_fingerprint: Option<String>,
    pub destination: String,
}

type EventWakeFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub(crate) struct ScheduledWakeState {
    pub(crate) dirty: bool,
    pub(crate) stop: bool,
}

#[derive(Default)]
pub(crate) struct ScheduledWake {
    pub(crate) state: Mutex<ScheduledWakeState>,
    pub(crate) cv: Condvar,
}

impl ScheduledWake {
    pub(crate) fn notify(&self) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.dirty = true;
        self.cv.notify_all();
    }
}

struct ScheduledThreadGuard {
    wake: Arc<ScheduledWake>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ScheduledThreadGuard {
    fn drop(&mut self) {
        {
            let mut guard = match self.wake.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.stop = true;
            self.wake.cv.notify_all();
        }
        let handle = match self.handle.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

struct UpdaterThreadGuard {
    wake: Arc<updater::UpdaterWake>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for UpdaterThreadGuard {
    fn drop(&mut self) {
        self.wake.notify_stop();
        let handle = match self.handle.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

pub(crate) fn app_package_version() -> &'static str {
    static PKG_VERSION: LazyLock<String> = LazyLock::new(|| {
        serde_json::from_str::<Value>(include_str!("../../../../package.json"))
            .ok()
            .and_then(|pkg| {
                pkg.get("version")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
    });
    PKG_VERSION.as_str()
}

struct ImapIdleThreadGuard {
    cancel: ImapIdleCancelHandle,
    signal: IdleSignal,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ImapIdleThreadGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.signal.notify_one();
        let handle = match self.handle.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
struct AccountGateState {
    user_exclusive: bool,
    bg_active: bool,
    fg_open_active: bool,
}

#[derive(Default)]
struct AccountSyncGate {
    state: Mutex<AccountGateState>,
    cv: Condvar,
    user_waiting: AtomicUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenAcquireFailure {
    Superseded,
    TimedOut,
}

pub(crate) const FG_OPEN_BG_YIELD_GRACE: Duration = Duration::from_millis(120);
pub(crate) const FG_OPEN_MAX_WAIT: Duration = Duration::from_secs(12);
const FG_OPEN_POLL_SLICE: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(crate) struct SyncCoordinator {
    gates: Mutex<HashMap<String, Arc<AccountSyncGate>>>,
}

pub(crate) struct UserSyncPermit {
    gate: Arc<AccountSyncGate>,
}

impl Drop for UserSyncPermit {
    fn drop(&mut self) {
        {
            let mut guard = match self.gate.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.user_exclusive = false;
        }
        self.gate.user_waiting.fetch_sub(1, Ordering::SeqCst);
        self.gate.cv.notify_all();
    }
}

pub(crate) struct BgSyncPermit {
    gate: Arc<AccountSyncGate>,
}

impl Drop for BgSyncPermit {
    fn drop(&mut self) {
        {
            let mut guard = match self.gate.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.bg_active = false;
        }
        self.gate.cv.notify_all();
    }
}

pub(crate) struct ForegroundOpenPermit {
    gate: Arc<AccountSyncGate>,
}

impl Drop for ForegroundOpenPermit {
    fn drop(&mut self) {
        {
            let mut guard = match self.gate.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.fg_open_active = false;
        }
        self.gate.user_waiting.fetch_sub(1, Ordering::SeqCst);
        self.gate.cv.notify_all();
    }
}

struct UserWaitingGuard {
    gate: Arc<AccountSyncGate>,
    armed: bool,
}

impl UserWaitingGuard {
    fn enter(gate: Arc<AccountSyncGate>) -> Self {
        gate.user_waiting.fetch_add(1, Ordering::SeqCst);
        Self { gate, armed: true }
    }

    fn disarm(mut self) -> Arc<AccountSyncGate> {
        self.armed = false;
        Arc::clone(&self.gate)
    }
}

impl Drop for UserWaitingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.gate.user_waiting.fetch_sub(1, Ordering::SeqCst);
            self.gate.cv.notify_all();
        }
    }
}

impl SyncCoordinator {
    fn gate_for(&self, account_id: &str) -> Arc<AccountSyncGate> {
        let mut guard = match self.gates.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(
            guard
                .entry(account_id.to_owned())
                .or_insert_with(|| Arc::new(AccountSyncGate::default())),
        )
    }

    pub(crate) fn acquire_user(&self, account_id: &str) -> UserSyncPermit {
        let gate = self.gate_for(account_id);
        let waiting = UserWaitingGuard::enter(Arc::clone(&gate));
        let mut guard = match gate.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while guard.user_exclusive || guard.bg_active || guard.fg_open_active {
            guard = match gate.cv.wait(guard) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        guard.user_exclusive = true;
        drop(guard);
        let gate = waiting.disarm();
        UserSyncPermit { gate }
    }

    pub(crate) fn acquire_foreground_open(
        &self,
        account_id: &str,
        grace: Duration,
        max_wait: Duration,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<ForegroundOpenPermit, OpenAcquireFailure> {
        if is_cancelled() {
            return Err(OpenAcquireFailure::Superseded);
        }
        let gate = self.gate_for(account_id);
        let waiting = UserWaitingGuard::enter(Arc::clone(&gate));
        let start = Instant::now();
        let grace_deadline = start + grace;
        let max_deadline = start + max_wait;
        let mut guard = match gate.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        loop {
            if is_cancelled() {
                return Err(OpenAcquireFailure::Superseded);
            }
            if !guard.user_exclusive && !guard.bg_active && !guard.fg_open_active {
                guard.fg_open_active = true;
                drop(guard);
                let gate = waiting.disarm();
                return Ok(ForegroundOpenPermit { gate });
            }
            let now = Instant::now();
            if !guard.user_exclusive && !guard.fg_open_active && now >= grace_deadline {
                guard.fg_open_active = true;
                drop(guard);
                let gate = waiting.disarm();
                return Ok(ForegroundOpenPermit { gate });
            }
            if now >= max_deadline {
                return Err(OpenAcquireFailure::TimedOut);
            }
            let mut wait_until = now + FG_OPEN_POLL_SLICE;
            if !guard.user_exclusive
                && !guard.fg_open_active
                && guard.bg_active
                && grace_deadline > now
            {
                wait_until = wait_until.min(grace_deadline);
            }
            wait_until = wait_until.min(max_deadline);
            let timeout = wait_until.saturating_duration_since(now);
            let (next_guard, _) = match gate.cv.wait_timeout(guard, timeout) {
                Ok(res) => res,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next_guard;
        }
    }

    pub(crate) fn try_acquire_background(&self, account_id: &str) -> Option<BgSyncPermit> {
        let gate = self.gate_for(account_id);
        if gate.user_waiting.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let mut guard = match gate.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.user_exclusive
            || guard.bg_active
            || guard.fg_open_active
            || gate.user_waiting.load(Ordering::SeqCst) > 0
        {
            return None;
        }
        guard.bg_active = true;
        drop(guard);
        Some(BgSyncPermit { gate })
    }

    pub(crate) fn has_user_waiting(&self, account_id: &str) -> bool {
        let guard = match self.gates.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .get(account_id)
            .is_some_and(|g| g.user_waiting.load(Ordering::SeqCst) > 0)
    }

    pub(crate) fn notify_account(&self, account_id: &str) {
        let gate = {
            let guard = match self.gates.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.get(account_id).cloned()
        };
        if let Some(gate) = gate {
            gate.cv.notify_all();
        }
    }

    pub(crate) fn notify_all(&self) {
        let gates: Vec<Arc<AccountSyncGate>> = {
            let guard = match self.gates.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.values().cloned().collect()
        };
        for gate in gates {
            gate.cv.notify_all();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum OpenSurface {
    MainReader = 0,
    MainPeek = 1,
    ReaderWindow = 2,
    ComposeFull = 3,
}

impl OpenSurface {
    pub(crate) fn from_request(window: Window, payload: &Value) -> Self {
        if window == Window::Compose || payload["full"].as_bool() == Some(true) {
            return Self::ComposeFull;
        }
        if window == Window::Reader {
            return Self::ReaderWindow;
        }
        match payload["surface"].as_str() {
            Some("reader") => Self::MainReader,
            Some("peek") => Self::MainPeek,
            _ if payload["includeThread"].as_bool() == Some(false) => Self::MainPeek,
            _ => Self::MainReader,
        }
    }

    fn idx(self) -> usize {
        self as usize
    }
}

#[derive(Default)]
struct SurfaceOpenSlot {
    generation: u64,
    active_target: Option<(String, String)>,
}

#[derive(Default)]
pub(crate) struct ForegroundOpenTracker {
    slots: Mutex<[SurfaceOpenSlot; 4]>,
}

pub(crate) struct ForegroundOpenSlotGuard {
    tracker: Arc<ForegroundOpenTracker>,
    surface: OpenSurface,
    gen: u64,
}

impl Drop for ForegroundOpenSlotGuard {
    fn drop(&mut self) {
        let mut slots = match self.tracker.slots.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let slot = &mut slots[self.surface.idx()];
        if slot.generation == self.gen {
            slot.active_target = None;
        }
    }
}

impl ForegroundOpenTracker {
    /// Registers a foreground open on `surface` for `(account_id, email_id)`.
    /// Returns `(generation, coalesced)` where `coalesced` is `true` if the active
    /// in-flight fetch on `surface` already targets the exact same message.
    pub(crate) fn begin_open(
        &self,
        surface: OpenSurface,
        account_id: &str,
        email_id: &str,
    ) -> (u64, bool) {
        let mut slots = match self.slots.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let slot = &mut slots[surface.idx()];
        if let Some((ref cur_acct, ref cur_id)) = slot.active_target {
            if cur_acct == account_id && cur_id == email_id {
                return (slot.generation, true);
            }
        }
        slot.generation = slot.generation.wrapping_add(1);
        slot.active_target = Some((account_id.to_owned(), email_id.to_owned()));
        (slot.generation, false)
    }

    pub(crate) fn slot_guard(
        self: &Arc<Self>,
        surface: OpenSurface,
        gen: u64,
    ) -> ForegroundOpenSlotGuard {
        ForegroundOpenSlotGuard {
            tracker: Arc::clone(self),
            surface,
            gen,
        }
    }

    pub(crate) fn is_stale(&self, surface: OpenSurface, gen: u64) -> bool {
        let slots = match self.slots.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        slots[surface.idx()].generation != gen
    }

    pub(crate) fn supersede_if_different(
        &self,
        surface: OpenSurface,
        account_id: &str,
        email_id: &str,
    ) -> bool {
        let mut slots = match self.slots.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let slot = &mut slots[surface.idx()];
        if let Some((ref cur_acct, ref cur_id)) = slot.active_target {
            if cur_acct != account_id || cur_id != email_id {
                slot.generation = slot.generation.wrapping_add(1);
                slot.active_target = None;
                return true;
            }
        }
        false
    }

    pub(crate) fn invalidate_surface(&self, surface: OpenSurface) {
        let mut slots = match self.slots.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let slot = &mut slots[surface.idx()];
        slot.generation = slot.generation.wrapping_add(1);
        slot.active_target = None;
    }
}

#[derive(Default)]
struct AccountActionGate {
    busy: Mutex<bool>,
    cv: Condvar,
}

#[derive(Default)]
pub(crate) struct ActionPublishCoordinator {
    gates: Mutex<HashMap<String, Arc<AccountActionGate>>>,
}

pub(crate) struct ActionPublishPermit {
    gate: Arc<AccountActionGate>,
}

impl Drop for ActionPublishPermit {
    fn drop(&mut self) {
        {
            let mut guard = match self.gate.busy.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = false;
        }
        self.gate.cv.notify_all();
    }
}

impl ActionPublishCoordinator {
    pub(crate) fn lock_account(&self, account_id: &str) -> ActionPublishPermit {
        let gate = {
            let mut guard = match self.gates.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            Arc::clone(
                guard
                    .entry(account_id.to_owned())
                    .or_insert_with(|| Arc::new(AccountActionGate::default())),
            )
        };
        let mut guard = match gate.busy.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        while *guard {
            guard = match gate.cv.wait(guard) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        *guard = true;
        drop(guard);
        ActionPublishPermit { gate }
    }
}

pub(crate) struct LiveState {
    pub(crate) reader_seed: Option<Value>,
    pub(crate) receipts: ReceiptState,
    pub(crate) active_drafts: HashMap<String, ai_draft_write::ActiveDraftHandle>,
    pub(crate) active_translations: HashMap<String, ai_summary_translate::ActiveTranslateHandle>,
    pub(crate) translate_sources: HashMap<String, ai_summary_translate::TranslateSourceState>,
    pub(crate) translate_source_order: VecDeque<String>,
    pub(crate) translate_piece_cache: ai_summary_translate::TranslateLruCache,
    pub(crate) latest_translate_snapshot: Option<ai_summary_translate::TranslateSnapState>,
    pub(crate) next_translate_seq: u64,
    pub(crate) summary_plans: HashMap<String, SummaryPlan>,
    pub(crate) active_summaries: HashMap<String, ai_summary_translate::ActiveSummaryHandle>,
    pub(crate) compose_selection_reviews: HashMap<WindowKey, ai_summary_translate::SelectionReview>,
    pub(crate) compose_promise_reviews: HashMap<WindowKey, ai_summary_translate::PromiseReview>,
    pub(crate) next_plan_id: u64,
    pub(crate) live_reads: usize,
    pub(crate) updater: LiveUpdater,
    pub(crate) last_link_notice: Option<String>,
    pub(crate) sync_states: HashMap<(String, String), Value>,
    pub(crate) last_sync_key: Option<(String, String)>,
    pub(crate) body_progress: BodyProgress,
    pub(crate) active_scope: Option<(String, String)>,
    pub(crate) bg_accounts: HashMap<String, BgAccountSyncState>,
    pub(crate) notification_gate_since_ms: u64,
    pub(crate) last_notification_shown_ms: u64,
    pub(crate) last_snooze_check_ms: Option<i64>,
    pub(crate) last_notification_status: Option<NotificationStatusState>,
    pub(crate) pending_notification_target: Option<NotificationTarget>,
    pub(crate) notification_targets: VecDeque<(String, NotificationTarget)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryLane {
    List,
    Search,
    SearchSender,
    SuggestRecipients,
}

#[derive(Default)]
struct QueryInterruptSlot {
    generation: AtomicU64,
    active: Mutex<Option<(u64, InterruptHandle)>>,
}

#[derive(Default)]
pub(crate) struct QueryInterrupts {
    list: QueryInterruptSlot,
    search: QueryInterruptSlot,
    search_sender: QueryInterruptSlot,
    suggest_recipients: QueryInterruptSlot,
}

impl QueryInterrupts {
    fn slot(&self, lane: QueryLane) -> &QueryInterruptSlot {
        match lane {
            QueryLane::List => &self.list,
            QueryLane::Search => &self.search,
            QueryLane::SearchSender => &self.search_sender,
            QueryLane::SuggestRecipients => &self.suggest_recipients,
        }
    }

    pub(crate) fn begin(&self, lane: QueryLane) -> u64 {
        let slot = self.slot(lane);
        let gen = slot.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let guard = match slot.active.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((active_gen, handle)) = guard.as_ref() {
            if *active_gen < gen {
                handle.interrupt();
            }
        }
        gen
    }

    pub(crate) fn is_stale(&self, lane: QueryLane, gen: u64) -> bool {
        self.slot(lane).generation.load(Ordering::SeqCst) != gen
    }

    pub(crate) fn interrupt_slow_lanes(&self) {
        for lane in [
            QueryLane::Search,
            QueryLane::SearchSender,
            QueryLane::SuggestRecipients,
        ] {
            let _ = self.begin(lane);
        }
    }
}

const SLOW_READONLY_SLOTS: usize = 2;
pub(crate) const SLOW_DB_POOL_IDLE_TTL_MS: u64 = 60_000;

pub(crate) struct SlowDbPool {
    slots: [Mutex<db::DbCache>; SLOW_READONLY_SLOTS],
    last_used_ms: [AtomicU64; SLOW_READONLY_SLOTS],
    rr: AtomicUsize,
}

impl SlowDbPool {
    fn new(sidecar_mode: db::SidecarMode) -> Self {
        Self {
            slots: std::array::from_fn(|_| {
                Mutex::new(db::DbCache::with_cache_size_kib(
                    sidecar_mode,
                    db::SLOW_READONLY_CACHE_SIZE_KIB,
                ))
            }),
            last_used_ms: std::array::from_fn(|_| AtomicU64::new(0)),
            rr: AtomicUsize::new(0),
        }
    }

    fn lock_slot(&self) -> (MutexGuard<'_, db::DbCache>, &AtomicU64) {
        let now_ms = now_epoch_ms();
        for (idx, slot) in self.slots.iter().enumerate() {
            match slot.try_lock() {
                Ok(guard) => {
                    self.last_used_ms[idx].store(now_ms, Ordering::Release);
                    return (guard, &self.last_used_ms[idx]);
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    self.last_used_ms[idx].store(now_ms, Ordering::Release);
                    return (poisoned.into_inner(), &self.last_used_ms[idx]);
                }
                Err(TryLockError::WouldBlock) => {}
            }
        }
        let idx = self.rr.fetch_add(1, Ordering::Relaxed) % SLOW_READONLY_SLOTS;
        let guard = match self.slots[idx].lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        self.last_used_ms[idx].store(now_epoch_ms(), Ordering::Release);
        (guard, &self.last_used_ms[idx])
    }

    pub(crate) fn try_close_idle(&self) {
        for (idx, slot) in self.slots.iter().enumerate() {
            match slot.try_lock() {
                Ok(mut guard) => {
                    guard.close_all();
                    self.last_used_ms[idx].store(0, Ordering::Release);
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    poisoned.into_inner().close_all();
                    self.last_used_ms[idx].store(0, Ordering::Release);
                }
                Err(TryLockError::WouldBlock) => {}
            }
        }
    }

    pub(crate) fn try_close_idle_older_than_at(&self, now_ms: u64, max_idle_ms: u64) -> usize {
        let mut closed = 0usize;
        for (idx, slot) in self.slots.iter().enumerate() {
            let last_used = self.last_used_ms[idx].load(Ordering::Acquire);
            if last_used == 0 || now_ms.saturating_sub(last_used) < max_idle_ms {
                continue;
            }
            match slot.try_lock() {
                Ok(mut guard) => {
                    let recheck = self.last_used_ms[idx].load(Ordering::Acquire);
                    if recheck != 0 && now_ms.saturating_sub(recheck) >= max_idle_ms {
                        guard.close_all();
                        self.last_used_ms[idx].store(0, Ordering::Release);
                        closed += 1;
                    }
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    poisoned.into_inner().close_all();
                    self.last_used_ms[idx].store(0, Ordering::Release);
                    closed += 1;
                }
                Err(TryLockError::WouldBlock) => {}
            }
        }
        closed
    }

    pub(crate) fn next_idle_reclaim_at(&self, max_idle_ms: u64) -> Option<u64> {
        self.last_used_ms
            .iter()
            .filter_map(|stamp| {
                let last_used = stamp.load(Ordering::Acquire);
                (last_used > 0).then(|| last_used.saturating_add(max_idle_ms))
            })
            .min()
    }

    fn close_all_blocking(&self) {
        for (idx, slot) in self.slots.iter().enumerate() {
            let mut guard = match slot.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.close_all();
            self.last_used_ms[idx].store(0, Ordering::Release);
        }
    }

    #[cfg(test)]
    fn has_cached_mail(&self) -> bool {
        self.slots.iter().any(|slot| {
            let guard = match slot.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.has_cached_mail()
        })
    }
}

struct SlotEpochGuard<'a> {
    cache: MutexGuard<'a, db::DbCache>,
    epoch_counter: &'a AtomicU64,
    entry_epoch: u64,
    last_used_ms: Option<&'a AtomicU64>,
    mail_cached: Option<bool>,
}

impl Drop for SlotEpochGuard<'_> {
    fn drop(&mut self) {
        if self.epoch_counter.load(Ordering::SeqCst) != self.entry_epoch {
            self.cache.close_all();
            if let Some(stamp) = self.last_used_ms {
                stamp.store(0, Ordering::Release);
            }
        } else if let Some(stamp) = self.last_used_ms {
            match self.mail_cached {
                Some(true) => stamp.store(now_epoch_ms(), Ordering::Release),
                Some(false) => stamp.store(0, Ordering::Release),
                None => {}
            }
        }
    }
}

struct DryRunCancelGuard(PathBuf);

impl Drop for DryRunCancelGuard {
    fn drop(&mut self) {
        morrow_ai_assistant::cancel_dry_runs_for_dir(&self.0);
    }
}

struct ActiveQueryGuard<'a> {
    slot: &'a QueryInterruptSlot,
    gen: u64,
}

impl Drop for ActiveQueryGuard<'_> {
    fn drop(&mut self) {
        let mut guard = match self.slot.active.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard
            .as_ref()
            .is_some_and(|(active_gen, _)| *active_gen == self.gen)
        {
            *guard = None;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SettingsFileStamp {
    Missing,
    Regular(morrow_fs_guard::FileIdentity),
}

struct AppRuntimeCancelGuard(Arc<app_runtime::AppRuntime>);

impl Drop for AppRuntimeCancelGuard {
    fn drop(&mut self) {
        self.0.cancel_tree().cancel_all();
    }
}

#[derive(Debug)]
pub(crate) struct BgDbGate {
    pub(crate) detached: AtomicBool,
    pub(crate) active_bg_ticks: AtomicUsize,
    mu: Mutex<()>,
    cv: Condvar,
}

impl Default for BgDbGate {
    fn default() -> Self {
        Self {
            detached: AtomicBool::new(false),
            active_bg_ticks: AtomicUsize::new(0),
            mu: Mutex::new(()),
            cv: Condvar::new(),
        }
    }
}

thread_local! {
    static IN_BG_DB_TICK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ACTIVE_REQUEST_CANCEL_TOKEN: std::cell::RefCell<Option<CancelToken>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct RequestCancelScope {
    prev: Option<CancelToken>,
}

impl RequestCancelScope {
    pub(crate) fn enter(token: Option<CancelToken>) -> Self {
        let prev = ACTIVE_REQUEST_CANCEL_TOKEN.with(|cell| cell.replace(token));
        Self { prev }
    }
}

impl Drop for RequestCancelScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACTIVE_REQUEST_CANCEL_TOKEN.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

pub(crate) struct BgDbTickGuard {
    gate: Arc<BgDbGate>,
    prev_in_tick: bool,
}

impl Drop for BgDbTickGuard {
    fn drop(&mut self) {
        IN_BG_DB_TICK.with(|c| c.set(self.prev_in_tick));
        if self.gate.active_bg_ticks.fetch_sub(1, Ordering::SeqCst) == 1 {
            let _g = match self.gate.mu.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            self.gate.cv.notify_all();
        }
    }
}

#[derive(Debug)]
pub(crate) struct SettingsCacheEntry {
    stamp: SettingsFileStamp,
    value: Value,
}

pub struct LiveCore<E: PlatformEffects> {
    pub directory: PathBuf,
    pub effects: Arc<Mutex<E>>,
    pub session: Arc<Mutex<IpcSession>>,
    pub(crate) state: Arc<Mutex<LiveState>>,
    pub(crate) debug_lines: Arc<Mutex<Vec<Value>>>,
    pub(crate) fast_db_cache: Arc<Mutex<db::DbCache>>,
    pub(crate) slow_db_pool: Arc<SlowDbPool>,
    pub(crate) db_cache_epoch: Arc<AtomicU64>,
    pub(crate) recipient_index: Arc<Mutex<recipient_index::RecipientIndex>>,
    pub(crate) query_interrupts: Arc<QueryInterrupts>,
    pub(crate) active_spokes: Arc<AtomicUsize>,
    pub(crate) foreground_mail_activity: Arc<AtomicUsize>,
    pub(crate) event_wake: Arc<Mutex<Option<EventWakeFn>>>,
    pub(crate) fts_sync_gate: Arc<Mutex<()>>,
    pub(crate) fts_catch_up_clean: Arc<AtomicBool>,
    pub(crate) fts_resync_needed: Arc<AtomicBool>,
    pub(crate) fts_dirty_ids: Arc<Mutex<Vec<String>>>,
    pub(crate) scheduled_wake: Arc<ScheduledWake>,
    pub(crate) scheduled_send_gate: Arc<Mutex<()>>,
    pub(crate) settings_lock: Arc<Mutex<Option<SettingsCacheEntry>>>,
    pub(crate) checklists_lock: Arc<Mutex<()>>,
    pub(crate) window_state_lock: Arc<Mutex<()>>,
    /// Declared before worker thread guards so dropping the primary `LiveCore`
    /// cancels the root `CancelTree` first, then joins worker threads, then
    /// shuts down `mail_db_engine` and drains `app_runtime`.
    cancel_on_drop: Arc<Option<AppRuntimeCancelGuard>>,
    scheduled_thread: Arc<Option<ScheduledThreadGuard>>,
    pub(crate) sync_coordinator: Arc<SyncCoordinator>,
    pub(crate) foreground_opens: Arc<ForegroundOpenTracker>,
    pub(crate) action_publish: Arc<ActionPublishCoordinator>,
    pub(crate) action_wake: Arc<ScheduledWake>,
    action_thread: Arc<Option<ScheduledThreadGuard>>,
    pub(crate) delta_coalescer: Arc<Mutex<delta_push::UiDeltaCoalescer>>,
    pub(crate) delta_push_wake: Arc<ScheduledWake>,
    delta_push_thread: Arc<Option<ScheduledThreadGuard>>,
    pub(crate) bg_sync_wake: Arc<ScheduledWake>,
    pub(crate) idle_signal: IdleSignal,
    pub(crate) idle_cancel: ImapIdleCancelHandle,
    bg_sync_thread: Arc<Option<ScheduledThreadGuard>>,
    idle_thread: Arc<Option<ImapIdleThreadGuard>>,
    pub(crate) skill_schedule_wake: Arc<skill_scheduler::SkillScheduleWake>,
    skill_schedule_thread: Arc<Option<skill_scheduler::SkillScheduleThreadGuard>>,
    dry_run_cancel_guard: Arc<DryRunCancelGuard>,
    pub(crate) updater_wake: Arc<updater::UpdaterWake>,
    updater_thread: Arc<Mutex<Option<UpdaterThreadGuard>>>,
    pub(crate) ai_http_client: Arc<Mutex<Option<ai_draft_write::SharedAiHttp>>>,
    pub(crate) bot_controller: Option<Arc<morrow_bot_server::runtime_bridge::ListenerController>>,
    pub(crate) bg_db_gate: Arc<BgDbGate>,
    pub(crate) mail_db_engine: Arc<Mutex<Option<Arc<MailDbEngine>>>>,
    pub(crate) app_runtime: Arc<app_runtime::AppRuntime>,
    pub(crate) sidecar_mode: db::SidecarMode,
    pub(crate) live_sqlite: bool,
    #[cfg(test)]
    pub(crate) live_draft_worker_override: Arc<AtomicBool>,
}

impl<E: PlatformEffects> Clone for LiveCore<E> {
    fn clone(&self) -> Self {
        Self {
            directory: self.directory.clone(),
            effects: Arc::clone(&self.effects),
            session: Arc::clone(&self.session),
            state: Arc::clone(&self.state),
            debug_lines: Arc::clone(&self.debug_lines),
            fast_db_cache: Arc::clone(&self.fast_db_cache),
            slow_db_pool: Arc::clone(&self.slow_db_pool),
            db_cache_epoch: Arc::clone(&self.db_cache_epoch),
            recipient_index: Arc::clone(&self.recipient_index),
            query_interrupts: Arc::clone(&self.query_interrupts),
            active_spokes: Arc::clone(&self.active_spokes),
            foreground_mail_activity: Arc::clone(&self.foreground_mail_activity),
            event_wake: Arc::clone(&self.event_wake),
            fts_sync_gate: Arc::clone(&self.fts_sync_gate),
            fts_catch_up_clean: Arc::clone(&self.fts_catch_up_clean),
            fts_resync_needed: Arc::clone(&self.fts_resync_needed),
            fts_dirty_ids: Arc::clone(&self.fts_dirty_ids),
            scheduled_wake: Arc::clone(&self.scheduled_wake),
            scheduled_send_gate: Arc::clone(&self.scheduled_send_gate),
            settings_lock: Arc::clone(&self.settings_lock),
            checklists_lock: Arc::clone(&self.checklists_lock),
            window_state_lock: Arc::clone(&self.window_state_lock),
            cancel_on_drop: Arc::clone(&self.cancel_on_drop),
            scheduled_thread: Arc::clone(&self.scheduled_thread),
            sync_coordinator: Arc::clone(&self.sync_coordinator),
            foreground_opens: Arc::clone(&self.foreground_opens),
            action_publish: Arc::clone(&self.action_publish),
            action_wake: Arc::clone(&self.action_wake),
            action_thread: Arc::clone(&self.action_thread),
            delta_coalescer: Arc::clone(&self.delta_coalescer),
            delta_push_wake: Arc::clone(&self.delta_push_wake),
            delta_push_thread: Arc::clone(&self.delta_push_thread),
            bg_sync_wake: Arc::clone(&self.bg_sync_wake),
            idle_signal: self.idle_signal.clone(),
            idle_cancel: self.idle_cancel.clone(),
            bg_sync_thread: Arc::clone(&self.bg_sync_thread),
            idle_thread: Arc::clone(&self.idle_thread),
            skill_schedule_wake: Arc::clone(&self.skill_schedule_wake),
            skill_schedule_thread: Arc::clone(&self.skill_schedule_thread),
            dry_run_cancel_guard: Arc::clone(&self.dry_run_cancel_guard),
            updater_wake: Arc::clone(&self.updater_wake),
            updater_thread: Arc::clone(&self.updater_thread),
            ai_http_client: Arc::clone(&self.ai_http_client),
            bot_controller: self.bot_controller.clone(),
            bg_db_gate: Arc::clone(&self.bg_db_gate),
            mail_db_engine: Arc::clone(&self.mail_db_engine),
            app_runtime: Arc::clone(&self.app_runtime),
            sidecar_mode: self.sidecar_mode,
            live_sqlite: self.live_sqlite,
            #[cfg(test)]
            live_draft_worker_override: Arc::clone(&self.live_draft_worker_override),
        }
    }
}

impl<E: PlatformEffects> LiveCore<E> {
    pub fn new(directory: PathBuf, effects: E) -> io::Result<Self> {
        Self::new_with_options(directory, effects, false, false)
    }

    pub fn new_with_settlement(
        directory: PathBuf,
        effects: E,
        settle_legacy: bool,
    ) -> io::Result<Self> {
        Self::new_with_options(directory, effects, settle_legacy, settle_legacy)
    }

    pub fn new_with_options(
        directory: PathBuf,
        effects: E,
        settle_legacy: bool,
        live_sqlite: bool,
    ) -> io::Result<Self> {
        let directory = effects.validate_profile_dir(&directory)?;
        let (settlement_note, replayed_legacy_wal) = if settle_legacy {
            match morrow_sqlite_fts::settle_legacy_checkpoint(&directory) {
                Ok(morrow_sqlite_fts::LegacySettlement::NoOp) => (None, false),
                Ok(morrow_sqlite_fts::LegacySettlement::Settled {
                    replayed_frames,
                    removed_sidecars,
                    sequence,
                }) => (
                    Some(format!(
                        "settled frames={replayed_frames} sidecars={removed_sidecars} seq={}",
                        sequence.map_or_else(|| "none".to_owned(), |s| s.to_string())
                    )),
                    replayed_frames > 0,
                ),
                Err(err) => (Some(format!("legacy settlement failed: {err}")), true),
            }
        } else {
            (None, false)
        };
        let sidecar_mode = if live_sqlite {
            db::SidecarMode::LiveSqlite
        } else {
            db::SidecarMode::StrictSynthetic
        };
        let norm_notes = if live_sqlite {
            db::normalize_live_sqlite_dbs_with_options(&effects, &directory, replayed_legacy_wal)
        } else {
            Vec::new()
        };
        let scan = effects.startup_recovery(&directory);
        let diag_override = effects.startup_diagnostic_override(&scan);
        let sandboxed = effects
            .secrets_status()
            .get("sandboxed")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let updater = LiveUpdater::new(
            effects.platform_tag(),
            effects.update_nonce_prefix(),
            effects.manual_update_message(),
            scan,
            diag_override,
        )
        .with_live_profile(directory.clone(), live_sqlite, sandboxed);
        let mut session = IpcSession::default();
        session.open_window(WindowKey::Main);
        let fast_db_cache =
            db::DbCache::with_cache_size_kib(sidecar_mode, db::FAST_READONLY_CACHE_SIZE_KIB);
        let slow_db_pool = SlowDbPool::new(sidecar_mode);
        let body_session = morrow_mail_engine::storage::random_hex(16);
        let now_ms = now_epoch_ms();
        let body_started_at = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let app_runtime = Arc::new(app_runtime::AppRuntime::new()?);
        let cancel_on_drop = Arc::new(Some(AppRuntimeCancelGuard(Arc::clone(&app_runtime))));
        let db_cache_epoch = Arc::new(AtomicU64::new(0));
        let recipient_index = Arc::new(Mutex::new(recipient_index::RecipientIndex::default()));
        let fts_catch_up_clean = Arc::new(AtomicBool::new(false));
        let fts_resync_needed = Arc::new(AtomicBool::new(false));
        let fts_dirty_ids = Arc::new(Mutex::new(Vec::new()));
        let bg_sync_wake = Arc::new(ScheduledWake::default());
        let delta_coalescer = Arc::new(Mutex::new(delta_push::UiDeltaCoalescer::default()));
        let delta_push_wake = Arc::new(ScheduledWake::default());
        let (mail_db_engine, engine_note) = if live_sqlite {
            let mutation_sink = Self::build_domain_mutation_sink(
                Arc::clone(&recipient_index),
                Arc::clone(&fts_catch_up_clean),
                Arc::clone(&fts_resync_needed),
                Arc::clone(&fts_dirty_ids),
                Arc::clone(&bg_sync_wake),
                Arc::clone(&delta_coalescer),
                Arc::clone(&delta_push_wake),
            );
            let cfg = MailDbConfig::new(&directory, MAIL_DB)
                .with_policy(JournalPolicy::LiveDeleteFallback)
                .with_mutation_sink(mutation_sink);
            match MailDbEngine::open(cfg) {
                Ok(engine) => (Some(Arc::new(engine)), None),
                Err(err) => (
                    None,
                    Some(format!("MailDbEngine open fallback ({}): {}", err.code, err.message)),
                ),
            }
        } else {
            (None, None)
        };
        let bot_controller = (live_sqlite && !sandboxed)
            .then(|| Arc::new(morrow_bot_server::runtime_bridge::ListenerController::new()));
        let mut core = Self {
            directory: directory.clone(),
            effects: Arc::new(Mutex::new(effects)),
            session: Arc::new(Mutex::new(session)),
            state: Arc::new(Mutex::new(LiveState {
                reader_seed: None,
                receipts: ReceiptState::default(),
                active_drafts: HashMap::new(),
                active_translations: HashMap::new(),
                translate_sources: HashMap::new(),
                translate_source_order: VecDeque::new(),
                translate_piece_cache: ai_summary_translate::TranslateLruCache::default(),
                latest_translate_snapshot: None,
                next_translate_seq: 1,
                summary_plans: HashMap::new(),
                active_summaries: HashMap::new(),
                compose_selection_reviews: HashMap::new(),
                compose_promise_reviews: HashMap::new(),
                next_plan_id: 0,
                live_reads: 0,
                updater,
                last_link_notice: None,
                sync_states: HashMap::new(),
                last_sync_key: None,
                body_progress: BodyProgress::new(body_session, body_started_at),
                active_scope: None,
                bg_accounts: HashMap::new(),
                notification_gate_since_ms: now_ms,
                last_notification_shown_ms: 0,
                last_snooze_check_ms: None,
                last_notification_status: None,
                pending_notification_target: None,
                notification_targets: VecDeque::new(),
            })),
            debug_lines: Arc::new(Mutex::new(Vec::new())),
            fast_db_cache: Arc::new(Mutex::new(fast_db_cache)),
            slow_db_pool: Arc::new(slow_db_pool),
            db_cache_epoch,
            recipient_index,
            query_interrupts: Arc::new(QueryInterrupts::default()),
            active_spokes: Arc::new(AtomicUsize::new(0)),
            foreground_mail_activity: Arc::new(AtomicUsize::new(0)),
            event_wake: Arc::new(Mutex::new(None)),
            fts_sync_gate: Arc::new(Mutex::new(())),
            fts_catch_up_clean,
            fts_resync_needed,
            fts_dirty_ids,
            scheduled_wake: Arc::new(ScheduledWake::default()),
            scheduled_send_gate: Arc::new(Mutex::new(())),
            settings_lock: Arc::new(Mutex::new(None)),
            checklists_lock: Arc::new(Mutex::new(())),
            window_state_lock: Arc::new(Mutex::new(())),
            cancel_on_drop,
            scheduled_thread: Arc::new(None),
            sync_coordinator: Arc::new(SyncCoordinator::default()),
            foreground_opens: Arc::new(ForegroundOpenTracker::default()),
            action_publish: Arc::new(ActionPublishCoordinator::default()),
            action_wake: Arc::new(ScheduledWake::default()),
            action_thread: Arc::new(None),
            delta_coalescer,
            delta_push_wake,
            delta_push_thread: Arc::new(None),
            bg_sync_wake,
            idle_signal: IdleSignal::new(),
            idle_cancel: ImapIdleCancelHandle::default(),
            bg_sync_thread: Arc::new(None),
            idle_thread: Arc::new(None),
            skill_schedule_wake: Arc::new(skill_scheduler::SkillScheduleWake::default()),
            skill_schedule_thread: Arc::new(None),
            dry_run_cancel_guard: Arc::new(DryRunCancelGuard(directory)),
            updater_wake: Arc::new(updater::UpdaterWake::default()),
            updater_thread: Arc::new(Mutex::new(None)),
            ai_http_client: Arc::new(Mutex::new(None)),
            bot_controller,
            bg_db_gate: Arc::new(BgDbGate::default()),
            mail_db_engine: Arc::new(Mutex::new(mail_db_engine)),
            app_runtime,
            sidecar_mode,
            live_sqlite,
            #[cfg(test)]
            live_draft_worker_override: Arc::new(AtomicBool::new(false)),
        };
        if let Some(note) = engine_note {
            core.push_debug_line("storage.engine", &note);
        }
        if let Some(note) = settlement_note {
            core.push_debug_line("storage.replay", &note);
        }
        for note in norm_notes {
            core.push_debug_line("storage.normalize", &note);
        }
        if live_sqlite {
            struct StartupAiMigrationHost<'a, E: PlatformEffects>(&'a LiveCore<E>);
            impl<E: PlatformEffects> SpokeHost for StartupAiMigrationHost<'_, E> {
                fn profile_dir(&self) -> Option<&Path> {
                    Some(&self.0.directory)
                }
                fn window(&self) -> Window {
                    Window::Main
                }
                fn reader_seed(&self) -> Option<&Value> {
                    None
                }
                fn emit_event(&mut self, _channel: &str, _payload: Value) {}
                fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                    self.0.with_effects(|effects| effects.read_secret(account))
                }
                fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                    self.0
                        .with_effects(|effects| effects.write_secret(account, secret_json))
                }
                fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                    self.0
                        .with_effects(|effects| effects.delete_secret(account))
                }
                fn diagnostics_note(&mut self, stage: &str, message: &str) {
                    self.0.push_debug_line(stage, message);
                }
            }
            let mut startup_host = StartupAiMigrationHost(&core);
            match morrow_agent_policy::ipc::migrate_legacy_plaintext_api_key(
                &mut startup_host,
                &core.directory,
            ) {
                Ok(true) => core.push_debug_line(
                    "ai.migrate",
                    "Migrated legacy plaintext AI API key to secure storage.",
                ),
                Ok(false) => {}
                Err(err) => core.push_debug_line("ai.migrate", &err),
            }
            handlers::recover_interrupted_scheduled_sends(&core);
            handlers::recover_interrupted_mail_actions(&core);
            let worker_core = core.clone_without_scheduler();
            let wake_ref = Arc::clone(&core.scheduled_wake);
            if let Ok(handle) = thread::Builder::new()
                .name("morrow-scheduled-send".to_owned())
                .spawn(move || handlers::scheduled_executor_loop(worker_core))
            {
                core.scheduled_thread = Arc::new(Some(ScheduledThreadGuard {
                    wake: wake_ref,
                    handle: Mutex::new(Some(handle)),
                }));
            }

            let action_core = core.clone_without_scheduler();
            let action_wake_ref = Arc::clone(&core.action_wake);
            if let Ok(handle) = thread::Builder::new()
                .name("morrow-mail-actions".to_owned())
                .spawn(move || handlers::background_action_settlement_loop(action_core))
            {
                core.action_thread = Arc::new(Some(ScheduledThreadGuard {
                    wake: action_wake_ref,
                    handle: Mutex::new(Some(handle)),
                }));
            }

            let delta_core = core.clone_without_scheduler();
            let delta_wake_ref = Arc::clone(&core.delta_push_wake);
            if let Ok(handle) = thread::Builder::new()
                .name("morrow-delta-push".to_owned())
                .spawn(move || delta_push::delta_push_loop(delta_core))
            {
                core.delta_push_thread = Arc::new(Some(ScheduledThreadGuard {
                    wake: delta_wake_ref,
                    handle: Mutex::new(Some(handle)),
                }));
            }

            let bg_core = core.clone_without_scheduler();
            let bg_wake_ref = Arc::clone(&core.bg_sync_wake);
            if let Ok(handle) = thread::Builder::new()
                .name("morrow-bg-sync".to_owned())
                .spawn(move || handlers::background_sync_loop(bg_core))
            {
                core.bg_sync_thread = Arc::new(Some(ScheduledThreadGuard {
                    wake: bg_wake_ref,
                    handle: Mutex::new(Some(handle)),
                }));
            }

            let idle_core = core.clone_without_scheduler();
            let idle_cancel_ref = core.idle_cancel.clone();
            let idle_sig_ref = core.idle_signal.clone();
            if let Ok(handle) = thread::Builder::new()
                .name("morrow-imap-idle".to_owned())
                .spawn(move || handlers::imap_idle_loop(idle_core))
            {
                core.idle_thread = Arc::new(Some(ImapIdleThreadGuard {
                    cancel: idle_cancel_ref,
                    signal: idle_sig_ref,
                    handle: Mutex::new(Some(handle)),
                }));
            }

            let skill_core = core.clone_without_scheduler();
            let skill_wake_ref = Arc::clone(&core.skill_schedule_wake);
            if let Ok(handle) = thread::Builder::new()
                .name("morrow-skill-scheduler".to_owned())
                .spawn(move || skill_scheduler::skill_schedule_loop(skill_core))
            {
                core.skill_schedule_thread = Arc::new(Some(
                    skill_scheduler::SkillScheduleThreadGuard::new(skill_wake_ref, handle),
                ));
            }
            core.ensure_updater_thread();
            core.sync_bot_controller();
        }
        Ok(core)
    }

    pub(crate) fn clone_without_scheduler(&self) -> Self {
        Self {
            directory: self.directory.clone(),
            effects: Arc::clone(&self.effects),
            session: Arc::clone(&self.session),
            state: Arc::clone(&self.state),
            debug_lines: Arc::clone(&self.debug_lines),
            fast_db_cache: Arc::clone(&self.fast_db_cache),
            slow_db_pool: Arc::clone(&self.slow_db_pool),
            db_cache_epoch: Arc::clone(&self.db_cache_epoch),
            recipient_index: Arc::clone(&self.recipient_index),
            query_interrupts: Arc::clone(&self.query_interrupts),
            active_spokes: Arc::clone(&self.active_spokes),
            foreground_mail_activity: Arc::clone(&self.foreground_mail_activity),
            event_wake: Arc::clone(&self.event_wake),
            fts_sync_gate: Arc::clone(&self.fts_sync_gate),
            fts_catch_up_clean: Arc::clone(&self.fts_catch_up_clean),
            fts_resync_needed: Arc::clone(&self.fts_resync_needed),
            fts_dirty_ids: Arc::clone(&self.fts_dirty_ids),
            scheduled_wake: Arc::clone(&self.scheduled_wake),
            scheduled_send_gate: Arc::clone(&self.scheduled_send_gate),
            settings_lock: Arc::clone(&self.settings_lock),
            checklists_lock: Arc::clone(&self.checklists_lock),
            window_state_lock: Arc::clone(&self.window_state_lock),
            cancel_on_drop: Arc::new(None),
            scheduled_thread: Arc::new(None),
            sync_coordinator: Arc::clone(&self.sync_coordinator),
            foreground_opens: Arc::clone(&self.foreground_opens),
            action_publish: Arc::clone(&self.action_publish),
            action_wake: Arc::clone(&self.action_wake),
            action_thread: Arc::new(None),
            delta_coalescer: Arc::clone(&self.delta_coalescer),
            delta_push_wake: Arc::clone(&self.delta_push_wake),
            delta_push_thread: Arc::new(None),
            bg_sync_wake: Arc::clone(&self.bg_sync_wake),
            idle_signal: self.idle_signal.clone(),
            idle_cancel: self.idle_cancel.clone(),
            bg_sync_thread: Arc::new(None),
            idle_thread: Arc::new(None),
            skill_schedule_wake: Arc::clone(&self.skill_schedule_wake),
            skill_schedule_thread: Arc::new(None),
            dry_run_cancel_guard: Arc::clone(&self.dry_run_cancel_guard),
            updater_wake: Arc::clone(&self.updater_wake),
            updater_thread: Arc::new(Mutex::new(None)),
            ai_http_client: Arc::clone(&self.ai_http_client),
            bot_controller: None,
            bg_db_gate: Arc::clone(&self.bg_db_gate),
            mail_db_engine: Arc::clone(&self.mail_db_engine),
            app_runtime: Arc::clone(&self.app_runtime),
            sidecar_mode: self.sidecar_mode,
            live_sqlite: self.live_sqlite,
            #[cfg(test)]
            live_draft_worker_override: Arc::clone(&self.live_draft_worker_override),
        }
    }

    /// Returns the shared process-wide [`app_runtime::AppRuntime`].
    pub fn app_runtime(&self) -> &Arc<app_runtime::AppRuntime> {
        &self.app_runtime
    }

    /// Returns the root `AppRoot` [`CancelToken`].
    pub fn root_cancel_token(&self) -> CancelToken {
        self.app_runtime.root_cancel_token()
    }

    /// Cancels all in-flight tokens scoped to `key` (strictly isolated to that window's subtree).
    pub fn cancel_window(&self, key: WindowKey) -> usize {
        self.app_runtime.cancel_tree().cancel_window(key)
    }

    /// Cancels all in-flight tokens scoped to `account_id`.
    pub fn cancel_account(&self, account_id: &str) -> bool {
        self.app_runtime.cancel_tree().cancel_account(account_id)
    }

    pub(crate) fn current_request_cancel_token() -> Option<CancelToken> {
        ACTIVE_REQUEST_CANCEL_TOKEN.with(|cell| cell.borrow().clone())
    }

    pub(crate) fn is_active_request_cancelled(&self) -> bool {
        Self::current_request_cancel_token()
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    }

    pub(crate) fn is_bg_db_detached(&self) -> bool {
        self.bg_db_gate.detached.load(Ordering::SeqCst)
    }

    pub(crate) fn in_bg_db_tick() -> bool {
        IN_BG_DB_TICK.with(std::cell::Cell::get)
    }

    pub(crate) fn enter_bg_db_tick(&self) -> Option<BgDbTickGuard> {
        if self.bg_db_gate.detached.load(Ordering::SeqCst) || self.is_update_gate_closed() {
            return None;
        }
        self.bg_db_gate.active_bg_ticks.fetch_add(1, Ordering::SeqCst);
        if self.bg_db_gate.detached.load(Ordering::SeqCst) || self.is_update_gate_closed() {
            if self.bg_db_gate.active_bg_ticks.fetch_sub(1, Ordering::SeqCst) == 1 {
                let _g = match self.bg_db_gate.mu.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                self.bg_db_gate.cv.notify_all();
            }
            return None;
        }
        let prev_in_tick = IN_BG_DB_TICK.with(|c| c.replace(true));
        Some(BgDbTickGuard {
            gate: Arc::clone(&self.bg_db_gate),
            prev_in_tick,
        })
    }

    pub(crate) fn reattach_bg_db_if_needed(&self) {
        if Self::in_bg_db_tick()
            || self.is_update_gate_closed()
            || !self.directory.join(MAIL_DB).exists()
        {
            return;
        }
        if self.bg_db_gate.detached.swap(false, Ordering::SeqCst) {
            self.notify_scheduled_wake();
            self.notify_action_wake();
            self.notify_bg_sync_wake();
            self.notify_idle_wake();
            self.notify_skill_schedule_wake();
            self.notify_delta_push_wake();
        }
    }

    /// Returns the mounted [`MailDbEngine`] (present when `live_sqlite` is enabled).
    /// Lazily remounts after `close_cached_db()` once `mail.db` exists and the update
    /// quiescence gate is open.
    pub fn mail_db_engine(&self) -> Option<Arc<MailDbEngine>> {
        if !self.live_sqlite || self.is_update_gate_closed() {
            return None;
        }
        if Self::in_bg_db_tick() && self.is_bg_db_detached() {
            return None;
        }
        {
            let guard = match self.mail_db_engine.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(engine) = guard.as_ref() {
                if Self::in_bg_db_tick() && self.is_bg_db_detached() {
                    return None;
                }
                return Some(Arc::clone(engine));
            }
        }
        if !self.directory.join(MAIL_DB).exists() {
            return None;
        }
        if Self::in_bg_db_tick() && self.is_bg_db_detached() {
            return None;
        }
        let cfg = MailDbConfig::new(&self.directory, MAIL_DB)
            .with_policy(JournalPolicy::LiveDeleteFallback)
            .with_mutation_sink(self.domain_mutation_sink());
        let opened = match MailDbEngine::open(cfg) {
            Ok(engine) => Arc::new(engine),
            Err(err) => {
                self.push_debug_line(
                    "storage.engine",
                    &format!(
                        "MailDbEngine remount fallback ({}): {}",
                        err.code, err.message
                    ),
                );
                return None;
            }
        };
        if self.is_update_gate_closed() || (Self::in_bg_db_tick() && self.is_bg_db_detached()) {
            let _ = opened.shutdown();
            return None;
        }
        let mounted = {
            let mut guard = match self.mail_db_engine.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(existing) = guard.as_ref() {
                let existing = Arc::clone(existing);
                drop(guard);
                let _ = opened.shutdown();
                existing
            } else {
                *guard = Some(Arc::clone(&opened));
                opened
            }
        };
        if !Self::in_bg_db_tick() {
            self.reattach_bg_db_if_needed();
        }
        Some(mounted)
    }

    /// Returns a type-erased [`StorageHandle`] for `SpokeHost` consumers when mounted.
    pub fn storage_handle(&self) -> Option<StorageHandle> {
        self.mail_db_engine()
            .map(MailDbEngine::into_storage_handle)
    }

    /// Builds a post-commit [`DomainMutationSink`] that marks `RecipientIndex`
    /// dirty, queues `fts_sync` updates for content/structural mutations, and
    /// feeds `UiDeltaCoalescer` strictly outside SQLite write locks (never
    /// holding a DB lock across `.await` or UI observers).
    ///
    /// In-place SQLite commits intentionally do NOT bump `db_cache_epoch`:
    /// `DbCache::ensure_slot_once` preserves its warm 64 MiB page cache,
    /// prepared statements, `AttachmentMetaCache`, and `VirtualFolderTotalsCache`,
    /// refreshing volatile caches via `PRAGMA data_version` (and reopening on
    /// `PRAGMA schema_version` or file-identity change). Destructive file swaps
    /// still bump `db_cache_epoch` via `close_cached_db` / `release_cached_db_for_write`.
    #[allow(clippy::too_many_arguments)]
    fn build_domain_mutation_sink(
        sink_recipients: Arc<Mutex<recipient_index::RecipientIndex>>,
        sink_clean: Arc<AtomicBool>,
        sink_resync: Arc<AtomicBool>,
        sink_dirty: Arc<Mutex<Vec<String>>>,
        sink_bg_wake: Arc<ScheduledWake>,
        sink_delta: Arc<Mutex<delta_push::UiDeltaCoalescer>>,
        sink_delta_wake: Arc<ScheduledWake>,
    ) -> DomainMutationSink {
        Arc::new(move |mutation: DomainMutation| {
            // Runs strictly AFTER tx.commit() releases SQLite locks.
            // Never triggers UI observers or awaits under a DB lock.
            {
                let mut idx = match sink_recipients.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                idx.on_domain_mutation(&mutation);
            }
            let (dirty_ids, needs_full_resync): (Vec<String>, bool) = match &mutation {
                DomainMutation::MessagesUpserted { message_ids, .. }
                | DomainMutation::MessagesDeleted { message_ids, .. } => {
                    (message_ids.clone(), message_ids.is_empty())
                }
                // FTS only indexes subject/sender/snippet/body (never unread/starred flags).
                DomainMutation::FlagsChanged { .. } => (Vec::new(), false),
                DomainMutation::DraftChanged { draft_id, .. } => {
                    if draft_id.is_empty() {
                        (Vec::new(), true)
                    } else {
                        (vec![draft_id.clone()], false)
                    }
                }
                DomainMutation::FoldersChanged { .. } => (Vec::new(), true),
            };
            if !dirty_ids.is_empty() {
                let mut guard = match sink_dirty.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                for id in &dirty_ids {
                    if !id.is_empty() && !guard.contains(id) {
                        guard.push(id.clone());
                    }
                }
                drop(guard);
                sink_resync.store(true, Ordering::SeqCst);
                sink_clean.store(false, Ordering::SeqCst);
                sink_bg_wake.notify();
            } else if needs_full_resync {
                sink_resync.store(true, Ordering::SeqCst);
                sink_clean.store(false, Ordering::SeqCst);
                sink_bg_wake.notify();
            }
            delta_push::record_mutation_for_delta_push(&sink_delta, &sink_delta_wake, &mutation);
        })
    }

    /// Returns a post-commit [`DomainMutationSink`] that notifies `RecipientIndex`,
    /// queues FTS updates for content/structural mutations, and feeds
    /// `UiDeltaCoalescer` strictly outside SQLite write locks while keeping warm
    /// `DbCache` connections intact (refreshed via `PRAGMA data_version`).
    pub fn domain_mutation_sink(&self) -> DomainMutationSink {
        Self::build_domain_mutation_sink(
            Arc::clone(&self.recipient_index),
            Arc::clone(&self.fts_catch_up_clean),
            Arc::clone(&self.fts_resync_needed),
            Arc::clone(&self.fts_dirty_ids),
            Arc::clone(&self.bg_sync_wake),
            Arc::clone(&self.delta_coalescer),
            Arc::clone(&self.delta_push_wake),
        )
    }

    /// Records a post-commit [`DomainMutation`] from a production write path whose
    /// FTS synchronization has already been handled (e.g. `dispatch_spoke` after
    /// `fts_sync::sync_after_write` or background sync/action settlement).
    /// Runs strictly outside SQLite write locks with zero I/O, preserving warm
    /// `DbCache` connections (which refresh volatile caches via `PRAGMA data_version`).
    pub(crate) fn emit_post_commit_domain_mutation(&self, mutation: DomainMutation) {
        {
            let mut idx = match self.recipient_index.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            idx.on_domain_mutation(&mutation);
        }
        delta_push::record_mutation_for_delta_push(
            &self.delta_coalescer,
            &self.delta_push_wake,
            &mutation,
        );
    }

    /// Injects up to [`MAX_NEIGHBOR_PREFETCH_SLOTS`] (`4`) cold neighbor `emailId`s
    /// for `account_id` into the background `BODY.PEEK[]` priority slot.
    pub(crate) fn enqueue_neighbor_body_prefetch(
        &self,
        account_id: &str,
        email_ids: &[String],
    ) -> usize {
        let acct = account_id.trim();
        if acct.is_empty() || acct == local_archive_read::LOCAL_ACCOUNT_ID || email_ids.is_empty() {
            return 0;
        }
        let mut bounded: Vec<String> = Vec::with_capacity(MAX_NEIGHBOR_PREFETCH_SLOTS);
        for raw in email_ids {
            let trimmed = raw.trim();
            if trimmed.is_empty() || bounded.iter().any(|existing| existing == trimmed) {
                continue;
            }
            bounded.push(trimmed.to_owned());
            if bounded.len() >= MAX_NEIGHBOR_PREFETCH_SLOTS {
                break;
            }
        }
        if bounded.is_empty() {
            return 0;
        }
        let accepted = bounded.len();
        let now_ms = now_epoch_ms();
        let should_wake = self.with_state(|state| {
            let entry = state.bg_accounts.entry(acct.to_owned()).or_default();
            entry.priority_body_fill_ids.clear();
            for id in bounded {
                entry.priority_body_fill_ids.push_back(id);
            }
            if entry.needs_auth
                || entry.paused_until_ms > now_ms
                || entry.backoff_until_ms > now_ms
            {
                return false;
            }
            entry.body_caught_up = false;
            entry.next_body_fill_at_ms = 0;
            true
        });
        if should_wake && morrow_mail_engine::transport::is_online() {
            self.notify_bg_sync_wake();
        }
        accepted
    }

    /// Immediately flushes all pending `UiDeltaCoalescer` batches (outside SQLite
    /// write locks) and broadcasts them on `"mail:emailsUpdated"`.
    #[cfg(test)]
    pub(crate) fn flush_pending_deltas_now(&self) -> usize {
        let batches = {
            let mut guard = match self.delta_coalescer.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.drain_due(Instant::now(), true)
        };
        let mut sent = 0usize;
        for batch in &batches {
            if delta_push::broadcast_flushed_delta(self, batch) {
                sent += 1;
            }
        }
        sent
    }

    pub(crate) fn ensure_updater_thread(&self) {
        if !self.live_sqlite || !self.with_state(|state| state.updater.is_enabled()) {
            return;
        }
        let mut slot = match self.updater_thread.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if slot.is_some() {
            return;
        }
        {
            let w = match self.updater_wake.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if w.stop {
                return;
            }
        }
        let upd_core = self.clone_without_scheduler();
        let upd_wake_ref = Arc::clone(&self.updater_wake);
        if let Ok(handle) = thread::Builder::new()
            .name("morrow-updater".to_owned())
            .spawn(move || updater::run_updater_loop(upd_core))
        {
            *slot = Some(UpdaterThreadGuard {
                wake: upd_wake_ref,
                handle: Mutex::new(Some(handle)),
            });
        }
    }

    pub(crate) fn notify_updater_check(&self) {
        self.ensure_updater_thread();
        self.updater_wake.notify_manual_check();
    }

    pub(crate) fn notify_updater_gate_watch(&self) {
        if self.live_sqlite && self.with_state(|state| state.updater.is_watching_commit_cancel()) {
            self.ensure_updater_thread();
            self.updater_wake.notify_state_changed();
        }
    }

    pub(crate) fn active_spokes_count(&self) -> usize {
        self.active_spokes.load(Ordering::SeqCst)
    }

    pub(crate) fn enter_foreground_mail_activity(&self) -> ForegroundActivityGuard {
        self.foreground_mail_activity.fetch_add(1, Ordering::SeqCst);
        ForegroundActivityGuard {
            counter: Arc::clone(&self.foreground_mail_activity),
        }
    }

    pub(crate) fn has_foreground_mail_activity(&self) -> bool {
        self.foreground_mail_activity.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn reconcile_update_gate(&self) -> bool {
        let (closed, reopened, snap) = self.with_state(|state| {
            let reopened = state.updater.reconcile_cancelled_quit();
            let closed = state.updater.gate_closed();
            let snap = reopened.then(|| state.updater.snapshot());
            (closed, reopened, snap)
        });
        if reopened {
            if let Some(state_val) = snap {
                self.with_session(|session| {
                    let _ = session.broadcast("host:updateState", state_val);
                });
                self.notify_event_wake();
            }
            self.reattach_bg_db_if_needed();
            self.notify_scheduled_wake();
            self.notify_action_wake();
            self.notify_bg_sync_wake();
            self.notify_idle_wake();
            self.notify_skill_schedule_wake();
            self.notify_delta_push_wake();
            if self.live_sqlite {
                if let Some(ref ctrl) = self.bot_controller {
                    ctrl.sync_state(&self.directory, bot_backend::make_host_mail_ops(self));
                }
            }
        }
        closed
    }

    pub(crate) fn is_update_gate_closed(&self) -> bool {
        self.reconcile_update_gate()
    }

    pub(crate) fn admit_unless_quiescent(&self) -> Result<(), morrow_updater_policy::Error> {
        quiescence::admit(self.is_update_gate_closed(), false)
    }

    pub fn cancel_pending_update(&self) {
        let (resumed, snap) = self.with_state(|state| {
            let resumed = state.updater.cancel_pending_install();
            let snap = state.updater.snapshot();
            (resumed, snap)
        });
        self.with_session(|session| {
            let _ = session.broadcast("host:updateState", snap);
            if let Some(nonce) = resumed {
                let _ = session.broadcast("host:updateResume", json!({ "nonce": nonce }));
            }
        });
        self.notify_event_wake();
        self.reattach_bg_db_if_needed();
        self.notify_scheduled_wake();
        self.notify_action_wake();
        self.notify_bg_sync_wake();
        self.notify_idle_wake();
        self.notify_skill_schedule_wake();
        self.notify_delta_push_wake();
        self.sync_bot_controller();
    }

    pub(crate) fn sync_bot_controller(&self) {
        if !self.live_sqlite || self.is_update_gate_closed() {
            return;
        }
        if let Some(ref ctrl) = self.bot_controller {
            ctrl.sync_state(&self.directory, bot_backend::make_host_mail_ops(self));
        }
    }

    pub(crate) fn stop_bot_controller(&self) {
        if let Some(ref ctrl) = self.bot_controller {
            let _ = ctrl.stop_and_join();
        }
    }

    #[cfg(test)]
    pub(crate) fn configure_test_updater(
        &self,
        install_env: updater::InstallEnv,
        base_url: String,
        current_version: String,
        trusted_key: Option<morrow_updater_policy::manifest::TrustedKey>,
        spctl_ok: Option<bool>,
    ) {
        self.with_state(|state| {
            state.updater.configure_test_packaged(
                install_env,
                base_url,
                current_version,
                trusted_key,
                spctl_ok,
            );
        });
    }

    pub(crate) fn live_draft_worker_enabled(&self) -> bool {
        #[cfg(test)]
        if self.live_draft_worker_override.load(Ordering::Acquire) {
            return true;
        }
        self.live_sqlite
    }

    #[cfg(test)]
    pub(crate) fn enable_live_draft_worker(&self) {
        self.live_draft_worker_override
            .store(true, Ordering::Release);
    }

    pub(crate) fn notify_scheduled_wake(&self) {
        self.scheduled_wake.notify();
    }

    pub(crate) fn notify_action_wake(&self) {
        self.action_wake.notify();
    }

    pub(crate) fn notify_bg_sync_wake(&self) {
        self.bg_sync_wake.notify();
    }

    pub(crate) fn notify_idle_wake(&self) {
        self.idle_signal.notify_one();
    }

    pub(crate) fn notify_skill_schedule_wake(&self) {
        self.skill_schedule_wake.notify();
    }

    pub(crate) fn notify_delta_push_wake(&self) {
        self.delta_push_wake.notify();
    }

    pub(crate) fn cancel_in_flight_skill_schedule(&self) {
        self.skill_schedule_wake.cancel_and_notify();
        morrow_ai_assistant::cancel_dry_runs_for_dir(&self.directory);
    }

    pub fn activate_notification(&self, notification_id: &str) -> bool {
        handlers::activate_notification_by_id(self, notification_id)
    }

    pub fn record_notification_delivery_result(&self, ok: bool, unsupported: bool) {
        handlers::record_notification_delivery_result(self, ok, unsupported);
    }

    pub fn with_effects<R>(&self, f: impl FnOnce(&mut E) -> R) -> R {
        let mut guard = match self.effects.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    pub fn open_external_url(&self, url: &str) -> Result<ExternalUrlOutput, String> {
        // Release LiveCore.effects before running deferred UI-thread dispatch so concurrent UI handlers cannot AB-BA deadlock.
        let dispatch = self.with_effects(|effects| effects.prepare_open_external_url(url))?;
        match dispatch {
            ExternalUrlDispatch::Output(output) => Ok(output),
            ExternalUrlDispatch::Deferred(run) => run(),
        }
    }

    pub(crate) fn with_state<R>(&self, f: impl FnOnce(&mut LiveState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    pub(crate) fn with_session<R>(&self, f: impl FnOnce(&mut IpcSession) -> R) -> R {
        let mut guard = match self.session.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    pub fn set_event_wake(&self, wake: impl Fn() + Send + Sync + 'static) {
        let mut guard = match self.event_wake.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(Arc::new(wake));
    }

    pub(crate) fn notify_event_wake(&self) {
        let wake = match self.event_wake.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Some(cb) = wake {
            cb();
        }
    }

    pub(crate) fn invalidate_reader_opens(&self) {
        self.foreground_opens
            .invalidate_surface(OpenSurface::ReaderWindow);
        self.sync_coordinator.notify_all();
    }

    pub fn close_window(&self, key: WindowKey) -> bool {
        self.cancel_window(key);
        ai_draft_write::cancel_window_drafts(self, key);
        ai_summary_translate::cancel_window_tasks(self, key);
        if matches!(key, WindowKey::Reader(_)) {
            self.invalidate_reader_opens();
        }
        self.with_session(|session| session.close_window(key))
    }

    pub fn drain_all_events(&self) -> Vec<(WindowKey, Vec<Value>)> {
        self.with_session(|session| session.drain_all())
    }

    fn lock_fast_cache(&self) -> SlotEpochGuard<'_> {
        let entry_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let cache = match self.fast_db_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        SlotEpochGuard {
            cache,
            epoch_counter: &self.db_cache_epoch,
            entry_epoch,
            last_used_ms: None,
            mail_cached: None,
        }
    }

    fn lock_slow_cache(&self) -> SlotEpochGuard<'_> {
        let entry_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let (cache, last_used_ms) = self.slow_db_pool.lock_slot();
        SlotEpochGuard {
            cache,
            epoch_counter: &self.db_cache_epoch,
            entry_epoch,
            last_used_ms: Some(last_used_ms),
            mail_cached: None,
        }
    }

    pub(crate) fn with_mail_db<T>(
        &self,
        f: impl FnOnce(&mut db::CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        if Self::in_bg_db_tick() && self.is_bg_db_detached() {
            return Err(error_envelope(
                "mail_not_ready",
                "Local mail is temporarily unavailable.",
            ));
        }
        let cancel_token = Self::current_request_cancel_token();
        let is_cancelled = || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled);
        if is_cancelled() {
            return Err(error_envelope(
                db::QUERY_INTERRUPTED_CODE,
                "Query interrupted",
            ));
        }
        let mut guard = self.lock_fast_cache();
        if is_cancelled() {
            return Err(error_envelope(
                db::QUERY_INTERRUPTED_CODE,
                "Query interrupted",
            ));
        }
        let current_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let open_file = |dir: &Path, name: &str| {
            self.with_effects(|effects| effects.open_regular_profile_file(dir, name))
        };
        guard.cache.with_mail_db_shared_at_epoch(
            &open_file,
            &self.active_spokes,
            &self.directory,
            current_epoch,
            |cached| {
                if is_cancelled() {
                    return Err(error_envelope(
                        db::QUERY_INTERRUPTED_CODE,
                        "Query interrupted",
                    ));
                }
                let _cancel_cb = cancel_token.as_ref().map(|tok| {
                    let handle = cached.conn.get_interrupt_handle();
                    tok.on_cancel(move || handle.interrupt())
                });
                let res = f(cached);
                drop(_cancel_cb);
                if is_cancelled() {
                    let _ = cached.conn.query_row("SELECT 1", [], |_| Ok(()));
                    return Err(error_envelope(
                        db::QUERY_INTERRUPTED_CODE,
                        "Query interrupted",
                    ));
                }
                res
            },
        )
    }

    pub(crate) fn with_slow_mail_db<T>(
        &self,
        f: impl FnOnce(&mut db::CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        if Self::in_bg_db_tick() && self.is_bg_db_detached() {
            return Err(error_envelope(
                "mail_not_ready",
                "Local mail is temporarily unavailable.",
            ));
        }
        let mut guard = self.lock_slow_cache();
        let current_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let open_file = |dir: &Path, name: &str| {
            self.with_effects(|effects| effects.open_regular_profile_file(dir, name))
        };
        let mut opened_mail = false;
        let res = guard.cache.with_mail_db_shared_at_epoch(
            &open_file,
            &self.active_spokes,
            &self.directory,
            current_epoch,
            |cached| {
                opened_mail = true;
                f(cached)
            },
        );
        if opened_mail {
            guard.mail_cached = Some(true);
        }
        res
    }

    pub(crate) fn begin_cancellable_query(&self, lane: QueryLane) -> u64 {
        self.query_interrupts.begin(lane)
    }

    pub(crate) fn with_cancellable_mail_db(
        &self,
        lane: QueryLane,
        gen: u64,
        on_interrupt: impl FnOnce() -> Value,
        f: impl FnOnce(&mut db::CachedDb) -> Result<Value, Value>,
    ) -> Result<Value, Value> {
        let cancel_token = Self::current_request_cancel_token();
        let is_cancelled = || {
            self.query_interrupts.is_stale(lane, gen)
                || cancel_token.as_ref().is_some_and(CancelToken::is_cancelled)
        };
        if is_cancelled() {
            return Ok(on_interrupt());
        }
        let mut guard = match lane {
            QueryLane::List => self.lock_fast_cache(),
            QueryLane::Search | QueryLane::SearchSender | QueryLane::SuggestRecipients => {
                self.lock_slow_cache()
            }
        };
        if is_cancelled() {
            return Ok(on_interrupt());
        }
        let current_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let open_file = |dir: &Path, name: &str| {
            self.with_effects(|effects| effects.open_regular_profile_file(dir, name))
        };
        let mut opened_mail = false;
        let res = guard.cache.with_mail_db_shared_at_epoch(
            &open_file,
            &self.active_spokes,
            &self.directory,
            current_epoch,
            |cached| {
                opened_mail = true;
                if is_cancelled() {
                    return Ok(on_interrupt());
                }
                let slot = self.query_interrupts.slot(lane);
                let handle = cached.conn.get_interrupt_handle();
                {
                    let mut active = match slot.active.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if is_cancelled() {
                        return Ok(on_interrupt());
                    }
                    *active = Some((gen, handle));
                }
                let _active_guard = ActiveQueryGuard { slot, gen };
                let _cancel_cb = cancel_token.as_ref().map(|tok| {
                    let cancel_handle = cached.conn.get_interrupt_handle();
                    tok.on_cancel(move || cancel_handle.interrupt())
                });
                let res = f(cached);
                drop(_cancel_cb);
                drop(_active_guard);
                if is_cancelled() {
                    // Drain any late sqlite3_interrupt flag that landed after the statement stepped
                    // so the cached connection starts clean for the next query.
                    let _ = cached.conn.query_row("SELECT 1", [], |_| Ok(()));
                    return Ok(on_interrupt());
                }
                match res {
                    Err(err) if db::is_query_interrupted_envelope(&err) => Ok(on_interrupt()),
                    other => other,
                }
            },
        );
        if opened_mail {
            guard.mail_cached = Some(true);
        }
        res
    }

    pub(crate) fn with_recipient_index<R>(
        &self,
        f: impl FnOnce(&mut recipient_index::RecipientIndex) -> R,
    ) -> R {
        let mut guard = match self.recipient_index.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    pub(crate) fn with_optional_mail_db<T>(
        &self,
        f: impl FnOnce(Option<&mut db::CachedDb>) -> T,
    ) -> T {
        if Self::in_bg_db_tick() && self.is_bg_db_detached() {
            return f(None);
        }
        let mut guard = self.lock_fast_cache();
        let current_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let open_file = |dir: &Path, name: &str| {
            self.with_effects(|effects| effects.open_regular_profile_file(dir, name))
        };
        guard.cache.with_optional_mail_db_shared_at_epoch(
            &open_file,
            &self.active_spokes,
            &self.directory,
            current_epoch,
            f,
        )
    }

    pub(crate) fn with_slow_optional_mail_db<T>(
        &self,
        f: impl FnOnce(Option<&mut db::CachedDb>) -> T,
    ) -> T {
        if Self::in_bg_db_tick() && self.is_bg_db_detached() {
            return f(None);
        }
        let mut guard = self.lock_slow_cache();
        let current_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let open_file = |dir: &Path, name: &str| {
            self.with_effects(|effects| effects.open_regular_profile_file(dir, name))
        };
        let mut opened_mail = false;
        let res = guard.cache.with_optional_mail_db_shared_at_epoch(
            &open_file,
            &self.active_spokes,
            &self.directory,
            current_epoch,
            |cached_opt| {
                opened_mail = cached_opt.is_some();
                f(cached_opt)
            },
        );
        guard.mail_cached = Some(opened_mail);
        res
    }

    pub(crate) fn with_templates_db<T>(
        &self,
        f: impl FnOnce(&mut db::CachedDb) -> Result<T, Value>,
    ) -> Result<T, Value> {
        let mut guard = self.lock_fast_cache();
        let current_epoch = self.db_cache_epoch.load(Ordering::SeqCst);
        let open_file = |dir: &Path, name: &str| {
            self.with_effects(|effects| effects.open_regular_profile_file(dir, name))
        };
        guard.cache.with_templates_db_shared_at_epoch(
            &open_file,
            &self.active_spokes,
            &self.directory,
            current_epoch,
            f,
        )
    }

    #[cfg(test)]
    pub(crate) fn has_fast_cached_mail(&self) -> bool {
        let guard = match self.fast_db_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.has_cached_mail()
    }

    #[cfg(test)]
    pub(crate) fn fast_cached_mail_data_version(&self) -> Option<i64> {
        let guard = match self.fast_db_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.cached_mail_data_version()
    }

    #[cfg(test)]
    pub(crate) fn has_slow_cached_mail(&self) -> bool {
        self.slow_db_pool.has_cached_mail()
    }

    #[cfg(test)]
    pub(crate) fn has_cached_mail(&self) -> bool {
        self.has_fast_cached_mail() || self.has_slow_cached_mail()
    }

    pub fn debug_lines(&self) -> Vec<Value> {
        let guard = match self.debug_lines.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    pub fn push_debug_line(&self, stage: &str, message: &str) {
        let redacted = redact_debug_log_text(message)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let text = redacted.trim();
        if text.is_empty() {
            return;
        }
        let source_raw = stage.trim();
        let source = if source_raw.is_empty() {
            "host"
        } else {
            source_raw
        };
        let mut lines = match self.debug_lines.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if lines.len() >= 200 {
            lines.remove(0);
        }
        lines.push(json!({
            "at": now_epoch_ms(),
            "source": source,
            "text": text,
            "stage": source_raw,
            "line": text,
        }));
    }

    pub fn counts(&self) -> usize {
        self.with_state(|state| state.live_reads)
    }

    pub(crate) fn release_cached_db_for_write(&self) {
        self.db_cache_epoch.fetch_add(1, Ordering::SeqCst);
        {
            let mut guard = match self.fast_db_cache.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.close_all();
        }
        self.slow_db_pool.try_close_idle();
    }

    pub(crate) fn release_cached_db_for_in_place_write(&self) {
        if self.live_sqlite {
            // In live_sqlite (DELETE journal) mode, an idle read-only connection
            // holds no SQLite SHARED lock and refreshes count_cache /
            // attachment_meta_cache via PRAGMA data_version on the next read.
            // Preserve fast_db_cache (page cache + prepared statements) and only
            // release idle slow-pool connections.
            self.slow_db_pool.try_close_idle();
        } else {
            self.release_cached_db_for_write();
        }
    }

    pub fn close_cached_db(&self) {
        self.bg_db_gate.detached.store(true, Ordering::SeqCst);
        self.query_interrupts.interrupt_slow_lanes();
        self.cancel_in_flight_skill_schedule();
        self.notify_idle_wake();
        self.sync_coordinator.notify_all();
        if !Self::in_bg_db_tick() {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut mu_guard = match self.bg_db_gate.mu.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            while self.bg_db_gate.active_bg_ticks.load(Ordering::SeqCst) > 0 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (next_guard, wait_res) = match self.bg_db_gate.cv.wait_timeout(mu_guard, rem) {
                    Ok(res) => res,
                    Err(p) => p.into_inner(),
                };
                mu_guard = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }
        self.db_cache_epoch.fetch_add(1, Ordering::SeqCst);
        {
            let mut guard = match self.fast_db_cache.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.close_all();
        }
        self.slow_db_pool.close_all_blocking();
        let engine = {
            let mut guard = match self.mail_db_engine.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(engine) = engine {
            let _ = engine.shutdown();
        }
    }

    pub(crate) fn mark_fts_dirty_ids(&self, ids: &[String]) {
        self.push_fts_dirty_ids(ids);
        self.fts_resync_needed.store(true, Ordering::SeqCst);
        self.fts_catch_up_clean.store(false, Ordering::SeqCst);
        self.notify_bg_sync_wake();
    }

    pub(crate) fn push_fts_dirty_ids(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut guard = match self.fts_dirty_ids.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for id in ids {
            if !id.is_empty() && !guard.contains(id) {
                guard.push(id.clone());
            }
        }
    }

    pub(crate) fn take_fts_dirty_ids(&self) -> Vec<String> {
        let mut guard = match self.fts_dirty_ids.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::take(&mut *guard)
    }

    pub(crate) fn snapshot_fts_dirty_ids(&self) -> Vec<String> {
        let guard = match self.fts_dirty_ids.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    pub(crate) fn fts_dirty_ids_empty(&self) -> bool {
        let guard = match self.fts_dirty_ids.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.is_empty()
    }

    pub(crate) fn has_pending_fts_resync(&self) -> bool {
        self.fts_resync_needed.load(Ordering::SeqCst) || !self.fts_dirty_ids_empty()
    }

    pub fn run_fts_catch_up_slice(&self) -> Result<fts_sync::CatchUpReport, Value> {
        if self.admit_unless_quiescent().is_err() {
            return Ok(fts_sync::CatchUpReport::default());
        }
        if self.has_foreground_mail_activity() {
            self.fts_resync_needed.store(true, Ordering::SeqCst);
            self.fts_catch_up_clean.store(false, Ordering::SeqCst);
            return Ok(fts_sync::CatchUpReport {
                indexed: 0,
                pruned: 0,
                remaining: true,
            });
        }
        let Ok(_gate) = self.fts_sync_gate.try_lock() else {
            self.fts_resync_needed.store(true, Ordering::SeqCst);
            self.fts_catch_up_clean.store(false, Ordering::SeqCst);
            return Ok(fts_sync::CatchUpReport {
                indexed: 0,
                pruned: 0,
                remaining: true,
            });
        };
        let _active_guard = async_ipc::ActiveSpokeGuard::enter(&self.active_spokes);
        self.fts_resync_needed.store(false, Ordering::SeqCst);
        let first_dirty = self.take_fts_dirty_ids();
        let (mut report, first_opened) = match fts_sync::catch_up_slice_on_core(
            self,
            fts_sync::CATCH_UP_BATCH_LIMIT,
            fts_sync::CATCH_UP_SLICE_BUDGET,
            &first_dirty,
        ) {
            Ok(res) => res,
            Err(err) => {
                self.push_fts_dirty_ids(&first_dirty);
                self.fts_resync_needed.store(true, Ordering::SeqCst);
                self.fts_catch_up_clean.store(false, Ordering::SeqCst);
                return Err(err);
            }
        };
        if !first_opened && !first_dirty.is_empty() {
            self.push_fts_dirty_ids(&first_dirty);
        }
        let mut has_more = report.remaining || !self.fts_dirty_ids_empty();
        report.remaining = has_more;
        self.fts_catch_up_clean.store(!has_more, Ordering::SeqCst);
        if first_opened {
            while self.fts_resync_needed.swap(false, Ordering::SeqCst)
                || !self.fts_dirty_ids_empty()
            {
                if self.has_foreground_mail_activity() {
                    self.fts_resync_needed.store(true, Ordering::SeqCst);
                    self.fts_catch_up_clean.store(false, Ordering::SeqCst);
                    report.remaining = true;
                    break;
                }
                let extra_dirty = self.take_fts_dirty_ids();
                let (extra, extra_opened) = match fts_sync::catch_up_slice_on_core(
                    self,
                    fts_sync::CATCH_UP_BATCH_LIMIT,
                    fts_sync::CATCH_UP_SLICE_BUDGET,
                    &extra_dirty,
                ) {
                    Ok(res) => res,
                    Err(err) => {
                        self.push_fts_dirty_ids(&extra_dirty);
                        self.fts_resync_needed.store(true, Ordering::SeqCst);
                        self.fts_catch_up_clean.store(false, Ordering::SeqCst);
                        return Err(err);
                    }
                };
                if !extra_opened {
                    if !extra_dirty.is_empty() {
                        self.push_fts_dirty_ids(&extra_dirty);
                    }
                    report.remaining = true;
                    self.fts_catch_up_clean.store(false, Ordering::SeqCst);
                    break;
                }
                report.indexed += extra.indexed;
                report.pruned += extra.pruned;
                has_more = extra.remaining || !self.fts_dirty_ids_empty();
                report.remaining = has_more;
                self.fts_catch_up_clean.store(!has_more, Ordering::SeqCst);
            }
        }
        if report.remaining {
            self.fts_resync_needed.store(true, Ordering::SeqCst);
        }
        Ok(report)
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn smoke_clipboard_text(&self) -> Option<String> {
        self.with_effects(|effects| effects.smoke_clipboard_text().map(str::to_owned))
    }

    pub fn smoke_external_urls(&self) -> Vec<String> {
        self.with_effects(|effects| effects.smoke_external_urls().to_vec())
    }

    pub fn secrets_service(&self) -> String {
        self.with_effects(|effects| effects.secrets_service().to_owned())
    }

    pub fn last_link_notice(&self) -> Option<String> {
        self.with_state(|state| state.last_link_notice.clone())
    }

    pub fn updater_startup_ready(&self) -> bool {
        self.with_state(|state| state.updater.startup_ready())
    }

    pub fn seed_smoke_update_ready(&self, version: &str) {
        self.with_state(|state| state.updater.seed_smoke_update_ready(version));
    }

    pub fn sandbox_status(&self) -> Value {
        let secrets = self.with_effects(|effects| effects.secrets_status());
        let updater = self.with_state(|state| state.updater.snapshot());
        json!({
            "secrets": secrets,
            "updater": updater,
        })
    }

    pub fn close_reader(&self) {
        self.with_state(|state| {
            state.reader_seed = None;
            state.receipts.cancel();
        });
        ai_summary_translate::cancel_reader_tasks(self);
        self.invalidate_reader_opens();
        self.with_effects(|effects| effects.on_reader_close());
    }

    pub fn place_window(
        &self,
        kind: WindowKind,
        width: f64,
        height: f64,
        displays: &Value,
    ) -> Value {
        let saved = match kind {
            WindowKind::Main => {
                let raw = self
                    .read_optional_text(SHELL_STATE_FILE, MAX_STATE_BYTES)
                    .ok()
                    .flatten();
                json!(windows::read_shell(raw.as_deref()))
            }
            WindowKind::Reader => {
                let raw = self
                    .read_optional_text(READER_STATE_FILE, MAX_STATE_BYTES)
                    .ok()
                    .flatten();
                json!(windows::read_reader(raw.as_deref()))
            }
            WindowKind::Other => Value::Null,
        };
        json!({ "value": place(&saved, displays, Some(Size { width, height })) })
    }

    pub fn save_window_state(&self, kind: WindowKind, patch: &Value) -> Value {
        let _guard = lock_mutex(&self.window_state_lock);
        let result = match kind {
            WindowKind::Main => {
                let raw = self
                    .read_optional_text(SHELL_STATE_FILE, MAX_STATE_BYTES)
                    .ok()
                    .flatten();
                let next = windows::update_shell(windows::read_shell(raw.as_deref()), patch);
                self.write_json_atomic(SHELL_STATE_FILE, &json!(next))
                    .map(|()| json!(next))
            }
            WindowKind::Reader => {
                let raw = self
                    .read_optional_text(READER_STATE_FILE, MAX_STATE_BYTES)
                    .ok()
                    .flatten();
                let next = windows::update_reader(windows::read_reader(raw.as_deref()), patch);
                self.write_json_atomic(READER_STATE_FILE, &json!(next))
                    .map(|()| json!(next))
            }
            WindowKind::Other => Ok(Value::Null),
        };
        match result {
            Ok(value) => json!({ "value": value }),
            Err(err) => json!({ "error": err.to_string() }),
        }
    }

    pub fn prepare_receipt_pdf(
        &self,
        account_id: &str,
        email_id: &str,
        presentation: &str,
    ) -> Value {
        self.with_state(|state| state.live_reads += 1);
        let result = if account_id == local_archive_read::LOCAL_ACCOUNT_ID {
            self.with_effects(|effects| {
                local_archive_read::read_local_receipt_email(effects, &self.directory, email_id)
            })
            .and_then(|row| {
                let has_plain = row
                    .text_body
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let effective = if presentation == "html"
                    && row.html_body.as_deref().is_none_or(|s| s.trim().is_empty())
                    && has_plain
                {
                    "plain"
                } else {
                    presentation
                };
                match document::receipt_html(&row, effective, html::tokenize_simple_html) {
                    Ok(rendered) => Ok(rendered),
                    Err(document::ReceiptError::NoText) if effective == "html" && has_plain => {
                        document::receipt_html(&row, "plain", html::tokenize_simple_html)
                            .map_err(|err| error_envelope("receipt-pdf", &err.to_string()))
                    }
                    Err(err) => Err(error_envelope("receipt-pdf", &err.to_string())),
                }
            })
        } else {
            self.with_mail_db(|cached| {
                let row = db::read_receipt_email(&cached.conn, account_id, email_id)?;
                document::receipt_html(&row, presentation, html::tokenize_simple_html)
                    .map_err(|err| error_envelope("receipt-pdf", &err.to_string()))
            })
        };
        match result {
            Ok(html) => json!({ "value": { "html": html } }),
            Err(envelope) => json!({ "value": envelope }),
        }
    }

    pub fn start_receipt_preview(&self, byte_len: usize) -> Value {
        self.with_state(|state| match state.receipts.start(byte_len) {
            Ok(id) => json!({ "value": { "id": id, "window": preview::WINDOW_OPTIONS } }),
            Err(message) => json!({ "error": message }),
        })
    }

    pub fn cancel_receipt_preview(&self) {
        self.with_state(|state| state.receipts.cancel());
    }

    pub fn reply_receipt_pdf(&self, channel: &str) -> Value {
        self.with_state(|state| state.receipts.reply(channel))
    }

    pub fn reply(&self, window: Window, body: &Value) -> Value {
        let key = match window {
            Window::Main => WindowKey::Main,
            Window::Reader => WindowKey::Reader(1),
            Window::Compose => WindowKey::Compose(1),
            Window::Translate => WindowKey::Translate(1),
            Window::AiSetup => WindowKey::AiSetup,
            Window::ReceiptPdf => WindowKey::ReceiptPdf(1),
        };
        self.reply_for_key(key, body)
    }

    pub fn reply_for_key(&self, key: WindowKey, body: &Value) -> Value {
        self.reply_for_key_with_shell_save_auth(key, body, false)
    }

    pub fn reply_for_key_with_shell_save_auth(
        &self,
        key: WindowKey,
        body: &Value,
        shell_save_authorized: bool,
    ) -> Value {
        let req_channel = body.get("channel").and_then(Value::as_str);
        if !matches!(
            req_channel,
            Some(
                "host:updateInstall"
                    | "host:updatePrepared"
                    | "mail:removeAccount"
                    | "mail:mboxDiscard"
            )
        ) {
            self.reattach_bg_db_if_needed();
        }
        let reply =
            handlers::reply_with_key_with_shell_save_auth(self, key, body, shell_save_authorized);
        if key.window() == Window::Main
            && body.get("channel").and_then(Value::as_str) == Some("mail:removeAccount")
            && reply["value"]["success"] == true
        {
            let removed_id = body["payload"]["accountId"]
                .as_str()
                .or_else(|| reply["value"]["data"]["account"]["id"].as_str())
                .or_else(|| reply["value"]["data"]["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(account_id) = removed_id {
                self.cancel_account(account_id);
                ai_summary_translate::invalidate_account_ai_tasks(self, account_id);
            }
        }
        reply
    }

    pub fn wrap_result(&self, result: Result<Value, Value>) -> Value {
        self.with_state(|state| state.live_reads += 1);
        match result {
            Ok(data) => json!({ "value": { "success": true, "data": data } }),
            Err(envelope) => json!({ "value": envelope }),
        }
    }

    pub fn resolve_local_link(
        &self,
        link: &str,
    ) -> Result<local_link::Target, local_link::LinkError> {
        self.with_state(|state| state.live_reads += 1);
        let directory = &self.directory;
        let mut resolved = None;
        let open_res = self.with_mail_db(|cached| {
            resolved = Some(resolve_local_link_for_dir(directory, &cached.conn, link));
            Ok(())
        });
        if open_res.is_err() {
            return Err(local_link::LinkError::ProofMismatch);
        }
        resolved.unwrap_or(Err(local_link::LinkError::ProofMismatch))
    }

    pub fn resolve_local_link_with_db(
        &self,
        db: &Connection,
        link: &str,
    ) -> Result<local_link::Target, local_link::LinkError> {
        resolve_local_link_for_dir(&self.directory, db, link)
    }

    pub fn open_local_message_link(&self, link: Option<&str>) -> Result<Value, &'static str> {
        if self.admit_unless_quiescent().is_err() {
            self.with_state(|state| {
                state.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned())
            });
            return Err(LOCAL_LINK_UNAVAILABLE);
        }
        let Some(url) = link.filter(|s| s.starts_with(local_link::PREFIX)) else {
            self.with_state(|state| {
                state.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned())
            });
            return Err(LOCAL_LINK_UNAVAILABLE);
        };
        self.with_state(|state| state.live_reads += 1);
        let directory = &self.directory;
        let mut resolved_target: Option<local_link::Target> = None;
        let ok = self
            .with_mail_db(|cached| {
                let target = resolve_local_link_for_dir(directory, &cached.conn, url)
                    .map_err(|_| Value::Null)?;
                let exists: bool = cached
                    .conn
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2)",
                    )
                    .map_err(|_| Value::Null)?
                    .query_row(
                        rusqlite::params![target.account_id, target.message_id],
                        |row| row.get(0),
                    )
                    .unwrap_or(false);
                if !exists {
                    return Err(Value::Null);
                }
                resolved_target = Some(target);
                Ok(())
            })
            .is_ok();
        let Some(target) = resolved_target.filter(|_| ok) else {
            self.with_state(|state| {
                state.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned())
            });
            return Err(LOCAL_LINK_UNAVAILABLE);
        };
        let seed = json!({
            "accountId": target.account_id,
            "messageId": target.message_id,
            "keepUnread": true,
        });
        let mut replaced_existing = false;
        self.with_state(|state| {
            if state.reader_seed.is_some() {
                replaced_existing = true;
                state.receipts.cancel();
            }
            state.reader_seed = Some(seed.clone());
            state.last_link_notice = None;
        });
        if replaced_existing {
            ai_summary_translate::cancel_reader_tasks(self);
            self.invalidate_reader_opens();
        }
        self.with_effects(|effects| effects.on_reader_open(&seed));
        Ok(seed)
    }

    fn probe_settings_file_stamp(&self) -> Option<SettingsFileStamp> {
        let dir_meta = fs::symlink_metadata(&self.directory).ok()?;
        if !dir_meta.is_dir() || updater::is_reparse_or_symlink_meta(&dir_meta) {
            return None;
        }
        let path = self.directory.join(SETTINGS_FILE);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.file_type().is_file()
                    || updater::is_reparse_or_symlink_meta(&meta)
                    || meta.len() > MAX_SETTINGS_BYTES
                {
                    return None;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Some(SettingsFileStamp::Missing);
            }
            Err(_) => return None,
        }
        let identity = morrow_fs_guard::stat_regular_nofollow(&path).ok()?;
        if identity.size > MAX_SETTINGS_BYTES {
            return None;
        }
        Some(SettingsFileStamp::Regular(identity))
    }

    pub fn read_settings_store(&self) -> io::Result<Value> {
        let mut cache = lock_mutex(&self.settings_lock);
        self.read_settings_store_unlocked(&mut cache)
    }

    fn read_settings_store_unlocked(
        &self,
        cache: &mut Option<SettingsCacheEntry>,
    ) -> io::Result<Value> {
        let stamp = self.probe_settings_file_stamp();
        if let (Some(current), Some(entry)) = (stamp.as_ref(), cache.as_ref()) {
            if &entry.stamp == current {
                return Ok(entry.value.clone());
            }
        }
        *cache = None;
        let contents = self.read_optional_text(SETTINGS_FILE, MAX_SETTINGS_BYTES)?;
        let value = settings::recover(contents.as_deref());
        let after_stamp = self.probe_settings_file_stamp();
        if let (Some(before), Some(after)) = (stamp, after_stamp) {
            if before == after {
                *cache = Some(SettingsCacheEntry {
                    stamp: after,
                    value: value.clone(),
                });
            }
        }
        Ok(value)
    }

    pub(crate) fn update_settings_store<F, T, ErrT>(
        &self,
        mutate: F,
    ) -> Result<T, StoreUpdateError<ErrT>>
    where
        F: FnOnce(&mut Value) -> Result<(Value, T), ErrT>,
    {
        let mut cache = lock_mutex(&self.settings_lock);
        let mut store = self
            .read_settings_store_unlocked(&mut cache)
            .map_err(StoreUpdateError::Io)?;
        let (normalized, output) = mutate(&mut store).map_err(StoreUpdateError::Rejected)?;
        *cache = None;
        self.write_json_atomic(SETTINGS_FILE, &normalized)
            .map_err(StoreUpdateError::Io)?;
        Ok(output)
    }

    pub fn read_checklists_store(
        &self,
    ) -> io::Result<HashMap<String, Vec<private_checklist::ChecklistItem>>> {
        let _guard = lock_mutex(&self.checklists_lock);
        self.read_checklists_store_unlocked()
    }

    fn read_checklists_store_unlocked(
        &self,
    ) -> io::Result<HashMap<String, Vec<private_checklist::ChecklistItem>>> {
        let Some(contents) = self.read_optional_text(CHECKLISTS_FILE, MAX_CHECKLISTS_BYTES)?
        else {
            return Ok(HashMap::new());
        };
        serde_json::from_str(&contents)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    pub(crate) fn update_checklists_store<F, T, ErrT>(
        &self,
        mutate: F,
    ) -> Result<T, StoreUpdateError<ErrT>>
    where
        F: FnOnce(
            &mut HashMap<String, Vec<private_checklist::ChecklistItem>>,
        ) -> Result<(bool, T), ErrT>,
    {
        let _guard = lock_mutex(&self.checklists_lock);
        let mut all = self
            .read_checklists_store_unlocked()
            .map_err(StoreUpdateError::Io)?;
        let (changed, output) = mutate(&mut all).map_err(StoreUpdateError::Rejected)?;
        if changed {
            self.write_json_atomic(CHECKLISTS_FILE, &json!(all))
                .map_err(StoreUpdateError::Io)?;
        }
        Ok(output)
    }

    pub fn read_optional_text(&self, filename: &str, max_bytes: u64) -> io::Result<Option<String>> {
        let file = match self
            .with_effects(|effects| effects.open_regular_profile_file(&self.directory, filename))
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut bytes = Vec::new();
        file.take(max_bytes + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{filename} exceeds {max_bytes} bytes"),
            ));
        }
        String::from_utf8(bytes).map(Some).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{filename} is not UTF-8"),
            )
        })
    }

    pub fn write_json_atomic(&self, filename: &str, value: &Value) -> io::Result<()> {
        if !is_allowed_writable_file(filename) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Disallowed file",
            ));
        }
        let dir = self.with_effects(|effects| effects.validate_profile_dir(&self.directory))?;
        let bytes = serde_json::to_vec_pretty(value)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        morrow_fs_guard::write_file_atomic_nofollow(&dir, filename, &bytes)
            .map(|_| ())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.message))
    }
}

pub(crate) enum StoreUpdateError<E> {
    Io(io::Error),
    Rejected(E),
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(crate) fn resolve_local_link_for_dir(
    directory: &Path,
    db: &Connection,
    link: &str,
) -> Result<local_link::Target, local_link::LinkError> {
    local_link::resolve_link(directory, link, |acct, msg, metadata| {
        if metadata {
            return None;
        }
        db::derive_db_local_link_proof(db, acct, msg, None)
    })
}

pub(crate) fn redact_debug_credentials(text: &str) -> String {
    static AUTH_BEARER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\bbearer[ \t]+\S+").unwrap());
    static AUTH_BASIC_HEADER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(\bauthorization[ \t]*:[ \t]*basic)[ \t]+\S+").unwrap());
    static AUTH_BASIC_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\bbasic[ \t]+(?:[A-Za-z0-9+/]{6,}={0,2})").unwrap());
    static AUTH_DIGEST_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(\bauthorization[ \t]*:[ \t]*digest)[ \t]+[^\r\n]+").unwrap()
    });
    static AUTH_DIGEST_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\bdigest[ \t]+(?:username|realm|nonce|uri|response|qop|nc|cnonce|opaque|algorithm)[ \t]*=[^\r\n]*",
        )
        .unwrap()
    });
    static URL_USERINFO_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)[^\s/?#]+@").unwrap());
    static JWT_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\beyJ[A-Za-z0-9_-]{4,}\.(?:eyJ[A-Za-z0-9_-]{4,}(?:\.[A-Za-z0-9_-]*)?|[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]*)",
        )
        .unwrap()
    });
    static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\b(?:sk-[A-Za-z0-9._-]{4,}|mmb_v1_[A-Za-z0-9._=-]+|mmb_[A-Za-z0-9._=-]+|ya29\.[A-Za-z0-9._-]+|gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+|AIza[0-9A-Za-z_-]{10,}|xox[baprs]-[A-Za-z0-9-]+)",
        )
        .unwrap()
    });
    let pass1 = AUTH_BEARER_RE.replace_all(text, "Bearer [redacted]");
    let pass2 = AUTH_BASIC_HEADER_RE.replace_all(&pass1, "${1} [redacted]");
    let pass3 = AUTH_BASIC_RE.replace_all(&pass2, "Basic [redacted]");
    let pass4 = AUTH_DIGEST_HEADER_RE.replace_all(&pass3, "${1} [redacted]");
    let pass5 = AUTH_DIGEST_RE.replace_all(&pass4, "Digest [redacted]");
    let pass6 = URL_USERINFO_RE.replace_all(&pass5, "${1}[redacted]@");
    let pass7 = JWT_RE.replace_all(&pass6, "[redacted]");
    TOKEN_RE.replace_all(&pass7, "[redacted]").into_owned()
}

pub(crate) fn redact_debug_log_text(text: &str) -> String {
    let cleaned = redact_debug_credentials(text);
    let push_token = |out: &mut String, tok: &str| {
        if tok.starts_with("sk-") || tok.starts_with("mmb_") || tok.len() > 36 {
            out.push_str("[redacted]");
        } else {
            out.push_str(tok);
        }
    };
    let mut out = String::with_capacity(cleaned.len());
    let mut idx = 0usize;
    for (i, ch) in cleaned.char_indices() {
        if ch.is_whitespace() {
            if idx < i {
                push_token(&mut out, &cleaned[idx..i]);
            }
            out.push(ch);
            idx = i + ch.len_utf8();
        }
    }
    if idx < cleaned.len() {
        push_token(&mut out, &cleaned[idx..]);
    }
    out
}

pub fn error_envelope(code: &str, message: &str) -> Value {
    json!(domain::error_envelope(code, message))
}

pub fn is_allowed_writable_file(filename: &str) -> bool {
    matches!(
        filename,
        SETTINGS_FILE | SHELL_STATE_FILE | READER_STATE_FILE | CHECKLISTS_FILE
    )
}

pub fn is_allowed_readable_file(filename: &str) -> bool {
    matches!(
        filename,
        SETTINGS_FILE
            | SHELL_STATE_FILE
            | READER_STATE_FILE
            | CHECKLISTS_FILE
            | MAIL_DB
            | "mail.sqlite-journal"
            | "mail.sqlite-wal"
            | "mail.sqlite-shm"
            | "mail.sqlite.journal"
            | "mail.sqlite.journal.pending"
            | "mail.sqlite.live"
            | "mail.sqlite.tmp"
            | LOCAL_FOLDERS_DB
            | "local-folders.sqlite-journal"
            | "local-folders.sqlite-wal"
            | "local-folders.sqlite-shm"
            | "local-folders.sqlite.journal"
            | "local-folders.sqlite.journal.pending"
            | "local-folders.sqlite.live"
            | "local-folders.sqlite.tmp"
            | TEMPLATES_DB
            | "templates.sqlite-journal"
            | "templates.sqlite-wal"
            | "templates.sqlite-shm"
            | "templates.sqlite.journal"
            | "templates.sqlite.journal.pending"
            | "templates.sqlite.live"
            | "templates.sqlite.tmp"
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod settings_cache_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct CountingEffects {
        secrets: MemorySandboxSecrets,
        settings_opens: Arc<AtomicUsize>,
    }

    impl CountingEffects {
        fn new(settings_opens: Arc<AtomicUsize>) -> Self {
            Self {
                secrets: MemorySandboxSecrets::default(),
                settings_opens,
            }
        }
    }

    impl PlatformEffects for CountingEffects {
        fn platform_tag(&self) -> &'static str {
            "macos-test"
        }
        fn update_nonce_prefix(&self) -> &'static str {
            "test"
        }
        fn manual_update_message(&self) -> &'static str {
            "manual"
        }
        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Ok(ClipboardOutput::InMemory)
        }
        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }
        fn open_external_url(&mut self, _url: &str) -> Result<ExternalUrlOutput, String> {
            Ok(ExternalUrlOutput::Recorded)
        }
        fn smoke_external_urls(&self) -> &[String] {
            &[]
        }
        fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
            Ok(directory.to_path_buf())
        }
        fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
            if filename == SETTINGS_FILE {
                self.settings_opens.fetch_add(1, Ordering::SeqCst);
            }
            if !is_allowed_readable_file(filename) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid profile file",
                ));
            }
            let path = directory.join(filename);
            let meta = fs::symlink_metadata(&path)?;
            if !meta.file_type().is_file() || updater::is_reparse_or_symlink_meta(&meta) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Profile file must be a regular file",
                ));
            }
            morrow_attachment_store::fs_nofollow::stat_regular_nofollow(&path)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.message))?;
            OpenOptions::new().read(true).open(path)
        }
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            self.secrets.get_raw(account)
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets.set_raw(account, secret_json)
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            self.secrets.delete_raw(account)
        }
        fn secrets_service(&self) -> &str {
            self.secrets.service()
        }
        fn secrets_status(&self) -> Value {
            json!({ "mode": "memory" })
        }
    }

    #[test]
    fn settings_cache_avoids_repeated_disk_reads_and_refreshes_on_write_and_external_edits() {
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let core = LiveCore::new(dir.path().to_path_buf(), CountingEffects::new(Arc::clone(&opens)))
            .unwrap();

        // Missing file: first read hits disk (NotFound -> defaults), repeated reads hit memory cache.
        let first = core.read_settings_store().unwrap();
        assert_eq!(first["theme"], json!("light"));
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        for _ in 0..10 {
            let cached = core.read_settings_store().unwrap();
            assert_eq!(cached["theme"], json!("light"));
        }
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // Internal update_settings_store leaves cache invalidated so the next read double-verifies and refills.
        assert!(core
            .update_settings_store(|store| {
                store["theme"] = json!("dark");
                let normalized = settings::recover(Some(&store.to_string()));
                Ok::<_, &'static str>((normalized, ()))
            })
            .is_ok());
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        let after_write = core.read_settings_store().unwrap();
        assert_eq!(after_write["theme"], json!("dark"));
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        let after_write_cached = core.read_settings_store().unwrap();
        assert_eq!(after_write_cached["theme"], json!("dark"));
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        // External file replacement (even via atomic rename or overwrite) invalidates cache immediately.
        let settings_path = dir.path().join(SETTINGS_FILE);
        let tmp_path = dir.path().join("settings.external.tmp");
        fs::write(&tmp_path, r##"{"theme":"light","accent":"#2563EB"}"##).unwrap();
        fs::rename(&tmp_path, &settings_path).unwrap();

        let after_external = core.read_settings_store().unwrap();
        assert_eq!(after_external["theme"], json!("light"));
        assert_eq!(after_external["accent"], json!("#2563EB"));
        assert_eq!(opens.load(Ordering::SeqCst), 3);

        // Subsequent reads after external edit hit cache again.
        let after_external_cached = core.read_settings_store().unwrap();
        assert_eq!(after_external_cached["accent"], json!("#2563EB"));
        assert_eq!(opens.load(Ordering::SeqCst), 3);

        // Adding a hardlink must bypass cache (nlink != 1) and fail through open_regular_profile_file.
        let hardlink_path = dir.path().join("settings.hardlink.json");
        fs::hard_link(&settings_path, &hardlink_path).unwrap();
        let hardlink_err = core.read_settings_store().unwrap_err();
        assert_eq!(hardlink_err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(opens.load(Ordering::SeqCst), 4);
        fs::remove_file(&hardlink_path).unwrap();

        // Removing the extra hardlink restores clean single-link caching.
        let after_unlink = core.read_settings_store().unwrap();
        assert_eq!(after_unlink["accent"], json!("#2563EB"));
        assert_eq!(opens.load(Ordering::SeqCst), 5);
        let after_unlink_cached = core.read_settings_store().unwrap();
        assert_eq!(after_unlink_cached["accent"], json!("#2563EB"));
        assert_eq!(opens.load(Ordering::SeqCst), 5);

        // External deletion reverts cleanly to defaults and refreshes cache.
        fs::remove_file(&settings_path).unwrap();
        let after_delete = core.read_settings_store().unwrap();
        assert_eq!(after_delete["theme"], json!("light"));
        assert_eq!(after_delete["accent"], json!("#193C34"));
        assert_eq!(opens.load(Ordering::SeqCst), 6);

        // Replacing settings.json with a symlink must bypass cache and fail through open_regular_profile_file.
        #[cfg(unix)]
        {
            let target = dir.path().join("outside.json");
            fs::write(&target, r#"{"theme":"dark"}"#).unwrap();
            std::os::unix::fs::symlink(&target, &settings_path).unwrap();
            let err = core.read_settings_store().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(opens.load(Ordering::SeqCst), 7);
        }
    }

    #[test]
    fn rt1_foreground_activity_gate_yields_fts_catch_up_slice() {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingEffects::new(Arc::new(AtomicUsize::new(0)));
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        {
            let conn = rusqlite::Connection::open(dir.path().join(MAIL_DB)).unwrap();
            conn.execute(
                "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-fg', 'fg@example.invalid', 'FG', 'custom')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
                 VALUES ('m-fg-yield', 'acct-fg', 'INBOX', 'Yield Check', 's@example.invalid', '2026-12-23T00:00:00Z', 1798000000000, 'foreground yield token')",
                [],
            )
            .unwrap();
        }

        let raw_core =
            LiveCore::new_with_options(dir.path().to_owned(), effects, false, true).unwrap();
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);
        let fg_guard = core.enter_foreground_mail_activity();
        let yielded = core.run_fts_catch_up_slice().unwrap();
        assert_eq!(yielded.indexed, 0);
        assert_eq!(yielded.pruned, 0);
        assert!(yielded.remaining);
        assert!(core.has_pending_fts_resync());

        drop(fg_guard);
        let mut resumed_indexed = 0usize;
        let mut resumed_remaining = true;
        for _ in 0..32 {
            let report = core.run_fts_catch_up_slice().unwrap();
            resumed_indexed += report.indexed;
            resumed_remaining = report.remaining;
            if !resumed_remaining {
                break;
            }
        }
        assert_eq!(resumed_indexed, 1);
        assert!(!resumed_remaining);
        assert!(!core.has_pending_fts_resync());
    }

    #[test]
    fn w3_slow_db_pool_reclaims_idle_slots_after_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingEffects::new(Arc::new(AtomicUsize::new(0)));
        mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
        let raw_core =
            LiveCore::new_with_options(dir.path().to_owned(), effects, false, true).unwrap();
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);
        core.slow_db_pool.try_close_idle();

        core.with_mail_db(|cached| {
            let _: i64 = cached
                .conn
                .query_row("SELECT 1", [], |r| r.get(0))
                .unwrap();
            Ok(())
        })
        .unwrap();
        core.with_slow_mail_db(|cached| {
            let _: i64 = cached
                .conn
                .query_row("SELECT 1", [], |r| r.get(0))
                .unwrap();
            Ok(())
        })
        .unwrap();

        assert!(core.has_cached_mail(), "fast_db_cache should be warm");
        assert!(
            core.slow_db_pool.has_cached_mail(),
            "slow_db_pool should be warm after slow read"
        );
        let reclaim_at = core
            .slow_db_pool
            .next_idle_reclaim_at(SLOW_DB_POOL_IDLE_TTL_MS)
            .expect("warm slow slot should schedule idle reclaim");

        // Before 60s TTL expires, idle slots must remain open.
        assert_eq!(
            core.slow_db_pool
                .try_close_idle_older_than_at(reclaim_at.saturating_sub(1), SLOW_DB_POOL_IDLE_TTL_MS),
            0
        );
        assert!(core.slow_db_pool.has_cached_mail());

        // At/after 60s TTL, idle slow slots are reclaimed while fast_db_cache stays warm.
        assert_eq!(
            core.slow_db_pool
                .try_close_idle_older_than_at(reclaim_at, SLOW_DB_POOL_IDLE_TTL_MS),
            1
        );
        assert!(
            !core.slow_db_pool.has_cached_mail(),
            "idle slow_db_pool slots should be closed after TTL"
        );
        assert_eq!(
            core.slow_db_pool
                .next_idle_reclaim_at(SLOW_DB_POOL_IDLE_TTL_MS),
            None
        );
        assert!(
            core.has_cached_mail(),
            "reclaiming idle slow_db_pool slots must keep fast_db_cache warm"
        );
    }

    #[test]
    fn w3_slow_db_pool_empty_slot_drop_does_not_schedule_reclaim() {
        let dir = tempfile::tempdir().unwrap();
        let effects = CountingEffects::new(Arc::new(AtomicUsize::new(0)));
        let raw_core =
            LiveCore::new_with_options(dir.path().to_owned(), effects, false, false).unwrap();
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);

        let had_db = core.with_slow_optional_mail_db(|cached_opt| cached_opt.is_some());
        assert!(!had_db);
        assert!(!core.slow_db_pool.has_cached_mail());
        assert_eq!(
            core.slow_db_pool
                .next_idle_reclaim_at(SLOW_DB_POOL_IDLE_TTL_MS),
            None,
            "dropping an empty slow slot must not stamp last_used_ms or schedule reclaim"
        );
    }
}
