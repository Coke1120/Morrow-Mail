pub mod db;
pub mod handlers;
pub mod html;
pub mod updater;

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

use morrow_ipc_dispatcher::{
    domain,
    session::{IpcSession, WindowKey},
    Window,
};
use morrow_receipt_pdf::{document, local_link, preview};
use morrow_secrets_store::{
    MemoryStore, SecretKey, SecretStore, StoreError, StoreErrorKind, VaultRecord, MEMORY_SERVICE,
};
use morrow_updater_policy::quiescence;
use rusqlite::Connection;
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
pub const TEMPLATES_DB: &str = "templates.sqlite";
pub const SETTINGS_FILE: &str = "settings.json";
pub const SHELL_STATE_FILE: &str = "window-state.json";
pub const READER_STATE_FILE: &str = "reader-window-state.json";
pub const CHECKLISTS_FILE: &str = "private-checklists.json";
pub const MAX_SETTINGS_BYTES: u64 = 64 * 1024;
pub const MAX_STATE_BYTES: u64 = 16 * 1024;
pub const MAX_CHECKLISTS_BYTES: u64 = 128 * 1024;
pub const LOCAL_LINK_UNAVAILABLE: &str = "That local message link is unavailable.";

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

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

pub enum ClipboardOutput {
    InMemory,
    NativePasteboard(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalUrlOutput {
    Recorded,
    Launched,
}

pub trait PlatformEffects {
    fn platform_tag(&self) -> &'static str;
    fn update_nonce_prefix(&self) -> &'static str;
    fn manual_update_message(&self) -> &'static str;
    fn write_clipboard(&mut self, text: &str) -> Result<ClipboardOutput, String>;
    fn smoke_clipboard_text(&self) -> Option<&str>;
    fn open_external_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String>;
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

pub struct SummaryPlan {
    pub req_id: String,
    pub from_reader: bool,
    pub account_id: String,
    pub email_id: String,
    pub body_epoch: i64,
    pub full_available: bool,
    pub full_reason: String,
    pub needs_review: bool,
}

pub struct LiveCore<E: PlatformEffects> {
    pub directory: PathBuf,
    pub effects: E,
    pub session: IpcSession,
    pub reader_seed: Option<Value>,
    pub receipts: ReceiptState,
    pub active_drafts: HashSet<String>,
    pub active_translations: HashMap<(bool, String), usize>,
    pub summary_plans: HashMap<String, SummaryPlan>,
    pub next_plan_id: u64,
    pub next_checklist_seq: u64,
    pub live_reads: usize,
    pub updater: LiveUpdater,
    pub debug_lines: Vec<Value>,
    pub last_link_notice: Option<String>,
    pub(crate) db_cache: db::DbCache,
}

impl<E: PlatformEffects> LiveCore<E> {
    pub fn new(directory: PathBuf, effects: E) -> io::Result<Self> {
        let directory = effects.validate_profile_dir(&directory)?;
        let scan = effects.startup_recovery(&directory);
        let diag_override = effects.startup_diagnostic_override(&scan);
        let updater = LiveUpdater::new(
            effects.platform_tag(),
            effects.update_nonce_prefix(),
            effects.manual_update_message(),
            scan,
            diag_override,
        );
        let mut session = IpcSession::default();
        session.open_window(WindowKey::Main);
        Ok(Self {
            directory,
            effects,
            session,
            reader_seed: None,
            receipts: ReceiptState::default(),
            active_drafts: HashSet::new(),
            active_translations: HashMap::new(),
            summary_plans: HashMap::new(),
            next_plan_id: 0,
            next_checklist_seq: 0,
            live_reads: 0,
            updater,
            debug_lines: Vec::new(),
            last_link_notice: None,
            db_cache: db::DbCache::default(),
        })
    }

    pub fn push_debug_line(&mut self, stage: &str, message: &str) {
        let redacted = message
            .split_whitespace()
            .map(|tok| {
                if tok.starts_with("sk-") || tok.starts_with("mmb_") || tok.len() > 36 {
                    "[redacted]"
                } else {
                    tok
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        if self.debug_lines.len() >= 200 {
            self.debug_lines.remove(0);
        }
        self.debug_lines.push(json!({
            "at": now_epoch_ms(),
            "stage": stage,
            "line": redacted,
        }));
    }

    pub fn counts(&self) -> usize {
        self.live_reads
    }

    pub fn close_cached_db(&mut self) {
        self.db_cache.close_all();
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn smoke_clipboard_text(&self) -> Option<&str> {
        self.effects.smoke_clipboard_text()
    }

    pub fn smoke_external_urls(&self) -> &[String] {
        self.effects.smoke_external_urls()
    }

    pub fn secrets_service(&self) -> &str {
        self.effects.secrets_service()
    }

    pub fn last_link_notice(&self) -> Option<&str> {
        self.last_link_notice.as_deref()
    }

    pub fn updater_startup_ready(&self) -> bool {
        self.updater.startup_ready()
    }

    pub fn seed_smoke_update_ready(&mut self, version: &str) {
        self.updater.seed_smoke_update_ready(version);
    }

    pub fn sandbox_status(&self) -> Value {
        json!({
            "secrets": self.effects.secrets_status(),
            "updater": self.updater.snapshot(),
        })
    }

    pub fn close_reader(&mut self) {
        self.reader_seed = None;
        self.receipts.cancel();
        self.active_translations
            .retain(|(from_reader, _), _| !*from_reader);
        self.summary_plans.retain(|_, plan| !plan.from_reader);
        self.effects.on_reader_close();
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
        &mut self,
        account_id: &str,
        email_id: &str,
        presentation: &str,
    ) -> Value {
        self.live_reads += 1;
        let result = self
            .db_cache
            .with_mail_db(&self.effects, &self.directory, |cached| {
                let row = db::read_receipt_email(&cached.conn, account_id, email_id)?;
                document::receipt_html(&row, presentation, html::tokenize_simple_html)
                    .map_err(|err| error_envelope("receipt-pdf", &err.to_string()))
            });
        match result {
            Ok(html) => json!({ "value": { "html": html } }),
            Err(envelope) => json!({ "value": envelope }),
        }
    }

    pub fn start_receipt_preview(&mut self, byte_len: usize) -> Value {
        match self.receipts.start(byte_len) {
            Ok(id) => json!({ "value": { "id": id, "window": preview::WINDOW_OPTIONS } }),
            Err(message) => json!({ "error": message }),
        }
    }

    pub fn cancel_receipt_preview(&mut self) {
        self.receipts.cancel();
    }

    pub fn reply_receipt_pdf(&mut self, channel: &str) -> Value {
        self.receipts.reply(channel)
    }

    pub fn reply(&mut self, window: Window, body: &Value) -> Value {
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

    pub fn reply_for_key(&mut self, key: WindowKey, body: &Value) -> Value {
        handlers::reply_with_key(self, key, body)
    }

    pub fn wrap_result(&mut self, result: Result<Value, Value>) -> Value {
        self.live_reads += 1;
        match result {
            Ok(data) => json!({ "value": { "success": true, "data": data } }),
            Err(envelope) => json!({ "value": envelope }),
        }
    }

    pub fn resolve_local_link(
        &mut self,
        link: &str,
    ) -> Result<local_link::Target, local_link::LinkError> {
        self.live_reads += 1;
        let directory = &self.directory;
        let mut resolved = None;
        let open_res = self.db_cache.with_mail_db(&self.effects, directory, |cached| {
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

    pub fn open_local_message_link(&mut self, link: Option<&str>) -> Result<Value, &'static str> {
        if quiescence::admit(self.updater.gate_closed(), false).is_err() {
            self.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned());
            return Err(LOCAL_LINK_UNAVAILABLE);
        }
        let Some(url) = link.filter(|s| s.starts_with(local_link::PREFIX)) else {
            self.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned());
            return Err(LOCAL_LINK_UNAVAILABLE);
        };
        self.live_reads += 1;
        let directory = &self.directory;
        let mut resolved_target: Option<local_link::Target> = None;
        let ok = self
            .db_cache
            .with_mail_db(&self.effects, directory, |cached| {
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
            self.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned());
            return Err(LOCAL_LINK_UNAVAILABLE);
        };
        let seed = json!({
            "accountId": target.account_id,
            "messageId": target.message_id,
            "keepUnread": true,
        });
        self.reader_seed = Some(seed.clone());
        self.effects.on_reader_open(&seed);
        self.last_link_notice = None;
        Ok(seed)
    }

    pub fn read_settings_store(&self) -> io::Result<Value> {
        let contents = self.read_optional_text(SETTINGS_FILE, MAX_SETTINGS_BYTES)?;
        Ok(settings::recover(contents.as_deref()))
    }

    pub fn read_checklists_store(&self) -> HashMap<String, Vec<private_checklist::ChecklistItem>> {
        let Ok(Some(contents)) = self.read_optional_text(CHECKLISTS_FILE, MAX_CHECKLISTS_BYTES)
        else {
            return HashMap::new();
        };
        serde_json::from_str(&contents).unwrap_or_default()
    }

    pub fn read_optional_text(&self, filename: &str, max_bytes: u64) -> io::Result<Option<String>> {
        let file = match self
            .effects
            .open_regular_profile_file(&self.directory, filename)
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
        let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!("{filename}.{}.{seq}.tmp", std::process::id());
        let dest = self.directory.join(filename);
        let tmp = self.directory.join(tmp_name);
        let bytes = serde_json::to_vec_pretty(value)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        drop(file);
        if let Err(err) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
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
