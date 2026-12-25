use crate::{
    contract, ipc, manage, Backend, Call, Failure, Grant, Reply, API_VERSION, CAPABILITY,
    MAX_RESPONSE, PORT,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use time::format_description::well_known::iso8601::{Config, TimePrecision};
use time::format_description::well_known::{Iso8601, Rfc3339};
use time::OffsetDateTime;
use tokio::sync::oneshot;
use uuid::Uuid;

pub const STALE_AFTER_SECONDS: u64 = 300;
pub const SYNC_WINDOW_DAYS: u64 = 180;
pub const MAX_ACCOUNTS: usize = 5;
pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 50;
pub const DEFAULT_BODY_BYTES: usize = 8 * 1024;
pub const MAX_BODY_BYTES: usize = 32 * 1024;
pub const SUBJECT_BYTES: usize = 512;
pub const SENDER_BYTES: usize = 320;
pub const SNIPPET_BYTES: usize = 512;
pub const MAX_RECIPIENTS: usize = 50;
pub const CORPUS_CAP: usize = 50_000;

pub const CALLS_PER_MINUTE: u32 = 60;
pub const BURST: u32 = 10;
pub const GLOBAL_PER_MINUTE: u32 = 120;
pub const SEARCHES_PER_MINUTE: u32 = 10;
pub const BODIES_PER_MINUTE: u32 = 20;
pub const CLIENT_CONCURRENCY: usize = 2;
pub const GLOBAL_CONCURRENCY: usize = 4;
pub const BYTES_PER_MINUTE: u64 = 1024 * 1024;
pub const BYTES_PER_DAY: u64 = 10 * 1024 * 1024;

pub const DRAFTS_PER_DAY: usize = 10;
pub const DRAFTS_PENDING: usize = 20;
pub const DRAFT_TTL_MS: i64 = 24 * 60 * 60 * 1000;

pub const SEND_PER_GRANT_PER_MINUTE: usize = 1;
pub const SEND_PER_GRANT_PER_DAY: usize = 10;
pub const SEND_PER_INSTALLATION_PER_DAY: usize = 20;
pub const MAX_RECEIPTS: usize = 500;

const OPERATION_ORDER: [&str; 14] = [
    "bridge.describe",
    "accounts.list",
    "mail.list_cached",
    "mail.search_cached",
    "mail.get_cached",
    "mail.attachment.get",
    "health.get",
    "agent.proposals.list",
    "draft.proposals.submit",
    "draft.proposals.list",
    "mail.send",
    "mail.archive",
    "mail.mark_read",
    "mail.trash",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailActionKind {
    Archive,
    MarkRead(bool),
    Trash,
}

impl MailActionKind {
    pub fn operation_name(self) -> &'static str {
        match self {
            Self::Archive => "mail.archive",
            Self::MarkRead(_) => "mail.mark_read",
            Self::Trash => "mail.trash",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailActionState {
    Pending,
    Completed,
    Failed,
    Unknown,
    Superseded,
    NotAttempted,
}

impl MailActionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Superseded => "superseded",
            Self::NotAttempted => "not_attempted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotOpError {
    pub code: &'static str,
    pub message_id: Option<String>,
    pub audit_id: Option<String>,
    pub state: Option<String>,
    pub retry_after_ms: Option<u64>,
}

impl BotOpError {
    pub fn new(code: &'static str) -> Self {
        Self {
            code,
            message_id: None,
            audit_id: None,
            state: None,
            retry_after_ms: None,
        }
    }

    pub fn host_not_ready() -> Self {
        Self::new("HOST_NOT_READY")
    }

    pub fn not_found() -> Self {
        Self::new("NOT_FOUND")
    }

    pub fn invalid_request() -> Self {
        Self::new("INVALID_REQUEST")
    }

    pub fn unsupported_operation() -> Self {
        Self::new("UNSUPPORTED_OPERATION")
    }

    pub fn attachment_not_in_cache() -> Self {
        Self::new("ATTACHMENT_NOT_IN_CACHE")
    }

    pub fn search_budget_exceeded() -> Self {
        Self::new("SEARCH_BUDGET_EXCEEDED")
    }

    pub fn send_rejected(message_id: Option<String>) -> Self {
        Self {
            code: "SEND_REJECTED",
            message_id,
            audit_id: None,
            state: Some("rejected".to_owned()),
            retry_after_ms: None,
        }
    }

    pub fn send_outcome_unknown(message_id: Option<String>) -> Self {
        Self {
            code: "SEND_OUTCOME_UNKNOWN",
            message_id,
            audit_id: None,
            state: Some("unknown".to_owned()),
            retry_after_ms: None,
        }
    }

    pub fn internal() -> Self {
        Self::new("INTERNAL")
    }

    fn into_failure(self) -> Failure {
        Failure {
            code: self.code,
            retry_after_ms: self.retry_after_ms,
            audit_id: self.audit_id,
            state: self.state,
            message_id: self.message_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAccountInfo {
    pub account_id: String,
    pub email: String,
    pub display_name: String,
    pub provider: String,
    pub auth_kind: String,
    pub reauthentication: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderSyncMeta {
    pub synced_at_ms: Option<i64>,
    pub window_done: bool,
    pub sync_horizon_days: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountCacheStats {
    pub total_messages: usize,
    pub bodies_complete: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedAttachmentInfo {
    pub index: usize,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
    pub inline: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedMessageSummary {
    pub message_id: String,
    pub account_id: String,
    pub folder_id: String,
    pub subject: String,
    pub from: String,
    pub date: Option<String>,
    pub snippet: String,
    pub unread: bool,
    pub body_cached: bool,
    pub has_attachments: bool,
    pub attachment_count: usize,
    pub snoozed: bool,
    pub field_truncation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedBody {
    pub kind: String,
    pub text: String,
    pub complete: bool,
    pub truncated: bool,
    pub returned_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct CachedMessageDetail {
    pub summary: CachedMessageSummary,
    pub to: Vec<String>,
    pub attachments: Option<Vec<CachedAttachmentInfo>>,
    pub body: CachedBody,
    pub warnings: Vec<String>,
    pub folders: Vec<FolderSyncMeta>,
    pub cache_stats: AccountCacheStats,
}

#[derive(Debug, Clone)]
pub struct CachedMessageList {
    pub items: Vec<CachedMessageSummary>,
    pub more_available: bool,
    pub warnings: Vec<String>,
    pub folders: Vec<FolderSyncMeta>,
    pub cache_stats: AccountCacheStats,
}

#[derive(Debug, Clone)]
pub struct AccountHealthSnapshot {
    pub sync_state: String,
    pub last_observed_at: Option<String>,
    pub paused_until: Option<String>,
    pub needs_reauth: bool,
    pub folders: Vec<FolderSyncMeta>,
    pub cache_stats: AccountCacheStats,
}

#[derive(Debug, Clone)]
pub struct AgentProposalItem {
    pub proposal_id: String,
    pub account_id: String,
    pub message_id: String,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AgentProposalList {
    pub items: Vec<AgentProposalItem>,
    pub more_available: bool,
}

#[derive(Debug, Clone)]
pub struct SendMailReq {
    pub account_id: String,
    pub from_address: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub in_reply_to_message_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SendMailOutcome {
    pub message_id: String,
    pub from_address: String,
    pub accepted_recipients: Vec<String>,
    pub rejected_recipients: Vec<String>,
    pub partial_warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MailActionOutcome {
    pub state: MailActionState,
    pub action_id: Option<String>,
    pub generation: Option<u64>,
    pub undo_op_id: Option<String>,
    pub error_code: Option<String>,
    pub warning: Option<String>,
}

/// Synchronous host boundary executed inside `tokio::task::spawn_blocking`.
/// Implementations must never hold SQLite connections across async await points.
pub trait HostMailOps: Send + Sync + 'static {
    fn app_version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn account_exists(&self, account_id: &str) -> Result<bool, BotOpError> {
        Ok(self
            .list_accounts()?
            .iter()
            .any(|account| account.account_id == account_id))
    }

    fn message_exists(&self, account_id: &str, message_id: &str) -> Result<bool, BotOpError> {
        match self.get_cached_message(account_id, message_id, 1, false) {
            Ok(_) => Ok(true),
            Err(err) if err.code == "NOT_FOUND" => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn list_accounts(&self) -> Result<Vec<BotAccountInfo>, BotOpError>;

    fn list_cached_messages(
        &self,
        account_id: &str,
        folder: &str,
        limit: usize,
    ) -> Result<CachedMessageList, BotOpError>;

    fn search_cached_messages(
        &self,
        account_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<CachedMessageList, BotOpError>;

    fn get_cached_message(
        &self,
        account_id: &str,
        message_id: &str,
        max_body_bytes: usize,
        include_attachment_names: bool,
    ) -> Result<CachedMessageDetail, BotOpError>;

    fn get_cached_attachment_meta(
        &self,
        account_id: &str,
        message_id: &str,
        index: usize,
    ) -> Result<CachedAttachmentInfo, BotOpError>;

    fn get_account_health(&self, account_id: &str) -> Result<AccountHealthSnapshot, BotOpError>;

    fn list_agent_proposals(
        &self,
        account_id: &str,
        limit: usize,
    ) -> Result<AgentProposalList, BotOpError>;

    fn validate_send_request(
        &self,
        _account_id: &str,
        _req: &SendMailReq,
    ) -> Result<(), BotOpError> {
        Ok(())
    }

    fn send_mail(
        &self,
        account_id: &str,
        req: SendMailReq,
    ) -> Result<SendMailOutcome, BotOpError>;

    fn apply_mail_action(
        &self,
        account_id: &str,
        action: MailActionKind,
        message_id: &str,
    ) -> Result<MailActionOutcome, BotOpError>;

    fn poll_mail_action(
        &self,
        _account_id: &str,
        _message_id: &str,
        _action_id: &str,
        _generation: u64,
    ) -> Result<Option<MailActionOutcome>, BotOpError> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Call,
    Search,
    Body,
    Draft,
    Send,
}

impl CallKind {
    fn from_operation(operation: &str) -> Self {
        match operation {
            "mail.search_cached" => Self::Search,
            "mail.get_cached" => Self::Body,
            "draft.proposals.submit" => Self::Draft,
            "mail.send" => Self::Send,
            _ => Self::Call,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BudgetLimits {
    pub calls_per_minute: u32,
    pub burst: u32,
    pub global_per_minute: u32,
    pub searches_per_minute: u32,
    pub bodies_per_minute: u32,
    pub client_concurrency: usize,
    pub global_concurrency: usize,
    pub bytes_per_minute: u64,
    pub bytes_per_day: u64,
}

impl Default for BudgetLimits {
    fn default() -> Self {
        Self {
            calls_per_minute: CALLS_PER_MINUTE,
            burst: BURST,
            global_per_minute: GLOBAL_PER_MINUTE,
            searches_per_minute: SEARCHES_PER_MINUTE,
            bodies_per_minute: BODIES_PER_MINUTE,
            client_concurrency: CLIENT_CONCURRENCY,
            global_concurrency: GLOBAL_CONCURRENCY,
            bytes_per_minute: BYTES_PER_MINUTE,
            bytes_per_day: BYTES_PER_DAY,
        }
    }
}

#[derive(Default)]
struct ClientWindow {
    minute: u64,
    minute_count: u32,
    second: u64,
    second_count: u32,
    minute_bytes: u64,
}

impl ClientWindow {
    fn roll(&mut self, now_ms: u64) {
        let minute = now_ms / 60_000;
        let second = now_ms / 1_000;
        if self.minute != minute {
            self.minute = minute;
            self.minute_count = 0;
            self.minute_bytes = 0;
        }
        if self.second != second {
            self.second = second;
            self.second_count = 0;
        }
    }
}

#[derive(Default)]
struct BudgetState {
    buckets: HashMap<(String, &'static str), ClientWindow>,
    active: HashMap<String, usize>,
    global_active: usize,
    search_active: bool,
    global_minute: u64,
    global_minute_count: u32,
}

pub struct BudgetTracker {
    limits: BudgetLimits,
    state: Mutex<BudgetState>,
}

pub struct BudgetGuard {
    tracker: Arc<BudgetTracker>,
    client_id: String,
    kind: CallKind,
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.tracker.leave(&self.client_id, self.kind);
    }
}

impl BudgetTracker {
    pub fn new(limits: BudgetLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(BudgetState::default()),
        }
    }

    pub fn admit(
        self: &Arc<Self>,
        client_id: &str,
        kind: CallKind,
        bytes_today: u64,
        now_ms: u64,
    ) -> Result<BudgetGuard, u64> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let minute = now_ms / 60_000;
        if st.global_minute != minute {
            st.global_minute = minute;
            st.global_minute_count = 0;
        }
        if st.global_minute_count >= self.limits.global_per_minute {
            return Err(retry_after_minute(now_ms));
        }
        if st.global_active >= self.limits.global_concurrency {
            return Err(1000);
        }
        let mine = *st.active.get(client_id).unwrap_or(&0);
        if mine >= self.limits.client_concurrency {
            return Err(1000);
        }
        if bytes_today >= self.limits.bytes_per_day {
            return Err(retry_after_minute(now_ms));
        }
        {
            let byte_row = st
                .buckets
                .entry((client_id.to_owned(), "bytes"))
                .or_default();
            byte_row.roll(now_ms);
            if byte_row.minute_bytes >= self.limits.bytes_per_minute {
                return Err(retry_after_minute(now_ms));
            }
        }
        if kind == CallKind::Search && st.search_active {
            return Err(1000);
        }
        check_window_limit(
            st.buckets
                .entry((client_id.to_owned(), "call"))
                .or_default(),
            self.limits.calls_per_minute,
            self.limits.burst,
            now_ms,
        )?;
        match kind {
            CallKind::Search => {
                check_window_limit(
                    st.buckets
                        .entry((client_id.to_owned(), "search"))
                        .or_default(),
                    self.limits.searches_per_minute,
                    self.limits.burst,
                    now_ms,
                )?;
            }
            CallKind::Body => {
                check_window_limit(
                    st.buckets
                        .entry((client_id.to_owned(), "body"))
                        .or_default(),
                    self.limits.bodies_per_minute,
                    self.limits.burst,
                    now_ms,
                )?;
            }
            _ => {}
        }

        if let Some(row) = st.buckets.get_mut(&(client_id.to_owned(), "call")) {
            row.minute_count += 1;
            row.second_count += 1;
        }
        if kind == CallKind::Search {
            if let Some(row) = st.buckets.get_mut(&(client_id.to_owned(), "search")) {
                row.minute_count += 1;
                row.second_count += 1;
            }
            st.search_active = true;
        } else if kind == CallKind::Body {
            if let Some(row) = st.buckets.get_mut(&(client_id.to_owned(), "body")) {
                row.minute_count += 1;
                row.second_count += 1;
            }
        }
        st.global_minute_count += 1;
        st.global_active += 1;
        st.active.insert(client_id.to_owned(), mine + 1);

        Ok(BudgetGuard {
            tracker: Arc::clone(self),
            client_id: client_id.to_owned(),
            kind,
        })
    }

    pub fn commit_bytes(&self, client_id: &str, bytes: usize, now_ms: u64) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let row = st
            .buckets
            .entry((client_id.to_owned(), "bytes"))
            .or_default();
        row.roll(now_ms);
        row.minute_bytes = row.minute_bytes.saturating_add(bytes as u64);
    }

    fn leave(&self, client_id: &str, kind: CallKind) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.global_active = st.global_active.saturating_sub(1);
        match st.active.get(client_id).copied().unwrap_or(0) {
            0 | 1 => {
                st.active.remove(client_id);
            }
            n => {
                st.active.insert(client_id.to_owned(), n - 1);
            }
        }
        if kind == CallKind::Search {
            st.search_active = false;
        }
    }
}

fn retry_after_minute(now_ms: u64) -> u64 {
    (60_000 - (now_ms % 60_000)).max(1)
}

fn check_window_limit(
    row: &mut ClientWindow,
    per_minute: u32,
    burst: u32,
    now_ms: u64,
) -> Result<(), u64> {
    row.roll(now_ms);
    if row.minute_count >= per_minute {
        return Err(retry_after_minute(now_ms));
    }
    if row.second_count >= burst {
        return Err(1000);
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendReceiptRow {
    audit_id: String,
    client_id: String,
    account_id: String,
    request_id: String,
    state: String,
    payload_hash: String,
    message_id: String,
    #[serde(default)]
    from_address: String,
    #[serde(default)]
    recipients: Value,
    #[serde(default)]
    subject: String,
    claimed_at: String,
    #[serde(default)]
    finished_at: Option<String>,
    #[serde(default)]
    partial: bool,
    #[serde(default)]
    accepted_recipients: Vec<String>,
    #[serde(default)]
    rejected_recipients: Vec<String>,
    #[serde(default)]
    warning: Option<String>,
    #[serde(default)]
    error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MailActionReceiptRow {
    receipt_id: String,
    audit_id: String,
    client_id: String,
    operation: String,
    account_id: String,
    message_id: String,
    request_id: String,
    payload_hash: String,
    state: String,
    created_at: String,
    #[serde(default)]
    action_id: Option<String>,
    #[serde(default)]
    generation: Option<u64>,
    #[serde(default)]
    undo_op_id: Option<String>,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    warning: Option<String>,
}

pub(crate) enum SendClaimOutcome {
    ReplaySuccess(Value, Value),
    ReplayFailure(Failure),
    Claimed {
        audit_id: String,
        fallback_message_id: String,
    },
}

pub(crate) enum MailActionClaimOutcome {
    Replay(Value, Value),
    Claimed {
        receipt_id: String,
    },
}

pub(crate) struct MailActionClaimSpec<'a> {
    pub(crate) operation: &'a str,
    pub(crate) account_id: &'a str,
    pub(crate) message_id: &'a str,
    pub(crate) req_id: &'a str,
    pub(crate) payload_hash: &'a str,
}

pub(crate) struct AuditEntry<'a> {
    pub(crate) client_id: &'a str,
    pub(crate) operation: &'a str,
    pub(crate) code: &'a str,
    pub(crate) request_id: &'a str,
    pub(crate) duration_ms: u64,
    pub(crate) bytes: usize,
    pub(crate) account_id: &'a str,
    pub(crate) audit_id: &'a str,
}

#[derive(Debug, Clone, Copy)]
enum ReceiptKind {
    Send,
    MailAction,
}

struct PendingClaim {
    kind: ReceiptKind,
    id: String,
}

struct PendingClaimState {
    ledger: Arc<ReceiptLedger>,
    profile_dir: PathBuf,
    claim: Mutex<Option<PendingClaim>>,
    timed_out: AtomicBool,
}

impl PendingClaimState {
    fn new(ledger: Arc<ReceiptLedger>, profile_dir: PathBuf) -> Self {
        Self {
            ledger,
            profile_dir,
            claim: Mutex::new(None),
            timed_out: AtomicBool::new(false),
        }
    }

    fn arm(&self, kind: ReceiptKind, id: String) -> Result<(), Failure> {
        let already_timed_out = {
            let mut guard = self.claim.lock().unwrap_or_else(|p| p.into_inner());
            if self.timed_out.load(Ordering::SeqCst) {
                true
            } else {
                *guard = Some(PendingClaim {
                    kind,
                    id: id.clone(),
                });
                false
            }
        };
        if already_timed_out {
            return Err(match kind {
                ReceiptKind::Send => {
                    let _ = self.ledger.mark_send_unknown(&self.profile_dir, &id);
                    Failure {
                        code: "SEND_OUTCOME_UNKNOWN",
                        retry_after_ms: None,
                        audit_id: Some(id),
                        state: Some("unknown".to_owned()),
                        message_id: None,
                    }
                }
                ReceiptKind::MailAction => {
                    let _ = self.ledger.mark_mail_action_unknown(&self.profile_dir, &id);
                    Failure {
                        code: "WRITE_OUTCOME_UNCONFIRMED",
                        retry_after_ms: None,
                        audit_id: None,
                        state: Some("unknown".to_owned()),
                        message_id: None,
                    }
                }
            });
        }
        Ok(())
    }

    fn disarm_and_check_timed_out(&self) -> bool {
        let mut guard = self.claim.lock().unwrap_or_else(|p| p.into_inner());
        *guard = None;
        self.timed_out.load(Ordering::SeqCst)
    }

    fn mark_timed_out_unknown(&self) {
        let pending = {
            let mut guard = self.claim.lock().unwrap_or_else(|p| p.into_inner());
            self.timed_out.store(true, Ordering::SeqCst);
            guard.take()
        };
        if let Some(claim) = pending {
            match claim.kind {
                ReceiptKind::Send => {
                    let _ = self
                        .ledger
                        .mark_send_unknown(&self.profile_dir, &claim.id);
                }
                ReceiptKind::MailAction => {
                    let _ = self
                        .ledger
                        .mark_mail_action_unknown(&self.profile_dir, &claim.id);
                }
            }
        }
    }
}

struct CancelClaimGuard {
    state: Arc<PendingClaimState>,
    armed: bool,
}

impl CancelClaimGuard {
    fn new(state: Arc<PendingClaimState>) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
        let mut guard = self.state.claim.lock().unwrap_or_else(|p| p.into_inner());
        *guard = None;
    }
}

impl Drop for CancelClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            self.state.mark_timed_out_unknown();
        }
    }
}

pub struct ReceiptLedger {
    send_lock: Mutex<()>,
    action_lock: Mutex<()>,
}

impl Default for ReceiptLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl ReceiptLedger {
    pub fn new() -> Self {
        Self {
            send_lock: Mutex::new(()),
            action_lock: Mutex::new(()),
        }
    }

    fn send_path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("bot-send-receipts.json")
    }

    fn action_path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("bot-mail-action-receipts.json")
    }

    fn load_send_rows(profile_dir: &Path) -> Result<Vec<SendReceiptRow>, Failure> {
        let path = Self::send_path(profile_dir);
        let Some(raw) = manage::read_private_file_nofollow(&path, manage::MAX_STORE_BYTES)
            .map_err(|_| Failure::from("INTERNAL"))?
        else {
            return Ok(Vec::new());
        };
        let parsed: Value = serde_json::from_str(&raw).map_err(|_| Failure::from("INTERNAL"))?;
        let arr = match parsed {
            Value::Object(mut obj) => {
                if let Some(ver) = obj.get("version") {
                    if ver.as_i64() != Some(1) {
                        return Err(Failure::from("INTERNAL"));
                    }
                }
                match obj.remove("receipts") {
                    Some(Value::Array(arr)) => arr,
                    _ => return Err(Failure::from("INTERNAL")),
                }
            }
            _ => return Err(Failure::from("INTERNAL")),
        };
        let mut rows = Vec::with_capacity(arr.len());
        for item in arr {
            let row: SendReceiptRow =
                serde_json::from_value(item).map_err(|_| Failure::from("INTERNAL"))?;
            rows.push(row);
        }
        Ok(rows)
    }

    fn save_send_rows(profile_dir: &Path, rows: &mut Vec<SendReceiptRow>) -> Result<(), Failure> {
        trim_receipt_vec(rows, |r| matches!(r.state.as_str(), "pending" | "claimed" | "unknown"));
        let mut text = format!(
            "{}\n",
            serde_json::to_string(&json!({ "version": 1, "receipts": rows }))
                .map_err(|_| Failure::from("INTERNAL"))?
        );
        while text.len() > manage::MAX_STORE_BYTES && !rows.is_empty() {
            if let Some(pos) = rows
                .iter()
                .position(|r| !matches!(r.state.as_str(), "pending" | "claimed" | "unknown"))
            {
                rows.remove(pos);
            } else {
                return Err(Failure::from("INTERNAL"));
            }
            text = format!(
                "{}\n",
                serde_json::to_string(&json!({ "version": 1, "receipts": rows }))
                    .map_err(|_| Failure::from("INTERNAL"))?
            );
        }
        manage::write_private_atomic(&Self::send_path(profile_dir), &text)
            .map_err(|_| Failure::from("INTERNAL"))
    }

    fn load_action_rows(profile_dir: &Path) -> Result<Vec<MailActionReceiptRow>, Failure> {
        let path = Self::action_path(profile_dir);
        let Some(raw) = manage::read_private_file_nofollow(&path, manage::MAX_STORE_BYTES)
            .map_err(|_| Failure::from("INTERNAL"))?
        else {
            return Ok(Vec::new());
        };
        let parsed: Value = serde_json::from_str(&raw).map_err(|_| Failure::from("INTERNAL"))?;
        let arr = match parsed {
            Value::Object(mut obj) => {
                if let Some(ver) = obj.get("version") {
                    if ver.as_i64() != Some(1) {
                        return Err(Failure::from("INTERNAL"));
                    }
                }
                match obj.remove("receipts") {
                    Some(Value::Array(arr)) => arr,
                    _ => return Err(Failure::from("INTERNAL")),
                }
            }
            _ => return Err(Failure::from("INTERNAL")),
        };
        let mut rows = Vec::with_capacity(arr.len());
        for item in arr {
            let row: MailActionReceiptRow =
                serde_json::from_value(item).map_err(|_| Failure::from("INTERNAL"))?;
            rows.push(row);
        }
        Ok(rows)
    }

    fn save_action_rows(
        profile_dir: &Path,
        rows: &mut Vec<MailActionReceiptRow>,
    ) -> Result<(), Failure> {
        trim_receipt_vec(rows, |r| matches!(r.state.as_str(), "pending" | "unknown"));
        let mut text = format!(
            "{}\n",
            serde_json::to_string(&json!({ "version": 1, "receipts": rows }))
                .map_err(|_| Failure::from("INTERNAL"))?
        );
        while text.len() > manage::MAX_STORE_BYTES && !rows.is_empty() {
            if let Some(pos) = rows
                .iter()
                .position(|r| !matches!(r.state.as_str(), "pending" | "unknown"))
            {
                rows.remove(pos);
            } else {
                return Err(Failure::from("INTERNAL"));
            }
            text = format!(
                "{}\n",
                serde_json::to_string(&json!({ "version": 1, "receipts": rows }))
                    .map_err(|_| Failure::from("INTERNAL"))?
            );
        }
        manage::write_private_atomic(&Self::action_path(profile_dir), &text)
            .map_err(|_| Failure::from("INTERNAL"))
    }

    pub(crate) fn claim_or_replay_send(
        &self,
        profile_dir: &Path,
        grant: &Grant,
        req_id: &str,
        req: &SendMailReq,
        payload_hash: &str,
        now_ms: i128,
    ) -> Result<SendClaimOutcome, Failure> {
        let _guard = self.send_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows = Self::load_send_rows(profile_dir)?;
        let req_id_lower = req_id.to_ascii_lowercase();
        if let Some(existing) = rows.iter().find(|r| {
            r.client_id == grant.client_id && r.request_id.eq_ignore_ascii_case(&req_id_lower)
        }) {
            if existing.account_id != req.account_id || existing.payload_hash != payload_hash {
                return Err(Failure {
                    code: "INVALID_REQUEST",
                    audit_id: Some(existing.audit_id.clone()),
                    ..Failure::from("INVALID_REQUEST")
                });
            }
            return Ok(match existing.state.as_str() {
                "submitted" | "sent" => {
                    let (data, meta) = build_send_reply_payload(existing, true);
                    SendClaimOutcome::ReplaySuccess(data, meta)
                }
                "rejected" => {
                    let code = match existing.error_code.as_deref() {
                        Some("UNAUTHENTICATED") => "UNAUTHENTICATED",
                        _ => "SEND_REJECTED",
                    };
                    SendClaimOutcome::ReplayFailure(Failure {
                        code,
                        retry_after_ms: None,
                        audit_id: Some(existing.audit_id.clone()),
                        state: Some("rejected".to_owned()),
                        message_id: Some(existing.message_id.clone()),
                    })
                }
                _ => SendClaimOutcome::ReplayFailure(Failure {
                    code: "SEND_OUTCOME_UNKNOWN",
                    retry_after_ms: None,
                    audit_id: Some(existing.audit_id.clone()),
                    state: Some(existing.state.clone()),
                    message_id: Some(existing.message_id.clone()),
                }),
            });
        }

        if let Some(retry_after_ms) = send_budget_exceeded(&rows, &grant.client_id, now_ms) {
            return Err(Failure {
                code: "RATE_LIMITED",
                retry_after_ms: Some(retry_after_ms),
                ..Failure::from("RATE_LIMITED")
            });
        }

        let audit_id = Uuid::new_v4().to_string();
        let fallback_domain = req
            .from_address
            .as_deref()
            .and_then(|s| s.split('@').nth(1))
            .filter(|d| !d.is_empty())
            .unwrap_or("localhost");
        let random_hex = Uuid::new_v4().simple().to_string();
        let fallback_message_id = format!("<{}@{}>", &random_hex[..24], fallback_domain);
        let row = SendReceiptRow {
            audit_id: audit_id.clone(),
            client_id: grant.client_id.clone(),
            account_id: req.account_id.clone(),
            request_id: req_id_lower,
            state: "pending".to_owned(),
            payload_hash: payload_hash.to_owned(),
            message_id: fallback_message_id.clone(),
            from_address: req.from_address.clone().unwrap_or_default(),
            recipients: json!({ "to": req.to, "cc": req.cc, "bcc": req.bcc }),
            subject: req.subject.clone(),
            claimed_at: observed_at_ms(),
            finished_at: None,
            partial: false,
            accepted_recipients: Vec::new(),
            rejected_recipients: Vec::new(),
            warning: None,
            error_code: None,
        };
        rows.push(row);
        Self::save_send_rows(profile_dir, &mut rows)?;
        Ok(SendClaimOutcome::Claimed {
            audit_id,
            fallback_message_id,
        })
    }

    pub(crate) fn finalize_send_success(
        &self,
        profile_dir: &Path,
        audit_id: &str,
        outcome: &SendMailOutcome,
        preserve_unknown: bool,
    ) -> Result<(Value, Value), Failure> {
        let _guard = self.send_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows = Self::load_send_rows(profile_dir)?;
        let Some(row) = rows.iter_mut().find(|r| r.audit_id == audit_id) else {
            return Err(Failure::from("SEND_OUTCOME_UNKNOWN"));
        };
        if preserve_unknown && matches!(row.state.as_str(), "pending" | "claimed" | "unknown") {
            let failure = Failure {
                code: "SEND_OUTCOME_UNKNOWN",
                retry_after_ms: None,
                audit_id: Some(row.audit_id.clone()),
                state: Some("unknown".to_owned()),
                message_id: Some(row.message_id.clone()),
            };
            if row.state != "unknown" {
                row.state = "unknown".to_owned();
                row.finished_at = Some(observed_at_ms());
                let _ = Self::save_send_rows(profile_dir, &mut rows);
            }
            return Err(failure);
        }
        row.state = "submitted".to_owned();
        if !outcome.message_id.is_empty() {
            row.message_id = outcome.message_id.clone();
        }
        if !outcome.from_address.is_empty() {
            row.from_address = outcome.from_address.clone();
        }
        row.finished_at = Some(observed_at_ms());
        row.partial = !outcome.rejected_recipients.is_empty();
        row.accepted_recipients = outcome.accepted_recipients.clone();
        row.rejected_recipients = outcome.rejected_recipients.clone();
        row.warning = outcome.partial_warning.clone();
        let reply = build_send_reply_payload(row, false);
        Self::save_send_rows(profile_dir, &mut rows)?;
        Ok(reply)
    }

    pub(crate) fn finalize_send_failure(
        &self,
        profile_dir: &Path,
        audit_id: &str,
        code: &'static str,
        message_id_override: Option<&str>,
        preserve_unknown: bool,
    ) -> Failure {
        let _guard = self.send_lock.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(mut rows) = Self::load_send_rows(profile_dir) else {
            return Failure {
                code: "SEND_OUTCOME_UNKNOWN",
                retry_after_ms: None,
                audit_id: Some(audit_id.to_owned()),
                state: Some("unknown".to_owned()),
                message_id: message_id_override.map(str::to_owned),
            };
        };
        let Some(row) = rows.iter_mut().find(|r| r.audit_id == audit_id) else {
            return Failure {
                code: "SEND_OUTCOME_UNKNOWN",
                retry_after_ms: None,
                audit_id: Some(audit_id.to_owned()),
                state: Some("unknown".to_owned()),
                message_id: message_id_override.map(str::to_owned),
            };
        };
        if preserve_unknown && matches!(row.state.as_str(), "pending" | "claimed" | "unknown") {
            let failure = Failure {
                code: "SEND_OUTCOME_UNKNOWN",
                retry_after_ms: None,
                audit_id: Some(row.audit_id.clone()),
                state: Some("unknown".to_owned()),
                message_id: Some(row.message_id.clone()),
            };
            if row.state != "unknown" {
                row.state = "unknown".to_owned();
                row.finished_at = Some(observed_at_ms());
                let _ = Self::save_send_rows(profile_dir, &mut rows);
            }
            return failure;
        }
        if let Some(mid) = message_id_override.filter(|m| !m.is_empty()) {
            row.message_id = mid.to_owned();
        }
        row.finished_at = Some(observed_at_ms());
        if matches!(code, "SEND_REJECTED" | "UNAUTHENTICATED") {
            row.state = "rejected".to_owned();
            row.error_code = Some(code.to_owned());
            if Self::save_send_rows(profile_dir, &mut rows).is_err() {
                return Failure {
                    code: "SEND_OUTCOME_UNKNOWN",
                    retry_after_ms: None,
                    audit_id: Some(audit_id.to_owned()),
                    state: Some("unknown".to_owned()),
                    message_id: message_id_override.map(str::to_owned),
                };
            }
            return Failure {
                code,
                retry_after_ms: None,
                audit_id: Some(audit_id.to_owned()),
                state: Some("rejected".to_owned()),
                message_id: Some(
                    message_id_override
                        .map(str::to_owned)
                        .unwrap_or_else(|| rows_find_msg(&rows, audit_id)),
                ),
            };
        }
        row.state = "unknown".to_owned();
        row.error_code = Some("SEND_OUTCOME_UNKNOWN".to_owned());
        let msg_id = row.message_id.clone();
        let _ = Self::save_send_rows(profile_dir, &mut rows);
        Failure {
            code: "SEND_OUTCOME_UNKNOWN",
            retry_after_ms: None,
            audit_id: Some(audit_id.to_owned()),
            state: Some("unknown".to_owned()),
            message_id: Some(msg_id),
        }
    }

    pub(crate) fn mark_send_unknown(&self, profile_dir: &Path, audit_id: &str) -> Result<(), Failure> {
        let _guard = self.send_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows = Self::load_send_rows(profile_dir)?;
        if let Some(row) = rows.iter_mut().find(|r| r.audit_id == audit_id) {
            if matches!(row.state.as_str(), "pending" | "claimed") {
                row.state = "unknown".to_owned();
                row.finished_at = Some(observed_at_ms());
                Self::save_send_rows(profile_dir, &mut rows)?;
            }
        }
        Ok(())
    }

    pub(crate) fn claim_or_replay_mail_action(
        &self,
        profile_dir: &Path,
        grant: &Grant,
        spec: &MailActionClaimSpec<'_>,
        ops: &dyn HostMailOps,
    ) -> Result<MailActionClaimOutcome, Failure> {
        let _guard = self.action_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows = Self::load_action_rows(profile_dir)?;
        let req_id_lower = spec.req_id.to_ascii_lowercase();
        if let Some(pos) = rows.iter().position(|r| {
            r.client_id == grant.client_id && r.request_id.eq_ignore_ascii_case(&req_id_lower)
        }) {
            if rows[pos].operation != spec.operation
                || rows[pos].account_id != spec.account_id
                || rows[pos].message_id != spec.message_id
                || rows[pos].payload_hash != spec.payload_hash
            {
                return Err(Failure {
                    code: "INVALID_REQUEST",
                    audit_id: Some(rows[pos].audit_id.clone()),
                    ..Failure::from("INVALID_REQUEST")
                });
            }
            if rows[pos].state == "pending" {
                if let (Some(action_id), Some(generation)) =
                    (rows[pos].action_id.as_deref(), rows[pos].generation)
                {
                    if let Ok(Some(outcome)) = ops.poll_mail_action(
                        spec.account_id,
                        spec.message_id,
                        action_id,
                        generation,
                    ) {
                        apply_mail_action_outcome_to_row(&mut rows[pos], &outcome);
                        let _ = Self::save_action_rows(profile_dir, &mut rows);
                    }
                }
            }
            let (data, meta) = build_mail_action_reply_payload(&rows[pos], true);
            return Ok(MailActionClaimOutcome::Replay(data, meta));
        }

        if !ops
            .message_exists(spec.account_id, spec.message_id)
            .map_err(BotOpError::into_failure)?
        {
            return Err(Failure::from("NOT_FOUND"));
        }

        let receipt_id = Uuid::new_v4().to_string();
        let audit_id = Uuid::new_v4().to_string();
        rows.push(MailActionReceiptRow {
            receipt_id: receipt_id.clone(),
            audit_id,
            client_id: grant.client_id.clone(),
            operation: spec.operation.to_owned(),
            account_id: spec.account_id.to_owned(),
            message_id: spec.message_id.to_owned(),
            request_id: req_id_lower,
            payload_hash: spec.payload_hash.to_owned(),
            state: "pending".to_owned(),
            created_at: observed_at_ms(),
            action_id: None,
            generation: None,
            undo_op_id: None,
            error_code: None,
            warning: None,
        });
        Self::save_action_rows(profile_dir, &mut rows)?;
        Ok(MailActionClaimOutcome::Claimed { receipt_id })
    }

    pub(crate) fn finalize_mail_action(
        &self,
        profile_dir: &Path,
        receipt_id: &str,
        result: Result<MailActionOutcome, BotOpError>,
        preserve_unknown: bool,
    ) -> Result<(Value, Value), Failure> {
        let _guard = self.action_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows = Self::load_action_rows(profile_dir)?;
        let Some(row) = rows.iter_mut().find(|r| r.receipt_id == receipt_id) else {
            return Err(Failure::from("INTERNAL"));
        };
        if preserve_unknown && matches!(row.state.as_str(), "pending" | "claimed" | "unknown") {
            let needs_save = row.state != "unknown";
            if needs_save {
                row.state = "unknown".to_owned();
            }
            let reply = build_mail_action_reply_payload(row, false);
            if needs_save {
                Self::save_action_rows(profile_dir, &mut rows)?;
            }
            return Ok(reply);
        }
        match result {
            Ok(outcome) => {
                apply_mail_action_outcome_to_row(row, &outcome);
            }
            Err(err) => {
                if matches!(
                    err.code,
                    "UNSUPPORTED_OPERATION" | "NOT_FOUND" | "UNAUTHENTICATED"
                ) {
                    row.state = "failed".to_owned();
                    row.error_code = Some(err.code.to_owned());
                } else {
                    row.state = "unknown".to_owned();
                    row.error_code = Some(err.code.to_owned());
                }
            }
        }
        let reply = build_mail_action_reply_payload(row, false);
        Self::save_action_rows(profile_dir, &mut rows)?;
        Ok(reply)
    }

    pub(crate) fn mark_mail_action_unknown(
        &self,
        profile_dir: &Path,
        receipt_id: &str,
    ) -> Result<(), Failure> {
        let _guard = self.action_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut rows = Self::load_action_rows(profile_dir)?;
        if let Some(row) = rows.iter_mut().find(|r| r.receipt_id == receipt_id) {
            if matches!(row.state.as_str(), "pending" | "claimed") {
                row.state = "unknown".to_owned();
                Self::save_action_rows(profile_dir, &mut rows)?;
            }
        }
        Ok(())
    }
}

fn rows_find_msg(rows: &[SendReceiptRow], audit_id: &str) -> String {
    rows.iter()
        .find(|r| r.audit_id == audit_id)
        .map(|r| r.message_id.clone())
        .unwrap_or_default()
}

fn trim_receipt_vec<T>(rows: &mut Vec<T>, is_protected: impl Fn(&T) -> bool) {
    while rows.len() > MAX_RECEIPTS {
        if let Some(pos) = rows.iter().position(|r| !is_protected(r)) {
            rows.remove(pos);
        } else {
            rows.remove(0);
        }
    }
}

fn send_budget_exceeded(rows: &[SendReceiptRow], client_id: &str, now_ms: i128) -> Option<u64> {
    let now_min = now_ms.div_euclid(60_000);
    let today = utc_day_from_ms(now_ms);
    let mut grant_min = 0usize;
    let mut grant_day = 0usize;
    let mut install_day = 0usize;
    for row in rows {
        let Some(claimed_ms) = manage::parse_iso_ms(&row.claimed_at) else {
            continue;
        };
        if row.claimed_at.get(..10) == Some(today.as_str()) {
            install_day += 1;
            if row.client_id == client_id {
                grant_day += 1;
            }
        }
        if row.client_id == client_id && claimed_ms.div_euclid(60_000) == now_min {
            grant_min += 1;
        }
    }
    if grant_min >= SEND_PER_GRANT_PER_MINUTE {
        let rem = (60_000 - now_ms.rem_euclid(60_000)).max(1);
        return u64::try_from(rem).ok();
    }
    if grant_day >= SEND_PER_GRANT_PER_DAY || install_day >= SEND_PER_INSTALLATION_PER_DAY {
        return Some(60_000);
    }
    None
}

fn build_send_reply_payload(row: &SendReceiptRow, replay: bool) -> (Value, Value) {
    let mut data = json!({
        "auditId": row.audit_id,
        "state": row.state,
        "messageId": row.message_id,
        "recipientSummary": if row.recipients.is_object() {
            row.recipients.clone()
        } else {
            json!({ "to": [], "cc": [], "bcc": [] })
        },
        "idempotentReplay": replay,
    });
    let mut warnings = Vec::new();
    if row.partial && !row.rejected_recipients.is_empty() {
        data["partial"] = json!(true);
        data["acceptedRecipients"] = json!(row.accepted_recipients);
        data["rejectedRecipients"] = json!(row.rejected_recipients);
        warnings.push(json!({
            "code": "PARTIAL_DELIVERY",
            "message": row.warning.as_deref().unwrap_or("Some recipients were rejected by the mail server."),
        }));
    }
    let meta = json!({
        "observedAt": observed_at_ms(),
        "source": "host",
        "stale": null,
        "offline": null,
        "warnings": warnings,
        "contentTrust": "untrusted_mail_data",
    });
    (data, meta)
}

fn apply_mail_action_outcome_to_row(row: &mut MailActionReceiptRow, outcome: &MailActionOutcome) {
    row.state = outcome.state.as_str().to_owned();
    row.action_id = outcome.action_id.clone();
    row.generation = outcome.generation;
    row.undo_op_id = if outcome.state == MailActionState::Completed {
        outcome.undo_op_id.clone()
    } else {
        None
    };
    row.error_code = outcome.error_code.clone().or_else(|| {
        matches!(
            outcome.state,
            MailActionState::Failed | MailActionState::NotAttempted
        )
        .then(|| "OPERATION_NOT_COMPLETED".to_owned())
    });
    row.warning = outcome.warning.clone();
}

fn build_mail_action_reply_payload(row: &MailActionReceiptRow, replay: bool) -> (Value, Value) {
    let provider_confirmed = row.state == "completed";
    let mut data = json!({
        "receiptId": row.receipt_id,
        "auditId": row.audit_id,
        "requestId": row.request_id,
        "operation": row.operation,
        "accountId": row.account_id,
        "messageId": row.message_id,
        "state": row.state,
        "providerConfirmed": provider_confirmed,
        "idempotentReplay": replay,
    });
    if provider_confirmed {
        if let Some(undo) = row.undo_op_id.as_deref().filter(|s| !s.is_empty()) {
            data["undoOpId"] = json!(undo);
        }
    }
    if let Some(code) = row.error_code.as_deref().filter(|s| !s.is_empty()) {
        data["errorCode"] = json!(code);
    }
    if let Some(warning) = row.warning.as_deref().filter(|s| !s.is_empty()) {
        data["warning"] = json!(warning);
    }
    let warnings = if row.state == "unknown" {
        vec![json!({
            "code": "OUTCOME_UNKNOWN",
            "message": "Do not repeat this change with a new request ID. Refresh and review it in Morrow.",
        })]
    } else {
        Vec::new()
    };
    let meta = json!({
        "observedAt": observed_at_ms(),
        "source": "host",
        "contentTrust": "untrusted_mail_data",
        "warnings": warnings,
    });
    (data, meta)
}

pub struct AuditWriter {
    lock: Mutex<()>,
}

impl Default for AuditWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl AuditWriter {
    pub fn new() -> Self {
        Self {
            lock: Mutex::new(()),
        }
    }

    pub(crate) fn record(&self, profile_dir: &Path, entry: &AuditEntry<'_>) {
        let row = json!({
            "at": manage::now_iso(),
            "clientId": sanitize_audit_field(entry.client_id),
            "operation": sanitize_audit_field(entry.operation),
            "code": sanitize_audit_field(entry.code),
            "requestId": sanitize_audit_field(entry.request_id),
            "durationMs": entry.duration_ms,
            "bytes": entry.bytes,
            "accountId": sanitize_audit_field(entry.account_id),
            "auditId": sanitize_audit_field(entry.audit_id),
        });
        let Ok(line) = serde_json::to_string(&row) else {
            return;
        };
        if contains_secret_marker(&line) {
            return;
        }
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let file = profile_dir.join("bot-audit.log");
        let Some(parent) = file.parent() else {
            return;
        };
        if manage::check_dir_no_symlink(parent).is_err() {
            return;
        }
        match fs::symlink_metadata(&file) {
            Ok(meta) => {
                if manage::check_regular_single_link(&meta).is_err() {
                    return;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        manage::apply_nofollow_flags(&mut opts);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let Ok(mut handle) = opts.open(&file) else {
            return;
        };
        if handle
            .metadata()
            .map_err(|_| ())
            .and_then(|m| manage::check_regular_single_link(&m).map_err(|_| ()))
            .is_err()
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if handle
                .set_permissions(fs::Permissions::from_mode(0o600))
                .is_err()
            {
                return;
            }
        }
        if writeln!(handle, "{line}").is_err() || handle.flush().is_err() {
            return;
        }
        let size = handle.metadata().map(|m| m.len()).unwrap_or(0);
        drop(handle);
        if size >= manage::MAX_AUDIT_BYTES as u64 {
            let _ = compact_audit_log(&file);
        }
    }
}

fn contains_secret_marker(text: &str) -> bool {
    text.contains("mmb_v1_")
        || text.contains("Bearer ")
        || text.to_ascii_lowercase().contains("bearer ")
}

fn sanitize_audit_field(raw: &str) -> String {
    if contains_secret_marker(raw) {
        "[redacted]".to_owned()
    } else {
        raw.to_owned()
    }
}

const MAX_AUDIT_COMPACT_READ_BYTES: u64 = (manage::MAX_AUDIT_BYTES as u64) * 2;

fn select_audit_tail_lines(kept: &[String], max_bytes: usize) -> String {
    let half_start = kept.len() / 2;
    let slice = &kept[half_start..];
    let mut total_bytes = 0usize;
    let mut keep_from = slice.len();
    for (idx, line) in slice.iter().enumerate().rev() {
        let line_bytes = line.len().saturating_add(1);
        if total_bytes.saturating_add(line_bytes) >= max_bytes {
            break;
        }
        total_bytes += line_bytes;
        keep_from = idx;
    }
    let mut out = String::with_capacity(total_bytes);
    for line in &slice[keep_from..] {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn compact_audit_log(file: &Path) -> Result<(), String> {
    let (mut handle, fmeta_id) =
        morrow_fs_guard::open_regular_file_nofollow(file).map_err(|e| e.message)?;
    let seeked = fmeta_id.size > MAX_AUDIT_COMPACT_READ_BYTES;
    if seeked {
        handle
            .seek(SeekFrom::Start(fmeta_id.size - MAX_AUDIT_COMPACT_READ_BYTES))
            .map_err(|e| e.to_string())?;
    }
    let cutoff = manage::now_secs() - manage::AUDIT_MAX_AGE_SECS;
    let mut kept = Vec::new();
    let mut reader = BufReader::new(handle.take(MAX_AUDIT_COMPACT_READ_BYTES));
    if seeked {
        let mut discard = Vec::new();
        let _ = reader.read_until(b'\n', &mut discard);
    }
    for line in reader.lines().map_while(Result::ok) {
        if line.is_empty() || contains_secret_marker(&line) {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(at_str) = val["at"].as_str() else {
            continue;
        };
        let Ok(dt) = OffsetDateTime::parse(at_str, &Rfc3339) else {
            continue;
        };
        if dt.unix_timestamp() >= cutoff {
            kept.push(line);
        }
    }
    let out = select_audit_tail_lines(&kept, manage::MAX_AUDIT_BYTES);
    manage::write_private_atomic(file, &out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoreFileStamp {
    identity: morrow_fs_guard::FileIdentity,
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    mode: u32,
}

#[derive(Clone)]
struct CachedBotStore {
    stamp: StoreFileStamp,
    store: Arc<Value>,
}

fn stat_store_stamp(profile_dir: &Path) -> Option<StoreFileStamp> {
    manage::check_dir_no_symlink(profile_dir).ok()?;
    let path = profile_dir.join("bot-access.json");
    let identity = morrow_fs_guard::stat_regular_nofollow(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || meta.nlink() != 1
            || meta.dev() != identity.entry.dev
            || meta.ino() != identity.entry.ino
        {
            return None;
        }
        let mode = meta.mode();
        if (mode & 0o077) != 0 {
            return None;
        }
        Some(StoreFileStamp {
            identity,
            uid: meta.uid(),
            mode,
        })
    }
    #[cfg(not(unix))]
    {
        Some(StoreFileStamp { identity })
    }
}

pub struct LiveBackend {
    profile_dir: PathBuf,
    ops: Arc<dyn HostMailOps>,
    budget: Arc<BudgetTracker>,
    receipts: Arc<ReceiptLedger>,
    audit: Arc<AuditWriter>,
    store_cache: Arc<Mutex<Option<CachedBotStore>>>,
    #[cfg(test)]
    store_load_count: Arc<std::sync::atomic::AtomicU64>,
}

impl LiveBackend {
    pub fn new(profile_dir: PathBuf, ops: Arc<dyn HostMailOps>) -> Self {
        Self {
            profile_dir,
            ops,
            budget: Arc::new(BudgetTracker::new(BudgetLimits::default())),
            receipts: Arc::new(ReceiptLedger::new()),
            audit: Arc::new(AuditWriter::new()),
            store_cache: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            store_load_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    fn invalidate_store_cache(&self) {
        let mut guard = self.store_cache.lock().unwrap_or_else(|p| p.into_inner());
        *guard = None;
    }

    fn load_cached_store(&self) -> Option<Arc<Value>> {
        let pre_stamp = stat_store_stamp(&self.profile_dir);
        if let Some(ref stamp) = pre_stamp {
            let guard = self.store_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.as_ref() {
                if cached.stamp == *stamp {
                    return Some(Arc::clone(&cached.store));
                }
            }
        }
        #[cfg(test)]
        self.store_load_count.fetch_add(1, Ordering::Relaxed);
        let loaded = manage::load_store(&self.profile_dir);
        if !loaded.ok {
            self.invalidate_store_cache();
            return None;
        }
        let Some(store) = loaded.store else {
            self.invalidate_store_cache();
            return None;
        };
        let store = Arc::new(store);
        let post_stamp = stat_store_stamp(&self.profile_dir);
        let mut guard = self.store_cache.lock().unwrap_or_else(|p| p.into_inner());
        if pre_stamp.is_some() && pre_stamp == post_stamp {
            if let Some(stamp) = post_stamp {
                *guard = Some(CachedBotStore {
                    stamp,
                    store: Arc::clone(&store),
                });
            }
        } else {
            *guard = None;
        }
        Some(store)
    }

    fn load_grant_record(&self, key_id: &str) -> Option<(Grant, Value, u64)> {
        let store = self.load_cached_store()?;
        if store["enabled"] != true {
            return None;
        }
        let installation = store["installationId"].as_str()?;
        let row = store["grants"]
            .as_array()?
            .iter()
            .find(|g| g["keyId"].as_str() == Some(key_id))?;
        if !row["revokedAt"].is_null() || row["installationId"].as_str() != Some(installation) {
            return None;
        }
        let verifier = decode_hex32(row["verifier"].as_str()?)?;
        let expires_at = match row["expiry"]["kind"].as_str()? {
            "never" => None,
            "finite" => {
                let ts = row["expiry"]["expiresAt"].as_str()?;
                let dt = OffsetDateTime::parse(ts, &Rfc3339).ok()?;
                Some(SystemTime::from(dt))
            }
            _ => return None,
        };
        let account_ids = row["accountIds"]
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        let capabilities = row["capabilities"]
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        let today = manage::today_utc();
        let bytes_today = if row["bytesDay"].as_str() == Some(today.as_str()) {
            row["bytesToday"].as_i64().unwrap_or(0).max(0) as u64
        } else {
            0
        };
        Some((
            Grant {
                client_id: row["clientId"].as_str()?.to_owned(),
                installation_id: installation.to_owned(),
                verifier,
                revision: row["revision"].as_u64()?,
                expires_at,
                account_ids,
                capabilities,
            },
            row["expiry"].clone(),
            bytes_today,
        ))
    }

    fn bytes_today_for_client(&self, client_id: &str) -> u64 {
        let Some(store) = self.load_cached_store() else {
            return 0;
        };
        let today = manage::today_utc();
        store["grants"]
            .as_array()
            .and_then(|arr| arr.iter().find(|g| g["clientId"].as_str() == Some(client_id)))
            .map(|row| {
                if row["bytesDay"].as_str() == Some(today.as_str()) {
                    row["bytesToday"].as_i64().unwrap_or(0).max(0) as u64
                } else {
                    0
                }
            })
            .unwrap_or(0)
    }
}

impl Backend for LiveBackend {
    fn grant(&self, key_id: &str) -> Option<Grant> {
        self.load_grant_record(key_id).map(|(g, _, _)| g)
    }

    async fn execute(&self, grant: Grant, call: Call) -> Result<Reply, Failure> {
        let started = Instant::now();
        let request_id_str = call.request_id.clone().unwrap_or_default();
        let account_id_str = call
            .params
            .get("accountId")
            .and_then(Value::as_str)
            .filter(|s| s.len() <= 120)
            .unwrap_or("")
            .to_owned();
        let kind = CallKind::from_operation(&call.operation);
        let now_ms = unix_ms_u64();
        let bytes_today = self.bytes_today_for_client(&grant.client_id);

        let budget_guard = match self
            .budget
            .admit(&grant.client_id, kind, bytes_today, now_ms)
        {
            Ok(guard) => guard,
            Err(retry_ms) => {
                let dur = started.elapsed().as_millis() as u64;
                self.audit.record(
                    &self.profile_dir,
                    &AuditEntry {
                        client_id: &grant.client_id,
                        operation: &call.operation,
                        code: "RATE_LIMITED",
                        request_id: &request_id_str,
                        duration_ms: dur,
                        bytes: 0,
                        account_id: &account_id_str,
                        audit_id: "",
                    },
                );
                return Err(Failure {
                    code: "RATE_LIMITED",
                    retry_after_ms: Some(retry_ms),
                    audit_id: None,
                    state: None,
                    message_id: None,
                });
            }
        };

        let profile_dir = self.profile_dir.clone();
        let ops = Arc::clone(&self.ops);
        let receipts = Arc::clone(&self.receipts);
        let claim_state = Arc::new(PendingClaimState::new(
            Arc::clone(&self.receipts),
            self.profile_dir.clone(),
        ));
        let mut cancel_guard = CancelClaimGuard::new(Arc::clone(&claim_state));
        let claim_state_inner = Arc::clone(&claim_state);
        let grant_clone = grant.clone();
        let op_name = call.operation.clone();

        let blocking_res = tokio::task::spawn_blocking(move || {
            let _budget_guard = budget_guard;
            let res = execute_blocking(
                &profile_dir,
                &*ops,
                &receipts,
                &claim_state_inner,
                &grant_clone,
                call,
            );
            drop(_budget_guard);
            res
        })
        .await;

        if blocking_res.is_ok() {
            cancel_guard.disarm();
        }
        drop(cancel_guard);

        let result = match blocking_res {
            Ok(res) => res,
            Err(_) => Err(if op_name == "mail.send" {
                Failure::from("SEND_OUTCOME_UNKNOWN")
            } else {
                Failure::from("INTERNAL")
            }),
        };

        let dur = started.elapsed().as_millis() as u64;

        match result {
            Ok(mut reply) => {
                fit_reply(
                    &mut reply,
                    (!request_id_str.is_empty()).then_some(request_id_str.as_str()),
                    &grant.installation_id,
                );
                let reply_bytes = serde_json::to_vec(&json!({
                    "apiVersion": API_VERSION,
                    "requestId": if request_id_str.is_empty() { Value::Null } else { Value::String(request_id_str.clone()) },
                    "installationId": grant.installation_id,
                    "ok": true,
                    "data": reply.data,
                    "meta": reply.meta,
                }))
                .map(|b| b.len())
                .unwrap_or(0);
                let audit_id = reply.data["auditId"].as_str().unwrap_or("").to_owned();
                self.budget
                    .commit_bytes(&grant.client_id, reply_bytes, unix_ms_u64());
                manage::record_grant_usage(&self.profile_dir, &grant.client_id, reply_bytes);
                self.invalidate_store_cache();
                self.audit.record(
                    &self.profile_dir,
                    &AuditEntry {
                        client_id: &grant.client_id,
                        operation: &op_name,
                        code: "OK",
                        request_id: &request_id_str,
                        duration_ms: dur,
                        bytes: reply_bytes,
                        account_id: &account_id_str,
                        audit_id: &audit_id,
                    },
                );
                Ok(reply)
            }
            Err(failure) => {
                let audit_id = failure.audit_id.as_deref().unwrap_or("").to_owned();
                self.audit.record(
                    &self.profile_dir,
                    &AuditEntry {
                        client_id: &grant.client_id,
                        operation: &op_name,
                        code: failure.code,
                        request_id: &request_id_str,
                        duration_ms: dur,
                        bytes: 0,
                        account_id: &account_id_str,
                        audit_id: &audit_id,
                    },
                );
                Err(failure)
            }
        }
    }
}

fn execute_blocking(
    profile_dir: &Path,
    ops: &dyn HostMailOps,
    receipts: &ReceiptLedger,
    claim_guard: &PendingClaimState,
    grant: &Grant,
    call: Call,
) -> Result<Reply, Failure> {
    let Some(rule) = contract().operations.get(&call.operation) else {
        return Err(Failure::from("UNKNOWN_OPERATION"));
    };
    if rule
        .caps
        .iter()
        .any(|cap| !grant.capabilities.contains(cap))
    {
        return Err(Failure::from("FORBIDDEN"));
    }
    let Some(params_obj) = call.params.as_object() else {
        return Err(Failure::from("INVALID_REQUEST"));
    };
    if params_obj.keys().any(|k| !rule.params.contains(k)) {
        return Err(Failure::from("INVALID_REQUEST"));
    }

    match call.operation.as_str() {
        "bridge.describe" => {
            if !params_obj.is_empty() {
                return Err(Failure::from("INVALID_REQUEST"));
            }
            Ok(build_bridge_describe(ops, grant))
        }
        "accounts.list" => {
            if !params_obj.is_empty() {
                return Err(Failure::from("INVALID_REQUEST"));
            }
            let all = ops.list_accounts().map_err(BotOpError::into_failure)?;
            let mut filtered = Vec::new();
            for allowed_id in &grant.account_ids {
                if let Some(acc) = all.iter().find(|a| &a.account_id == allowed_id) {
                    filtered.push(acc);
                }
            }
            Ok(Reply {
                data: json!({ "accounts": filtered }),
                meta: host_meta(),
            })
        }
        "mail.list_cached" => {
            let account_id = require_account(ops, grant, &call.params)?;
            let folder = call.params["folder"]
                .as_str()
                .filter(|f| matches!(*f, "inbox" | "sent" | "drafts" | "archive" | "trash" | "spam"))
                .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
            let limit = clamp_limit(call.params.get("limit"))?;
            let mut listed = ops
                .list_cached_messages(&account_id, folder, limit)
                .map_err(BotOpError::into_failure)?;
            truncate_message_list(&mut listed.items);
            let meta = cache_meta(&listed.folders, &listed.cache_stats, &listed.warnings);
            Ok(Reply {
                data: json!({
                    "accountId": account_id,
                    "folder": folder,
                    "items": listed.items,
                    "moreAvailable": listed.more_available,
                    "cursor": Value::Null,
                }),
                meta,
            })
        }
        "mail.search_cached" => {
            let account_id = require_account(ops, grant, &call.params)?;
            let query = validate_search_query(call.params.get("query"))?;
            let limit = clamp_limit(call.params.get("limit"))?;
            let mut found = ops
                .search_cached_messages(&account_id, &query, limit)
                .map_err(BotOpError::into_failure)?;
            truncate_message_list(&mut found.items);
            if !found.warnings.iter().any(|w| w == "LOCAL_SEARCH_ONLY") {
                found.warnings.push("LOCAL_SEARCH_ONLY".to_owned());
            }
            let meta = cache_meta(&found.folders, &found.cache_stats, &found.warnings);
            Ok(Reply {
                data: json!({
                    "accountId": account_id,
                    "items": found.items,
                    "moreAvailable": found.more_available,
                    "cursor": Value::Null,
                }),
                meta,
            })
        }
        "mail.get_cached" => {
            let account_id = require_account(ops, grant, &call.params)?;
            let message_id = call.params["messageId"]
                .as_str()
                .filter(|id| valid_id(id))
                .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
            let max_body_bytes = clamp_body_bytes(call.params.get("maxBodyBytes"))?;
            let include_attachments = grant
                .capabilities
                .iter()
                .any(|c| c == "mail.attachments.read");
            let mut detail = ops
                .get_cached_message(&account_id, message_id, max_body_bytes, include_attachments)
                .map_err(BotOpError::into_failure)?;
            truncate_message_summary(&mut detail.summary);
            let (body_text, body_cut) = trim_utf8(&detail.body.text, max_body_bytes);
            detail.body.text = body_text;
            detail.body.truncated |= body_cut;
            detail.body.returned_bytes = detail.body.text.len();
            let mut msg_val = serde_json::to_value(&detail.summary)
                .map_err(|_| Failure::from("INTERNAL"))?;
            if let Some(obj) = msg_val.as_object_mut() {
                obj.insert("to".to_owned(), json!(detail.to));
                if include_attachments {
                    if let Some(atts) = detail.attachments {
                        obj.insert("attachments".to_owned(), json!(atts));
                    }
                }
            }
            let meta = cache_meta(&detail.folders, &detail.cache_stats, &detail.warnings);
            Ok(Reply {
                data: json!({
                    "accountId": account_id,
                    "message": msg_val,
                    "body": detail.body,
                }),
                meta,
            })
        }
        "mail.attachment.get" => {
            let account_id = require_account(ops, grant, &call.params)?;
            let message_id = call.params["messageId"]
                .as_str()
                .filter(|id| valid_id(id))
                .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
            let index = parse_i64_strict(
                call.params
                    .get("index")
                    .ok_or_else(|| Failure::from("INVALID_REQUEST"))?,
            )
            .filter(|n| *n >= 0)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
            let mut att = ops
                .get_cached_attachment_meta(&account_id, message_id, index)
                .map_err(BotOpError::into_failure)?;
            att.filename = trim_utf8(&att.filename, SENDER_BYTES).0;
            att.mime_type = trim_utf8(&att.mime_type, 120).0;
            let mut meta = host_meta();
            meta["contentTrust"] = json!("untrusted_mail_data");
            Ok(Reply {
                data: json!({
                    "accountId": account_id,
                    "messageId": message_id,
                    "attachment": att,
                    "bytes": Value::Null,
                    "code": "attachment_bytes_not_stored",
                }),
                meta,
            })
        }
        "health.get" => {
            let account_id = require_account(ops, grant, &call.params)?;
            let health = ops
                .get_account_health(&account_id)
                .map_err(BotOpError::into_failure)?;
            let fresh = compute_freshness(&health.folders);
            let cov = compute_coverage(&health.folders, &health.cache_stats);
            let max_folder_sync = health
                .folders
                .iter()
                .filter_map(|f| f.synced_at_ms)
                .max()
                .and_then(iso_from_ms);
            let last_observed = health.last_observed_at.or(max_folder_sync);
            let mailbox_auth = if health.needs_reauth {
                json!({ "state": "needs_reauth", "checkedAt": last_observed })
            } else {
                json!({ "state": "not_observed", "checkedAt": Value::Null })
            };
            let unknown_auth = json!({ "state": "not_observed", "checkedAt": Value::Null });
            Ok(Reply {
                data: json!({
                    "accountId": account_id,
                    "sync": {
                        "state": health.sync_state,
                        "lastObservedAt": last_observed,
                        "lastSuccessfulSyncAt": fresh.last_successful_sync_at,
                        "pausedUntil": health.paused_until,
                        "providerConnection": "unknown",
                    },
                    "auth": {
                        "mailbox": mailbox_auth,
                        "organize": unknown_auth,
                        "calendar": unknown_auth,
                        "rules": unknown_auth,
                        "outOfOffice": unknown_auth,
                    },
                    "cache": {
                        "targetWindowDays": SYNC_WINDOW_DAYS,
                        "coverage": cov.folder_coverage,
                        "bodyCoverage": cov.body_coverage,
                    },
                }),
                meta: json!({
                    "observedAt": observed_at_ms(),
                    "source": "host",
                    "stale": fresh.stale,
                    "offline": Value::Null,
                    "staleAfterSeconds": STALE_AFTER_SECONDS,
                    "lastSuccessfulSyncAt": fresh.last_successful_sync_at,
                    "contentTrust": "untrusted_mail_data",
                }),
            })
        }
        "agent.proposals.list" => {
            let account_id = require_account(ops, grant, &call.params)?;
            let limit = clamp_limit(call.params.get("limit"))?;
            let listed = ops
                .list_agent_proposals(&account_id, limit)
                .map_err(BotOpError::into_failure)?;
            let items: Vec<Value> = listed
                .items
                .into_iter()
                .filter(|item| item.account_id == account_id)
                .take(limit)
                .map(|item| {
                    json!({
                        "proposalId": item.proposal_id,
                        "accountId": account_id,
                        "messageId": item.message_id,
                        "kind": "organize",
                        "status": "pending",
                        "createdAt": item.created_at,
                        "source": "morrow-agent",
                        "reviewInMorrow": true,
                        "detailsAvailable": false,
                        "detailsUnavailableReason": "SOURCE_SCOPE_UNVERIFIED",
                    })
                })
                .collect();
            let mut meta = host_meta();
            meta["warnings"] = json!([]);
            meta["contentTrust"] = json!("untrusted_mail_data");
            Ok(Reply {
                data: json!({
                    "accountId": account_id,
                    "items": items,
                    "moreAvailable": listed.more_available,
                    "coverage": {
                        "kinds": ["organize"],
                        "draftAndTriageSuggestionsIncluded": false,
                    },
                }),
                meta,
            })
        }
        "draft.proposals.submit" => {
            let account_id = require_account(ops, grant, &call.params)?;
            submit_draft_proposal(profile_dir, ops, grant, &account_id, &call.params)
        }
        "draft.proposals.list" => {
            let account_id = require_account(ops, grant, &call.params)?;
            let limit = clamp_limit(call.params.get("limit"))?;
            list_draft_proposals(profile_dir, grant, &account_id, limit)
        }
        "mail.send" => {
            let req_id = call
                .request_id
                .as_deref()
                .filter(|id| manage::is_uuid(id))
                .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
                .to_owned();
            let account_id = require_account(ops, grant, &call.params)?;
            let req = parse_send_mail_req(&account_id, &call.params)?;
            if let Some(reply_id) = req.in_reply_to_message_id.as_deref() {
                if !ops
                    .message_exists(&account_id, reply_id)
                    .map_err(BotOpError::into_failure)?
                {
                    return Err(Failure::from("NOT_FOUND"));
                }
            }
            ops.validate_send_request(&account_id, &req)
                .map_err(BotOpError::into_failure)?;

            let hash = send_payload_hash(&req);
            let now_ms = unix_ms_i128();
            match receipts.claim_or_replay_send(profile_dir, grant, &req_id, &req, &hash, now_ms)?
            {
                SendClaimOutcome::ReplaySuccess(data, meta) => Ok(Reply { data, meta }),
                SendClaimOutcome::ReplayFailure(failure) => Err(failure),
                SendClaimOutcome::Claimed {
                    audit_id,
                    fallback_message_id,
                } => {
                    claim_guard.arm(ReceiptKind::Send, audit_id.clone())?;
                    let outcome = ops.send_mail(&account_id, req);
                    let timed_out = claim_guard.disarm_and_check_timed_out();
                    match outcome {
                        Ok(sent) => {
                            let (data, meta) = receipts.finalize_send_success(
                                profile_dir,
                                &audit_id,
                                &sent,
                                timed_out,
                            )?;
                            Ok(Reply { data, meta })
                        }
                        Err(err) => {
                            let msg_override =
                                err.message_id.as_deref().or(Some(&fallback_message_id));
                            Err(receipts.finalize_send_failure(
                                profile_dir,
                                &audit_id,
                                err.code,
                                msg_override,
                                timed_out,
                            ))
                        }
                    }
                }
            }
        }
        "mail.archive" | "mail.mark_read" | "mail.trash" => {
            let req_id = call
                .request_id
                .as_deref()
                .filter(|id| manage::is_uuid(id))
                .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
                .to_owned();
            let account_id = require_account(ops, grant, &call.params)?;
            let message_id = call.params["messageId"]
                .as_str()
                .filter(|id| valid_id(id))
                .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
                .to_owned();
            let action = match call.operation.as_str() {
                "mail.archive" => MailActionKind::Archive,
                "mail.trash" => MailActionKind::Trash,
                "mail.mark_read" => {
                    let is_read = call
                        .params
                        .get("isRead")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
                    MailActionKind::MarkRead(is_read)
                }
                _ => return Err(Failure::from("UNKNOWN_OPERATION")),
            };
            let hash_val = match action {
                MailActionKind::MarkRead(is_read) => json!({
                    "operation": call.operation,
                    "accountId": account_id,
                    "messageId": message_id,
                    "isRead": is_read,
                }),
                _ => json!({
                    "operation": call.operation,
                    "accountId": account_id,
                    "messageId": message_id,
                }),
            };
            let payload_hash = manage::sha256_hex(hash_val.to_string().as_bytes());
            match receipts.claim_or_replay_mail_action(
                profile_dir,
                grant,
                &MailActionClaimSpec {
                    operation: &call.operation,
                    account_id: &account_id,
                    message_id: &message_id,
                    req_id: &req_id,
                    payload_hash: &payload_hash,
                },
                ops,
            )? {
                MailActionClaimOutcome::Replay(data, meta) => Ok(Reply { data, meta }),
                MailActionClaimOutcome::Claimed { receipt_id } => {
                    claim_guard.arm(ReceiptKind::MailAction, receipt_id.clone())?;
                    let outcome = ops.apply_mail_action(&account_id, action, &message_id);
                    let timed_out = claim_guard.disarm_and_check_timed_out();
                    let (data, meta) = receipts.finalize_mail_action(
                        profile_dir,
                        &receipt_id,
                        outcome,
                        timed_out,
                    )?;
                    Ok(Reply { data, meta })
                }
            }
        }
        _ => Err(Failure::from("UNKNOWN_OPERATION")),
    }
}

fn require_account(
    ops: &dyn HostMailOps,
    grant: &Grant,
    params: &Value,
) -> Result<String, Failure> {
    let Some(account_id) = params.get("accountId").and_then(Value::as_str) else {
        return Err(Failure::from("INVALID_REQUEST"));
    };
    if !valid_id(account_id) {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    if !grant.account_ids.iter().any(|id| id == account_id) {
        return Err(Failure::from("FORBIDDEN"));
    }
    if !ops
        .account_exists(account_id)
        .map_err(BotOpError::into_failure)?
    {
        return Err(Failure::from("NOT_FOUND"));
    }
    Ok(account_id.to_owned())
}

fn build_bridge_describe(ops: &dyn HostMailOps, grant: &Grant) -> Reply {
    let ops_map = &contract().operations;
    let allowed: Vec<&str> = OPERATION_ORDER
        .iter()
        .copied()
        .filter(|name| {
            ops_map
                .get(*name)
                .is_some_and(|rule| rule.caps.iter().all(|c| grant.capabilities.contains(c)))
        })
        .collect();
    let writes = allowed.iter().any(|name| {
        matches!(
            *name,
            "mail.send" | "mail.archive" | "mail.mark_read" | "mail.trash"
        )
    });
    let grant_expiry = match grant.expires_at {
        None => json!({ "kind": "never" }),
        Some(ts) => json!({
            "kind": "finite",
            "expiresAt": format_system_time_ms(ts),
        }),
    };
    let has_cap = |cap: &str| grant.capabilities.iter().any(|c| c == cap);
    Reply {
        data: json!({
            "apiVersion": API_VERSION,
            "appVersion": ops.app_version(),
            "installationId": grant.installation_id,
            "operations": allowed,
            "capabilities": grant.capabilities,
            "grantExpiry": grant_expiry,
            "semantics": {
                "cacheOnlyReads": true,
                "sending": has_cap("mail.send"),
                "attachmentBytes": false,
                "providerCalls": writes,
                "draftProposals": has_cap("draft.proposals.create"),
                "draftProposalsSend": false,
                "mailChanges": allowed.iter().any(|n| matches!(*n, "mail.archive" | "mail.mark_read" | "mail.trash")),
                "mailChangeMessagesPerRequest": 1,
                "mailChangeReceiptPolling": "Repeat the identical UUID, operation and params; pending is not provider confirmation.",
                "permanentDeletion": false,
            },
            "bounds": {
                "port": PORT,
                "bind": "127.0.0.1",
                "serveCapability": CAPABILITY,
                "funnel": false,
                "defaultLimit": DEFAULT_LIMIT,
                "maxLimit": MAX_LIMIT,
                "defaultBodyBytes": DEFAULT_BODY_BYTES,
                "maxBodyBytes": MAX_BODY_BYTES,
                "maxAccounts": MAX_ACCOUNTS,
                "callsPerMinute": CALLS_PER_MINUTE,
                "staleAfterSeconds": STALE_AFTER_SECONDS,
                "targetSyncWindowDays": SYNC_WINDOW_DAYS,
                "maxResponseBytes": MAX_RESPONSE,
            },
            "readOnlyMailbox": !writes,
        }),
        meta: host_meta(),
    }
}

fn submit_draft_proposal(
    profile_dir: &Path,
    ops: &dyn HostMailOps,
    grant: &Grant,
    account_id: &str,
    params: &Value,
) -> Result<Reply, Failure> {
    if params.get("to").is_none()
        || params.get("subject").is_none()
        || params.get("bodyText").is_none()
        || params.get("idempotencyKey").is_none()
    {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    let idempotency_key = params["idempotencyKey"]
        .as_str()
        .filter(|s| {
            (8..=80).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        })
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
        .to_owned();
    let to = parse_address_list(params.get("to"), false)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
    let cc = parse_address_list(params.get("cc"), true)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
    let bcc = parse_address_list(params.get("bcc"), true)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
    if to.len() + cc.len() + bcc.len() > MAX_RECIPIENTS {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    let subject = params["subject"]
        .as_str()
        .filter(|s| s.len() <= SUBJECT_BYTES && !s.chars().any(|c| matches!(c, '\r' | '\n' | '\0')))
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
        .to_owned();
    let body_text = params["bodyText"]
        .as_str()
        .filter(|s| s.len() <= MAX_BODY_BYTES)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
        .to_owned();
    let in_reply_to = match params.get("inReplyToMessageId") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if s.is_empty() => String::new(),
        Some(Value::String(s)) if valid_id(s) => s.clone(),
        _ => return Err(Failure::from("INVALID_REQUEST")),
    };
    if !in_reply_to.is_empty()
        && !ops
            .message_exists(account_id, &in_reply_to)
            .map_err(BotOpError::into_failure)?
    {
        return Err(Failure::from("NOT_FOUND"));
    }

    let hash = manage::sha256_hex(
        json!({
            "accountId": account_id,
            "to": to,
            "cc": cc,
            "bcc": bcc,
            "subject": subject,
            "bodyText": body_text,
            "inReplyToMessageId": in_reply_to,
        })
        .to_string()
        .as_bytes(),
    );

    enum DraftWrite {
        Existing(Value),
        Created(Value),
    }

    let outcome = manage::with_drafts_lock(|| -> Result<DraftWrite, Failure> {
        let mut store = manage::load_drafts_store(profile_dir)
            .map_err(|e| Failure::from(map_draft_error(&e)))?;
        let now_ms = unix_ms_i128();
        let mut changed = false;
        let existing_view = {
            let arr = store["proposals"]
                .as_array_mut()
                .ok_or_else(|| Failure::from("STORE_UNAVAILABLE"))?;
            for row in arr.iter_mut() {
                if row["status"] == "pending" && manage::draft_expired(row, now_ms) {
                    row["status"] = json!("expired");
                    changed = true;
                }
            }
            if let Some(existing) = arr.iter().find(|row| {
                row["clientId"].as_str() == Some(grant.client_id.as_str())
                    && row["idempotencyKey"].as_str() == Some(idempotency_key.as_str())
            }) {
                if existing["contentHash"].as_str() != Some(hash.as_str()) {
                    return Err(Failure::from("INVALID_REQUEST"));
                }
                Some(draft_remote_view(existing))
            } else {
                None
            }
        };
        if let Some(view) = existing_view {
            if changed {
                manage::save_drafts_store(profile_dir, &mut store)
                    .map_err(|e| Failure::from(map_draft_error(&e)))?;
            }
            return Ok(DraftWrite::Existing(view));
        }
        let view = {
            let arr = store["proposals"]
                .as_array_mut()
                .ok_or_else(|| Failure::from("STORE_UNAVAILABLE"))?;
            let today = manage::today_utc();
            let day_count = arr
                .iter()
                .filter(|row| {
                    row["clientId"].as_str() == Some(grant.client_id.as_str())
                        && row["createdAt"].as_str().and_then(|s| s.get(..10))
                            == Some(today.as_str())
                })
                .count();
            if day_count >= DRAFTS_PER_DAY {
                return Err(Failure::from("RATE_LIMITED"));
            }
            let pending_count = arr
                .iter()
                .filter(|row| {
                    row["clientId"].as_str() == Some(grant.client_id.as_str())
                        && row["status"] == "pending"
                })
                .count();
            if pending_count >= DRAFTS_PENDING {
                return Err(Failure::from("RATE_LIMITED"));
            }
            let id_hex = Uuid::new_v4().simple().to_string();
            let row = json!({
                "id": format!("dprop-{}", &id_hex[..18]),
                "accountId": account_id,
                "clientId": grant.client_id,
                "to": to,
                "cc": cc,
                "bcc": bcc,
                "subject": subject,
                "bodyText": body_text,
                "inReplyToMessageId": in_reply_to,
                "idempotencyKey": idempotency_key,
                "contentHash": hash,
                "status": "pending",
                "revision": 1,
                "createdAt": observed_at_ms(),
                "expiresAt": iso_after_ms(now_ms + DRAFT_TTL_MS as i128),
                "openedAt": Value::Null,
                "reviewHash": Value::Null,
            });
            let view = draft_remote_view(&row);
            arr.push(row);
            view
        };
        manage::save_drafts_store(profile_dir, &mut store)
            .map_err(|e| Failure::from(map_draft_error(&e)))?;
        Ok(DraftWrite::Created(view))
    })?;

    let (mut data, replay) = match outcome {
        DraftWrite::Existing(view) => (view, true),
        DraftWrite::Created(view) => {
            let _ = manage::note_draft_submission(profile_dir, &grant.client_id);
            (view, false)
        }
    };
    data["idempotentReplay"] = json!(replay);
    let mut meta = host_meta();
    meta["warnings"] = json!([]);
    meta["contentTrust"] = json!("untrusted_mail_data");
    Ok(Reply { data, meta })
}

fn list_draft_proposals(
    profile_dir: &Path,
    grant: &Grant,
    account_id: &str,
    limit: usize,
) -> Result<Reply, Failure> {
    let (items, more) = manage::with_drafts_lock(|| -> Result<(Vec<Value>, bool), Failure> {
        let mut store = manage::load_drafts_store(profile_dir)
            .map_err(|e| Failure::from(map_draft_error(&e)))?;
        let now_ms = unix_ms_i128();
        let mut changed = false;
        let (items, more) = {
            let arr = store["proposals"]
                .as_array_mut()
                .ok_or_else(|| Failure::from("STORE_UNAVAILABLE"))?;
            for row in arr.iter_mut() {
                if row["status"] == "pending" && manage::draft_expired(row, now_ms) {
                    row["status"] = json!("expired");
                    changed = true;
                }
            }
            let matching: Vec<Value> = arr
                .iter()
                .filter(|row| {
                    row["clientId"].as_str() == Some(grant.client_id.as_str())
                        && row["accountId"].as_str() == Some(account_id)
                        && row["status"] == "pending"
                })
                .map(draft_remote_view)
                .collect();
            let more = matching.len() > limit;
            let items = matching.into_iter().take(limit).collect();
            (items, more)
        };
        if changed {
            manage::save_drafts_store(profile_dir, &mut store)
                .map_err(|e| Failure::from(map_draft_error(&e)))?;
        }
        Ok((items, more))
    })?;
    let mut meta = host_meta();
    meta["warnings"] = json!([]);
    meta["contentTrust"] = json!("untrusted_mail_data");
    Ok(Reply {
        data: json!({
            "accountId": account_id,
            "items": items,
            "moreAvailable": more,
            "sends": false,
            "providerDraft": false,
        }),
        meta,
    })
}

fn draft_remote_view(row: &Value) -> Value {
    let body_text = row["bodyText"].as_str().unwrap_or("");
    json!({
        "proposalId": row["id"],
        "accountId": row["accountId"],
        "status": row["status"],
        "subject": row["subject"],
        "to": row["to"],
        "cc": row["cc"],
        "bcc": row["bcc"],
        "createdAt": row["createdAt"],
        "expiresAt": row["expiresAt"],
        "revision": row["revision"],
        "reviewInMorrow": true,
        "sends": false,
        "providerDraft": false,
        "bodyStored": true,
        "bodyBytes": body_text.len(),
    })
}

fn map_draft_error(msg: &str) -> &'static str {
    match msg {
        "REQUEST_TOO_LARGE" => "REQUEST_TOO_LARGE",
        _ => "STORE_UNAVAILABLE",
    }
}

fn parse_send_mail_req(account_id: &str, params: &Value) -> Result<SendMailReq, Failure> {
    if params.get("to").is_none()
        || params.get("subject").is_none()
        || params.get("bodyText").is_none()
    {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    let from_address = match params.get("fromAddress") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.len() > SENDER_BYTES
                || trimmed.chars().any(|c| c.is_whitespace() || c == '\0')
                || !trimmed.contains('@')
            {
                return Err(Failure::from("INVALID_REQUEST"));
            }
            Some(trimmed.to_owned())
        }
        _ => return Err(Failure::from("INVALID_REQUEST")),
    };
    let to = parse_address_list(params.get("to"), false)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
    let cc = parse_address_list(params.get("cc"), true)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
    let bcc = parse_address_list(params.get("bcc"), true)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?;
    if to.len() + cc.len() + bcc.len() > MAX_RECIPIENTS {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    let subject = params["subject"]
        .as_str()
        .filter(|s| s.len() <= SUBJECT_BYTES && !s.chars().any(|c| matches!(c, '\r' | '\n' | '\0')))
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
        .to_owned();
    let body_text = params["bodyText"]
        .as_str()
        .filter(|s| s.len() <= MAX_BODY_BYTES)
        .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
        .to_owned();
    let in_reply_to_message_id = match params.get("inReplyToMessageId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) if valid_id(s) => Some(s.clone()),
        _ => return Err(Failure::from("INVALID_REQUEST")),
    };
    Ok(SendMailReq {
        account_id: account_id.to_owned(),
        from_address,
        to,
        cc,
        bcc,
        subject,
        body_text,
        in_reply_to_message_id,
    })
}

fn send_payload_hash(req: &SendMailReq) -> String {
    manage::sha256_hex(
        json!({
            "accountId": req.account_id,
            "fromAddress": req.from_address.as_deref().unwrap_or(""),
            "to": req.to,
            "cc": req.cc,
            "bcc": req.bcc,
            "subject": req.subject,
            "bodyText": req.body_text,
            "inReplyToMessageId": req.in_reply_to_message_id.as_deref().unwrap_or(""),
        })
        .to_string()
        .as_bytes(),
    )
}

fn valid_id(s: &str) -> bool {
    (1..=120).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn parse_i64_strict(value: &Value) -> Option<i64> {
    if let Some(i) = value.as_i64() {
        return Some(i);
    }
    if let Some(u) = value.as_u64() {
        return i64::try_from(u).ok();
    }
    value.as_f64().and_then(|f| {
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            Some(f as i64)
        } else {
            None
        }
    })
}

fn clamp_limit(val: Option<&Value>) -> Result<usize, Failure> {
    match val {
        None | Some(Value::Null) => Ok(DEFAULT_LIMIT),
        Some(v) => parse_i64_strict(v)
            .filter(|n| (1..=MAX_LIMIT as i64).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| Failure::from("INVALID_REQUEST")),
    }
}

fn clamp_body_bytes(val: Option<&Value>) -> Result<usize, Failure> {
    match val {
        None | Some(Value::Null) => Ok(DEFAULT_BODY_BYTES),
        Some(v) => parse_i64_strict(v)
            .filter(|n| (1..=MAX_BODY_BYTES as i64).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| Failure::from("INVALID_REQUEST")),
    }
}

fn validate_search_query(val: Option<&Value>) -> Result<String, Failure> {
    let Some(raw) = val.and_then(Value::as_str) else {
        return Err(Failure::from("INVALID_REQUEST"));
    };
    if raw.is_empty() || raw.chars().count() > 256 {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    if raw.chars().any(|c| matches!(c, ':' | '"' | '“' | '”')) {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    let tokens: Vec<&str> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() || tokens.len() > 8 || tokens.iter().any(|t| t.chars().count() > 80) {
        return Err(Failure::from("INVALID_REQUEST"));
    }
    Ok(raw.to_owned())
}

fn parse_address_list(value: Option<&Value>, allow_empty: bool) -> Option<Vec<String>> {
    let arr = match value {
        None | Some(Value::Null) if allow_empty => return Some(Vec::new()),
        Some(Value::Array(arr)) => arr,
        _ => return None,
    };
    if (!allow_empty && arr.is_empty()) || arr.len() > MAX_RECIPIENTS {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let text = item.as_str()?.trim();
        if text.is_empty()
            || text.len() > SENDER_BYTES
            || text.chars().any(|c| c.is_whitespace() || c == '\0')
            || !text.contains('@')
        {
            return None;
        }
        out.push(text.to_owned());
    }
    Some(out)
}

fn trim_utf8(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), true)
}

fn truncate_message_summary(msg: &mut CachedMessageSummary) {
    let (s, s_cut) = trim_utf8(&msg.subject, SUBJECT_BYTES);
    let (f, f_cut) = trim_utf8(&msg.from, SENDER_BYTES);
    let (sn, sn_cut) = trim_utf8(&msg.snippet, SNIPPET_BYTES);
    msg.subject = s;
    msg.from = f;
    msg.snippet = sn;
    msg.field_truncation |= s_cut || f_cut || sn_cut;
}

fn truncate_message_list(items: &mut [CachedMessageSummary]) {
    for msg in items {
        truncate_message_summary(msg);
    }
}

struct Freshness {
    stale: Option<bool>,
    last_successful_sync_at: Option<String>,
}

struct Coverage {
    folder_coverage: &'static str,
    body_coverage: &'static str,
}

fn compute_freshness(folders: &[FolderSyncMeta]) -> Freshness {
    if folders.is_empty() {
        return Freshness {
            stale: None,
            last_successful_sync_at: None,
        };
    }
    let times: Vec<i64> = folders
        .iter()
        .filter_map(|f| f.synced_at_ms.filter(|t| *t > 0))
        .collect();
    if times.len() != folders.len() {
        return Freshness {
            stale: None,
            last_successful_sync_at: times.into_iter().min().and_then(iso_from_ms),
        };
    }
    let oldest = *times.iter().min().unwrap_or(&0);
    let now = unix_ms_i128();
    Freshness {
        stale: Some(now - i128::from(oldest) > i128::from(STALE_AFTER_SECONDS) * 1000),
        last_successful_sync_at: iso_from_ms(oldest),
    }
}

fn compute_coverage(folders: &[FolderSyncMeta], stats: &AccountCacheStats) -> Coverage {
    let window_done = !folders.is_empty()
        && folders
            .iter()
            .all(|f| f.window_done && f.sync_horizon_days >= SYNC_WINDOW_DAYS as i64);
    let body_coverage = if stats.total_messages > 0 && stats.bodies_complete == stats.total_messages
    {
        "complete"
    } else {
        "partial"
    };
    Coverage {
        folder_coverage: if window_done { "complete" } else { "partial" },
        body_coverage,
    }
}

fn host_meta() -> Value {
    json!({
        "observedAt": observed_at_ms(),
        "source": "host",
        "stale": Value::Null,
        "offline": Value::Null,
    })
}

fn cache_meta(
    folders: &[FolderSyncMeta],
    stats: &AccountCacheStats,
    warnings: &[String],
) -> Value {
    let fresh = compute_freshness(folders);
    let cov = compute_coverage(folders, stats);
    let mut list = warnings.to_vec();
    if fresh.stale == Some(true) && !list.iter().any(|w| w == "CACHE_STALE") {
        list.push("CACHE_STALE".to_owned());
    }
    json!({
        "observedAt": observed_at_ms(),
        "source": "local_cache",
        "stale": fresh.stale,
        "offline": Value::Null,
        "staleAfterSeconds": STALE_AFTER_SECONDS,
        "lastSuccessfulSyncAt": fresh.last_successful_sync_at,
        "coverage": {
            "providerMailboxComplete": false,
            "targetSyncWindowDays": SYNC_WINDOW_DAYS,
            "folderCoverage": cov.folder_coverage,
            "bodyCoverage": cov.body_coverage,
            "indexCoverage": "bounded",
        },
        "truncated": false,
        "warnings": list,
        "contentTrust": "untrusted_mail_data",
    })
}

fn mark_response_truncated(reply: &mut Reply) {
    reply.meta["truncated"] = json!(true);
    if let Some(warnings) = reply.meta.get_mut("warnings").and_then(Value::as_array_mut) {
        if !warnings.iter().any(|w| w == "RESULT_TRUNCATED") {
            warnings.push(json!("RESULT_TRUNCATED"));
        }
    }
}

fn mark_message_field_truncated(msg: &mut serde_json::Map<String, Value>, flag_key: &str) {
    msg.insert("fieldTruncation".to_owned(), json!(true));
    msg.insert(flag_key.to_owned(), json!(true));
}

fn clamp_message_array_elements(
    arr: &mut [Value],
    field: &str,
) -> bool {
    let mut changed = false;
    match field {
        "to" | "cc" => {
            for item in arr.iter_mut() {
                if let Some(raw) = item.as_str() {
                    let (trimmed, cut) = trim_utf8(raw, SENDER_BYTES);
                    if cut {
                        *item = Value::String(trimmed);
                        changed = true;
                    }
                }
            }
        }
        "attachments" => {
            for item in arr.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    if let Some(name) = obj.get("filename").and_then(Value::as_str) {
                        let (trimmed, cut) = trim_utf8(name, SENDER_BYTES);
                        if cut {
                            obj.insert("filename".to_owned(), Value::String(trimmed));
                            changed = true;
                        }
                    }
                    if let Some(mime) = obj.get("mimeType").and_then(Value::as_str) {
                        let (trimmed, cut) = trim_utf8(mime, 120);
                        if cut {
                            obj.insert("mimeType".to_owned(), Value::String(trimmed));
                            changed = true;
                        }
                    }
                }
            }
        }
        _ => {}
    }
    changed
}

fn trim_message_array(
    msg: &mut serde_json::Map<String, Value>,
    field: &str,
    flag_key: &str,
) -> bool {
    let Some(arr) = msg.get_mut(field).and_then(Value::as_array_mut) else {
        return false;
    };
    if arr.is_empty() {
        return false;
    }
    let trimmed = if arr.len() > 1 {
        let next_len = (arr.len() / 2).max(1);
        arr.truncate(next_len);
        true
    } else if clamp_message_array_elements(arr, field) {
        true
    } else {
        arr.clear();
        true
    };
    if trimmed {
        mark_message_field_truncated(msg, flag_key);
    }
    trimmed
}

fn shrink_body_text(data: &mut Value) -> bool {
    let Some(text) = data
        .get("body")
        .and_then(|b| b.get("text"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    let next_cap = text.len() / 2;
    let (cut, _) = trim_utf8(text, next_cap);
    let len = cut.len();
    data["body"]["text"] = json!(cut);
    data["body"]["truncated"] = json!(true);
    data["body"]["returnedBytes"] = json!(len);
    true
}

fn json_encoded_bytes(val: Option<&Value>) -> usize {
    val.and_then(|v| serde_json::to_vec(v).ok().map(|b| b.len()))
        .unwrap_or(0)
}

fn fit_reply(reply: &mut Reply, request_id: Option<&str>, installation_id: &str) {
    let encoded_len = |data: &Value, meta: &Value| -> usize {
        serde_json::to_vec(&json!({
            "apiVersion": API_VERSION,
            "requestId": request_id,
            "installationId": installation_id,
            "ok": true,
            "data": data,
            "meta": meta,
        }))
        .map_or(usize::MAX, |b| b.len())
    };
    if encoded_len(&reply.data, &reply.meta) <= MAX_RESPONSE {
        return;
    }
    mark_response_truncated(reply);
    while reply
        .data
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
        && encoded_len(&reply.data, &reply.meta) > MAX_RESPONSE
    {
        if let Some(items) = reply.data.get_mut("items").and_then(Value::as_array_mut) {
            items.pop();
        }
        reply.data["moreAvailable"] = json!(true);
    }

    for _ in 0..48 {
        if encoded_len(&reply.data, &reply.meta) <= MAX_RESPONSE {
            break;
        }
        let to_bytes = reply
            .data
            .get("message")
            .and_then(|m| m.get("to"))
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            .map(|v| json_encoded_bytes(Some(v)))
            .unwrap_or(0);
        let cc_bytes = reply
            .data
            .get("message")
            .and_then(|m| m.get("cc"))
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            .map(|v| json_encoded_bytes(Some(v)))
            .unwrap_or(0);
        let att_bytes = reply
            .data
            .get("message")
            .and_then(|m| m.get("attachments"))
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            .map(|v| json_encoded_bytes(Some(v)))
            .unwrap_or(0);
        let body_bytes = reply
            .data
            .get("body")
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::len)
            .unwrap_or(0);

        let largest = to_bytes.max(cc_bytes).max(att_bytes).max(body_bytes);
        if largest == 0 {
            break;
        }
        let changed = if to_bytes == largest {
            reply
                .data
                .get_mut("message")
                .and_then(Value::as_object_mut)
                .is_some_and(|msg| trim_message_array(msg, "to", "toTruncated"))
        } else if cc_bytes == largest {
            reply
                .data
                .get_mut("message")
                .and_then(Value::as_object_mut)
                .is_some_and(|msg| trim_message_array(msg, "cc", "ccTruncated"))
        } else if att_bytes == largest {
            reply
                .data
                .get_mut("message")
                .and_then(Value::as_object_mut)
                .is_some_and(|msg| trim_message_array(msg, "attachments", "attachmentsTruncated"))
        } else {
            shrink_body_text(&mut reply.data)
        };
        if !changed {
            break;
        }
    }

    if encoded_len(&reply.data, &reply.meta) > MAX_RESPONSE {
        if let Some(items) = reply.data.get_mut("items").and_then(Value::as_array_mut) {
            items.clear();
            reply.data["moreAvailable"] = json!(true);
        }
    }
    if encoded_len(&reply.data, &reply.meta) > MAX_RESPONSE {
        if let Some(msg) = reply.data.get_mut("message").and_then(Value::as_object_mut) {
            for (field, flag) in [
                ("to", "toTruncated"),
                ("cc", "ccTruncated"),
                ("attachments", "attachmentsTruncated"),
            ] {
                if let Some(arr) = msg.get_mut(field).and_then(Value::as_array_mut) {
                    if !arr.is_empty() {
                        arr.clear();
                        mark_message_field_truncated(msg, flag);
                    }
                }
            }
        }
    }
    if encoded_len(&reply.data, &reply.meta) > MAX_RESPONSE
        && reply
            .data
            .get("body")
            .and_then(|b| b.get("text"))
            .is_some_and(Value::is_string)
    {
        reply.data["body"]["text"] = json!("");
        reply.data["body"]["truncated"] = json!(true);
        reply.data["body"]["returnedBytes"] = json!(0);
    }
}

fn decode_hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (idx, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[idx * 2..idx * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn observed_at_ms() -> String {
    format_system_time_ms(SystemTime::now())
}

fn format_system_time_ms(time: SystemTime) -> String {
    const CONFIG: u128 = Config::DEFAULT
        .set_time_precision(TimePrecision::Second {
            decimal_digits: std::num::NonZeroU8::new(3),
        })
        .encode();
    OffsetDateTime::from(time)
        .format(&Iso8601::<CONFIG>)
        .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".to_owned())
}

fn iso_from_ms(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    let nanos = i128::from(ms) * 1_000_000;
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|dt| {
            const CONFIG: u128 = Config::DEFAULT
                .set_time_precision(TimePrecision::Second {
                    decimal_digits: std::num::NonZeroU8::new(3),
                })
                .encode();
            dt.format(&Iso8601::<CONFIG>).ok()
        })
}

fn iso_after_ms(ms: i128) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(ms * 1_000_000)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

fn utc_day_from_ms(ms: i128) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(ms * 1_000_000)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
        .and_then(|s| s.get(..10).map(str::to_owned))
        .unwrap_or_else(|| "1970-01-01".to_owned())
}

fn unix_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn unix_ms_i128() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i128::try_from(d.as_millis()).unwrap_or(i128::MAX))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenStatus {
    pub listening: bool,
    pub error: Option<String>,
    pub port: u16,
}

impl Default for ListenStatus {
    fn default() -> Self {
        Self {
            listening: false,
            error: None,
            port: PORT,
        }
    }
}

impl ListenStatus {
    pub fn to_json(&self) -> Value {
        let port = if self.port == 0 { PORT } else { self.port };
        json!({
            "listening": self.listening,
            "error": self.error,
            "host": "127.0.0.1",
            "port": port,
            "address": if self.listening { "127.0.0.1" } else { "" },
        })
    }
}

struct RunningListener {
    profile_dir: PathBuf,
    shutdown_tx: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    task_done_rx: Option<mpsc::Receiver<()>>,
}

/// On-demand loopback listener controller.
/// Starts zero threads and binds zero sockets until `sync_state` observes `enabled: true` with a live grant.
pub struct ListenerController {
    lifecycle: Mutex<Option<RunningListener>>,
    #[cfg(test)]
    sync_state_count: std::sync::atomic::AtomicUsize,
    status: Arc<Mutex<ListenStatus>>,
}

impl Default for ListenerController {
    fn default() -> Self {
        Self::new()
    }
}

impl ListenerController {
    pub fn new() -> Self {
        Self {
            lifecycle: Mutex::new(None),
            #[cfg(test)]
            sync_state_count: std::sync::atomic::AtomicUsize::new(0),
            status: Arc::new(Mutex::new(ListenStatus::default())),
        }
    }

    pub fn status(&self) -> ListenStatus {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn sync_state(&self, profile_dir: &Path, ops: Arc<dyn HostMailOps>) -> ListenStatus {
        self.sync_state_with_runtime(profile_dir, ops, None)
    }

    pub fn sync_state_with_runtime(
        &self,
        profile_dir: &Path,
        ops: Arc<dyn HostMailOps>,
        runtime_handle: Option<tokio::runtime::Handle>,
    ) -> ListenStatus {
        #[cfg(test)]
        self.sync_state_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let should_listen = should_listen_for_profile(profile_dir);
        let mut guard = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());

        if !should_listen {
            stop_running_locked(&mut guard, &self.status);
            return self.status();
        }

        if let Some(running) = guard.as_ref() {
            let same_dir = running.profile_dir == profile_dir;
            let alive = running
                .thread
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
                || running
                    .task
                    .as_ref()
                    .is_some_and(|handle| !handle.is_finished());
            if same_dir && alive && self.status().listening {
                return self.status();
            }
            stop_running_locked(&mut guard, &self.status);
        }

        let (startup_tx, startup_rx) = mpsc::sync_channel::<ListenStatus>(1);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let status_ref = Arc::clone(&self.status);
        let dir_owned = profile_dir.to_path_buf();

        if let Some(rt_handle) = runtime_handle {
            let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
            let task = rt_handle.spawn(async move {
                let listener = match crate::bind(PORT).await {
                    Ok(listener) => listener,
                    Err(err) => {
                        let code = if err.kind() == io::ErrorKind::AddrInUse {
                            "port_in_use"
                        } else {
                            "listen_failed"
                        };
                        let failed = ListenStatus {
                            listening: false,
                            error: Some(code.to_owned()),
                            port: PORT,
                        };
                        *status_ref.lock().unwrap_or_else(|p| p.into_inner()) = failed.clone();
                        let _ = startup_tx.send(failed);
                        let _ = done_tx.send(());
                        return;
                    }
                };
                let bound_port = listener.local_addr().map_or(PORT, |addr| addr.port());
                let ready = ListenStatus {
                    listening: true,
                    error: None,
                    port: bound_port,
                };
                *status_ref.lock().unwrap_or_else(|p| p.into_inner()) = ready.clone();
                let _ = startup_tx.send(ready);

                let backend = LiveBackend::new(dir_owned, ops);
                let serve_res = crate::serve(listener, backend, async {
                    let _ = shutdown_rx.await;
                })
                .await;
                let final_status = ListenStatus {
                    listening: false,
                    error: serve_res.err().map(|_| "listen_failed".to_owned()),
                    port: PORT,
                };
                *status_ref.lock().unwrap_or_else(|p| p.into_inner()) = final_status;
                let _ = done_tx.send(());
            });

            let startup_status = startup_rx.recv().unwrap_or_else(|_| ListenStatus {
                listening: false,
                error: Some("listen_failed".to_owned()),
                port: PORT,
            });
            if startup_status.listening {
                *guard = Some(RunningListener {
                    profile_dir: profile_dir.to_path_buf(),
                    shutdown_tx: Some(shutdown_tx),
                    thread: None,
                    task: Some(task),
                    task_done_rx: Some(done_rx),
                });
            } else {
                task.abort();
                let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
                *self.status.lock().unwrap_or_else(|p| p.into_inner()) = startup_status.clone();
            }
            return startup_status;
        }

        let spawned = thread::Builder::new()
            .name("morrow-bot-loopback".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let failed = ListenStatus {
                        listening: false,
                        error: Some("listen_failed".to_owned()),
                        port: PORT,
                    };
                    *status_ref.lock().unwrap_or_else(|p| p.into_inner()) = failed.clone();
                    let _ = startup_tx.send(failed);
                    return;
                };
                rt.block_on(async move {
                    let listener = match crate::bind(PORT).await {
                        Ok(listener) => listener,
                        Err(err) => {
                            let code = if err.kind() == io::ErrorKind::AddrInUse {
                                "port_in_use"
                            } else {
                                "listen_failed"
                            };
                            let failed = ListenStatus {
                                listening: false,
                                error: Some(code.to_owned()),
                                port: PORT,
                            };
                            *status_ref.lock().unwrap_or_else(|p| p.into_inner()) = failed.clone();
                            let _ = startup_tx.send(failed);
                            return;
                        }
                    };
                    let bound_port = listener.local_addr().map_or(PORT, |addr| addr.port());
                    let ready = ListenStatus {
                        listening: true,
                        error: None,
                        port: bound_port,
                    };
                    *status_ref.lock().unwrap_or_else(|p| p.into_inner()) = ready.clone();
                    let _ = startup_tx.send(ready);

                    let backend = LiveBackend::new(dir_owned, ops);
                    let serve_res = crate::serve(listener, backend, async {
                        let _ = shutdown_rx.await;
                    })
                    .await;
                    let final_status = ListenStatus {
                        listening: false,
                        error: serve_res.err().map(|_| "listen_failed".to_owned()),
                        port: PORT,
                    };
                    *status_ref.lock().unwrap_or_else(|p| p.into_inner()) = final_status;
                });
            });

        let handle = match spawned {
            Ok(h) => h,
            Err(_) => {
                let failed = ListenStatus {
                    listening: false,
                    error: Some("listen_failed".to_owned()),
                    port: PORT,
                };
                *self.status.lock().unwrap_or_else(|p| p.into_inner()) = failed.clone();
                return failed;
            }
        };

        let startup_status = startup_rx.recv().unwrap_or_else(|_| ListenStatus {
            listening: false,
            error: Some("listen_failed".to_owned()),
            port: PORT,
        });
        if startup_status.listening {
            *guard = Some(RunningListener {
                profile_dir: profile_dir.to_path_buf(),
                shutdown_tx: Some(shutdown_tx),
                thread: Some(handle),
                task: None,
                task_done_rx: None,
            });
        } else {
            let _ = handle.join();
            *self.status.lock().unwrap_or_else(|p| p.into_inner()) = startup_status.clone();
        }
        startup_status
    }

    pub fn stop_and_join(&self) -> ListenStatus {
        let mut guard = self.lifecycle.lock().unwrap_or_else(|p| p.into_inner());
        stop_running_locked(&mut guard, &self.status);
        self.status()
    }
}

impl Drop for ListenerController {
    fn drop(&mut self) {
        let _ = self.stop_and_join();
    }
}

fn should_listen_for_profile(profile_dir: &Path) -> bool {
    let loaded = manage::load_store(profile_dir);
    if !loaded.ok {
        return false;
    }
    let Some(store) = loaded.store else {
        return false;
    };
    if store["enabled"] != true {
        return false;
    }
    manage::live_grant_exists(&store, unix_ms_i128())
}

fn stop_running_locked(
    slot: &mut Option<RunningListener>,
    status: &Arc<Mutex<ListenStatus>>,
) {
    if let Some(mut running) = slot.take() {
        if let Some(tx) = running.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = running.thread.take() {
            let _ = handle.join();
        }
        if let Some(done_rx) = running.task_done_rx.take() {
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        }
        if let Some(task) = running.task.take() {
            if !task.is_finished() {
                task.abort();
            }
        }
    }
    *status.lock().unwrap_or_else(|p| p.into_inner()) = ListenStatus::default();
}

/// Dispatches an IPC command for a caller that wants clean separation.
pub fn dispatch_bot_ipc(
    host: &mut dyn morrow_ipc_dispatcher::spoke::SpokeHost,
    channel: &str,
    payload: &Value,
    controller: &ListenerController,
    ops: Arc<dyn HostMailOps>,
) -> Option<Value> {
    ipc::dispatch_with_controller(host, channel, payload, controller, ops)
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::{
        spoke::{HttpsProbeTransport, SpokeHost},
        Window,
    };
    use rusqlite::Connection;
    use std::collections::BTreeMap;
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Duration;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-bot-runtime-bridge-{}-{}-{}",
                std::process::id(),
                n,
                label
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct MockMailOps {
        send_count: AtomicUsize,
        action_count: AtomicUsize,
        fail_send_unknown: AtomicBool,
        panic_send: AtomicBool,
        panic_action: AtomicBool,
        send_started: Mutex<Option<oneshot::Sender<()>>>,
        send_release: Mutex<Option<mpsc::Receiver<()>>>,
        pre_arm_started: Mutex<Option<oneshot::Sender<()>>>,
        pre_arm_release: Mutex<Option<mpsc::Receiver<()>>>,
        search_started: Mutex<Option<oneshot::Sender<()>>>,
        search_release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl Default for MockMailOps {
        fn default() -> Self {
            Self {
                send_count: AtomicUsize::new(0),
                action_count: AtomicUsize::new(0),
                fail_send_unknown: AtomicBool::new(false),
                panic_send: AtomicBool::new(false),
                panic_action: AtomicBool::new(false),
                send_started: Mutex::new(None),
                send_release: Mutex::new(None),
                pre_arm_started: Mutex::new(None),
                pre_arm_release: Mutex::new(None),
                search_started: Mutex::new(None),
                search_release: Mutex::new(None),
            }
        }
    }

    impl HostMailOps for MockMailOps {
        fn app_version(&self) -> &str {
            "2.2.0-smoke"
        }

        fn message_exists(&self, account_id: &str, message_id: &str) -> Result<bool, BotOpError> {
            if let Some(tx) = self.pre_arm_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.pre_arm_release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            Ok(account_id == "acct-1" && message_id == "msg-1")
        }

        fn list_accounts(&self) -> Result<Vec<BotAccountInfo>, BotOpError> {
            Ok(vec![BotAccountInfo {
                account_id: "acct-1".to_owned(),
                email: "user@example.invalid".to_owned(),
                display_name: "Primary".to_owned(),
                provider: "imap".to_owned(),
                auth_kind: "password".to_owned(),
                reauthentication: "not_observed".to_owned(),
            }])
        }

        fn list_cached_messages(
            &self,
            account_id: &str,
            _folder: &str,
            _limit: usize,
        ) -> Result<CachedMessageList, BotOpError> {
            Ok(CachedMessageList {
                items: vec![CachedMessageSummary {
                    message_id: "msg-1".to_owned(),
                    account_id: account_id.to_owned(),
                    folder_id: "INBOX".to_owned(),
                    subject: "Smoke Subject".to_owned(),
                    from: "sender@example.invalid".to_owned(),
                    date: Some("2026-12-10T00:00:00.000Z".to_owned()),
                    snippet: "Smoke snippet".to_owned(),
                    unread: true,
                    body_cached: true,
                    has_attachments: true,
                    attachment_count: 1,
                    snoozed: false,
                    field_truncation: false,
                }],
                more_available: false,
                warnings: Vec::new(),
                folders: vec![FolderSyncMeta {
                    synced_at_ms: Some(i64::try_from(unix_ms_u64()).unwrap_or(1_700_000_000_000)),
                    window_done: true,
                    sync_horizon_days: 180,
                }],
                cache_stats: AccountCacheStats {
                    total_messages: 1,
                    bodies_complete: 1,
                },
            })
        }

        fn search_cached_messages(
            &self,
            account_id: &str,
            _query: &str,
            limit: usize,
        ) -> Result<CachedMessageList, BotOpError> {
            if let Some(tx) = self.search_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.search_release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            self.list_cached_messages(account_id, "inbox", limit)
        }

        fn get_cached_message(
            &self,
            account_id: &str,
            message_id: &str,
            max_body_bytes: usize,
            include_attachment_names: bool,
        ) -> Result<CachedMessageDetail, BotOpError> {
            if account_id != "acct-1" || message_id != "msg-1" {
                return Err(BotOpError::not_found());
            }
            let (text, cut) = trim_utf8("Hello from cached message body.", max_body_bytes);
            let len = text.len();
            Ok(CachedMessageDetail {
                summary: CachedMessageSummary {
                    message_id: "msg-1".to_owned(),
                    account_id: account_id.to_owned(),
                    folder_id: "INBOX".to_owned(),
                    subject: "Smoke Subject".to_owned(),
                    from: "sender@example.invalid".to_owned(),
                    date: Some("2026-12-10T00:00:00.000Z".to_owned()),
                    snippet: "Smoke snippet".to_owned(),
                    unread: true,
                    body_cached: true,
                    has_attachments: true,
                    attachment_count: 1,
                    snoozed: false,
                    field_truncation: false,
                },
                to: vec!["user@example.invalid".to_owned()],
                attachments: include_attachment_names.then(|| {
                    vec![CachedAttachmentInfo {
                        index: 0,
                        filename: "report.pdf".to_owned(),
                        mime_type: "application/pdf".to_owned(),
                        size: 1234,
                        inline: false,
                    }]
                }),
                body: CachedBody {
                    kind: "text".to_owned(),
                    text,
                    complete: true,
                    truncated: cut,
                    returned_bytes: len,
                },
                warnings: Vec::new(),
                folders: vec![FolderSyncMeta {
                    synced_at_ms: Some(i64::try_from(unix_ms_u64()).unwrap_or(1_700_000_000_000)),
                    window_done: true,
                    sync_horizon_days: 180,
                }],
                cache_stats: AccountCacheStats {
                    total_messages: 1,
                    bodies_complete: 1,
                },
            })
        }

        fn get_cached_attachment_meta(
            &self,
            account_id: &str,
            message_id: &str,
            index: usize,
        ) -> Result<CachedAttachmentInfo, BotOpError> {
            if account_id != "acct-1" || message_id != "msg-1" {
                return Err(BotOpError::not_found());
            }
            if index != 0 {
                return Err(BotOpError::attachment_not_in_cache());
            }
            Ok(CachedAttachmentInfo {
                index: 0,
                filename: "report.pdf".to_owned(),
                mime_type: "application/pdf".to_owned(),
                size: 1234,
                inline: false,
            })
        }

        fn get_account_health(&self, account_id: &str) -> Result<AccountHealthSnapshot, BotOpError> {
            if account_id != "acct-1" {
                return Err(BotOpError::not_found());
            }
            Ok(AccountHealthSnapshot {
                sync_state: "ok".to_owned(),
                last_observed_at: Some("2026-12-10T00:00:00.000Z".to_owned()),
                paused_until: None,
                needs_reauth: false,
                folders: vec![FolderSyncMeta {
                    synced_at_ms: Some(i64::try_from(unix_ms_u64()).unwrap_or(1_700_000_000_000)),
                    window_done: true,
                    sync_horizon_days: 180,
                }],
                cache_stats: AccountCacheStats {
                    total_messages: 1,
                    bodies_complete: 1,
                },
            })
        }

        fn list_agent_proposals(
            &self,
            account_id: &str,
            _limit: usize,
        ) -> Result<AgentProposalList, BotOpError> {
            Ok(AgentProposalList {
                items: vec![AgentProposalItem {
                    proposal_id: "prop-1".to_owned(),
                    account_id: account_id.to_owned(),
                    message_id: "msg-1".to_owned(),
                    created_at: Some("2026-12-10T00:00:00.000Z".to_owned()),
                }],
                more_available: false,
            })
        }

        fn send_mail(
            &self,
            _account_id: &str,
            req: SendMailReq,
        ) -> Result<SendMailOutcome, BotOpError> {
            self.send_count.fetch_add(1, AtomicOrdering::SeqCst);
            if self.panic_send.load(AtomicOrdering::SeqCst) {
                panic!("simulated send_mail panic");
            }
            if let Some(tx) = self.send_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.send_release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            if self.fail_send_unknown.load(AtomicOrdering::SeqCst) {
                return Err(BotOpError::send_outcome_unknown(Some(
                    "<unknown@example.invalid>".to_owned(),
                )));
            }
            Ok(SendMailOutcome {
                message_id: "<sent-1@example.invalid>".to_owned(),
                from_address: req
                    .from_address
                    .unwrap_or_else(|| "user@example.invalid".to_owned()),
                accepted_recipients: req.to,
                rejected_recipients: Vec::new(),
                partial_warning: None,
            })
        }

        fn apply_mail_action(
            &self,
            _account_id: &str,
            _action: MailActionKind,
            _message_id: &str,
        ) -> Result<MailActionOutcome, BotOpError> {
            let n = self.action_count.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            if self.panic_action.load(AtomicOrdering::SeqCst) {
                panic!("simulated apply_mail_action panic");
            }
            Ok(MailActionOutcome {
                state: MailActionState::Completed,
                action_id: Some(format!("act-{n}")),
                generation: Some(1),
                undo_op_id: Some(format!("undo-{n}")),
                error_code: None,
                warning: None,
            })
        }
    }

    struct SmokeHost {
        profile: PathBuf,
    }

    impl SmokeHost {
        fn new(profile: &Path) -> Self {
            let conn = Connection::open(profile.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT);
                 INSERT OR REPLACE INTO accounts VALUES ('acct-1', 'user@example.invalid', 'Primary');",
            )
            .unwrap();
            Self {
                profile: profile.to_path_buf(),
            }
        }
    }

    impl SpokeHost for SmokeHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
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
        fn probe_https_get(
            &mut self,
            _endpoint: &str,
            _timeout_ms: u64,
            _max_bytes: usize,
        ) -> HttpsProbeTransport {
            HttpsProbeTransport::Failed {
                reason: "unreachable",
            }
        }
    }

    #[test]
    fn budget_tracker_enforces_limits_and_releases_on_drop() {
        let tracker = Arc::new(BudgetTracker::new(BudgetLimits {
            calls_per_minute: 3,
            burst: 2,
            global_per_minute: 10,
            searches_per_minute: 1,
            bodies_per_minute: 1,
            client_concurrency: 2,
            global_concurrency: 4,
            bytes_per_minute: 100,
            bytes_per_day: 200,
        }));
        let t0 = 60_000u64;
        // Concurrency slot 1 & 2 succeed; 3rd concurrent call blocked with 1000ms retry.
        let g1 = tracker.admit("c1", CallKind::Call, 0, t0).unwrap();
        let g2 = tracker.admit("c1", CallKind::Call, 0, t0).unwrap();
        assert_eq!(tracker.admit("c1", CallKind::Call, 0, t0).err(), Some(1000));
        drop(g1);
        drop(g2);

        // Next second avoids burst=2, then 3rd minute call succeeds, 4th blocked by calls_per_minute=3.
        assert!(tracker.admit("c1", CallKind::Call, 0, t0 + 1000).is_ok());
        assert!(tracker
            .admit("c1", CallKind::Call, 0, t0 + 1000)
            .is_err());

        // Bytes per minute and bytes per day enforcement.
        tracker.commit_bytes("c2", 100, t0);
        assert!(tracker.admit("c2", CallKind::Call, 0, t0).is_err());
        assert!(tracker.admit("c3", CallKind::Call, 200, t0).is_err());
    }

    #[test]
    fn receipt_ledger_prevents_double_send_and_rejects_param_mismatch() {
        let dir = TempDir::new("receipts");
        let ledger = ReceiptLedger::new();
        let grant = Grant {
            client_id: "client-1".to_owned(),
            installation_id: "install-1".to_owned(),
            verifier: [0u8; 32],
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec!["mail.send".to_owned(), "mail.archive".to_owned()],
        };
        let req = SendMailReq {
            account_id: "acct-1".to_owned(),
            from_address: Some("user@example.invalid".to_owned()),
            to: vec!["rcpt@example.invalid".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Hello".to_owned(),
            body_text: "Body".to_owned(),
            in_reply_to_message_id: None,
        };
        let hash = send_payload_hash(&req);
        let req_id = "aaaaaaaa-bbbb-4ccc-8ddd-111111111111";

        let audit_id = match ledger
            .claim_or_replay_send(&dir.0, &grant, req_id, &req, &hash, 1_700_000_000_000)
            .unwrap()
        {
            SendClaimOutcome::Claimed { audit_id, .. } => audit_id,
            _ => panic!("expected fresh claim"),
        };
        // Simulate timeout marking pending -> unknown.
        ledger.mark_send_unknown(&dir.0, &audit_id).unwrap();

        // Identical replay returns SEND_OUTCOME_UNKNOWN without re-claiming.
        match ledger
            .claim_or_replay_send(&dir.0, &grant, req_id, &req, &hash, 1_700_000_001_000)
            .unwrap()
        {
            SendClaimOutcome::ReplayFailure(f) => {
                assert_eq!(f.code, "SEND_OUTCOME_UNKNOWN");
                assert_eq!(f.audit_id.as_deref(), Some(audit_id.as_str()));
            }
            _ => panic!("expected SEND_OUTCOME_UNKNOWN replay"),
        }

        // Same requestId with different subject -> INVALID_REQUEST.
        let mut altered = req.clone();
        altered.subject = "Tampered".to_owned();
        let altered_hash = send_payload_hash(&altered);
        let err = ledger
            .claim_or_replay_send(
                &dir.0,
                &grant,
                req_id,
                &altered,
                &altered_hash,
                1_700_000_002_000,
            )
            .err()
            .unwrap();
        assert_eq!(err.code, "INVALID_REQUEST");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.0.join("bot-send-receipts.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn snapshot_detects_native_mcp_and_node_fallback() {
        let dir = TempDir::new("mcp-detect");
        let bin_dir = dir.0.join("MacOS");
        fs::create_dir_all(&bin_dir).unwrap();
        let desktop_exe = bin_dir.join("morrow-desktop-macos");
        let native_mcp = bin_dir.join("morrow-mcp-native");
        fs::write(&desktop_exe, b"exe").unwrap();
        fs::write(&native_mcp, b"mcp").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&native_mcp, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let native_info = manage::detect_mcp_info_for(
            Some(&desktop_exe),
            Some(&dir.0),
            false,
            "darwin",
        );
        assert_eq!(native_info["mode"], "native");
        assert_eq!(native_info["requiresNode"], false);
        assert_eq!(native_info["launcherAvailable"], true);
        assert_eq!(native_info["sourceCheckout"], false);
        assert_eq!(native_info["command"], native_info["launcherPath"]);

        // Remove native binary and test source-checkout scripts/morrow-mcp.js fallback.
        fs::remove_file(&native_mcp).unwrap();
        let repo_scripts = dir.0.join("scripts");
        fs::create_dir_all(&repo_scripts).unwrap();
        fs::write(repo_scripts.join("morrow-mcp.js"), b"// mcp").unwrap();
        let node_info = manage::detect_mcp_info_for(
            Some(&desktop_exe),
            Some(&dir.0),
            false,
            "darwin",
        );
        assert_eq!(node_info["mode"], "node");
        assert_eq!(node_info["requiresNode"], true);
        assert_eq!(node_info["command"], "node");
        assert_eq!(node_info["launcherAvailable"], true);
        assert_eq!(node_info["sourceCheckout"], true);
        assert!(Path::new(node_info["launcherPath"].as_str().unwrap())
            .ends_with(Path::new("scripts").join("morrow-mcp.js")));

        // Windows native .exe detection.
        let win_dir = dir.0.join("win");
        fs::create_dir_all(&win_dir).unwrap();
        let win_exe = win_dir.join("morrow-desktop-windows.exe");
        let win_mcp = win_dir.join("morrow-mcp-native.exe");
        fs::write(&win_exe, b"exe").unwrap();
        fs::write(&win_mcp, b"mcp").unwrap();
        let win_info =
            manage::detect_mcp_info_for(Some(&win_exe), Some(&win_dir), true, "win32");
        assert_eq!(win_info["mode"], "native");
        assert_eq!(win_info["requiresNode"], false);
        assert_eq!(win_info["platform"], "win32");
        assert!(win_info["launcherPath"]
            .as_str()
            .unwrap()
            .ends_with("morrow-mcp-native.exe"));
    }

    fn http_post_raw(
        port: u16,
        token: &str,
        body: &Value,
    ) -> Result<(u16, Value), io::Error> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let payload = serde_json::to_vec(body).unwrap();
        let req = format!(
            "POST /api/bot/v1/call HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json\r\n\
             Authorization: Bearer {token}\r\n\
             Tailscale-App-Capabilities: {{\"com.coke1120.morrow-mail/bot-access\":[{{\"readBridge\":true}}]}}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(req.as_bytes())?;
        stream.write_all(&payload)?;
        stream.flush()?;
        let mut resp = String::new();
        stream.read_to_string(&mut resp)?;
        let (head, body_text) = resp
            .split_once("\r\n\r\n")
            .ok_or_else(|| io::Error::other("invalid HTTP response"))?;
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| io::Error::other("missing HTTP status"))?;
        let json_val: Value = serde_json::from_str(body_text).map_err(io::Error::other)?;
        Ok((status, json_val))
    }

    #[test]
    fn readiness_only_observes_listener_and_redacts_grants_without_persisting_v1_migration() {
        let dir = TempDir::new("readiness");
        let mut host = SmokeHost::new(&dir.0);
        let controller = ListenerController::new();
        let ops_impl = Arc::new(MockMailOps::default());
        let ops: Arc<dyn HostMailOps> = ops_impl.clone();
        let mut ids = Vec::new();

        for (cap, expires, revoked) in [
            ("mail.headers.read", "2099-01-01T00:00:00Z", false),
            ("draft.proposals.create", "2099-01-01T00:00:00Z", false),
            ("mail.archive", "2099-01-01T00:00:00Z", false),
            ("mail.headers.read", "2000-01-01T00:00:00Z", false),
            ("mail.headers.read", "2099-01-01T00:00:00Z", true),
        ] {
            let minted = manage::mint_grant(
                &host,
                &dir.0,
                &json!({
                    "label": "Triage",
                    "platform": "mcp_agent",
                    "accountIds": ["acct-1"],
                    "capabilities": [cap],
                    "mailActionConsent": { "accountIds": ["acct-1"], "capabilities": [cap] },
                }),
            )
            .unwrap();
            ids.push((minted["grant"]["clientId"].clone(), expires, revoked));
        }
        let mut legacy = manage::load_store(&dir.0).store.unwrap();
        legacy["version"] = json!(1);
        legacy["enabled"] = json!(true);
        for (index, grant) in legacy["grants"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            let (_, expires, revoked) = ids[index];
            grant.as_object_mut().unwrap().remove("expiry");
            grant["expiresAt"] = json!(expires);
            if revoked {
                grant["revokedAt"] = json!("2026-01-01T00:00:00Z");
            }
            grant["proactive"] = json!({ "secretKey": "fixture-redaction-canary" });
        }
        legacy["grants"][2]["accountIds"] = json!(["acct-1", "disconnected"]);
        manage::save_store(&dir.0, &legacy).unwrap();
        let store_path = dir.0.join("bot-access.json");
        let before = fs::read(&store_path).unwrap();
        let expected = [
            ("active", "read_only"),
            ("active", "draft_proposals"),
            ("active", "write_enabled"),
            ("expired", "read_only"),
            ("revoked", "read_only"),
        ];

        for (index, ((id, _, _), (status, tier))) in ids.iter().zip(expected).enumerate() {
            let check = dispatch_bot_ipc(
                &mut host,
                "bot:getAccess",
                &json!({ "mode": "readiness", "clientId": id }),
                &controller,
                Arc::clone(&ops),
            )
            .unwrap();
            assert_eq!(check["value"]["success"], true);
            let data = &check["value"]["data"];
            assert_eq!(data["enabled"], true);
            assert_eq!(data["readOnly"], true);
            assert_eq!(data["listen"]["listening"], false);
            assert_eq!(data["selectedGrant"]["status"], status);
            assert_eq!(data["selectedGrant"]["accessTier"], tier);
            if index == 2 {
                assert_eq!(
                    data["selectedGrant"]["writeCapabilities"],
                    json!(["mail.archive"])
                );
                assert_eq!(
                    data["selectedGrant"]["disconnectedAccountIds"],
                    json!(["disconnected"])
                );
            }
            for field in ["audit", "sends", "mailActions", "drafts"] {
                assert!(data.get(field).is_none());
            }
            let serialized = data.to_string();
            for private in ["fixture-redaction-canary", "verifier", "secretKey"] {
                assert!(!serialized.contains(private));
            }
        }
        assert_eq!(fs::read(&store_path).unwrap(), before);
        assert!(!dir.0.join("bot-audit.log").exists());
        assert_eq!(controller.sync_state_count.load(AtomicOrdering::Relaxed), 0);
        assert!(controller.lifecycle.lock().unwrap().is_none());
        assert_eq!(ops_impl.send_count.load(AtomicOrdering::Relaxed), 0);
        assert_eq!(ops_impl.action_count.load(AtomicOrdering::Relaxed), 0);

        *controller.status.lock().unwrap() = ListenStatus {
            listening: false,
            error: Some("port_in_use".to_owned()),
            port: PORT,
        };
        let result = dispatch_bot_ipc(
            &mut host,
            "bot:getAccess",
            &json!({ "mode": "readiness", "clientId": "missing" }),
            &controller,
            ops,
        )
        .unwrap();
        assert_eq!(result["value"]["data"]["listen"]["error"], "port_in_use");
        assert_eq!(
            result["value"]["data"]["selectedGrant"]["status"],
            "not_found"
        );
        assert_eq!(controller.sync_state_count.load(AtomicOrdering::Relaxed), 0);
    }

    #[test]
    fn listener_controller_lifecycle_and_14_ops_smoke() {
        if let Some(smoke_dir) = std::env::var_os("MORROW_BOT_SERVER_SMOKE_DIR") {
            let profile_dir = PathBuf::from(smoke_dir);
            let mut host = SmokeHost::new(&profile_dir);
            let ops: Arc<dyn HostMailOps> = Arc::new(MockMailOps::default());
            let controller = ListenerController::new();
            assert!(!controller.status().listening);

            println!("READY");
            let _ = io::stdout().flush();
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "QUIT" {
                    break;
                }
                let Ok(cmd) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let channel = cmd["channel"].as_str().unwrap_or("");
                let payload = &cmd["payload"];
                let reply = dispatch_bot_ipc(
                    &mut host,
                    channel,
                    payload,
                    &controller,
                    Arc::clone(&ops),
                )
                .unwrap_or(Value::Null);
                println!("{reply}");
                let _ = io::stdout().flush();
            }
            let stopped = controller.stop_and_join();
            assert!(!stopped.listening);
            return;
        }

        let dir = TempDir::new("controller-smoke");
        let mut host = SmokeHost::new(&dir.0);
        let ops_impl = Arc::new(MockMailOps::default());
        let ops: Arc<dyn HostMailOps> = ops_impl.clone();
        let controller = ListenerController::new();

        // Default disabled: zero listener.
        let initial = dispatch_bot_ipc(&mut host, "bot:getAccess", &Value::Null, &controller, Arc::clone(&ops))
            .unwrap();
        assert_eq!(initial["value"]["data"]["listen"]["listening"], false);
        assert!(TcpStream::connect(("127.0.0.1", PORT)).is_err());

        // Mint grant with all 11 capabilities.
        let all_caps = json!([
            "accounts.read",
            "agent.proposals.read",
            "draft.proposals.create",
            "health.read",
            "mail.archive",
            "mail.attachments.read",
            "mail.bodies.read",
            "mail.headers.read",
            "mail.read_state.write",
            "mail.send",
            "mail.trash"
        ]);
        let minted = dispatch_bot_ipc(
            &mut host,
            "bot:mintGrant",
            &json!({
                "label": "Smoke Bot",
                "platform": "mcp_agent",
                "accountIds": ["acct-1"],
                "capabilities": all_caps,
                "mailActionConsent": {
                    "accountIds": ["acct-1"],
                    "capabilities": ["mail.archive", "mail.read_state.write", "mail.trash"],
                },
            }),
            &controller,
            Arc::clone(&ops),
        )
        .unwrap();
        assert_eq!(minted["value"]["success"], true);
        let secret = minted["value"]["data"]["secret"].as_str().unwrap().to_owned();
        let installation_id = minted["value"]["data"]["access"]["installationId"]
            .as_str()
            .unwrap()
            .to_owned();

        // Enable listener -> binds 127.0.0.1:47831.
        let enabled = dispatch_bot_ipc(
            &mut host,
            "bot:setEnabled",
            &json!({ "enabled": true }),
            &controller,
            Arc::clone(&ops),
        )
        .unwrap();
        assert_eq!(enabled["value"]["data"]["listen"]["listening"], true);

        let calls: BTreeMap<&str, Value> = BTreeMap::from([
            ("bridge.describe", json!({})),
            ("accounts.list", json!({})),
            ("mail.list_cached", json!({ "accountId": "acct-1", "folder": "inbox", "limit": 5 })),
            ("mail.search_cached", json!({ "accountId": "acct-1", "query": "Smoke", "limit": 5 })),
            ("mail.get_cached", json!({ "accountId": "acct-1", "messageId": "msg-1", "maxBodyBytes": 1024 })),
            ("mail.attachment.get", json!({ "accountId": "acct-1", "messageId": "msg-1", "index": 0 })),
            ("health.get", json!({ "accountId": "acct-1" })),
            ("agent.proposals.list", json!({ "accountId": "acct-1", "limit": 5 })),
            ("draft.proposals.submit", json!({
                "accountId": "acct-1",
                "idempotencyKey": "smoke-draft-key-1",
                "to": ["rcpt@example.invalid"],
                "subject": "Draft Subj",
                "bodyText": "Draft Body",
            })),
            ("draft.proposals.list", json!({ "accountId": "acct-1", "limit": 5 })),
            ("mail.send", json!({
                "accountId": "acct-1",
                "to": ["rcpt@example.invalid"],
                "subject": "Send Subj",
                "bodyText": "Send Body",
            })),
            ("mail.archive", json!({ "accountId": "acct-1", "messageId": "msg-1" })),
            ("mail.mark_read", json!({ "accountId": "acct-1", "messageId": "msg-1", "isRead": false })),
            ("mail.trash", json!({ "accountId": "acct-1", "messageId": "msg-1" })),
        ]);
        assert_eq!(calls.len(), 14);

        for (idx, (op, params)) in calls.iter().enumerate() {
            if idx == 6 || idx == 10 {
                // Respect BudgetTracker BURST=10 per 1-second window across the 18 HTTP calls.
                std::thread::sleep(Duration::from_millis(1050));
            }
            let req_id = format!("11111111-2222-4333-8444-{:012}", idx + 1);
            let body = json!({
                "apiVersion": "1.0",
                "requestId": req_id,
                "installationId": installation_id,
                "operation": op,
                "params": params,
            });
            let (status, res) = http_post_raw(PORT, &secret, &body).unwrap();
            assert_eq!(status, 200, "op={op} res={res}");
            assert_eq!(res["ok"], true, "op={op}");

            if matches!(*op, "mail.send" | "mail.archive" | "mail.mark_read" | "mail.trash") {
                let (r_status, replay) = http_post_raw(PORT, &secret, &body).unwrap();
                assert_eq!(r_status, 200, "replay op={op} res={replay}");
                assert_eq!(replay["data"]["idempotentReplay"], true, "replay op={op}");
            }
        }
        assert_eq!(ops_impl.send_count.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(ops_impl.action_count.load(AtomicOrdering::SeqCst), 3);

        // Audit log exists and contains no bearer secret.
        let audit_text = fs::read_to_string(dir.0.join("bot-audit.log")).unwrap();
        assert!(!audit_text.contains("mmb_v1_"));
        assert!(!audit_text.contains("Bearer "));
        assert!(audit_text.contains("mail.send"));

        // Disable listener -> clean shutdown frees 127.0.0.1:47831 immediately.
        let disabled = dispatch_bot_ipc(
            &mut host,
            "bot:setEnabled",
            &json!({ "enabled": false }),
            &controller,
            Arc::clone(&ops),
        )
        .unwrap();
        assert_eq!(disabled["value"]["data"]["listen"]["listening"], false);
        assert!(TcpStream::connect(("127.0.0.1", PORT)).is_err());
    }

    #[tokio::test]
    async fn pending_claim_guard_marks_unknown_on_timeout_cancel_and_panic() {
        let dir = TempDir::new("claim-guard");
        let ops_impl = Arc::new(MockMailOps::default());
        let (started_tx, mut started_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *ops_impl.send_started.lock().unwrap() = Some(started_tx);
        *ops_impl.send_release.lock().unwrap() = Some(release_rx);

        let ops: Arc<dyn HostMailOps> = ops_impl.clone();
        let backend = LiveBackend::new(dir.0.clone(), ops);
        let make_grant = |client_id: &str| Grant {
            client_id: client_id.to_owned(),
            installation_id: "install-1".to_owned(),
            verifier: [0u8; 32],
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec!["mail.send".to_owned(), "mail.archive".to_owned()],
        };

        // 1. Future dropped on outer timeout while spawn_blocking is still inside send_mail.
        let req_timeout = "11111111-1111-4111-8111-111111111111";
        let send_call_timeout = Call {
            request_id: Some(req_timeout.to_owned()),
            operation: "mail.send".to_owned(),
            params: json!({
                "accountId": "acct-1",
                "to": ["rcpt@example.invalid"],
                "subject": "Timeout",
                "bodyText": "Body",
            }),
        };
        let grant_timeout = make_grant("client-timeout");
        let mut fut = Box::pin(backend.execute(grant_timeout.clone(), send_call_timeout));
        tokio::select! {
            biased;
            res = &mut fut => panic!("expected send_mail to block until released, ok={}", res.is_ok()),
            _ = &mut started_rx => {}
        }
        // Dropping the future simulates tokio::time::timeout cancelling execute immediately.
        drop(fut);

        let read_send_state = |req_id: &str| -> String {
            let parsed: Value = serde_json::from_str(
                &fs::read_to_string(dir.0.join("bot-send-receipts.json")).unwrap(),
            )
            .unwrap();
            parsed["receipts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["requestId"] == req_id)
                .unwrap()["state"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(read_send_state(req_timeout), "unknown");

        // Unblock send_mail; late finalize_send_success must preserve "unknown".
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&ops_impl) > 2 {
            assert!(Instant::now() < deadline, "blocking task did not finish");
            std::thread::yield_now();
        }
        assert_eq!(read_send_state(req_timeout), "unknown");

        // 2. spawn_blocking panic on mail.send marks receipt "unknown" rather than leaving "pending".
        ops_impl.panic_send.store(true, AtomicOrdering::SeqCst);
        let req_panic_send = "22222222-2222-4222-8222-222222222222";
        let Err(send_err) = backend
            .execute(
                make_grant("client-panic-send"),
                Call {
                    request_id: Some(req_panic_send.to_owned()),
                    operation: "mail.send".to_owned(),
                    params: json!({
                        "accountId": "acct-1",
                        "to": ["rcpt@example.invalid"],
                        "subject": "Panic",
                        "bodyText": "Body",
                    }),
                },
            )
            .await
        else {
            panic!("expected send panic to fail");
        };
        assert_eq!(send_err.code, "SEND_OUTCOME_UNKNOWN");
        assert_eq!(read_send_state(req_panic_send), "unknown");
        ops_impl.panic_send.store(false, AtomicOrdering::SeqCst);

        // 3. spawn_blocking panic on mail.archive marks action receipt "unknown".
        ops_impl.panic_action.store(true, AtomicOrdering::SeqCst);
        let req_panic_action = "33333333-3333-4333-8333-333333333333";
        let Err(action_err) = backend
            .execute(
                make_grant("client-panic-action"),
                Call {
                    request_id: Some(req_panic_action.to_owned()),
                    operation: "mail.archive".to_owned(),
                    params: json!({
                        "accountId": "acct-1",
                        "messageId": "msg-1",
                    }),
                },
            )
            .await
        else {
            panic!("expected archive panic to fail");
        };
        assert_eq!(action_err.code, "INTERNAL");
        let action_rows: Value = serde_json::from_str(
            &fs::read_to_string(dir.0.join("bot-mail-action-receipts.json")).unwrap(),
        )
        .unwrap();
        let action_row = action_rows["receipts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["requestId"] == req_panic_action)
            .unwrap();
        assert_eq!(action_row["state"], "unknown");

        // 4. preserve_unknown converts still-"pending" rows to "unknown" across finalize_* helpers.
        let ledger = ReceiptLedger::new();
        let send_req = SendMailReq {
            account_id: "acct-1".to_owned(),
            from_address: Some("user@example.invalid".to_owned()),
            to: vec!["rcpt@example.invalid".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Pending".to_owned(),
            body_text: "Body".to_owned(),
            in_reply_to_message_id: None,
        };
        let hash = send_payload_hash(&send_req);
        let req_fin_ok = "44444444-4444-4444-8444-444444444444";
        let audit_ok = match ledger
            .claim_or_replay_send(
                &dir.0,
                &make_grant("client-fin-ok"),
                req_fin_ok,
                &send_req,
                &hash,
                1_700_000_000_000,
            )
            .unwrap()
        {
            SendClaimOutcome::Claimed { audit_id, .. } => audit_id,
            _ => panic!("expected fresh send claim"),
        };
        let fin_ok_err = ledger
            .finalize_send_success(
                &dir.0,
                &audit_ok,
                &SendMailOutcome {
                    message_id: "<late@example.invalid>".to_owned(),
                    from_address: "user@example.invalid".to_owned(),
                    accepted_recipients: vec!["rcpt@example.invalid".to_owned()],
                    rejected_recipients: Vec::new(),
                    partial_warning: None,
                },
                true,
            )
            .unwrap_err();
        assert_eq!(fin_ok_err.code, "SEND_OUTCOME_UNKNOWN");
        assert_eq!(read_send_state(req_fin_ok), "unknown");

        let req_fin_fail = "55555555-5555-4555-8555-555555555555";
        let audit_fail = match ledger
            .claim_or_replay_send(
                &dir.0,
                &make_grant("client-fin-fail"),
                req_fin_fail,
                &send_req,
                &hash,
                1_700_000_000_000,
            )
            .unwrap()
        {
            SendClaimOutcome::Claimed { audit_id, .. } => audit_id,
            _ => panic!("expected fresh send claim"),
        };
        let fin_fail_err =
            ledger.finalize_send_failure(&dir.0, &audit_fail, "SEND_REJECTED", None, true);
        assert_eq!(fin_fail_err.code, "SEND_OUTCOME_UNKNOWN");
        assert_eq!(read_send_state(req_fin_fail), "unknown");

        let req_fin_act = "66666666-6666-4666-8666-666666666666";
        let receipt_act = match ledger
            .claim_or_replay_mail_action(
                &dir.0,
                &make_grant("client-fin-act"),
                &MailActionClaimSpec {
                    operation: "mail.archive",
                    account_id: "acct-1",
                    message_id: "msg-1",
                    req_id: req_fin_act,
                    payload_hash: "deadbeef",
                },
                ops_impl.as_ref(),
            )
            .unwrap()
        {
            MailActionClaimOutcome::Claimed { receipt_id } => receipt_id,
            _ => panic!("expected fresh action claim"),
        };
        let (act_data, _) = ledger
            .finalize_mail_action(
                &dir.0,
                &receipt_act,
                Ok(MailActionOutcome {
                    state: MailActionState::Completed,
                    action_id: Some("act-late".to_owned()),
                    generation: Some(1),
                    undo_op_id: Some("undo-late".to_owned()),
                    error_code: None,
                    warning: None,
                }),
                true,
            )
            .unwrap();
        assert_eq!(act_data["state"], "unknown");
        assert_eq!(act_data["providerConfirmed"], false);
    }

    #[tokio::test]
    async fn timeout_before_arm_aborts_send_mail_and_apply_mail_action() {
        let dir = TempDir::new("pre-arm-timeout");
        let ops_impl = Arc::new(MockMailOps::default());
        let ops: Arc<dyn HostMailOps> = ops_impl.clone();
        let backend = LiveBackend::new(dir.0.clone(), ops);
        let make_grant = |client_id: &str| Grant {
            client_id: client_id.to_owned(),
            installation_id: "install-1".to_owned(),
            verifier: [0u8; 32],
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec![
                "mail.send".to_owned(),
                "mail.archive".to_owned(),
                "mail.read_state.write".to_owned(),
                "mail.trash".to_owned(),
            ],
        };

        // 1. Timeout during mail.send validation before claim_guard.arm must abort ops.send_mail.
        let (send_tx, mut send_rx) = oneshot::channel();
        let (send_rel_tx, send_rel_rx) = mpsc::channel();
        *ops_impl.pre_arm_started.lock().unwrap() = Some(send_tx);
        *ops_impl.pre_arm_release.lock().unwrap() = Some(send_rel_rx);
        let req_send = "77777777-7777-4777-8777-777777777777";
        let mut send_fut = Box::pin(backend.execute(
            make_grant("client-pre-arm-send"),
            Call {
                request_id: Some(req_send.to_owned()),
                operation: "mail.send".to_owned(),
                params: json!({
                    "accountId": "acct-1",
                    "to": ["rcpt@example.invalid"],
                    "subject": "Pre-arm timeout",
                    "bodyText": "Body",
                    "inReplyToMessageId": "msg-1",
                }),
            },
        ));
        tokio::select! {
            biased;
            res = &mut send_fut => panic!("expected mail.send pre-arm gate to wait, ok={}", res.is_ok()),
            _ = &mut send_rx => {}
        }
        drop(send_fut);
        send_rel_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&ops_impl) > 2 {
            assert!(Instant::now() < deadline, "blocking send task did not exit");
            std::thread::yield_now();
        }
        assert_eq!(ops_impl.send_count.load(AtomicOrdering::SeqCst), 0);
        let send_rows: Value = serde_json::from_str(
            &fs::read_to_string(dir.0.join("bot-send-receipts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            send_rows["receipts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["requestId"] == req_send)
                .unwrap()["state"],
            "unknown"
        );

        // 2. Timeout during mail.archive message_exists before claim_guard.arm must abort ops.apply_mail_action.
        let (act_tx, mut act_rx) = oneshot::channel();
        let (act_rel_tx, act_rel_rx) = mpsc::channel();
        *ops_impl.pre_arm_started.lock().unwrap() = Some(act_tx);
        *ops_impl.pre_arm_release.lock().unwrap() = Some(act_rel_rx);
        let req_act = "88888888-8888-4888-8888-888888888888";
        let mut act_fut = Box::pin(backend.execute(
            make_grant("client-pre-arm-action"),
            Call {
                request_id: Some(req_act.to_owned()),
                operation: "mail.archive".to_owned(),
                params: json!({
                    "accountId": "acct-1",
                    "messageId": "msg-1",
                }),
            },
        ));
        tokio::select! {
            biased;
            res = &mut act_fut => panic!("expected mail.archive pre-arm gate to wait, ok={}", res.is_ok()),
            _ = &mut act_rx => {}
        }
        drop(act_fut);
        act_rel_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&ops_impl) > 2 {
            assert!(Instant::now() < deadline, "blocking action task did not exit");
            std::thread::yield_now();
        }
        assert_eq!(ops_impl.action_count.load(AtomicOrdering::SeqCst), 0);
        let act_rows: Value = serde_json::from_str(
            &fs::read_to_string(dir.0.join("bot-mail-action-receipts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            act_rows["receipts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["requestId"] == req_act)
                .unwrap()["state"],
            "unknown"
        );
    }

    #[test]
    fn draft_store_prunes_terminal_rows_near_cap_and_list_skips_unchanged_rewrite() {
        let dir = TempDir::new("draft-prune");
        let ops = MockMailOps::default();
        let grant = Grant {
            client_id: "client-drafts".to_owned(),
            installation_id: "install-1".to_owned(),
            verifier: [0u8; 32],
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec![
                "draft.proposals.create".to_owned(),
                "agent.proposals.read".to_owned(),
            ],
        };
        let chunk = "x".repeat(MAX_BODY_BYTES);
        let make_row = |id: &str, status: &str, expires_at: &str| {
            json!({
                "id": id,
                "accountId": "acct-1",
                "clientId": "client-drafts",
                "to": ["rcpt@example.invalid"],
                "cc": [],
                "bcc": [],
                "subject": id,
                "bodyText": chunk,
                "inReplyToMessageId": "",
                "idempotencyKey": format!("key-{id}"),
                "contentHash": "hash",
                "status": status,
                "revision": 1,
                "createdAt": "2020-01-01T00:00:00Z",
                "expiresAt": expires_at,
                "openedAt": Value::Null,
                "reviewHash": Value::Null,
            })
        };

        // Case 1: Store near DRAFT_STORE_CAP with expired terminal rows + 1 active pending row.
        let mut rows = vec![make_row("dprop-keep-pending", "pending", "2099-01-01T00:00:00Z")];
        let statuses = ["expired", "opened", "dismissed"];
        let mut idx = 0usize;
        loop {
            let candidate = make_row(
                &format!("dprop-old-{idx:03}"),
                statuses[idx % statuses.len()],
                "2020-01-02T00:00:00Z",
            );
            rows.push(candidate);
            let serialized = format!("{}\n", json!({ "version": 1, "proposals": rows }));
            if serialized.len() > manage::DRAFT_STORE_CAP - MAX_BODY_BYTES / 2 {
                if serialized.len() > manage::DRAFT_STORE_CAP {
                    rows.pop();
                }
                break;
            }
            idx += 1;
        }
        let store_path = dir.0.join("bot-draft-proposals.json");
        let initial_bytes = format!("{}\n", json!({ "version": 1, "proposals": rows }));
        assert!(initial_bytes.len() <= manage::DRAFT_STORE_CAP);
        assert!(initial_bytes.len() + MAX_BODY_BYTES > manage::DRAFT_STORE_CAP);
        manage::write_private_atomic(&store_path, &initial_bytes).unwrap();

        // list_draft_proposals with no state transitions must not rewrite disk.
        let listed_before = list_draft_proposals(&dir.0, &grant, "acct-1", 20).unwrap();
        assert_eq!(listed_before.data["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            listed_before.data["items"][0]["proposalId"],
            "dprop-keep-pending"
        );
        assert_eq!(fs::read_to_string(&store_path).unwrap(), initial_bytes);

        // Submitting a new max-body draft must prune expired terminal rows instead of failing with REQUEST_TOO_LARGE.
        let submitted = submit_draft_proposal(
            &dir.0,
            &ops,
            &grant,
            "acct-1",
            &json!({
                "accountId": "acct-1",
                "idempotencyKey": "new-near-cap-1",
                "to": ["rcpt@example.invalid"],
                "subject": "Fresh Draft",
                "bodyText": chunk,
            }),
        )
        .unwrap();
        assert_eq!(submitted.data["status"], "pending");
        let after_submit: Value =
            serde_json::from_str(&fs::read_to_string(&store_path).unwrap()).unwrap();
        let kept_ids: Vec<&str> = after_submit["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(kept_ids.len(), 2);
        assert!(kept_ids.contains(&"dprop-keep-pending"));
        let listed_after = list_draft_proposals(&dir.0, &grant, "acct-1", 20).unwrap();
        assert_eq!(listed_after.data["items"].as_array().unwrap().len(), 2);

        // Case 2: Store near DRAFT_STORE_CAP with unexpired opened/dismissed rows + 1 pending row trims oldest terminal rows.
        let mut unexpired_rows = vec![
            make_row("dprop-term-oldest", "opened", "2099-01-01T00:00:00Z"),
            make_row("dprop-keep-active", "pending", "2099-01-01T00:00:00Z"),
        ];
        let mut j = 0usize;
        loop {
            let candidate = make_row(
                &format!("dprop-term-{j:03}"),
                if j.is_multiple_of(2) { "opened" } else { "dismissed" },
                "2099-01-01T00:00:00Z",
            );
            unexpired_rows.push(candidate);
            let serialized = format!("{}\n", json!({ "version": 1, "proposals": unexpired_rows }));
            if serialized.len() > manage::DRAFT_STORE_CAP - MAX_BODY_BYTES / 2 {
                if serialized.len() > manage::DRAFT_STORE_CAP {
                    unexpired_rows.pop();
                }
                break;
            }
            j += 1;
        }
        let unexpired_bytes = format!("{}\n", json!({ "version": 1, "proposals": unexpired_rows }));
        assert!(unexpired_bytes.len() <= manage::DRAFT_STORE_CAP);
        assert!(unexpired_bytes.len() + MAX_BODY_BYTES > manage::DRAFT_STORE_CAP);
        fs::write(&store_path, &unexpired_bytes).unwrap();

        submit_draft_proposal(
            &dir.0,
            &ops,
            &grant,
            "acct-1",
            &json!({
                "accountId": "acct-1",
                "idempotencyKey": "new-near-cap-2",
                "to": ["rcpt@example.invalid"],
                "subject": "Fresh Draft 2",
                "bodyText": chunk,
            }),
        )
        .unwrap();
        let trimmed_raw = fs::read_to_string(&store_path).unwrap();
        assert!(trimmed_raw.len() <= manage::DRAFT_STORE_CAP);
        let trimmed: Value = serde_json::from_str(&trimmed_raw).unwrap();
        let trimmed_ids: Vec<&str> = trimmed["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert!(trimmed_ids.contains(&"dprop-keep-active"));
        assert!(!trimmed_ids.contains(&"dprop-term-oldest"));

        // Case 3: list_draft_proposals transitions newly expired pending rows and prunes them on disk.
        let mixed = json!({
            "version": 1,
            "proposals": [
                make_row("dprop-just-expired", "pending", "2020-01-01T00:00:00Z"),
                make_row("dprop-still-valid", "pending", "2099-01-01T00:00:00Z"),
            ]
        });
        fs::write(&store_path, format!("{mixed}\n")).unwrap();
        let listed_mixed = list_draft_proposals(&dir.0, &grant, "acct-1", 20).unwrap();
        assert_eq!(listed_mixed.data["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            listed_mixed.data["items"][0]["proposalId"],
            "dprop-still-valid"
        );
        let cleaned: Value =
            serde_json::from_str(&fs::read_to_string(&store_path).unwrap()).unwrap();
        assert_eq!(cleaned["proposals"].as_array().unwrap().len(), 1);
        assert_eq!(cleaned["proposals"][0]["id"], "dprop-still-valid");
    }

    #[tokio::test]
    async fn search_budget_guard_held_while_blocking_survives_timeout_cancel() {
        let dir = TempDir::new("search-budget-timeout");
        let ops_impl = Arc::new(MockMailOps::default());
        let (started_tx, mut started_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *ops_impl.search_started.lock().unwrap() = Some(started_tx);
        *ops_impl.search_release.lock().unwrap() = Some(release_rx);

        let ops: Arc<dyn HostMailOps> = ops_impl.clone();
        let backend = LiveBackend::new(dir.0.clone(), ops);
        let make_search_grant = |client_id: &str| Grant {
            client_id: client_id.to_owned(),
            installation_id: "install-1".to_owned(),
            verifier: [0u8; 32],
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec!["mail.headers.read".to_owned()],
        };
        let search_call = |req_id: &str| Call {
            request_id: Some(req_id.to_owned()),
            operation: "mail.search_cached".to_owned(),
            params: json!({
                "accountId": "acct-1",
                "query": "invoice",
                "limit": 10,
            }),
        };

        let mut fut1 = Box::pin(backend.execute(
            make_search_grant("client-search-1"),
            search_call("33333333-3333-4333-8333-333333333333"),
        ));
        tokio::select! {
            biased;
            res = &mut fut1 => panic!("expected search_cached to block until released, ok={}", res.is_ok()),
            _ = &mut started_rx => {}
        }
        // Dropping the future simulates an HTTP timeout/client disconnect while spawn_blocking is still running.
        drop(fut1);

        let second = backend
            .execute(
                make_search_grant("client-search-2"),
                search_call("44444444-4444-4444-8444-444444444444"),
            )
            .await;
        let Err(err) = second else {
            panic!("expected second concurrent search_cached to be RATE_LIMITED while first blocking worker runs");
        };
        assert_eq!(err.code, "RATE_LIMITED");

        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&ops_impl) > 2 {
            assert!(Instant::now() < deadline, "blocking search task did not finish");
            std::thread::yield_now();
        }

        // Once the blocking search completes, subsequent search succeeds.
        let third = backend
            .execute(
                make_search_grant("client-search-2"),
                search_call("55555555-5555-4555-8555-555555555555"),
            )
            .await;
        assert!(third.is_ok(), "search after blocking release failed: {:?}", third.err().map(|e| e.code));
    }

    #[tokio::test]
    async fn r11_mail_get_cached_trims_huge_recipients_cc_and_attachments_within_max_response() {
        struct BloatedMailOps;
        impl HostMailOps for BloatedMailOps {
            fn list_accounts(&self) -> Result<Vec<BotAccountInfo>, BotOpError> {
                Ok(vec![BotAccountInfo {
                    account_id: "acct-1".to_owned(),
                    email: "owner@example.invalid".to_owned(),
                    display_name: "Owner".to_owned(),
                    provider: "imap".to_owned(),
                    auth_kind: "password".to_owned(),
                    reauthentication: "none".to_owned(),
                }])
            }
            fn list_cached_messages(&self, _: &str, _: &str, _: usize) -> Result<CachedMessageList, BotOpError> {
                unreachable!()
            }
            fn search_cached_messages(&self, _: &str, _: &str, _: usize) -> Result<CachedMessageList, BotOpError> {
                unreachable!()
            }
            fn get_cached_message(
                &self,
                account_id: &str,
                message_id: &str,
                _max_body_bytes: usize,
                include_attachment_names: bool,
            ) -> Result<CachedMessageDetail, BotOpError> {
                let to = (0..2500)
                    .map(|i| format!("recipient-{i:04}-very-long-address@corp.example.invalid"))
                    .collect::<Vec<_>>();
                let attachments = include_attachment_names.then(|| {
                    (0..1200)
                        .map(|i| CachedAttachmentInfo {
                            index: i,
                            filename: format!("quarterly-report-bundle-{i:04}-metadata-doc.pdf"),
                            mime_type: "application/pdf".to_owned(),
                            size: 4096,
                            inline: false,
                        })
                        .collect()
                });
                Ok(CachedMessageDetail {
                    summary: CachedMessageSummary {
                        message_id: message_id.to_owned(),
                        account_id: account_id.to_owned(),
                        folder_id: "INBOX".to_owned(),
                        subject: "Huge metadata".to_owned(),
                        from: "sender@example.invalid".to_owned(),
                        date: Some("2026-12-14T00:00:00.000Z".to_owned()),
                        snippet: "Short body".to_owned(),
                        unread: true,
                        body_cached: true,
                        has_attachments: true,
                        attachment_count: 1200,
                        snoozed: false,
                        field_truncation: false,
                    },
                    to,
                    attachments,
                    body: CachedBody {
                        kind: "text".to_owned(),
                        text: "Short body".to_owned(),
                        complete: true,
                        truncated: false,
                        returned_bytes: 10,
                    },
                    warnings: Vec::new(),
                    folders: vec![],
                    cache_stats: AccountCacheStats::default(),
                })
            }
            fn get_cached_attachment_meta(&self, _: &str, _: &str, _: usize) -> Result<CachedAttachmentInfo, BotOpError> {
                unreachable!()
            }
            fn get_account_health(&self, _: &str) -> Result<AccountHealthSnapshot, BotOpError> {
                unreachable!()
            }
            fn list_agent_proposals(&self, _: &str, _: usize) -> Result<AgentProposalList, BotOpError> {
                unreachable!()
            }
            fn send_mail(&self, _: &str, _: SendMailReq) -> Result<SendMailOutcome, BotOpError> {
                unreachable!()
            }
            fn apply_mail_action(&self, _: &str, _: MailActionKind, _: &str) -> Result<MailActionOutcome, BotOpError> {
                unreachable!()
            }
        }

        let dir = TempDir::new("bloated-get-cached");
        let token = format!("mmb_v1_fixture2.{}", "y".repeat(43));
        let verifier = crate::bearer(&format!("Bearer {token}")).unwrap().1;
        let install_id = "bbbbbbbb-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let grant = Grant {
            client_id: "client-bloated".to_owned(),
            installation_id: install_id.to_owned(),
            verifier,
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec![
                "mail.headers.read".to_owned(),
                "mail.bodies.read".to_owned(),
                "mail.attachments.read".to_owned(),
            ],
        };

        struct SingleGrantBackend {
            inner: LiveBackend,
            grant: Grant,
        }
        impl Backend for SingleGrantBackend {
            fn grant(&self, key_id: &str) -> Option<Grant> {
                (key_id == "fixture2").then(|| self.grant.clone())
            }
            fn execute(
                &self,
                grant: Grant,
                call: Call,
            ) -> impl std::future::Future<Output = Result<Reply, Failure>> + Send {
                self.inner.execute(grant, call)
            }
        }

        let backend = SingleGrantBackend {
            inner: LiveBackend::new(dir.0.clone(), Arc::new(BloatedMailOps)),
            grant,
        };
        let listener = crate::bind(0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let _ = crate::serve(listener, backend, async move {
                let _ = stop_rx.await;
            })
            .await;
        });

        let req_body = json!({
            "apiVersion": "1.0",
            "requestId": "66666666-6666-4666-8666-666666666666",
            "installationId": install_id,
            "operation": "mail.get_cached",
            "params": { "accountId": "acct-1", "messageId": "msg-big", "maxBodyBytes": 1024 }
        });
        let (status, parsed) = tokio::task::spawn_blocking(move || http_post_raw(port, &token, &req_body))
            .await
            .unwrap()
            .unwrap();
        let _ = stop_tx.send(());
        let _ = server_task.await;

        assert_eq!(status, 200, "expected 200 instead of 500 INTERNAL: {parsed}");
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["meta"]["truncated"], true);
        assert!(
            parsed["meta"]["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w == "RESULT_TRUNCATED")
        );
        assert_eq!(parsed["data"]["body"]["text"], "Short body");
        assert_eq!(parsed["data"]["message"]["fieldTruncation"], true);
        assert_eq!(parsed["data"]["message"]["toTruncated"], true);
        assert_eq!(parsed["data"]["message"]["attachmentsTruncated"], true);
        assert_eq!(parsed["data"]["message"]["attachmentCount"], 1200);
        assert!(parsed["data"]["message"]["to"].as_array().unwrap().len() < 2500);
        assert!(parsed["data"]["message"]["attachments"].as_array().unwrap().len() < 1200);

        // Also cover cc and oversized single recipient/filename inside fit_reply directly.
        let mut cc_reply = Reply {
            data: json!({
                "accountId": "acct-1",
                "message": {
                    "messageId": "m-cc",
                    "fieldTruncation": false,
                    "to": ["x".repeat(MAX_RESPONSE)],
                    "cc": (0..5000).map(|i| format!("cc-{i:04}-long@example.invalid")).collect::<Vec<_>>(),
                    "attachments": [{
                        "index": 0,
                        "filename": "f".repeat(MAX_RESPONSE),
                        "mimeType": "application/octet-stream",
                        "size": 1,
                        "inline": false
                    }]
                },
                "body": { "kind": "text", "text": "Hello", "complete": true, "truncated": false, "returnedBytes": 5 }
            }),
            meta: cache_meta(&[], &AccountCacheStats::default(), &[]),
        };
        fit_reply(&mut cc_reply, Some("req-cc"), install_id);
        let bytes = serde_json::to_vec(&json!({
            "apiVersion": API_VERSION,
            "requestId": "req-cc",
            "installationId": install_id,
            "ok": true,
            "data": cc_reply.data,
            "meta": cc_reply.meta,
        }))
        .unwrap();
        assert!(bytes.len() <= MAX_RESPONSE, "len={}", bytes.len());
        assert_eq!(cc_reply.meta["truncated"], true);
        assert_eq!(cc_reply.data["message"]["fieldTruncation"], true);
        assert_eq!(cc_reply.data["message"]["ccTruncated"], true);
        assert_eq!(cc_reply.data["message"]["toTruncated"], true);
        assert_eq!(cc_reply.data["message"]["attachmentsTruncated"], true);
        assert_eq!(cc_reply.data["body"]["text"], "Hello");
    }

    #[tokio::test]
    async fn search_query_uses_unicode_scalar_count_for_256_char_limit() {
        let cjk_100 = format!(
            "{} {} {} {}",
            "測".repeat(24),
            "試".repeat(24),
            "郵".repeat(24),
            "件".repeat(25)
        );
        assert_eq!(cjk_100.chars().count(), 100);
        assert!(cjk_100.len() > 256);
        assert_eq!(
            validate_search_query(Some(&json!(cjk_100))).unwrap(),
            cjk_100
        );

        let cjk_256 = format!(
            "{} {} {} {}",
            "測".repeat(63),
            "試".repeat(63),
            "郵".repeat(63),
            "件".repeat(64)
        );
        assert_eq!(cjk_256.chars().count(), 256);
        assert!(cjk_256.len() > 256);
        assert_eq!(
            validate_search_query(Some(&json!(cjk_256))).unwrap(),
            cjk_256
        );

        let emoji_256 = format!("mail {}", "😀".repeat(251));
        assert_eq!(emoji_256.chars().count(), 256);
        assert_eq!(
            validate_search_query(Some(&json!(emoji_256))).unwrap(),
            emoji_256
        );

        let cjk_257 = format!(
            "{} {} {} {}",
            "測".repeat(63),
            "試".repeat(64),
            "郵".repeat(63),
            "件".repeat(64)
        );
        assert_eq!(cjk_257.chars().count(), 257);
        assert_eq!(
            validate_search_query(Some(&json!(cjk_257)))
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );

        let emoji_257 = format!("mail {}", "😀".repeat(252));
        assert_eq!(emoji_257.chars().count(), 257);
        assert_eq!(
            validate_search_query(Some(&json!(emoji_257)))
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );

        let dir = TempDir::new("search-cjk-parity");
        let ops: Arc<dyn HostMailOps> = Arc::new(MockMailOps::default());
        let backend = LiveBackend::new(dir.0.clone(), ops);
        let grant = Grant {
            client_id: "client-cjk".to_owned(),
            installation_id: "install-1".to_owned(),
            verifier: [0u8; 32],
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec!["mail.headers.read".to_owned()],
        };
        let ok = backend
            .execute(
                grant.clone(),
                Call {
                    request_id: Some("77777777-7777-4777-8777-777777777777".to_owned()),
                    operation: "mail.search_cached".to_owned(),
                    params: json!({ "accountId": "acct-1", "query": cjk_256, "limit": 5 }),
                },
            )
            .await;
        assert!(
            ok.is_ok(),
            "256 CJK query failed: {:?}",
            ok.err().map(|e| e.code)
        );

        let err = backend
            .execute(
                grant,
                Call {
                    request_id: Some("88888888-8888-4888-8888-888888888888".to_owned()),
                    operation: "mail.search_cached".to_owned(),
                    params: json!({ "accountId": "acct-1", "query": cjk_257, "limit": 5 }),
                },
            )
            .await
            .err()
            .expect("257 CJK query must be rejected");
        assert_eq!(err.code, "INVALID_REQUEST");
    }

    #[test]
    fn submit_draft_proposal_rejects_crlf_and_nul_in_subject() {
        let dir = TempDir::new("draft-subject-ctl");
        let ops = MockMailOps::default();
        let grant = Grant {
            client_id: "client-drafts".to_owned(),
            installation_id: "install-1".to_owned(),
            verifier: [0u8; 32],
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec!["draft.proposals.create".to_owned()],
        };
        for bad_subject in ["Hi\r\nBcc: evil@example.com", "Hi\nThere", "Hi\rThere", "Hi\0There"] {
            let params = json!({
                "accountId": "acct-1",
                "idempotencyKey": "idem-key-12345",
                "to": ["alice@example.com"],
                "subject": bad_subject,
                "bodyText": "Body",
            });
            let err = submit_draft_proposal(&dir.0, &ops, &grant, "acct-1", &params)
                .err()
                .expect("subject with control chars must be rejected");
            assert_eq!(err.code, "INVALID_REQUEST", "subject={bad_subject:?}");
        }
    }

    #[test]
    fn compact_audit_log_bounds_read_and_preserves_newest_lines_under_limit() {
        // Unit-check O(n) tail slicer edge cases.
        assert_eq!(select_audit_tail_lines(&[], 100), "");
        assert_eq!(
            select_audit_tail_lines(&["a".repeat(100)], 100),
            ""
        );
        let small: Vec<String> = (0..6).map(|i| format!("line-{i}")).collect();
        // half_start = 3 -> ["line-3", "line-4", "line-5"], each 7 bytes incl. '\n' (21 total)
        assert_eq!(select_audit_tail_lines(&small, 15), "line-4\nline-5\n");

        let dir = TempDir::new("compact-audit-bounds");
        let file = dir.0.join("bot-audit.log");
        let now = manage::now_iso();
        {
            let mut f = fs::File::create(&file).unwrap();
            writeln!(
                f,
                r#"{{"at":"{now}","clientId":"c","op":"mail.list","req":"early-prefix-marker"}}"#
            )
            .unwrap();
            // Write > 2 * MAX_AUDIT_BYTES (~9 MiB) of valid recent lines.
            let pad = "p".repeat(120);
            for i in 0..46_000usize {
                writeln!(
                    f,
                    r#"{{"at":"{now}","clientId":"c","op":"mail.list","req":"r-{i}","pad":"{pad}"}}"#
                )
                .unwrap();
            }
            writeln!(
                f,
                r#"{{"at":"{now}","clientId":"c","op":"mail.list","req":"tail-marker-latest"}}"#
            )
            .unwrap();
        }
        assert!(fs::metadata(&file).unwrap().len() > MAX_AUDIT_COMPACT_READ_BYTES);

        compact_audit_log(&file).unwrap();

        let compacted = fs::read_to_string(&file).unwrap();
        assert!(compacted.len() < manage::MAX_AUDIT_BYTES);
        assert!(compacted.contains("tail-marker-latest"));
        assert!(!compacted.contains("early-prefix-marker"));
    }

    #[test]
    fn live_backend_caches_bot_access_store_and_invalidates_on_change() {
        let dir = TempDir::new("store-cache");
        let host = SmokeHost::new(&dir.0);
        let minted = manage::mint_grant(
            &host,
            &dir.0,
            &json!({
                "label": "CacheTest",
                "platform": "mcp_agent",
                "accountIds": ["acct-1"],
                "capabilities": ["mail.headers.read"],
            }),
        )
        .unwrap();
        let client_id = minted["grant"]["clientId"].as_str().unwrap().to_owned();
        let mut store = manage::load_store(&dir.0).store.unwrap();
        store["enabled"] = json!(true);
        let key_id = store["grants"][0]["keyId"].as_str().unwrap().to_owned();
        manage::save_store(&dir.0, &store).unwrap();

        let ops: Arc<dyn HostMailOps> = Arc::new(MockMailOps::default());
        let backend = LiveBackend::new(dir.0.clone(), ops);

        assert!(backend.grant(&key_id).is_some());
        assert_eq!(backend.store_load_count.load(Ordering::Relaxed), 1);

        // Repeated grant and bytes_today reads must hit the cache without re-reading disk.
        assert_eq!(backend.bytes_today_for_client(&client_id), 0);
        assert!(backend.grant(&key_id).is_some());
        assert_eq!(backend.store_load_count.load(Ordering::Relaxed), 1);

        // Updating bot-access.json must invalidate the cache automatically.
        manage::record_grant_usage(&dir.0, &client_id, 4096);
        assert_eq!(backend.bytes_today_for_client(&client_id), 4096);
        assert_eq!(backend.store_load_count.load(Ordering::Relaxed), 2);
        assert!(backend.grant(&key_id).is_some());
        assert_eq!(backend.store_load_count.load(Ordering::Relaxed), 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let store_path = dir.0.join("bot-access.json");
            fs::set_permissions(&store_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(backend.grant(&key_id).is_none());
            assert_eq!(backend.store_load_count.load(Ordering::Relaxed), 3);

            fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(backend.grant(&key_id).is_some());
            assert_eq!(backend.store_load_count.load(Ordering::Relaxed), 4);
        }
    }
}
