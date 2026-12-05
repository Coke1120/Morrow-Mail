#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/zip_directory.rs"]
mod zip_directory;

use morrow_compose_assist::{
    draft::{draft_block_reason, draft_request},
    summary_input,
    translate::{language, plan_translate, validate_selection, Node},
    validate_summary, Mail, Summary,
};
use morrow_desktop_runtime::{
    quit::UpdateQuiescenceHandshake,
    settings,
    windows::{self, place, Size},
};
use morrow_ipc_dispatcher::{
    dedicated::parse_update_prepared,
    domain::{self, BotAccountEntry},
    normalize_error, Window,
};
use morrow_receipt_pdf::{document, local_link, preview};
use morrow_secrets_store::{
    MemoryStore, SecretKey, StoreError, StoreErrorKind, VaultRecord, SERVICE as SECRETS_SERVICE,
};
use morrow_sqlite_fts::{build_query, fts5_phrase, inspect_terms, Search, SortField};
use morrow_updater_policy::execution::{recover_interrupted_swap, ExecutionStatus};
use rusqlite::{
    functions::FunctionFlags, params, params_from_iter, Connection, OpenFlags, OptionalExtension,
    Row,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAIL_DB: &str = "mail.sqlite";
const TEMPLATES_DB: &str = "templates.sqlite";
const SETTINGS_FILE: &str = "settings.json";
const SHELL_STATE_FILE: &str = "window-state.json";
const READER_STATE_FILE: &str = "reader-window-state.json";
const MAX_SETTINGS_BYTES: u64 = 64 * 1024;
const MAX_STATE_BYTES: u64 = 16 * 1024;
const MAX_JOURNAL_BYTES: u64 = 16 * 1024;
pub const LOCAL_LINK_UNAVAILABLE: &str = "That local message link is unavailable.";

pub trait ClipboardSink {
    fn write_text(&mut self, text: &str) -> Result<(), String>;
    fn smoke_text(&self) -> Option<&str> {
        None
    }
}

#[derive(Default)]
pub struct MemoryClipboardSink {
    last_text: Option<String>,
}

impl ClipboardSink for MemoryClipboardSink {
    fn write_text(&mut self, text: &str) -> Result<(), String> {
        self.last_text = Some(text.to_owned());
        Ok(())
    }

    fn smoke_text(&self) -> Option<&str> {
        self.last_text.as_deref()
    }
}

pub trait ProtocolRegistrar {
    fn ensure_registered(&mut self) -> Result<(), String>;
}

#[derive(Default)]
pub struct NoopProtocolRegistrar;

impl ProtocolRegistrar for NoopProtocolRegistrar {
    fn ensure_registered(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Default)]
pub struct SandboxSecretStore {
    memory: MemoryStore,
}

impl SandboxSecretStore {
    pub fn validate_isolated_dir(dir: &Path) -> Result<(), StoreError> {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let forbidden = PathBuf::from(local_app_data)
                .join(SECRETS_SERVICE)
                .join("secrets");
            if dir == forbidden || dir.starts_with(&forbidden) {
                return Err(StoreError::new(
                    StoreErrorKind::UnsafePath,
                    "Sandboxed launcher cannot access default user secrets directory",
                ));
            }
        }
        Ok(())
    }

    pub fn get(&self, key: &SecretKey) -> Option<&VaultRecord> {
        self.memory.get(key)
    }

    pub fn set(&mut self, key: SecretKey, record: VaultRecord) {
        self.memory.set(key, record);
    }

    pub fn delete(&mut self, key: &SecretKey) -> Option<VaultRecord> {
        self.memory.delete(key)
    }

    pub fn status(&self) -> Value {
        json!({
            "mode": "memory",
            "sandboxed": true,
            "defaultAppDataSecretsForbidden": true,
            "legacyDpapiReadOnly": true,
        })
    }
}

struct UpdaterState {
    checking: bool,
    last_checked_at: Option<u64>,
    last_attempt_at: Option<u64>,
    available: bool,
    downloading: bool,
    downloaded: bool,
    version: Option<String>,
    progress: u64,
    error: Option<String>,
    installing: bool,
    enabled: bool,
    needs_token: bool,
    channel: &'static str,
    recovery: Option<Value>,
    quiescence: UpdateQuiescenceHandshake,
    nonce_seq: u64,
}

impl UpdaterState {
    fn new(recovery: Option<Value>) -> Self {
        Self {
            checking: false,
            last_checked_at: None,
            last_attempt_at: None,
            available: false,
            downloading: false,
            downloaded: false,
            version: None,
            progress: 0,
            error: None,
            installing: false,
            enabled: false,
            needs_token: false,
            channel: "prerelease",
            recovery,
            quiescence: UpdateQuiescenceHandshake::default(),
            nonce_seq: 0,
        }
    }

    fn snapshot(&self) -> Value {
        let mut value = json!({
            "platform": "win32",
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
            "enabled": self.enabled,
            "needsToken": self.needs_token,
            "channel": self.channel,
            "startupReady": self.quiescence.startup_ready(),
        });
        if let Some(recovery) = &self.recovery {
            value["recovery"] = recovery.clone();
        }
        value
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn scan_startup_recovery(profile_dir: &Path) -> Option<Value> {
    let canon_profile = strip_windows_verbatim(fs::canonicalize(profile_dir).ok()?);
    let entries = fs::read_dir(&canon_profile).ok()?;
    let mut diagnostics = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".morrow-update-") {
            continue;
        }
        let staging_dir = canon_profile.join(name_str);
        let Ok(meta) = fs::symlink_metadata(&staging_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let journal_path = staging_dir.join("journal.json");
        let Ok(jmeta) = fs::symlink_metadata(&journal_path) else {
            continue;
        };
        if jmeta.file_type().is_symlink()
            || !jmeta.file_type().is_file()
            || jmeta.len() > MAX_JOURNAL_BYTES
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&journal_path) else {
            continue;
        };
        let Ok(journal) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let state = journal["state"].as_str().unwrap_or_default().to_owned();
        let version = journal["version"].as_str().unwrap_or_default().to_owned();
        if state == "swapping" {
            let target_str = journal["target"].as_str().unwrap_or_default();
            let target_path = Path::new(target_str);
            let inside_sandbox = target_path.is_absolute()
                && !target_path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
                && target_path
                    .parent()
                    .is_some_and(|p| strip_windows_verbatim(p.to_path_buf()) == canon_profile);
            if inside_sandbox {
                match recover_interrupted_swap(target_path, &staging_dir, "win32") {
                    Ok(outcome) => diagnostics.push(json!({
                        "staging": name_str,
                        "state": "rolled-back",
                        "version": outcome.version,
                        "recovered": outcome.status == ExecutionStatus::RecoveredRollback,
                        "reason": outcome.reason,
                    })),
                    Err(err) => diagnostics.push(json!({
                        "staging": name_str,
                        "state": state,
                        "version": version,
                        "recovered": false,
                        "code": err.code,
                        "error": err.to_string(),
                    })),
                }
            } else {
                diagnostics.push(json!({
                    "staging": name_str,
                    "state": state,
                    "version": version,
                    "recovered": false,
                    "error": "Target outside isolated profile directory",
                }));
            }
        } else {
            diagnostics.push(json!({
                "staging": name_str,
                "state": state,
                "version": version,
                "recovered": false,
            }));
        }
    }
    (!diagnostics.is_empty()).then_some(json!(diagnostics))
}

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum WindowKind {
    Main,
    Reader,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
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

    #[cfg(test)]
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
    clipboard: Box<dyn ClipboardSink>,
    protocol_registrar: Box<dyn ProtocolRegistrar>,
    secret_store: SandboxSecretStore,
    updater: UpdaterState,
    last_link_notice: Option<String>,
}

impl LiveProfile {
    pub fn new(directory: PathBuf) -> io::Result<Self> {
        let directory = validate_profile_dir(&directory)?;
        SandboxSecretStore::validate_isolated_dir(&directory)
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
        let recovery = scan_startup_recovery(&directory);
        Ok(Self {
            directory,
            reader_seed: None,
            receipts: ReceiptState::default(),
            active_drafts: HashSet::new(),
            active_translations: HashMap::new(),
            summary_plans: HashMap::new(),
            next_plan_id: 0,
            live_reads: 0,
            clipboard: Box::new(MemoryClipboardSink::default()),
            protocol_registrar: Box::new(NoopProtocolRegistrar),
            secret_store: SandboxSecretStore::default(),
            updater: UpdaterState::new(recovery),
            last_link_notice: None,
        })
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_clipboard_sink(&mut self, sink: Box<dyn ClipboardSink>) {
        self.clipboard = sink;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_protocol_registrar(&mut self, registrar: Box<dyn ProtocolRegistrar>) {
        self.protocol_registrar = registrar;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn smoke_clipboard_text(&self) -> Option<&str> {
        self.clipboard.smoke_text()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn last_link_notice(&self) -> Option<&str> {
        self.last_link_notice.as_deref()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn sandbox_status(&self) -> Value {
        json!({
            "secrets": self.secret_store.status(),
            "updater": self.updater.snapshot(),
        })
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn seed_smoke_update_ready(&mut self, version: &str) {
        self.updater.available = true;
        self.updater.downloaded = true;
        self.updater.version = Some(version.to_owned());
        self.updater.progress = 100;
        self.updater.error = None;
    }

    pub fn counts(&self) -> usize {
        self.live_reads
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
        self.live_reads += 1;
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

    #[cfg(test)]
    pub fn reply_receipt_pdf(&mut self, channel: &str) -> Value {
        self.receipts.reply(channel)
    }

    pub fn reply(&mut self, window: Window, body: &Value) -> Value {
        let Some(channel) = body["channel"].as_str() else {
            return json!({ "error": "Unsupported channel" });
        };
        let payload = body.get("payload").unwrap_or(&Value::Null);
        let mut reply = match window {
            Window::Main => self.reply_main(channel, payload),
            Window::Reader => self.reply_reader(channel, payload),
            Window::Compose => self.reply_compose(channel, payload),
            Window::Translate => self.reply_translate_boot(channel),
            _ => json!({ "error": "Unsupported channel" }),
        };
        if reply["value"]["success"] == false && reply["value"]["error"].is_object() {
            reply["value"] = json!(normalize_error(&reply["value"]["error"]));
        }
        reply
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
            "mail:previewAttachmentData" => {
                self.wrap_result(self.handle_preview_attachment_data(Some(&seed), payload))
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
            let (from_link, account_id, message_id) = if let Some(link_value) = payload.get("link")
            {
                if payload.get("accountId").is_some_and(|v| !v.is_null())
                    || payload.get("messageId").is_some_and(|v| !v.is_null())
                {
                    return json!({ "error": LOCAL_LINK_UNAVAILABLE });
                }
                let Some(link) = link_value.as_str() else {
                    return json!({ "error": LOCAL_LINK_UNAVAILABLE });
                };
                match self.resolve_local_link(link) {
                    Ok(target) => (true, target.account_id, target.message_id),
                    Err(local_link::LinkError::Storage) => {
                        return json!({ "error": local_link::LinkError::Storage.to_string() });
                    }
                    Err(_) => {
                        return json!({ "error": LOCAL_LINK_UNAVAILABLE });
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
                (false, account_id.to_string(), message_id.to_string())
            };
            let Ok(db) = self.open_mail_db() else {
                return json!({
                    "error": if from_link { LOCAL_LINK_UNAVAILABLE } else { "Mailbox unavailable" }
                });
            };
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2)",
                    params![account_id, message_id],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if !exists {
                return json!({
                    "error": if from_link { LOCAL_LINK_UNAVAILABLE } else { "Unknown message" }
                });
            }
            if self.reader_seed.is_some() {
                return json!({ "error": "Reader is already open" });
            }
            self.reader_seed = Some(json!({
                "accountId": account_id,
                "messageId": message_id,
                "keepUnread": payload["keepUnread"].as_bool().unwrap_or(from_link),
            }));
            self.live_reads += 1;
            return json!({
                "value": { "ok": true },
                "openReader": true,
                "readerTarget": {
                    "accountId": account_id,
                    "messageId": message_id,
                }
            });
        }

        if let Some(key) = setting_get_key(channel) {
            return self.reply_setting_key(key);
        }
        if let Some(key) = setting_set_key(channel) {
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
            "mail:listTemplates" => self.wrap_result(self.handle_list_templates(payload)),
            "mail:listFromCache" => self.wrap_result(self.handle_list_from_cache(payload)),
            "mail:searchLocal" | "mail:search" => self.wrap_result(self.handle_search(payload)),
            "mail:openEmail" => self.wrap_result(self.handle_open_email(payload, true)),
            "mail:readCachedBody" => self.wrap_result(self.handle_read_cached_body(payload)),
            "mail:previewAttachmentData" => {
                self.wrap_result(self.handle_preview_attachment_data(None, payload))
            }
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
            "bot:getAccess" => self.handle_bot_get_access(),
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
            "host:updateCheck" => {
                self.live_reads += 1;
                let now = now_epoch_ms();
                self.updater.last_checked_at = Some(now);
                self.updater.last_attempt_at = Some(now);
                json!({ "value": self.updater.snapshot() })
            }
            "host:updateManual" => {
                self.live_reads += 1;
                json!({ "value": self.updater.snapshot() })
            }
            "host:updateInstall" => self.handle_update_install(),
            "host:updateStartupReady" => {
                self.live_reads += 1;
                self.updater.quiescence.mark_startup_ready();
                json!({ "value": null })
            }
            "host:updatePrepared" => self.handle_update_prepared(payload),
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

    fn open_readonly_db(&self, filename: &str) -> Result<Connection, Value> {
        check_db_sidecars(&self.directory, filename)?;
        let db_path = self.directory.join(filename);
        // Verify regular file and no symlinks/junctions/hardlinks before opening SQLite.
        let _file = open_regular_profile_file(&self.directory, filename).map_err(|err| {
            let code = if filename == TEMPLATES_DB && err.kind() == io::ErrorKind::NotFound {
                "mail_not_ready"
            } else {
                "mail_db"
            };
            let message = if code == "mail_not_ready" {
                "Local mail is still opening. Try again when the mailbox is ready."
            } else {
                "Synthetic database is unavailable."
            };
            error_envelope(code, message)
        })?;
        drop(_file);
        let db = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|_| error_envelope("mail_db", "Synthetic database could not be opened."))?;
        db.pragma_update(None, "temp_store", "MEMORY")
            .map_err(|_| error_envelope("mail_db", "Synthetic database configuration failed."))?;
        db.pragma_update(None, "trusted_schema", false)
            .map_err(|_| error_envelope("mail_db", "Synthetic database configuration failed."))?;
        Ok(db)
    }

    fn open_mail_db(&self) -> Result<Connection, Value> {
        let db = self.open_readonly_db(MAIL_DB)?;
        register_sqlite_functions(&db)
            .map_err(|_| error_envelope("mail_db", "Synthetic mailbox functions failed."))?;
        Ok(db)
    }

    fn handle_update_install(&mut self) -> Value {
        self.live_reads += 1;
        if !self.updater.downloaded || self.updater.installing {
            return json!({ "value": self.updater.snapshot() });
        }
        self.updater.nonce_seq = self.updater.nonce_seq.saturating_add(1);
        let nonce = format!("win-upd-{}", self.updater.nonce_seq);
        if let Err(msg) = self.updater.quiescence.begin(nonce.clone()) {
            self.updater.error = Some(msg.to_owned());
            return json!({ "value": self.updater.snapshot() });
        }
        self.updater.installing = true;
        self.updater.error = None;
        let snap = self.updater.snapshot();
        json!({
            "value": snap,
            "updatePrepareForInstall": { "nonce": nonce },
            "updateState": snap,
        })
    }

    fn handle_update_prepared(&mut self, payload: &Value) -> Value {
        self.live_reads += 1;
        let Ok((nonce, ok)) = parse_update_prepared(payload) else {
            return json!({ "error": "Invalid payload" });
        };
        let Some(outcome) = self.updater.quiescence.on_prepared(&nonce, ok) else {
            return json!({ "value": null });
        };
        let resumed = self.updater.quiescence.resume();
        self.updater.installing = false;
        self.updater.error = match outcome {
            Ok(()) => None,
            Err(msg) => Some(msg.to_owned()),
        };
        let snap = self.updater.snapshot();
        let mut reply = json!({ "value": null, "updateState": snap });
        if let Some(resume_nonce) = resumed {
            reply["updateResume"] = json!({ "nonce": resume_nonce });
        }
        reply
    }

    fn handle_bot_get_access(&mut self) -> Value {
        self.live_reads += 1;
        let accounts = match self.open_mail_db() {
            Ok(db) => db
                .prepare("SELECT id, email, label FROM main.accounts ORDER BY id")
                .and_then(|mut stmt| {
                    stmt.query_map([], |row| {
                        Ok(BotAccountEntry {
                            account_id: row.get::<_, String>(0)?,
                            email: row.get::<_, String>(1)?,
                            display_name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        json!({ "value": domain::bot_get_access_snapshot(accounts) })
    }

    fn handle_list_templates(&self, payload: &Value) -> Result<Value, Value> {
        let db = self.open_readonly_db(TEMPLATES_DB)?;
        let req = domain::parse_list_templates_request(payload).map_err(|err| json!(err))?;
        let account = req.account_id;
        let known: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.accounts WHERE id COLLATE BINARY = ?1)",
                [account],
                |row| row.get(0),
            )
            .map_err(|_| error_envelope("mail_db", "Templates account query failed."))?;
        if !known {
            return Err(error_envelope(
                "template_mailbox",
                "Choose a connected mailbox for templates.",
            ));
        }
        let mut stmt = db
            .prepare(
                "SELECT id, name, subject, html_body FROM main.mail_templates
                 WHERE account_id COLLATE BINARY = ?1 ORDER BY name COLLATE NOCASE, id",
            )
            .map_err(|_| error_envelope("mail_db", "Templates query failed."))?;
        let rows = stmt
            .query_map([account], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "name": row.get::<_, String>(1)?,
                    "subject": row.get::<_, String>(2)?,
                    "htmlBody": row.get::<_, String>(3)?,
                }))
            })
            .map_err(|_| error_envelope("mail_db", "Templates query failed."))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| error_envelope("mail_db", "Templates query failed."))?;
        Ok(json!(rows))
    }

    fn handle_preview_attachment_data(
        &self,
        seed: Option<&Value>,
        payload: &Value,
    ) -> Result<Value, Value> {
        let query =
            domain::parse_preview_attachment_request(seed, payload).map_err(|err| json!(err))?;
        let db = self.open_mail_db()?;
        let has_table: bool = db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_list('zip_attachments') WHERE schema = 'main' AND type = 'table')",
                [],
                |row| row.get(0),
            )
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?;
        if !has_table {
            return Err(error_envelope(
                "not-found",
                "That attachment is no longer available.",
            ));
        }
        let bytes: Option<Vec<u8>> = db
            .query_row(
                "SELECT CASE WHEN length(data) <= ?5 THEN data END FROM main.zip_attachments
                 WHERE account_id COLLATE BINARY = ?1 AND email_id COLLATE BINARY = ?2
                   AND attachment_id COLLATE BINARY = ?3
                   AND EXISTS (
                       SELECT 1 FROM main.messages
                       WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2
                         AND has_body = 1 AND text_body IS NOT NULL
                   )
                 GROUP BY attachment_id COLLATE BINARY
                 HAVING count(*) = 1 AND typeof(data) = 'blob' AND filename <> ''
                   AND (?4 IS NULL OR filename COLLATE BINARY = ?4)",
                params![
                    query.account_id,
                    query.email_id,
                    query.attachment_id,
                    query.filename,
                    zip_directory::MAX_BYTES
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| error_envelope("invalid-data-preview", "Invalid cached mail snapshot"))?
            .ok_or_else(|| {
                error_envelope("not-found", "That attachment is no longer available.")
            })?;
        let bytes = bytes.ok_or_else(|| error_envelope("too-large", zip_directory::TOO_LARGE))?;
        zip_directory::read(&bytes).map_err(|msg| error_envelope("invalid-data-preview", msg))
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
        for (addr, name) in rows.flatten() {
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

    pub fn open_local_message_link(&mut self, link: Option<&str>) -> Result<Value, &'static str> {
        let Some(url) = link else {
            self.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned());
            return Err(LOCAL_LINK_UNAVAILABLE);
        };
        let target = match self.resolve_local_link(url) {
            Ok(target) => target,
            Err(_) => {
                self.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned());
                return Err(LOCAL_LINK_UNAVAILABLE);
            }
        };
        let Ok(db) = self.open_mail_db() else {
            self.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned());
            return Err(LOCAL_LINK_UNAVAILABLE);
        };
        let exists: bool = db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2)",
                params![target.account_id, target.message_id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            self.last_link_notice = Some(LOCAL_LINK_UNAVAILABLE.to_owned());
            return Err(LOCAL_LINK_UNAVAILABLE);
        }
        let seed = json!({
            "accountId": target.account_id,
            "messageId": target.message_id,
            "keepUnread": true,
        });
        self.reader_seed = Some(seed.clone());
        self.last_link_notice = None;
        Ok(seed)
    }

    fn handle_copy_local_link(&mut self, payload: &Value) -> Value {
        self.live_reads += 1;
        let unavailable = || json!({ "value": { "ok": false, "message": LOCAL_LINK_UNAVAILABLE } });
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
        let url = match local_link::seal(
            &self.directory,
            account_id,
            message_id,
            &host_proof,
            false,
        ) {
            Ok(url) => url,
            Err(local_link::LinkError::Storage) => {
                return json!({
                    "value": { "ok": false, "message": local_link::LinkError::Storage.to_string() }
                });
            }
            Err(_) => return unavailable(),
        };
        if let Err(message) = self.protocol_registrar.ensure_registered() {
            return json!({ "value": { "ok": false, "message": message } });
        }
        if self.clipboard.write_text(&url).is_err() {
            return unavailable();
        }
        json!({ "value": { "ok": true } })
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
    json!(domain::error_envelope(code, message))
}

fn is_allowed_writable_file(filename: &str) -> bool {
    matches!(
        filename,
        SETTINGS_FILE | SHELL_STATE_FILE | READER_STATE_FILE
    )
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(raw) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        if !raw.starts_with("UNC\\") {
            return PathBuf::from(raw);
        }
    }
    path
}

fn validate_profile_dir(directory: &Path) -> io::Result<PathBuf> {
    let temp: PathBuf = std::env::temp_dir().components().collect();
    let temp_canon = std::fs::canonicalize(&temp).unwrap_or_else(|_| temp.clone());
    let temp_canon_plain = strip_windows_verbatim(temp_canon.clone());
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
    let name = [
        temp.as_path(),
        temp_canon.as_path(),
        temp_canon_plain.as_path(),
    ]
    .into_iter()
    .find_map(|base| {
        let mut parts = directory.strip_prefix(base).ok()?.components();
        match (parts.next(), parts.next()) {
            (Some(Component::Normal(name)), None) if base.is_absolute() => name.to_str(),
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
    let meta = fs::symlink_metadata(directory)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid());
        }
    }
    Ok(directory.to_path_buf())
}

fn is_allowed_readable_file(filename: &str) -> bool {
    matches!(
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

#[cfg(windows)]
fn open_regular_profile_file(directory: &Path, filename: &str) -> io::Result<File> {
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
    use cap_std::fs::{Dir, MetadataExt as _, OpenOptions as CapOpenOptions, OpenOptionsExt as _};
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    if !is_allowed_readable_file(filename) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid profile file",
        ));
    }
    let dir_file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory)?;
    let dir_meta = dir_file.metadata()?;
    if !dir_meta.is_dir() || dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular directory without reparse points",
        ));
    }
    let dir = Dir::from_std_file(dir_file);
    let file = dir.open_with(
        filename,
        CapOpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .follow(FollowSymlinks::No)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT),
    )?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular file without extra links",
        ));
    }
    Ok(file.into_std())
}

#[cfg(not(windows))]
fn open_regular_profile_file(directory: &Path, filename: &str) -> io::Result<File> {
    if !is_allowed_readable_file(filename) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid profile file",
        ));
    }
    let dir_meta = fs::symlink_metadata(directory)?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular directory without links",
        ));
    }
    let path = directory.join(filename);
    let link_meta = fs::symlink_metadata(&path)?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular file without extra links",
        ));
    }
    let file = OpenOptions::new().read(true).open(&path)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    let extra_links = {
        use std::os::unix::fs::MetadataExt as _;
        metadata.nlink() != 1
    };
    #[cfg(not(unix))]
    let extra_links = false;
    if !metadata.is_file() || extra_links {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular file without extra links",
        ));
    }
    Ok(file)
}

fn check_db_sidecars(directory: &Path, db_name: &str) -> Result<(), Value> {
    for (suffix, journal) in [
        (".journal", true),
        (".journal.pending", true),
        (".live", false),
        (".tmp", false),
        ("-journal", false),
        ("-wal", false),
        ("-shm", false),
    ] {
        match open_regular_profile_file(directory, &format!("{db_name}{suffix}")) {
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

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "basefont"
            | "bgsound"
            | "br"
            | "col"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_rawtext_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "xmp" | "noembed" | "noframes" | "noscript" | "textarea" | "title"
    )
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = bytes[i + 1..].iter().take(16).position(|&b| b == b';') {
                let entity = &input[i + 1..i + 1 + semi_rel];
                let decoded = if let Some(num) = entity.strip_prefix('#') {
                    let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
                        (!hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                            .then(|| u32::from_str_radix(hex, 16).ok())
                            .flatten()
                    } else {
                        (!num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
                            .then(|| num.parse::<u32>().ok())
                            .flatten()
                    };
                    code.map(|n| {
                        if n == 0 {
                            '\u{FFFD}'
                        } else {
                            char::from_u32(n).unwrap_or('\u{FFFD}')
                        }
                    })
                } else {
                    match entity.to_ascii_lowercase().as_str() {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" | "#39" => Some('\''),
                        "nbsp" => Some('\u{00a0}'),
                        _ => None,
                    }
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi_rel + 2;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid UTF-8 char");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_comment_end(html: &str, after_bang_dash_dash: usize) -> usize {
    let rest = &html[after_bang_dash_dash..];
    if rest.starts_with('>') {
        return after_bang_dash_dash + 1;
    }
    if rest.starts_with("->") {
        return after_bang_dash_dash + 2;
    }
    rest.find("-->")
        .map_or(html.len(), |rel| after_bang_dash_dash + rel + 3)
}

fn find_rawtext_end(html: &str, start: usize, tag: &str) -> Option<(usize, usize)> {
    let bytes = html.as_bytes();
    let mut pos = start;
    while let Some(rel) = html[pos..].find("</") {
        let candidate = pos + rel + 2;
        let end_name = candidate + tag.len();
        if end_name < bytes.len()
            && bytes[candidate..end_name].eq_ignore_ascii_case(tag.as_bytes())
            && (bytes[end_name].is_ascii_whitespace() || matches!(bytes[end_name], b'/' | b'>'))
        {
            let close_gt = html[end_name..]
                .find('>')
                .map_or(html.len(), |gt| end_name + gt + 1);
            return Some((pos + rel, close_gt));
        }
        pos = candidate;
    }
    None
}

fn close_matching_tag(
    tag: &str,
    open_tags: &mut Vec<String>,
    events: &mut Vec<document::HtmlEvent>,
) {
    let Some(pos) = open_tags.iter().rposition(|open| open == tag) else {
        return;
    };
    while open_tags.len() > pos {
        if let Some(popped) = open_tags.pop() {
            events.push(document::HtmlEvent::Close { tag: popped });
        }
    }
}

fn close_implied_tags(
    incoming: &str,
    open_tags: &mut Vec<String>,
    events: &mut Vec<document::HtmlEvent>,
) {
    let should_close = |top: &str| match incoming {
        "p" => top == "p",
        "li" => top == "li",
        "dt" | "dd" => matches!(top, "dt" | "dd"),
        "td" | "th" => matches!(top, "td" | "th"),
        "tr" => matches!(top, "td" | "th" | "tr"),
        "thead" | "tbody" | "tfoot" => {
            matches!(top, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot")
        }
        _ => false,
    };
    while let Some(top) = open_tags.last() {
        if !should_close(top) {
            break;
        }
        if let Some(popped) = open_tags.pop() {
            events.push(document::HtmlEvent::Close { tag: popped });
        }
    }
}

struct ParsedOpenTag {
    end_cursor: usize,
    tag: String,
    self_closing: bool,
    hidden: bool,
    style: Option<String>,
    colspan: Option<String>,
    rowspan: Option<String>,
}

fn parse_open_tag(html: &str, tag_start: usize) -> Option<ParsedOpenTag> {
    let bytes = html.as_bytes();
    let mut pos = tag_start;
    while pos < bytes.len()
        && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'-' | b':'))
    {
        pos += 1;
    }
    if pos == tag_start {
        return None;
    }
    let tag = html[tag_start..pos].to_ascii_lowercase();
    let mut hidden = false;
    let mut styles = Vec::new();
    let mut colspan = None;
    let mut rowspan = None;

    while pos < bytes.len() {
        let iter_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        if bytes[pos] == b'>' {
            return Some(ParsedOpenTag {
                end_cursor: pos + 1,
                tag,
                self_closing: false,
                hidden,
                style: (!styles.is_empty()).then(|| styles.join(";")),
                colspan,
                rowspan,
            });
        }
        if bytes[pos] == b'/' {
            pos += 1;
            if pos < bytes.len() && bytes[pos] == b'>' {
                return Some(ParsedOpenTag {
                    end_cursor: pos + 1,
                    tag,
                    self_closing: true,
                    hidden,
                    style: (!styles.is_empty()).then(|| styles.join(";")),
                    colspan,
                    rowspan,
                });
            }
            continue;
        }
        let name_start = pos;
        while pos < bytes.len()
            && !bytes[pos].is_ascii_whitespace()
            && !matches!(bytes[pos], b'=' | b'/' | b'>')
        {
            pos += 1;
        }
        let attr_name = html[name_start..pos].to_ascii_lowercase();
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let mut attr_value = String::new();
        if pos < bytes.len() && bytes[pos] == b'=' {
            pos += 1;
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if pos >= bytes.len() {
                return None;
            }
            if matches!(bytes[pos], b'"' | b'\'') {
                let quote = bytes[pos];
                pos += 1;
                let val_start = pos;
                while pos < bytes.len() && bytes[pos] != quote {
                    pos += 1;
                }
                if pos >= bytes.len() {
                    return None;
                }
                attr_value = decode_html_entities(&html[val_start..pos]);
                pos += 1;
            } else {
                let val_start = pos;
                while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() && bytes[pos] != b'>' {
                    pos += 1;
                }
                attr_value = decode_html_entities(&html[val_start..pos]);
            }
        }
        match attr_name.as_str() {
            "hidden" => hidden = true,
            "style" if !attr_value.is_empty() => styles.push(attr_value),
            "colspan" => colspan = Some(attr_value),
            "rowspan" => rowspan = Some(attr_value),
            _ => {}
        }
        if pos == iter_start {
            pos += 1;
        }
    }
    None
}

/// Tokenize HTML with quote-aware attributes, comments, rawtext/RCDATA boundaries,
/// void/implied tags, and HTML entity decoding aligned with htmlparser2.
fn tokenize_simple_html(html: &str) -> Vec<document::HtmlEvent> {
    let mut events = Vec::new();
    let mut open_tags = Vec::<String>::new();
    let bytes = html.as_bytes();
    let mut cursor = 0;

    while cursor < html.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            events.push(document::HtmlEvent::Text {
                text: decode_html_entities(&html[cursor..]),
            });
            break;
        };
        if rel_lt > 0 {
            events.push(document::HtmlEvent::Text {
                text: decode_html_entities(&html[cursor..cursor + rel_lt]),
            });
        }
        let tag_start = cursor + rel_lt + 1;
        if tag_start >= bytes.len() {
            events.push(document::HtmlEvent::Text {
                text: "<".to_owned(),
            });
            break;
        }
        if html[tag_start..].starts_with("!--") {
            cursor = find_comment_end(html, tag_start + 3);
            continue;
        }
        if matches!(bytes[tag_start], b'!' | b'?') {
            cursor = html[tag_start..]
                .find('>')
                .map_or(html.len(), |gt| tag_start + gt + 1);
            continue;
        }
        if bytes[tag_start] == b'/' {
            let name_start = tag_start + 1;
            if name_start < bytes.len() && bytes[name_start].is_ascii_alphabetic() {
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric()
                        || matches!(bytes[name_end], b'-' | b':'))
                {
                    name_end += 1;
                }
                let tag = html[name_start..name_end].to_ascii_lowercase();
                let Some(rel_gt) = html[name_end..].find('>') else {
                    break;
                };
                cursor = name_end + rel_gt + 1;
                if !is_void_tag(&tag) {
                    close_matching_tag(&tag, &mut open_tags, &mut events);
                }
            } else {
                cursor = html[name_start..]
                    .find('>')
                    .map_or(html.len(), |gt| name_start + gt + 1);
            }
            continue;
        }
        if !bytes[tag_start].is_ascii_alphabetic() {
            events.push(document::HtmlEvent::Text {
                text: "<".to_owned(),
            });
            cursor = tag_start;
            continue;
        }
        let Some(parsed) = parse_open_tag(html, tag_start) else {
            break;
        };
        cursor = parsed.end_cursor;
        close_implied_tags(&parsed.tag, &mut open_tags, &mut events);
        let tag = parsed.tag;
        let is_raw = is_rawtext_tag(&tag);
        events.push(document::HtmlEvent::Open {
            tag: tag.clone(),
            hidden: parsed.hidden,
            style: parsed.style,
            colspan: parsed.colspan,
            rowspan: parsed.rowspan,
        });
        if is_void_tag(&tag) || (parsed.self_closing && !is_raw) {
            events.push(document::HtmlEvent::Close { tag });
            continue;
        }
        open_tags.push(tag.clone());
        if is_raw {
            if let Some((text_end, next_cursor)) = find_rawtext_end(html, cursor, &tag) {
                if text_end > cursor {
                    let raw = &html[cursor..text_end];
                    let text = if matches!(tag.as_str(), "textarea" | "title") {
                        decode_html_entities(raw)
                    } else {
                        raw.to_owned()
                    };
                    events.push(document::HtmlEvent::Text { text });
                }
                cursor = next_cursor;
                close_matching_tag(&tag, &mut open_tags, &mut events);
            } else {
                if cursor < html.len() {
                    events.push(document::HtmlEvent::Text {
                        text: html[cursor..].to_owned(),
                    });
                }
                cursor = html.len();
            }
        }
    }
    while let Some(tag) = open_tags.pop() {
        events.push(document::HtmlEvent::Close { tag });
    }
    events
}

fn parse_date_bounds(
    date_from: Option<&str>,
    date_through: Option<&str>,
) -> Result<(Option<String>, Option<String>), Value> {
    fn days_in_month(year: i32, month: u32) -> u32 {
        match month {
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
        }
    }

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
        if !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || day > days_in_month(year, month)
        {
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
        let max_day = days_in_month(y, m);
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
    domain::setting_get_key(channel)
}

fn setting_set_key(channel: &str) -> Option<&'static str> {
    domain::setting_set_key(channel)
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
            if text.len() == 7
                && text.starts_with('#')
                && text.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
            {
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
            Some(
                v @ ("system"
                | "dd/mm/yyyy"
                | "dd/mmmm/yyyy"
                | "mm/dd/yyyy"
                | "yyyy-mm-dd"
                | "d mmm yyyy"),
            ) => Ok(json!(v)),
            _ => Err(
                "Date format must be system, dd/mm/yyyy, dd/mmmm/yyyy, mm/dd/yyyy, yyyy-mm-dd, or d mmm yyyy",
            ),
        },
        "translateTargetLanguage" => {
            language(payload.as_str(), false).map(|lang| json!(lang.code()))
        }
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
                (Some(f), Some(l), Some(r)) => {
                    Ok(json!({ "folders": f, "list": l, "reading": r }))
                }
                _ => Err("Layout panes must be folder, list, and reading widths"),
            }
        }
        "mailView" => {
            let obj = payload.as_object().ok_or(
                "Mail view must use right, bottom, or window and a list height from 200 to 1600",
            )?;
            let layout = obj
                .get("layout")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "right" | "bottom" | "window"));
            let list_height = obj.get("listHeight").and_then(|v| int_in(v, 200, 1600));
            match (layout, list_height) {
                (Some(l), Some(h)) => Ok(json!({ "layout": l, "listHeight": h })),
                _ => Err(
                    "Mail view must use right, bottom, or window and a list height from 200 to 1600",
                ),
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
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "active" | "later" | "done" | "existing"));
            let step = obj.get("step").and_then(|v| int_in(v, 0, 5));
            match (status, step) {
                (Some(s), Some(st)) => {
                    let account_id = obj
                        .get("accountId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let units: Vec<u16> = account_id.encode_utf16().take(256).collect();
                    Ok(json!({
                        "status": s,
                        "step": st,
                        "accountId": String::from_utf16_lossy(&units),
                    }))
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
                    obj.get("accountId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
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
        "sidebarCollapsedFolders" | "brainCompose" | "mailColumnWidths" => {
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

pub(crate) fn receipt_render_script_blocked(
    loaded: bool,
    saw_executed_title: bool,
    raw_probe: Option<&str>,
    probe_error: Option<&str>,
) -> bool {
    if !loaded || saw_executed_title {
        return false;
    }
    if let Some(raw) = raw_probe {
        return matches!(raw, "" | "\"\"" | "\"clean\"" | "null");
    }
    probe_error.is_some()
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

    fn minimal_zip_bytes() -> Vec<u8> {
        let name = b"hello.txt";
        let local_header_len = 30 + name.len();
        let mut out = Vec::new();
        // Local file header
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        let cd_start = out.len() as u32;
        debug_assert_eq!(cd_start as usize, local_header_len);
        // Central directory header
        out.extend_from_slice(&0x02014b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&5u32.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name);
        let cd_size = (out.len() as u32) - cd_start;
        // End of central directory
        out.extend_from_slice(&0x06054b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_start.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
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
             INSERT INTO folders VALUES ('syn-1', 'Trash', 'Trash', 'trash');
             INSERT INTO folders VALUES ('syn-1', 'Spam', 'Spam', 'spam');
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
             CREATE TABLE zip_attachments (account_id TEXT, email_id TEXT, attachment_id TEXT, filename TEXT, data BLOB);
             INSERT INTO messages VALUES (
               'm-1', 'syn-1', 'INBOX', 'Quarterly Invoice', 'sender@example.invalid', 'sender@example.invalid', 'Alice',
               '2026-07-10T10:00:00Z', 'header', 1784500000000, 1, 1, 1, '',
               'thr-1', 'Invoice attached', 'Please review invoice #42.', '<p>Please review invoice #42.</p>',
               '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<m1@example.invalid>', NULL
             );
             INSERT INTO messages VALUES (
               'm-2', 'syn-1', 'Archive', 'Followup', 'bob@example.invalid', 'bob@example.invalid', 'Bob',
               '2026-07-11T10:00:00Z', 'header', 1783764000000, NULL, NULL, 1, '',
               'thr-1', 'Followup', 'Second in thread.', NULL,
               '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<m2@example.invalid>', NULL
             );
             INSERT INTO messages VALUES (
               'm-draft', 'syn-1', 'INBOX', 'Draft', 'owner@example.invalid', 'owner@example.invalid', 'Owner',
               '2026-07-12T10:00:00Z', 'header', 1783850400000, 0, 1, 1, '',
               NULL, 'Draft', 'Draft body.', NULL, '[]', '[]', '[]', '[]', 1, 0, NULL, NULL
             );
             INSERT INTO messages VALUES (
               'm-incomplete', 'syn-1', 'INBOX', 'Partial', 'bob@example.invalid', 'bob@example.invalid', 'Bob',
               '2026-07-13T10:00:00Z', 'header', 1783936800000, 1, 1, 0, '',
               NULL, 'Partial', 'Partial body.', NULL, '[]', '[]', '[]', '[]', 0, 0, '<mi@example.invalid>', NULL
             );
             INSERT INTO messages VALUES (
               'm-warn', 'syn-1', 'INBOX', 'Warn', 'bob@example.invalid', 'bob@example.invalid', 'Bob',
               '2026-07-14T10:00:00Z', 'header', 1784023200000, 1, 1, 1, 'Truncated',
               NULL, 'Warn', 'Warn body.', NULL, '[]', '[]', '[]', '[]', 0, 0, '<mw@example.invalid>', NULL
             );
             INSERT INTO messages VALUES (
               'm-trash', 'syn-1', 'Trash', 'Trashed', 'bob@example.invalid', 'bob@example.invalid', 'Bob',
               '2026-07-15T10:00:00Z', 'header', 1784109600000, 0, 1, 1, '',
               NULL, 'Trash', 'Trashed body.', NULL, '[]', '[]', '[]', '[]', 0, 0, '<mt@example.invalid>', NULL
             );
             INSERT INTO messages VALUES (
               'm-spam', 'syn-1', 'Spam', 'Spammed', 'bob@example.invalid', 'bob@example.invalid', 'Bob',
               '2026-07-16T10:00:00Z', 'header', 1784196000000, 0, 1, 1, '',
               NULL, 'Spam', 'Spam body.', NULL, '[]', '[]', '[]', '[]', 0, 0, '<ms@example.invalid>', NULL
             );
             INSERT INTO message_fts VALUES ('quarterly', 'm-1', 'subject');
             INSERT INTO message_fts VALUES ('invoice', 'm-1', 'subject');
             INSERT INTO message_fts VALUES ('42', 'm-1', 'body');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO zip_attachments VALUES ('syn-1', 'm-1', 'att-zip', 'bundle.zip', ?1)",
            [minimal_zip_bytes()],
        )
        .unwrap();

        let tdb = Connection::open(dir.join(TEMPLATES_DB)).unwrap();
        tdb.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             INSERT INTO accounts VALUES ('syn-1');
             CREATE TABLE mail_templates (id TEXT PRIMARY KEY, account_id TEXT, name TEXT, subject TEXT, html_body TEXT);
             INSERT INTO mail_templates VALUES ('tpl-1', 'syn-1', 'Greeting', 'Hello', '<p>Hi</p>');",
        )
        .unwrap();
    }

    #[test]
    fn settings_window_state_sqlite_fts_templates_zip_bot_and_receipt_pdf_work_in_isolated_profile()
    {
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

        // Templates snapshot + error envelope
        let tpls = live.reply(
            Window::Main,
            &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "syn-1" } }),
        );
        assert_eq!(tpls["value"]["success"], true);
        assert_eq!(tpls["value"]["data"][0]["name"], "Greeting");
        let bad_tpl = live.reply(
            Window::Main,
            &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "missing" } }),
        );
        assert_eq!(bad_tpl["value"]["success"], false);
        assert_eq!(bad_tpl["value"]["error"]["code"], "template_mailbox");

        // ZIP directory preview
        let zip_preview = live.reply(
            Window::Main,
            &json!({ "channel": "mail:previewAttachmentData", "payload": {
                "accountId": "syn-1", "emailId": "m-1", "attachmentId": "att-zip", "filename": "bundle.zip"
            } }),
        );
        assert_eq!(zip_preview["value"]["success"], true);
        assert_eq!(zip_preview["value"]["data"]["type"], "zip");
        assert_eq!(
            zip_preview["value"]["data"]["entries"][0]["name"],
            "hello.txt"
        );

        // Read-only bot status (no credentials/secrets; write/grant channels stay closed)
        let bot = live.reply(Window::Main, &json!({ "channel": "bot:getAccess" }));
        assert_eq!(bot["value"]["enabled"], false);
        assert_eq!(bot["value"]["grants"], json!([]));
        assert_eq!(bot["value"]["accounts"][0]["accountId"], "syn-1");
        let bot_mint = live.reply(
            Window::Main,
            &json!({ "channel": "bot:mintGrant", "payload": {} }),
        );
        assert_eq!(bot_mint["error"], "Unsupported channel");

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
        let preview2 = live.start_receipt_preview(1024);
        assert!(preview2["value"]["id"].as_u64().is_some());
        live.cancel_receipt_preview();
        assert!(live.start_receipt_preview(1024)["value"]["id"]
            .as_u64()
            .is_some());
        live.cancel_receipt_preview();

        // Nullable unread/has_body in map_summary_row
        let archive = live.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "Archive" } }),
        );
        assert_eq!(archive["value"]["success"], true);
        assert_eq!(archive["value"]["data"]["emails"][0]["id"], "m-2");
        assert_eq!(archive["value"]["data"]["emails"][0]["unread"], false);
        assert_eq!(archive["value"]["data"]["emails"][0]["hasBody"], false);

        // Main openEmail retains thread (allow_thread = true)
        let main_open = live.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "syn-1", "emailId": "m-1" } }),
        );
        assert_eq!(main_open["value"]["success"], true);
        assert_eq!(main_open["value"]["data"]["isThread"], true);
        assert_eq!(
            main_open["value"]["data"]["threadMessages"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Reader open/close lifecycle, seed isolation, thread suppression, local-link boundaries & live read counter
        let opened_reader = live.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "syn-1", "messageId": "m-1" } }),
        );
        assert_eq!(opened_reader["openReader"], true);
        let seed = live.reply(Window::Reader, &json!({ "channel": "reader:pullSeed" }));
        assert_eq!(seed["value"]["messageId"], "m-1");
        let reader_open = live.reply(
            Window::Reader,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "syn-1", "emailId": "m-1" } }),
        );
        assert_eq!(reader_open["value"]["success"], true);
        assert_eq!(reader_open["value"]["data"]["isThread"], false);
        assert_eq!(reader_open["value"]["data"]["threadMessages"], json!([]));
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "mail:openEmail", "payload": { "accountId": "syn-1", "emailId": "m-2" } }),
            )["error"],
            "Unknown message"
        );
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "mail:prepareSummary", "payload": { "reqId": "rx", "accountId": "syn-1", "emailId": "m-2", "bodyEpoch": 0 } }),
            )["error"],
            "Unknown message"
        );
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": "m-2" } }),
            )["error"],
            "Unknown message"
        );
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "link": "morrow://local/syn-1/m-1" } }),
            )["error"],
            "Unknown message"
        );
        assert_eq!(
            live.reply(
                Window::Main,
                &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "link": "morrow://local/syn-1/m-1" } }),
            )["value"]["ok"],
            false
        );
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": "m-1", "proof": "a1".repeat(32) } }),
            )["value"]["ok"],
            false
        );
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 1 } }),
            )["value"]["ok"],
            false
        );
        for blocked_id in ["m-draft", "m-incomplete", "m-warn", "m-trash", "m-spam"] {
            assert_eq!(
                live.reply(
                    Window::Main,
                    &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": blocked_id, "bodyEpoch": 0 } }),
                )["value"]["ok"],
                false,
                "local link unexpectedly allowed for {blocked_id}"
            );
        }
        let good_link = live.reply(
            Window::Reader,
            &json!({ "channel": "reader:copyLocalMessageLink", "payload": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 0 } }),
        );
        assert_eq!(good_link["value"], json!({ "ok": true }));
        assert!(live
            .smoke_clipboard_text()
            .is_some_and(|link| link.starts_with(local_link::PREFIX)));

        // Reader close clears Reader-scoped translation/summary state without clearing Main's
        let main_sum = live.reply(
            Window::Main,
            &json!({ "channel": "mail:prepareSummary", "payload": { "reqId": "ms1", "accountId": "syn-1", "emailId": "m-1", "bodyEpoch": 0 } }),
        );
        let main_plan_id = main_sum["value"]["data"]["planId"]
            .as_str()
            .unwrap()
            .to_owned();
        let reader_sum = live.reply(
            Window::Reader,
            &json!({ "channel": "mail:prepareSummary", "payload": { "reqId": "rs1", "accountId": "syn-1", "emailId": "m-1", "bodyEpoch": 0 } }),
        );
        let reader_plan_id = reader_sum["value"]["data"]["planId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            live.reply(
                Window::Reader,
                &json!({ "channel": "mail:translateStart", "payload": { "reqId": "rt1", "targetLanguage": "en", "nodes": [{ "node_id": "n1", "text": "Hi" }] } }),
            )["value"]["success"],
            true
        );
        assert_eq!(
            live.reply(
                Window::Main,
                &json!({ "channel": "mail:translateStart", "payload": { "reqId": "mt1", "targetLanguage": "en", "nodes": [{ "node_id": "n1", "text": "Hi" }] } }),
            )["value"]["success"],
            true
        );
        live.close_reader();
        assert_eq!(
            live.reply(Window::Reader, &json!({ "channel": "reader:pullSeed" }))["error"],
            "Reader is closed"
        );
        assert!(!live.summary_plans.contains_key(&reader_plan_id));
        assert!(live.summary_plans.contains_key(&main_plan_id));
        assert!(!live
            .active_translations
            .contains_key(&(true, "rt1".to_owned())));
        assert!(live
            .active_translations
            .contains_key(&(false, "mt1".to_owned())));
        assert!(live.counts() > 0);

        // Strict X.Y.Z semver validation on changelogSeen
        assert_eq!(
            live.reply(
                Window::Main,
                &json!({ "channel": "morrow:configSetChangelogSeen", "payload": "2.4.1-beta.1" }),
            )["value"],
            "2.4.1-beta.1"
        );
        for bad_ver in ["1.2", "1.2.3.4", "v1.2.3", "1..2", "1.2.a", "1.2.3-", ""] {
            assert_eq!(
                live.reply(
                    Window::Main,
                    &json!({ "channel": "morrow:configSetChangelogSeen", "payload": bad_ver }),
                )["error"],
                "Changelog version must look like 1.2.3",
                "bad changelogSeen admitted: {bad_ver}"
            );
        }

        // Credential & destructive boundaries stay closed
        for channel in [
            "mail:connectImapSmtp",
            "mail:oauthStatus",
            "mail:send",
            "mail:delete",
            "host:aiTest",
        ] {
            let denied = live.reply(Window::Main, &json!({ "channel": channel, "payload": {} }));
            assert_eq!(denied["error"], "Unsupported channel", "{channel}");
        }
    }

    #[test]
    fn rejects_non_temp_paths_and_sqlite_sidecars() {
        let non_temp = tempfile::Builder::new()
            .prefix("other-dir-")
            .tempdir()
            .unwrap();
        assert!(LiveProfile::new(non_temp.path().to_owned()).is_err());

        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        fs::write(dir.path().join("mail.sqlite-wal"), b"wal").unwrap();
        let mut live = LiveProfile::new(dir.path().to_owned()).unwrap();
        let res = live.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
        assert_eq!(res["value"]["success"], false);
        assert_eq!(res["value"]["error"]["code"], "mail_sidecar");
    }

    #[test]
    fn receipt_html_tokenizer_handles_sec06_edge_cases_and_matches_htmlparser2() {
        let email = |html: &str| document::Email {
            subject: Some("Receipt".into()),
            from_address: Some("billing@example.test".into()),
            date: Some("2026-12-05T09:14:02.001+0800".into()),
            html_body: Some(html.into()),
            has_body: true,
            body_complete: true,
            ..document::Email::default()
        };

        // 1. style="display:none", entity-obfuscated style, and non-hidden lookalike (diſplay:none)
        let styled = document::receipt_html(
            &email(
                r#"<div style="display:none">secret-a</div><p style="visibility: hidden !important;">secret-b</p><span style="display&#58;none">secret-c</span><span style='diſplay:none'>visible-d</span>"#,
            ),
            "html",
            tokenize_simple_html,
        )
        .unwrap();
        assert!(!styled.contains("secret-a"));
        assert!(!styled.contains("secret-b"));
        assert!(!styled.contains("secret-c"));
        assert!(styled.contains("visible-d"));
        assert!(!styled.contains("display"));

        // 2. Quoted '>' inside attributes and unquoted/malformed quotes must not break parsing or hang
        let quoted_gt = document::receipt_html(
            &email(r#"<div title="a>b<script>" data-x='foo</p>>bar'>ok-quoted</div><div a=x"y>z">q1</div><div a"b>c">q2</div><div data-note=don't>ok-unquoted-apos</div>"#),
            "html",
            tokenize_simple_html,
        )
        .unwrap();
        assert!(quoted_gt.contains("<div>ok-quoted</div>"));
        assert!(quoted_gt.contains("ok-unquoted-apos"));
        assert!(!quoted_gt.contains("data-x"));
        assert!(!quoted_gt.contains("script"));

        // 3. Malformed <script> contents, <script/> non-self-closing, comments with '>', and unclosed <script> at EOF
        let malformed_script = document::receipt_html(
            &email(
                r#"<!-- comment > <b> --><div>before</div><script>const s = "<div>"; if (a < b) alert(1);</script><script/>injected()</script><p>after</p><script>unclosed-eof"#,
            ),
            "html",
            tokenize_simple_html,
        )
        .unwrap();
        assert!(malformed_script.contains("<div>before</div><p>after</p>"));
        assert!(!malformed_script.contains("alert(1)"));
        assert!(!malformed_script.contains("injected()"));
        assert!(!malformed_script.contains("unclosed-eof"));
        assert!(!malformed_script.contains("comment"));

        // 3b. Multibyte UTF-8 immediately after "</" inside rawtext tags must not slice mid-codepoint
        let utf8_rawtext = document::receipt_html(
            &email(
                r#"<style>/* </中文> */</style><script>"</a中文>"</script><title>標題</中文></title><textarea></中文>內文</textarea><p>safe-after</p>"#,
            ),
            "html",
            tokenize_simple_html,
        )
        .unwrap();
        assert!(utf8_rawtext.contains("<p>safe-after</p>"));
        assert!(!utf8_rawtext.contains("</中文>"));
        assert!(!utf8_rawtext.contains("內文"));

        // 4. Shared htmlparser2 parity corpus (void <img>, implicit <th>/<td>/<tr>/<p> close, entities, hidden attrs)
        let corpus = concat!(
            r#"<h1>已付款 &amp; &#x1f603;</h1><table><tr><th rowspan="0" colspan=" 003 ">港幣<td>30.00</table>"#,
            r#"<span style="color:red;"#,
            "\u{feff}",
            r#"DISPLAY : none !important;">hidden</span><span hidden>hidden</span>"#,
            r#"<script>bad()</script><svg><text>hidden</text></svg><a href="https://example.test">備註</a>"#,
            "<img src=\"cid:private\"><pre>首行\r\n次行&#x0A;尾行</pre><p>1 < 2 未閉合"
        );
        let rendered =
            document::receipt_html(&email(corpus), "html", tokenize_simple_html).unwrap();
        assert!(rendered.contains(r#"<h1>已付款 &amp; 😃</h1>"#));
        assert!(rendered.contains(r#"<th colspan="3" rowspan="0">港幣</th><td>30.00</td>"#));
        assert!(!rendered.contains(">hidden<"));
        assert!(!rendered.contains("bad()"));
        assert!(rendered.contains("<pre>首行\r\n次行\n尾行</pre>"));
        assert!(rendered.contains("<p>1 &lt; 2 未閉合</p>"));
    }

    #[test]
    fn receipt_render_script_blocked_handles_probe_results_errors_and_fail_closed() {
        assert!(!receipt_render_script_blocked(
            false,
            false,
            Some("\"clean\""),
            None
        ));
        assert!(!receipt_render_script_blocked(
            true,
            true,
            Some("\"clean\""),
            None
        ));
        assert!(!receipt_render_script_blocked(
            true,
            true,
            None,
            Some("script disabled")
        ));
        assert!(!receipt_render_script_blocked(
            true,
            false,
            Some("\"executed\""),
            None
        ));
        assert!(!receipt_render_script_blocked(
            true,
            false,
            Some("\"executed\""),
            Some("ignored")
        ));
        assert!(!receipt_render_script_blocked(
            true,
            false,
            Some("\"other\""),
            None
        ));
        assert!(!receipt_render_script_blocked(true, false, None, None));

        assert!(receipt_render_script_blocked(
            true,
            false,
            Some("\"clean\""),
            None
        ));
        assert!(receipt_render_script_blocked(
            true,
            false,
            Some("\"\""),
            None
        ));
        assert!(receipt_render_script_blocked(true, false, Some(""), None));
        assert!(receipt_render_script_blocked(
            true,
            false,
            Some("null"),
            None
        ));
        assert!(receipt_render_script_blocked(
            true,
            false,
            None,
            Some("Script evaluation failed")
        ));
    }

    #[test]
    fn sec03_aead_local_link_clipboard_sink_tamper_and_cross_profile() {
        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let mut live = LiveProfile::new(dir.path().to_owned()).unwrap();

        let copy = live.reply(
            Window::Main,
            &json!({
                "channel": "reader:copyLocalMessageLink",
                "payload": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 0 }
            }),
        );
        assert_eq!(copy["value"], json!({ "ok": true }));
        let link = live
            .smoke_clipboard_text()
            .expect("minted AEAD link in MemoryClipboardSink")
            .to_owned();
        assert!(link.starts_with(local_link::PREFIX));

        assert_eq!(
            live.resolve_local_link(&link),
            Ok(local_link::Target {
                account_id: "syn-1".to_owned(),
                message_id: "m-1".to_owned(),
            })
        );

        let opened = live.open_local_message_link(Some(&link)).unwrap();
        assert_eq!(
            opened,
            json!({ "accountId": "syn-1", "messageId": "m-1", "keepUnread": true })
        );
        assert_eq!(live.last_link_notice(), None);
        live.close_reader();

        // Tamper ciphertext
        let token = link.strip_prefix(local_link::PREFIX).unwrap();
        let mut ct_bytes = token.as_bytes().to_vec();
        let idx = ct_bytes.len() - 3;
        ct_bytes[idx] = if ct_bytes[idx] == b'A' { b'B' } else { b'A' };
        let tampered = format!(
            "{}{}",
            local_link::PREFIX,
            String::from_utf8(ct_bytes).unwrap()
        );
        assert_eq!(
            live.resolve_local_link(&tampered),
            Err(local_link::LinkError::DecryptionFailed)
        );
        assert_eq!(
            live.open_local_message_link(Some(&tampered)),
            Err(LOCAL_LINK_UNAVAILABLE)
        );
        assert_eq!(live.last_link_notice(), Some(LOCAL_LINK_UNAVAILABLE));

        // Cross-profile AAD rejection even with copied DB and key
        let other = temp_profile();
        seed_synthetic_db(other.path());
        fs::copy(
            dir.path().join(local_link::KEY_FILE),
            other.path().join(local_link::KEY_FILE),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(
                other.path().join(local_link::KEY_FILE),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let mut other_live = LiveProfile::new(other.path().to_owned()).unwrap();
        assert_eq!(
            other_live.resolve_local_link(&link),
            Err(local_link::LinkError::DecryptionFailed)
        );
        assert_eq!(
            other_live.reply(
                Window::Main,
                &json!({ "channel": "reader:open", "payload": { "link": link } }),
            )["error"],
            LOCAL_LINK_UNAVAILABLE
        );

        // DB change invalidates proof
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "UPDATE messages SET subject = 'Changed' WHERE id = 'm-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            live.resolve_local_link(&link),
            Err(local_link::LinkError::ProofMismatch)
        );
    }

    #[test]
    fn windows_protocol_registration_preserves_external_handlers() {
        use crate::windows_protocol::{
            register_message_link_protocol, ProtocolRegistry, RegistryHive,
            PROTOCOL_COMMAND_SUBKEY, PROTOCOL_REGISTER_ERROR, PROTOCOL_SUBKEY,
        };

        #[derive(Default)]
        struct MockRegistry {
            hkcu_cmd: Option<String>,
            hkcu_url_proto: bool,
            hklm_cmd: Option<String>,
            writes: usize,
        }

        impl ProtocolRegistry for MockRegistry {
            fn read_default_string(
                &self,
                hive: RegistryHive,
                subkey: &str,
            ) -> Result<Option<String>, String> {
                if subkey != PROTOCOL_COMMAND_SUBKEY {
                    return Ok(None);
                }
                Ok(match hive {
                    RegistryHive::CurrentUser => self.hkcu_cmd.clone(),
                    RegistryHive::LocalMachine => self.hklm_cmd.clone(),
                })
            }

            fn has_url_protocol(&self, hive: RegistryHive, subkey: &str) -> Result<bool, String> {
                Ok(hive == RegistryHive::CurrentUser
                    && subkey == PROTOCOL_SUBKEY
                    && self.hkcu_url_proto)
            }

            fn write_protocol_handler(
                &mut self,
                _protocol_subkey: &str,
                _command_subkey: &str,
                _description: &str,
                command: &str,
            ) -> Result<(), String> {
                self.hkcu_cmd = Some(command.to_owned());
                self.hkcu_url_proto = true;
                self.writes += 1;
                Ok(())
            }
        }

        let our_exe = Path::new(r"C:\Apps\MorrowMail\morrow-desktop-windows.exe");
        let mut reg = MockRegistry::default();
        assert_eq!(
            register_message_link_protocol(&mut reg, our_exe, None),
            Ok(())
        );
        assert_eq!(reg.writes, 1);
        // Re-check is idempotent
        assert_eq!(
            register_message_link_protocol(&mut reg, our_exe, None),
            Ok(())
        );
        assert_eq!(reg.writes, 1);

        // External association in HKCU must NOT be overwritten
        let mut ext = MockRegistry {
            hkcu_cmd: Some(r#""C:\OtherApp\other.exe" "%1""#.to_owned()),
            hkcu_url_proto: true,
            hklm_cmd: None,
            writes: 0,
        };
        assert_eq!(
            register_message_link_protocol(&mut ext, our_exe, None),
            Err(PROTOCOL_REGISTER_ERROR)
        );
        assert_eq!(ext.writes, 0);
        assert_eq!(
            ext.hkcu_cmd.as_deref(),
            Some(r#""C:\OtherApp\other.exe" "%1""#)
        );

        // External association in HKLM must also prevent hijack
        let mut hklm_ext = MockRegistry {
            hklm_cmd: Some(r#""C:\Program Files\Other\mail.exe" "%1""#.to_owned()),
            ..MockRegistry::default()
        };
        assert_eq!(
            register_message_link_protocol(&mut hklm_ext, our_exe, None),
            Err(PROTOCOL_REGISTER_ERROR)
        );
        assert_eq!(hklm_ext.writes, 0);
    }

    #[test]
    fn single_instance_lock_and_loopback_bearer_handoff() {
        use crate::single_instance::{
            acquire_or_handoff, extract_message_link_args, AcquireOutcome, HANDOFF_FILE,
        };
        use std::io::{BufRead, BufReader};
        use std::net::{Ipv4Addr, SocketAddr, TcpStream};
        use std::sync::{mpsc, Arc, Mutex};
        use std::time::Duration;

        let dir = temp_profile();
        let (tx, rx) = mpsc::channel();
        let tx = Arc::new(Mutex::new(tx));
        let tx_cb = Arc::clone(&tx);
        let guard = match acquire_or_handoff(dir.path(), &[], move |args| {
            let _ = tx_cb.lock().unwrap().send(args);
        })
        .unwrap()
        {
            AcquireOutcome::Primary(guard) => guard,
            AcquireOutcome::SecondaryForwarded => panic!("expected primary"),
        };

        // Wrong bearer token must be rejected
        let mut bad_stream = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, guard.port())),
            Duration::from_secs(1),
        )
        .unwrap();
        bad_stream
            .write_all(b"{\"token\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"args\":[\"morrow-message://open/v1/abc\"]}\n")
            .unwrap();
        let mut resp = String::new();
        BufReader::new(bad_stream).read_line(&mut resp).unwrap();
        assert_eq!(resp.trim(), "ERR");
        assert!(rx.try_recv().is_err());

        // Valid secondary handoff delivers morrow-message:// link
        let link = "morrow-message://open/v1/abc";
        let outcome = acquire_or_handoff(dir.path(), &[link.to_owned()], |_| {
            panic!("secondary should not start listener")
        })
        .unwrap();
        assert!(matches!(outcome, AcquireOutcome::SecondaryForwarded));
        let received = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            extract_message_link_args(&received),
            Some(Some(link.to_owned()))
        );
        assert_eq!(
            extract_message_link_args(&[link.to_owned(), link.to_owned()]),
            Some(None)
        );

        drop(guard);
        assert!(!dir.path().join(HANDOFF_FILE).exists());
    }

    #[test]
    fn sandboxed_secrets_store_and_updater_quiescence_with_journal_recovery() {
        let dir = temp_profile();
        seed_synthetic_db(dir.path());
        let mail_bytes_before = fs::read(dir.path().join(MAIL_DB)).unwrap();

        // Seed interrupted swap inside isolated profile dir
        let canon_dir = strip_windows_verbatim(fs::canonicalize(dir.path()).unwrap());
        let target_dir = canon_dir.join("app-target");
        let staging_dir = canon_dir.join(".morrow-update-0.9.9");
        let backup_dir = staging_dir.join("previous.app");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join("sentinel.txt"), b"restored-ok").unwrap();
        let journal_path = staging_dir.join("journal.json");
        fs::write(
            &journal_path,
            json!({
                "state": "swapping",
                "version": "0.9.9",
                "target": target_dir.to_string_lossy(),
                "sha256": "0".repeat(64),
                "size": 128
            })
            .to_string(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&journal_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let mut live = LiveProfile::new(dir.path().to_owned()).unwrap();
        assert_eq!(
            fs::read(target_dir.join("sentinel.txt")).unwrap(),
            b"restored-ok"
        );
        assert_eq!(
            fs::read(dir.path().join(MAIL_DB)).unwrap(),
            mail_bytes_before
        );

        // Secrets store is strictly sandboxed (MemoryStore + collision-free filenames)
        let k1 = SecretKey::new("a:b".to_owned()).unwrap();
        let k2 = SecretKey::new("a_b".to_owned()).unwrap();
        assert_ne!(k1.dpapi_filename(), k2.dpapi_filename());
        assert_eq!(k1.legacy_dpapi_filename(), k2.legacy_dpapi_filename());
        live.secret_store.set(
            SecretKey::new("syn-1".to_owned()).unwrap(),
            VaultRecord::from_storage("synthetic-token".to_owned()),
        );
        assert_eq!(
            live.secret_store
                .get(&SecretKey::new("syn-1".to_owned()).unwrap())
                .map(VaultRecord::as_storage),
            Some("synthetic-token")
        );
        assert!(live
            .secret_store
            .delete(&SecretKey::new("syn-1".to_owned()).unwrap())
            .is_some());
        assert_eq!(live.sandbox_status()["secrets"]["mode"], "memory");

        // Updater state + quiescence handshake
        let state = live.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
        assert_eq!(state["value"]["platform"], "win32");
        assert_eq!(state["value"]["recovery"][0]["recovered"], true);

        live.seed_smoke_update_ready("1.2.3");
        let install = live.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
        let nonce = install["updatePrepareForInstall"]["nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(install["value"]["installing"], true);

        let rejected = live.reply(
            Window::Main,
            &json!({ "channel": "host:updatePrepared", "payload": { "nonce": nonce, "ok": false } }),
        );
        assert_eq!(rejected["updateResume"]["nonce"], nonce);
        assert_eq!(rejected["updateState"]["installing"], false);
        assert!(rejected["updateState"]["error"].as_str().is_some());

        // Mark startup ready
        live.reply(
            Window::Main,
            &json!({ "channel": "host:updateStartupReady" }),
        );
        let ready_state = live.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
        assert_eq!(ready_state["value"]["startupReady"], true);
    }
}
