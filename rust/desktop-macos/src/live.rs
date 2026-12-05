#![forbid(unsafe_code)]

use morrow_compose_assist::{
    draft::{draft_block_reason, draft_request},
    summary_input,
    translate::{language, plan_translate, validate_selection, Node},
    validate_summary, Mail, Summary,
};
use morrow_desktop_runtime::{
    settings,
    windows::{self, place, Size},
};
use morrow_ipc_dispatcher::{normalize_error, Window};
use morrow_receipt_pdf::{document, local_link, preview};
use morrow_secrets_store::{
    MemoryStore, SecretKey, SecretStore, StoreError, StoreErrorKind, VaultRecord, MEMORY_SERVICE,
};
use morrow_sqlite_fts::{build_query, fts5_phrase, inspect_terms, Search, SortField};
use morrow_updater_policy::{
    execution::{recover_interrupted_swap, ExecutionStatus},
    manifest::PRODUCTION_KEY,
    quiescence,
};
use rusqlite::{functions::FunctionFlags, params, params_from_iter, Connection, OpenFlags, Row};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const MAIL_DB: &str = "mail.sqlite";
const SETTINGS_FILE: &str = "settings.json";
const SHELL_STATE_FILE: &str = "window-state.json";
const READER_STATE_FILE: &str = "reader-window-state.json";
const MAX_SETTINGS_BYTES: u64 = 64 * 1024;
const MAX_STATE_BYTES: u64 = 16 * 1024;
const MAX_JOURNAL_BYTES: u64 = 16 * 1024;
const GENERIC_LOCAL_LINK_UNAVAILABLE: &str = "That local message link is unavailable.";

pub enum ClipboardWrite {
    NativePasteboard(String),
    InMemory,
}

pub trait ClipboardSink {
    fn write_text(&mut self, text: &str) -> ClipboardWrite;
    fn read_smoke_text(&self) -> Option<&str>;
}

#[derive(Default)]
struct NativeClipboardSink;

impl ClipboardSink for NativeClipboardSink {
    fn write_text(&mut self, text: &str) -> ClipboardWrite {
        ClipboardWrite::NativePasteboard(text.to_owned())
    }

    fn read_smoke_text(&self) -> Option<&str> {
        None
    }
}

#[derive(Default)]
struct MemoryClipboardSink {
    text: Option<String>,
}

impl ClipboardSink for MemoryClipboardSink {
    fn write_text(&mut self, text: &str) -> ClipboardWrite {
        self.text = Some(text.to_owned());
        ClipboardWrite::InMemory
    }

    fn read_smoke_text(&self) -> Option<&str> {
        self.text.as_deref()
    }
}

enum LiveClipboard {
    Native(NativeClipboardSink),
    Memory(MemoryClipboardSink),
}

impl ClipboardSink for LiveClipboard {
    fn write_text(&mut self, text: &str) -> ClipboardWrite {
        match self {
            Self::Native(sink) => sink.write_text(text),
            Self::Memory(sink) => sink.write_text(text),
        }
    }

    fn read_smoke_text(&self) -> Option<&str> {
        match self {
            Self::Native(sink) => sink.read_smoke_text(),
            Self::Memory(sink) => sink.read_smoke_text(),
        }
    }
}

pub struct SandboxSecretStore {
    memory: Mutex<MemoryStore>,
}

impl SandboxSecretStore {
    pub fn new_memory() -> Self {
        Self {
            memory: Mutex::new(MemoryStore::default()),
        }
    }
}

impl SecretStore for SandboxSecretStore {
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

struct UpdateController {
    last_checked_at: Option<String>,
    last_attempt_at: Option<String>,
    error: Option<String>,
    installing: bool,
    manual_available: bool,
    manual_required: bool,
    disabled_reason: &'static str,
    gate_closed: bool,
    pending_nonce: Option<String>,
    startup_ready_acknowledged: bool,
    next_nonce_seq: u64,
}

impl Default for UpdateController {
    fn default() -> Self {
        Self {
            last_checked_at: None,
            last_attempt_at: None,
            error: None,
            installing: false,
            manual_available: true,
            manual_required: false,
            disabled_reason: "Sandbox updater is isolated in development/live profile mode.",
            gate_closed: false,
            pending_nonce: None,
            startup_ready_acknowledged: false,
            next_nonce_seq: 0,
        }
    }
}

impl UpdateController {
    fn snapshot(&self) -> Value {
        json!({
            "platform": "darwin",
            "checking": false,
            "lastCheckedAt": self.last_checked_at,
            "lastAttemptAt": self.last_attempt_at,
            "available": false,
            "downloading": false,
            "downloaded": false,
            "version": Value::Null,
            "progress": 0,
            "error": self.error,
            "installing": self.installing,
            "enabled": false,
            "needsToken": false,
            "channel": "stable",
            "requiresExplicitInstall": true,
            "manualAvailable": self.manual_available,
            "manualRequired": self.manual_required,
            "disabledReason": self.disabled_reason,
        })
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
struct ReceiptState {
    generation: u64,
    active: Option<ReceiptPhase>,
}

impl ReceiptState {
    fn start(&mut self, byte_len: usize) -> Result<u64, &'static str> {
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

    fn cancel(&mut self) {
        self.active = None;
    }

    fn reply(&mut self, channel: &str) -> Value {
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

struct SummaryPlan {
    req_id: String,
    from_reader: bool,
    account_id: String,
    email_id: String,
    body_epoch: i64,
    full_available: bool,
    full_reason: String,
    needs_review: bool,
}

pub struct LiveProfile {
    directory: PathBuf,
    reader_seed: Option<Value>,
    receipts: ReceiptState,
    active_drafts: HashSet<String>,
    active_translations: HashMap<(bool, String), usize>,
    summary_plans: HashMap<String, SummaryPlan>,
    next_plan_id: u64,
    live_reads: usize,
    clipboard: LiveClipboard,
    secrets: SandboxSecretStore,
    updater: UpdateController,
}

impl LiveProfile {
    #[cfg(test)]
    pub fn new(directory: PathBuf) -> io::Result<Self> {
        Self::new_with_mode(directory, false)
    }

    pub fn new_with_mode(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        let directory = validate_profile_dir(&directory)?;
        let mut updater = UpdateController::default();
        if let Some(diagnostic) = scan_startup_update_journals(&directory) {
            updater.error = Some(diagnostic);
        }
        Ok(Self {
            directory,
            reader_seed: None,
            receipts: ReceiptState::default(),
            active_drafts: HashSet::new(),
            active_translations: HashMap::new(),
            summary_plans: HashMap::new(),
            next_plan_id: 0,
            live_reads: 0,
            clipboard: if smoke {
                LiveClipboard::Memory(MemoryClipboardSink::default())
            } else {
                LiveClipboard::Native(NativeClipboardSink)
            },
            secrets: SandboxSecretStore::new_memory(),
            updater,
        })
    }

    pub fn counts(&self) -> usize {
        self.live_reads
    }

    pub fn smoke_clipboard_text(&self) -> Option<&str> {
        self.clipboard.read_smoke_text()
    }

    pub fn secrets_service(&self) -> &str {
        self.secrets.service()
    }

    #[cfg(test)]
    pub fn updater_startup_ready(&self) -> bool {
        self.updater.startup_ready_acknowledged
    }

    pub fn close_reader(&mut self) {
        self.reader_seed = None;
        self.receipts.cancel();
        self.active_translations
            .retain(|(from_reader, _), _| !*from_reader);
        self.summary_plans.retain(|_, plan| !plan.from_reader);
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
        let result = (|| -> Result<String, Value> {
            let db = self.open_mail_db()?;
            let row = read_receipt_email(&db, account_id, email_id)?;
            document::receipt_html(&row, presentation, tokenize_simple_html)
                .map_err(|err| error_envelope("receipt-pdf", &err.to_string()))
        })();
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
        let Some(channel) = body["channel"].as_str() else {
            return json!({ "error": "Unsupported channel" });
        };
        let payload = body.get("payload").unwrap_or(&Value::Null);
        match window {
            Window::Main => self.reply_main(channel, payload),
            Window::Reader => self.reply_reader(channel, payload),
            Window::Compose => self.reply_compose(channel, payload),
            Window::Translate => self.reply_translate_boot(channel),
            _ => json!({ "error": "Unsupported channel" }),
        }
    }

    fn reply_translate_boot(&mut self, channel: &str) -> Value {
        if matches!(channel, "config:getTheme" | "morrow:configGetAccent") {
            return self.reply_setting_get(channel);
        }
        json!({ "error": "Unsupported channel" })
    }

    fn reply_compose(&mut self, channel: &str, payload: &Value) -> Value {
        if window_boot_read(channel) {
            return self.reply_setting_or_boot(channel);
        }
        match channel {
            "mail:suggestRecipients" => self.wrap_result(self.handle_suggest_recipients(payload)),
            "compose:translateSelection" => self.handle_compose_translate_selection(payload),
            "aiDraftWrite:start" => self.handle_draft_write_start(payload),
            "aiDraftWrite:cancel" => self.handle_draft_write_cancel(payload),
            _ => json!({ "error": "Unsupported channel" }),
        }
    }

    fn matches_reader_email(seed: &Value, payload: &Value, id_key: &str) -> bool {
        payload
            .get("accountId")
            .is_some_and(|v| v == &seed["accountId"])
            && payload.get(id_key).is_some_and(|v| v == &seed["messageId"])
    }

    fn reply_reader(&mut self, channel: &str, payload: &Value) -> Value {
        let Some(seed) = self.reader_seed.clone() else {
            return json!({ "error": "Reader is closed" });
        };
        if window_boot_read(channel) {
            return self.reply_setting_or_boot(channel);
        }
        match channel {
            "reader:pullSeed" => {
                self.live_reads += 1;
                json!({ "value": seed })
            }
            "mail:localFolders" | "mail:listSnoozed" => {
                self.live_reads += 1;
                json!({ "value": { "success": true, "data": null } })
            }
            "mail:openEmail" => {
                if !Self::matches_reader_email(&seed, payload, "emailId") {
                    return json!({ "error": "Unknown message" });
                }
                self.wrap_result(self.handle_open_email(payload, false))
            }
            "mail:readCachedBody" => {
                if !Self::matches_reader_email(&seed, payload, "emailId") {
                    return json!({ "error": "Unknown message" });
                }
                self.wrap_result(self.handle_read_cached_body(payload))
            }
            "mail:prepareSummary" => {
                if !Self::matches_reader_email(&seed, payload, "emailId") {
                    return json!({ "error": "Unknown message" });
                }
                self.handle_prepare_summary(payload, true)
            }
            "mail:summarizeEmail" => {
                if !Self::matches_reader_email(&seed, payload, "emailId") {
                    return json!({ "error": "Unknown message" });
                }
                self.handle_summarize_email(payload, true)
            }
            "mail:cancelSummary" => self.handle_cancel_summary(payload, true),
            "mail:translateStart" => self.handle_translate_start(payload, true),
            "mail:translateCancel" => self.handle_translate_cancel(payload, true),
            "reader:copyLocalMessageLink" => {
                if payload.get("link").is_some()
                    || !Self::matches_reader_email(&seed, payload, "messageId")
                {
                    return json!({ "error": "Unknown message" });
                }
                self.handle_copy_local_link(payload)
            }
            "reader:clearLocalMessageLink" => {
                self.live_reads += 1;
                json!({ "value": null })
            }
            _ => json!({ "error": "Unsupported channel" }),
        }
    }

    fn reply_main(&mut self, channel: &str, payload: &Value) -> Value {
        if channel == "reader:open" {
            if let Err(err) = quiescence::admit(self.updater.gate_closed, false) {
                return json!({ "error": err.to_string() });
            }
            let (account_id, message_id) = if let Some(link_value) = payload.get("link") {
                if payload.get("accountId").is_some_and(|v| !v.is_null())
                    || payload.get("messageId").is_some_and(|v| !v.is_null())
                {
                    return json!({ "error": GENERIC_LOCAL_LINK_UNAVAILABLE });
                }
                let Some(link) = link_value.as_str() else {
                    return json!({ "error": GENERIC_LOCAL_LINK_UNAVAILABLE });
                };
                match self.resolve_local_link(link) {
                    Ok(target) => (target.account_id, target.message_id),
                    Err(local_link::LinkError::Storage) => {
                        return json!({ "error": local_link::LinkError::Storage.to_string() });
                    }
                    Err(_) => {
                        return json!({ "error": GENERIC_LOCAL_LINK_UNAVAILABLE });
                    }
                }
            } else {
                let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty())
                else {
                    return json!({ "error": "Unknown message" });
                };
                let Some(message_id) = payload["messageId"].as_str().filter(|s| !s.is_empty())
                else {
                    return json!({ "error": "Unknown message" });
                };
                (account_id.to_string(), message_id.to_string())
            };
            let Ok(db) = self.open_mail_db() else {
                return json!({ "error": "Mailbox unavailable" });
            };
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2)",
                    params![account_id, message_id],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if !exists {
                return json!({ "error": "Unknown message" });
            }
            if self.reader_seed.is_some() {
                return json!({ "error": "Reader is already open" });
            }
            self.reader_seed = Some(json!({
                "accountId": account_id,
                "messageId": message_id,
                "keepUnread": payload["keepUnread"].as_bool().unwrap_or(false),
            }));
            self.live_reads += 1;
            return json!({
                "value": { "ok": true },
                "openReader": true,
                "readerTarget": {
                    "accountId": account_id,
                    "messageId": message_id,
                    "keepUnread": payload["keepUnread"].as_bool().unwrap_or(false),
                }
            });
        }

        if let Some(key) = setting_get_key(channel) {
            return self.reply_setting_key(key);
        }
        if let Some(key) = setting_set_key(channel) {
            if let Err(err) = quiescence::admit(self.updater.gate_closed, false) {
                return json!({ "error": err.to_string() });
            }
            return self.handle_setting_set(key, payload);
        }

        match channel {
            "app:getVersion" => {
                self.live_reads += 1;
                json!({ "value": "1.0.0" })
            }
            "mail:getNotificationSettings" => self.handle_notification_settings(),
            "mail:listImapSmtpPresets" => {
                self.live_reads += 1;
                match serde_json::from_str::<Value>(include_str!(
                    "../../../shared/imap-smtp-preset-cards.json"
                )) {
                    Ok(cards) => json!({ "value": { "success": true, "data": cards } }),
                    Err(_) => json!({ "error": "Invalid IMAP/SMTP preset catalog" }),
                }
            }
            "mail:listAccounts" => self.wrap_result(self.handle_list_accounts()),
            "mail:listFromCache" => self.wrap_result(self.handle_list_from_cache(payload)),
            "mail:searchLocal" | "mail:search" => self.wrap_result(self.handle_search(payload)),
            "mail:openEmail" => self.wrap_result(self.handle_open_email(payload, true)),
            "mail:readCachedBody" => self.wrap_result(self.handle_read_cached_body(payload)),
            "mail:listThreadMessages" => {
                self.wrap_result(self.handle_list_thread_messages(payload))
            }
            "mail:searchSender" => self.wrap_result(self.handle_search_sender(payload)),
            "mail:suggestRecipients" => self.wrap_result(self.handle_suggest_recipients(payload)),
            "mail:listSnoozed" => self.wrap_result(self.handle_list_snoozed(payload)),
            "mail:localFolders" => {
                self.live_reads += 1;
                json!({ "value": { "success": true, "data": null } })
            }
            "mail:getSyncStatus" => {
                self.live_reads += 1;
                json!({
                    "value": { "success": true, "data": null },
                    "syncStatus": { "accountId": "synthetic", "state": "done", "message": "Isolated profile checked" }
                })
            }
            "mail:getBodySyncStatus" | "mail:takeNotificationTarget" | "mail:listScheduled" => {
                self.live_reads += 1;
                json!({ "value": { "success": true, "data": null } })
            }
            "mail:prepareSummary" => self.handle_prepare_summary(payload, false),
            "mail:summarizeEmail" => self.handle_summarize_email(payload, false),
            "mail:cancelSummary" => self.handle_cancel_summary(payload, false),
            "mail:translateStart" => self.handle_translate_start(payload, false),
            "mail:translateCancel" => self.handle_translate_cancel(payload, false),
            "aiDraftWrite:start" => self.handle_draft_write_start(payload),
            "aiDraftWrite:cancel" => self.handle_draft_write_cancel(payload),
            "reader:copyLocalMessageLink" => self.handle_copy_local_link(payload),
            "reader:clearLocalMessageLink" => {
                self.live_reads += 1;
                json!({ "value": null })
            }
            "host:updateGetState" => {
                self.live_reads += 1;
                json!({ "value": self.updater.snapshot() })
            }
            "host:updateCheck" => self.handle_update_check(),
            "host:updateInstall" => self.handle_update_install(),
            "host:updateManual" => self.handle_update_manual(),
            "host:updatePrepared" => self.handle_update_prepared(payload),
            "host:updateStartupReady" => {
                self.live_reads += 1;
                self.updater.startup_ready_acknowledged = true;
                json!({ "value": Value::Null })
            }
            _ => json!({ "error": "Unsupported channel" }),
        }
    }

    fn reply_setting_or_boot(&mut self, channel: &str) -> Value {
        if channel == "mail:listAccounts" {
            return self.wrap_result(self.handle_list_accounts());
        }
        self.reply_setting_get(channel)
    }

    fn reply_setting_get(&mut self, channel: &str) -> Value {
        match setting_get_key(channel) {
            Some(key) => self.reply_setting_key(key),
            None => json!({ "error": "Unsupported channel" }),
        }
    }

    fn reply_setting_key(&mut self, key: &str) -> Value {
        match self.read_settings_store() {
            Ok(store) => {
                self.live_reads += 1;
                json!({ "value": store[key] })
            }
            Err(err) => json!({ "error": err.to_string() }),
        }
    }

    fn handle_notification_settings(&mut self) -> Value {
        match self.read_settings_store() {
            Ok(store) => {
                self.live_reads += 1;
                json!({
                    "value": {
                        "success": true,
                        "data": {
                            "enabled": store["mailNotificationsEnabled"],
                            "preview": store["mailNotificationPreview"],
                            "enhanced_notifications_enabled": false,
                        }
                    }
                })
            }
            Err(err) => json!({ "value": error_envelope("settings", &err.to_string()) }),
        }
    }

    fn handle_setting_set(&mut self, key: &str, payload: &Value) -> Value {
        let mut store = match self.read_settings_store() {
            Ok(store) => store,
            Err(err) => return json!({ "error": err.to_string() }),
        };
        let validated = match validate_setting_value(key, payload, &store[key]) {
            Ok(val) => val,
            Err(msg) => return json!({ "error": msg }),
        };
        store[key] = validated;
        let normalized = settings::recover(Some(&store.to_string()));
        if let Err(err) = self.write_json_atomic(SETTINGS_FILE, &normalized) {
            return json!({ "error": err.to_string() });
        }
        self.live_reads += 1;
        json!({ "value": normalized[key] })
    }

    fn read_settings_store(&self) -> io::Result<Value> {
        let contents = self.read_optional_text(SETTINGS_FILE, MAX_SETTINGS_BYTES)?;
        Ok(settings::recover(contents.as_deref()))
    }

    fn wrap_result(&mut self, result: Result<Value, Value>) -> Value {
        self.live_reads += 1;
        match result {
            Ok(data) => json!({ "value": { "success": true, "data": data } }),
            Err(envelope) => json!({ "value": envelope }),
        }
    }

    fn open_mail_db(&self) -> Result<Connection, Value> {
        check_mail_sidecars(&self.directory)?;
        let db_path = self.directory.join(MAIL_DB);
        // Verify regular file and no symlinks/hardlinks via open_profile_file before opening SQLite.
        let _file = open_regular_profile_file(&self.directory, MAIL_DB)
            .map_err(|_| error_envelope("mail_db", "Synthetic mailbox database is unavailable."))?;
        let db = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|_| {
            error_envelope("mail_db", "Synthetic mailbox database could not be opened.")
        })?;
        db.pragma_update(None, "temp_store", "MEMORY")
            .map_err(|_| error_envelope("mail_db", "Synthetic mailbox configuration failed."))?;
        db.pragma_update(None, "trusted_schema", false)
            .map_err(|_| error_envelope("mail_db", "Synthetic mailbox configuration failed."))?;
        register_sqlite_functions(&db)
            .map_err(|_| error_envelope("mail_db", "Synthetic mailbox functions failed."))?;
        Ok(db)
    }

    fn handle_list_accounts(&self) -> Result<Value, Value> {
        let db = self.open_mail_db()?;
        let mut stmt = db
            .prepare("SELECT id, email, label, profile FROM main.accounts ORDER BY id")
            .map_err(|_| error_envelope("mail_db", "Accounts query failed."))?;
        let accounts = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(|_| error_envelope("mail_db", "Accounts query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| error_envelope("mail_db", "Accounts query failed."))?;
        let mut folder_stmt = db
            .prepare(
                "SELECT path, name, well_known FROM main.folders WHERE account_id COLLATE BINARY = ?1
                 ORDER BY (path COLLATE BINARY = 'INBOX') DESC, path COLLATE BINARY",
            )
            .map_err(|_| error_envelope("mail_db", "Folders query failed."))?;
        let mut out = Vec::with_capacity(accounts.len());
        for (id, email, label, profile) in accounts {
            let primary = folder_stmt
                .query_map([&id], |row| {
                    Ok(json!({
                        "id": row.get::<_, String>(0)?,
                        "name": row.get::<_, String>(1)?,
                        "wellKnownName": row.get::<_, Option<String>>(2)?,
                    }))
                })
                .map_err(|_| error_envelope("mail_db", "Folders query failed."))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| error_envelope("mail_db", "Folders query failed."))?;
            out.push(json!({
                "id": id,
                "email": email,
                "label": label,
                "profile": profile.unwrap_or_else(|| "custom".into()),
                "folders": { "primary": primary },
            }));
        }
        Ok(json!(out))
    }

    fn handle_list_from_cache(&self, payload: &Value) -> Result<Value, Value> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct MailboxRef {
            account_id: String,
            path: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ListQuery {
            account_id: Option<String>,
            folder_id: Option<String>,
            folder_key: Option<String>,
            mailboxes: Option<Vec<MailboxRef>>,
            #[serde(default = "default_list_limit")]
            limit: u32,
            #[serde(default)]
            offset: u32,
            sort_by: Option<String>,
            sort_direction: Option<String>,
            filter_unread: Option<bool>,
        }
        fn default_list_limit() -> u32 {
            200
        }

        let query = ListQuery::deserialize(payload)
            .map_err(|_| error_envelope("invalid_list", "Invalid cached mail list request."))?;
        if !(1..=2000).contains(&query.limit) {
            return Err(error_envelope(
                "invalid_list",
                "Invalid cached mail page limit.",
            ));
        }
        let db = self.open_mail_db()?;
        let unread_clause = if query.filter_unread == Some(true) {
            " AND unread = 1"
        } else {
            ""
        };
        let order_col = match query.sort_by.as_deref() {
            Some("sender") => {
                "COALESCE(NULLIF(from_display_name, ''), from_addr, '') COLLATE NOCASE"
            }
            Some("subject") => "COALESCE(subject, '') COLLATE NOCASE",
            _ => "list_sort_ts",
        };
        let direction = if query.sort_direction.as_deref() == Some("asc") {
            "ASC"
        } else {
            "DESC"
        };

        if query.folder_key.as_deref() == Some("primary") {
            let pairs: Vec<(String, String)> = match query.mailboxes {
                Some(boxes) => boxes
                    .into_iter()
                    .filter(|b| !b.account_id.is_empty() && !b.path.is_empty())
                    .map(|b| (b.account_id, b.path))
                    .collect(),
                None => db
                    .prepare("SELECT account_id, path FROM main.folders WHERE well_known = 'inbox'")
                    .map_err(|_| error_envelope("mail_db", "Folders query failed."))?
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|_| error_envelope("mail_db", "Folders query failed."))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|_| error_envelope("mail_db", "Folders query failed."))?,
            };
            if pairs.is_empty() {
                return Ok(
                    json!({ "emails": [], "total": 0, "initialSyncDone": true, "hasMoreInCache": false }),
                );
            }
            let boxes_json = json!(pairs
                .iter()
                .map(|(a, p)| json!({ "a": a, "p": p }))
                .collect::<Vec<_>>())
            .to_string();
            let scope_sql = format!(
                "EXISTS (SELECT 1 FROM json_each(?1) j WHERE json_extract(j.value, '$.a') = account_id COLLATE BINARY AND json_extract(j.value, '$.p') = folder_path COLLATE BINARY){unread_clause}"
            );
            let total: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM main.messages WHERE {scope_sql}"),
                    [&boxes_json],
                    |row| row.get(0),
                )
                .map_err(|_| error_envelope("mail_db", "Message count failed."))?;
            let mut stmt = db
                .prepare(&format!(
                    "SELECT id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                            date_iso, unread, has_body, thread_id, snippet, list_sort_ts
                     FROM main.messages WHERE {scope_sql}
                     ORDER BY {order_col} {direction}, id COLLATE BINARY {direction}
                     LIMIT ?2 OFFSET ?3"
                ))
                .map_err(|_| error_envelope("mail_db", "Message list query failed."))?;
            let emails = stmt
                .query_map(
                    params![boxes_json, i64::from(query.limit), i64::from(query.offset)],
                    map_summary_row,
                )
                .map_err(|_| error_envelope("mail_db", "Message list query failed."))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| error_envelope("mail_db", "Message list query failed."))?;
            let has_more = i64::from(query.offset) + (emails.len() as i64) < total;
            return Ok(json!({
                "emails": emails,
                "total": total,
                "initialSyncDone": true,
                "hasMoreInCache": has_more,
            }));
        }

        let account_id = query
            .account_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error_envelope("unknown_folder", "Unknown synthetic mailbox"))?;
        let folder_id = query
            .folder_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error_envelope("unknown_folder", "Unknown synthetic folder"))?;
        let known: bool = db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2)",
                params![account_id, folder_id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !known {
            return Err(error_envelope("unknown_folder", "Unknown synthetic folder"));
        }

        let total: i64 = db
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM main.messages
                     WHERE account_id COLLATE BINARY = ?1 AND folder_path COLLATE BINARY = ?2{unread_clause}"
                ),
                params![account_id, folder_id],
                |row| row.get(0),
            )
            .map_err(|_| error_envelope("mail_db", "Message count failed."))?;

        let mut stmt = db
            .prepare(&format!(
                "SELECT id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                        date_iso, unread, has_body, thread_id, snippet, list_sort_ts
                 FROM main.messages
                 WHERE account_id COLLATE BINARY = ?1 AND folder_path COLLATE BINARY = ?2{unread_clause}
                 ORDER BY {order_col} {direction}, id COLLATE BINARY {direction}
                 LIMIT ?3 OFFSET ?4"
            ))
            .map_err(|_| error_envelope("mail_db", "Message list query failed."))?;
        let emails = stmt
            .query_map(
                params![
                    account_id,
                    folder_id,
                    i64::from(query.limit),
                    i64::from(query.offset)
                ],
                map_summary_row,
            )
            .map_err(|_| error_envelope("mail_db", "Message list query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| error_envelope("mail_db", "Message list query failed."))?;
        let has_more = i64::from(query.offset) + (emails.len() as i64) < total;
        Ok(json!({
            "emails": emails,
            "total": total,
            "initialSyncDone": true,
            "hasMoreInCache": has_more,
        }))
    }

    fn handle_search(&self, payload: &Value) -> Result<Value, Value> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct SearchPayload {
            query: String,
            tokens: Option<Vec<String>>,
            account_id: Option<String>,
            account_required: bool,
            folder_id: Option<String>,
            date_from: Option<String>,
            date_through: Option<String>,
            filter_to_me: bool,
            sort_by: Option<String>,
            sort_direction: Option<String>,
            include_draft_to: bool,
            timeline: bool,
            limit: Option<f64>,
        }

        let req = SearchPayload::deserialize(payload)
            .map_err(|_| error_envelope("search_invalid", "Invalid search request."))?;
        let db = self.open_mail_db()?;

        if let Some(account_id) = req.account_id.as_deref().filter(|s| !s.is_empty()) {
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)",
                    [account_id],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if !exists {
                return Err(error_envelope(
                    "search_scope",
                    "The search account or folder is unavailable. Choose an available scope and search again.",
                ));
            }
        }
        if let Some(folder_id) = req.folder_id.as_deref().filter(|s| !s.is_empty()) {
            let Some(account_id) = req.account_id.as_deref().filter(|s| !s.is_empty()) else {
                return Err(error_envelope(
                    "search_scope",
                    "The search account or folder is unavailable. Choose an available scope and search again.",
                ));
            };
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.folders WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2)",
                    params![account_id, folder_id],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if !exists {
                return Err(error_envelope(
                    "search_scope",
                    "The search account or folder is unavailable. Choose an available scope and search again.",
                ));
            }
        }

        let (date_from_iso, date_before_iso) =
            parse_date_bounds(req.date_from.as_deref(), req.date_through.as_deref())?;

        // Exercise sqlite-fts inspection & phrase escaping alongside build_query.
        let _inspected = inspect_terms(&req.query);
        let _phrase = fts5_phrase(&req.query);

        let sort = req
            .sort_by
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(|field| match field {
                "sender" => SortField::Sender,
                "recipient" => SortField::Recipient,
                "subject" => SortField::Subject,
                _ => SortField::Date,
            });
        let options = Search {
            query: &req.query,
            tokens: req.tokens.as_deref(),
            account: req.account_id.as_deref(),
            account_required: req.account_required,
            folder: req.folder_id.as_deref(),
            date_from: date_from_iso.as_deref(),
            date_before: date_before_iso.as_deref(),
            filter_to_me: req.filter_to_me,
            sort,
            ascending: req.sort_direction.as_deref() == Some("asc"),
            include_draft_to: req.include_draft_to,
            timeline: req.timeline,
            limit: req.limit,
        };
        let tx = db
            .unchecked_transaction()
            .map_err(|_| error_envelope("mail_db", "Search snapshot failed."))?;
        let count = |sql: &str, bindings: &[morrow_sqlite_fts::Value]| {
            tx.query_row(sql, params_from_iter(bindings), |row| {
                row.get::<_, i64>(0).map(|n| n as u64)
            })
        };
        let Some(planned) = build_query(&options, count)
            .map_err(|_| error_envelope("search_index", "Search index query failed."))?
        else {
            return Ok(json!([]));
        };
        let mut id_stmt = tx
            .prepare(&planned.sql)
            .map_err(|_| error_envelope("search_index", "Search query failed."))?;
        let ids = id_stmt
            .query_map(params_from_iter(&planned.bindings), |row| {
                row.get::<_, String>(0)
            })
            .map_err(|_| error_envelope("search_index", "Search query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| error_envelope("search_index", "Search query failed."))?;
        if ids.is_empty() {
            return Ok(json!([]));
        }

        let mut row_stmt = tx
            .prepare(
                "SELECT id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                        date_iso, unread, has_body, thread_id, snippet, list_sort_ts
                 FROM main.messages WHERE id COLLATE BINARY = ?1",
            )
            .map_err(|_| error_envelope("mail_db", "Search projection failed."))?;
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            if let Ok(item) = row_stmt.query_row([&id], map_summary_row) {
                rows.push(item);
            }
        }
        Ok(json!(rows))
    }

    fn handle_open_email(&self, payload: &Value, allow_thread: bool) -> Result<Value, Value> {
        let db = self.open_mail_db()?;
        let email_id = payload["emailId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                error_envelope("email-gone", "That message is no longer in the mailbox.")
            })?;
        let account_id = payload["accountId"].as_str().filter(|s| !s.is_empty());
        let mut email = read_full_email(&db, account_id, email_id)?.ok_or_else(|| {
            error_envelope("email-gone", "That message is no longer in this mailbox.")
        })?;
        if payload["cacheOnly"] == true
            && email["bodyComplete"] == false
            && email["bodyWarning"].as_str().unwrap_or_default().is_empty()
        {
            email["bodyWarning"] = json!(
                "Only downloaded content is shown. Use Retry download for the complete message."
            );
        }
        let mut members = Vec::new();
        if allow_thread && payload["includeThread"] != false {
            if let Some(thread_id) = email["threadId"].as_str().filter(|s| !s.is_empty()) {
                let acct = email["accountId"].as_str().unwrap_or_default();
                members = read_thread(&db, acct, thread_id)?;
            }
        }
        Ok(json!({
            "email": email,
            "isThread": allow_thread && members.len() > 1,
            "threadMessages": members,
        }))
    }

    fn handle_read_cached_body(&self, payload: &Value) -> Result<Value, Value> {
        if payload.get("contextOwners").is_some() {
            return Err(error_envelope(
                "invalid_context",
                "This reviewed message action is invalid. Close it and review the messages again.",
            ));
        }
        let db = self.open_mail_db()?;
        let account_id = payload["accountId"].as_str().filter(|s| !s.is_empty());
        let email_id = payload["emailId"].as_str().filter(|s| !s.is_empty());
        let (Some(account_id), Some(email_id)) = (account_id, email_id) else {
            return Err(error_envelope(
                "email-gone",
                "That message is no longer in this mailbox.",
            ));
        };
        let Some(email) = read_full_email(&db, Some(account_id), email_id)? else {
            return Err(error_envelope(
                "email-gone",
                "That message is no longer in this mailbox.",
            ));
        };
        if payload["bodyEpoch"].as_i64() != Some(0) {
            return Err(error_envelope(
                "message_changed",
                "The mailbox connection changed. Reopen the message.",
            ));
        }
        Ok(json!({ "email": email }))
    }

    fn handle_list_thread_messages(&self, payload: &Value) -> Result<Value, Value> {
        let account_id = payload["accountId"].as_str().unwrap_or_default();
        let thread_id = payload["threadId"].as_str().unwrap_or_default();
        if account_id.is_empty() || thread_id.is_empty() {
            return Ok(json!([]));
        }
        let db = self.open_mail_db()?;
        let members = read_thread(&db, account_id, thread_id)?;
        Ok(json!(members))
    }

    fn handle_search_sender(&self, payload: &Value) -> Result<Value, Value> {
        let address = payload["address"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error_envelope("invalid_sender", "Choose a sender address."))?
            .to_lowercase();
        let db = self.open_mail_db()?;
        let mut stmt = db
            .prepare(
                "SELECT id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                        date_iso, unread, has_body, thread_id, snippet, list_sort_ts
                 FROM main.messages
                 WHERE lower(COALESCE(NULLIF(from_address, ''), from_addr, '')) LIKE ?1
                 ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC
                 LIMIT 50",
            )
            .map_err(|_| error_envelope("mail_db", "Sender history query failed."))?;
        let pattern = format!("%{address}%");
        let rows = stmt
            .query_map([pattern], map_summary_row)
            .map_err(|_| error_envelope("mail_db", "Sender history query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| error_envelope("mail_db", "Sender history query failed."))?;
        Ok(json!({ "rows": rows, "accounts": [], "resume": Value::Null }))
    }

    fn handle_suggest_recipients(&self, payload: &Value) -> Result<Value, Value> {
        let needle = payload["query"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let db = self.open_mail_db()?;
        let mut stmt = db
            .prepare(
                "SELECT DISTINCT COALESCE(NULLIF(from_address, ''), from_addr, ''), from_display_name
                 FROM main.messages WHERE COALESCE(NULLIF(from_address, ''), from_addr, '') <> ''
                 LIMIT 200",
            )
            .map_err(|_| error_envelope("mail_db", "Recipient suggestion query failed."))?;
        let mut suggestions = Vec::new();
        let mut seen = HashSet::new();
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|_| error_envelope("mail_db", "Recipient suggestion query failed."))?;
        for row in rows.flatten() {
            let (addr, name) = row;
            let addr_lower = addr.to_lowercase();
            let name_lower = name.as_deref().unwrap_or_default().to_lowercase();
            if !needle.is_empty() && !addr_lower.contains(&needle) && !name_lower.contains(&needle)
            {
                continue;
            }
            if seen.insert(addr_lower) {
                suggestions.push(json!({
                    "address": addr,
                    "name": name.unwrap_or_default(),
                }));
            }
            if suggestions.len() >= 20 {
                break;
            }
        }
        Ok(json!({ "suggestions": suggestions }))
    }

    fn handle_list_snoozed(&self, payload: &Value) -> Result<Value, Value> {
        let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(json!({ "records": [] }));
        };
        let db = self.open_mail_db()?;
        let has_snooze: bool = db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_list('snooze') WHERE schema = 'main' AND type = 'table')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !has_snooze {
            return Ok(json!({ "records": [] }));
        }
        let mut stmt = db
            .prepare(
                "SELECT thread_id, until_iso FROM main.snooze
                 WHERE account_id COLLATE BINARY = ?1
                   AND until_iso COLLATE BINARY > strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 ORDER BY until_iso COLLATE BINARY ASC",
            )
            .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?;
        let records = stmt
            .query_map([account_id], |row| {
                Ok(json!({
                    "threadId": row.get::<_, String>(0)?,
                    "accountId": account_id,
                    "state": "snoozed",
                    "snoozedUntil": row.get::<_, String>(1)?,
                }))
            })
            .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| error_envelope("mail_db", "Snooze query failed."))?;
        Ok(json!({ "records": records }))
    }

    fn handle_draft_write_start(&mut self, payload: &Value) -> Value {
        self.live_reads += 1;
        let Some(req_id) = payload["reqId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
        else {
            return json!({ "value": error_envelope("invalid-draft-request", "Missing reqId") });
        };
        let body = payload.get("body").unwrap_or(&Value::Null);
        match draft_block_reason(body) {
            Ok(Some(reason)) => {
                return json!({ "value": error_envelope("invalid-draft-body", reason) });
            }
            Err(code) => {
                return json!({ "value": error_envelope(code, "Invalid draft request body.") });
            }
            Ok(None) => {}
        }
        match draft_request(req_id, body, "") {
            Ok(req) => {
                self.active_drafts.insert(req_id.to_owned());
                json!({
                    "value": {
                        "success": true,
                        "data": {
                            "reqId": req_id,
                            "system": req.system,
                            "userUnits": req.user.len(),
                        }
                    }
                })
            }
            Err(err) => json!({ "value": error_envelope("invalid-draft-body", err) }),
        }
    }

    fn handle_draft_write_cancel(&mut self, payload: &Value) -> Value {
        self.live_reads += 1;
        let Some(req_id) = payload["reqId"].as_str().filter(|s| !s.is_empty()) else {
            return json!({ "value": { "success": true, "data": false } });
        };
        let cancelled = self.active_drafts.remove(req_id);
        let mut reply =
            json!({ "value": { "success": true, "data": true, "cancelled": cancelled } });
        if cancelled {
            reply["aiDraftWriteEvent"] = json!({
                "reqId": req_id,
                "type": "error",
                "message": "Draft write cancelled.",
            });
        }
        reply
    }

    fn handle_compose_translate_selection(&mut self, payload: &Value) -> Value {
        self.live_reads += 1;
        let action = payload["action"].as_str().unwrap_or_default();
        if action != "prepare" {
            return json!({
                "value": {
                    "ok": false,
                    "message": "The reviewed selection or saved AI connection changed. Close this review and start again."
                }
            });
        }
        let text = payload["text"]
            .as_str()
            .map(|s| s.encode_utf16().collect::<Vec<u16>>());
        match validate_selection(
            text.as_deref(),
            payload["source"].as_str(),
            payload["target"].as_str(),
        ) {
            Ok(sel) => json!({
                "value": {
                    "ok": false,
                    "message": "Set up a saved AI connection first.",
                    "validatedTarget": sel.target.code(),
                }
            }),
            Err(message) => json!({
                "value": {
                    "ok": false,
                    "message": message,
                }
            }),
        }
    }

    fn handle_translate_start(&mut self, payload: &Value, from_reader: bool) -> Value {
        self.live_reads += 1;
        let Some(req_id) = payload["reqId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
        else {
            return json!({ "value": error_envelope("translate-invalid", "Missing reqId") });
        };
        if let Err(msg) = language(payload["targetLanguage"].as_str(), false) {
            return json!({ "value": error_envelope("translate-language", msg) });
        }
        let raw_nodes = payload["nodes"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let nodes: Vec<Node<'_>> = raw_nodes
            .iter()
            .filter_map(|item| {
                let id = item["node_id"].as_str()?;
                let text = item["text"].as_str().unwrap_or_default();
                (!id.is_empty() && !text.is_empty()).then_some(Node { node_id: id, text })
            })
            .collect();
        if nodes.is_empty() {
            return json!({
                "value": { "success": true, "data": { "reqId": req_id, "batches": 0, "pieces": 0 } },
                "mailTranslateEvent": { "reqId": req_id, "type": "done" }
            });
        }
        let batches = plan_translate(&nodes);
        let pieces: usize = batches.iter().map(Vec::len).sum();
        self.active_translations
            .insert((from_reader, req_id.to_owned()), pieces);
        json!({
            "value": {
                "success": true,
                "data": { "reqId": req_id, "batches": batches.len(), "pieces": pieces }
            },
            "mailTranslateEvent": {
                "reqId": req_id,
                "type": "progress",
                "percent": 0,
                "current": 0,
                "total": pieces,
            }
        })
    }

    fn handle_translate_cancel(&mut self, payload: &Value, from_reader: bool) -> Value {
        self.live_reads += 1;
        let req_id = payload["reqId"].as_str().unwrap_or_default();
        let cancelled = !req_id.is_empty()
            && self
                .active_translations
                .remove(&(from_reader, req_id.to_owned()))
                .is_some();
        let mut reply =
            json!({ "value": { "success": true, "data": true, "cancelled": cancelled } });
        if cancelled {
            reply["mailTranslateEvent"] = json!({
                "reqId": req_id,
                "type": "error",
                "message": "Translation cancelled.",
            });
        }
        reply
    }

    fn handle_prepare_summary(&mut self, payload: &Value, from_reader: bool) -> Value {
        self.live_reads += 1;
        let req_id = payload["reqId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128);
        let account_id = payload["accountId"].as_str().filter(|s| !s.is_empty());
        let email_id = payload["emailId"].as_str().filter(|s| !s.is_empty());
        let body_epoch = payload["bodyEpoch"].as_i64().filter(|&e| e >= 0);
        let (Some(req_id), Some(account_id), Some(email_id), Some(body_epoch)) =
            (req_id, account_id, email_id, body_epoch)
        else {
            return json!({ "value": error_envelope("summary-invalid", "Reopen the message before choosing Summary.") });
        };
        let db = match self.open_mail_db() {
            Ok(db) => db,
            Err(envelope) => return json!({ "value": envelope }),
        };
        let email = match read_full_email(&db, Some(account_id), email_id) {
            Ok(Some(email)) => email,
            Ok(None) => {
                return json!({ "value": error_envelope("email-gone", "That message is no longer in this mailbox.") });
            }
            Err(envelope) => return json!({ "value": envelope }),
        };
        let mail = Mail {
            from: email["from"].as_str(),
            subject: email["subject"].as_str(),
            date: email["date"].as_str(),
            text_body: email["textBody"].as_str(),
            plain_html_body: email["htmlBody"].as_str(),
            body_complete: Some(email["bodyComplete"] == true),
            body_warning: email["bodyWarning"].as_str().filter(|s| !s.is_empty()),
        };
        let input = match summary_input(&mail) {
            Ok(input) => input,
            Err(code) => {
                let message = match code {
                    "summary-no-content" => {
                        "No readable message body is downloaded. Use Retry download, then choose Summary again."
                    }
                    _ => "The message headers exceed this summary's request limit. Nothing was sent.",
                };
                return json!({ "value": error_envelope(code, message) });
            }
        };
        let _sample_messages = input.excerpt_request();
        let _ = validate_summary(
            Summary {
                main_point: "Summary input prepared.".into(),
                bullets: vec![],
            },
            true,
        );

        self.next_plan_id += 1;
        let plan_id = format!("plan-{}", self.next_plan_id);
        let full_available = input.full_reason.is_empty();
        let full_calls = if full_available {
            input.parts.len().saturating_mul(2).saturating_sub(1)
        } else {
            0
        };
        let omitted = input
            .total_characters
            .saturating_sub(input.excerpt_characters);
        let reply = json!({
            "value": {
                "success": true,
                "data": {
                    "reqId": req_id,
                    "accountId": account_id,
                    "emailId": email_id,
                    "bodyEpoch": body_epoch,
                    "planId": plan_id,
                    "needsReview": input.needs_review,
                    "characters": input.total_characters,
                    "warnings": input.warnings,
                    "full": {
                        "available": full_available,
                        "calls": full_calls,
                        "reason": input.full_reason,
                    },
                    "excerpt": {
                        "characters": input.excerpt_characters,
                        "omitted": omitted,
                    }
                }
            }
        });
        self.summary_plans.insert(
            plan_id,
            SummaryPlan {
                req_id: req_id.to_owned(),
                from_reader,
                account_id: account_id.to_owned(),
                email_id: email_id.to_owned(),
                body_epoch,
                full_available,
                full_reason: input.full_reason.to_owned(),
                needs_review: input.needs_review,
            },
        );
        reply
    }

    fn handle_summarize_email(&mut self, payload: &Value, from_reader: bool) -> Value {
        self.live_reads += 1;
        let plan_id = payload["planId"].as_str().unwrap_or_default();
        let req_id = payload["reqId"].as_str().unwrap_or_default();
        let account_id = payload["accountId"].as_str().unwrap_or_default();
        let email_id = payload["emailId"].as_str().unwrap_or_default();
        let body_epoch = payload["bodyEpoch"].as_i64();
        let Some(plan) = self.summary_plans.get(plan_id) else {
            return json!({ "value": error_envelope("summary-review-expired", "This summary review has expired or changed. Choose Summary again.") });
        };
        if plan.from_reader != from_reader
            || plan.req_id != req_id
            || plan.account_id != account_id
            || plan.email_id != email_id
            || Some(plan.body_epoch) != body_epoch
        {
            return json!({ "value": error_envelope("summary-review-expired", "This summary review has expired or changed. Choose Summary again.") });
        }
        let scope = payload["scope"].as_str().unwrap_or_default();
        let accepted = payload["accepted"] == true;
        if !matches!(scope, "full" | "excerpt")
            || ((plan.needs_review || scope == "excerpt") && !accepted)
        {
            return json!({ "value": error_envelope("summary-review-required", "Review the downloaded text coverage before starting this summary.") });
        }
        if scope == "full" && !plan.full_available {
            return json!({ "value": error_envelope("summary-budget", &format!("{} Nothing was sent. Choose an excerpt instead.", plan.full_reason)) });
        }
        json!({ "value": error_envelope("ai-unconfigured", "Set up a saved AI connection first.") })
    }

    fn handle_cancel_summary(&mut self, payload: &Value, from_reader: bool) -> Value {
        self.live_reads += 1;
        let req_id = payload["reqId"].as_str().unwrap_or_default();
        self.summary_plans
            .retain(|_, plan| plan.from_reader != from_reader || plan.req_id != req_id);
        json!({ "value": { "success": true, "data": true } })
    }

    fn derive_db_local_link_proof(
        db: &Connection,
        account_id: &str,
        message_id: &str,
        body_epoch: Option<i64>,
    ) -> Option<String> {
        if account_id.is_empty()
            || message_id.is_empty()
            || body_epoch.is_some_and(|epoch| epoch != 0)
        {
            return None;
        }
        let row = db
            .query_row(
                "SELECT m.folder_path, m.is_draft, m.draft_pending, m.body_complete, m.body_warning,
                        m.rfc_message_id, m.subject, m.text_body, m.html_body, f.well_known
                 FROM main.messages m
                 LEFT JOIN main.folders f
                   ON f.account_id COLLATE BINARY = m.account_id
                  AND f.path COLLATE BINARY = m.folder_path
                 WHERE m.account_id COLLATE BINARY = ?1 AND m.id COLLATE BINARY = ?2",
                params![account_id, message_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                    ))
                },
            )
            .ok()?;
        let (
            folder_path,
            is_draft,
            draft_pending,
            body_complete,
            body_warning,
            rfc_message_id,
            subject,
            text_body,
            html_body,
            well_known,
        ) = row;
        let normalized_folder: String = well_known
            .unwrap_or_default()
            .to_ascii_lowercase()
            .chars()
            .filter(|ch| !ch.is_ascii_whitespace() && *ch != '_' && *ch != '-')
            .collect();
        if is_draft != 0
            || draft_pending != 0
            || body_complete == 0
            || body_warning.as_deref().is_some_and(|w| !w.is_empty())
            || matches!(
                normalized_folder.as_str(),
                "trash" | "deleteditems" | "junk" | "junkemail" | "spam"
            )
        {
            return None;
        }
        let identity = json!([
            account_id,
            message_id,
            folder_path,
            rfc_message_id,
            subject,
            text_body,
            html_body,
        ]);
        let mut proof_hex = String::with_capacity(64);
        for byte in Sha256::digest(identity.to_string().as_bytes()) {
            let _ = write!(proof_hex, "{byte:02x}");
        }
        Some(proof_hex)
    }

    pub fn resolve_local_link(
        &mut self,
        link: &str,
    ) -> Result<local_link::Target, local_link::LinkError> {
        self.live_reads += 1;
        let db = self
            .open_mail_db()
            .map_err(|_| local_link::LinkError::ProofMismatch)?;
        Self::resolve_local_link_with_db(&self.directory, &db, link)
    }

    fn resolve_local_link_with_db(
        profile_dir: &Path,
        db: &Connection,
        link: &str,
    ) -> Result<local_link::Target, local_link::LinkError> {
        local_link::resolve_link(profile_dir, link, |acct, msg, metadata| {
            if metadata {
                return None;
            }
            Self::derive_db_local_link_proof(db, acct, msg, None)
        })
    }

    pub fn open_local_link_url(&mut self, url: Option<&str>) -> Value {
        self.live_reads += 1;
        let unavailable = || json!({ "error": GENERIC_LOCAL_LINK_UNAVAILABLE });
        if quiescence::admit(self.updater.gate_closed, false).is_err() {
            return unavailable();
        }
        let Some(raw) = url.filter(|s| s.starts_with(local_link::PREFIX)) else {
            return unavailable();
        };
        let Ok(target) = self.resolve_local_link(raw) else {
            return unavailable();
        };
        let Ok(db) = self.open_mail_db() else {
            return unavailable();
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2)",
                params![target.account_id, target.message_id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists || self.reader_seed.is_some() {
            return unavailable();
        }
        self.reader_seed = Some(json!({
            "accountId": target.account_id,
            "messageId": target.message_id,
            "keepUnread": true,
        }));
        json!({
            "value": { "ok": true },
            "openReader": true,
            "readerTarget": {
                "accountId": target.account_id,
                "messageId": target.message_id,
                "keepUnread": true,
            }
        })
    }

    fn handle_update_check(&mut self) -> Value {
        self.live_reads += 1;
        let _ = PRODUCTION_KEY.as_spki();
        let now = now_timestamp_label();
        self.updater.last_attempt_at = Some(now.clone());
        self.updater.last_checked_at = Some(now);
        self.updater.manual_available = true;
        let snap = self.updater.snapshot();
        json!({
            "value": snap,
            "updateState": snap,
        })
    }

    fn handle_update_manual(&mut self) -> Value {
        self.live_reads += 1;
        self.updater.manual_required = true;
        self.updater.manual_available = true;
        self.updater.error = Some(
            "Sandbox updater cannot open Finder or external browsers. Use a verified manual release installation."
                .to_owned(),
        );
        let snap = self.updater.snapshot();
        json!({
            "value": snap,
            "updateState": snap,
        })
    }

    fn handle_update_install(&mut self) -> Value {
        self.live_reads += 1;
        if let Err(err) = quiescence::begin_prepare(self.updater.gate_closed, 0.0, Some(30_000.0))
        {
            return json!({ "error": err.to_string() });
        }
        if let Err(err) = quiescence::renderer_can_prepare(true, self.updater.pending_nonce.is_some())
        {
            return json!({ "error": err.to_string() });
        }
        self.updater.next_nonce_seq = self.updater.next_nonce_seq.saturating_add(1).max(1);
        let nonce = format!("mac-upd-{}", self.updater.next_nonce_seq);
        self.updater.gate_closed = true;
        self.updater.installing = true;
        self.updater.error = None;
        self.updater.pending_nonce = Some(nonce.clone());
        json!({
            "value": self.updater.snapshot(),
            "updatePrepareForInstall": { "nonce": nonce },
        })
    }

    fn handle_update_prepared(&mut self, payload: &Value) -> Value {
        self.live_reads += 1;
        let Some(expected_nonce) = self.updater.pending_nonce.clone() else {
            return json!({ "value": Value::Null });
        };
        let reply_nonce = payload.get("nonce").and_then(Value::as_str);
        let approved = payload.get("ok").and_then(Value::as_bool) == Some(true);
        match quiescence::renderer_reply(true, true, &expected_nonce, reply_nonce, approved) {
            Ok(quiescence::RendererReply::Ignore) => json!({ "value": Value::Null }),
            Err(err) => {
                self.updater.gate_closed = false;
                self.updater.installing = false;
                self.updater.pending_nonce = None;
                self.updater.error = Some(err.to_string());
                json!({
                    "value": Value::Null,
                    "updateResume": { "nonce": expected_nonce },
                    "updateState": self.updater.snapshot(),
                })
            }
            Ok(quiescence::RendererReply::Approve) => {
                self.updater.gate_closed = false;
                self.updater.installing = false;
                self.updater.pending_nonce = None;
                match quiescence::drain(0, 0.0, 30_000.0) {
                    Ok(quiescence::Drain::Ready) => {
                        self.updater.manual_available = true;
                        self.updater.error = Some(
                            "No verified update archive is staged in sandbox mode.".to_owned(),
                        );
                    }
                    Ok(quiescence::Drain::Wait) | Err(_) => {
                        self.updater.error = Some(
                            "Mail or settings operations are still running. Update cancelled; retry when they finish."
                                .to_owned(),
                        );
                    }
                }
                json!({
                    "value": Value::Null,
                    "updateResume": { "nonce": expected_nonce },
                    "updateState": self.updater.snapshot(),
                })
            }
        }
    }

    fn handle_copy_local_link(&mut self, payload: &Value) -> Value {
        self.live_reads += 1;
        let unavailable = || json!({ "value": { "ok": false, "message": GENERIC_LOCAL_LINK_UNAVAILABLE } });
        if quiescence::admit(self.updater.gate_closed, false).is_err() {
            return unavailable();
        }
        if payload.get("link").is_some() || payload.get("proof").is_some_and(|v| !v.is_null()) {
            return unavailable();
        }
        let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
            return unavailable();
        };
        let Some(message_id) = payload["messageId"].as_str().filter(|s| !s.is_empty()) else {
            return unavailable();
        };
        let body_epoch = match payload.get("bodyEpoch") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_i64() {
                Some(epoch) => Some(epoch),
                None => return unavailable(),
            },
        };
        let Ok(db) = self.open_mail_db() else {
            return unavailable();
        };
        let Some(host_proof) =
            Self::derive_db_local_link_proof(&db, account_id, message_id, body_epoch)
        else {
            return unavailable();
        };
        let link =
            match local_link::seal(&self.directory, account_id, message_id, &host_proof, false) {
                Ok(link) => link,
                Err(local_link::LinkError::Storage) => {
                    return json!({
                        "value": {
                            "ok": false,
                            "message": local_link::LinkError::Storage.to_string(),
                        }
                    });
                }
                Err(_) => return unavailable(),
            };
        match Self::resolve_local_link_with_db(&self.directory, &db, &link) {
            Ok(_) => match self.clipboard.write_text(&link) {
                ClipboardWrite::NativePasteboard(text) => json!({
                    "value": { "ok": true },
                    "clipboardText": text,
                }),
                ClipboardWrite::InMemory => json!({
                    "value": { "ok": true },
                }),
            },
            Err(_) => unavailable(),
        }
    }

    fn read_optional_text(&self, filename: &str, max_bytes: u64) -> io::Result<Option<String>> {
        let file = match open_regular_profile_file(&self.directory, filename) {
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

    fn write_json_atomic(&self, filename: &str, value: &Value) -> io::Result<()> {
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

fn error_envelope(code: &str, message: &str) -> Value {
    json!(normalize_error(&json!({
        "code": code,
        "message": message,
        "status": 0,
        "retryable": false
    })))
}

fn is_allowed_writable_file(filename: &str) -> bool {
    matches!(
        filename,
        SETTINGS_FILE | SHELL_STATE_FILE | READER_STATE_FILE
    )
}

fn validate_profile_dir(directory: &Path) -> io::Result<PathBuf> {
    let temp: PathBuf = std::env::temp_dir().components().collect();
    validate_profile_dir_under(directory, &temp)
}

fn validate_profile_dir_under(directory: &Path, temp: &Path) -> io::Result<PathBuf> {
    let temp_canon = std::fs::canonicalize(temp).unwrap_or_else(|_| temp.to_path_buf());
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--live-profile requires an existing morrow-dev-profile-* direct child of the OS temporary directory",
        )
    };
    if directory
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(invalid());
    }
    let (matched_base, name) = [temp, temp_canon.as_path()]
        .into_iter()
        .find_map(|base| {
            let mut parts = directory.strip_prefix(base).ok()?.components();
            match (parts.next(), parts.next()) {
                (Some(Component::Normal(name)), None) if base.is_absolute() => {
                    Some((base, name.to_str()?))
                }
                _ => None,
            }
        })
        .ok_or_else(invalid)?;
    if !name
        .strip_prefix("morrow-dev-profile-")
        .is_some_and(|suffix| !suffix.is_empty())
        || name.contains(['\0', ':'])
        || name.ends_with(['.', ' '])
    {
        return Err(invalid());
    }
    let base_is_system_alias =
        matched_base == Path::new("/tmp") || matched_base == Path::new("/var");
    let base_meta = if base_is_system_alias {
        fs::metadata(matched_base)?
    } else {
        fs::symlink_metadata(matched_base)?
    };
    if !base_meta.is_dir() || base_meta.file_type().is_symlink() {
        return Err(invalid());
    }
    let mut prefix = PathBuf::new();
    for component in directory.components() {
        prefix.push(component);
        if matches!(component, Component::RootDir) {
            continue;
        }
        // macOS aliases /var -> private/var and /tmp -> private/tmp at the root;
        // every other intermediate component and the profile leaf must be real directories.
        if prefix == Path::new("/var") || prefix == Path::new("/tmp") {
            continue;
        }
        if fs::symlink_metadata(&prefix)?.file_type().is_symlink() {
            return Err(invalid());
        }
    }
    let meta = fs::symlink_metadata(directory)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(invalid());
    }
    if fs::canonicalize(directory)? != temp_canon.join(name) {
        return Err(invalid());
    }
    Ok(directory.to_path_buf())
}

fn open_regular_profile_file(directory: &Path, filename: &str) -> io::Result<File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    if !matches!(
        filename,
        SETTINGS_FILE
            | SHELL_STATE_FILE
            | READER_STATE_FILE
            | MAIL_DB
            | "mail.sqlite-journal"
            | "mail.sqlite-wal"
            | "mail.sqlite-shm"
            | "mail.sqlite.journal"
            | "mail.sqlite.journal.pending"
            | "mail.sqlite.live"
            | "mail.sqlite.tmp"
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid profile file",
        ));
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_fd = open(directory, flags | OFlags::DIRECTORY, Mode::empty())?;
    let file = File::from(openat(
        &dir_fd,
        filename,
        flags | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular file without extra links",
        ));
    }
    Ok(file)
}

fn check_mail_sidecars(directory: &Path) -> Result<(), Value> {
    for (suffix, journal) in [
        (".journal", true),
        (".journal.pending", true),
        (".live", false),
        (".tmp", false),
        ("-journal", false),
        ("-wal", false),
        ("-shm", false),
    ] {
        match open_regular_profile_file(directory, &format!("{MAIL_DB}{suffix}")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(file) if journal && file.metadata().is_ok_and(|m| m.len() == 0) => {}
            Ok(_) if journal => {
                return Err(error_envelope(
                    "mail_journal",
                    "The mail journal needs replay before the mailbox can be read.",
                ));
            }
            _ => {
                return Err(error_envelope(
                    "mail_sidecar",
                    "Use a checkpointed synthetic mailbox without active SQLite sidecars.",
                ));
            }
        }
    }
    Ok(())
}

fn register_sqlite_functions(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "morrow_to_me",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let to_json: Option<String> = ctx.get(0)?;
            let account_email: Option<String> = ctx.get(1)?;
            let owner = account_email
                .as_deref()
                .map(bare_address)
                .filter(|s| !s.is_empty());
            let Some(owner) = owner else {
                return Ok(0_i64);
            };
            let Some(to_json) = to_json.as_deref() else {
                return Ok(0_i64);
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(to_json) else {
                return Ok(0_i64);
            };
            let matched = items.iter().any(|item| {
                let raw = match item {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => obj
                        .get("address")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("email").and_then(Value::as_str)),
                    _ => None,
                };
                raw.is_some_and(|r| bare_address(r) == owner)
            });
            Ok(i64::from(matched))
        },
    )?;
    db.create_scalar_function(
        "morrow_first_draft_to",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let to_json: Option<String> = ctx.get(0)?;
            let Some(to_json) = to_json.as_deref() else {
                return Ok(String::new());
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(to_json) else {
                return Ok(String::new());
            };
            let first = items
                .into_iter()
                .find_map(|item| match item {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                    Value::Object(obj) => {
                        let addr = obj
                            .get("address")
                            .or_else(|| obj.get("email"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let name = obj
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default();
                        if name.is_empty() {
                            Some(addr.to_owned())
                        } else {
                            Some(format!("{name} <{addr}>"))
                        }
                    }
                    _ => None,
                })
                .unwrap_or_default();
            Ok(first)
        },
    )?;
    Ok(())
}

fn bare_address(raw: &str) -> String {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_suffix('>')
        .and_then(|head| head.rsplit_once('<'))
        .map_or(trimmed, |(_, addr)| addr.trim());
    if let Some((local, domain)) = candidate.split_once('@') {
        if !local.is_empty() && domain.contains('.') && !candidate.contains(char::is_whitespace) {
            return candidate.to_lowercase();
        }
    }
    String::new()
}

fn sender_preview(raw: String, address: Option<String>, name: Option<String>) -> String {
    let addr = address
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&raw)
        .trim();
    if let Some(name) = name.filter(|s| !s.is_empty()) {
        let bare = bare_address(addr);
        if !bare.is_empty() {
            return format!("{name} <{bare}>");
        }
    }
    raw
}

fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    let from = sender_preview(row.get(4)?, row.get(5)?, row.get(6)?);
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "accountId": row.get::<_, String>(1)?,
        "folderId": row.get::<_, String>(2)?,
        "subject": row.get::<_, String>(3)?,
        "from": from,
        "date": row.get::<_, String>(7)?,
        "unread": row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
        "hasBody": row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
        "threadId": row.get::<_, Option<String>>(10)?,
        "snippet": row.get::<_, Option<String>>(11)?.unwrap_or_default(),
        "listSortTs": row.get::<_, i64>(12)?,
    }))
}

fn read_full_email(
    db: &Connection,
    account_id: Option<&str>,
    email_id: &str,
) -> Result<Option<Value>, Value> {
    let mut stmt = db
        .prepare(
            "SELECT id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                    date_iso, unread, has_body, body_complete, body_warning, thread_id, snippet,
                    list_sort_ts, text_body, html_body, to_json, cc_json, bcc_json,
                    attachments_json, is_draft, draft_pending, rfc_message_id, in_reply_to
             FROM main.messages
             WHERE id COLLATE BINARY = ?1 AND (?2 IS NULL OR account_id COLLATE BINARY = ?2)",
        )
        .map_err(|_| error_envelope("mail_db", "Message query failed."))?;
    let mut rows = stmt
        .query(params![email_id, account_id])
        .map_err(|_| error_envelope("mail_db", "Message query failed."))?;
    let Some(row) = rows
        .next()
        .map_err(|_| error_envelope("mail_db", "Message query failed."))?
    else {
        return Ok(None);
    };
    let subject: String = row.get(3).unwrap_or_default();
    let from_raw: String = row.get(4).unwrap_or_default();
    let from_addr: Option<String> = row.get(5).unwrap_or(None);
    let from_name: Option<String> = row.get(6).unwrap_or(None);
    let text_body: Option<String> = row.get(15).unwrap_or(None);
    let html_body: Option<String> = row.get(16).unwrap_or(None);
    let attachments_json: String = row.get(20).unwrap_or_else(|_| "[]".into());
    let attachments: Value = serde_json::from_str(&attachments_json).unwrap_or_else(|_| json!([]));
    let to: Value = serde_json::from_str(&row.get::<_, String>(17).unwrap_or_else(|_| "[]".into()))
        .unwrap_or_else(|_| json!([]));
    let cc: Value = serde_json::from_str(&row.get::<_, String>(18).unwrap_or_else(|_| "[]".into()))
        .unwrap_or_else(|_| json!([]));
    let bcc: Value =
        serde_json::from_str(&row.get::<_, String>(19).unwrap_or_else(|_| "[]".into()))
            .unwrap_or_else(|_| json!([]));
    let is_draft = row.get::<_, i64>(21).unwrap_or(0) != 0;
    let draft_pending = row.get::<_, i64>(22).unwrap_or(0) != 0;
    let mut revision = String::with_capacity(64);
    for byte in Sha256::digest(format!(
        "{}:{}:{}",
        email_id,
        subject,
        text_body.as_deref().unwrap_or_default()
    )) {
        let _ = write!(revision, "{byte:02x}");
    }
    Ok(Some(json!({
        "id": row.get::<_, String>(0).unwrap_or_default(),
        "accountId": row.get::<_, String>(1).unwrap_or_default(),
        "folderId": row.get::<_, String>(2).unwrap_or_default(),
        "subject": subject,
        "from": sender_preview(from_raw, from_addr.clone(), from_name.clone()),
        "fromAddress": from_addr,
        "fromDisplayName": from_name,
        "date": row.get::<_, String>(7).unwrap_or_default(),
        "unread": row.get::<_, i64>(8).unwrap_or(0) != 0,
        "hasBody": row.get::<_, i64>(9).unwrap_or(0) != 0,
        "bodyComplete": row.get::<_, i64>(10).unwrap_or(0) != 0,
        "bodyWarning": row.get::<_, Option<String>>(11).unwrap_or(None).unwrap_or_default(),
        "threadId": row.get::<_, Option<String>>(12).unwrap_or(None),
        "snippet": row.get::<_, Option<String>>(13).unwrap_or(None).unwrap_or_default(),
        "listSortTs": row.get::<_, i64>(14).unwrap_or(0),
        "textBody": text_body,
        "htmlBody": html_body,
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "attachments": attachments,
        "hasAttachments": attachments.as_array().is_some_and(|a| !a.is_empty()),
        "isDraft": is_draft,
        "draftPending": draft_pending,
        "draftRevision": revision,
        "messageId": row.get::<_, Option<String>>(23).unwrap_or(None),
        "inReplyTo": row.get::<_, Option<String>>(24).unwrap_or(None),
        "bodyEpoch": 0,
    })))
}

fn read_thread(db: &Connection, account_id: &str, thread_id: &str) -> Result<Vec<Value>, Value> {
    let mut stmt = db
        .prepare(
            "SELECT id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                    date_iso, unread, has_body, thread_id, snippet, list_sort_ts
             FROM main.messages
             WHERE account_id COLLATE BINARY = ?1 AND thread_id COLLATE BINARY = ?2
             ORDER BY list_sort_ts ASC, id COLLATE BINARY ASC",
        )
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?;
    let rows = stmt
        .query_map(params![account_id, thread_id], map_summary_row)
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| error_envelope("mail_db", "Thread query failed."))?;
    Ok(rows)
}

fn read_receipt_email(
    db: &Connection,
    account_id: &str,
    email_id: &str,
) -> Result<document::Email, Value> {
    let email = read_full_email(db, Some(account_id), email_id)?.ok_or_else(|| {
        error_envelope("email-gone", "That message is no longer in this mailbox.")
    })?;
    Ok(document::Email {
        subject: email["subject"].as_str().map(str::to_owned),
        from_address: email["fromAddress"]
            .as_str()
            .or_else(|| email["from"].as_str())
            .map(str::to_owned),
        date: email["date"].as_str().map(str::to_owned),
        html_body: email["htmlBody"].as_str().map(str::to_owned),
        text_body: email["textBody"].as_str().map(str::to_owned),
        has_body: email["hasBody"] == true,
        body_complete: email["bodyComplete"] == true,
        body_warning: email["bodyWarning"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        encoding_warning: None,
    })
}

fn decode_basic_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let Some(semi) = after.find(';').filter(|&pos| pos <= 16) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{00a0}'),
            _ if entity.starts_with('#') => {
                let code = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    entity[1..].parse::<u32>().ok()
                };
                code.and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

fn find_tag_end(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut quote: Option<u8> = None;
    let mut after_eq = false;
    for (idx, &byte) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if byte == q {
                quote = None;
            }
            continue;
        }
        match byte {
            b'>' => return Some(idx),
            b'=' => after_eq = true,
            b if b.is_ascii_whitespace() => {}
            b'"' | b'\'' if after_eq => {
                quote = Some(byte);
                after_eq = false;
            }
            _ => after_eq = false,
        }
    }
    None
}

fn parse_tag_attributes(raw_attrs: &str) -> (bool, Option<String>, Option<String>, Option<String>) {
    let bytes = raw_attrs.as_bytes();
    let mut idx = 0;
    let mut hidden = false;
    let mut style = None;
    let mut colspan = None;
    let mut rowspan = None;

    while idx < bytes.len() {
        let iter_start = idx;
        while idx < bytes.len()
            && (bytes[idx].is_ascii_whitespace() || matches!(bytes[idx], b'/' | b'>'))
        {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let name_start = idx;
        while idx < bytes.len()
            && !bytes[idx].is_ascii_whitespace()
            && !matches!(bytes[idx], b'=' | b'/' | b'>')
        {
            idx += 1;
        }
        let name = raw_attrs[name_start..idx].to_ascii_lowercase();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let value = if idx < bytes.len() && bytes[idx] == b'=' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx < bytes.len() && matches!(bytes[idx], b'"' | b'\'') {
                let q = bytes[idx];
                idx += 1;
                let val_start = idx;
                while idx < bytes.len() && bytes[idx] != q {
                    idx += 1;
                }
                let val = raw_attrs[val_start..idx].to_owned();
                if idx < bytes.len() {
                    idx += 1;
                }
                Some(decode_basic_entities(&val))
            } else {
                let val_start = idx;
                while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() && bytes[idx] != b'>' {
                    idx += 1;
                }
                Some(decode_basic_entities(&raw_attrs[val_start..idx]))
            }
        } else {
            None
        };
        match name.as_str() {
            "hidden" => hidden = true,
            "style" if style.is_none() => style = value,
            "colspan" if colspan.is_none() => colspan = value,
            "rowspan" if rowspan.is_none() => rowspan = value,
            _ => {}
        }
        if idx == iter_start {
            idx += 1;
        }
    }
    (hidden, style, colspan, rowspan)
}

fn find_rawtext_close(rest: &str, tag: &str) -> Option<(usize, usize)> {
    let bytes = rest.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut pos = 0;
    while pos + 2 + tag_bytes.len() <= bytes.len() {
        let Some(rel_lt) = rest[pos..].find('<') else {
            break;
        };
        let lt = pos + rel_lt;
        if lt + 2 + tag_bytes.len() <= bytes.len()
            && bytes[lt + 1] == b'/'
            && bytes[lt + 2..lt + 2 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let after_name = lt + 2 + tag_bytes.len();
            if after_name < bytes.len()
                && (bytes[after_name] == b'>' || bytes[after_name].is_ascii_whitespace())
            {
                if let Some(rel_gt) = rest[after_name..].find('>') {
                    return Some((lt, after_name + rel_gt + 1));
                }
            }
        }
        pos = lt + 1;
    }
    None
}

fn close_open_tag(events: &mut Vec<document::HtmlEvent>, open_stack: &mut Vec<String>, tag: &str) {
    let Some(pos) = open_stack.iter().rposition(|open| open == tag) else {
        return;
    };
    while open_stack.len() > pos {
        let popped = open_stack.pop().expect("non-empty stack");
        events.push(document::HtmlEvent::Close { tag: popped });
    }
}

fn tokenize_simple_html(html: &str) -> Vec<document::HtmlEvent> {
    let mut events = Vec::new();
    let mut open_stack = Vec::new();
    let mut cursor = 0;
    while cursor < html.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            events.push(document::HtmlEvent::Text {
                text: decode_basic_entities(&html[cursor..]),
            });
            break;
        };
        if rel_lt > 0 {
            events.push(document::HtmlEvent::Text {
                text: decode_basic_entities(&html[cursor..cursor + rel_lt]),
            });
        }
        let lt = cursor + rel_lt;
        let after_lt = &html[lt + 1..];
        if let Some(comment_body) = after_lt.strip_prefix("!--") {
            if let Some(end_comment) = comment_body.find("-->") {
                cursor = lt + 4 + end_comment + 3;
                continue;
            }
            break;
        }
        if after_lt.starts_with('!') || after_lt.starts_with('?') {
            let Some(rel_gt) = after_lt.find('>') else {
                break;
            };
            cursor = lt + 1 + rel_gt + 1;
            continue;
        }
        let first_byte = after_lt.as_bytes().first().copied();
        if !first_byte.is_some_and(|b| b == b'/' || b.is_ascii_alphabetic()) {
            events.push(document::HtmlEvent::Text {
                text: "<".to_owned(),
            });
            cursor = lt + 1;
            continue;
        }
        if let Some(after_slash) = after_lt.strip_prefix('/') {
            let Some(rel_gt) = after_slash.find('>') else {
                break;
            };
            let tag = after_slash[..rel_gt]
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            cursor = lt + 2 + rel_gt + 1;
            if !tag.is_empty() {
                close_open_tag(&mut events, &mut open_stack, &tag);
            }
            continue;
        }
        let Some(rel_gt) = find_tag_end(after_lt) else {
            break;
        };
        let raw_tag = after_lt[..rel_gt].trim();
        cursor = lt + 1 + rel_gt + 1;
        let self_closing = raw_tag.ends_with('/');
        let raw_tag = raw_tag.trim_end_matches('/').trim();
        let name_end = raw_tag
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(raw_tag.len());
        let tag = raw_tag[..name_end].to_ascii_lowercase();
        if tag.is_empty() || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            continue;
        }
        let attrs_slice = raw_tag[name_end..].trim();
        let (hidden, style, colspan, rowspan) = parse_tag_attributes(attrs_slice);
        events.push(document::HtmlEvent::Open {
            tag: tag.clone(),
            hidden,
            style,
            colspan,
            rowspan,
        });
        let void_tag = matches!(
            tag.as_str(),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "param"
                | "source"
                | "track"
                | "wbr"
        );
        if self_closing || void_tag {
            events.push(document::HtmlEvent::Close { tag });
            continue;
        }
        let raw_text_tag = matches!(
            tag.as_str(),
            "script" | "style" | "xmp" | "textarea" | "title" | "noembed" | "noframes" | "noscript"
        );
        if raw_text_tag {
            let rest = &html[cursor..];
            if let Some((text_end, close_end)) = find_rawtext_close(rest, &tag) {
                if text_end > 0 {
                    events.push(document::HtmlEvent::Text {
                        text: rest[..text_end].to_owned(),
                    });
                }
                events.push(document::HtmlEvent::Close { tag });
                cursor += close_end;
            } else {
                if !rest.is_empty() {
                    events.push(document::HtmlEvent::Text {
                        text: rest.to_owned(),
                    });
                }
                events.push(document::HtmlEvent::Close { tag });
                cursor = html.len();
            }
            continue;
        }
        open_stack.push(tag);
    }
    while let Some(tag) = open_stack.pop() {
        events.push(document::HtmlEvent::Close { tag });
    }
    events
}

fn parse_date_bounds(
    date_from: Option<&str>,
    date_through: Option<&str>,
) -> Result<(Option<String>, Option<String>), Value> {
    fn parse_ymd(value: &str) -> Result<(i32, u32, u32), Value> {
        let parts: Vec<&str> = value.split('-').collect();
        if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
            return Err(error_envelope("search_date", "Enter a valid search date."));
        }
        let year = parts[0]
            .parse::<i32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        let month = parts[1]
            .parse::<u32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        let day = parts[2]
            .parse::<u32>()
            .map_err(|_| error_envelope("search_date", "Enter a valid search date."))?;
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return Err(error_envelope("search_date", "Enter a valid search date."));
        }
        let max_day = match month {
            4 | 6 | 9 | 11 => 30,
            2 => {
                let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
                if leap {
                    29
                } else {
                    28
                }
            }
            _ => 31,
        };
        if day > max_day {
            return Err(error_envelope("search_date", "Enter a valid search date."));
        }
        Ok((year, month, day))
    }

    let from = match date_from.filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_ymd(raw)?),
        None => None,
    };
    let through = match date_through.filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_ymd(raw)?),
        None => None,
    };
    if let (Some(f), Some(t)) = (from, through) {
        if f > t {
            return Err(error_envelope(
                "search_date",
                "Start date must be on or before end date.",
            ));
        }
    }
    let from_iso = from.map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}T00:00:00.000Z"));
    let before_iso = through.map(|(y, m, d)| {
        let max_day = match m {
            4 | 6 | 9 | 11 => 30,
            2 => {
                let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
                if leap {
                    29
                } else {
                    28
                }
            }
            _ => 31,
        };
        let (ny, nm, nd) = if d < max_day {
            (y, m, d + 1)
        } else if m < 12 {
            (y, m + 1, 1)
        } else {
            (y + 1, 1, 1)
        };
        format!("{ny:04}-{nm:02}-{nd:02}T00:00:00.000Z")
    });
    Ok((from_iso, before_iso))
}

fn window_boot_read(channel: &str) -> bool {
    matches!(
        channel,
        "mail:listAccounts"
            | "config:getTheme"
            | "morrow:configGetAccent"
            | "morrow:configGetAiWriteAutoOpenOnReply"
            | "morrow:configGetAutoLoadRemoteImages"
            | "morrow:configGetCompactMessageList"
            | "morrow:configGetComposeQuoteWidth"
            | "morrow:configGetDateFormat"
            | "morrow:configGetDefaultScheduleDelayMinutes"
            | "morrow:configGetLayoutPanes"
            | "morrow:configGetMailNotificationPreview"
            | "morrow:configGetMailNotificationsEnabled"
            | "morrow:configGetMarkReadCompletesAgentTodos"
            | "morrow:configGetShowFolderChips"
            | "morrow:configGetSidebarAccountFoldersExpanded"
            | "morrow:configGetSidebarCollapsedFolders"
            | "morrow:configGetSidebarGmailFoldersExpanded"
            | "morrow:configGetSidebarOutlookFoldersExpanded"
            | "morrow:configGetSyncHorizonDays"
            | "morrow:configGetTimeFormat"
            | "morrow:configGetTranslateTargetLanguage"
            | "morrow:configGetUndoSendDelaySeconds"
    )
}

fn setting_get_key(channel: &str) -> Option<&'static str> {
    Some(match channel {
        "config:getTheme" => "theme",
        "morrow:configGetAccent" => "accent",
        "morrow:configGetTimeFormat" => "timeFormat",
        "morrow:configGetDateFormat" => "dateFormat",
        "morrow:configGetTranslateTargetLanguage" => "translateTargetLanguage",
        "morrow:configGetConversationViewEnabled" => "conversationView",
        "morrow:configGetAutoLoadRemoteImages" => "remoteImages",
        "morrow:configGetUndoSendDelaySeconds" => "undoSendDelaySeconds",
        "morrow:configGetSnoozeEffective" => "snooze",
        "morrow:configGetAiWriteAutoOpenOnReply" => "aiWriteAutoOpenOnReply",
        "morrow:configGetMarkReadCompletesAgentTodos" => "markReadCompletesAgentTodos",
        "morrow:configGetShowFolderChips" => "showFolderChips",
        "morrow:configGetSidebarGmailFoldersExpanded" => "sidebarGmailFoldersExpanded",
        "morrow:configGetSidebarOutlookFoldersExpanded" => "sidebarOutlookFoldersExpanded",
        "morrow:configGetSidebarCollapsedFolders" => "sidebarCollapsedFolders",
        "morrow:configGetSidebarAccountFoldersExpanded" => "sidebarAccountFoldersExpanded",
        "morrow:configGetComposeQuoteWidth" => "composeQuoteWidth",
        "emailBrain:getComposeSettings" => "brainCompose",
        "morrow:configGetBrainRefreshCadence" => "brainRefreshCadence",
        "morrow:configGetSyncHorizonDays" => "syncHorizonDays",
        "morrow:configGetCompactMessageList" => "compactMessageList",
        "morrow:configGetMailNotificationsEnabled" => "mailNotificationsEnabled",
        "morrow:configGetMailNotificationPreview" => "mailNotificationPreview",
        "morrow:configGetDefaultScheduleDelayMinutes" => "defaultScheduleDelayMinutes",
        "morrow:configGetLayoutPanes" => "layoutPanes",
        "morrow:configGetMailView" => "mailView",
        "morrow:configGetMailColumnOrder" => "mailColumnOrder",
        "morrow:configGetMailHiddenColumns" => "mailHiddenColumns",
        "morrow:configGetMailColumnWidths" => "mailColumnWidths",
        "morrow:configGetOnboarding" => "onboarding",
        "morrow:configGetChangelogSeen" => "changelogSeen",
        _ => return None,
    })
}

fn setting_set_key(channel: &str) -> Option<&'static str> {
    Some(match channel {
        "config:setTheme" => "theme",
        "morrow:configSetAccent" => "accent",
        "morrow:configSetTimeFormat" => "timeFormat",
        "morrow:configSetDateFormat" => "dateFormat",
        "morrow:configSetTranslateTargetLanguage" => "translateTargetLanguage",
        "morrow:configSetConversationViewEnabled" => "conversationView",
        "morrow:configSetAutoLoadRemoteImages" => "remoteImages",
        "morrow:configSetUndoSendDelaySeconds" => "undoSendDelaySeconds",
        "morrow:configSetSnoozeEffective" => "snooze",
        "morrow:configSetAiWriteAutoOpenOnReply" => "aiWriteAutoOpenOnReply",
        "morrow:configSetMarkReadCompletesAgentTodos" => "markReadCompletesAgentTodos",
        "morrow:configSetShowFolderChips" => "showFolderChips",
        "morrow:configSetSidebarGmailFoldersExpanded" => "sidebarGmailFoldersExpanded",
        "morrow:configSetSidebarOutlookFoldersExpanded" => "sidebarOutlookFoldersExpanded",
        "morrow:configSetSidebarCollapsedFolders" => "sidebarCollapsedFolders",
        "morrow:configSetSidebarAccountFoldersExpanded" => "sidebarAccountFoldersExpanded",
        "morrow:configSetComposeQuoteWidth" => "composeQuoteWidth",
        "emailBrain:saveComposeSettings" => "brainCompose",
        "morrow:configSetBrainRefreshCadence" => "brainRefreshCadence",
        "morrow:configSetSyncHorizonDays" => "syncHorizonDays",
        "morrow:configSetCompactMessageList" => "compactMessageList",
        "morrow:configSetMailNotificationsEnabled" => "mailNotificationsEnabled",
        "morrow:configSetMailNotificationPreview" => "mailNotificationPreview",
        "morrow:configSetDefaultScheduleDelayMinutes" => "defaultScheduleDelayMinutes",
        "morrow:configSetLayoutPanes" => "layoutPanes",
        "morrow:configSetMailView" => "mailView",
        "morrow:configSetMailColumnOrder" => "mailColumnOrder",
        "morrow:configSetMailHiddenColumns" => "mailHiddenColumns",
        "morrow:configSetMailColumnWidths" => "mailColumnWidths",
        "morrow:configSetOnboarding" => "onboarding",
        "morrow:configSetChangelogSeen" => "changelogSeen",
        _ => return None,
    })
}

fn validate_setting_value(
    key: &str,
    payload: &Value,
    current: &Value,
) -> Result<Value, &'static str> {
    let int_in = |v: &Value, min: i64, max: i64| {
        v.as_i64()
            .filter(|&n| v.as_f64().is_some_and(|f| f.fract() == 0.0) && (min..=max).contains(&n))
    };
    match key {
        "theme" => {
            let text = payload.as_str().map(|s| s.trim().to_ascii_lowercase());
            match text.as_deref() {
                Some("light") => Ok(json!("light")),
                Some("dark") => Ok(json!("dark")),
                _ => Err("Theme must be light or dark"),
            }
        }
        "accent" => {
            let text = payload.as_str().map(str::trim).unwrap_or_default();
            if text.len() == 7 && text.starts_with('#') && text.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit) {
                Ok(json!(text.to_ascii_uppercase()))
            } else {
                Err("Accent must be a #RRGGBB color")
            }
        }
        "timeFormat" => match payload.as_str().map(str::trim) {
            Some(v @ ("system" | "12h" | "24h")) => Ok(json!(v)),
            _ => Err("Time format must be system, 12h, or 24h"),
        },
        "dateFormat" => match payload.as_str().map(str::trim) {
            Some(v @ ("system" | "dd/mm/yyyy" | "dd/mmmm/yyyy" | "mm/dd/yyyy" | "yyyy-mm-dd" | "d mmm yyyy")) => {
                Ok(json!(v))
            }
            _ => Err("Date format must be system, dd/mm/yyyy, dd/mmmm/yyyy, mm/dd/yyyy, yyyy-mm-dd, or d mmm yyyy"),
        },
        "translateTargetLanguage" => language(payload.as_str(), false).map(|lang| json!(lang.code())),
        "undoSendDelaySeconds" => int_in(payload, 0, 30)
            .map(|n| json!(n))
            .ok_or("Undo send delay must be 0 to 30 seconds"),
        "composeQuoteWidth" => int_in(payload, 220, 720)
            .map(|n| json!(n))
            .ok_or("Quote pane width must be 220 to 720"),
        "syncHorizonDays" => match payload.as_i64() {
            Some(n @ (0 | 180 | 365)) => Ok(json!(n)),
            _ => Err("Sync history must be 180 days, 365 days, or All"),
        },
        "defaultScheduleDelayMinutes" => int_in(payload, 0, 10080)
            .map(|n| json!(n))
            .ok_or("Default schedule delay must be 0 to 10080 minutes"),
        "layoutPanes" => {
            let obj = payload
                .as_object()
                .ok_or("Layout panes must be folder, list, and reading widths")?;
            let folders = obj.get("folders").and_then(|v| int_in(v, 140, 1600));
            let list = obj.get("list").and_then(|v| int_in(v, 200, 2000));
            let reading = obj.get("reading").and_then(|v| int_in(v, 0, 4000));
            match (folders, list, reading) {
                (Some(f), Some(l), Some(r)) => Ok(json!({ "folders": f, "list": l, "reading": r })),
                _ => Err("Layout panes must be folder, list, and reading widths"),
            }
        }
        "mailView" => {
            let obj = payload
                .as_object()
                .ok_or("Mail view must use right, bottom, or window and a list height from 200 to 1600")?;
            let layout = obj.get("layout").and_then(Value::as_str).filter(|s| matches!(*s, "right" | "bottom" | "window"));
            let list_height = obj.get("listHeight").and_then(|v| int_in(v, 200, 1600));
            match (layout, list_height) {
                (Some(l), Some(h)) => Ok(json!({ "layout": l, "listHeight": h })),
                _ => Err("Mail view must use right, bottom, or window and a list height from 200 to 1600"),
            }
        }
        "mailNotificationPreview" => match payload.as_str() {
            Some(v @ ("hidden" | "sender" | "message")) => Ok(json!(v)),
            _ => Err("Notification preview must be hidden, sender, or message"),
        },
        "changelogSeen" => {
            let text = payload.as_str().map(str::trim).unwrap_or_default();
            if is_changelog_semver(text) {
                Ok(json!(text))
            } else {
                Err("Changelog version must look like 1.2.3")
            }
        }
        "onboarding" => {
            if payload.is_null() {
                return Ok(Value::Null);
            }
            let obj = payload.as_object().ok_or("Invalid setup guide progress")?;
            let status = obj.get("status").and_then(Value::as_str).filter(|s| matches!(*s, "active" | "later" | "done" | "existing"));
            let step = obj.get("step").and_then(|v| int_in(v, 0, 5));
            match (status, step) {
                (Some(s), Some(st)) => {
                    let account_id = obj.get("accountId").and_then(Value::as_str).unwrap_or_default();
                    let units: Vec<u16> = account_id.encode_utf16().take(256).collect();
                    Ok(json!({ "status": s, "step": st, "accountId": String::from_utf16_lossy(&units) }))
                }
                _ => Err("Invalid setup guide progress"),
            }
        }
        "brainRefreshCadence" => match payload.as_str() {
            Some(v @ ("manual" | "daily" | "weekly")) => Ok(json!(v)),
            _ => Err("Expected on or off"),
        },
        "sidebarAccountFoldersExpanded" => {
            let mut merged = current.as_object().cloned().unwrap_or_default();
            if let Some(obj) = payload.as_object() {
                if let (Some(account_id), Some(expanded)) = (
                    obj.get("accountId").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
                    obj.get("expanded").and_then(Value::as_bool),
                ) {
                    merged.insert(account_id.to_owned(), json!(expanded));
                    return Ok(Value::Object(merged));
                }
                for (k, v) in obj {
                    if let Some(b) = v.as_bool() {
                        merged.insert(k.trim().to_owned(), json!(b));
                    }
                }
                return Ok(Value::Object(merged));
            }
            Err("Expected on or off")
        }
        "sidebarCollapsedFolders" | "brainCompose" => {
            if payload.is_object() {
                Ok(payload.clone())
            } else {
                Err("Expected on or off")
            }
        }
        "mailColumnOrder" | "mailHiddenColumns" => {
            if payload.is_array() {
                Ok(payload.clone())
            } else {
                Err("Expected on or off")
            }
        }
        "mailColumnWidths" => {
            if payload.is_object() {
                Ok(payload.clone())
            } else {
                Err("Expected on or off")
            }
        }
        _ => payload.as_bool().map(|b| json!(b)).ok_or("Expected on or off"),
    }
}

fn is_changelog_semver(text: &str) -> bool {
    if text.is_empty() || text.len() > 32 {
        return false;
    }
    let (core, suffix) = match text.find(['-', '+']) {
        Some(idx) => (&text[..idx], Some(&text[idx + 1..])),
        None => (text, None),
    };
    if let Some(suffix) = suffix {
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        {
            return false;
        }
    }
    let mut parts = core.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(major), Some(minor), Some(patch), None)
            if !major.is_empty()
                && !minor.is_empty()
                && !patch.is_empty()
                && [major, minor, patch]
                    .iter()
                    .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    )
}

fn now_timestamp_label() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("epoch-{secs}")
}

fn read_bounded_journal_json(journal_path: &Path) -> Option<(SystemTime, Value)> {
    use rustix::fs::{open, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    let meta = fs::symlink_metadata(journal_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    if meta.len() == 0 || meta.len() > MAX_JOURNAL_BYTES {
        return None;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(open(journal_path, flags, Mode::empty()).ok()?);
    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() || fd_meta.nlink() != 1 || fd_meta.len() > MAX_JOURNAL_BYTES {
        return None;
    }
    let modified = fd_meta.modified().unwrap_or(UNIX_EPOCH);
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

fn scan_startup_update_journals(base_dir: &Path) -> Option<String> {
    let canon_base = fs::canonicalize(base_dir).ok()?;
    let entries = fs::read_dir(&canon_base).ok()?;
    let mut records: Vec<(SystemTime, PathBuf, Value)> = Vec::new();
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
        if let Some((modified, journal)) = read_bounded_journal_json(&staging.join("journal.json")) {
            records.push((modified, staging, journal));
        }
    }
    records.sort_by_key(|a| std::cmp::Reverse(a.0));
    let (_, staging, journal) = records.into_iter().next()?;
    let state = journal["state"].as_str().unwrap_or_default();
    if state == "swapping" {
        let target_str = journal["target"].as_str().unwrap_or_default();
        let target_path = Path::new(target_str);
        let valid_target = target_path.parent() == Some(canon_base.as_path())
            && target_path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| {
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
            match recover_interrupted_swap(target_path, &staging, "darwin") {
                Ok(outcome) if outcome.status == ExecutionStatus::RecoveredRollback => {
                    return Some(format!(
                        "Recovered interrupted update swap (version {}) from {}.",
                        outcome.version,
                        staging.display()
                    ));
                }
                Ok(outcome) => {
                    return Some(format!(
                        "Update recovery checked ({:?}) at {}.",
                        outcome.status,
                        staging.display()
                    ));
                }
                Err(err) => {
                    return Some(format!(
                        "An update transaction needs review (swapping). Recovery files are retained at {}. ({err})",
                        staging.display()
                    ));
                }
            }
        }
        return Some(format!(
            "An update transaction needs review (swapping). Recovery files are retained at {}.",
            staging.display()
        ));
    }
    if matches!(
        state,
        "failed" | "recovery-required" | "installing" | "staging" | "rolled-back"
    ) {
        return Some(format!(
            "An update transaction needs review ({state}). Recovery files are retained at {}.",
            staging.display()
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_profile() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap()
    }

    fn seed_synthetic_db(dir: &Path) {
        let db = Connection::open(dir.join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, '01234567-89ab-cdef-0123-456789abcdef', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('syn-1', 'Archive', 'Archive', 'archive');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
               from_addr TEXT, from_address TEXT, from_display_name TEXT,
               date_iso TEXT, date_source TEXT, list_sort_ts INTEGER, unread INTEGER,
               has_body INTEGER, body_complete INTEGER, body_warning TEXT,
               thread_id TEXT, snippet TEXT, text_body TEXT, html_body TEXT,
               to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
               is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
             );
             CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
             INSERT INTO messages VALUES (
               'm-1', 'syn-1', 'INBOX', 'Quarterly Invoice', 'sender@example.invalid', 'sender@example.invalid', 'Alice',
               '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
               'thr-1', 'Invoice attached', 'Please review invoice #42.', '<p>Please review invoice #42.</p>',
               '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<m1@example.invalid>', NULL
             );
             INSERT INTO messages VALUES (
               'm-null', 'syn-1', 'Archive', 'Nullable Flags', 'sender@example.invalid', 'sender@example.invalid', 'Alice',
               '2026-07-09T10:00:00Z', 'header', 1783591200000, NULL, NULL, 0, '',
               'thr-2', NULL, NULL, NULL,
               '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<mnull@example.invalid>', NULL
             );
             INSERT INTO message_fts VALUES ('quarterly', 'm-1', 'subject');
             INSERT INTO message_fts VALUES ('invoice', 'm-1', 'subject');
             INSERT INTO message_fts VALUES ('42', 'm-1', 'body');",
        )
        .unwrap();
    }

    #[test]
    fn settings_window_state_sqlite_fts_compose_assist_and_receipt_pdf_work_in_isolated_profile() {
        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let mut live = LiveProfile::new(dir.path().to_owned()).unwrap();

        // Settings read/write + strict error rejection
        let set_theme = live.reply(
            Window::Main,
            &json!({ "channel": "config:setTheme", "payload": "dark" }),
        );
        assert_eq!(set_theme["value"], "dark");
        let bad_theme = live.reply(
            Window::Main,
            &json!({ "channel": "config:setTheme", "payload": "neon" }),
        );
        assert_eq!(bad_theme["error"], "Theme must be light or dark");
        let bad_changelog = live.reply(
            Window::Main,
            &json!({ "channel": "morrow:configSetChangelogSeen", "payload": "1.2" }),
        );
        assert_eq!(
            bad_changelog["error"],
            "Changelog version must look like 1.2.3"
        );
        let bad_changelog_dash = live.reply(
            Window::Main,
            &json!({ "channel": "morrow:configSetChangelogSeen", "payload": "1.2.3-" }),
        );
        assert_eq!(
            bad_changelog_dash["error"],
            "Changelog version must look like 1.2.3"
        );
        let ok_changelog = live.reply(
            Window::Main,
            &json!({ "channel": "morrow:configSetChangelogSeen", "payload": "1.2.3-rc.1" }),
        );
        assert_eq!(ok_changelog["value"], "1.2.3-rc.1");
        let reader_denied = live.reply(
            Window::Reader,
            &json!({ "channel": "config:setTheme", "payload": "light" }),
        );
        assert_eq!(reader_denied["error"], "Reader is closed");

        // Window state persistence + placement
        let saved_shell = live.save_window_state(
            WindowKind::Main,
            &json!({ "x": 120, "y": 90, "width": 1024, "height": 700 }),
        );
        assert_eq!(saved_shell["value"]["width"], json!(1024.0));
        let placed = live.place_window(
            WindowKind::Main,
            1160.0,
            760.0,
            &json!([{ "workArea": { "x": 0, "y": 0, "width": 1440, "height": 900 } }]),
        );
        assert_eq!(placed["value"]["bounds"]["width"], json!(1024.0));
        assert_eq!(placed["value"]["bounds"]["x"], json!(120.0));

        // SQLite FTS search & list
        let listed = live.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "INBOX" } }),
        );
        assert_eq!(listed["value"]["success"], true);
        assert_eq!(listed["value"]["data"]["emails"][0]["id"], "m-1");
        let archive = live.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "Archive" } }),
        );
        assert_eq!(archive["value"]["success"], true);
        assert_eq!(archive["value"]["data"]["emails"][0]["id"], "m-null");
        assert_eq!(archive["value"]["data"]["emails"][0]["unread"], false);
        assert_eq!(archive["value"]["data"]["emails"][0]["hasBody"], false);

        let searched = live.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": {
                "query": "invoice", "accountId": "syn-1", "filterToMe": true,
                "dateFrom": "2026-07-01", "dateThrough": "2026-07-31"
            } }),
        );
        assert_eq!(searched["value"]["success"], true);
        assert_eq!(searched["value"]["data"][0]["id"], "m-1");

        let bad_scope = live.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": { "query": "invoice", "accountId": "missing" } }),
        );
        assert_eq!(bad_scope["value"]["success"], false);
        assert_eq!(bad_scope["value"]["error"]["code"], "search_scope");

        // Compose-assist validation & cancellation
        let bad_draft = live.reply(
            Window::Main,
            &json!({ "channel": "aiDraftWrite:start", "payload": { "reqId": "d1", "body": { "mode": "reply" } } }),
        );
        assert_eq!(bad_draft["value"]["success"], false);
        assert_eq!(bad_draft["value"]["error"]["code"], "invalid-draft-body");

        let ok_draft = live.reply(
            Window::Main,
            &json!({ "channel": "aiDraftWrite:start", "payload": { "reqId": "d2", "body": { "mode": "custom", "user_prompt": "Follow up" } } }),
        );
        assert_eq!(ok_draft["value"]["success"], true);
        let cancel_draft = live.reply(
            Window::Main,
            &json!({ "channel": "aiDraftWrite:cancel", "payload": { "reqId": "d2" } }),
        );
        assert_eq!(cancel_draft["value"]["success"], true);
        assert_eq!(cancel_draft["value"]["cancelled"], true);

        // Receipt PDF document & preview state
        let html = live.prepare_receipt_pdf("syn-1", "m-1", "plain");
        assert!(html["value"]["html"]
            .as_str()
            .unwrap()
            .contains("Quarterly Invoice"));
        let preview = live.start_receipt_preview(1024);
        assert!(preview["value"]["id"].as_u64().is_some());
        assert_eq!(
            live.reply_receipt_pdf("receipt-pdf:bytes")["pdfAction"],
            "receipt-pdf:bytes"
        );
        assert_eq!(live.reply_receipt_pdf("receipt-pdf:ready")["ready"], true);
        assert_eq!(
            live.reply_receipt_pdf("receipt-pdf:cancel")["pdfAction"],
            "receipt-pdf:cancel"
        );

        // Reader seed isolation & host-derived copyLocalMessageLink proof
        let opened_reader = live.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "syn-1", "messageId": "m-1" } }),
        );
        assert_eq!(opened_reader["openReader"], true);
        assert_eq!(opened_reader["readerTarget"]["accountId"], "syn-1");
        assert_eq!(opened_reader["readerTarget"]["messageId"], "m-1");

        let reader_same = live.reply(
            Window::Reader,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "syn-1", "emailId": "m-1" } }),
        );
        assert_eq!(reader_same["value"]["success"], true);
        assert_eq!(reader_same["value"]["data"]["isThread"], false);
        assert_eq!(reader_same["value"]["data"]["threadMessages"], json!([]));

        let reader_cross_summary = live.reply(
            Window::Reader,
            &json!({ "channel": "mail:prepareSummary", "payload": { "reqId": "s-x", "accountId": "syn-1", "emailId": "m-2", "bodyEpoch": 0 } }),
        );
        assert_eq!(reader_cross_summary["error"], "Unknown message");

        let reader_cross_link = live.reply(
            Window::Reader,
            &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": "m-2" } }),
        );
        assert_eq!(reader_cross_link["error"], "Unknown message");

        let spoofed_link = live.reply(
            Window::Reader,
            &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": "m-1", "proof": "a1".repeat(32) } }),
        );
        assert_eq!(spoofed_link["value"]["ok"], false);

        let host_link = live.reply(
            Window::Reader,
            &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 0 } }),
        );
        assert_eq!(host_link["value"], json!({ "ok": true }));
        assert!(host_link["clipboardText"]
            .as_str()
            .is_some_and(|link| link.starts_with(local_link::PREFIX)));
        live.close_reader();

        // Credential boundary stays closed
        let oauth = live.reply(
            Window::Main,
            &json!({ "channel": "mail:connectImapSmtp", "payload": {} }),
        );
        assert_eq!(oauth["error"], "Unsupported channel");
    }

    #[test]
    fn sec05_profile_validation_and_atomic_write_sequences() {
        use std::os::unix::fs::symlink;

        let dir = temp_profile();
        assert!(validate_profile_dir(dir.path()).is_ok());

        // Reject Component::ParentDir traversal even when normalizing back to a valid name.
        let suffix = dir.path().file_name().unwrap().to_str().unwrap();
        let traversal = dir.path().join("..").join(suffix);
        assert!(validate_profile_dir(&traversal).is_err());

        // Reject direct symlink profile directories and intermediate symlink ancestors.
        let temp_canon = fs::canonicalize(std::env::temp_dir()).unwrap();
        let leaf_link = temp_canon.join(format!("morrow-dev-profile-link-{}", std::process::id()));
        symlink(dir.path(), &leaf_link).unwrap();
        let leaf_res = validate_profile_dir(&leaf_link);
        let _ = fs::remove_file(&leaf_link);
        assert!(leaf_res.is_err());

        let nested_dir = dir.path().join("sub");
        let real_under_nested = nested_dir.join("morrow-dev-profile-nested");
        fs::create_dir_all(&real_under_nested).unwrap();
        let inter_link =
            temp_canon.join(format!("morrow-dev-profile-inter-{}", std::process::id()));
        symlink(&nested_dir, &inter_link).unwrap();
        let via_inter_link = inter_link.join("morrow-dev-profile-nested");
        let inter_res = validate_profile_dir_under(&via_inter_link, &inter_link);
        let _ = fs::remove_dir(&real_under_nested);
        let _ = fs::remove_dir(&nested_dir);
        let _ = fs::remove_file(&inter_link);
        assert!(inter_res.is_err());

        // Accept /tmp/morrow-dev-profile-* when /tmp is a macOS system symlink, while rejecting non-system symlinks.
        let tmp_dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir_in("/tmp")
            .unwrap();
        let tmp_name = tmp_dir.path().file_name().unwrap();
        let via_system_tmp = Path::new("/tmp").join(tmp_name);
        assert!(validate_profile_dir_under(&via_system_tmp, Path::new("/tmp")).is_ok());

        let non_sys_link =
            Path::new("/tmp").join(format!("morrow-dev-profile-nonsys-{}", std::process::id()));
        symlink(tmp_dir.path(), &non_sys_link).unwrap();
        let non_sys_res = validate_profile_dir_under(&non_sys_link, Path::new("/tmp"));
        let _ = fs::remove_file(&non_sys_link);
        assert!(non_sys_res.is_err());

        // Verify monotonic atomic sequence advances across sequential writes.
        let live = LiveProfile::new(dir.path().to_owned()).unwrap();
        let before = NEXT_TMP_SEQ.load(Ordering::Relaxed);
        live.write_json_atomic(SETTINGS_FILE, &json!({ "theme": "dark" }))
            .unwrap();
        live.write_json_atomic(SHELL_STATE_FILE, &json!({ "width": 900 }))
            .unwrap();
        let after = NEXT_TMP_SEQ.load(Ordering::Relaxed);
        assert!(after >= before + 2);
    }

    #[test]
    fn sec06_html_tokenizer_handles_hidden_styles_quoted_gt_and_malformed_script() {
        let dir = temp_profile();
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, '01234567-89ab-cdef-0123-456789abcdef', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
               from_addr TEXT, from_address TEXT, from_display_name TEXT,
               date_iso TEXT, date_source TEXT, list_sort_ts INTEGER, unread INTEGER,
               has_body INTEGER, body_complete INTEGER, body_warning TEXT,
               thread_id TEXT, snippet TEXT, text_body TEXT, html_body TEXT,
               to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
               is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
             );
             INSERT INTO messages VALUES (
               'm-sec06', 'syn-1', 'INBOX', 'HTML Edge Cases', 'sender@example.invalid', 'sender@example.invalid', 'Alice',
               '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
               'thr-1', '', 'fallback',
               '<div title=\"a>b\" style=\"display:none\">hidden-secret</div><!-- a > b --><div a=x\"y>z\">unquoted-quote</div><div a\"b>c\">bare-quote</div><div data-note=don''t>apostrophe-safe</div><script>if (1 < 2 && 3 > 1) { alert(1); }</script><p class=\"hidden\"><img src=\"x\">Visible &amp; Safe</p><script>unclosed-tail',
               '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<msec06@example.invalid>', NULL
             );",
        )
        .unwrap();
        drop(db);

        let mut live = LiveProfile::new(dir.path().to_owned()).unwrap();
        let out = live.prepare_receipt_pdf("syn-1", "m-sec06", "html");
        let html = out["value"]["html"].as_str().expect("receipt html");
        assert!(
            html.contains("Visible &amp; Safe"),
            "expected visible text in {html}"
        );
        assert!(
            html.contains("unquoted-quote"),
            "a=x\"y>z\" broke subsequent HTML in {html}"
        );
        assert!(
            html.contains("bare-quote"),
            "a\"b>c\" broke subsequent HTML in {html}"
        );
        assert!(
            html.contains("apostrophe-safe"),
            "data-note=don't swallowed subsequent HTML in {html}"
        );
        assert!(
            !html.contains("hidden-secret"),
            "display:none leaked into {html}"
        );
        assert!(
            !html.contains("b\" style="),
            "quoted '>' broke tag parsing in {html}"
        );
        assert!(!html.contains("alert(1)"), "script text leaked into {html}");
        assert!(
            !html.contains("unclosed-tail"),
            "unclosed script leaked into {html}"
        );

        // Exercise parse_tag_attributes directly with '>' in raw_attrs to guarantee forward progress (no DoS loop).
        let (hidden, style, _, _) = parse_tag_attributes("a=x>y> hidden style=\"color:red\"");
        assert!(hidden);
        assert_eq!(style.as_deref(), Some("color:red"));
    }

    #[test]
    fn sec03_aead_local_message_link_roundtrip_and_rejections() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let mut live = LiveProfile::new(dir.path().to_owned()).unwrap();

        let minted = live.reply(
            Window::Main,
            &json!({
                "channel": "reader:copyLocalMessageLink",
                "payload": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 0 }
            }),
        );
        assert_eq!(minted["value"], json!({ "ok": true }));
        let link = minted["clipboardText"].as_str().expect("sealed AEAD URI");
        assert!(link.starts_with(local_link::PREFIX));

        let key_meta = fs::symlink_metadata(dir.path().join(local_link::KEY_FILE)).unwrap();
        assert!(key_meta.file_type().is_file() && !key_meta.file_type().is_symlink());
        assert_eq!(key_meta.len(), 32);
        assert_eq!(key_meta.permissions().mode() & 0o777, 0o600);

        assert_eq!(
            live.resolve_local_link(link),
            Ok(local_link::Target {
                account_id: "syn-1".to_string(),
                message_id: "m-1".to_string(),
            })
        );

        let opened_by_link = live.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "link": link, "keepUnread": true } }),
        );
        assert_eq!(opened_by_link["openReader"], true);
        assert_eq!(opened_by_link["readerTarget"]["accountId"], "syn-1");
        assert_eq!(opened_by_link["readerTarget"]["messageId"], "m-1");
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({
                    "channel": "reader:copyLocalMessageLink",
                    "payload": { "accountId": "syn-1", "messageId": "m-1", "link": link }
                }),
            )["error"],
            "Unknown message"
        );
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "reader:open", "payload": { "link": link } }),
            )["error"],
            "Unsupported channel"
        );
        live.close_reader();

        // Tampered ciphertext and tag must fail authentication without touching DB proof.
        let token = link.strip_prefix(local_link::PREFIX).unwrap();
        let mut tampered_ct_bytes = token.as_bytes().to_vec();
        let ct_idx = tampered_ct_bytes.len() - 3;
        tampered_ct_bytes[ct_idx] = if tampered_ct_bytes[ct_idx] == b'A' {
            b'B'
        } else {
            b'A'
        };
        let tampered_ct = format!(
            "{}{}",
            local_link::PREFIX,
            String::from_utf8(tampered_ct_bytes).unwrap()
        );
        assert_eq!(
            live.resolve_local_link(&tampered_ct),
            Err(local_link::LinkError::DecryptionFailed)
        );
        assert_eq!(
            live.reply(
                Window::Main,
                &json!({ "channel": "reader:open", "payload": { "link": tampered_ct } }),
            )["error"],
            "That local message link is unavailable."
        );

        let mut tampered_tag_bytes = token.as_bytes().to_vec();
        tampered_tag_bytes[20] = if tampered_tag_bytes[20] == b'A' {
            b'B'
        } else {
            b'A'
        };
        let tampered_tag = format!(
            "{}{}",
            local_link::PREFIX,
            String::from_utf8(tampered_tag_bytes).unwrap()
        );
        assert_eq!(
            live.resolve_local_link(&tampered_tag),
            Err(local_link::LinkError::DecryptionFailed)
        );

        // Copied DB + copied key in another profile must fail profile-bound AAD verification.
        let other_dir = temp_profile();
        seed_synthetic_db(other_dir.path());
        fs::copy(
            dir.path().join(local_link::KEY_FILE),
            other_dir.path().join(local_link::KEY_FILE),
        )
        .unwrap();
        fs::set_permissions(
            other_dir.path().join(local_link::KEY_FILE),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let mut other_live = LiveProfile::new(other_dir.path().to_owned()).unwrap();
        assert_eq!(
            other_live.resolve_local_link(link),
            Err(local_link::LinkError::DecryptionFailed)
        );
        assert_eq!(
            other_live.reply(
                Window::Main,
                &json!({ "channel": "reader:open", "payload": { "link": link } }),
            )["error"],
            "That local message link is unavailable."
        );

        // Metadata-flagged links and links whose DB proof changed must be rejected.
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let proof = LiveProfile::derive_db_local_link_proof(&db, "syn-1", "m-1", None).unwrap();
        let meta_link = local_link::seal(dir.path(), "syn-1", "m-1", &proof, true).unwrap();
        assert_eq!(
            live.resolve_local_link(&meta_link),
            Err(local_link::LinkError::ProofMismatch)
        );
        db.execute(
            "UPDATE messages SET subject = 'Tampered Subject' WHERE id = 'm-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            live.resolve_local_link(link),
            Err(local_link::LinkError::ProofMismatch)
        );
        assert_eq!(
            live.reply(
                Window::Main,
                &json!({ "channel": "reader:open", "payload": { "link": link } }),
            )["error"],
            "That local message link is unavailable."
        );
    }

    #[test]
    fn s1_clipboard_sink_smoke_isolation_and_open_url_keep_unread() {
        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let mut live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();

        let copied = live.reply(
            Window::Main,
            &json!({
                "channel": "reader:copyLocalMessageLink",
                "payload": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 0 }
            }),
        );
        assert_eq!(copied, json!({ "value": { "ok": true } }));
        assert!(copied.get("clipboardText").is_none());
        let smoke_link = live
            .smoke_clipboard_text()
            .expect("in-memory smoke clipboard should hold sealed URI")
            .to_owned();
        assert!(smoke_link.starts_with(local_link::PREFIX));

        assert_eq!(
            live.open_local_link_url(Some("https://example.invalid/not-morrow"))["error"],
            GENERIC_LOCAL_LINK_UNAVAILABLE
        );
        assert_eq!(
            live.open_local_link_url(Some("morrow-message://open/v1/invalid"))["error"],
            GENERIC_LOCAL_LINK_UNAVAILABLE
        );
        assert_eq!(
            live.open_local_link_url(None)["error"],
            GENERIC_LOCAL_LINK_UNAVAILABLE
        );

        let opened = live.open_local_link_url(Some(&smoke_link));
        assert_eq!(opened["openReader"], true);
        assert_eq!(opened["readerTarget"]["accountId"], "syn-1");
        assert_eq!(opened["readerTarget"]["messageId"], "m-1");
        let seed = live.reply(Window::Reader, &json!({ "channel": "reader:pullSeed" }));
        assert_eq!(seed["value"]["keepUnread"], true);
        live.close_reader();
    }

    #[test]
    fn s1_sandbox_secrets_store_binds_memory_store_without_keychain() {
        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();
        assert_eq!(live.secrets_service(), MEMORY_SERVICE);
        assert_ne!(live.secrets_service(), morrow_secrets_store::SERVICE);

        let key_colon = SecretKey::new("acct:calendar".to_owned()).unwrap();
        let key_under = SecretKey::new("acct_calendar".to_owned()).unwrap();
        live.secrets
            .set(&key_colon, &VaultRecord::from_storage("cal-secret".to_owned()))
            .unwrap();
        live.secrets
            .set(&key_under, &VaultRecord::from_storage("mail-secret".to_owned()))
            .unwrap();
        assert_eq!(
            live.secrets.get(&key_colon).unwrap().unwrap().as_storage(),
            "cal-secret"
        );
        assert_eq!(
            live.secrets.get(&key_under).unwrap().unwrap().as_storage(),
            "mail-secret"
        );
        assert!(live.secrets.delete(&key_colon).unwrap());
        assert!(live.secrets.get(&key_colon).unwrap().is_none());
        assert!(live.secrets.get(&key_under).unwrap().is_some());
    }

    #[test]
    fn s1_updater_quiescence_gate_and_ipc_channels() {
        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let mut live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();

        let state = live.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
        assert_eq!(state["value"]["platform"], "darwin");
        assert_eq!(state["value"]["enabled"], false);
        assert_eq!(state["value"]["requiresExplicitInstall"], true);

        let checked = live.reply(Window::Main, &json!({ "channel": "host:updateCheck" }));
        assert!(checked["value"]["lastCheckedAt"].as_str().is_some());

        let manual = live.reply(Window::Main, &json!({ "channel": "host:updateManual" }));
        assert_eq!(manual["value"]["manualRequired"], true);

        let install = live.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
        let nonce = install["updatePrepareForInstall"]["nonce"]
            .as_str()
            .expect("quiescence nonce")
            .to_owned();
        assert_eq!(install["value"]["installing"], true);

        // Write gate must block mutations while update preparation is active.
        let blocked_write = live.reply(
            Window::Main,
            &json!({ "channel": "config:setTheme", "payload": "dark" }),
        );
        assert!(blocked_write["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("restart")));

        // Renderer rejection (`ok: false`) must resume gate and surface error.
        let rejected = live.reply(
            Window::Main,
            &json!({ "channel": "host:updatePrepared", "payload": { "nonce": nonce, "ok": false } }),
        );
        assert_eq!(rejected["updateResume"]["nonce"], nonce);
        assert_eq!(rejected["updateState"]["installing"], false);
        assert!(rejected["updateState"]["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("Save or discard open drafts")));

        // Subsequent install + renderer approval (`ok: true`) drains cleanly and resumes in sandbox.
        let install2 = live.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
        let nonce2 = install2["updatePrepareForInstall"]["nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        let approved = live.reply(
            Window::Main,
            &json!({ "channel": "host:updatePrepared", "payload": { "nonce": nonce2, "ok": true } }),
        );
        assert_eq!(approved["updateResume"]["nonce"], nonce2);
        assert_eq!(approved["updateState"]["installing"], false);

        live.reply(Window::Main, &json!({ "channel": "host:updateStartupReady" }));
        assert!(live.updater_startup_ready());
    }

    #[test]
    fn s1_startup_update_journal_recovery_leaves_mailbox_untouched() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let mail_before = fs::read(dir.path().join(MAIL_DB)).unwrap();

        let canon = fs::canonicalize(dir.path()).unwrap();
        let target_app = canon.join("Morrow Mail Rust Dev.app");
        let staging = canon.join(".morrow-update-v2.0.0");
        fs::create_dir_all(&staging).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
        let backup = staging.join("previous.app");
        fs::create_dir_all(backup.join("Contents")).unwrap();
        fs::write(backup.join("Contents/marker.txt"), b"restored").unwrap();
        let journal = json!({
            "state": "swapping",
            "version": "2.0.0",
            "target": target_app.to_string_lossy(),
            "sha256": "00".repeat(32),
            "size": 100,
            "bytesWritten": 100,
        });
        fs::write(
            staging.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        fs::set_permissions(staging.join("journal.json"), fs::Permissions::from_mode(0o600))
            .unwrap();

        let mut live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();
        assert_eq!(
            fs::read(target_app.join("Contents/marker.txt")).unwrap(),
            b"restored"
        );
        let updated_journal: Value =
            serde_json::from_slice(&fs::read(staging.join("journal.json")).unwrap()).unwrap();
        assert_eq!(updated_journal["state"], "rolled-back");

        let state = live.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
        assert!(state["value"]["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("Recovered interrupted update swap")));
        assert_eq!(fs::read(dir.path().join(MAIL_DB)).unwrap(), mail_before);
    }
}
