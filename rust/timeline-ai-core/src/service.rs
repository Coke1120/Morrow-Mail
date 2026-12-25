use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat};
use morrow_ipc_dispatcher::{
    runtime_seam::HttpProfile,
    spoke::{AsyncEventSink, SpokeHost},
    Window,
};
use morrow_storage_core::{MailDbEngine, ReadLane, WritePriority};
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::crypto::{is_valid_uuid, new_uuid_v4, write_atomic_nofollow};
use crate::db_store::{
    accounts_by_ids_batch, delete_timeline, finish_job, get_timeline, inspect_search_tokens,
    list_timelines, load_ai_status, lookup_public_identity, messages_by_ids_batch, migrate,
    namespace, open_timeline_db_readonly, public_identity_key, query_data_version,
    reap_stale_running_jobs, resolve_public_identities_batch, save_timeline, search_messages,
    source_records, start_job, table_exists, thread_messages, verify_db_sidecars_and_path,
    with_timeline_db_read, with_timeline_db_write, AccountRow, AiEndpointConfig, CachedSchema,
    MailRow,
};
use crate::export::{export_html, export_json, export_markdown, export_pdf_bytes};
use crate::extract::{
    build_case_request, build_request, estimate_messages_tokens, estimate_str_tokens, hash_json,
    is_valid_iana_timezone, language_name, limits_json, parse_model_json, plan_chunks,
    prepare_plan, validate_candidates, validate_case_report, BudgetDetail, ChunkRow,
    IncrementalQuoteDeduper, PreparedPlan, SourceItem, TimelineError, CALLS_LIMIT, CAPTURE_BYTES,
    CHUNK_EST_INPUT_TOKENS, INPUT_BYTES, INPUT_TOKENS, JOB_MS, MESSAGES_LIMIT, OUTPUT_PER_CALL,
    OUTPUT_TOKENS, PROMPT_VERSION, REQUEST_BYTES, REQUEST_MS, SOURCE_BYTES, THREADS_LIMIT,
};
use crate::json_size;
use crate::timeline::{case_evidence, date_evidence, merge_parts, sort_events, Candidate, Event};

const MAX_MANIFESTS: usize = 8;
const MANIFEST_TTL: Duration = Duration::from_secs(300);
const MAX_TIMELINE_CONCURRENCY: usize = 4;
const MAX_TIMELINE_CACHE_ENTRIES: usize = 16;
const TIMELINE_CACHE_TTL: Duration = Duration::from_secs(600);
const MIN_OUTPUT_TOKENS_RESERVE: usize = 512;
const MAX_PENDING_EVENTS: usize = 256;
const MAX_PENDING_JOB_FINISHES: usize = 32;
const FINISH_JOB_RETRY_DELAYS_MS: [u64; 3] = [0, 50, 150];

static RUNTIME: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<ProfileTimelineState>>>>> =
    OnceLock::new();

#[derive(Debug, Clone)]
struct RecordedRow {
    id: String,
    account_id: String,
    thread_id: String,
    fingerprint: String,
    phase: Option<String>,
}

#[derive(Debug, Clone)]
struct ManifestEntry {
    options_digest: String,
    expires_at: Instant,
    consent_token: String,
    context_only: bool,
    consumed: bool,
    root_account_id: Option<String>,
    root_account_stamp: Option<String>,
    search_count: usize,
    limited_search_count: usize,
    account_stamps: Vec<(String, String, String)>, // (id, stamp, email)
    records: Vec<RecordedRow>,
    sources: Vec<SourceItem>,
    omitted: Vec<(String, String)>, // (accountId, messageId)
    coverage: Value,
    source_threads: Vec<Value>,
    case_scope: Option<Value>,
    options: Value,
    blocked: Option<BudgetDetail>,
    plan: Option<Arc<PreparedPlan>>,
    planned_sources_len: usize,
    snapshot_digest: String,
}

struct ActiveJob {
    manifest_token: String,
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

fn now_epoch_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn now_iso_utc() -> String {
    DateTime::from_timestamp_millis(now_epoch_millis())
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".into())
}

#[derive(Clone)]
struct CachedTimelineResult {
    snapshot_digest: String,
    doc: Value,
    expires_at: Instant,
    last_used_seq: u64,
}

#[derive(Default)]
struct TimelineResultCache {
    seq: u64,
    entries: HashMap<String, CachedTimelineResult>,
}

impl TimelineResultCache {
    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, v| v.expires_at > now);
    }

    fn get(&mut self, key: &str) -> Option<Value> {
        let now = Instant::now();
        self.prune_expired(now);
        let entry = self.entries.get_mut(key)?;
        self.seq = self.seq.saturating_add(1);
        entry.last_used_seq = self.seq;
        Some(entry.doc.clone())
    }

    fn insert(&mut self, key: String, snapshot_digest: String, doc: Value) {
        let now = Instant::now();
        self.prune_expired(now);
        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        self.entries.insert(
            key,
            CachedTimelineResult {
                snapshot_digest,
                doc,
                expires_at: now + TIMELINE_CACHE_TTL,
                last_used_seq: seq,
            },
        );
        while self.entries.len() > MAX_TIMELINE_CACHE_ENTRIES {
            if let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used_seq)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&evict_key);
            } else {
                break;
            }
        }
    }

    fn invalidate_digest(&mut self, digest: &str) {
        self.entries.retain(|_, v| v.snapshot_digest != digest);
    }
}

#[derive(Debug, Clone)]
struct PendingJobFinish {
    job_id: String,
    state: String,
    calls: usize,
}

struct ProfileTimelineState {
    session_nonce: String,
    migrated_db_path: Option<PathBuf>,
    manifests: HashMap<String, ManifestEntry>,
    jobs: HashMap<String, ActiveJob>,
    result_cache: TimelineResultCache,
    pending_events: Arc<Mutex<VecDeque<Value>>>,
    pending_job_finishes: VecDeque<PendingJobFinish>,
}

impl ProfileTimelineState {
    fn try_new() -> Result<Self, TimelineError> {
        Ok(Self {
            session_nonce: new_uuid_v4()
                .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?,
            migrated_db_path: None,
            manifests: HashMap::new(),
            jobs: HashMap::new(),
            result_cache: TimelineResultCache::default(),
            pending_events: Arc::new(Mutex::new(VecDeque::new())),
            pending_job_finishes: VecDeque::new(),
        })
    }
}

#[derive(Clone, Default)]
struct HostRuntimeHandles {
    engine: Option<Arc<MailDbEngine>>,
    runtime: Option<tokio::runtime::Handle>,
    http_client: Option<reqwest::Client>,
}

impl HostRuntimeHandles {
    fn from_host(host: &dyn SpokeHost) -> Self {
        let engine = host
            .storage_handle()
            .and_then(|h| MailDbEngine::from_storage_handle(&h));
        let runtime = host
            .runtime_handle()
            .and_then(|h| h.downcast_ref::<tokio::runtime::Handle>().cloned());
        let http_client = host
            .http_client_handle(HttpProfile::StandardNoRedirect)
            .and_then(|h| {
                h.downcast_ref::<reqwest::Client>(HttpProfile::StandardNoRedirect)
                    .cloned()
            });
        Self {
            engine,
            runtime,
            http_client,
        }
    }
}

fn storage_engine(host: &dyn SpokeHost) -> Option<Arc<MailDbEngine>> {
    host.storage_handle()
        .and_then(|h| MailDbEngine::from_storage_handle(&h))
}

fn is_https_url(url: &str) -> bool {
    url.trim_start()
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
}

fn build_timeline_http_client() -> Result<reqwest::Client, TimelineError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(MAX_TIMELINE_CONCURRENCY)
        .pool_idle_timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| TimelineError::new("timeline-failed", "HTTP client error."))
}

fn resolve_timeline_http_client(
    shared: Option<&reqwest::Client>,
    base_url: &str,
) -> Result<reqwest::Client, TimelineError> {
    if is_https_url(base_url) {
        if let Some(client) = shared {
            return Ok(client.clone());
        }
    }
    build_timeline_http_client()
}

fn ensure_timeline_db_migrated(
    conn: &Connection,
    profile_dir: &Path,
    st: &Arc<Mutex<ProfileTimelineState>>,
) -> Result<(), TimelineError> {
    let canon_db = verify_db_sidecars_and_path(profile_dir)?;
    let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
    let needs_migrate = !table_exists(conn, "timelines")
        || (lock.jobs.is_empty() && lock.migrated_db_path.as_ref() != Some(&canon_db));
    if needs_migrate {
        migrate(conn)?;
        lock.migrated_db_path = Some(canon_db);
    }
    Ok(())
}

fn sources_content_len(sources: &[SourceItem]) -> usize {
    sources
        .iter()
        .map(|s| s.extraction_text.as_ref().map_or(s.text.len(), String::len))
        .sum()
}

fn state_for_profile(
    profile_dir: Option<&Path>,
) -> Result<Arc<Mutex<ProfileTimelineState>>, TimelineError> {
    use std::collections::hash_map::Entry;
    let key = match profile_dir {
        Some(p) => std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()),
        None => PathBuf::from("__memory__"),
    };
    let map = RUNTIME.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    match guard.entry(key) {
        Entry::Occupied(entry) => Ok(entry.get().clone()),
        Entry::Vacant(entry) => {
            let state = Arc::new(Mutex::new(ProfileTimelineState::try_new()?));
            Ok(entry.insert(state).clone())
        }
    }
}

pub fn drain_progress_events(host: &mut dyn SpokeHost) {
    let Ok(st) = state_for_profile(host.profile_dir()) else {
        return;
    };
    let queue = {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(&lock.pending_events)
    };
    let events: VecDeque<Value> = {
        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    };
    for ev in events {
        host.emit_event("timeline:progress", ev);
    }
}

fn validate_token_str(v: Option<&Value>) -> Result<String, TimelineError> {
    let s = v
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(|c| c.is_control()))
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid timeline token."))?;
    Ok(s.to_string())
}

fn check_allowed_keys(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
    required: &[&str],
) -> Result<(), TimelineError> {
    if obj.keys().any(|k| !allowed.contains(&k.as_str()))
        || required.iter().any(|k| !obj.contains_key(*k))
    {
        return Err(TimelineError::new(
            "timeline-input",
            "Invalid timeline request.",
        ));
    }
    Ok(())
}

fn validate_selection_input(sel: &Value) -> Result<(), TimelineError> {
    let obj = sel
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Selection must be an object."))?;
    check_allowed_keys(
        obj,
        &["messages", "search", "expandThreads"],
        &["expandThreads"],
    )?;
    let Some(_) = obj["expandThreads"].as_bool() else {
        return Err(TimelineError::new(
            "timeline-input",
            "expandThreads must be boolean.",
        ));
    };
    let has_msgs = obj
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_search = obj.get("search").is_some_and(|v| !v.is_null());
    if !has_msgs && !has_search {
        return Err(TimelineError::new(
            "timeline-input",
            "Select messages or search first.",
        ));
    }
    if let Some(msgs_val) = obj.get("messages") {
        let msgs = msgs_val
            .as_array()
            .filter(|a| a.len() <= MESSAGES_LIMIT)
            .ok_or_else(|| TimelineError::new("timeline-input", "Invalid messages list."))?;
        for m in msgs {
            let m_obj = m.as_object().ok_or_else(|| {
                TimelineError::new("timeline-input", "Invalid message reference.")
            })?;
            check_allowed_keys(
                m_obj,
                &["accountId", "messageId", "phase"],
                &["accountId", "messageId"],
            )?;
            let _ = validate_token_str(m_obj.get("accountId"))?;
            let _ = validate_token_str(m_obj.get("messageId"))?;
            if let Some(p) = m_obj.get("phase") {
                if !matches!(p.as_str(), Some("main" | "background")) {
                    return Err(TimelineError::new("timeline-input", "Invalid phase value."));
                }
            }
        }
    }
    if let Some(search_val) = obj.get("search").filter(|v| !v.is_null()) {
        let s_obj = search_val
            .as_object()
            .ok_or_else(|| TimelineError::new("timeline-input", "Invalid search object."))?;
        check_allowed_keys(s_obj, &["query", "accountId"], &["query"])?;
        let q = s_obj
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty() && q.len() <= 1000)
            .ok_or_else(|| TimelineError::new("timeline-query", "Enter a valid search query."))?;
        let _ = q;
        if let Some(acct) = s_obj.get("accountId") {
            let a_str = acct
                .as_str()
                .ok_or_else(|| TimelineError::new("timeline-input", "Invalid search accountId."))?;
            if !a_str.is_empty() {
                let _ = validate_token_str(Some(acct))?;
            }
        }
    }
    Ok(())
}

fn validate_options_input(opts: &Value) -> Result<(), TimelineError> {
    let obj = opts
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Options must be an object."))?;
    check_allowed_keys(
        obj,
        &[
            "title",
            "language",
            "displayTimezone",
            "keywords",
            "contactEmails",
            "mode",
        ],
        &["title", "language", "displayTimezone"],
    )?;
    if let Some(mode) = obj.get("mode") {
        if !matches!(mode.as_str(), Some("thread" | "case")) {
            return Err(TimelineError::new(
                "timeline-input",
                "Invalid timeline mode.",
            ));
        }
    }
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| {
            !t.trim().is_empty()
                && t.chars().count() <= 500
                && !t
                    .chars()
                    .any(|c| c <= '\u{1f}' || c == '\u{7f}' || c == '\u{2028}' || c == '\u{2029}')
        })
        .ok_or_else(|| TimelineError::new("timeline-input", "Enter a valid timeline title."))?;
    let _ = title;
    let lang = obj
        .get("language")
        .and_then(Value::as_str)
        .ok_or_else(|| TimelineError::new("timeline-language", "Choose a supported language."))?;
    if language_name(lang).is_none() {
        return Err(TimelineError::new(
            "timeline-language",
            "Choose a supported language.",
        ));
    }
    let tz = obj
        .get("displayTimezone")
        .and_then(Value::as_str)
        .ok_or_else(|| TimelineError::new("timeline-timezone", "Invalid timezone."))?;
    if !is_valid_iana_timezone(tz) {
        return Err(TimelineError::new("timeline-timezone", "Invalid timezone."));
    }
    if let Some(kw) = obj.get("keywords") {
        let s = kw
            .as_str()
            .filter(|s| s.chars().count() <= 1000 && !s.chars().any(|c| c.is_control()))
            .ok_or_else(|| TimelineError::new("timeline-input", "Invalid keywords."))?;
        let _ = s;
    }
    if let Some(emails) = obj.get("contactEmails") {
        let arr = emails
            .as_array()
            .filter(|a| a.len() <= 100)
            .ok_or_else(|| TimelineError::new("timeline-input", "Invalid contact emails."))?;
        for e in arr {
            let addr = e
                .as_str()
                .filter(|s| {
                    s.len() <= 254 && !s.chars().any(char::is_whitespace) && s.contains('@')
                })
                .ok_or_else(|| TimelineError::new("timeline-input", "Invalid contact email."))?;
            let _ = addr;
        }
    }
    Ok(())
}

fn dedupe_rows(rows: Vec<MailRow>) -> Vec<MailRow> {
    let mut best: HashMap<String, MailRow> = HashMap::new();
    for row in rows {
        let is_provider = row.draft_pending == 0
            && row.gmail_id.as_deref().is_some_and(|g| {
                !g.is_empty()
                    && g.len() <= 512
                    && !g.chars().any(|c| c.is_whitespace() || c.is_control())
            });
        let key = if is_provider {
            format!(
                "{}|provider|{}",
                row.account_id,
                row.gmail_id.as_deref().unwrap_or("")
            )
        } else {
            format!("{}|local|{}", row.account_id, row.id)
        };
        let replace = match best.get(&key) {
            None => true,
            Some(old) => old.body_complete != 1 && row.body_complete == 1,
        };
        if replace {
            best.insert(key, row);
        }
    }
    let mut out: Vec<MailRow> = best.into_values().collect();
    out.sort_by(|a, b| a.date_iso.cmp(&b.date_iso).then_with(|| a.id.cmp(&b.id)));
    out
}

fn parse_mailboxes(raw_json: &str) -> Result<Vec<Value>, TimelineError> {
    let arr: Vec<Value> = serde_json::from_str(raw_json)
        .map_err(|_| TimelineError::new("timeline-metadata", "Invalid recipient JSON."))?;
    let mut out = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if let (Some(open), Some(close)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
                if open < close {
                    let name = trimmed[..open].trim().trim_matches('"');
                    let addr = trimmed[open + 1..close].trim();
                    if addr.contains('@') {
                        let mut obj = serde_json::Map::new();
                        obj.insert("address".into(), Value::String(addr.to_string()));
                        if !name.is_empty() {
                            obj.insert("name".into(), Value::String(name.to_string()));
                        }
                        out.push(Value::Object(obj));
                    }
                }
            } else if trimmed.contains('@') {
                out.push(json!({ "address": trimmed }));
            }
        } else if let Some(obj) = item.as_object() {
            if let Some(addr) = obj.get("address").and_then(Value::as_str) {
                let mut m = serde_json::Map::new();
                m.insert("address".into(), Value::String(addr.to_string()));
                if let Some(name) = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                {
                    m.insert("name".into(), Value::String(name.to_string()));
                }
                out.push(Value::Object(m));
            }
        }
    }
    Ok(out)
}

fn parse_from_header(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let (Some(open), Some(close)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if open < close {
            let name = trimmed[..open].trim().trim_matches('"').trim();
            let addr = trimmed[open + 1..close].trim();
            return (
                addr.to_string(),
                if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                },
            );
        }
    }
    (trimmed.to_string(), None)
}

fn account_stamp(account: &AccountRow) -> String {
    hash_json(&json!([account.id, account.email, account.created_at]))
}

fn assert_manifest_live_batch(
    conn: &Connection,
    schema: &CachedSchema,
    entry: &ManifestEntry,
) -> Result<(), TimelineError> {
    if Instant::now() > entry.expires_at {
        return Err(TimelineError::new(
            "timeline-manifest",
            "Timeline preparation expired. Review the selection again.",
        ));
    }
    let acct_ids: Vec<&str> = entry
        .account_stamps
        .iter()
        .map(|(id, _, _)| id.as_str())
        .collect();
    let accts = accounts_by_ids_batch(conn, schema, &acct_ids)?;
    for (acct_id, stamp, _) in &entry.account_stamps {
        let acct = accts
            .get(acct_id)
            .ok_or_else(|| TimelineError::new("timeline-source-changed", "Mailbox changed."))?;
        if &account_stamp(acct) != stamp {
            return Err(TimelineError::new(
                "timeline-source-changed",
                "Mailbox changed.",
            ));
        }
    }
    let msg_ids: Vec<&str> = entry.records.iter().map(|rec| rec.id.as_str()).collect();
    let rows = messages_by_ids_batch(conn, schema, &msg_ids)?;
    for rec in &entry.records {
        let row = rows.get(&rec.id).ok_or_else(|| {
            TimelineError::new("timeline-source-changed", "Selected message changed.")
        })?;
        if row.account_id != rec.account_id || row.fingerprint() != rec.fingerprint {
            return Err(TimelineError::new(
                "timeline-source-changed",
                "Selected message changed.",
            ));
        }
    }
    Ok(())
}

fn assert_manifest_live(conn: &Connection, entry: &ManifestEntry) -> Result<(), TimelineError> {
    let schema = CachedSchema::load(conn);
    assert_manifest_live_batch(conn, &schema, entry)
}

#[cfg(unix)]
fn db_file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn db_file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

struct LiveManifestGuard {
    profile_dir: PathBuf,
    engine: Option<Arc<MailDbEngine>>,
    canon_db: PathBuf,
    ro_conn: Option<Connection>,
    ro_schema: Option<CachedSchema>,
    last_data_version: i64,
    file_identity: Option<(u64, u64)>,
}

impl LiveManifestGuard {
    #[cfg(test)]
    fn new(profile_dir: &Path, entry: &ManifestEntry) -> Result<Self, TimelineError> {
        Self::new_with_engine(profile_dir, None, entry)
    }

    fn new_with_engine(
        profile_dir: &Path,
        engine: Option<Arc<MailDbEngine>>,
        entry: &ManifestEntry,
    ) -> Result<Self, TimelineError> {
        let canon_db = verify_db_sidecars_and_path(profile_dir)?;
        let file_identity = db_file_identity(&canon_db);
        if let Some(ref eng) = engine {
            let mut outcome: Option<Result<i64, TimelineError>> = None;
            eng.read(ReadLane::Pooled, None, |conn| {
                let schema = CachedSchema::load(conn);
                let res = query_data_version(conn).and_then(|dv| {
                    assert_manifest_live_batch(conn, &schema, entry)?;
                    Ok(dv)
                });
                outcome = Some(res);
                Ok(())
            })
            .map_err(|_| {
                TimelineError::new("timeline-failed", "Mailbox database could not be opened.")
            })?;
            let last_data_version = outcome.unwrap_or_else(|| {
                Err(TimelineError::new(
                    "timeline-failed",
                    "Mailbox database could not be opened.",
                ))
            })?;
            return Ok(Self {
                profile_dir: profile_dir.to_path_buf(),
                engine,
                canon_db,
                ro_conn: None,
                ro_schema: None,
                last_data_version,
                file_identity,
            });
        }
        let ro_conn = open_timeline_db_readonly(profile_dir)?;
        let ro_schema = CachedSchema::load(&ro_conn);
        let last_data_version = query_data_version(&ro_conn)?;
        assert_manifest_live_batch(&ro_conn, &ro_schema, entry)?;
        Ok(Self {
            profile_dir: profile_dir.to_path_buf(),
            engine: None,
            canon_db,
            ro_conn: Some(ro_conn),
            ro_schema: Some(ro_schema),
            last_data_version,
            file_identity,
        })
    }

    fn check_live(&mut self, entry: &ManifestEntry) -> Result<(), TimelineError> {
        if Instant::now() > entry.expires_at {
            return Err(TimelineError::new(
                "timeline-manifest",
                "Timeline preparation expired. Review the selection again.",
            ));
        }
        if let Some(ref eng) = self.engine {
            let mut outcome: Option<Result<(), TimelineError>> = None;
            eng.read(ReadLane::Pooled, None, |conn| {
                let schema = CachedSchema::load(conn);
                outcome = Some(assert_manifest_live_batch(conn, &schema, entry));
                Ok(())
            })
            .map_err(|_| {
                TimelineError::new("timeline-failed", "Mailbox database could not be opened.")
            })?;
            return outcome.unwrap_or_else(|| {
                Err(TimelineError::new(
                    "timeline-failed",
                    "Mailbox database could not be opened.",
                ))
            });
        }
        let cur_canon = verify_db_sidecars_and_path(&self.profile_dir)?;
        let cur_id = db_file_identity(&cur_canon);
        if cur_canon != self.canon_db || cur_id != self.file_identity || self.ro_conn.is_none() {
            let ro_conn = open_timeline_db_readonly(&self.profile_dir)?;
            let ro_schema = CachedSchema::load(&ro_conn);
            let dv = query_data_version(&ro_conn)?;
            assert_manifest_live_batch(&ro_conn, &ro_schema, entry)?;
            self.ro_conn = Some(ro_conn);
            self.ro_schema = Some(ro_schema);
            self.canon_db = cur_canon;
            self.file_identity = cur_id;
            self.last_data_version = dv;
            return Ok(());
        }
        let ro_conn = self.ro_conn.as_ref().expect("checked above");
        let ro_schema = self.ro_schema.as_ref().expect("checked above");
        let cur_dv = query_data_version(ro_conn)?;
        if cur_dv != self.last_data_version {
            assert_manifest_live_batch(ro_conn, ro_schema, entry)?;
            self.last_data_version = cur_dv;
        }
        Ok(())
    }
}

fn get_live_manifest<'a>(
    conn: &Connection,
    manifests: &'a HashMap<String, ManifestEntry>,
    token: &str,
) -> Result<&'a ManifestEntry, TimelineError> {
    let entry = manifests
        .get(token)
        .ok_or_else(|| TimelineError::new("timeline-manifest", "Prepare the timeline again."))?;
    assert_manifest_live(conn, entry)?;
    Ok(entry)
}

pub fn handle_prepare(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid timeline request."))?;
    check_allowed_keys(
        obj,
        &["selection", "options", "manifestToken", "contextOnly"],
        &["selection", "options"],
    )?;
    validate_selection_input(&obj["selection"])?;
    validate_options_input(&obj["options"])?;

    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?
        .to_path_buf();
    let engine = storage_engine(host);
    let st = state_for_profile(Some(&profile_dir))?;
    let secret_reader = |acct: &str| host.read_secret(acct);
    let session_nonce = {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        lock.session_nonce.clone()
    };
    let ai_status = load_ai_status(Some(&profile_dir), &secret_reader, &session_nonce)?;
    let obj_owned = obj.clone();
    let profile_dir_for_db = profile_dir.clone();
    with_timeline_db_write(
        engine.as_deref(),
        &profile_dir,
        WritePriority::Foreground,
        move |conn| {
            let obj = &obj_owned;
            let profile_dir = &profile_dir_for_db;
            ensure_timeline_db_migrated(conn, profile_dir, &st)?;
            let schema = CachedSchema::load(conn);

    let prev_tok = obj
        .get("manifestToken")
        .map(|tok_val| validate_token_str(Some(tok_val)))
        .transpose()?;
    let prev_entry = if let Some(tok) = prev_tok.as_deref() {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        Some(get_live_manifest(conn, &lock.manifests, tok)?.clone())
    } else {
        None
    };

    if let Some(prev) = &prev_entry {
        if prev.consent_token != ai_status.token {
            return Err(TimelineError::new(
                "ai-consent-required",
                "AI settings or consent changed. Prepare the selection again.",
            ));
        }
    }

    let context_only = obj.get("contextOnly").and_then(Value::as_bool) == Some(true);
    if obj.contains_key("contextOnly")
        && (!context_only
            || prev_entry.is_some()
            || obj["options"].get("mode").and_then(Value::as_str) == Some("case")
            || obj["selection"].get("search").is_some_and(|v| !v.is_null())
            || obj["selection"]["expandThreads"].as_bool() == Some(true)
            || obj["selection"]
                .get("messages")
                .and_then(Value::as_array)
                .is_none_or(|a| a.len() != 1))
    {
        return Err(TimelineError::new(
            "timeline-input",
            "Invalid Case search context.",
        ));
    }

    let mode = if context_only {
        "context"
    } else {
        obj["options"]
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("thread")
    };
    if mode == "case" {
        let Some(prev) = &prev_entry else {
            return Err(TimelineError::new(
                "timeline-input",
                "Open a Case search context first.",
            ));
        };
        let Some(root_acct) = &prev.root_account_id else {
            return Err(TimelineError::new(
                "timeline-input",
                "Case mode requires one mailbox.",
            ));
        };
        let sel = &obj["selection"];
        if sel.get("search").is_some_and(|v| !v.is_null())
            || sel["expandThreads"].as_bool() == Some(true)
        {
            return Err(TimelineError::new(
                "timeline-input",
                "Case mode freezes explicit selection.",
            ));
        }
        let msgs = sel["messages"].as_array().ok_or_else(|| {
            TimelineError::new("timeline-input", "Select messages for Case mode.")
        })?;
        let mut seen_ids = HashSet::new();
        for m in msgs {
            if m["accountId"].as_str() != Some(root_acct.as_str())
                || m.get("phase").and_then(Value::as_str).is_none()
            {
                return Err(TimelineError::new(
                    "timeline-input",
                    "Case selection must belong to the active mailbox with phases.",
                ));
            }
            let mid = m["messageId"].as_str().unwrap_or("");
            if !seen_ids.insert(mid) {
                return Err(TimelineError::new(
                    "timeline-input",
                    "Duplicate message selection.",
                ));
            }
        }
    }

    // Freeze sources from DB
    let sel = &obj["selection"];
    let mut seeds: Vec<(MailRow, bool)> = Vec::new();
    if let Some(ref_msgs) = sel.get("messages").and_then(Value::as_array) {
        let seed_ids: Vec<&str> = ref_msgs
            .iter()
            .filter_map(|r| r["messageId"].as_str())
            .collect();
        let seed_map = messages_by_ids_batch(conn, &schema, &seed_ids)?;
        for r in ref_msgs {
            let mid = r["messageId"].as_str().unwrap_or("");
            let acct = r["accountId"].as_str().unwrap_or("");
            let row = seed_map.get(mid).ok_or_else(|| {
                TimelineError::new("timeline-source-changed", "Selected message not found.")
            })?;
            if row.account_id != acct {
                return Err(TimelineError::new(
                    "timeline-source-changed",
                    "Message account mismatch.",
                ));
            }
            seeds.push((row.clone(), false));
        }
    }

    let mut matched = 0usize;
    let expand = sel["expandThreads"].as_bool().unwrap_or(false);
    if let Some(search_val) = sel.get("search").filter(|v| !v.is_null()) {
        let q = search_val["query"].as_str().unwrap_or("");
        let acct = search_val.get("accountId").and_then(Value::as_str);
        let toks = inspect_search_tokens(q)?;
        let found = search_messages(conn, acct, &toks)?;
        if found.len() > MESSAGES_LIMIT {
            return Err(TimelineError::new(
                "timeline-selection-limit",
                "Too many search results matched.",
            ));
        }
        matched = found.len();
        seeds.extend(found.into_iter().map(|r| (r, true)));
    }
    if seeds.is_empty() {
        return Err(TimelineError::new(
            "timeline-empty",
            "No matching messages were found.",
        ));
    }

    let mut thread_keys = HashSet::new();
    let mut collected: HashMap<String, MailRow> = HashMap::new();
    let mut search_hydrate_ids: Vec<String> = Vec::new();
    for (seed, from_search) in seeds {
        let tid = if seed.thread_id.is_empty() {
            seed.id.clone()
        } else {
            seed.thread_id.clone()
        };
        let key = format!("{}\0{tid}", seed.account_id);
        if !thread_keys.insert(key) && expand {
            continue;
        }
        if thread_keys.len() > THREADS_LIMIT {
            return Err(TimelineError::new(
                "timeline-selection-limit",
                "Too many threads selected.",
            ));
        }
        let thread_rows = if expand && !seed.thread_id.is_empty() {
            thread_messages(conn, &seed.account_id, &seed.thread_id)?
        } else {
            if from_search {
                search_hydrate_ids.push(seed.id.clone());
            }
            vec![seed]
        };
        for r in thread_rows {
            collected.insert(r.id.clone(), r);
        }
        if collected.len() > MESSAGES_LIMIT {
            return Err(TimelineError::new(
                "timeline-selection-limit",
                "Too many messages selected.",
            ));
        }
    }
    if !search_hydrate_ids.is_empty() {
        let hydrate_refs: Vec<&str> = search_hydrate_ids.iter().map(String::as_str).collect();
        let hydrated = messages_by_ids_batch(conn, &schema, &hydrate_refs)?;
        for (id, full) in hydrated {
            if collected.contains_key(&id) {
                collected.insert(id, full);
            }
        }
    }

    let rows = dedupe_rows(collected.into_values().collect());
    let row_id_refs: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    let fresh_rows = messages_by_ids_batch(conn, &schema, &row_id_refs)?;
    let mut ordered_rows: Vec<&MailRow> = Vec::with_capacity(rows.len());
    let mut acct_id_refs: Vec<&str> = Vec::new();
    let mut seen_accts: HashSet<&str> = HashSet::new();
    for selected in &rows {
        let row = fresh_rows.get(&selected.id).ok_or_else(|| {
            TimelineError::new("timeline-source-changed", "Message changed during capture.")
        })?;
        ordered_rows.push(row);
        if seen_accts.insert(row.account_id.as_str()) {
            acct_id_refs.push(row.account_id.as_str());
        }
    }
    let account_map = accounts_by_ids_batch(conn, &schema, &acct_id_refs)?;
    let mut account_order: Vec<String> = Vec::with_capacity(acct_id_refs.len());
    for acct_id in acct_id_refs {
        let acct = account_map
            .get(acct_id)
            .ok_or_else(|| TimelineError::new("timeline-source-changed", "Account changed."))?;
        account_order.push(acct.id.clone());
    }

    let mut source_thread_counts: HashMap<String, usize> = HashMap::new();
    let mut source_thread_order: Vec<String> = Vec::new();
    let mut records = Vec::with_capacity(ordered_rows.len());
    let mut sources = Vec::new();
    let mut omitted = Vec::new();
    let mut missing_bodies = 0usize;
    let mut invalid_metadata = 0usize;
    let mut raw_body_bytes = 0usize;
    let mut effective_bytes = 0usize;

    let phase_map: HashMap<String, String> = sel
        .get("messages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    Some((
                        m.get("messageId")?.as_str()?.to_string(),
                        m.get("phase")
                            .and_then(Value::as_str)
                            .unwrap_or("main")
                            .to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    struct ParsedCaptureMeta {
        text: String,
        to_list: Vec<Value>,
        cc_list: Vec<Value>,
        from_val: Value,
        msg_kind: &'static str,
        msg_ident: String,
        ev_date_str: Option<String>,
        date_source_str: String,
        attachments: Vec<String>,
    }
    struct PreviewMeta {
        subject: String,
        from: Value,
        occurred_at: Option<String>,
        body_bytes: usize,
    }

    let mut parsed_rows: Vec<(&MailRow, &str, Option<ParsedCaptureMeta>)> =
        Vec::with_capacity(ordered_rows.len());
    let mut ident_reqs: Vec<(&AccountRow, &'static str, String)> =
        Vec::with_capacity(ordered_rows.len() * 2);

    for row in &ordered_rows {
        let acct = &account_map[&row.account_id];
        let raw_tid = if row.thread_id.is_empty() {
            row.id.as_str()
        } else {
            row.thread_id.as_str()
        };
        ident_reqs.push((acct, "thread", raw_tid.to_string()));
        if context_only {
            parsed_rows.push((row, raw_tid, None));
            continue;
        }
        let text = row.plain_text();
        let complete = row.body_complete == 1
            && !text.trim().is_empty()
            && row.body_warning.as_deref().unwrap_or("").is_empty();
        if !complete {
            missing_bodies += 1;
            omitted.push((row.account_id.clone(), row.id.clone()));
            parsed_rows.push((row, raw_tid, None));
            continue;
        }
        let Ok(to_list) = parse_mailboxes(&row.to_json) else {
            invalid_metadata += 1;
            parsed_rows.push((row, raw_tid, None));
            continue;
        };
        let Ok(cc_list) = parse_mailboxes(&row.cc_json) else {
            invalid_metadata += 1;
            parsed_rows.push((row, raw_tid, None));
            continue;
        };
        if row.subject.chars().count() > 500 {
            invalid_metadata += 1;
            parsed_rows.push((row, raw_tid, None));
            continue;
        }
        if text.len() > CAPTURE_BYTES * 4 {
            return Err(TimelineError::budget(
                "capture-bytes",
                text.len(),
                CAPTURE_BYTES,
            ));
        }

        let (from_addr_fallback, parsed_name) = parse_from_header(&row.from_addr);
        let addr = if !row.from_address.trim().is_empty() {
            row.from_address.trim().to_string()
        } else {
            from_addr_fallback
        };
        let display_name = row.from_display_name.clone().or(parsed_name);
        let from_val = if addr.contains('@') {
            let mut m = serde_json::Map::new();
            m.insert("address".into(), Value::String(addr));
            if let Some(n) = display_name.filter(|s| !s.is_empty()) {
                m.insert("name".into(), Value::String(n));
            }
            Value::Object(m)
        } else {
            Value::Null
        };

        let is_provider = row.draft_pending == 0
            && row.gmail_id.as_deref().is_some_and(|g| {
                !g.is_empty()
                    && g.len() <= 512
                    && !g.chars().any(|c| c.is_whitespace() || c.is_control())
            });
        let msg_kind = if is_provider {
            "provider-message"
        } else {
            "local-message"
        };
        let msg_ident = if is_provider {
            row.gmail_id.as_deref().unwrap_or("").to_string()
        } else {
            row.id.clone()
        };
        ident_reqs.push((acct, msg_kind, msg_ident.clone()));

        let ev_date = date_evidence(Some(row.date_iso.as_str()), row.date_source.as_deref());
        let date_source_str = match ev_date.date_source {
            crate::timeline::SourceDate::Header => "header",
            crate::timeline::SourceDate::Received => "received",
            crate::timeline::SourceDate::CachedUnknown => "cached_unknown",
            crate::timeline::SourceDate::Unknown => "unknown",
        }
        .to_string();
        let attachments: Vec<String> = serde_json::from_str::<Vec<Value>>(&row.attachments_json)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| {
                a.get("filename")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .filter(|s| !s.is_empty())
            .collect();

        parsed_rows.push((
            row,
            raw_tid,
            Some(ParsedCaptureMeta {
                text,
                to_list,
                cc_list,
                from_val,
                msg_kind,
                msg_ident,
                ev_date_str: ev_date.date,
                date_source_str,
                attachments,
            }),
        ));
    }

    let ident_refs: Vec<(&AccountRow, &str, &str)> = ident_reqs
        .iter()
        .map(|(a, k, id)| (*a, *k, id.as_str()))
        .collect();
    let resolved_idents = resolve_public_identities_batch(conn, &ident_refs)?;

    let mut deduper = IncrementalQuoteDeduper::default();
    let mut capture_blocked: Option<BudgetDetail> = None;
    let mut preview_msgs: Vec<PreviewMeta> = Vec::new();

    for (row, raw_tid, maybe_meta) in parsed_rows {
        let acct = &account_map[&row.account_id];
        let thread_key = public_identity_key(acct, "thread", raw_tid);
        let thread_pub_id = resolved_idents
            .get(&thread_key)
            .cloned()
            .ok_or_else(|| TimelineError::new("timeline-failed", "Identity query failed."))?;
        if !source_thread_counts.contains_key(&thread_pub_id) {
            source_thread_order.push(thread_pub_id.clone());
        }
        *source_thread_counts
            .entry(thread_pub_id.clone())
            .or_insert(0) += 1;

        let phase = if mode == "case" {
            Some(
                phase_map
                    .get(&row.id)
                    .cloned()
                    .unwrap_or_else(|| "main".into()),
            )
        } else {
            None
        };
        records.push(RecordedRow {
            id: row.id.clone(),
            account_id: row.account_id.clone(),
            thread_id: raw_tid.to_string(),
            fingerprint: row.fingerprint(),
            phase: phase.clone(),
        });

        let Some(meta) = maybe_meta else {
            continue;
        };

        raw_body_bytes = raw_body_bytes.saturating_add(meta.text.len());
        preview_msgs.push(PreviewMeta {
            subject: row.subject.clone(),
            from: meta.from_val.clone(),
            occurred_at: meta.ev_date_str.clone(),
            body_bytes: meta.text.len(),
        });
        if capture_blocked.is_some() {
            continue;
        }

        let msg_key = public_identity_key(acct, meta.msg_kind, &meta.msg_ident);
        let msg_pub_id = resolved_idents
            .get(&msg_key)
            .cloned()
            .ok_or_else(|| TimelineError::new("timeline-failed", "Identity query failed."))?;
        let (extraction_text, repeated_quote_blocks) =
            deduper.dedup_text(&thread_pub_id, meta.ev_date_str.as_deref(), &meta.text);
        let kept_len = extraction_text
            .as_ref()
            .map_or(meta.text.len(), String::len);
        effective_bytes = effective_bytes.saturating_add(kept_len);

        sources.push(SourceItem {
            event_id: new_uuid_v4()
                .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?,
            source_thread_id: thread_pub_id,
            source_message_id: msg_pub_id,
            occurred_at: meta.ev_date_str,
            date_source: meta.date_source_str,
            from: meta.from_val,
            to: meta.to_list,
            cc: meta.cc_list,
            via_alias: None,
            attachments: meta.attachments,
            phase,
            subject: row.subject.clone(),
            text: meta.text,
            extraction_text,
            repeated_quote_blocks,
        });

        if effective_bytes > CAPTURE_BYTES {
            capture_blocked = Some(BudgetDetail {
                kind: "capture-bytes",
                actual: effective_bytes,
                limit: CAPTURE_BYTES,
            });
        }
    }

    let included_count = preview_msgs.len();
    let coverage = json!({
        "selected_message_count": rows.len(),
        "included_message_count": included_count,
        "omitted_message_count": rows.len().saturating_sub(included_count),
        "selection_truncated": false,
    });
    let source_threads: Vec<Value> = source_thread_order
        .into_iter()
        .map(|tid| {
            json!({
                "thread_id": tid,
                "selected_message_count": source_thread_counts[&tid],
            })
        })
        .collect();

    let case_scope = if mode == "case" {
        let prev = prev_entry.as_ref().expect("checked");
        Some(json!({
            "local_only": true,
            "account_count": 1,
            "search_count": prev.search_count,
            "limited_search_count": prev.limited_search_count,
            "mailbox_complete": false,
            "search_is_exhaustive": false,
        }))
    } else {
        None
    };

    let options_val = obj["options"].clone();
    let language = options_val["language"].as_str().unwrap_or("en");
    let focus = json!({
        "keywords": options_val.get("keywords").and_then(Value::as_str).unwrap_or(""),
        "contact_emails": options_val.get("contactEmails").cloned().unwrap_or_else(|| json!([])),
    });

    let mut plan: Option<Arc<PreparedPlan>> = None;
    let mut blocked: Option<BudgetDetail> = capture_blocked;
    if blocked.is_none() && effective_bytes > SOURCE_BYTES {
        blocked = Some(BudgetDetail {
            kind: "source-bytes",
            actual: effective_bytes,
            limit: SOURCE_BYTES,
        });
    } else if blocked.is_none() && !context_only && !sources.is_empty() {
        let has_omitted_repeats = sources.iter().any(|s| s.repeated_quote_blocks > 0);
        let dedup_res = prepare_plan(&sources, language, Some(&focus), mode == "case");
        if raw_body_bytes <= SOURCE_BYTES && has_omitted_repeats {
            let raw_sources: Vec<SourceItem> = sources
                .iter()
                .map(|s| {
                    let mut raw = s.clone();
                    raw.extraction_text = None;
                    raw.repeated_quote_blocks = 0;
                    raw
                })
                .collect();
            let raw_res = prepare_plan(&raw_sources, language, Some(&focus), mode == "case");
            match (dedup_res, raw_res) {
                (Ok(dp), Ok(rp)) => {
                    let use_dedup = dp.chunks.len() < rp.chunks.len()
                        || (dp.chunks.len() == rp.chunks.len()
                            && dp.estimated_input_bytes.saturating_add(64)
                                <= rp.estimated_input_bytes);
                    if use_dedup {
                        plan = Some(Arc::new(dp));
                    } else {
                        sources = raw_sources;
                        plan = Some(Arc::new(rp));
                    }
                }
                (Ok(dp), Err(_)) => plan = Some(Arc::new(dp)),
                (Err(e), Ok(rp)) if e.budget.is_some() => {
                    sources = raw_sources;
                    plan = Some(Arc::new(rp));
                }
                (Err(e), _) if e.budget.is_some() => blocked = e.budget,
                (Err(e), _) => return Err(e),
            }
        } else {
            match dedup_res {
                Ok(p) => plan = Some(Arc::new(p)),
                Err(e) if e.budget.is_some() => blocked = e.budget,
                Err(e) => return Err(e),
            }
        }
    }

    let planned_sources_len = sources_content_len(&sources);

    let account_stamps: Vec<(String, String, String)> = account_order
        .iter()
        .map(|id| {
            let acct = &account_map[id];
            (acct.id.clone(), account_stamp(acct), acct.email.clone())
        })
        .collect();
    let acct_emails: Vec<String> = account_stamps.iter().map(|(_, _, e)| e.clone()).collect();
    let rec_json: Vec<Value> = records
        .iter()
        .map(|r| json!([r.id, r.account_id, r.thread_id, r.fingerprint, r.phase]))
        .collect();
    let acct_json: Vec<Value> = account_stamps
        .iter()
        .map(|(id, st, email)| json!({ "id": id, "stamp": st, "email": email }))
        .collect();
    let snapshot_digest = hash_json(&json!([acct_json, rec_json, coverage]));
    let options_digest = hash_json(&json!([
        snapshot_digest,
        case_scope,
        options_val,
        ai_status.token
    ]));

    let root_account_id = prev_entry
        .as_ref()
        .and_then(|p| p.root_account_id.clone())
        .or_else(|| {
            if account_stamps.len() == 1 {
                Some(account_stamps[0].0.clone())
            } else {
                None
            }
        });
    let root_account_stamp = prev_entry
        .as_ref()
        .and_then(|p| p.root_account_stamp.clone())
        .or_else(|| {
            root_account_id
                .as_ref()
                .and_then(|id| account_stamps.iter().find(|(aid, _, _)| aid == id))
                .map(|(_, st, _)| st.clone())
        });

    let manifest_token = new_uuid_v4()
        .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?;
    let expires_instant = Instant::now() + MANIFEST_TTL;
    let expires_epoch = now_epoch_millis() + 300_000;

    let entry = ManifestEntry {
        options_digest: options_digest.clone(),
        expires_at: expires_instant,
        consent_token: ai_status.token.clone(),
        context_only,
        consumed: false,
        root_account_id,
        root_account_stamp,
        search_count: prev_entry.as_ref().map_or(0, |p| p.search_count),
        limited_search_count: prev_entry.as_ref().map_or(0, |p| p.limited_search_count),
        account_stamps,
        records,
        sources: sources.clone(),
        omitted: omitted.clone(),
        coverage: coverage.clone(),
        source_threads,
        case_scope: case_scope.clone(),
        options: options_val,
        blocked: blocked.clone(),
        plan: plan.clone(),
        planned_sources_len,
        snapshot_digest,
    };

    {
        let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
        let now_inst = Instant::now();
        lock.manifests.retain(|_, v| v.expires_at > now_inst);
        let replacing_live = prev_tok
            .as_deref()
            .is_some_and(|old_tok| lock.manifests.contains_key(old_tok));
        let mut post_replace_len = if replacing_live {
            lock.manifests.len().saturating_sub(1)
        } else {
            lock.manifests.len()
        };
        if post_replace_len >= MAX_MANIFESTS {
            let active_tokens: HashSet<String> = lock
                .jobs
                .values()
                .map(|job| job.manifest_token.clone())
                .collect();
            let mut evictable: Vec<(Instant, String)> = lock
                .manifests
                .iter()
                .filter(|(tok, m)| {
                    prev_tok.as_deref() != Some(tok.as_str())
                        && m.consumed
                        && !active_tokens.contains(tok.as_str())
                })
                .map(|(tok, m)| (m.expires_at, tok.clone()))
                .collect();
            evictable.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let need_evict = post_replace_len
                .saturating_add(1)
                .saturating_sub(MAX_MANIFESTS);
            if evictable.len() < need_evict {
                return Err(TimelineError::new(
                    "timeline-busy",
                    "Too many prepared timelines open.",
                ));
            }
            for (_, evict_tok) in evictable.into_iter().take(need_evict) {
                if lock.manifests.remove(&evict_tok).is_some() {
                    post_replace_len = post_replace_len.saturating_sub(1);
                }
            }
        }
        if post_replace_len >= MAX_MANIFESTS {
            return Err(TimelineError::new(
                "timeline-busy",
                "Too many prepared timelines open.",
            ));
        }
        if let Some(old_tok) = prev_tok.as_deref() {
            lock.manifests.remove(old_tok);
        }
        lock.manifests.insert(manifest_token.clone(), entry);
    }

    let messages_out: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut p = r.message_preview();
            p["phase"] = Value::String(
                phase_map
                    .get(&r.id)
                    .cloned()
                    .unwrap_or_else(|| "main".into()),
            );
            p
        })
        .collect();

    let search_meta = sel.get("search").filter(|v| !v.is_null()).map(|_| {
        json!({
            "matched": matched,
            "expanded": expand,
            "localOnly": true,
            "ordinaryDisplayCap": 100,
        })
    });

    let processing = plan.as_ref().map(|p| p.processing.clone()).unwrap_or_else(|| {
        let omitted_repeat_bytes: usize = sources
            .iter()
            .map(|s| {
                s.text
                    .len()
                    .saturating_sub(s.extraction_text.as_ref().map_or(s.text.len(), String::len))
            })
            .sum();
        json!({
            "planned": false,
            "sourceBytes": raw_body_bytes,
            "omittedRepeatBytes": omitted_repeat_bytes,
            "omittedRepeatBlocks": sources.iter().map(|s| s.repeated_quote_blocks).sum::<usize>(),
            "messages": preview_msgs.iter().map(|m| json!({
                "subject": m.subject,
                "from": m.from,
                "occurredAt": m.occurred_at,
                "bodyBytes": m.body_bytes,
            })).collect::<Vec<_>>(),
        })
    });

    let mut reply = json!({
        "manifestToken": manifest_token,
        "optionsDigest": options_digest,
        "expiresAt": expires_epoch,
        "accounts": acct_emails,
        "threads": thread_keys.len(),
        "coverage": coverage,
        "missingBodies": missing_bodies,
        "invalidMetadata": invalid_metadata,
        "search": search_meta,
        "messages": messages_out,
        "caseScope": case_scope,
        "chunks": plan.as_ref().map_or(0, |p| p.chunks.len()),
        "estimatedInputBytes": plan.as_ref().map_or(0, |p| p.estimated_input_bytes),
        "processing": processing,
        "limits": limits_json(),
        "destination": ai_status.destination,
        "provider": ai_status.label,
        "model": ai_status.model,
        "allowed": ai_status.ready,
        "locality": ai_status.locality,
        "providerTerms": ai_status.provider_terms,
    });
    if let Some(b) = blocked {
        reply["budget"] = json!({ "kind": b.kind, "actual": b.actual, "limit": b.limit });
    }
    Ok(reply)
        },
    )
}

pub fn handle_check(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(obj, &["manifestToken"], &["manifestToken"])?;
    let tok = validate_token_str(obj.get("manifestToken"))?;
    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let engine = storage_engine(host);
    let cancel = host.request_cancel_token();
    let st = state_for_profile(Some(profile_dir))?;
    with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, |conn| {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        let _ = get_live_manifest(conn, &lock.manifests, &tok)?;
        Ok(json!({ "valid": true }))
    })
}

pub fn handle_search(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(
        obj,
        &["manifestToken", "query"],
        &["manifestToken", "query"],
    )?;
    let tok = validate_token_str(obj.get("manifestToken"))?;
    let q = obj["query"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 1000)
        .ok_or_else(|| TimelineError::new("timeline-query", "Enter a valid search query."))?;
    let toks = inspect_search_tokens(q)?;

    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let engine = storage_engine(host);
    let cancel = host.request_cancel_token();
    let st = state_for_profile(Some(profile_dir))?;
    let found = with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, |conn| {
        let root_account_id = {
            let lock = st.lock().unwrap_or_else(|e| e.into_inner());
            let entry = get_live_manifest(conn, &lock.manifests, &tok)?;
            entry.root_account_id.clone().ok_or_else(|| {
                TimelineError::new("timeline-query", "Case search requires one mailbox.")
            })?
        };
        search_messages(conn, Some(&root_account_id), &toks)
    })?;
    let limited = found.len() > 100;
    let query_capped = found.len() > MESSAGES_LIMIT;
    let matched = found.len();
    let deduped = dedupe_rows(found);
    {
        let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = lock.manifests.get_mut(&tok) {
            entry.search_count += 1;
            if limited {
                entry.limited_search_count += 1;
            }
        }
    }
    let messages: Vec<Value> = deduped
        .into_iter()
        .take(100)
        .map(|r| r.message_preview())
        .collect();
    Ok(json!({
        "messages": messages,
        "matched": matched,
        "limited": limited,
        "queryCapped": query_capped,
        "localOnly": true,
        "exhaustive": false,
    }))
}

pub fn handle_source(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(
        obj,
        &["id", "sourceMessageId", "manifestToken", "messageId"],
        &[],
    )?;
    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let engine = storage_engine(host);
    let cancel = host.request_cancel_token();
    let st = state_for_profile(Some(profile_dir))?;

    let row = with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, |conn| {
        let schema = CachedSchema::load(conn);
        if let Some(tok_val) = obj.get("manifestToken") {
            if obj.contains_key("id") || obj.contains_key("sourceMessageId") {
                return Err(TimelineError::new(
                    "timeline-input",
                    "Conflicting source parameters.",
                ));
            }
            let tok = validate_token_str(Some(tok_val))?;
            let mid = validate_token_str(obj.get("messageId"))?;
            let (root_acct, allowed_accounts, recorded_msgs) = {
                let lock = st.lock().unwrap_or_else(|e| e.into_inner());
                let entry = get_live_manifest(conn, &lock.manifests, &tok)?;
                (
                    entry.root_account_id.clone(),
                    entry
                        .account_stamps
                        .iter()
                        .map(|(acct_id, _, _)| acct_id.clone())
                        .collect::<HashSet<String>>(),
                    entry
                        .records
                        .iter()
                        .map(|r| (r.id.clone(), r.account_id.clone()))
                        .collect::<HashSet<(String, String)>>(),
                )
            };
            let row = messages_by_ids_batch(conn, &schema, &[mid.as_str()])?
                .remove(&mid)
                .ok_or_else(|| {
                    TimelineError::new("timeline-source-changed", "Source message unavailable.")
                })?;
            let authorized = match root_acct.as_deref() {
                Some(root) if allowed_accounts.len() <= 1 => row.account_id == root,
                _ => {
                    allowed_accounts.contains(&row.account_id)
                        && recorded_msgs.contains(&(row.id.clone(), row.account_id.clone()))
                }
            };
            if !authorized {
                return Err(TimelineError::new(
                    "timeline-source-changed",
                    "Message does not belong to context account.",
                ));
            }
            Ok(row)
        } else {
            if obj.contains_key("messageId") {
                return Err(TimelineError::new(
                    "timeline-input",
                    "Unexpected messageId.",
                ));
            }
            let id = validate_token_str(obj.get("id"))?;
            let src_id = validate_token_str(obj.get("sourceMessageId"))?;
            let (doc, _) = get_timeline(conn, &id)?;
            let cited = doc["events"].as_array().is_some_and(|evs| {
                evs.iter()
                    .any(|e| e["source_message_id"].as_str() == Some(&src_id))
            });
            if !cited {
                return Err(TimelineError::new(
                    "timeline-not-found",
                    "Source message is not in this timeline.",
                ));
            }
            let recs = source_records(conn, &id)?;
            let msg_ids: Vec<&str> = recs.iter().map(|(mid, _, _, _)| mid.as_str()).collect();
            let acct_ids: Vec<&str> = recs.iter().map(|(_, aid, _, _)| aid.as_str()).collect();
            let mut msg_map = messages_by_ids_batch(conn, &schema, &msg_ids)?;
            let acct_map = accounts_by_ids_batch(conn, &schema, &acct_ids)?;
            let mut found: Option<MailRow> = None;
            for (rec_msg_id, rec_acct_id, _, rec_fp) in recs {
                let Some(candidate) = msg_map.get(&rec_msg_id) else {
                    continue;
                };
                let Some(acct) = acct_map.get(&rec_acct_id) else {
                    continue;
                };
                if candidate.account_id != rec_acct_id || candidate.fingerprint() != rec_fp {
                    continue;
                }
                let is_provider = candidate.draft_pending == 0
                    && candidate.gmail_id.as_deref().is_some_and(|g| !g.is_empty());
                let Some(pub_id) = lookup_public_identity(
                    conn,
                    acct,
                    if is_provider {
                        "provider-message"
                    } else {
                        "local-message"
                    },
                    if is_provider {
                        candidate.gmail_id.as_deref().unwrap_or("")
                    } else {
                        candidate.id.as_str()
                    },
                )?
                else {
                    continue;
                };
                if pub_id == src_id {
                    found = msg_map.remove(&rec_msg_id);
                    break;
                }
            }
            found.ok_or_else(|| {
                TimelineError::new("timeline-source-changed", "Original source changed.")
            })
        }
    })?;

    let to = parse_mailboxes(&row.to_json).unwrap_or_default();
    let cc = parse_mailboxes(&row.cc_json).unwrap_or_default();
    let mut preview = row.message_preview();
    preview["to"] = Value::Array(to);
    preview["cc"] = Value::Array(cc);
    preview["text"] = Value::String(row.plain_text());
    Ok(preview)
}

pub fn handle_download(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(obj, &["manifestToken"], &["manifestToken"])?;
    let tok = validate_token_str(obj.get("manifestToken"))?;
    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let engine = storage_engine(host);
    let cancel = host.request_cancel_token();
    let st = state_for_profile(Some(profile_dir))?;

    let entry = {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        let found = lock.manifests.get(&tok).ok_or_else(|| {
            TimelineError::new("timeline-manifest", "Prepare the timeline again.")
        })?;
        if Instant::now() > found.expires_at {
            return Err(TimelineError::new(
                "timeline-manifest",
                "Timeline preparation expired. Review the selection again.",
            ));
        }
        found.clone()
    };
    if entry.context_only {
        return Err(TimelineError::new(
            "timeline-input",
            "Context-only manifest cannot download.",
        ));
    }

    let refreshed_records = with_timeline_db_read(
        engine.as_deref(),
        cancel.as_ref(),
        profile_dir,
        |conn| {
            let schema = CachedSchema::load(conn);
            let acct_ids: Vec<&str> = entry
                .account_stamps
                .iter()
                .map(|(id, _, _)| id.as_str())
                .collect();
            let accts = accounts_by_ids_batch(conn, &schema, &acct_ids)?;
            for (acct_id, stamp, _) in &entry.account_stamps {
                let acct = accts.get(acct_id).ok_or_else(|| {
                    TimelineError::new("timeline-source-changed", "Mailbox changed.")
                })?;
                if &account_stamp(acct) != stamp {
                    return Err(TimelineError::new(
                        "timeline-source-changed",
                        "Mailbox changed.",
                    ));
                }
            }

            let all_msg_ids: Vec<&str> = entry.records.iter().map(|r| r.id.as_str()).collect();
            let msg_map = messages_by_ids_batch(conn, &schema, &all_msg_ids)?;
            let omitted_ids: HashSet<&str> =
                entry.omitted.iter().map(|(_, mid)| mid.as_str()).collect();
            for rec in &entry.records {
                if omitted_ids.contains(rec.id.as_str()) {
                    continue;
                }
                let row = msg_map.get(&rec.id).ok_or_else(|| {
                    TimelineError::new("timeline-source-changed", "Selected message changed.")
                })?;
                if row.account_id != rec.account_id || row.fingerprint() != rec.fingerprint {
                    return Err(TimelineError::new(
                        "timeline-source-changed",
                        "Selected message changed.",
                    ));
                }
            }

            let mut refreshed = entry.records.clone();
            for (acct_id, msg_id) in &entry.omitted {
                let row = msg_map.get(msg_id).ok_or_else(|| {
                    TimelineError::new(
                        "timeline-source-changed",
                        "Message vanished during download.",
                    )
                })?;
                if &row.account_id != acct_id {
                    return Err(TimelineError::new(
                        "timeline-source-changed",
                        "Message account changed.",
                    ));
                }
                if let Some(rec) = refreshed.iter_mut().find(|r| r.id == row.id) {
                    rec.fingerprint = row.fingerprint();
                }
            }
            Ok(refreshed)
        },
    )?;

    {
        let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = lock.manifests.get_mut(&tok) {
            m.records = refreshed_records.clone();
        }
    }

    let frozen_selection = json!({
        "messages": refreshed_records.iter().map(|r| {
            let mut m = serde_json::Map::new();
            m.insert("accountId".into(), Value::String(r.account_id.clone()));
            m.insert("messageId".into(), Value::String(r.id.clone()));
            if let Some(p) = &r.phase {
                m.insert("phase".into(), Value::String(p.clone()));
            }
            Value::Object(m)
        }).collect::<Vec<_>>(),
        "expandThreads": false,
    });

    let mut prepared = handle_prepare(
        host,
        &json!({
            "selection": frozen_selection.clone(),
            "options": entry.options,
            "manifestToken": tok,
        }),
    )?;
    prepared["frozenSelection"] = frozen_selection;
    Ok(prepared)
}

pub fn handle_generate(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(
        obj,
        &[
            "manifestToken",
            "optionsDigest",
            "acceptPartial",
            "reviewed",
        ],
        &["manifestToken", "optionsDigest", "acceptPartial"],
    )?;
    let tok = validate_token_str(obj.get("manifestToken"))?;
    let opts_digest = validate_token_str(obj.get("optionsDigest"))?;
    let accept_partial = obj["acceptPartial"]
        .as_bool()
        .ok_or_else(|| TimelineError::new("timeline-input", "acceptPartial must be boolean."))?;
    let reviewed = obj.get("reviewed").and_then(Value::as_bool) == Some(true);

    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?
        .to_path_buf();
    let host_handles = HostRuntimeHandles::from_host(host);
    let st = state_for_profile(Some(&profile_dir))?;
    let secret_reader = |acct: &str| host.read_secret(acct);
    let session_nonce = {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        lock.session_nonce.clone()
    };
    let ai_status = load_ai_status(Some(&profile_dir), &secret_reader, &session_nonce)?;
    if !ai_status.ready {
        return Err(TimelineError::new(
            "ai-consent-required",
            "Configure AI settings and consent first.",
        ));
    }

    let st_start = Arc::clone(&st);
    let tok_start = tok.clone();
    let opts_digest_start = opts_digest.clone();
    let consent_token_start = ai_status.token.clone();
    let profile_dir_start = profile_dir.clone();
    let (entry, ns, focus, total_chunks, job_id, cancelled, notify, events_buf) =
        with_timeline_db_write(
            host_handles.engine.as_deref(),
            &profile_dir,
            WritePriority::Foreground,
            move |conn| {
                ensure_timeline_db_migrated(conn, &profile_dir_start, &st_start)?;
                let mut lock = st_start.lock().unwrap_or_else(|e| e.into_inner());
                let active_entry = get_live_manifest(conn, &lock.manifests, &tok_start)?;
                if active_entry.context_only
                    || active_entry.consumed
                    || active_entry.options_digest != opts_digest_start
                {
                    return Err(TimelineError::new(
                        "timeline-manifest",
                        "Prepare the timeline again.",
                    ));
                }
                if active_entry.options.get("mode").and_then(Value::as_str) == Some("case")
                    && !reviewed
                {
                    return Err(TimelineError::new(
                        "timeline-input",
                        "Review Case sources before generating.",
                    ));
                }
                if let Some(b) = &active_entry.blocked {
                    return Err(TimelineError::budget(b.kind, b.actual, b.limit));
                }
                let omitted_count = active_entry.coverage["omitted_message_count"]
                    .as_u64()
                    .unwrap_or(0);
                if active_entry.sources.is_empty() || (omitted_count > 0 && !accept_partial) {
                    return Err(TimelineError::new(
                        "timeline-partial",
                        "Review omitted messages before generating.",
                    ));
                }
                if !lock.jobs.is_empty() {
                    return Err(TimelineError::new(
                        "timeline-busy",
                        "Another timeline generation is running.",
                    ));
                }
                if active_entry.consent_token != consent_token_start {
                    return Err(TimelineError::new(
                        "ai-consent-required",
                        "AI consent changed.",
                    ));
                }

                let ns = namespace(conn)?;
                let lang = active_entry.options["language"]
                    .as_str()
                    .unwrap_or("en")
                    .to_string();
                let focus = json!({
                    "keywords": active_entry.options.get("keywords").and_then(Value::as_str).unwrap_or(""),
                    "contact_emails": active_entry.options.get("contactEmails").cloned().unwrap_or_else(|| json!([])),
                });
                let case_mode = active_entry.case_scope.is_some();
                let (cached_plan, total_chunks) = match active_entry.plan.as_ref() {
                    Some(p)
                        if sources_content_len(&active_entry.sources)
                            == active_entry.planned_sources_len =>
                    {
                        (Some(Arc::clone(p)), p.chunks.len())
                    }
                    _ => {
                        let chunks =
                            plan_chunks(&active_entry.sources, &lang, Some(&focus), case_mode)?;
                        let len = chunks.len();
                        (None, len)
                    }
                };

                let job_id = new_uuid_v4().map_err(|_| {
                    TimelineError::new("timeline-failed", "System CSPRNG unavailable.")
                })?;
                flush_pending_job_finishes_on_conn(conn, &mut lock.pending_job_finishes);
                reap_stale_running_jobs(conn, &[])?;
                start_job(conn, &job_id, 1, &now_iso_utc())?;

                let cloned = {
                    let m = lock.manifests.get_mut(&tok_start).expect("checked");
                    m.consumed = true;
                    m.expires_at = Instant::now() + Duration::from_millis(JOB_MS + 300_000);
                    if cached_plan.is_none() {
                        m.plan = None;
                    }
                    m.clone()
                };
                let cancelled = Arc::new(AtomicBool::new(false));
                let notify = Arc::new(tokio::sync::Notify::new());
                lock.jobs.insert(
                    job_id.clone(),
                    ActiveJob {
                        manifest_token: tok_start,
                        cancelled: Arc::clone(&cancelled),
                        notify: Arc::clone(&notify),
                    },
                );
                let events_buf = Arc::clone(&lock.pending_events);
                Ok((
                    cloned,
                    ns,
                    focus,
                    total_chunks,
                    job_id,
                    cancelled,
                    notify,
                    events_buf,
                ))
            },
        )?;
    let async_sink = host.async_event_sink();
    let start_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_bg = Arc::clone(&start_gate);
    let st_bg = Arc::clone(&st);
    let tok_bg = tok.clone();
    let job_id_bg = job_id.clone();
    let handles_bg = host_handles.clone();
    let profile_dir_bg = profile_dir.clone();
    if std::thread::Builder::new()
        .name("timeline-ai-worker".to_owned())
        .spawn(move || {
            run_generation_worker(
                profile_dir_bg,
                st_bg,
                tok_bg,
                job_id_bg,
                entry,
                ns,
                ai_status,
                focus,
                cancelled,
                notify,
                events_buf,
                async_sink,
                gate_bg,
                handles_bg,
            );
        })
        .is_err()
    {
        finish_job_with_retry(
            host_handles.engine.as_deref(),
            &profile_dir,
            &st,
            &job_id,
            "failed",
            0,
        );
        let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
        lock.jobs.remove(&job_id);
        if let Some(m) = lock.manifests.get_mut(&tok) {
            m.consumed = false;
            m.expires_at = Instant::now() + MANIFEST_TTL;
        }
        return Err(TimelineError::new(
            "timeline-failed",
            "Failed to start timeline worker.",
        ));
    }

    host.emit_event(
        "timeline:progress",
        json!({
            "jobId": job_id,
            "phase": "extracting",
            "completed": 0,
            "total": total_chunks,
            "calls": 0,
        }),
    );

    {
        let (lock, cvar) = &*start_gate;
        let mut started = lock.lock().unwrap_or_else(|e| e.into_inner());
        *started = true;
        cvar.notify_all();
    }

    Ok(json!({ "jobId": job_id }))
}

fn emit_timeline_progress_event(
    async_sink: Option<&AsyncEventSink>,
    events_buf: &Mutex<VecDeque<Value>>,
    val: Value,
) {
    if let Some(sink) = async_sink {
        sink("timeline:progress", val);
    } else {
        let mut q = events_buf.lock().unwrap_or_else(|e| e.into_inner());
        while q.len() >= MAX_PENDING_EVENTS {
            q.pop_front();
        }
        q.push_back(val);
    }
}

fn record_pending_job_finish(
    st: &Arc<Mutex<ProfileTimelineState>>,
    job_id: &str,
    state: &str,
    calls: usize,
) {
    let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
    lock.pending_job_finishes
        .retain(|item| item.job_id != job_id);
    while lock.pending_job_finishes.len() >= MAX_PENDING_JOB_FINISHES {
        lock.pending_job_finishes.pop_front();
    }
    lock.pending_job_finishes.push_back(PendingJobFinish {
        job_id: job_id.to_owned(),
        state: state.to_owned(),
        calls,
    });
}

fn flush_pending_job_finishes_on_conn(
    conn: &Connection,
    pending: &mut VecDeque<PendingJobFinish>,
) -> usize {
    let mut applied = 0;
    let mut remaining = VecDeque::with_capacity(pending.len());
    while let Some(item) = pending.pop_front() {
        match finish_job(conn, &item.job_id, &item.state, item.calls) {
            Ok(()) => applied += 1,
            Err(err) => {
                eprintln!(
                    "timeline-ai-core: deferred finish_job failed for job_id={} state={} calls={}: {} ({})",
                    item.job_id, item.state, item.calls, err.code, err.message
                );
                remaining.push_back(item);
            }
        }
    }
    *pending = remaining;
    applied
}

fn finish_job_with_retry_delays(
    engine: Option<&MailDbEngine>,
    profile_dir: &Path,
    st: &Arc<Mutex<ProfileTimelineState>>,
    job_id: &str,
    state_str: &str,
    calls: usize,
    delays_ms: &[u64],
) -> bool {
    let mut last_err: Option<TimelineError> = None;
    for (attempt, &delay_ms) in delays_ms.iter().enumerate() {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        let job_id_owned = job_id.to_owned();
        let state_owned = state_str.to_owned();
        let st_flush = Arc::clone(st);
        match with_timeline_db_write(
            engine,
            profile_dir,
            WritePriority::Background,
            move |conn| {
                finish_job(conn, &job_id_owned, &state_owned, calls)?;
                let mut lock = st_flush.lock().unwrap_or_else(|e| e.into_inner());
                if !lock.pending_job_finishes.is_empty() {
                    flush_pending_job_finishes_on_conn(conn, &mut lock.pending_job_finishes);
                }
                Ok(())
            },
        ) {
            Ok(()) => {
                if attempt > 0 {
                    eprintln!(
                        "timeline-ai-core: finish_job succeeded on retry attempt {} for job_id={} state={} calls={}",
                        attempt + 1,
                        job_id,
                        state_str,
                        calls
                    );
                }
                return true;
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    if let Some(err) = last_err {
        eprintln!(
            "timeline-ai-core: finish_job failed after {} attempt(s) for job_id={} state={} calls={}: {} ({})",
            delays_ms.len(),
            job_id,
            state_str,
            calls,
            err.code,
            err.message
        );
    }
    record_pending_job_finish(st, job_id, state_str, calls);
    false
}

fn finish_job_with_retry(
    engine: Option<&MailDbEngine>,
    profile_dir: &Path,
    st: &Arc<Mutex<ProfileTimelineState>>,
    job_id: &str,
    state_str: &str,
    calls: usize,
) -> bool {
    finish_job_with_retry_delays(
        engine,
        profile_dir,
        st,
        job_id,
        state_str,
        calls,
        &FINISH_JOB_RETRY_DELAYS_MS,
    )
}

#[allow(clippy::too_many_arguments)]
struct ActiveJobGuard {
    profile_dir: PathBuf,
    engine: Option<Arc<MailDbEngine>>,
    st: Arc<Mutex<ProfileTimelineState>>,
    manifest_token: String,
    job_id: String,
    async_sink: Option<AsyncEventSink>,
    events_buf: Arc<Mutex<VecDeque<Value>>>,
    calls: usize,
    live_calls: Arc<AtomicUsize>,
    finished: bool,
}

impl ActiveJobGuard {
    fn finish(&mut self, state_str: &str, calls: usize) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.calls = calls;
        finish_job_with_retry(
            self.engine.as_deref(),
            &self.profile_dir,
            &self.st,
            &self.job_id,
            state_str,
            calls,
        );
        let mut lock = self.st.lock().unwrap_or_else(|e| e.into_inner());
        lock.jobs.remove(&self.job_id);
        if let Some(m) = lock.manifests.get_mut(&self.manifest_token) {
            m.expires_at = Instant::now() + MANIFEST_TTL;
        }
    }
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if !self.finished {
            let calls = self.calls.max(self.live_calls.load(Ordering::SeqCst));
            self.finish("failed", calls);
            emit_timeline_progress_event(
                self.async_sink.as_ref(),
                &self.events_buf,
                json!({
                    "jobId": self.job_id,
                    "phase": "failed",
                    "code": "timeline-failed",
                    "calls": calls,
                }),
            );
        }
    }
}

#[derive(Clone)]
struct PartEntry {
    summary: String,
    open_actions: Vec<String>,
    unclear: Vec<String>,
}

fn part_entry_json(p: &PartEntry) -> Value {
    json!({
        "summary": p.summary,
        "open_actions": p.open_actions,
        "unclear": p.unclear,
    })
}

fn consolidation_request_fits(
    source_id: &str,
    parts: &[PartEntry],
    language: &str,
    focus: Option<&Value>,
) -> Result<bool, TimelineError> {
    let part_objs: Vec<Value> = parts.iter().map(part_entry_json).collect();
    let cons_rows = vec![json!({
        "source_token": source_id,
        "text": serde_json::to_string(&part_objs).unwrap_or_else(|_| "[]".into()),
    })];
    let msgs = build_request(&cons_rows, language, focus, true, true, Some("schema"))?;
    Ok(json_size(&msgs) <= REQUEST_BYTES
        && estimate_messages_tokens(&msgs) <= CHUNK_EST_INPUT_TOKENS)
}

fn split_part_if_oversized(
    part: PartEntry,
    source_id: &str,
    language: &str,
    focus: Option<&Value>,
    depth: usize,
    out: &mut Vec<PartEntry>,
) -> Result<(), TimelineError> {
    if depth >= 5 {
        out.push(part);
        return Ok(());
    }
    let two = [part.clone(), part.clone()];
    if consolidation_request_fits(source_id, &two, language, focus)? {
        out.push(part);
        return Ok(());
    }
    if part.open_actions.len() > 1 || part.unclear.len() > 1 {
        let mut left = PartEntry {
            summary: part.summary.clone(),
            open_actions: Vec::new(),
            unclear: Vec::new(),
        };
        let mut right = PartEntry {
            summary: part.summary,
            open_actions: Vec::new(),
            unclear: Vec::new(),
        };
        if part.open_actions.len() >= part.unclear.len() {
            let mid = part.open_actions.len() / 2;
            left.open_actions = part.open_actions[..mid].to_vec();
            right.open_actions = part.open_actions[mid..].to_vec();
            left.unclear = part.unclear;
        } else {
            let mid = part.unclear.len() / 2;
            left.unclear = part.unclear[..mid].to_vec();
            right.unclear = part.unclear[mid..].to_vec();
            left.open_actions = part.open_actions;
        }
        split_part_if_oversized(left, source_id, language, focus, depth + 1, out)?;
        split_part_if_oversized(right, source_id, language, focus, depth + 1, out)?;
        return Ok(());
    }
    out.push(part);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn consolidate_source_parts(
    sem: &Arc<tokio::sync::Semaphore>,
    client: &reqwest::Client,
    ai_cfg: &AiEndpointConfig,
    live_guard: &Arc<Mutex<LiveManifestGuard>>,
    entry: &ManifestEntry,
    notify: &Arc<tokio::sync::Notify>,
    usage: &SharedUsageGuard,
    source_id: &str,
    initial_parts: Vec<PartEntry>,
    language: &str,
    focus: &Value,
) -> Result<(String, Vec<String>, Vec<String>), TimelineError> {
    let mut current = initial_parts;
    let expected = Arc::new(vec![source_id.to_string()]);
    let lang_owned = language.to_string();
    let focus_owned = focus.clone();

    for _level in 0..4 {
        if current.len() <= 1 {
            break;
        }
        if consolidation_request_fits(source_id, &current, &lang_owned, Some(&focus_owned))? {
            let part_objs: Vec<Value> = current.iter().map(part_entry_json).collect();
            let cons_rows = vec![json!({
                "source_token": source_id,
                "text": serde_json::to_string(&part_objs).unwrap_or_else(|_| "[]".into()),
            })];
            let consolidated = run_guarded_model_call(
                sem,
                client,
                ai_cfg,
                live_guard,
                entry,
                notify,
                usage,
                "consolidation",
                move |retry, cat| {
                    build_request(
                        &cons_rows,
                        &lang_owned,
                        Some(&focus_owned),
                        true,
                        retry,
                        cat,
                    )
                },
                {
                    let exp = Arc::clone(&expected);
                    move |parsed| validate_candidates(&parsed, &exp)
                },
            )
            .await?;
            let first = consolidated
                .into_iter()
                .next()
                .ok_or_else(|| TimelineError::validation("consolidation", "reference", 2))?;
            return Ok((first.summary, first.open_actions, first.unclear));
        }

        let mut expanded = Vec::with_capacity(current.len());
        for p in current {
            split_part_if_oversized(
                p,
                source_id,
                &lang_owned,
                Some(&focus_owned),
                0,
                &mut expanded,
            )?;
        }

        enum ConsBatch {
            Passthrough(PartEntry),
            Reduce(Vec<PartEntry>),
        }
        let mut batches: Vec<ConsBatch> = Vec::new();
        let mut idx = 0usize;
        while idx < expanded.len() {
            let mut end = idx + 1;
            while end < expanded.len()
                && consolidation_request_fits(
                    source_id,
                    &expanded[idx..=end],
                    &lang_owned,
                    Some(&focus_owned),
                )?
            {
                end += 1;
            }
            if end - idx == 1 {
                if idx + 1 < expanded.len() {
                    return Err(TimelineError::budget(
                        "consolidation-bytes",
                        REQUEST_BYTES + 1,
                        REQUEST_BYTES,
                    ));
                }
                batches.push(ConsBatch::Passthrough(expanded[idx].clone()));
                break;
            }
            batches.push(ConsBatch::Reduce(expanded[idx..end].to_vec()));
            idx = end;
        }

        let mut next_slots: Vec<Option<PartEntry>> = vec![None; batches.len()];
        let mut join_set = tokio::task::JoinSet::new();
        for (b_idx, batch) in batches.into_iter().enumerate() {
            match batch {
                ConsBatch::Passthrough(part) => {
                    next_slots[b_idx] = Some(part);
                }
                ConsBatch::Reduce(group) => {
                    let sem_c = Arc::clone(sem);
                    let client_c = client.clone();
                    let cfg_c = ai_cfg.clone();
                    let guard_c = Arc::clone(live_guard);
                    let entry_c = entry.clone();
                    let notify_c = Arc::clone(notify);
                    let usage_c = usage.clone();
                    let sid = source_id.to_string();
                    let exp_c = Arc::clone(&expected);
                    let lang_c = lang_owned.clone();
                    let focus_c = focus_owned.clone();
                    join_set.spawn(async move {
                        let part_objs: Vec<Value> = group.iter().map(part_entry_json).collect();
                        let cons_rows = vec![json!({
                            "source_token": sid,
                            "text": serde_json::to_string(&part_objs).unwrap_or_else(|_| "[]".into()),
                        })];
                        let consolidated = run_guarded_model_call(
                            &sem_c,
                            &client_c,
                            &cfg_c,
                            &guard_c,
                            &entry_c,
                            &notify_c,
                            &usage_c,
                            "consolidation",
                            move |retry, cat| {
                                build_request(
                                    &cons_rows,
                                    &lang_c,
                                    Some(&focus_c),
                                    true,
                                    retry,
                                    cat,
                                )
                            },
                            move |parsed| validate_candidates(&parsed, &exp_c),
                        )
                        .await?;
                        let first = consolidated
                            .into_iter()
                            .next()
                            .ok_or_else(|| TimelineError::validation("consolidation", "reference", 2))?;
                        Ok::<_, TimelineError>((
                            b_idx,
                            PartEntry {
                                summary: first.summary,
                                open_actions: first.open_actions,
                                unclear: first.unclear,
                            },
                        ))
                    });
                }
            }
        }
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok((b_idx, part))) => {
                    next_slots[b_idx] = Some(part);
                }
                Ok(Err(err)) => {
                    usage.fail_fast(err.clone());
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(usage.take_first_error().unwrap_or(err));
                }
                Err(join_err) if join_err.is_panic() => {
                    let err = TimelineError::new("timeline-failed", "Timeline task failed.");
                    usage.fail_fast(err.clone());
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(err);
                }
                Err(_) => {}
            }
        }
        current = next_slots.into_iter().flatten().collect();
    }

    if current.len() == 1 {
        let only = current.into_iter().next().expect("checked len == 1");
        return Ok((only.summary, only.open_actions, only.unclear));
    }
    Err(TimelineError::new(
        "timeline-consolidation",
        "AI could not compact the long-message summaries within the run limits.",
    ))
}

fn compact_case_event_row(event: &Event) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "source_message_ids".into(),
        json!([event.source_message_id]),
    );
    obj.insert("phase".into(), Value::String(event.phase.clone()));
    obj.insert("from".into(), event.from.clone());
    obj.insert("mail_timestamp".into(), json!(event.occurred_at));
    obj.insert("date_source".into(), json!(event.date_source));
    obj.insert("summary".into(), Value::String(event.summary.clone()));
    if !event.open_actions.is_empty() {
        obj.insert("requests_for_review".into(), json!(event.open_actions));
    }
    if !event.unclear.is_empty() {
        obj.insert("uncertainties".into(), json!(event.unclear));
    }
    Value::Object(obj)
}

fn case_batch_fits(rows: &[Value], lang_full: &str) -> bool {
    let msgs = build_case_request(rows, lang_full, true, Some("schema"));
    json_size(&msgs) <= REQUEST_BYTES && estimate_messages_tokens(&msgs) <= CHUNK_EST_INPUT_TOKENS
}

fn collect_cited_ids(reports: &[Value]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for report in reports {
        for key in ["current_status", "follow_ups", "gaps", "dates"] {
            if let Some(items) = report.get(key).and_then(Value::as_array) {
                for item in items {
                    if let Some(arr) = item.get("source_message_ids").and_then(Value::as_array) {
                        for id in arr.iter().filter_map(Value::as_str) {
                            ids.insert(id.to_owned());
                        }
                    }
                }
            }
        }
    }
    ids
}

#[allow(clippy::too_many_arguments)]
async fn synthesize_case_report(
    sem: &Arc<tokio::sync::Semaphore>,
    client: &reqwest::Client,
    ai_cfg: &AiEndpointConfig,
    live_guard: &Arc<Mutex<LiveManifestGuard>>,
    entry: &Arc<ManifestEntry>,
    notify: &Arc<tokio::sync::Notify>,
    usage: &SharedUsageGuard,
    events: &[Event],
    source_texts: &Arc<HashMap<String, String>>,
    language: &str,
    job_id: &str,
    push_event: &(impl Fn(Value) + Sync),
) -> Result<Value, TimelineError> {
    let lang_full = language_name(language).unwrap_or("English").to_string();
    let ev_rows = case_evidence(events);
    let serialized_rows: Vec<Value> = ev_rows
        .into_iter()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    if case_batch_fits(&serialized_rows, &lang_full) {
        let allowed_ids: HashSet<String> =
            events.iter().map(|e| e.source_message_id.clone()).collect();
        let lang_c = lang_full.clone();
        let src_c = Arc::clone(source_texts);
        return run_guarded_model_call(
            sem,
            client,
            ai_cfg,
            live_guard,
            entry,
            notify,
            usage,
            "case",
            move |retry, cat| Ok(build_case_request(&serialized_rows, &lang_c, retry, cat)),
            move |parsed| validate_case_report(&parsed, &allowed_ids, Some(&src_c)),
        )
        .await;
    }

    let mut leaf_batches: Vec<(Vec<Value>, HashSet<String>)> = Vec::new();
    let mut cur_rows: Vec<Value> = Vec::new();
    let mut cur_ids: HashSet<String> = HashSet::new();

    for ev in events {
        let compact = compact_case_event_row(ev);
        if !case_batch_fits(std::slice::from_ref(&compact), &lang_full) {
            if !cur_rows.is_empty() {
                leaf_batches.push((std::mem::take(&mut cur_rows), std::mem::take(&mut cur_ids)));
            }
            let single_ev_rows: Vec<Value> = case_evidence(std::slice::from_ref(ev))
                .into_iter()
                .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
                .collect();
            let mut sub_rows: Vec<Value> = Vec::new();
            for row in single_ev_rows {
                if !case_batch_fits(std::slice::from_ref(&row), &lang_full) {
                    return Err(TimelineError::budget(
                        "consolidation-bytes",
                        REQUEST_BYTES + 1,
                        REQUEST_BYTES,
                    ));
                }
                if !sub_rows.is_empty() {
                    let mut test = sub_rows.clone();
                    test.push(row.clone());
                    if !case_batch_fits(&test, &lang_full) {
                        let mut ids = HashSet::new();
                        ids.insert(ev.source_message_id.clone());
                        leaf_batches.push((std::mem::take(&mut sub_rows), ids));
                    }
                }
                sub_rows.push(row);
            }
            if !sub_rows.is_empty() {
                let mut ids = HashSet::new();
                ids.insert(ev.source_message_id.clone());
                leaf_batches.push((sub_rows, ids));
            }
            continue;
        }
        if !cur_rows.is_empty() {
            let mut test = cur_rows.clone();
            test.push(compact.clone());
            if !case_batch_fits(&test, &lang_full) {
                leaf_batches.push((std::mem::take(&mut cur_rows), std::mem::take(&mut cur_ids)));
            }
        }
        cur_rows.push(compact);
        cur_ids.insert(ev.source_message_id.clone());
    }
    if !cur_rows.is_empty() {
        leaf_batches.push((cur_rows, cur_ids));
    }

    let total_leaves = leaf_batches.len();
    push_event(json!({
        "jobId": job_id,
        "phase": "merging",
        "completed": 0,
        "total": total_leaves,
        "calls": usage.calls(),
    }));
    let mut leaf_slots: Vec<Option<Value>> = vec![None; total_leaves];
    let mut map_join_set = tokio::task::JoinSet::new();
    for (b_idx, (batch_rows, batch_ids)) in leaf_batches.into_iter().enumerate() {
        let sem_c = Arc::clone(sem);
        let client_c = client.clone();
        let cfg_c = ai_cfg.clone();
        let guard_c = Arc::clone(live_guard);
        let entry_c = Arc::clone(entry);
        let notify_c = Arc::clone(notify);
        let usage_c = usage.clone();
        let src_c = Arc::clone(source_texts);
        let lang_c = lang_full.clone();
        map_join_set.spawn(async move {
            let partial = run_guarded_model_call(
                &sem_c,
                &client_c,
                &cfg_c,
                &guard_c,
                &entry_c,
                &notify_c,
                &usage_c,
                "case",
                move |retry, cat| Ok(build_case_request(&batch_rows, &lang_c, retry, cat)),
                move |parsed| validate_case_report(&parsed, &batch_ids, Some(&src_c)),
            )
            .await?;
            Ok::<_, TimelineError>((b_idx, partial))
        });
    }
    let mut completed_leaves = 0usize;
    while let Some(joined) = map_join_set.join_next().await {
        match joined {
            Ok(Ok((b_idx, partial))) => {
                leaf_slots[b_idx] = Some(partial);
                completed_leaves += 1;
                push_event(json!({
                    "jobId": job_id,
                    "phase": "merging",
                    "completed": completed_leaves,
                    "total": total_leaves,
                    "calls": usage.calls(),
                }));
            }
            Ok(Err(err)) => {
                usage.fail_fast(err.clone());
                map_join_set.abort_all();
                while map_join_set.join_next().await.is_some() {}
                return Err(usage.take_first_error().unwrap_or(err));
            }
            Err(join_err) if join_err.is_panic() => {
                let err = TimelineError::new("timeline-failed", "Timeline task failed.");
                usage.fail_fast(err.clone());
                map_join_set.abort_all();
                while map_join_set.join_next().await.is_some() {}
                return Err(err);
            }
            Err(_) => {}
        }
    }
    let mut partials: Vec<Value> = leaf_slots.into_iter().flatten().collect();

    for _round in 0..3 {
        if partials.len() <= 1 {
            break;
        }
        enum CaseReduceGroup {
            Passthrough(Value),
            Reduce(Vec<Value>, HashSet<String>),
        }
        let mut groups: Vec<CaseReduceGroup> = Vec::new();
        let mut idx = 0usize;
        while idx < partials.len() {
            let mut end = idx + 1;
            while end < partials.len() && case_batch_fits(&partials[idx..=end], &lang_full) {
                end += 1;
            }
            if end - idx == 1 {
                if idx + 1 < partials.len() {
                    return Err(TimelineError::budget(
                        "consolidation-bytes",
                        REQUEST_BYTES + 1,
                        REQUEST_BYTES,
                    ));
                }
                groups.push(CaseReduceGroup::Passthrough(partials[idx].clone()));
                break;
            }
            let slice = &partials[idx..end];
            groups.push(CaseReduceGroup::Reduce(
                slice.to_vec(),
                collect_cited_ids(slice),
            ));
            idx = end;
        }

        let mut next_slots: Vec<Option<Value>> = vec![None; groups.len()];
        let mut red_join_set = tokio::task::JoinSet::new();
        for (g_idx, grp) in groups.into_iter().enumerate() {
            match grp {
                CaseReduceGroup::Passthrough(v) => {
                    next_slots[g_idx] = Some(v);
                }
                CaseReduceGroup::Reduce(group, union_ids) => {
                    let sem_c = Arc::clone(sem);
                    let client_c = client.clone();
                    let cfg_c = ai_cfg.clone();
                    let guard_c = Arc::clone(live_guard);
                    let entry_c = Arc::clone(entry);
                    let notify_c = Arc::clone(notify);
                    let usage_c = usage.clone();
                    let src_c = Arc::clone(source_texts);
                    let lang_c = lang_full.clone();
                    red_join_set.spawn(async move {
                        let reduced = run_guarded_model_call(
                            &sem_c,
                            &client_c,
                            &cfg_c,
                            &guard_c,
                            &entry_c,
                            &notify_c,
                            &usage_c,
                            "case",
                            move |retry, cat| Ok(build_case_request(&group, &lang_c, retry, cat)),
                            move |parsed| validate_case_report(&parsed, &union_ids, Some(&src_c)),
                        )
                        .await?;
                        Ok::<_, TimelineError>((g_idx, reduced))
                    });
                }
            }
        }
        while let Some(joined) = red_join_set.join_next().await {
            match joined {
                Ok(Ok((g_idx, reduced))) => {
                    next_slots[g_idx] = Some(reduced);
                }
                Ok(Err(err)) => {
                    usage.fail_fast(err.clone());
                    red_join_set.abort_all();
                    while red_join_set.join_next().await.is_some() {}
                    return Err(usage.take_first_error().unwrap_or(err));
                }
                Err(join_err) if join_err.is_panic() => {
                    let err = TimelineError::new("timeline-failed", "Timeline task failed.");
                    usage.fail_fast(err.clone());
                    red_join_set.abort_all();
                    while red_join_set.join_next().await.is_some() {}
                    return Err(err);
                }
                Err(_) => {}
            }
        }
        partials = next_slots.into_iter().flatten().collect();
    }

    if partials.len() == 1 {
        return Ok(partials.into_iter().next().expect("checked len == 1"));
    }
    Err(TimelineError::new(
        "timeline-consolidation",
        "Case synthesis did not converge within the run limits.",
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_generation_worker(
    profile_dir: PathBuf,
    st: Arc<Mutex<ProfileTimelineState>>,
    manifest_token: String,
    job_id: String,
    entry: ManifestEntry,
    ns: String,
    ai_cfg: AiEndpointConfig,
    focus: Value,
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    events_buf: Arc<Mutex<VecDeque<Value>>>,
    async_sink: Option<AsyncEventSink>,
    start_gate: Arc<(Mutex<bool>, Condvar)>,
    host_handles: HostRuntimeHandles,
) {
    let live_calls = Arc::new(AtomicUsize::new(0));
    let mut job_guard = ActiveJobGuard {
        profile_dir: profile_dir.clone(),
        engine: host_handles.engine.clone(),
        st: Arc::clone(&st),
        manifest_token: manifest_token.clone(),
        job_id: job_id.clone(),
        async_sink: async_sink.clone(),
        events_buf: Arc::clone(&events_buf),
        calls: 0,
        live_calls: Arc::clone(&live_calls),
        finished: false,
    };

    {
        let (lock, cvar) = &*start_gate;
        let mut started = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !*started {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, timeout_res) = cvar
                .wait_timeout(started, remaining)
                .unwrap_or_else(|e| e.into_inner());
            started = guard;
            if timeout_res.timed_out() && !*started {
                break;
            }
        }
    }

    let push_event =
        |val: Value| emit_timeline_progress_event(async_sink.as_ref(), &events_buf, val);

    let worker_abort = Arc::new(AtomicBool::new(false));
    let usage = SharedUsageGuard::new(
        Arc::clone(&live_calls),
        worker_abort,
        Arc::clone(&cancelled),
        Instant::now(),
    );
    let outcome: Result<String, TimelineError> = (|| {
        let entry = Arc::new(entry);
        let language = entry.options["language"]
            .as_str()
            .unwrap_or("en")
            .to_string();
        let case_mode = entry.case_scope.is_some();
        let mode = if case_mode { "case" } else { "thread" };

        let live_guard = Arc::new(Mutex::new(LiveManifestGuard::new_with_engine(
            &profile_dir,
            host_handles.engine.clone(),
            &entry,
        )?));
        let cache_key = hash_json(&json!([
            PROMPT_VERSION,
            entry.snapshot_digest,
            entry.case_scope,
            mode,
            language,
            focus,
            ai_cfg.token,
        ]));

        if let Some(mut cached_doc) = {
            let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
            lock.result_cache.get(&cache_key)
        } {
            if cancelled.load(Ordering::SeqCst) {
                return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
            }
            let timeline_id = new_uuid_v4()
                .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?;
            cached_doc["timeline_id"] = Value::String(timeline_id.clone());
            cached_doc["source_namespace"] = Value::String(ns);
            cached_doc["generated_at"] = Value::String(now_iso_utc());
            cached_doc["title"] = entry.options["title"].clone();
            cached_doc["display_timezone"] = entry.options["displayTimezone"].clone();
            let event_id_by_msg: HashMap<&str, &str> = entry
                .sources
                .iter()
                .map(|s| (s.source_message_id.as_str(), s.event_id.as_str()))
                .collect();
            if let Some(arr) = cached_doc.get_mut("events").and_then(Value::as_array_mut) {
                for ev in arr {
                    if let Some(mid) = ev.get("source_message_id").and_then(Value::as_str) {
                        if let Some(eid) = event_id_by_msg.get(mid) {
                            ev["event_id"] = Value::String((*eid).to_owned());
                        }
                    }
                }
            }
            let rec_tuples: Vec<(String, String, String, String)> = entry
                .records
                .iter()
                .map(|r| {
                    (
                        r.account_id.clone(),
                        r.id.clone(),
                        r.thread_id.clone(),
                        r.fingerprint.clone(),
                    )
                })
                .collect();
            let cache_usage_val = json!({
                "calls": 0,
                "inputBytes": 0,
                "outputTokens": 0,
                "effectiveInputTokens": 0,
                "reportedInputTokens": 0,
                "reportedOutputTokens": 0,
            });
            let entry_for_save = entry.clone();
            with_timeline_db_write(
                host_handles.engine.as_deref(),
                &profile_dir,
                WritePriority::Background,
                move |conn| {
                    let rw_schema = CachedSchema::load(conn);
                    assert_manifest_live_batch(conn, &rw_schema, &entry_for_save)?;
                    save_timeline(
                        conn,
                        &cached_doc,
                        &rec_tuples,
                        &entry_for_save.snapshot_digest,
                        PROMPT_VERSION,
                        &cache_usage_val,
                    )
                },
            )?;
            return Ok(timeline_id);
        }

        #[derive(Clone)]
        enum PlanChunks {
            Prepared(Arc<PreparedPlan>),
            Owned(Arc<Vec<Vec<ChunkRow>>>),
        }
        impl PlanChunks {
            fn chunks(&self) -> &[Vec<ChunkRow>] {
                match self {
                    Self::Prepared(p) => &p.chunks,
                    Self::Owned(v) => v.as_slice(),
                }
            }
        }

        let plan_chunks_ref = match entry.plan.as_ref() {
            Some(p) if sources_content_len(&entry.sources) == entry.planned_sources_len => {
                PlanChunks::Prepared(Arc::clone(p))
            }
            _ => PlanChunks::Owned(Arc::new(plan_chunks(
                &entry.sources,
                &language,
                Some(&focus),
                case_mode,
            )?)),
        };

        let client = resolve_timeline_http_client(
            host_handles.http_client.as_ref(),
            &ai_cfg.base_url,
        )?;

        let source_texts = Arc::new(
            entry
                .sources
                .iter()
                .map(|s| (s.source_message_id.clone(), s.text.clone()))
                .collect::<HashMap<String, String>>(),
        );

        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_TIMELINE_CONCURRENCY));
        let ai_cfg_arc = Arc::new(ai_cfg);

        let async_fut = async {
            let total_chunks = plan_chunks_ref.chunks().len();
            let mut all_candidates: Vec<Candidate> = Vec::new();
            if total_chunks > 0 {
                let mut ext_slots: Vec<Option<Vec<Candidate>>> =
                    (0..total_chunks).map(|_| None).collect();
                let mut ext_join_set = tokio::task::JoinSet::new();
                for chunk_idx in 0..total_chunks {
                    let sem_c = Arc::clone(&sem);
                    let client_c = client.clone();
                    let cfg_c = Arc::clone(&ai_cfg_arc);
                    let guard_c = Arc::clone(&live_guard);
                    let entry_c = Arc::clone(&entry);
                    let notify_c = Arc::clone(&notify);
                    let usage_c = usage.clone();
                    let plan_c = plan_chunks_ref.clone();
                    let lang_c = language.clone();
                    let focus_c = focus.clone();
                    ext_join_set.spawn(async move {
                        let comp = crate::extract::compact_quotes(&plan_c.chunks()[chunk_idx]);
                        let expected_tokens: Vec<String> = comp
                            .rows
                            .iter()
                            .filter_map(|r| {
                                r.get("source_token")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned)
                            })
                            .collect();
                        let rows = comp.rows;
                        let parsed = run_guarded_model_call(
                            &sem_c,
                            &client_c,
                            &cfg_c,
                            &guard_c,
                            &entry_c,
                            &notify_c,
                            &usage_c,
                            "extraction",
                            move |retry, cat| {
                                build_request(&rows, &lang_c, Some(&focus_c), false, retry, cat)
                            },
                            move |parsed| validate_candidates(&parsed, &expected_tokens),
                        )
                        .await?;
                        Ok::<_, TimelineError>((chunk_idx, parsed))
                    });
                }
                let mut completed_chunks = 0usize;
                while let Some(joined) = ext_join_set.join_next().await {
                    match joined {
                        Ok(Ok((chunk_idx, parsed))) => {
                            ext_slots[chunk_idx] = Some(parsed);
                            completed_chunks += 1;
                            push_event(json!({
                                "jobId": job_id,
                                "phase": "extracting",
                                "completed": completed_chunks,
                                "total": total_chunks,
                                "calls": usage.calls(),
                            }));
                        }
                        Ok(Err(err)) => {
                            usage.fail_fast(err.clone());
                            ext_join_set.abort_all();
                            while ext_join_set.join_next().await.is_some() {}
                            return Err(usage.take_first_error().unwrap_or(err));
                        }
                        Err(join_err) if join_err.is_panic() => {
                            let err =
                                TimelineError::new("timeline-failed", "Timeline task failed.");
                            usage.fail_fast(err.clone());
                            ext_join_set.abort_all();
                            while ext_join_set.join_next().await.is_some() {}
                            return Err(err);
                        }
                        Err(_) => {}
                    }
                }
                for parsed in ext_slots.into_iter().flatten() {
                    all_candidates.extend(parsed);
                }
            }

            let mut candidates_by_source: HashMap<String, Vec<Candidate>> =
                HashMap::with_capacity(entry.sources.len());
            for candidate in all_candidates {
                if let Some((source_id, _)) = candidate.source_token.rsplit_once(':') {
                    candidates_by_source
                        .entry(source_id.to_owned())
                        .or_default()
                        .push(candidate);
                }
            }

            let mut events_slots: Vec<Option<Event>> =
                (0..entry.sources.len()).map(|_| None).collect();
            let mut cons_jobs: Vec<(usize, String, Vec<PartEntry>)> = Vec::new();
            for (m_idx, src) in entry.sources.iter().enumerate() {
                let source_candidates = candidates_by_source
                    .get(&src.source_message_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let item = merge_parts(&src.source_message_id, source_candidates)
                    .map_err(|code| TimelineError::new(code, "Missing extraction result."))?;
                let summary = item.summary;
                let open_actions: Vec<String> =
                    item.open_actions.into_iter().map(str::to_owned).collect();
                let unclear: Vec<String> = item.unclear.into_iter().map(str::to_owned).collect();

                if summary.chars().count() > 500 || open_actions.len() > 25 || unclear.len() > 25 {
                    let initial_parts: Vec<PartEntry> = item
                        .parts
                        .iter()
                        .map(|p| PartEntry {
                            summary: p.summary.clone(),
                            open_actions: p.open_actions.clone(),
                            unclear: p.unclear.clone(),
                        })
                        .collect();
                    cons_jobs.push((m_idx, src.source_message_id.clone(), initial_parts));
                } else {
                    let ds = match src.date_source.as_str() {
                        "header" => crate::timeline::SourceDate::Header,
                        "received" => crate::timeline::SourceDate::Received,
                        "cached_unknown" => crate::timeline::SourceDate::CachedUnknown,
                        _ => crate::timeline::SourceDate::Unknown,
                    };
                    events_slots[m_idx] = Some(Event {
                        source_message_id: src.source_message_id.clone(),
                        occurred_at: src.occurred_at.clone(),
                        date_source: ds,
                        phase: src.phase.clone().unwrap_or_else(|| "main".into()),
                        from: src.from.clone(),
                        summary,
                        open_actions,
                        unclear,
                    });
                }
            }

            if !cons_jobs.is_empty() {
                let total_cons = cons_jobs.len();
                push_event(json!({
                    "jobId": job_id,
                    "phase": "merging",
                    "completed": 0,
                    "total": total_cons,
                    "calls": usage.calls(),
                }));
                let mut cons_join_set = tokio::task::JoinSet::new();
                for (m_idx, source_id, initial_parts) in cons_jobs {
                    let sem_c = Arc::clone(&sem);
                    let client_c = client.clone();
                    let cfg_c = Arc::clone(&ai_cfg_arc);
                    let guard_c = Arc::clone(&live_guard);
                    let entry_c = Arc::clone(&entry);
                    let notify_c = Arc::clone(&notify);
                    let usage_c = usage.clone();
                    let lang_c = language.clone();
                    let focus_c = focus.clone();
                    cons_join_set.spawn(async move {
                        let (summary, open_actions, unclear) = consolidate_source_parts(
                            &sem_c,
                            &client_c,
                            &cfg_c,
                            &guard_c,
                            &entry_c,
                            &notify_c,
                            &usage_c,
                            &source_id,
                            initial_parts,
                            &lang_c,
                            &focus_c,
                        )
                        .await?;
                        Ok::<_, TimelineError>((m_idx, summary, open_actions, unclear))
                    });
                }
                let mut completed_cons = 0usize;
                while let Some(joined) = cons_join_set.join_next().await {
                    match joined {
                        Ok(Ok((m_idx, summary, open_actions, unclear))) => {
                            let src = &entry.sources[m_idx];
                            let ds = match src.date_source.as_str() {
                                "header" => crate::timeline::SourceDate::Header,
                                "received" => crate::timeline::SourceDate::Received,
                                "cached_unknown" => crate::timeline::SourceDate::CachedUnknown,
                                _ => crate::timeline::SourceDate::Unknown,
                            };
                            events_slots[m_idx] = Some(Event {
                                source_message_id: src.source_message_id.clone(),
                                occurred_at: src.occurred_at.clone(),
                                date_source: ds,
                                phase: src.phase.clone().unwrap_or_else(|| "main".into()),
                                from: src.from.clone(),
                                summary,
                                open_actions,
                                unclear,
                            });
                            completed_cons += 1;
                            push_event(json!({
                                "jobId": job_id,
                                "phase": "merging",
                                "completed": completed_cons,
                                "total": total_cons,
                                "calls": usage.calls(),
                            }));
                        }
                        Ok(Err(err)) => {
                            usage.fail_fast(err.clone());
                            cons_join_set.abort_all();
                            while cons_join_set.join_next().await.is_some() {}
                            return Err(usage.take_first_error().unwrap_or(err));
                        }
                        Err(join_err) if join_err.is_panic() => {
                            let err =
                                TimelineError::new("timeline-failed", "Timeline task failed.");
                            usage.fail_fast(err.clone());
                            cons_join_set.abort_all();
                            while cons_join_set.join_next().await.is_some() {}
                            return Err(err);
                        }
                        Err(_) => {}
                    }
                }
            }

            let mut events: Vec<Event> = events_slots.into_iter().flatten().collect();
            sort_events(&mut events);

            let mut events_by_id: HashMap<&str, &Event> = HashMap::with_capacity(events.len());
            for ev in &events {
                events_by_id
                    .entry(ev.source_message_id.as_str())
                    .or_insert(ev);
            }

            let events_json: Vec<Value> = entry
                .sources
                .iter()
                .filter_map(|src| {
                    events_by_id
                        .get(src.source_message_id.as_str())
                        .copied()
                        .map(|e| (src, e))
                })
                .map(|(src, ev)| {
                    let mut m = json!({
                        "event_id": src.event_id,
                        "source_thread_id": src.source_thread_id,
                        "source_message_id": src.source_message_id,
                        "occurred_at": ev.occurred_at,
                        "date_source": src.date_source,
                        "from": src.from,
                        "to": src.to,
                        "cc": src.cc,
                        "via_alias": src.via_alias,
                        "summary": ev.summary,
                        "attachments": src.attachments,
                        "open_actions": ev.open_actions,
                        "unclear": ev.unclear,
                    });
                    if case_mode {
                        m["phase"] = Value::String(ev.phase.clone());
                    }
                    m
                })
                .collect();

            // Sort final JSON events chronologically matching `sort_events`.
            let mut sorted_events_json = events_json;
            sorted_events_json.sort_by(|a, b| {
                let a_ts = a["occurred_at"].as_str();
                let b_ts = b["occurred_at"].as_str();
                a_ts.is_none()
                    .cmp(&b_ts.is_none())
                    .then_with(|| a_ts.unwrap_or("").cmp(b_ts.unwrap_or("")))
                    .then_with(|| {
                        a["source_message_id"]
                            .as_str()
                            .unwrap_or("")
                            .cmp(b["source_message_id"].as_str().unwrap_or(""))
                    })
            });

            let case_report = if case_mode {
                Some(
                    synthesize_case_report(
                        &sem,
                        &client,
                        &ai_cfg_arc,
                        &live_guard,
                        &entry,
                        &notify,
                        &usage,
                        &events,
                        &source_texts,
                        &language,
                        &job_id,
                        &push_event,
                    )
                    .await?,
                )
            } else {
                None
            };

            Ok::<_, TimelineError>((sorted_events_json, case_report))
        };
        let async_outcome = if let Some(shared_handle) = &host_handles.runtime {
            shared_handle.block_on(async_fut)
        } else {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| TimelineError::new("timeline-failed", "Async runtime error."))?;
            let out = rt.block_on(async_fut);
            drop(rt);
            out
        };
        drop(client);
        let (sorted_events_json, case_report) = async_outcome?;

        let schema_version = if case_mode { "1.1.0" } else { "1.0.0" };
        let timeline_id = new_uuid_v4()
            .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?;

        let mut doc = json!({
            "$schema": format!("urn:morrow-mail:timeline:{schema_version}"),
            "schema_version": schema_version,
            "timeline_id": timeline_id,
            "source_namespace": ns,
            "generator": { "name": "Morrow Mail", "version": "1.0.0" },
            "generated_at": now_iso_utc(),
            "title": entry.options["title"],
            "display_timezone": entry.options["displayTimezone"],
            "time_basis": "mail_timestamp",
            "coverage": entry.coverage,
            "source_threads": entry.source_threads,
            "events": sorted_events_json,
        });
        if let Some(scope) = &entry.case_scope {
            doc["case_scope"] = scope.clone();
        }
        if let Some(report) = case_report {
            doc["case_report"] = report;
        }

        let rec_tuples: Vec<(String, String, String, String)> = entry
            .records
            .iter()
            .map(|r| {
                (
                    r.account_id.clone(),
                    r.id.clone(),
                    r.thread_id.clone(),
                    r.fingerprint.clone(),
                )
            })
            .collect();
        let usage_val = usage.snapshot_usage_json();
        let doc_for_save = doc.clone();
        let entry_for_save = entry.clone();
        with_timeline_db_write(
            host_handles.engine.as_deref(),
            &profile_dir,
            WritePriority::Background,
            move |conn| {
                let rw_schema = CachedSchema::load(conn);
                assert_manifest_live_batch(conn, &rw_schema, &entry_for_save)?;
                save_timeline(
                    conn,
                    &doc_for_save,
                    &rec_tuples,
                    &entry_for_save.snapshot_digest,
                    PROMPT_VERSION,
                    &usage_val,
                )
            },
        )?;
        {
            let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
            lock.result_cache
                .insert(cache_key, entry.snapshot_digest.clone(), doc);
        }
        Ok(timeline_id)
    })();

    let calls = usage.calls();
    let state_str = match &outcome {
        Ok(_) => "completed",
        Err(e) if e.code == "timeline-cancelled" => "cancelled",
        Err(_) => "failed",
    };

    job_guard.finish(state_str, calls);

    match outcome {
        Ok(timeline_id) => {
            push_event(json!({
                "jobId": job_id,
                "phase": "completed",
                "timelineId": timeline_id,
                "revision": 1,
                "calls": calls,
            }));
        }
        Err(err) => {
            let mut ev = json!({
                "jobId": job_id,
                "phase": state_str,
                "code": err.code,
                "calls": calls,
            });
            if let Some(b) = err.budget {
                ev["budget"] = json!({ "kind": b.kind, "actual": b.actual, "limit": b.limit });
            }
            if let Some(v) = err.validation {
                ev["validation"] =
                    json!({ "stage": v.stage, "category": v.category, "attempts": v.attempts });
            }
            push_event(ev);
        }
    }
}

async fn read_timeline_bounded_bytes(
    mut resp: reqwest::Response,
    max_wire_bytes: usize,
    notify: &tokio::sync::Notify,
    usage: &SharedUsageGuard,
) -> Result<Vec<u8>, TimelineError> {
    let mut out = Vec::new();
    loop {
        let cancel_notified = notify.notified();
        tokio::pin!(cancel_notified);
        cancel_notified.as_mut().enable();
        let abort_notified = usage.abort_notified();
        tokio::pin!(abort_notified);
        abort_notified.as_mut().enable();
        usage.check_active()?;
        let next_chunk = tokio::select! {
            _ = &mut cancel_notified => {
                return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
            }
            _ = &mut abort_notified => {
                return Err(usage.check_active().err().unwrap_or_else(|| TimelineError::new("timeline-failed", "Aborted.")));
            }
            res = resp.chunk() => {
                if usage.cancelled.load(Ordering::SeqCst) {
                    return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
                }
                res.map_err(|_| TimelineError::new("timeline-failed", "AI response read failed."))?
            }
        };
        let Some(chunk) = next_chunk else {
            break;
        };
        if out.len().saturating_add(chunk.len()) > max_wire_bytes {
            return Err(TimelineError::new(
                "timeline-failed",
                "AI response exceeds output limit.",
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn is_context_length_error(err_bytes: &[u8]) -> bool {
    const KEYWORDS: &[&str] = &[
        "context_length_exceeded",
        "string_above_max_length",
        "maximum context length",
        "prompt is too long",
        "too many tokens",
    ];
    let matches_kw = |text: &str| {
        let lower = text.to_ascii_lowercase();
        KEYWORDS.iter().any(|kw| lower.contains(kw))
    };
    if let Ok(val) = serde_json::from_slice::<Value>(err_bytes) {
        let err_obj = val.get("error").unwrap_or(&val);
        for key in ["code", "type", "message"] {
            if let Some(s) = err_obj.get(key).and_then(Value::as_str) {
                if matches_kw(s) {
                    return true;
                }
            }
        }
    }
    matches_kw(&String::from_utf8_lossy(err_bytes))
}

struct SharedUsageState {
    calls_reserved: usize,
    input_bytes_reserved: usize,
    effective_input_tokens_actual: usize,
    input_tokens_in_flight: usize,
    reported_input_tokens: usize,
    output_tokens_actual: usize,
    output_tokens_in_flight_min: usize,
    reported_output_tokens: usize,
}

#[derive(Clone)]
struct SharedUsageGuard {
    state: Arc<Mutex<SharedUsageState>>,
    shared_calls: Arc<AtomicUsize>,
    worker_abort: Arc<AtomicBool>,
    abort_notify: Arc<tokio::sync::Notify>,
    first_error: Arc<Mutex<Option<TimelineError>>>,
    cancelled: Arc<AtomicBool>,
    started: Instant,
}

struct UsageReservation {
    guard: SharedUsageGuard,
    est_req_input_tokens: usize,
    output_limit: usize,
    reconciled: bool,
}

impl SharedUsageGuard {
    fn new(
        shared_calls: Arc<AtomicUsize>,
        worker_abort: Arc<AtomicBool>,
        cancelled: Arc<AtomicBool>,
        started: Instant,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(SharedUsageState {
                calls_reserved: 0,
                input_bytes_reserved: 0,
                effective_input_tokens_actual: 0,
                input_tokens_in_flight: 0,
                reported_input_tokens: 0,
                output_tokens_actual: 0,
                output_tokens_in_flight_min: 0,
                reported_output_tokens: 0,
            })),
            shared_calls,
            worker_abort,
            abort_notify: Arc::new(tokio::sync::Notify::new()),
            first_error: Arc::new(Mutex::new(None)),
            cancelled,
            started,
        }
    }

    fn abort_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.abort_notify.notified()
    }

    fn check_active(&self) -> Result<(), TimelineError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
        }
        if self.worker_abort.load(Ordering::SeqCst) {
            return Err(self
                .first_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| TimelineError::new("timeline-failed", "Aborted.")));
        }
        Ok(())
    }

    fn fail_fast(&self, err: TimelineError) {
        {
            let mut slot = self.first_error.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none()
                || err.code == "timeline-cancelled" && self.cancelled.load(Ordering::SeqCst)
            {
                *slot = Some(err);
            }
        }
        self.worker_abort.store(true, Ordering::SeqCst);
        self.abort_notify.notify_waiters();
    }

    fn take_first_error(&self) -> Option<TimelineError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Some(TimelineError::new("timeline-cancelled", "Cancelled."));
        }
        self.first_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn calls(&self) -> usize {
        self.shared_calls.load(Ordering::SeqCst)
    }

    fn effective_input_tokens_for_error(&self) -> usize {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.effective_input_tokens_actual
            .saturating_add(s.input_tokens_in_flight)
    }

    fn snapshot_usage_json(&self) -> Value {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "calls": s.calls_reserved,
            "inputBytes": s.input_bytes_reserved,
            "outputTokens": s.output_tokens_actual,
            "effectiveInputTokens": s.effective_input_tokens_actual,
            "reportedInputTokens": s.reported_input_tokens,
            "reportedOutputTokens": s.reported_output_tokens,
        })
    }

    fn try_reserve(
        &self,
        stage: &'static str,
        input_bytes: usize,
        est_req_input_tokens: usize,
    ) -> Result<(UsageReservation, u64), TimelineError> {
        self.check_active()?;
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        if elapsed_ms >= JOB_MS {
            return Err(TimelineError::budget(
                "duration-ms",
                elapsed_ms as usize,
                JOB_MS as usize,
            ));
        }
        if input_bytes > REQUEST_BYTES {
            let kind = if stage == "extraction" {
                "request-bytes"
            } else {
                "consolidation-bytes"
            };
            return Err(TimelineError::budget(kind, input_bytes, REQUEST_BYTES));
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.check_active()?;
        if s.calls_reserved >= CALLS_LIMIT {
            return Err(TimelineError::budget(
                "call-count",
                s.calls_reserved.saturating_add(1),
                CALLS_LIMIT,
            ));
        }
        let next_input_bytes = s.input_bytes_reserved.saturating_add(input_bytes);
        if next_input_bytes > INPUT_BYTES {
            return Err(TimelineError::budget(
                "input-bytes",
                next_input_bytes,
                INPUT_BYTES,
            ));
        }
        let next_est_input_tokens = s
            .effective_input_tokens_actual
            .saturating_add(s.input_tokens_in_flight)
            .saturating_add(est_req_input_tokens);
        if next_est_input_tokens > INPUT_TOKENS {
            return Err(TimelineError::budget(
                "input-tokens",
                next_est_input_tokens,
                INPUT_TOKENS,
            ));
        }
        let reserved_output_ceiling = s
            .output_tokens_actual
            .saturating_add(s.output_tokens_in_flight_min);
        let remaining_output = OUTPUT_TOKENS.saturating_sub(reserved_output_ceiling);
        if remaining_output < MIN_OUTPUT_TOKENS_RESERVE {
            return Err(TimelineError::budget(
                "output-tokens",
                reserved_output_ceiling.saturating_add(MIN_OUTPUT_TOKENS_RESERVE),
                OUTPUT_TOKENS,
            ));
        }
        let output_limit = OUTPUT_PER_CALL.min(remaining_output);

        s.calls_reserved = s.calls_reserved.saturating_add(1);
        self.shared_calls.store(s.calls_reserved, Ordering::SeqCst);
        s.input_bytes_reserved = next_input_bytes;
        s.input_tokens_in_flight = s
            .input_tokens_in_flight
            .saturating_add(est_req_input_tokens);
        s.output_tokens_in_flight_min = s
            .output_tokens_in_flight_min
            .saturating_add(MIN_OUTPUT_TOKENS_RESERVE);

        Ok((
            UsageReservation {
                guard: self.clone(),
                est_req_input_tokens,
                output_limit,
                reconciled: false,
            },
            elapsed_ms,
        ))
    }
}

impl UsageReservation {
    fn release_in_flight_locked(&mut self, s: &mut SharedUsageState) {
        if !self.reconciled {
            self.reconciled = true;
            s.input_tokens_in_flight = s
                .input_tokens_in_flight
                .saturating_sub(self.est_req_input_tokens);
            s.output_tokens_in_flight_min = s
                .output_tokens_in_flight_min
                .saturating_sub(MIN_OUTPUT_TOKENS_RESERVE);
        }
    }

    fn reconcile(
        mut self,
        prompt_toks: usize,
        comp_toks: usize,
        text_owned: &str,
    ) -> Result<(), TimelineError> {
        let state_arc = Arc::clone(&self.guard.state);
        let mut s = state_arc.lock().unwrap_or_else(|e| e.into_inner());
        self.release_in_flight_locked(&mut s);
        if text_owned.len() > 160 * 1024 {
            return Err(TimelineError::new(
                "timeline-failed",
                "AI response exceeds output limit.",
            ));
        }
        if comp_toks > self.output_limit {
            return Err(TimelineError::budget(
                "output-tokens",
                comp_toks,
                self.output_limit,
            ));
        }
        let counted_output_tokens = if comp_toks > 0 {
            comp_toks
        } else {
            estimate_str_tokens(text_owned).clamp(1, self.output_limit)
        };
        s.output_tokens_actual = s.output_tokens_actual.saturating_add(counted_output_tokens);
        s.effective_input_tokens_actual = s
            .effective_input_tokens_actual
            .saturating_add(prompt_toks.max(self.est_req_input_tokens));
        s.reported_input_tokens = s.reported_input_tokens.saturating_add(prompt_toks);
        s.reported_output_tokens = s.reported_output_tokens.saturating_add(comp_toks);
        if s.output_tokens_actual > OUTPUT_TOKENS {
            return Err(TimelineError::budget(
                "output-tokens",
                s.output_tokens_actual,
                OUTPUT_TOKENS,
            ));
        }
        if s.effective_input_tokens_actual > INPUT_TOKENS {
            return Err(TimelineError::budget(
                "input-tokens",
                s.effective_input_tokens_actual,
                INPUT_TOKENS,
            ));
        }
        Ok(())
    }
}

impl Drop for UsageReservation {
    fn drop(&mut self) {
        if !self.reconciled {
            let state_arc = Arc::clone(&self.guard.state);
            let mut s = state_arc.lock().unwrap_or_else(|e| e.into_inner());
            self.release_in_flight_locked(&mut s);
        }
    }
}

async fn acquire_permit_or_abort<'a>(
    sem: &'a tokio::sync::Semaphore,
    notify: &tokio::sync::Notify,
    usage: &SharedUsageGuard,
) -> Result<tokio::sync::SemaphorePermit<'a>, TimelineError> {
    let cancel_notified = notify.notified();
    tokio::pin!(cancel_notified);
    cancel_notified.as_mut().enable();
    let abort_notified = usage.abort_notified();
    tokio::pin!(abort_notified);
    abort_notified.as_mut().enable();
    usage.check_active()?;
    let permit = tokio::select! {
        _ = &mut cancel_notified => {
            return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
        }
        _ = &mut abort_notified => {
            return Err(usage.check_active().err().unwrap_or_else(|| TimelineError::new("timeline-failed", "Aborted.")));
        }
        acquired = sem.acquire() => {
            acquired.map_err(|_| TimelineError::new("timeline-failed", "Timeline concurrency error."))?
        }
    };
    usage.check_active()?;
    Ok(permit)
}

#[allow(clippy::too_many_arguments)]
async fn run_guarded_model_call<T>(
    sem: &tokio::sync::Semaphore,
    client: &reqwest::Client,
    ai_cfg: &AiEndpointConfig,
    live_guard: &Arc<Mutex<LiveManifestGuard>>,
    entry: &ManifestEntry,
    notify: &Arc<tokio::sync::Notify>,
    usage: &SharedUsageGuard,
    stage: &'static str,
    build_msgs: impl Fn(bool, Option<&str>) -> Result<Vec<Value>, TimelineError>,
    validate_fn: impl Fn(Value) -> Result<T, &'static str>,
) -> Result<T, TimelineError> {
    let _permit = acquire_permit_or_abort(sem, notify, usage).await?;
    let res = call_model_with_retry(
        client,
        ai_cfg,
        live_guard,
        entry,
        notify,
        usage,
        stage,
        build_msgs,
        validate_fn,
    )
    .await;
    if let Err(ref err) = res {
        usage.fail_fast(err.clone());
    }
    res
}

#[allow(clippy::too_many_arguments)]
async fn call_model_with_retry<T>(
    client: &reqwest::Client,
    ai_cfg: &AiEndpointConfig,
    live_guard: &Arc<Mutex<LiveManifestGuard>>,
    entry: &ManifestEntry,
    notify: &Arc<tokio::sync::Notify>,
    usage: &SharedUsageGuard,
    stage: &'static str,
    build_msgs: impl Fn(bool, Option<&str>) -> Result<Vec<Value>, TimelineError>,
    validate_fn: impl Fn(Value) -> Result<T, &'static str>,
) -> Result<T, TimelineError> {
    let mut retry_cat: Option<&'static str> = None;
    for attempt in 0..2 {
        usage.check_active()?;
        {
            let lg_arc = Arc::clone(live_guard);
            let entry_clone = entry.clone();
            tokio::task::spawn_blocking(move || {
                let mut lg = lg_arc.lock().unwrap_or_else(|e| e.into_inner());
                lg.check_live(&entry_clone)
            })
            .await
            .map_err(|_| TimelineError::new("timeline-failed", "Live manifest check failed."))??;
        }

        let messages = build_msgs(attempt > 0, retry_cat)?;
        let input_bytes = serde_json::to_vec(&messages).map_or(0, |b| b.len());
        let est_req_input_tokens = estimate_messages_tokens(&messages);
        let (reservation, elapsed_ms) =
            usage.try_reserve(stage, input_bytes, est_req_input_tokens)?;
        let output_limit = reservation.output_limit;

        let is_chatgpt = ai_cfg.auth_mode == "chatgpt";
        let req_body = if is_chatgpt {
            let input: Vec<Value> = messages
                .iter()
                .map(|m| {
                    let role = match m.get("role").and_then(Value::as_str).unwrap_or("user") {
                        "system" => "developer",
                        other => other,
                    };
                    json!({
                        "role": role,
                        "content": m.get("content").cloned().unwrap_or_else(|| json!("")),
                    })
                })
                .collect();
            serde_json::to_vec(&json!({
                "model": ai_cfg.model,
                "store": false,
                "stream": true,
                "input": input,
            }))
            .unwrap_or_default()
        } else {
            serde_json::to_vec(&json!({
                "model": ai_cfg.model,
                "messages": messages,
                "temperature": 0.4,
                "stream": false,
                "max_tokens": output_limit,
            }))
            .unwrap_or_default()
        };
        let req_timeout = Duration::from_millis(REQUEST_MS.min(JOB_MS.saturating_sub(elapsed_ms)));
        let mut req_builder = client
            .post(&ai_cfg.base_url)
            .bearer_auth(&ai_cfg.api_key)
            .header("content-type", "application/json")
            .timeout(req_timeout);
        if is_chatgpt {
            req_builder = req_builder.header("accept", "text/event-stream, application/json");
        }
        let req_fut = req_builder.body(req_body).send();

        let cancel_notified = notify.notified();
        tokio::pin!(cancel_notified);
        cancel_notified.as_mut().enable();
        let abort_notified = usage.abort_notified();
        tokio::pin!(abort_notified);
        abort_notified.as_mut().enable();
        usage.check_active()?;
        let resp = tokio::select! {
            _ = &mut cancel_notified => {
                return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
            }
            _ = &mut abort_notified => {
                return Err(usage.check_active().err().unwrap_or_else(|| TimelineError::new("timeline-failed", "Aborted.")));
            }
            res = req_fut => {
                if usage.cancelled.load(Ordering::SeqCst) {
                    return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
                }
                res.map_err(|_| TimelineError::new("timeline-failed", "AI request failed."))?
            }
        };

        if !resp.status().is_success() {
            if matches!(resp.status().as_u16(), 400 | 413 | 422) {
                match read_timeline_bounded_bytes(resp, 8 * 1024, notify, usage).await {
                    Err(e) if e.code == "timeline-cancelled" => return Err(e),
                    Ok(err_bytes) if is_context_length_error(&err_bytes) => {
                        return Err(TimelineError::budget(
                            "input-tokens",
                            usage
                                .effective_input_tokens_for_error()
                                .max(INPUT_TOKENS + 1),
                            INPUT_TOKENS,
                        ));
                    }
                    _ => {}
                }
            }
            return Err(TimelineError::new("timeline-failed", "AI request failed."));
        }

        let max_wire_bytes = if is_chatgpt {
            2 * 1024 * 1024
        } else {
            160 * 1024
        };
        if resp
            .content_length()
            .is_some_and(|len| len > max_wire_bytes as u64)
        {
            return Err(TimelineError::new(
                "timeline-failed",
                "AI response exceeds output limit.",
            ));
        }

        let body_bytes = read_timeline_bounded_bytes(resp, max_wire_bytes, notify, usage).await?;

        let (text_owned, finish_reason, prompt_toks, comp_toks) = if is_chatgpt {
            parse_chatgpt_responses_body(&body_bytes)?
        } else {
            let payload: Value = serde_json::from_slice(&body_bytes)
                .map_err(|_| TimelineError::new("timeline-validation", "Invalid provider JSON."))?;
            let prompt_toks = payload["usage"]["prompt_tokens"]
                .as_u64()
                .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
            let comp_toks = payload["usage"]["completion_tokens"]
                .as_u64()
                .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
            let choice = &payload["choices"][0];
            let finish_reason = match choice["finish_reason"].as_str() {
                Some("stop") => "stop",
                Some("completed") => "completed",
                _ => "unknown",
            };
            let text = choice["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
            (text, finish_reason, prompt_toks, comp_toks)
        };
        reservation.reconcile(prompt_toks, comp_toks, &text_owned)?;

        let err_cat = if !matches!(finish_reason, "stop" | "completed") {
            Some("incomplete")
        } else {
            match parse_model_json(&text_owned) {
                Ok(parsed) => match validate_fn(parsed) {
                    Ok(valid) => return Ok(valid),
                    Err(c) => Some(c),
                },
                Err(_) => Some("parse"),
            }
        };

        if let Some(c) = err_cat {
            retry_cat = Some(c);
            if attempt == 1 {
                return Err(TimelineError::validation(stage, c, 2));
            }
        }
    }
    unreachable!("loop always returns within 2 attempts")
}

fn extract_responses_output_text(resp: &Value) -> String {
    if let Some(text) = resp.get("output_text").and_then(Value::as_str) {
        if !text.is_empty() {
            return text.to_string();
        }
    }
    let mut out = String::new();
    if let Some(items) = resp.get("output").and_then(Value::as_array) {
        for item in items {
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(kind, "output_text" | "text" | "") {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                }
            } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
    }
    out
}

fn parse_chatgpt_responses_body(
    body_bytes: &[u8],
) -> Result<(String, &'static str, usize, usize), TimelineError> {
    let raw = std::str::from_utf8(body_bytes)
        .map_err(|_| TimelineError::new("timeline-validation", "Invalid UTF-8 AI response."))?;
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') {
        let payload: Value = serde_json::from_str(trimmed)
            .map_err(|_| TimelineError::new("timeline-validation", "Invalid provider JSON."))?;
        let status = payload.get("status").and_then(Value::as_str);
        let has_error = payload.get("error").is_some_and(|v| !v.is_null());
        let text = extract_responses_output_text(&payload);
        let prompt_toks = payload["usage"]["input_tokens"].as_u64().unwrap_or(0) as usize;
        let comp_toks = payload["usage"]["output_tokens"].as_u64().unwrap_or(0) as usize;
        let finish_reason = if !has_error
            && (status == Some("completed") || (status.is_none() && !text.is_empty()))
        {
            "completed"
        } else {
            "incomplete"
        };
        return Ok((text, finish_reason, prompt_toks, comp_toks));
    }

    let mut delta_text = String::new();
    let mut completed_text = String::new();
    let mut seen_completed = false;
    let mut failed = false;
    let mut prompt_toks = 0usize;
    let mut comp_toks = 0usize;

    for raw_line in raw.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let data = rest.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    delta_text.push_str(d);
                }
            }
            "response.completed" => {
                let resp_obj = &ev["response"];
                if resp_obj.get("status").and_then(Value::as_str) == Some("completed")
                    && !resp_obj.get("error").is_some_and(|v| !v.is_null())
                {
                    seen_completed = true;
                    prompt_toks = resp_obj["usage"]["input_tokens"]
                        .as_u64()
                        .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
                    comp_toks = resp_obj["usage"]["output_tokens"]
                        .as_u64()
                        .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
                    completed_text = extract_responses_output_text(resp_obj);
                } else {
                    failed = true;
                }
            }
            "response.incomplete" | "response.failed" | "response.refusal.delta" | "error" => {
                failed = true;
            }
            _ => {}
        }
    }

    let text = if !delta_text.is_empty() {
        delta_text
    } else {
        completed_text
    };
    let finish_reason = if seen_completed && !failed {
        "completed"
    } else {
        "incomplete"
    };
    Ok((text, finish_reason, prompt_toks, comp_toks))
}

pub fn handle_cancel(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(obj, &["jobId"], &["jobId"])?;
    let job_id = validate_token_str(obj.get("jobId"))?;
    let st = state_for_profile(host.profile_dir())?;
    let lock = st.lock().unwrap_or_else(|e| e.into_inner());
    let Some(job) = lock.jobs.get(&job_id) else {
        return Err(TimelineError::new(
            "timeline-not-found",
            "Timeline job was not found.",
        ));
    };
    job.cancelled.store(true, Ordering::SeqCst);
    job.notify.notify_waiters();
    Ok(json!({ "cancelled": true }))
}

pub fn handle_list(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(obj, &[], &[])?;
    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let engine = storage_engine(host);
    let cancel = host.request_cancel_token();
    with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, list_timelines)
}

pub fn handle_get(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(obj, &["id"], &["id"])?;
    let id = validate_token_str(obj.get("id"))?;
    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let engine = storage_engine(host);
    let cancel = host.request_cancel_token();
    let (doc, rev) = with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, |conn| {
        get_timeline(conn, &id)
    })?;
    Ok(json!({ "document": doc, "revision": rev }))
}

pub fn handle_delete(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(obj, &["id"], &["id"])?;
    let id = validate_token_str(obj.get("id"))?;
    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?
        .to_path_buf();
    let engine = storage_engine(host);
    let st = state_for_profile(Some(&profile_dir))?;
    let st_del = Arc::clone(&st);
    let profile_dir_del = profile_dir.clone();
    let deleted_digest = with_timeline_db_write(
        engine.as_deref(),
        &profile_dir,
        WritePriority::Foreground,
        move |conn| {
            ensure_timeline_db_migrated(conn, &profile_dir_del, &st_del)?;
            let digest: Option<String> = if table_exists(conn, "timelines") {
                conn.query_row(
                    "SELECT digest FROM main.timelines WHERE id COLLATE BINARY = ?1",
                    [id.as_str()],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            } else {
                None
            };
            delete_timeline(conn, &id)?;
            Ok(digest)
        },
    )?;
    if let Some(digest) = deleted_digest {
        let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
        lock.result_cache.invalidate_digest(&digest);
    }
    Ok(json!({ "deleted": true }))
}

pub fn handle_export(host: &mut dyn SpokeHost, payload: &Value) -> Result<Value, TimelineError> {
    drain_progress_events(host);
    let obj = payload
        .as_object()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid request."))?;
    check_allowed_keys(
        obj,
        &[
            "id",
            "revision",
            "format",
            "confirmed",
            "targetPath",
            "path",
        ],
        &["id", "revision", "format", "confirmed"],
    )?;
    if host.window() == Window::Reader
        && (obj.contains_key("targetPath") || obj.contains_key("path"))
        && !host.timeline_export_shell_authorized()
    {
        return Err(TimelineError::new(
            "invalid",
            "Timeline export path requires a shell save dialog.",
        ));
    }
    let id = validate_token_str(obj.get("id"))?;
    let rev = obj["revision"]
        .as_i64()
        .ok_or_else(|| TimelineError::new("timeline-input", "Invalid revision."))?;
    let format = obj["format"]
        .as_str()
        .filter(|f| matches!(*f, "json" | "markdown" | "html" | "pdf"))
        .ok_or_else(|| TimelineError::new("timeline-input", "Unsupported export format."))?;
    if obj["confirmed"].as_bool() != Some(true) {
        return Err(TimelineError::new(
            "timeline-input",
            "Export confirmation is required.",
        ));
    }

    let profile_dir = host
        .profile_dir()
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let engine = storage_engine(host);
    let cancel = host.request_cancel_token();
    let (doc, current_rev) =
        with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, |conn| {
            get_timeline(conn, &id)
        })?;
    if current_rev != rev {
        return Err(TimelineError::new(
            "timeline-revision",
            "Timeline revision changed.",
        ));
    }

    let (ext, bytes): (&str, Vec<u8>) = match format {
        "json" => (
            "json",
            export_json(&doc)
                .map_err(|c| TimelineError::new(c, "Timeline JSON export failed."))?
                .into_bytes(),
        ),
        "markdown" => (
            "md",
            export_markdown(&doc)
                .map_err(|c| TimelineError::new(c, "Timeline Markdown export failed."))?
                .into_bytes(),
        ),
        "html" => (
            "html",
            export_html(&doc)
                .map_err(|c| TimelineError::new(c, "Timeline HTML export failed."))?
                .into_bytes(),
        ),
        "pdf" => (
            "pdf",
            export_pdf_bytes(&doc)
                .map_err(|c| TimelineError::new(c, "Timeline PDF export failed."))?,
        ),
        _ => unreachable!(),
    };

    if let Some(target_str) = obj
        .get("targetPath")
        .or_else(|| obj.get("path"))
        .and_then(Value::as_str)
    {
        let dest = PathBuf::from(target_str);
        let written = write_atomic_nofollow(&dest, &bytes)
            .map_err(|_| TimelineError::new("timeline-failed", "Failed to write exported file."))?;
        let (_, latest_rev) =
            with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, |conn| {
                get_timeline(conn, &id)
            })?;
        if latest_rev != rev {
            return Err(TimelineError::new(
                "timeline-revision",
                "Timeline revision changed.",
            ));
        }
        return Ok(json!({ "saved": true, "path": written }));
    }

    let filename = format!(
        "timeline-{}.{ext}",
        doc["timeline_id"].as_str().unwrap_or(&id)
    );
    let mut out = json!({
        "saved": false,
        "filename": filename,
    });
    if format != "pdf" {
        out["content"] = Value::String(String::from_utf8_lossy(&bytes).into_owned());
    } else {
        out["byteLength"] = json!(bytes.len());
    }
    let _ = is_valid_uuid;
    Ok(out)
}

#[cfg(test)]
pub(crate) struct TestLiveGuard {
    guard: LiveManifestGuard,
    entry: ManifestEntry,
}

#[cfg(test)]
impl TestLiveGuard {
    pub(crate) fn open(profile_dir: &Path, token: &str) -> Option<Self> {
        let st = state_for_profile(Some(profile_dir)).ok()?;
        let entry = st.lock().ok()?.manifests.get(token)?.clone();
        let guard = LiveManifestGuard::new(profile_dir, &entry).ok()?;
        Some(Self { guard, entry })
    }

    pub(crate) fn record_count(&self) -> usize {
        self.entry.records.len()
    }

    pub(crate) fn check_live(&mut self) -> Result<(), TimelineError> {
        self.guard.check_live(&self.entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_store::open_timeline_db;
    use rusqlite::params;
    use std::sync::atomic::AtomicU64;

    static SVC_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestProfile(PathBuf);
    impl TestProfile {
        fn new() -> Self {
            let seq = SVC_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("morrow-sf3-svc-{}-{seq}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(std::fs::canonicalize(&dir).unwrap_or(dir))
        }
    }
    impl Drop for TestProfile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct StubHost {
        profile: PathBuf,
    }
    impl SpokeHost for StubHost {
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
    }

    #[test]
    fn timeline_search_and_prepare_with_fts_hit_5000th_message_and_hydrate_body() {
        let profile = TestProfile::new();
        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "baseUrl": "http://127.0.0.1:9/v1",
                "model": "synthetic-timeline-1",
                "apiKey": "synthetic-key-0001",
                "authMode": "api_key"
            }))
            .unwrap(),
        )
        .unwrap();

        let db_path = profile.0.join("mail.sqlite");
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             CREATE INDEX messages_folder_page ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);
             CREATE INDEX messages_global_page ON messages(list_sort_ts DESC, id DESC);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             CREATE INDEX message_fts_message ON message_fts(message_id);",
        )
        .unwrap();
        let big_html = format!("<div>{}</div>", "x".repeat(40 * 1024));
        let tx = conn.transaction().unwrap();
        {
            let mut ins_msg = tx
                .prepare(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, html_body, text_body, body_complete, date_source, from_display_name, from_address)
                     VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?3, ?4, 'snippet', ?5, '[\"owner@example.invalid\"]', '[]', ?6, ?7, ?8, ?9, 1, 'header', ?10, ?11)",
                )
                .unwrap();
            let mut ins_fts = tx
                .prepare("INSERT INTO message_fts (term, message_id, field) VALUES (?1, ?2, ?3)")
                .unwrap();
            for i in 0..10_000_i64 {
                let id = format!("m-{i:05}");
                let ts = 1_700_000_000_000_i64 + i * 1000;
                let date_iso = format!(
                    "2026-01-01T{:02}:{:02}:{:02}Z",
                    (i / 3600) % 24,
                    (i / 60) % 60,
                    i % 60
                );
                let is_target = i == 5_000;
                let subj = if is_target {
                    "Case Zenith Milestone 5000"
                } else {
                    "Routine status update"
                };
                let text = if is_target {
                    "Full archived body for zenith milestone 5000."
                } else {
                    "Routine body."
                };
                let from_addr = if is_target {
                    "Alice5000 <alice5000@example.invalid>"
                } else {
                    "Sender <sender@example.invalid>"
                };
                ins_msg
                    .execute(params![
                        id,
                        i + 1,
                        format!("th-{i}"),
                        subj,
                        from_addr,
                        date_iso,
                        ts,
                        big_html,
                        text,
                        "Alice",
                        "alice@example.invalid"
                    ])
                    .unwrap();
                if is_target {
                    ins_fts.execute(params!["zenith", id, "subject"]).unwrap();
                    ins_fts.execute(params!["milestone", id, "body"]).unwrap();
                } else {
                    ins_fts.execute(params!["routine", id, "subject"]).unwrap();
                }
            }
        }
        tx.commit().unwrap();
        drop(conn);

        let mut host = StubHost {
            profile: profile.0.clone(),
        };
        let ctx = handle_prepare(
            &mut host,
            &json!({
                "contextOnly": true,
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-09999" }], "expandThreads": false },
                "options": { "title": "Ctx", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let tok = ctx["manifestToken"].as_str().unwrap().to_string();

        let t0 = Instant::now();
        let search_res = handle_search(
            &mut host,
            &json!({ "manifestToken": &tok, "query": "zenith" }),
        )
        .unwrap();
        let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "AFTER timeline:search IPC: matched={} elapsed_ms={dt_ms:.3}",
            search_res["matched"]
        );
        assert_eq!(search_res["matched"], 1);
        assert_eq!(search_res["messages"][0]["messageId"], "m-05000");
        assert!(
            dt_ms < 250.0,
            "expected timeline:search well under CI bound, got {dt_ms:.3} ms"
        );

        // Ensure timeline:prepare with selection.search (expandThreads: false) still hydrates full body via message_by_id.
        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "search": { "query": "zenith", "accountId": "acct-1" }, "expandThreads": false },
                "options": { "title": "Zenith Prep", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(prep["missingBodies"], 0);
        assert_eq!(
            prep["processing"]["messages"][0]["bodyBytes"]
                .as_u64()
                .unwrap(),
            "Full archived body for zenith milestone 5000.".len() as u64
        );
        let prep_tok = prep["manifestToken"].as_str().unwrap().to_string();
        let src = handle_source(
            &mut host,
            &json!({ "manifestToken": &prep_tok, "messageId": "m-05000" }),
        )
        .unwrap();
        assert!(src["text"]
            .as_str()
            .unwrap()
            .contains("Full archived body for zenith milestone 5000."));
    }

    struct SecretMapHost {
        profile: PathBuf,
        secrets: HashMap<String, String>,
        events: Vec<(String, Value)>,
    }
    impl SpokeHost for SecretMapHost {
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
            self.events.push((channel.to_string(), payload));
        }
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.get(account).cloned())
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
    fn parse_chatgpt_responses_body_handles_sse_and_fails_closed() {
        let sse_ok = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"events\\\":[\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"]}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":8}}}\n\n"
        );
        let (txt, reason, in_tok, out_tok) =
            parse_chatgpt_responses_body(sse_ok.as_bytes()).unwrap();
        assert_eq!(txt, "{\"events\":[]}");
        assert_eq!(reason, "completed");
        assert_eq!(in_tok, 12);
        assert_eq!(out_tok, 8);

        let sse_truncated = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
        let (_, reason_trunc, _, _) =
            parse_chatgpt_responses_body(sse_truncated.as_bytes()).unwrap();
        assert_eq!(reason_trunc, "incomplete");

        let sse_refusal = concat!(
            "data: {\"type\":\"response.refusal.delta\",\"delta\":\"no\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
        );
        let (_, reason_refusal, _, _) =
            parse_chatgpt_responses_body(sse_refusal.as_bytes()).unwrap();
        assert_eq!(reason_refusal, "incomplete");
    }

    #[test]
    fn chatgpt_oauth_timeline_prepare_and_generate_uses_responses_sse_and_bearer_token() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx_req, rx_req) = std::sync::mpsc::channel::<(String, Value)>();

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = vec![0u8; 64 * 1024];
                let mut filled = 0usize;
                let mut body_start = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut buf[filled..]).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    filled += n;
                    if body_start.is_none() {
                        if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdrs = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdrs.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            body_start = Some(pos + 4);
                        }
                    }
                    if let Some(bs) = body_start {
                        if filled >= bs + content_len {
                            break;
                        }
                    }
                }
                let bs = body_start.unwrap_or(filled);
                let head = String::from_utf8_lossy(&buf[..bs]).to_string();
                let req_json: Value =
                    serde_json::from_slice(&buf[bs..bs + content_len]).unwrap_or(json!({}));
                let _ = tx_req.send((head, req_json.clone()));

                let content_str = req_json["input"]
                    .as_array()
                    .and_then(|arr| arr.last())
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut source_tok = String::new();
                if let Some(idx) = content_str.find("\"source_token\"") {
                    let rest = &content_str[idx + "\"source_token\"".len()..];
                    if let Some(q1) = rest.find('"') {
                        let after = &rest[q1 + 1..];
                        if let Some(q2) = after.find('"') {
                            source_tok = after[..q2].to_string();
                        }
                    }
                }
                if source_tok.is_empty() {
                    source_tok = "m-oauth-1".into();
                }
                let model_json = json!({
                    "events": [{
                        "source_token": source_tok,
                        "summary": "Confirmed schedule update via ChatGPT OAuth SSE stream.",
                        "open_actions": [],
                        "unclear": []
                    }]
                })
                .to_string();
                let delta_event = json!({
                    "type": "response.output_text.delta",
                    "delta": model_json
                })
                .to_string();
                let completed_event = json!({
                    "type": "response.completed",
                    "response": {
                        "status": "completed",
                        "usage": { "input_tokens": 30, "output_tokens": 25 }
                    }
                })
                .to_string();
                let sse_body = format!(
                    "event: response.output_text.delta\ndata: {delta_event}\n\nevent: response.completed\ndata: {completed_event}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse_body.len(),
                    sse_body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let profile = TestProfile::new();
        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5.4",
                "chatgptEndpoint": format!("http://{addr}/v1/responses")
            }))
            .unwrap(),
        )
        .unwrap();

        let db_path = profile.0.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                 from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete,
                 date_source, from_display_name, from_address
             ) VALUES (
                 'm-oauth-1', 'acct-1', 'INBOX', 1, 1, 'th-oauth-1', 'OAuth Timeline Check',
                 'Check timeline SSE.', 'Alice <alice@example.invalid>', '[\"owner@example.invalid\"]',
                 '[]', '2026-06-01T10:00:00Z', 1780308000000,
                 'Confirmed schedule update for June 5, 2026.', 1, 'header', 'Alice', 'alice@example.invalid'
             );",
        )
        .unwrap();
        drop(conn);

        let mut secrets = HashMap::new();
        secrets.insert(
            "ai:chatgpt_credentials".to_string(),
            json!({
                "version": 1,
                "activeId": "reg-1",
                "registrations": [{
                    "id": "reg-1",
                    "email": "leo@example.invalid",
                    "connected": true,
                    "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                    "accessToken": "synthetic-chatgpt-bearer",
                    "expiresAt": "2099-01-01T00:00:00Z"
                }]
            })
            .to_string(),
        );
        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets,
            events: Vec::new(),
        };

        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-oauth-1" }], "expandThreads": false },
                "options": { "title": "OAuth Timeline", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(prep["allowed"], true);
        assert_eq!(prep["model"], "gpt-5.4");
        assert!(prep["provider"].as_str().unwrap_or("").contains("ChatGPT"));

        let gen = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep["manifestToken"],
                "optionsDigest": prep["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true,
            }),
        )
        .unwrap();
        let job_id = gen["jobId"].as_str().unwrap().to_string();
        let mut final_job = Value::Null;
        for _ in 0..100 {
            let _ = handle_list(&mut host, &json!({})).unwrap();
            if let Some((_, ev)) = host.events.iter().rev().find(|(ch, ev)| {
                ch == "timeline:progress"
                    && ev.get("jobId").and_then(Value::as_str) == Some(job_id.as_str())
                    && matches!(
                        ev.get("phase").and_then(Value::as_str),
                        Some("completed" | "failed" | "cancelled")
                    )
            }) {
                final_job = ev.clone();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(final_job["phase"], "completed", "job={final_job}");

        let (head, body) = rx_req.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.starts_with("POST /v1/responses "));
        assert!(head
            .to_ascii_lowercase()
            .contains("authorization: bearer synthetic-chatgpt-bearer"));
        assert!(head
            .to_ascii_lowercase()
            .contains("accept: text/event-stream"));
        assert_eq!(body["model"], "gpt-5.4");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert!(body.get("messages").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["input"][0]["role"], "developer");

        let _ = server.join();
    }

    #[test]
    fn handle_generate_namespace_failure_does_not_leak_timeline_busy_lock() {
        let profile = TestProfile::new();
        let db_path = profile.0.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                 from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete,
                 date_source, from_display_name, from_address
             ) VALUES (
                 'm-ns-1', 'acct-1', 'INBOX', 1, 1, 'th-ns-1', 'Namespace lock check',
                 'Snippet.', 'Alice <alice@example.invalid>', '[\"owner@example.invalid\"]',
                 '[]', '2026-06-01T10:00:00Z', 1780308000000,
                 'Body for namespace failure test.', 1, 'header', 'Alice', 'alice@example.invalid'
             );",
        )
        .unwrap();
        drop(conn);

        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": "http://127.0.0.1:9/v1",
                "model": "synthetic-model",
                "apiKey": "sk-synthetic"
            }))
            .unwrap(),
        )
        .unwrap();

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };

        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-ns-1" }], "expandThreads": false },
                "options": { "title": "Namespace Lock", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();

        // Force plan_chunks(&entry.sources, ...) inside handle_generate to return Err("timeline-partial").
        {
            let st = state_for_profile(Some(&profile.0)).unwrap();
            let mut lock = st.lock().unwrap();
            let entry = lock
                .manifests
                .get_mut(prep["manifestToken"].as_str().unwrap())
                .unwrap();
            entry.sources[0].text.clear();
            entry.sources[0].extraction_text = Some(String::new());
        }

        let err1 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep["manifestToken"],
                "optionsDigest": prep["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true,
            }),
        )
        .unwrap_err();
        assert_eq!(err1.code, "timeline-partial");

        // Second attempt with a valid manifest must NOT be trapped in "timeline-busy".
        let prep2 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-ns-1" }], "expandThreads": false },
                "options": { "title": "Namespace Lock 2", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let err2 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep2["manifestToken"],
                "optionsDigest": prep2["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true,
            }),
        );
        if let Err(ref e) = err2 {
            assert_ne!(
                e.code, "timeline-busy",
                "handle_generate leaked lock.jobs after early error: {:?}",
                e.code
            );
        }
    }

    #[test]
    fn timeline_model_response_streams_and_aborts_early_above_wire_limit() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let streamed_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let streamed_ref = Arc::clone(&streamed_bytes);

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 16 * 1024];
                let _ = stream.read(&mut req_buf);
                let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if stream.write_all(header.as_bytes()).is_err() {
                    return;
                }
                let chunk_payload = vec![b'x'; 32 * 1024];
                let chunk_frame = format!("{:x}\r\n", chunk_payload.len());
                // Attempt to stream 2 MiB (well over 160 KiB non-chatgpt wire cap) slowly enough to observe early disconnect.
                for _ in 0..64 {
                    if stream.write_all(chunk_frame.as_bytes()).is_err()
                        || stream.write_all(&chunk_payload).is_err()
                        || stream.write_all(b"\r\n").is_err()
                    {
                        break;
                    }
                    streamed_ref.fetch_add(chunk_payload.len(), Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = stream.write_all(b"0\r\n\r\n");
            }
        });

        let profile = TestProfile::new();
        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": format!("http://{addr}/v1"),
                "model": "synthetic-model",
                "apiKey": "sk-synthetic"
            }))
            .unwrap(),
        )
        .unwrap();
        let db_path = profile.0.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                 from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete,
                 date_source, from_display_name, from_address
             ) VALUES (
                 'm-wire-1', 'acct-1', 'INBOX', 1, 1, 'th-wire-1', 'Wire cap test',
                 'Snippet.', 'Alice <alice@example.invalid>', '[\"owner@example.invalid\"]',
                 '[]', '2026-06-01T10:00:00Z', 1780308000000,
                 'Body for wire cap test.', 1, 'header', 'Alice', 'alice@example.invalid'
             );",
        )
        .unwrap();
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-wire-1" }], "expandThreads": false },
                "options": { "title": "Wire Cap", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep["manifestToken"],
                "optionsDigest": prep["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true,
            }),
        )
        .unwrap();
        let job_id = gen["jobId"].as_str().unwrap().to_string();
        let mut final_job = Value::Null;
        for _ in 0..200 {
            let _ = handle_list(&mut host, &json!({})).unwrap();
            if let Some((_, ev)) = host.events.iter().rev().find(|(ch, ev)| {
                ch == "timeline:progress"
                    && ev.get("jobId").and_then(Value::as_str) == Some(job_id.as_str())
                    && matches!(
                        ev.get("phase").and_then(Value::as_str),
                        Some("completed" | "failed" | "cancelled")
                    )
            }) {
                final_job = ev.clone();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = server.join();
        assert_eq!(final_job["phase"], "failed", "job={final_job}");
        assert!(
            streamed_bytes.load(Ordering::SeqCst) < 512 * 1024,
            "timeline-ai-core buffered {} bytes instead of aborting above 160 KiB cap",
            streamed_bytes.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn huge_prompt_tokens_fail_budget_without_overflow_or_busy_wedge() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let req_seq = Arc::new(AtomicUsize::new(0));
        let req_seq_bg = Arc::clone(&req_seq);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut req_buf = [0u8; 32 * 1024];
                        let _ = stream.read(&mut req_buf);
                        let idx = req_seq_bg.fetch_add(1, Ordering::SeqCst);
                        // Call 0 returns ungrounded/invalid JSON with prompt_tokens=100 so retry runs;
                        // Call 1 returns prompt_tokens=u64::MAX (overflow hazard when added to 100!).
                        let body = if idx == 0 {
                            json!({
                                "choices": [{ "finish_reason": "stop", "message": { "content": "not json" } }],
                                "usage": { "prompt_tokens": 100u64, "completion_tokens": 50u64 }
                            })
                        } else {
                            json!({
                                "choices": [{ "finish_reason": "stop", "message": { "content": "{\"events\":[]}" } }],
                                "usage": { "prompt_tokens": u64::MAX, "completion_tokens": 10u64 }
                            })
                        }
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let profile = TestProfile::new();
        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": format!("http://{addr}/v1"),
                "model": "synthetic-model",
                "apiKey": "sk-synthetic"
            }))
            .unwrap(),
        )
        .unwrap();
        let db_path = profile.0.join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                 from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete,
                 date_source, from_display_name, from_address
             ) VALUES (
                 'm-tok-1', 'acct-1', 'INBOX', 1, 1, 'th-tok-1', 'Token overflow test',
                 'Snippet.', 'Alice <alice@example.invalid>', '[\"owner@example.invalid\"]',
                 '[]', '2026-06-01T10:00:00Z', 1780308000000,
                 'Body for token overflow test.', 1, 'header', 'Alice', 'alice@example.invalid'
             );",
        )
        .unwrap();
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-tok-1" }], "expandThreads": false },
                "options": { "title": "Token Overflow", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep["manifestToken"],
                "optionsDigest": prep["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true,
            }),
        )
        .unwrap();
        let job_id = gen["jobId"].as_str().unwrap().to_string();
        let mut final_job = Value::Null;
        for _ in 0..200 {
            let _ = handle_list(&mut host, &json!({})).unwrap();
            if let Some((_, ev)) = host.events.iter().rev().find(|(ch, ev)| {
                ch == "timeline:progress"
                    && ev.get("jobId").and_then(Value::as_str) == Some(job_id.as_str())
                    && matches!(
                        ev.get("phase").and_then(Value::as_str),
                        Some("completed" | "failed" | "cancelled")
                    )
            }) {
                final_job = ev.clone();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
        assert_eq!(final_job["phase"], "failed", "job={final_job}");
        assert_eq!(final_job["code"], "timeline-budget", "job={final_job}");
        assert_eq!(final_job["budget"]["kind"], "input-tokens", "job={final_job}");

        // Must NOT wedge timeline-busy after budget failure.
        let prep2 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-tok-1" }], "expandThreads": false },
                "options": { "title": "Token Overflow 2", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen2 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep2["manifestToken"],
                "optionsDigest": prep2["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true,
            }),
        );
        assert!(gen2.is_ok(), "subsequent generate must not wedge on timeline-busy: {gen2:?}");
        let job2 = gen2.unwrap()["jobId"].as_str().unwrap().to_string();
        for _ in 0..100 {
            let _ = handle_list(&mut host, &json!({})).unwrap();
            if host.events.iter().any(|(ch, ev)| {
                ch == "timeline:progress"
                    && ev.get("jobId").and_then(Value::as_str) == Some(job2.as_str())
                    && matches!(
                        ev.get("phase").and_then(Value::as_str),
                        Some("completed" | "failed" | "cancelled")
                    )
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn active_job_guard_clears_jobs_and_emits_failed_on_worker_panic() {
        let profile = TestProfile::new();
        drop(Connection::open(profile.0.join("mail.sqlite")).unwrap());
        let conn = open_timeline_db(&profile.0).unwrap();
        let st = state_for_profile(Some(&profile.0)).unwrap();
        let job_id = "job-panic-raii-1".to_owned();
        let manifest_token = "tok-panic-raii-1".to_owned();
        start_job(&conn, &job_id, 1, "2026-12-14T00:00:00Z").unwrap();
        {
            let mut lock = st.lock().unwrap();
            lock.jobs.insert(
                job_id.clone(),
                ActiveJob {
                    manifest_token: manifest_token.clone(),
                    cancelled: Arc::new(AtomicBool::new(false)),
                    notify: Arc::new(tokio::sync::Notify::new()),
                },
            );
        }
        let events_buf = {
            let lock = st.lock().unwrap();
            Arc::clone(&lock.pending_events)
        };
        let st_bg = Arc::clone(&st);
        let profile_bg = profile.0.clone();
        let job_bg = job_id.clone();
        let tok_bg = manifest_token.clone();
        let events_bg = Arc::clone(&events_buf);

        let handle = std::thread::spawn(move || {
            let _guard = ActiveJobGuard {
                profile_dir: profile_bg,
                engine: None,
                st: st_bg,
                manifest_token: tok_bg,
                job_id: job_bg,
                async_sink: None,
                events_buf: events_bg,
                calls: 2,
                live_calls: Arc::new(AtomicUsize::new(0)),
                finished: false,
            };
            panic!("simulated worker panic before finish");
        });
        assert!(handle.join().is_err());

        {
            let lock = st.lock().unwrap();
            assert!(
                !lock.jobs.contains_key(&job_id),
                "ActiveJobGuard drop must remove panicked job from lock.jobs"
            );
        }
        let state_row: String = conn
            .query_row(
                "SELECT state FROM main.timeline_jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_row, "failed");
        let events = events_buf.lock().unwrap();
        assert!(events.iter().any(|ev| {
            ev.get("jobId").and_then(Value::as_str) == Some("job-panic-raii-1")
                && ev.get("phase").and_then(Value::as_str) == Some("failed")
                && ev.get("code").and_then(Value::as_str) == Some("timeline-failed")
                && ev.get("calls").and_then(Value::as_u64) == Some(2)
        }));
    }

    #[test]
    fn r11_replaced_and_finished_manifests_do_not_exhaust_max_manifests_or_block_multi_account_source() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut raw = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let header_end = loop {
                            let n = stream.read(&mut chunk).unwrap_or(0);
                            if n == 0 {
                                break None;
                            }
                            raw.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                        };
                        let body_slice = if let Some(h_end) = header_end {
                            let hdr = String::from_utf8_lossy(&raw[..h_end]).to_string();
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.trim()
                                        .eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            while raw.len() < h_end + cl {
                                let n = stream.read(&mut chunk).unwrap_or(0);
                                if n == 0 {
                                    break;
                                }
                                raw.extend_from_slice(&chunk[..n]);
                            }
                            &raw[h_end..raw.len().min(h_end + cl)]
                        } else {
                            &[]
                        };
                        let req_json: Value =
                            serde_json::from_slice(body_slice).unwrap_or(json!({}));
                        let user_str = req_json["messages"]
                            .as_array()
                            .and_then(|arr| arr.last())
                            .and_then(|m| m["content"].as_str())
                            .unwrap_or("{}");
                        let user_val: Value = serde_json::from_str(user_str).unwrap_or(json!({}));
                        let tokens: Vec<String> = user_val["emails"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|e| e.get("source_token").and_then(Value::as_str).map(ToOwned::to_owned))
                            .collect();
                        let items: Vec<Value> = tokens
                            .into_iter()
                            .map(|tok| {
                                json!({
                                    "source_token": tok,
                                    "summary": "Confirmed milestone update.",
                                    "open_actions": [],
                                    "unclear": []
                                })
                            })
                            .collect();
                        let body = json!({
                            "choices": [{ "finish_reason": "stop", "message": { "content": json!({ "items": items }).to_string() } }],
                            "usage": { "prompt_tokens": 20u64, "completion_tokens": 10u64 }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let profile = TestProfile::new();
        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": format!("http://{addr}/v1"),
                "model": "synthetic-model",
                "apiKey": "sk-synthetic"
            }))
            .unwrap(),
        )
        .unwrap();
        let conn = Connection::open(profile.0.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES
               ('acct-1', 'a1@example.com', 1000),
               ('acct-2', 'a2@example.com', 1000),
               ('acct-3', 'a3@example.com', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                 from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete,
                 date_source, from_display_name, from_address
             ) VALUES
               ('m1', 'acct-1', 'INBOX', 1, 1, 'th-1', 'Acct 1', 'S1', 'Alice <a1@example.com>', '[]', '[]', '2026-06-01T10:00:00Z', 1000, 'Body from account 1.', 1, 'header', 'Alice', 'a1@example.com'),
               ('m1-other', 'acct-1', 'INBOX', 2, 1, 'th-1b', 'Acct 1 Unselected', 'S1b', 'Alice <a1@example.com>', '[]', '[]', '2026-06-01T11:00:00Z', 1100, 'Unselected body.', 1, 'header', 'Alice', 'a1@example.com'),
               ('m2', 'acct-2', 'INBOX', 1, 1, 'th-2', 'Acct 2', 'S2', 'Bob <a2@example.com>', '[]', '[]', '2026-06-02T10:00:00Z', 2000, 'Body from account 2.', 1, 'header', 'Bob', 'a2@example.com'),
               ('m3', 'acct-3', 'INBOX', 1, 1, 'th-3', 'Acct 3', 'S3', 'Carol <a3@example.com>', '[]', '[]', '2026-06-03T10:00:00Z', 3000, 'Secret from account 3.', 1, 'header', 'Carol', 'a3@example.com');",
        )
        .unwrap();
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };

        // Bug 5: Multi-account prepare followed by timeline:source succeeds for selected accounts/messages and rejects outside scope.
        let multi_prep = handle_prepare(
            &mut host,
            &json!({
                "selection": {
                    "messages": [
                        { "accountId": "acct-1", "messageId": "m1" },
                        { "accountId": "acct-2", "messageId": "m2" }
                    ],
                    "expandThreads": false
                },
                "options": { "title": "Multi Account", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let mut prev_tok = multi_prep["manifestToken"].as_str().unwrap().to_string();

        let src_m1 = handle_source(
            &mut host,
            &json!({ "manifestToken": &prev_tok, "messageId": "m1" }),
        )
        .unwrap();
        assert_eq!(src_m1["text"], "Body from account 1.");

        let src_m2 = handle_source(
            &mut host,
            &json!({ "manifestToken": &prev_tok, "messageId": "m2" }),
        )
        .unwrap();
        assert_eq!(src_m2["text"], "Body from account 2.");

        let err_m3 = handle_source(
            &mut host,
            &json!({ "manifestToken": &prev_tok, "messageId": "m3" }),
        )
        .unwrap_err();
        assert_eq!(err_m3.code, "timeline-source-changed");

        let err_unselected = handle_source(
            &mut host,
            &json!({ "manifestToken": &prev_tok, "messageId": "m1-other" }),
        )
        .unwrap_err();
        assert_eq!(err_unselected.code, "timeline-source-changed");

        // Bug 4a: Passing previous manifestToken across > MAX_MANIFESTS (12) prepares replaces old entry cleanly.
        for idx in 0..12 {
            let next_prep = handle_prepare(
                &mut host,
                &json!({
                    "manifestToken": &prev_tok,
                    "selection": {
                        "messages": [
                            { "accountId": "acct-1", "messageId": "m1" },
                            { "accountId": "acct-2", "messageId": "m2" }
                        ],
                        "expandThreads": false
                    },
                    "options": {
                        "title": "Multi Account",
                        "language": "en",
                        "displayTimezone": "UTC",
                        "keywords": format!("kw-{idx}")
                    }
                }),
            )
            .unwrap();
            let old_tok = std::mem::replace(
                &mut prev_tok,
                next_prep["manifestToken"].as_str().unwrap().to_string(),
            );
            assert!(
                handle_check(&mut host, &json!({ "manifestToken": old_tok })).is_err(),
                "replaced manifest token must be evicted"
            );
        }

        // Bug 4b: Running 10 consecutive prepare+generate cycles without prev_tok keeps finished consumed
        // manifests valid for timeline:check / retry prepare, rejects generate replay, and evicts idle
        // consumed manifests oldest-first when hitting MAX_MANIFESTS (without evicting unconsumed/active ones).
        let mut round_tokens: Vec<String> = Vec::with_capacity(10);
        for round in 0..10 {
            let req = json!({
                "selection": {
                    "messages": [
                        { "accountId": "acct-1", "messageId": "m1" },
                        { "accountId": "acct-2", "messageId": "m2" }
                    ],
                    "expandThreads": false
                },
                "options": {
                    "title": format!("Round {round}"),
                    "language": "en",
                    "displayTimezone": "UTC"
                }
            });
            let prep = handle_prepare(&mut host, &req).unwrap();
            let tok = prep["manifestToken"].as_str().unwrap().to_string();
            let dig = prep["optionsDigest"].as_str().unwrap().to_string();
            let gen = handle_generate(
                &mut host,
                &json!({
                    "manifestToken": &tok,
                    "optionsDigest": &dig,
                    "acceptPartial": false,
                    "reviewed": true
                }),
            )
            .unwrap();
            let job_id = gen["jobId"].as_str().unwrap().to_string();
            if round == 9 {
                let _ = handle_cancel(&mut host, &json!({ "jobId": &job_id }));
            }
            let mut done = false;
            for _ in 0..200 {
                let _ = handle_list(&mut host, &json!({})).unwrap();
                if host.events.iter().any(|(ch, ev)| {
                    ch == "timeline:progress"
                        && ev.get("jobId").and_then(Value::as_str) == Some(job_id.as_str())
                        && matches!(
                            ev.get("phase").and_then(Value::as_str),
                            Some("completed" | "failed" | "cancelled")
                        )
                }) {
                    done = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(done, "timeline job did not finish on round {round}");
            assert_eq!(
                handle_check(&mut host, &json!({ "manifestToken": &tok })).unwrap(),
                json!({ "valid": true }),
                "finished job must retain consumed manifest for timeline:check on round {round}"
            );
            let replay_err = handle_generate(
                &mut host,
                &json!({
                    "manifestToken": &tok,
                    "optionsDigest": &dig,
                    "acceptPartial": false,
                    "reviewed": true
                }),
            )
            .unwrap_err();
            assert_eq!(
                replay_err.code, "timeline-manifest",
                "replaying consumed manifest token on timeline:generate must fail on round {round}"
            );
            round_tokens.push(tok);
        }

        // Unconsumed prev_tok from Bug 4a must remain live; newest 7 consumed manifests remain live
        // while the oldest 3 consumed idle manifests were evicted to stay within MAX_MANIFESTS=8.
        assert_eq!(
            handle_check(&mut host, &json!({ "manifestToken": &prev_tok })).unwrap(),
            json!({ "valid": true }),
            "unconsumed manifest must not be evicted by consumed-manifest LRU"
        );
        let surviving_consumed: Vec<&String> = round_tokens
            .iter()
            .filter(|tok| handle_check(&mut host, &json!({ "manifestToken": tok })).is_ok())
            .collect();
        assert_eq!(
            surviving_consumed.len(),
            MAX_MANIFESTS - 1,
            "expected MAX_MANIFESTS-1 surviving consumed manifests alongside unconsumed prev_tok"
        );
        let cancelled_tok = round_tokens.last().unwrap().clone();
        assert_eq!(
            handle_check(&mut host, &json!({ "manifestToken": &cancelled_tok })).unwrap(),
            json!({ "valid": true })
        );

        // Retrying timeline:prepare with the consumed token after cancel/finish succeeds and replaces it.
        let retry_prep = handle_prepare(
            &mut host,
            &json!({
                "manifestToken": &cancelled_tok,
                "selection": {
                    "messages": [
                        { "accountId": "acct-1", "messageId": "m1" },
                        { "accountId": "acct-2", "messageId": "m2" }
                    ],
                    "expandThreads": false
                },
                "options": {
                    "title": "Retry Cancelled",
                    "language": "en",
                    "displayTimezone": "UTC"
                }
            }),
        )
        .unwrap();
        let retry_tok = retry_prep["manifestToken"].as_str().unwrap().to_string();
        assert_eq!(
            handle_check(&mut host, &json!({ "manifestToken": &retry_tok })).unwrap(),
            json!({ "valid": true })
        );
        assert!(
            handle_check(&mut host, &json!({ "manifestToken": &cancelled_tok })).is_err(),
            "retried consumed manifest token must be replaced"
        );

        // Active-job protection & oldest-idle eviction order: even with the earliest expires_at,
        // a consumed manifest bound to an ActiveJob must NOT be evicted; oldest idle consumed wins.
        let active_protected_tok = surviving_consumed[0].clone();
        let oldest_idle_tok = surviving_consumed[1].clone();
        let newer_idle_tok = surviving_consumed[2].clone();
        let st = state_for_profile(Some(&profile.0)).unwrap();
        {
            let mut lock = st.lock().unwrap();
            let base_now = Instant::now();
            lock.manifests
                .get_mut(&active_protected_tok)
                .unwrap()
                .expires_at = base_now + Duration::from_secs(10);
            lock.manifests.get_mut(&oldest_idle_tok).unwrap().expires_at =
                base_now + Duration::from_secs(20);
            lock.manifests.get_mut(&newer_idle_tok).unwrap().expires_at =
                base_now + Duration::from_secs(30);
            lock.jobs.insert(
                "job-active-protect-test".to_owned(),
                ActiveJob {
                    manifest_token: active_protected_tok.clone(),
                    cancelled: Arc::new(AtomicBool::new(false)),
                    notify: Arc::new(tokio::sync::Notify::new()),
                },
            );
        }

        let post = handle_prepare(
            &mut host,
            &json!({
                "selection": {
                    "messages": [{ "accountId": "acct-1", "messageId": "m1" }],
                    "expandThreads": false
                },
                "options": { "title": "Post 10", "language": "en", "displayTimezone": "UTC" }
            }),
        );
        assert!(post.is_ok(), "unexpected timeline-busy after finished jobs: {post:?}");
        assert_eq!(
            handle_check(&mut host, &json!({ "manifestToken": &active_protected_tok })).unwrap(),
            json!({ "valid": true }),
            "active job's consumed manifest must not be evicted"
        );
        assert!(
            handle_check(&mut host, &json!({ "manifestToken": &oldest_idle_tok })).is_err(),
            "oldest idle consumed manifest must be evicted first"
        );
        assert_eq!(
            handle_check(&mut host, &json!({ "manifestToken": &newer_idle_tok })).unwrap(),
            json!({ "valid": true }),
            "newer idle consumed manifest must remain live"
        );
        {
            let mut lock = st.lock().unwrap();
            lock.jobs.remove("job-active-protect-test");
        }

        // Filling remaining idle consumed slots with unconsumed prepares eventually hits timeline-busy.
        let mut hit_busy = false;
        for extra in 0..MAX_MANIFESTS {
            match handle_prepare(
                &mut host,
                &json!({
                    "selection": {
                        "messages": [{ "accountId": "acct-1", "messageId": "m1" }],
                        "expandThreads": false
                    },
                    "options": { "title": format!("Fill {extra}"), "language": "en", "displayTimezone": "UTC" }
                }),
            ) {
                Ok(_) => {}
                Err(err) => {
                    assert_eq!(err.code, "timeline-busy");
                    hit_busy = true;
                    break;
                }
            }
        }
        assert!(hit_busy, "8 unconsumed live manifests must still trigger timeline-busy");

        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    fn write_test_ai_json(profile: &Path, addr: std::net::SocketAddr) {
        std::fs::write(
            profile.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": format!("http://{addr}/v1"),
                "model": "synthetic-model",
                "apiKey": "sk-synthetic"
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn create_test_mail_db(profile: &Path) -> Connection {
        let conn = Connection::open(profile.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );",
        )
        .unwrap();
        conn
    }

    fn spawn_http_test_server(
        handler: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicBool>,
        Arc<AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_bg = Arc::clone(&req_count);
        let handler = Arc::new(handler);

        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 32 * 1024];
                        let header_end = loop {
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                break None;
                            }
                            raw.extend_from_slice(&buf[..n]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                        };
                        let body_str = if let Some(h_end) = header_end {
                            let hdr = String::from_utf8_lossy(&raw[..h_end]).to_string();
                            let cl = hdr
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.trim()
                                        .eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            while raw.len() < h_end + cl {
                                let n = stream.read(&mut buf).unwrap_or(0);
                                if n == 0 {
                                    break;
                                }
                                raw.extend_from_slice(&buf[..n]);
                            }
                            String::from_utf8_lossy(&raw[h_end..raw.len().min(h_end + cl)])
                                .into_owned()
                        } else {
                            String::new()
                        };
                        let seq = req_count_bg.fetch_add(1, Ordering::SeqCst);
                        let (status, body) = handler(seq, &body_str);
                        let status_line = match status {
                            200 => "200 OK",
                            400 => "400 Bad Request",
                            413 => "413 Payload Too Large",
                            _ => "500 Internal Server Error",
                        };
                        let resp = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        (addr, stop, req_count, handle)
    }

    fn wait_job_terminal(host: &mut SecretMapHost, job_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let _ = handle_list(host, &json!({})).unwrap();
            if let Some((_, ev)) = host.events.iter().rev().find(|(ch, ev)| {
                ch == "timeline:progress"
                    && ev.get("jobId").and_then(Value::as_str) == Some(job_id)
                    && matches!(
                        ev.get("phase").and_then(Value::as_str),
                        Some("completed" | "failed" | "cancelled")
                    )
            }) {
                return ev.clone();
            }
            if Instant::now() >= deadline {
                let tail: Vec<&Value> = host
                    .events
                    .iter()
                    .filter(|(ch, ev)| {
                        ch == "timeline:progress"
                            && ev.get("jobId").and_then(Value::as_str) == Some(job_id)
                    })
                    .map(|(_, ev)| ev)
                    .collect();
                panic!("timed out waiting for job {job_id}; seen_events={tail:?}");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn slice_a_t1_cjk_token_precheck_and_4xx_context_length_mapping() {
        let profile = TestProfile::new();
        let (addr, stop, req_count, server) = spawn_http_test_server(|_seq, _body| {
            (
                400,
                json!({
                    "error": {
                        "code": "context_length_exceeded",
                        "message": "secret prompt snippet leaked inside error body"
                    }
                })
                .to_string(),
            )
        });
        write_test_ai_json(&profile.0, addr);

        let conn = create_test_mail_db(&profile.0);
        // ~342 KB Traditional Chinese across 30 messages (30 chunks <= 32, < 512 KB byte cap, > 128k tokens).
        let cjk_chunk = "專案進度與審計確認事項：請於本週五前回覆最終版本。確認事項如下：";
        let cjk_body = cjk_chunk.repeat(118);
        for i in 0..30_i64 {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, 'th-cjk', ?3, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?4, ?5, ?6, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    format!("m-cjk-{i:02}"),
                    i + 1,
                    format!("繁中討論 {i}"),
                    format!("2026-06-01T10:{:02}:00Z", i),
                    1_780_000_000_000_i64 + i * 1000,
                    format!("第{i}封：{cjk_body}")
                ],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
             VALUES ('m-400', 'acct-1', 'INBOX', 100, 1, 'th-400', '400 Test', 's', 'Bob <bob@example.invalid>', '[]', '[]', '2026-06-02T10:00:00Z', 1780100000000, 'Short body for 400 context length test.', 1, 'header', 'Bob', 'bob@example.invalid')",
            [],
        )
        .unwrap();
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };

        let prep_cjk = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-cjk-00" }], "expandThreads": true },
                "options": { "title": "CJK Token Check", "language": "zh-Hant", "displayTimezone": "Asia/Hong_Kong" }
            }),
        )
        .unwrap();
        assert_eq!(req_count.load(Ordering::SeqCst), 0);
        assert_eq!(prep_cjk["processing"]["planned"], false);
        assert_eq!(prep_cjk["budget"]["kind"], "input-tokens");
        assert!(prep_cjk["budget"]["actual"].as_u64().unwrap() > INPUT_TOKENS as u64);
        assert_eq!(prep_cjk["budget"]["limit"], INPUT_TOKENS);

        let gen_err = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_cjk["manifestToken"],
                "optionsDigest": prep_cjk["optionsDigest"],
                "acceptPartial": true
            }),
        )
        .unwrap_err();
        assert_eq!(gen_err.code, "timeline-budget");
        assert_eq!(gen_err.budget.unwrap().kind, "input-tokens");
        assert_eq!(req_count.load(Ordering::SeqCst), 0);

        // Upstream 400 context_length_exceeded maps safely to timeline-budget(input-tokens) without leaking raw error text.
        let prep_400 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-400" }], "expandThreads": false },
                "options": { "title": "400 Mapping", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen_400 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_400["manifestToken"],
                "optionsDigest": prep_400["optionsDigest"],
                "acceptPartial": true
            }),
        )
        .unwrap();
        let job_id = gen_400["jobId"].as_str().unwrap().to_string();
        let ev = wait_job_terminal(&mut host, &job_id);
        assert_eq!(ev["phase"], "failed");
        assert_eq!(ev["code"], "timeline-budget");
        assert_eq!(ev["budget"]["kind"], "input-tokens");
        assert!(ev["budget"]["actual"].as_u64().unwrap() > INPUT_TOKENS as u64);
        assert_eq!(ev["calls"], 1);
        let serialized_events = serde_json::to_string(&host.events).unwrap();
        assert!(!serialized_events.contains("secret prompt snippet"));

        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    #[test]
    fn slice_a_t2_omitted_usage_and_failure_calls_backfill() {
        let profile = TestProfile::new();
        let fail_on_3rd = Arc::new(AtomicBool::new(false));
        let fail_flag = Arc::clone(&fail_on_3rd);
        let per_run_seq = Arc::new(AtomicUsize::new(0));
        let seq_ref = Arc::clone(&per_run_seq);

        let (addr, stop, _req_count, server) = spawn_http_test_server(move |_global_seq, body| {
            let call_idx = seq_ref.fetch_add(1, Ordering::SeqCst);
            if fail_flag.load(Ordering::SeqCst) && call_idx >= 2 {
                return (500, json!({ "error": "upstream unavailable" }).to_string());
            }
            let req: Value = serde_json::from_str(body).unwrap();
            let rows: Vec<Value> =
                serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
            let events: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "source_token": r["source_token"],
                        "summary": format!("Processed {}", r["subject"].as_str().unwrap_or("")),
                        "open_actions": [],
                        "unclear": [],
                    })
                })
                .collect();
            // Intentionally omit "usage" field completely.
            (
                200,
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": { "content": json!({ "events": events }).to_string() }
                    }]
                })
                .to_string(),
            )
        });
        write_test_ai_json(&profile.0, addr);

        let conn = create_test_mail_db(&profile.0);
        // 12 messages ~9 KB each -> 12 separate chunks (>8 chunks that used to burn 32,000 output tokens!).
        let body_9k = "Milestone review details confirmed without changes. ".repeat(170);
        for i in 0..12_i64 {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, 'th-nousage', ?3, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?4, ?5, ?6, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    format!("m-nu-{i:02}"),
                    i + 1,
                    format!("NoUsage {i}"),
                    format!("2026-06-01T10:{:02}:00Z", i),
                    1_780_000_000_000_i64 + i * 1000,
                    format!("Msg {i}: {body_9k}")
                ],
            )
            .unwrap();
        }
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-nu-00" }], "expandThreads": true },
                "options": { "title": "Omitted Usage", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(prep["chunks"], 12);
        let gen = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep["manifestToken"],
                "optionsDigest": prep["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let job1 = gen["jobId"].as_str().unwrap().to_string();
        let ev1 = wait_job_terminal(&mut host, &job1);
        assert_eq!(ev1["phase"], "completed", "job1={ev1}");
        assert_eq!(ev1["calls"], 12);
        let tid1 = ev1["timelineId"].as_str().unwrap();

        let ro = open_timeline_db_readonly(&profile.0).unwrap();
        let usage_str: String = ro
            .query_row(
                "SELECT usage_json FROM main.timelines WHERE id = ?1",
                [tid1],
                |r| r.get(0),
            )
            .unwrap();
        let usage_val: Value = serde_json::from_str(&usage_str).unwrap();
        let est_out = usage_val["outputTokens"].as_u64().unwrap();
        assert!(est_out > 0 && est_out < 6_000, "usage={usage_val}");
        assert_eq!(usage_val["reportedOutputTokens"], 0);
        drop(ro);

        // Failure after 3rd call must backfill timeline_jobs.calls and failed event calls accurately,
        // aborting remaining queued chunks before running all 12.
        per_run_seq.store(0, Ordering::SeqCst);
        fail_on_3rd.store(true, Ordering::SeqCst);
        let prep2 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-nu-00" }], "expandThreads": true },
                "options": { "title": "Fail On 3rd", "language": "en", "displayTimezone": "UTC", "keywords": "failure-path" }
            }),
        )
        .unwrap();
        let gen2 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep2["manifestToken"],
                "optionsDigest": prep2["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let job2 = gen2["jobId"].as_str().unwrap().to_string();
        let ev2 = wait_job_terminal(&mut host, &job2);
        assert_eq!(ev2["phase"], "failed", "job2={ev2}");
        let actual_calls = ev2["calls"].as_u64().unwrap();
        assert!(
            (3..12).contains(&actual_calls),
            "expected failed event calls in 3..12, got {actual_calls}"
        );

        let ro2 = open_timeline_db_readonly(&profile.0).unwrap();
        let (db_state, db_calls): (String, i64) = ro2
            .query_row(
                "SELECT state, calls FROM main.timeline_jobs WHERE id = ?1",
                [&job2],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(db_state, "failed");
        assert_eq!(db_calls as u64, actual_calls);

        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    #[test]
    fn slice_a_t3_case_and_multipart_hierarchical_map_reduce() {
        let profile = TestProfile::new();
        let max_req_bytes = Arc::new(AtomicUsize::new(0));
        let max_req_ref = Arc::clone(&max_req_bytes);
        let case_map_calls = Arc::new(AtomicUsize::new(0));
        let case_map_ref = Arc::clone(&case_map_calls);
        let case_reduce_calls = Arc::new(AtomicUsize::new(0));
        let case_reduce_ref = Arc::clone(&case_reduce_calls);
        let cons_calls = Arc::new(AtomicUsize::new(0));
        let cons_ref = Arc::clone(&cons_calls);

        let (addr, stop, _req_count, server) = spawn_http_test_server(move |_seq, body| {
            let req: Value = serde_json::from_str(body).unwrap();
            let msgs = req["messages"].as_array().unwrap();
            let msg_bytes = json_size(msgs);
            max_req_ref.fetch_max(msg_bytes, Ordering::SeqCst);
            assert!(
                msg_bytes <= REQUEST_BYTES,
                "request messages exceeded REQUEST_BYTES: {msg_bytes}"
            );
            let sys = msgs[0]["content"].as_str().unwrap();
            let user_rows: Vec<Value> =
                serde_json::from_str(msgs[1]["content"].as_str().unwrap()).unwrap();

            if sys.contains("Prepare a case overview") {
                if user_rows[0].get("current_status").is_some() {
                    case_reduce_ref.fetch_add(1, Ordering::SeqCst);
                    assert!(user_rows.len() >= 2, "reduce batch must merge >=2 partials");
                    let cited_id = user_rows[0]["current_status"][0]["source_message_ids"][0]
                        .as_str()
                        .unwrap();
                    let report = json!({
                        "current_status": [{ "text": "Merged status across batches", "uncertainty": "Remaining replies unverified", "source_message_ids": [cited_id] }],
                        "follow_ups": [],
                        "gaps": [],
                        "dates": [{ "kind": "deadline", "date_text": "July 15 2026", "text": "Target milestone", "uncertainty": "Draft", "source_message_ids": [cited_id] }]
                    });
                    return (
                        200,
                        json!({
                            "choices": [{ "finish_reason": "stop", "message": { "content": report.to_string() } }],
                            "usage": { "prompt_tokens": 200, "completion_tokens": 120 }
                        })
                        .to_string(),
                    );
                }
                case_map_ref.fetch_add(1, Ordering::SeqCst);
                let cited_id = user_rows[0]["source_message_ids"][0].as_str().unwrap();
                let report = json!({
                    "current_status": [{ "text": "Batch milestone pending", "uncertainty": "Partial batch", "source_message_ids": [cited_id] }],
                    "follow_ups": [],
                    "gaps": [],
                    "dates": [{ "kind": "deadline", "date_text": "July 15 2026", "text": "Due date", "uncertainty": "Tentative", "source_message_ids": [cited_id] }]
                });
                return (
                    200,
                    json!({
                        "choices": [{ "finish_reason": "stop", "message": { "content": report.to_string() } }],
                        "usage": { "prompt_tokens": 200, "completion_tokens": 100 }
                    })
                    .to_string(),
                );
            }

            if sys.contains("Consolidation.") {
                cons_ref.fetch_add(1, Ordering::SeqCst);
                let tok = user_rows[0]["source_token"].as_str().unwrap();
                let parts: Vec<Value> =
                    serde_json::from_str(user_rows[0]["text"].as_str().unwrap()).unwrap();
                assert!(
                    parts.len() >= 2,
                    "consolidation batch must combine >=2 parts"
                );
                let out = json!({
                    "events": [{
                        "source_token": tok,
                        "summary": "Consolidated long email milestone update.",
                        "open_actions": ["Review consolidated schedule"],
                        "unclear": ["Confirm final signoff"],
                    }]
                });
                return (
                    200,
                    json!({
                        "choices": [{ "finish_reason": "stop", "message": { "content": out.to_string() } }],
                        "usage": { "prompt_tokens": 180, "completion_tokens": 80 }
                    })
                    .to_string(),
                );
            }

            let is_long_part = user_rows.len() == 1
                && user_rows[0]["subject"].as_str() == Some("Long 16-Part Mail");
            let events: Vec<Value> = user_rows
                .iter()
                .map(|r| {
                    if is_long_part {
                        json!({
                            "source_token": r["source_token"],
                            "summary": format!("Part {} detail: {}", r["source_token"], "A".repeat(360)),
                            "open_actions": [
                                format!("Action 1 for {} {}", r["source_token"], "B".repeat(90)),
                                format!("Action 2 for {} {}", r["source_token"], "C".repeat(90)),
                                format!("Action 3 for {} {}", r["source_token"], "D".repeat(90)),
                                format!("Action 4 for {} {}", r["source_token"], "E".repeat(90)),
                            ],
                            "unclear": [format!("Unclear {} {}", r["source_token"], "F".repeat(80))],
                        })
                    } else {
                        json!({
                            "source_token": r["source_token"],
                            "summary": "Requested delivery by July 15 2026 with dependencies.",
                            "open_actions": [
                                "Verify contract draft scope item one before July 15 2026",
                                "Confirm budget approval signoff from finance lead",
                                "Check compliance appendix formatting and signatures",
                                "Schedule kickoff alignment call with engineering"
                            ],
                            "unclear": [
                                "Whether external counsel reviewed clause 4",
                                "Exact delivery hour on July 15 2026",
                                "Backup approver during holiday week"
                            ],
                        })
                    }
                })
                .collect();
            (
                200,
                json!({
                    "choices": [{ "finish_reason": "stop", "message": { "content": json!({ "events": events }).to_string() } }],
                    "usage": { "prompt_tokens": 150, "completion_tokens": 140 }
                })
                .to_string(),
            )
        });
        write_test_ai_json(&profile.0, addr);

        let conn = create_test_mail_db(&profile.0);
        let mut case_msgs = Vec::new();
        for i in 0..50_i64 {
            let id = format!("m-case-{i:02}");
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?3, ?4, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?5, ?6, ?7, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    id,
                    i + 1,
                    format!("th-case-{i:02}"),
                    format!("Case item {i}"),
                    format!("2026-06-01T10:{:02}:00Z", i),
                    1_780_000_000_000_i64 + i * 1000,
                    format!("Please finalize milestone {i} by July 15 2026.")
                ],
            )
            .unwrap();
            case_msgs.push(json!({ "accountId": "acct-1", "messageId": id, "phase": "main" }));
        }
        // Long email spanning 16 parts (~8.8 KB * 16 = ~140 KB).
        let part_block = format!(
            "{}\n",
            "Detailed clause line for timeline extraction. ".repeat(180)
        );
        let long_16_body = part_block.repeat(16);
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
             VALUES ('m-long-16', 'acct-1', 'INBOX', 200, 1, 'th-long-16', 'Long 16-Part Mail', 's', 'Alice <alice@example.invalid>', '[]', '[]', '2026-06-02T10:00:00Z', 1780200000000, ?1, 1, 'header', 'Alice', 'alice@example.invalid')",
            params![long_16_body],
        )
        .unwrap();
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };

        // 1. Case mode 50 messages -> Map-Reduce tree
        let ctx = handle_prepare(
            &mut host,
            &json!({
                "contextOnly": true,
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-case-00" }], "expandThreads": false },
                "options": { "title": "Case50", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let prep_case = handle_prepare(
            &mut host,
            &json!({
                "manifestToken": ctx["manifestToken"],
                "selection": { "messages": case_msgs, "expandThreads": false },
                "options": { "title": "Case50", "language": "en", "displayTimezone": "UTC", "mode": "case" }
            }),
        )
        .unwrap();
        assert!(prep_case.get("budget").is_none(), "prep_case={prep_case}");
        let gen_case = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_case["manifestToken"],
                "optionsDigest": prep_case["optionsDigest"],
                "acceptPartial": false,
                "reviewed": true
            }),
        )
        .unwrap();
        let case_ev = wait_job_terminal(&mut host, gen_case["jobId"].as_str().unwrap());
        assert_eq!(case_ev["phase"], "completed", "case_ev={case_ev}");
        assert!(case_ev["calls"].as_u64().unwrap() <= CALLS_LIMIT as u64);
        assert!(case_map_calls.load(Ordering::SeqCst) >= 2);
        assert!(case_reduce_calls.load(Ordering::SeqCst) >= 1);
        let got_case = handle_get(&mut host, &json!({ "id": case_ev["timelineId"] })).unwrap();
        assert_eq!(got_case["document"]["events"].as_array().unwrap().len(), 50);
        assert!(got_case["document"]["case_report"]["dates"][0]["date_text"] == "July 15 2026");

        // 2. Single 16-part message -> Multi-level Consolidation tree
        let prep_long = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-long-16" }], "expandThreads": false },
                "options": { "title": "Long16", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert!(prep_long["chunks"].as_u64().unwrap() >= 15);
        assert!(prep_long.get("budget").is_none(), "prep_long={prep_long}");
        let gen_long = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_long["manifestToken"],
                "optionsDigest": prep_long["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let long_ev = wait_job_terminal(&mut host, gen_long["jobId"].as_str().unwrap());
        assert_eq!(long_ev["phase"], "completed", "long_ev={long_ev}");
        assert!(long_ev["calls"].as_u64().unwrap() <= CALLS_LIMIT as u64);
        assert!(cons_calls.load(Ordering::SeqCst) >= 2);
        let got_long = handle_get(&mut host, &json!({ "id": long_ev["timelineId"] })).unwrap();
        assert_eq!(
            got_long["document"]["events"][0]["summary"],
            "Consolidated long email milestone update."
        );
        assert!(max_req_bytes.load(Ordering::SeqCst) <= REQUEST_BYTES);

        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    #[test]
    fn slice_a_t4_dynamic_packing_and_blockquote_chain_dedup() {
        let make_short_sources = |count: usize| -> Vec<SourceItem> {
            (0..count)
                .map(|i| SourceItem {
                    event_id: format!("00000000-0000-4000-8000-{i:012}"),
                    source_thread_id: "thr-short".into(),
                    source_message_id: format!("11111111-1111-4111-8111-{i:012}"),
                    occurred_at: Some(format!("2026-06-01T{:02}:{:02}:00Z", (i / 60) % 24, i % 60)),
                    date_source: "header".into(),
                    from: json!({ "address": "a@example.invalid", "name": "Alice" }),
                    to: vec![],
                    cc: vec![],
                    via_alias: None,
                    attachments: vec![],
                    phase: None,
                    subject: format!("Update {i}"),
                    text: format!("Confirmed milestone #{i} status ok."),
                    extraction_text: None,
                    repeated_quote_blocks: 0,
                })
                .collect()
        };

        let chunks_500 = plan_chunks(&make_short_sources(500), "en", None, false).unwrap();
        assert!(
            chunks_500.len() <= 28,
            "500 short messages packed into {} chunks (> 28)",
            chunks_500.len()
        );
        let chunks_1000 = plan_chunks(&make_short_sources(1000), "en", None, false).unwrap();
        assert!(
            chunks_1000.len() <= 28,
            "1000 short messages packed into {} chunks (> 28)",
            chunks_1000.len()
        );

        // 60 nested HTML <blockquote> chain (> 1.2 MB raw plain text, < 50 KB newly written text).
        let profile = TestProfile::new();
        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": "http://127.0.0.1:9/v1",
                "model": "synthetic-model",
                "apiKey": "sk-synthetic"
            }))
            .unwrap(),
        )
        .unwrap();
        let conn = create_test_mail_db(&profile.0);

        let mut base_paras = String::new();
        for l in 0..220 {
            base_paras.push_str(&format!(
                "<p>Clause {l:03}: Original agreement baseline line confirming delivery details.</p>"
            ));
        }
        let mut cur_html = format!("<div>{base_paras}</div>");
        for i in 0..60_i64 {
            if i > 0 {
                cur_html = format!(
                    "<div><p>Reply {i:02}: Approved item {i:02} without edits.</p><blockquote>{cur_html}</blockquote></div>"
                );
            }
            let plain = crate::extract::html_to_plain(&cur_html);
            if i == 2 {
                assert!(
                    plain.contains("> > "),
                    "expected depth-2 quote prefix in html_to_plain"
                );
            }
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, html_body, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, 'th-bq', 'Re: Agreement', 's', 'Alice <alice@example.invalid>', '[]', '[]', ?3, ?4, ?5, NULL, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    format!("m-bq-{i:02}"),
                    i + 1,
                    format!("2026-06-01T{:02}:{:02}:00Z", i / 60, i % 60),
                    1_780_000_000_000_i64 + i * 60_000,
                    cur_html
                ],
            )
            .unwrap();
        }
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-bq-59" }], "expandThreads": true },
                "options": { "title": "Blockquote Chain", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert!(
            prep.get("budget").is_none(),
            "unexpected budget block: {prep}"
        );
        assert_eq!(prep["processing"]["planned"], true);
        let source_bytes = prep["processing"]["sourceBytes"].as_u64().unwrap();
        let omitted_bytes = prep["processing"]["omittedRepeatBytes"].as_u64().unwrap();
        assert!(
            source_bytes > CAPTURE_BYTES as u64,
            "source_bytes={source_bytes}"
        );
        assert!(prep["processing"]["omittedRepeatBlocks"].as_u64().unwrap() >= 59);
        assert!(
            omitted_bytes * 100 / source_bytes > 85,
            "expected >85% dedup ratio, got {} / {}",
            omitted_bytes,
            source_bytes
        );
        assert!(prep["chunks"].as_u64().unwrap() <= CALLS_LIMIT as u64);

        // Verify reduce_repeated_quotes handles 3-hop chain dedup cleanly without dropping middle hop.
        let hop1 = "Original baseline content over 128 bytes: ".repeat(5);
        let hop2 = format!("Second reply new body.\n> {hop1}");
        let hop3 = format!("Third reply new body.\n> {}", hop2.replace('\n', "\n> "));
        let chain = vec![
            SourceItem {
                event_id: "00000000-0000-4000-8000-000000000001".into(),
                source_thread_id: "thr-chain".into(),
                source_message_id: "11111111-1111-4111-8111-000000000001".into(),
                occurred_at: Some("2026-06-01T00:00:00Z".into()),
                date_source: "header".into(),
                from: json!(null),
                to: vec![],
                cc: vec![],
                via_alias: None,
                attachments: vec![],
                phase: None,
                subject: "H1".into(),
                text: hop1,
                extraction_text: None,
                repeated_quote_blocks: 0,
            },
            SourceItem {
                event_id: "00000000-0000-4000-8000-000000000002".into(),
                source_thread_id: "thr-chain".into(),
                source_message_id: "11111111-1111-4111-8111-000000000002".into(),
                occurred_at: Some("2026-06-01T01:00:00Z".into()),
                date_source: "header".into(),
                from: json!(null),
                to: vec![],
                cc: vec![],
                via_alias: None,
                attachments: vec![],
                phase: None,
                subject: "H2".into(),
                text: hop2,
                extraction_text: None,
                repeated_quote_blocks: 0,
            },
            SourceItem {
                event_id: "00000000-0000-4000-8000-000000000003".into(),
                source_thread_id: "thr-chain".into(),
                source_message_id: "11111111-1111-4111-8111-000000000003".into(),
                occurred_at: Some("2026-06-01T02:00:00Z".into()),
                date_source: "header".into(),
                from: json!(null),
                to: vec![],
                cc: vec![],
                via_alias: None,
                attachments: vec![],
                phase: None,
                subject: "H3".into(),
                text: hop3,
                extraction_text: None,
                repeated_quote_blocks: 0,
            },
        ];
        let reduced = crate::extract::reduce_repeated_quotes(&chain);
        assert_eq!(reduced[1].repeated_quote_blocks, 1);
        assert_eq!(reduced[2].repeated_quote_blocks, 1);
        assert_eq!(
            reduced[2].extraction_text.as_deref(),
            Some("Third reply new body.\n")
        );
    }

    #[test]
    fn slice_a_fix_near_16kb_batches_survive_schema_retry() {
        // 1. Direct helper checks prove the 148-byte "schema" overhead boundary is reserved.
        let focus_none = None;
        let long_summary = "S".repeat(450);
        let mut cons_parts = Vec::new();
        loop {
            let cand = PartEntry {
                summary: long_summary.clone(),
                open_actions: vec![format!(
                    "Action item {:02} {}",
                    cons_parts.len(),
                    "A".repeat(120)
                )],
                unclear: vec![format!(
                    "Unclear item {:02} {}",
                    cons_parts.len(),
                    "U".repeat(80)
                )],
            };
            let mut next = cons_parts.clone();
            next.push(cand);
            let rows = vec![json!({
                "source_token": "m-cons",
                "text": serde_json::to_string(
                    &next.iter().map(part_entry_json).collect::<Vec<_>>(),
                )
                .unwrap(),
            })];
            let schema_size = json_size(
                &build_request(&rows, "en", focus_none, true, true, Some("schema")).unwrap(),
            );
            if schema_size > REQUEST_BYTES {
                // Fine-tune the last part's summary length so the batch sits inside the 148 B window:
                // <= REQUEST_BYTES under "incomplete" (None), > REQUEST_BYTES under Some("schema").
                let edge_parts = (0..1000)
                    .map(|len| {
                        let mut cand_parts = cons_parts.clone();
                        cand_parts.push(PartEntry {
                            summary: "X".repeat(len),
                            open_actions: vec![],
                            unclear: vec![],
                        });
                        cand_parts
                    })
                    .find(|cand_parts| {
                        let edge_rows = vec![json!({
                            "source_token": "m-cons",
                            "text": serde_json::to_string(
                                &cand_parts.iter().map(part_entry_json).collect::<Vec<_>>(),
                            )
                            .unwrap(),
                        })];
                        let inc_sz = json_size(
                            &build_request(&edge_rows, "en", focus_none, true, true, None).unwrap(),
                        );
                        let sch_sz = json_size(
                            &build_request(
                                &edge_rows,
                                "en",
                                focus_none,
                                true,
                                true,
                                Some("schema"),
                            )
                            .unwrap(),
                        );
                        inc_sz <= REQUEST_BYTES && sch_sz > REQUEST_BYTES
                    })
                    .expect("expected 148 B consolidation boundary");
                assert!(
                    !consolidation_request_fits("m-cons", &edge_parts, "en", focus_none).unwrap(),
                    "consolidation_request_fits must reject batch overflowing schema retry"
                );
                break;
            }
            cons_parts = next;
        }
        assert!(
            consolidation_request_fits("m-cons", &cons_parts, "en", focus_none).unwrap(),
            "fitting consolidation batch must pass"
        );

        let mut case_rows: Vec<Value> = Vec::new();
        loop {
            let mut next = case_rows.clone();
            next.push(json!({
                "source_message_ids": [format!("00000000-0000-4000-8000-{:012}", next.len())],
                "phase": "main",
                "from": { "address": "a@example.invalid", "name": "Alice" },
                "mail_timestamp": "2026-06-01T10:00:00Z",
                "date_source": "header",
                "summary": format!("Milestone {} {}", next.len(), "C".repeat(380)),
            }));
            let sch_sz = json_size(&build_case_request(&next, "English", true, Some("schema")));
            if sch_sz > REQUEST_BYTES {
                let edge = (0..1000)
                    .map(|len| {
                        let mut cand = case_rows.clone();
                        cand.push(json!({
                            "source_message_ids": ["00000000-0000-4000-8000-999999999999"],
                            "phase": "main",
                            "from": { "address": "a@example.invalid", "name": "Alice" },
                            "mail_timestamp": "2026-06-01T10:00:00Z",
                            "date_source": "header",
                            "summary": "Z".repeat(len),
                        }));
                        cand
                    })
                    .find(|cand| {
                        let inc_sz = json_size(&build_case_request(cand, "English", true, None));
                        let edge_sch =
                            json_size(&build_case_request(cand, "English", true, Some("schema")));
                        inc_sz <= REQUEST_BYTES && edge_sch > REQUEST_BYTES
                    })
                    .expect("expected 148 B case batch boundary");
                assert!(
                    !case_batch_fits(&edge, "English"),
                    "case_batch_fits must reject batch overflowing schema retry"
                );
                break;
            }
            case_rows = next;
        }
        assert!(case_batch_fits(&case_rows, "English"));

        // 2. End-to-end HTTP simulation: near-16 KB extraction, consolidation, and case batches
        // all trigger a "schema" retry and succeed within REQUEST_BYTES.
        let profile = TestProfile::new();
        let ext_retry_bytes = Arc::new(AtomicUsize::new(0));
        let ext_retry_ref = Arc::clone(&ext_retry_bytes);
        let cons_retry_bytes = Arc::new(AtomicUsize::new(0));
        let cons_retry_ref = Arc::clone(&cons_retry_bytes);
        let case_retry_bytes = Arc::new(AtomicUsize::new(0));
        let case_retry_ref = Arc::clone(&case_retry_bytes);
        let ext_failed_once = Arc::new(AtomicBool::new(false));
        let ext_flag = Arc::clone(&ext_failed_once);
        let cons_failed_once = Arc::new(AtomicBool::new(false));
        let cons_flag = Arc::clone(&cons_failed_once);
        let case_failed_once = Arc::new(AtomicBool::new(false));
        let case_flag = Arc::clone(&case_failed_once);

        let (addr, stop, _req_count, server) = spawn_http_test_server(move |_seq, body| {
            let req: Value = serde_json::from_str(body).unwrap();
            let msgs = req["messages"].as_array().unwrap();
            let msg_bytes = json_size(msgs);
            assert!(
                msg_bytes <= REQUEST_BYTES,
                "request exceeded REQUEST_BYTES: {msg_bytes}"
            );
            let sys = msgs[0]["content"].as_str().unwrap();
            let user_rows: Vec<Value> =
                serde_json::from_str(msgs[1]["content"].as_str().unwrap()).unwrap();
            let is_schema_retry = sys.contains("failed validation (schema)");

            if sys.contains("Prepare a case overview") {
                if !is_schema_retry && msg_bytes > 14_500 && !case_flag.swap(true, Ordering::SeqCst)
                {
                    return (
                        200,
                        json!({
                            "choices": [{ "finish_reason": "stop", "message": { "content": json!({ "bad_case": true }).to_string() } }],
                            "usage": { "prompt_tokens": 120, "completion_tokens": 20 }
                        })
                        .to_string(),
                    );
                }
                if is_schema_retry {
                    case_retry_ref.fetch_max(msg_bytes, Ordering::SeqCst);
                }
                let cited_id = if user_rows[0].get("current_status").is_some() {
                    user_rows[0]["current_status"][0]["source_message_ids"][0]
                        .as_str()
                        .unwrap()
                } else {
                    user_rows[0]["source_message_ids"][0].as_str().unwrap()
                };
                let report = json!({
                    "current_status": [{ "text": "Case batch completed cleanly.", "uncertainty": "Remaining replies unchecked.", "source_message_ids": [cited_id] }],
                    "follow_ups": [],
                    "gaps": [],
                    "dates": []
                });
                return (
                    200,
                    json!({
                        "choices": [{ "finish_reason": "stop", "message": { "content": report.to_string() } }],
                        "usage": { "prompt_tokens": 180, "completion_tokens": 80 }
                    })
                    .to_string(),
                );
            }

            if sys.contains("Consolidation.") {
                if !is_schema_retry && msg_bytes > 15_000 && !cons_flag.swap(true, Ordering::SeqCst)
                {
                    return (
                        200,
                        json!({
                            "choices": [{ "finish_reason": "stop", "message": { "content": json!({ "bad_cons": true }).to_string() } }],
                            "usage": { "prompt_tokens": 120, "completion_tokens": 20 }
                        })
                        .to_string(),
                    );
                }
                if is_schema_retry {
                    cons_retry_ref.fetch_max(msg_bytes, Ordering::SeqCst);
                }
                let tok = user_rows[0]["source_token"].as_str().unwrap();
                let out = json!({
                    "events": [{
                        "source_token": tok,
                        "summary": "Consolidated milestone after schema retry.",
                        "open_actions": ["Review consolidated milestone"],
                        "unclear": ["Confirm final timestamp"]
                    }]
                });
                return (
                    200,
                    json!({
                        "choices": [{ "finish_reason": "stop", "message": { "content": out.to_string() } }],
                        "usage": { "prompt_tokens": 150, "completion_tokens": 60 }
                    })
                    .to_string(),
                );
            }

            // Extraction
            let has_focus = msgs.len() > 2;
            if has_focus
                && !is_schema_retry
                && msg_bytes > 15_000
                && !ext_flag.swap(true, Ordering::SeqCst)
            {
                return (
                    200,
                    json!({
                        "choices": [{ "finish_reason": "stop", "message": { "content": json!({ "bad_schema": true }).to_string() } }],
                        "usage": { "prompt_tokens": 120, "completion_tokens": 20 }
                    })
                    .to_string(),
                );
            }
            if has_focus && is_schema_retry {
                ext_retry_ref.fetch_max(msg_bytes, Ordering::SeqCst);
            }
            let is_long = user_rows.len() == 1
                && user_rows[0]["subject"].as_str() == Some("Long 16-Part Mail");
            let events: Vec<Value> = user_rows
                .iter()
                .map(|r| {
                    if is_long {
                        json!({
                            "source_token": r["source_token"],
                            "summary": format!("Part {} {}", r["source_token"], "M".repeat(420)),
                            "open_actions": [
                                format!("Act1 {} {}", r["source_token"], "N".repeat(120)),
                                format!("Act2 {} {}", r["source_token"], "O".repeat(120)),
                                format!("Act3 {} {}", r["source_token"], "P".repeat(120)),
                                format!("Act4 {} {}", r["source_token"], "Q".repeat(120)),
                            ],
                            "unclear": [format!("Unclear {} {}", r["source_token"], "R".repeat(90))],
                        })
                    } else {
                        json!({
                            "source_token": r["source_token"],
                            "summary": format!("Case summary item: {}", "K".repeat(420)),
                            "open_actions": [
                                format!("Review action 1: {}", "L".repeat(150)),
                                format!("Review action 2: {}", "M".repeat(150)),
                            ],
                            "unclear": [format!("Unclear point: {}", "N".repeat(150))],
                        })
                    }
                })
                .collect();
            (
                200,
                json!({
                    "choices": [{ "finish_reason": "stop", "message": { "content": json!({ "events": events }).to_string() } }],
                    "usage": { "prompt_tokens": 160, "completion_tokens": 100 }
                })
                .to_string(),
            )
        });
        write_test_ai_json(&profile.0, addr);

        let conn = create_test_mail_db(&profile.0);
        // Message 1: ~14 KB message paired with heavy focus so extraction chunk packing hits REQUEST_BYTES (16 KB).
        let line_10 = "Item12345\n";
        let ext_body = line_10.repeat(1_400);
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
             VALUES ('m-ext-16k', 'acct-1', 'INBOX', 1, 1, 'th-e16', 'Near 16KB Ext Mail', 's', 'Alice <alice@example.invalid>', '[]', '[]', '2026-06-01T09:00:00Z', 1780000000000, ?1, 1, 'header', 'Alice', 'alice@example.invalid')",
            params![ext_body],
        )
        .unwrap();

        // Message 2: ~135 KB across 16 chunks (no heavy focus, well under 128k token cap) -> near-16 KB consolidation batch.
        let part_block = format!(
            "{}\n",
            "Detailed clause line for timeline extraction. ".repeat(180)
        );
        let long_16_body = part_block.repeat(16);
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
             VALUES ('m-long-16', 'acct-1', 'INBOX', 2, 1, 'th-l16', 'Long 16-Part Mail', 's', 'Alice <alice@example.invalid>', '[]', '[]', '2026-06-01T10:00:00Z', 1780000010000, ?1, 1, 'header', 'Alice', 'alice@example.invalid')",
            params![long_16_body],
        )
        .unwrap();

        // 25 short case messages producing 100 case_evidence rows (> 16 KB total) -> near-16 KB leaf batches.
        let mut case_msgs = Vec::new();
        for i in 0..25_i64 {
            let id = format!("m-c25-{i:02}");
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?3, ?4, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?5, ?6, ?7, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    id,
                    i + 10,
                    format!("th-c25-{i:02}"),
                    format!("Case item {i}"),
                    format!("2026-06-02T10:{:02}:00Z", i),
                    1_780_100_000_000_i64 + i * 1000,
                    format!("Case message {i} review request confirmed.")
                ],
            )
            .unwrap();
            case_msgs.push(json!({ "accountId": "acct-1", "messageId": id, "phase": "main" }));
        }
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };

        // Run A1: near-16 KB extraction with focus pushing empty_msgs to ~6.5 KB.
        let focus_emails: Vec<String> = (0..25)
            .map(|i| format!("reviewer-{i:02}-{}@example.invalid", "x".repeat(160)))
            .collect();
        let prep_ext = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-ext-16k" }], "expandThreads": false },
                "options": {
                    "title": "Near16KB Ext",
                    "language": "en",
                    "displayTimezone": "UTC",
                    "keywords": "budget deadline milestone ".repeat(35),
                    "contactEmails": focus_emails,
                }
            }),
        )
        .unwrap();
        assert!(prep_ext.get("budget").is_none(), "prep_ext={prep_ext}");
        let gen_ext = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_ext["manifestToken"],
                "optionsDigest": prep_ext["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev_ext = wait_job_terminal(&mut host, gen_ext["jobId"].as_str().unwrap());
        assert_eq!(ev_ext["phase"], "completed", "ev_ext={ev_ext}");
        assert!(
            ext_retry_bytes.load(Ordering::SeqCst) > 15_852
                && ext_retry_bytes.load(Ordering::SeqCst) <= REQUEST_BYTES,
            "expected extraction schema retry in (15852..=16000], got {}",
            ext_retry_bytes.load(Ordering::SeqCst)
        );

        // Run A2: near-16 KB consolidation batch across 16 parts.
        let prep_cons = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-long-16" }], "expandThreads": false },
                "options": {
                    "title": "Near16KB Cons",
                    "language": "en",
                    "displayTimezone": "UTC",
                }
            }),
        )
        .unwrap();
        assert!(prep_cons.get("budget").is_none(), "prep_cons={prep_cons}");
        let gen_cons = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_cons["manifestToken"],
                "optionsDigest": prep_cons["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev_cons = wait_job_terminal(&mut host, gen_cons["jobId"].as_str().unwrap());
        assert_eq!(ev_cons["phase"], "completed", "ev_cons={ev_cons}");
        assert!(
            cons_retry_bytes.load(Ordering::SeqCst) > 15_000
                && cons_retry_bytes.load(Ordering::SeqCst) <= REQUEST_BYTES,
            "expected near-16 KB consolidation schema retry <= 16000, got {}",
            cons_retry_bytes.load(Ordering::SeqCst)
        );

        // Run B: near-16 KB case batch schema retry.
        let ctx = handle_prepare(
            &mut host,
            &json!({
                "contextOnly": true,
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-c25-00" }], "expandThreads": false },
                "options": { "title": "Near16KB Case", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let prep_case = handle_prepare(
            &mut host,
            &json!({
                "manifestToken": ctx["manifestToken"],
                "selection": { "messages": case_msgs, "expandThreads": false },
                "options": { "title": "Near16KB Case", "language": "en", "displayTimezone": "UTC", "mode": "case" }
            }),
        )
        .unwrap();
        assert!(prep_case.get("budget").is_none(), "prep_case={prep_case}");
        let gen_case = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_case["manifestToken"],
                "optionsDigest": prep_case["optionsDigest"],
                "acceptPartial": false,
                "reviewed": true
            }),
        )
        .unwrap();
        let ev_case = wait_job_terminal(&mut host, gen_case["jobId"].as_str().unwrap());
        assert_eq!(ev_case["phase"], "completed", "ev_case={ev_case}");
        assert!(
            case_retry_bytes.load(Ordering::SeqCst) > 14_500
                && case_retry_bytes.load(Ordering::SeqCst) <= REQUEST_BYTES,
            "expected near-16 KB case schema retry <= 16000, got {}",
            case_retry_bytes.load(Ordering::SeqCst)
        );

        stop.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    fn sleep_unless_stopped(dur: Duration, stop: &AtomicBool) {
        let deadline = Instant::now() + dur;
        while !stop.load(Ordering::SeqCst) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            std::thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }

    fn spawn_concurrent_http_test_server(
        handler: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicBool>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{ErrorKind, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_bg = Arc::clone(&req_count);
        let inflight = Arc::new(AtomicUsize::new(0));
        let peak_inflight = Arc::new(AtomicUsize::new(0));
        let peak_bg = Arc::clone(&peak_inflight);
        let handler = Arc::new(handler);

        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stop_bg.load(Ordering::SeqCst) {
                            drop(stream);
                            break;
                        }
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let stop_c = Arc::clone(&stop_bg);
                        let count_c = Arc::clone(&req_count_bg);
                        let inflight_c = Arc::clone(&inflight);
                        let peak_c = Arc::clone(&peak_bg);
                        let handler_c = Arc::clone(&handler);
                        workers.push(std::thread::spawn(move || {
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 32 * 1024];
                            while !stop_c.load(Ordering::SeqCst) {
                                let wait_started = Instant::now();
                                let header_end = loop {
                                    if stop_c.load(Ordering::SeqCst) {
                                        break None;
                                    }
                                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                        break Some(pos + 4);
                                    }
                                    match stream.read(&mut buf) {
                                        Ok(0) => break None,
                                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                ErrorKind::WouldBlock | ErrorKind::TimedOut
                                            ) =>
                                        {
                                            if stop_c.load(Ordering::SeqCst)
                                                || wait_started.elapsed()
                                                    >= Duration::from_secs(10)
                                            {
                                                break None;
                                            }
                                        }
                                        Err(_) => break None,
                                    }
                                };
                                let Some(h_end) = header_end else {
                                    break;
                                };
                                let hdr = String::from_utf8_lossy(&raw[..h_end]).to_string();
                                let cl = hdr
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        k.trim()
                                            .eq_ignore_ascii_case("content-length")
                                            .then(|| v.trim().parse::<usize>().ok())
                                            .flatten()
                                    })
                                    .unwrap_or(0);
                                let close_conn = hdr.lines().any(|l| {
                                    l.split_once(':').is_some_and(|(k, v)| {
                                        k.trim().eq_ignore_ascii_case("connection")
                                            && v.trim().eq_ignore_ascii_case("close")
                                    })
                                });
                                while raw.len() < h_end + cl {
                                    if stop_c.load(Ordering::SeqCst) {
                                        break;
                                    }
                                    match stream.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                ErrorKind::WouldBlock | ErrorKind::TimedOut
                                            ) =>
                                        {
                                            if stop_c.load(Ordering::SeqCst)
                                                || wait_started.elapsed()
                                                    >= Duration::from_secs(10)
                                            {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                                if raw.len() < h_end + cl {
                                    break;
                                }
                                let body_str =
                                    String::from_utf8_lossy(&raw[h_end..h_end + cl]).into_owned();
                                raw.drain(..h_end + cl);

                                let cur = inflight_c.fetch_add(1, Ordering::SeqCst) + 1;
                                peak_c.fetch_max(cur, Ordering::SeqCst);
                                let seq = count_c.fetch_add(1, Ordering::SeqCst);
                                let (status, body) = handler_c(seq, &body_str);
                                inflight_c.fetch_sub(1, Ordering::SeqCst);

                                let status_line = match status {
                                    200 => "200 OK",
                                    400 => "400 Bad Request",
                                    413 => "413 Payload Too Large",
                                    _ => "500 Internal Server Error",
                                };
                                let conn_hdr = if close_conn { "close" } else { "keep-alive" };
                                let resp = format!(
                                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                if stream.write_all(resp.as_bytes()).is_err()
                                    || stream.flush().is_err()
                                    || close_conn
                                {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        (addr, stop, req_count, peak_inflight, handle)
    }

    fn stop_concurrent_http_test_server(
        addr: std::net::SocketAddr,
        stop: &AtomicBool,
        server: std::thread::JoinHandle<()>,
    ) {
        stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250));
        let _ = server.join();
    }

    #[test]
    fn slice_b1_t7_four_way_concurrency_monotonic_progress_and_deterministic_order() {
        let profile = TestProfile::new();
        let first_req_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let last_resp_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let first_req_bg = Arc::clone(&first_req_at);
        let last_resp_bg = Arc::clone(&last_resp_at);
        let (addr, stop, req_count, peak_inflight, server) =
            spawn_concurrent_http_test_server(move |_seq, body| {
                let req: Value = serde_json::from_str(body).unwrap();
                let rows: Vec<Value> =
                    serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
                let is_warmup = rows
                    .iter()
                    .any(|r| r["subject"].as_str() == Some("T7 Warmup"));
                let is_first_chunk = rows
                    .iter()
                    .any(|r| r["subject"].as_str() == Some("T7 Msg 00"));
                if !is_warmup {
                    {
                        let mut first = first_req_bg.lock().unwrap_or_else(|e| e.into_inner());
                        if first.is_none() {
                            *first = Some(Instant::now());
                        }
                    }
                    // 270ms vs 240ms (>1 Windows 15.625ms tick) keeps out-of-order completion deterministic
                    // and leaves ample headroom for Windows debug timer quantization.
                    std::thread::sleep(Duration::from_millis(if is_first_chunk {
                        270
                    } else {
                        240
                    }));
                    *last_resp_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                }
                let events: Vec<Value> = rows
                    .iter()
                    .map(|r| {
                        json!({
                            "source_token": r["source_token"],
                            "summary": format!("Summary {}", r["subject"].as_str().unwrap_or("")),
                            "open_actions": [],
                            "unclear": [],
                        })
                    })
                    .collect();
                (
                    200,
                    json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "content": json!({ "events": events }).to_string() }
                        }],
                        "usage": { "prompt_tokens": 120, "completion_tokens": 40 }
                    })
                    .to_string(),
                )
            },
        );
        write_test_ai_json(&profile.0, addr);

        let conn = create_test_mail_db(&profile.0);
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
             VALUES ('m-t7-warm', 'acct-1', 'INBOX', 100, 1, 'th-b1-t7-warm', 'T7 Warmup', 's', 'Alice <alice@example.invalid>', '[]', '[]', '2026-06-01T09:00:00Z', 1779999000000, 'Warmup body.', 1, 'header', 'Alice', 'alice@example.invalid')",
            [],
        )
        .unwrap();
        // 12 messages (~9 KB each -> 12 chunks) inserted out-of-chronological order to test sorting.
        let body_9k = "Concurrent timeline throughput check confirmed. ".repeat(185);
        for i in 0..12_i64 {
            let minute = 11 - i;
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, 'th-b1-t7', ?3, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?4, ?5, ?6, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    format!("m-t7-{i:02}"),
                    i + 1,
                    format!("T7 Msg {i:02}"),
                    format!("2026-06-01T10:{minute:02}:00Z"),
                    1_780_000_000_000_i64 + minute * 60_000,
                    format!("Body {i:02}: {body_9k}")
                ],
            )
            .unwrap();
        }
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        // Warm worker path once before timing the 12-chunk run.
        let prep_warm = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-t7-warm" }], "expandThreads": false },
                "options": { "title": "T7 Warmup", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen_warm = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_warm["manifestToken"],
                "optionsDigest": prep_warm["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev_warm = wait_job_terminal(&mut host, gen_warm["jobId"].as_str().unwrap());
        assert_eq!(ev_warm["phase"], "completed");
        req_count.store(0, Ordering::SeqCst);
        peak_inflight.store(0, Ordering::SeqCst);
        *first_req_at.lock().unwrap() = None;
        *last_resp_at.lock().unwrap() = None;

        let prep = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-t7-00" }], "expandThreads": true },
                "options": { "title": "T7 Throughput", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(prep["chunks"], 12);

        let gen = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep["manifestToken"],
                "optionsDigest": prep["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let job_id = gen["jobId"].as_str().unwrap().to_string();
        let ev = wait_job_terminal(&mut host, &job_id);
        assert_eq!(ev["phase"], "completed", "ev={ev}");
        assert_eq!(ev["calls"], 12);
        assert_eq!(req_count.load(Ordering::SeqCst), 12);

        let peak = peak_inflight.load(Ordering::SeqCst);
        assert!(
            (2..=MAX_TIMELINE_CONCURRENCY).contains(&peak),
            "expected 2 <= peak_inflight <= 4, got {peak}"
        );
        // Pure request window from first mock request arrival to last mock response completion
        // excludes build_timeline_http_client() cold start and SQLite NTFS fsync overhead.
        // Serial baseline = 12 * 240 ms = 2880 ms; require >= 2.5x speedup (<= 1152 ms).
        let first_at = first_req_at
            .lock()
            .unwrap()
            .expect("expected mock server to record first request timestamp");
        let last_at = last_resp_at
            .lock()
            .unwrap()
            .expect("expected mock server to record last response timestamp");
        let request_window = last_at.saturating_duration_since(first_at);
        assert!(
            request_window.as_secs_f64() * 2.5 <= 2.88,
            "expected >= 2.5x speedup vs 2880ms serial baseline across multi-wave concurrency, request_window={:?}",
            request_window
        );

        let progress_completed: Vec<u64> = host
            .events
            .iter()
            .filter(|(ch, v)| {
                ch == "timeline:progress"
                    && v.get("jobId").and_then(Value::as_str) == Some(job_id.as_str())
                    && v.get("phase").and_then(Value::as_str) == Some("extracting")
            })
            .map(|(_, v)| v["completed"].as_u64().unwrap())
            .collect();
        let expected_prog: Vec<u64> = (0..=12).collect();
        assert_eq!(progress_completed, expected_prog);

        let got = handle_get(&mut host, &json!({ "id": ev["timelineId"] })).unwrap();
        let events_arr = got["document"]["events"].as_array().unwrap();
        assert_eq!(events_arr.len(), 12);
        for (idx, item) in events_arr.iter().enumerate() {
            let expected_msg = 11 - idx;
            assert_eq!(
                item["summary"].as_str().unwrap(),
                format!("Summary T7 Msg {expected_msg:02}")
            );
            assert_eq!(
                item["occurred_at"].as_str().unwrap(),
                format!("2026-06-01T10:{idx:02}:00.000Z")
            );
        }

        // Verify worker-scoped reqwest::Client stays clean across sequential worker runtime Drops.
        let prep2 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-t7-00" }], "expandThreads": false },
                "options": { "title": "T7 Reuse", "language": "en", "displayTimezone": "UTC", "keywords": "reuse" }
            }),
        )
        .unwrap();
        let gen2 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep2["manifestToken"],
                "optionsDigest": prep2["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev2 = wait_job_terminal(&mut host, gen2["jobId"].as_str().unwrap());
        assert_eq!(ev2["phase"], "completed", "sequential reuse failed: {ev2}");

        stop_concurrent_http_test_server(addr, &stop, server);
    }

    #[test]
    fn slice_b1_t8_shared_usage_guard_budget_edge_and_fail_fast_cancel() {
        // 1. Direct SharedUsageGuard atomic pre-reservation prevents 4-way OUTPUT_TOKENS overspend.
        let shared_calls = Arc::new(AtomicUsize::new(0));
        let guard = SharedUsageGuard::new(
            shared_calls,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Instant::now(),
        );
        {
            let mut s = guard.state.lock().unwrap();
            s.output_tokens_actual = OUTPUT_TOKENS - 1_200;
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (reserved_ok, blocked_budget) = rt.block_on(async {
            let barrier = Arc::new(tokio::sync::Barrier::new(4));
            let mut js = tokio::task::JoinSet::new();
            for _ in 0..4 {
                let g = guard.clone();
                let b = Arc::clone(&barrier);
                js.spawn(async move {
                    b.wait().await;
                    let (res, _) = g.try_reserve("extraction", 512, 120)?;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    res.reconcile(120, 500, "{}")?;
                    Ok::<_, TimelineError>(())
                });
            }
            let mut ok = 0usize;
            let mut budget_errs = 0usize;
            while let Some(res) = js.join_next().await {
                match res.unwrap() {
                    Ok(()) => ok += 1,
                    Err(e) if e.code == "timeline-budget" => budget_errs += 1,
                    Err(other) => panic!("unexpected err: {other:?}"),
                }
            }
            (ok, budget_errs)
        });
        assert_eq!(reserved_ok, 2);
        assert_eq!(blocked_budget, 2);
        let final_out = guard.state.lock().unwrap().output_tokens_actual;
        assert_eq!(final_out, OUTPUT_TOKENS - 200);
        assert!(final_out <= OUTPUT_TOKENS);

        let make_ok_body = |body: &str, max_tok_cap: Option<usize>| -> String {
            let req: Value = serde_json::from_str(body).unwrap();
            let rows: Vec<Value> =
                serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
            let events: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "source_token": r["source_token"],
                        "summary": "Ok.",
                        "open_actions": [],
                        "unclear": [],
                    })
                })
                .collect();
            let comp = if let Some(cap) = max_tok_cap {
                let max_tok = req["max_tokens"]
                    .as_u64()
                    .map_or(OUTPUT_PER_CALL, |v| v as usize);
                cap.min(max_tok)
            } else {
                40
            };
            json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": { "content": json!({ "events": events }).to_string() }
                }],
                "usage": { "prompt_tokens": 100, "completion_tokens": comp }
            })
            .to_string()
        };

        let profile = TestProfile::new();
        let conn = create_test_mail_db(&profile.0);
        let body_9k = "Edge budget & fail-fast verification message body. ".repeat(180);
        for i in 0..12_i64 {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, 'th-b1-t8', ?3, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?4, ?5, ?6, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    format!("m-t8-{i:02}"),
                    i + 1,
                    format!("T8 Msg {i:02}"),
                    format!("2026-06-01T11:{i:02}:00Z"),
                    1_780_000_000_000_i64 + i * 60_000,
                    format!("Msg {i:02}: {body_9k}")
                ],
            )
            .unwrap();
        }
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };

        // Run A: OUTPUT_TOKENS boundary rejects queued concurrent calls before hitting all 12.
        let (addr_a, stop_a, req_a, _peak_a, server_a) =
            spawn_concurrent_http_test_server(move |_seq, body| {
                (200, make_ok_body(body, Some(3_900)))
            });
        write_test_ai_json(&profile.0, addr_a);
        let prep_edge = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-t8-00" }], "expandThreads": true },
                "options": { "title": "T8 Edge", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(prep_edge["chunks"], 12);
        let gen_edge = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_edge["manifestToken"],
                "optionsDigest": prep_edge["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev_edge = wait_job_terminal(&mut host, gen_edge["jobId"].as_str().unwrap());
        assert_eq!(ev_edge["phase"], "failed", "ev_edge={ev_edge}");
        assert_eq!(ev_edge["code"], "timeline-budget");
        assert_eq!(ev_edge["budget"]["kind"], "output-tokens");
        let sent_edge = req_a.load(Ordering::SeqCst);
        assert!(
            sent_edge < 12,
            "expected budget pre-reserve / fail-fast to block queued chunks (<12), sent={sent_edge}",
        );
        stop_concurrent_http_test_server(addr_a, &stop_a, server_a);

        // Run B: Fail-fast on 2nd request error aborts 2000ms in-flight calls and keeps queued chunks unsent.
        // Dedicated server avoids cross-run stale TCP packets; timing starts on first request arrival.
        let first_req_b: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let first_req_b_bg = Arc::clone(&first_req_b);
        let stop_b_flag = Arc::new(AtomicBool::new(false));
        let stop_b_sleep = Arc::clone(&stop_b_flag);
        let (addr_b, stop_b, req_b, _peak_b, server_b) =
            spawn_concurrent_http_test_server(move |seq, body| {
                {
                    let mut first = first_req_b_bg.lock().unwrap_or_else(|e| e.into_inner());
                    if first.is_none() {
                        *first = Some(Instant::now());
                    }
                }
                if seq == 1 {
                    return (500, json!({ "error": "boom" }).to_string());
                }
                sleep_unless_stopped(Duration::from_millis(2000), &stop_b_sleep);
                (200, make_ok_body(body, None))
            });
        write_test_ai_json(&profile.0, addr_b);
        let prep_fail = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-t8-00" }], "expandThreads": true },
                "options": { "title": "T8 FailFast", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen_fail = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_fail["manifestToken"],
                "optionsDigest": prep_fail["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev_fail = wait_job_terminal(&mut host, gen_fail["jobId"].as_str().unwrap());
        let fail_window = first_req_b
            .lock()
            .unwrap()
            .expect("expected first request arrival in fail-fast run")
            .elapsed();
        assert_eq!(ev_fail["phase"], "failed", "ev_fail={ev_fail}");
        let sent_fail = req_b.load(Ordering::SeqCst);
        assert!(
            (2..=MAX_TIMELINE_CONCURRENCY).contains(&sent_fail),
            "queued chunks must not be sent after 2nd request fails, sent={sent_fail}"
        );
        assert!(
            fail_window < Duration::from_millis(1000),
            "expected in-flight 2000ms requests to abort immediately, took {:?}",
            fail_window
        );
        stop_b_flag.store(true, Ordering::SeqCst);
        stop_concurrent_http_test_server(addr_b, &stop_b, server_b);

        // Run C: timeline:cancel aborts 2000ms in-flight requests, leaves queued chunks unsent, and frees ActiveJobGuard.
        let stop_c_flag = Arc::new(AtomicBool::new(false));
        let stop_c_sleep = Arc::clone(&stop_c_flag);
        let (addr_c, stop_c, req_c, _peak_c, server_c) =
            spawn_concurrent_http_test_server(move |_seq, body| {
                sleep_unless_stopped(Duration::from_millis(2000), &stop_c_sleep);
                (200, make_ok_body(body, None))
            });
        write_test_ai_json(&profile.0, addr_c);
        let prep_cancel = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-t8-00" }], "expandThreads": true },
                "options": { "title": "T8 Cancel", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen_cancel = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_cancel["manifestToken"],
                "optionsDigest": prep_cancel["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let cancel_job_id = gen_cancel["jobId"].as_str().unwrap().to_string();
        let wait_c = Instant::now();
        while req_c.load(Ordering::SeqCst) < 1 {
            assert!(
                wait_c.elapsed() < Duration::from_secs(15),
                "timed out waiting for first request in cancel run"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let cancel_started = Instant::now();
        let cancelled = handle_cancel(&mut host, &json!({ "jobId": &cancel_job_id })).unwrap();
        assert_eq!(cancelled["cancelled"], true);
        let ev_cancel = wait_job_terminal(&mut host, &cancel_job_id);
        let cancel_elapsed = cancel_started.elapsed();
        assert_eq!(ev_cancel["phase"], "cancelled", "ev_cancel={ev_cancel}");
        assert_eq!(ev_cancel["code"], "timeline-cancelled");
        let sent_cancel = req_c.load(Ordering::SeqCst);
        assert!(
            (1..=MAX_TIMELINE_CONCURRENCY).contains(&sent_cancel),
            "queued chunks must not send after cancel, sent={sent_cancel}"
        );
        assert!(
            cancel_elapsed < Duration::from_millis(1000),
            "expected 2000ms in-flight requests to abort immediately on cancel, took {:?}",
            cancel_elapsed
        );
        stop_c_flag.store(true, Ordering::SeqCst);
        stop_concurrent_http_test_server(addr_c, &stop_c, server_c);

        // Verify ActiveJobGuard did NOT leak timeline-busy lock after failure or cancel.
        let (addr_d, stop_d, _req_d, _peak_d, server_d) =
            spawn_concurrent_http_test_server(move |_seq, body| (200, make_ok_body(body, None)));
        write_test_ai_json(&profile.0, addr_d);
        let prep_after = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-t8-00" }], "expandThreads": false },
                "options": { "title": "After Cancel", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen_after = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_after["manifestToken"],
                "optionsDigest": prep_after["optionsDigest"],
                "acceptPartial": false
            }),
        );
        assert!(
            gen_after.is_ok(),
            "ActiveJobGuard leaked busy lock: {gen_after:?}"
        );
        let ev_after = wait_job_terminal(&mut host, gen_after.unwrap()["jobId"].as_str().unwrap());
        assert_eq!(ev_after["phase"], "completed", "ev_after={ev_after}");
        stop_concurrent_http_test_server(addr_d, &stop_d, server_d);
    }

    #[test]
    fn slice_b1_t9_isolated_result_cache_and_invalidations() {
        let profile = TestProfile::new();
        let (addr, stop, req_count, _peak, server) = spawn_concurrent_http_test_server(
            move |_seq, body| {
                let req: Value = serde_json::from_str(body).unwrap();
                let rows: Vec<Value> =
                    serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
                let events: Vec<Value> = rows
                    .iter()
                    .map(|r| {
                        json!({
                            "source_token": r["source_token"],
                            "summary": format!("Model output for {}", r["subject"].as_str().unwrap_or("")),
                            "open_actions": [],
                            "unclear": [],
                        })
                    })
                    .collect();
                (
                    200,
                    json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "content": json!({ "events": events }).to_string() }
                        }],
                        "usage": { "prompt_tokens": 80, "completion_tokens": 30 }
                    })
                    .to_string(),
                )
            },
        );
        write_test_ai_json(&profile.0, addr);

        let conn = create_test_mail_db(&profile.0);
        conn.execute(
            "INSERT INTO accounts VALUES ('acct-2', 'other@example.invalid', 2000)",
            [],
        )
        .unwrap();
        for (id, acct, thr) in [("m-a1", "acct-1", "th-1"), ("m-a2", "acct-2", "th-2")] {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, ?2, 'INBOX', 1, 1, ?3, 'Shared Subject', 's', 'Alice <alice@example.invalid>', '[]', '[]', '2026-06-01T10:00:00Z', 1780000000000, 'Exact same message content for cache isolation test.', 1, 'header', 'Alice', 'alice@example.invalid')",
                params![id, acct, thr],
            )
            .unwrap();
        }
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };

        // Run 1: populate cache for acct-1 m-a1.
        let prep1 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-a1" }], "expandThreads": false },
                "options": { "title": "Cache Run 1", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen1 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep1["manifestToken"],
                "optionsDigest": prep1["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev1 = wait_job_terminal(&mut host, gen1["jobId"].as_str().unwrap());
        assert_eq!(ev1["phase"], "completed");
        assert_eq!(ev1["calls"], 1);
        assert_eq!(req_count.load(Ordering::SeqCst), 1);
        let tid1 = ev1["timelineId"].as_str().unwrap().to_string();

        // Run 2: same snapshot/language/focus/model with new title & timezone -> 0 HTTP calls + new timelineId.
        let prep2 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-a1" }], "expandThreads": false },
                "options": { "title": "Cache Run 2", "language": "en", "displayTimezone": "Asia/Hong_Kong" }
            }),
        )
        .unwrap();
        let gen2 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep2["manifestToken"],
                "optionsDigest": prep2["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev2 = wait_job_terminal(&mut host, gen2["jobId"].as_str().unwrap());
        assert_eq!(ev2["phase"], "completed");
        assert_eq!(ev2["calls"], 0);
        assert_eq!(req_count.load(Ordering::SeqCst), 1);
        let tid2 = ev2["timelineId"].as_str().unwrap().to_string();
        assert_ne!(tid2, tid1);
        let got2 = handle_get(&mut host, &json!({ "id": &tid2 })).unwrap();
        assert_eq!(got2["document"]["title"], "Cache Run 2");
        assert_eq!(got2["document"]["display_timezone"], "Asia/Hong_Kong");

        // Cross-account isolation: acct-2 with identical body must NOT hit acct-1 cache.
        let prep_a2 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-2", "messageId": "m-a2" }], "expandThreads": false },
                "options": { "title": "Acct 2", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen_a2 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_a2["manifestToken"],
                "optionsDigest": prep_a2["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev_a2 = wait_job_terminal(&mut host, gen_a2["jobId"].as_str().unwrap());
        assert_eq!(ev_a2["phase"], "completed");
        assert_eq!(ev_a2["calls"], 1);
        assert_eq!(req_count.load(Ordering::SeqCst), 2);

        // Invalidation (1): prepare before edit, then edit message -> generate rejects stale manifest;
        // re-prepare after edit -> cache MISS.
        let prep_stale = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-a1" }], "expandThreads": false },
                "options": { "title": "Stale Check", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let db = Connection::open(profile.0.join("mail.sqlite")).unwrap();
        db.execute(
            "UPDATE messages SET text_body = 'Edited message content invalidates cache.' WHERE id = 'm-a1'",
            [],
        )
        .unwrap();
        drop(db);
        let stale_err = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_stale["manifestToken"],
                "optionsDigest": prep_stale["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap_err();
        assert_eq!(stale_err.code, "timeline-source-changed");
        assert_eq!(req_count.load(Ordering::SeqCst), 2);

        let prep3 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-a1" }], "expandThreads": false },
                "options": { "title": "Edited Msg", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen3 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep3["manifestToken"],
                "optionsDigest": prep3["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev3 = wait_job_terminal(&mut host, gen3["jobId"].as_str().unwrap());
        assert_eq!(ev3["phase"], "completed");
        assert_eq!(ev3["calls"], 1);
        assert_eq!(req_count.load(Ordering::SeqCst), 3);

        // Invalidation (2): switching model in ai.json misses cache.
        std::fs::write(
            profile.0.join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": format!("http://{addr}/v1"),
                "model": "synthetic-model-v2",
                "apiKey": "sk-synthetic"
            }))
            .unwrap(),
        )
        .unwrap();
        let prep4 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-a1" }], "expandThreads": false },
                "options": { "title": "Model v2", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen4 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep4["manifestToken"],
                "optionsDigest": prep4["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev4 = wait_job_terminal(&mut host, gen4["jobId"].as_str().unwrap());
        assert_eq!(ev4["phase"], "completed");
        assert_eq!(ev4["calls"], 1);
        assert_eq!(req_count.load(Ordering::SeqCst), 4);
        let tid4 = ev4["timelineId"].as_str().unwrap().to_string();

        // Invalidation (3): timeline:delete clears digest entry from result_cache.
        handle_delete(&mut host, &json!({ "id": &tid4 })).unwrap();
        let prep5 = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-a1" }], "expandThreads": false },
                "options": { "title": "After Delete", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let gen5 = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep5["manifestToken"],
                "optionsDigest": prep5["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap();
        let ev5 = wait_job_terminal(&mut host, gen5["jobId"].as_str().unwrap());
        assert_eq!(ev5["phase"], "completed");
        assert_eq!(ev5["calls"], 1);
        assert_eq!(req_count.load(Ordering::SeqCst), 5);

        // Invalidation (4): deleting a cached source message blocks stale manifest generation.
        let prep_del_msg = handle_prepare(
            &mut host,
            &json!({
                "selection": { "messages": [{ "accountId": "acct-2", "messageId": "m-a2" }], "expandThreads": false },
                "options": { "title": "Before Delete Msg", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let db = Connection::open(profile.0.join("mail.sqlite")).unwrap();
        db.execute("DELETE FROM messages WHERE id = 'm-a2'", [])
            .unwrap();
        drop(db);
        let del_err = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_del_msg["manifestToken"],
                "optionsDigest": prep_del_msg["optionsDigest"],
                "acceptPartial": false
            }),
        )
        .unwrap_err();
        assert_eq!(del_err.code, "timeline-source-changed");
        assert_eq!(req_count.load(Ordering::SeqCst), 5);

        // Bounded LRU eviction: cap MAX_TIMELINE_CACHE_ENTRIES = 16 evicts least-recently-used key.
        let mut cache = TimelineResultCache::default();
        for i in 0..=MAX_TIMELINE_CACHE_ENTRIES {
            cache.insert(format!("k-{i}"), format!("d-{i}"), json!({ "idx": i }));
            if i == 0 {
                // Touch k-0 only once at insertion; touch k-1 before overflow so k-0 is LRU.
            } else if i == 1 {
                assert!(cache.get("k-1").is_some());
            }
        }
        assert_eq!(cache.entries.len(), MAX_TIMELINE_CACHE_ENTRIES);
        assert!(cache.get("k-0").is_none(), "LRU entry k-0 must be evicted");
        assert!(
            cache.get("k-1").is_some(),
            "recently read entry must remain"
        );

        stop_concurrent_http_test_server(addr, &stop, server);
    }

    #[test]
    fn r14_w2b_case_25_messages_prepare_and_synthesize_budget_consistency() {
        let profile = TestProfile::new();
        let case_calls = Arc::new(AtomicUsize::new(0));
        let case_ref = Arc::clone(&case_calls);

        let (addr, stop, req_count, _max_inflight, server) = spawn_concurrent_http_test_server(
            move |_seq, body| {
                let req: Value = serde_json::from_str(body).unwrap();
                let msgs = req["messages"].as_array().unwrap();
                let sys = msgs[0]["content"].as_str().unwrap();
                let user_rows: Vec<Value> =
                    serde_json::from_str(msgs[1]["content"].as_str().unwrap()).unwrap();

                if sys.contains("Prepare a case overview") {
                    case_ref.fetch_add(1, Ordering::SeqCst);
                    let cited_id = if user_rows[0].get("current_status").is_some() {
                        user_rows[0]["current_status"][0]["source_message_ids"][0]
                            .as_str()
                            .unwrap()
                    } else {
                        user_rows[0]["source_message_ids"][0].as_str().unwrap()
                    };
                    let report = json!({
                        "current_status": [{ "text": "Batch case status synthesized.", "uncertainty": "Remaining messages pending.", "source_message_ids": [cited_id] }],
                        "follow_ups": [],
                        "gaps": [],
                        "dates": []
                    });
                    return (
                        200,
                        json!({
                            "choices": [{ "finish_reason": "stop", "message": { "content": report.to_string() } }],
                            "usage": { "prompt_tokens": 2200, "completion_tokens": 120 }
                        })
                        .to_string(),
                    );
                }

                let events: Vec<Value> = user_rows
                    .iter()
                    .map(|r| {
                        let tok = r["source_token"].as_str().unwrap_or("");
                        let is_short = r["text"].as_str().is_some_and(|t| t.len() < 200);
                        if is_short {
                            return json!({
                                "source_token": tok,
                                "summary": format!("Short update {tok} confirmed."),
                                "open_actions": [format!("Confirm schedule {tok}")],
                                "unclear": [],
                            });
                        }
                        let actions: Vec<String> = (0..6)
                            .map(|k| format!("Action {tok}-{k}: {}", "A".repeat(200)))
                            .collect();
                        json!({
                            "source_token": tok,
                            "summary": format!("Summary {tok}: {}", "S".repeat(380)),
                            "open_actions": actions,
                            "unclear": [
                                format!("Unclear 1 {tok}: {}", "U".repeat(120)),
                                format!("Unclear 2 {tok}: {}", "V".repeat(120)),
                            ],
                        })
                    })
                    .collect();
                (
                    200,
                    json!({
                        "choices": [{ "finish_reason": "stop", "message": { "content": json!({ "events": events }).to_string() } }],
                        "usage": { "prompt_tokens": 1800, "completion_tokens": 450 }
                    })
                    .to_string(),
                )
            },
        );
        write_test_ai_json(&profile.0, addr);

        let conn = create_test_mail_db(&profile.0);
        let big_single = "Unique clause detail for single-chunk extraction.\n".repeat(190);
        let cjk_mid = "合約條款確認與付款期限審查明細紀錄。\n".repeat(95);
        let mod_body = "Deliverable schedule and review notes.\n".repeat(45);

        let mut big_sel = Vec::new();
        let mut cjk_sel = Vec::new();
        let mut mod_sel = Vec::new();
        let mut short_100_sel = Vec::new();
        for i in 0..25_i64 {
            let big_id = format!("m-w2b-big-{i:02}");
            let cjk_id = format!("m-w2b-cjk-{i:02}");
            let mod_id = format!("m-w2b-mod-{i:02}");
            for (uid_off, id, body) in [
                (100, &big_id, format!("Big {i}: {big_single}")),
                (200, &cjk_id, format!("案號{i}: {cjk_mid}")),
                (300, &mod_id, format!("Mod {i}: {mod_body}")),
            ] {
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                     VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?3, ?4, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?5, ?6, ?7, 1, 'header', 'Alice', 'alice@example.invalid')",
                    params![
                        id,
                        uid_off + i,
                        format!("th-{id}"),
                        format!("Subj {id}"),
                        format!("2026-06-03T10:{:02}:00Z", i),
                        1_780_200_000_000_i64 + i * 1000,
                        body
                    ],
                )
                .unwrap();
            }
            big_sel.push(json!({ "accountId": "acct-1", "messageId": big_id, "phase": "main" }));
            cjk_sel.push(json!({ "accountId": "acct-1", "messageId": cjk_id, "phase": "main" }));
            mod_sel.push(json!({ "accountId": "acct-1", "messageId": mod_id, "phase": "main" }));
        }
        for i in 0..100_i64 {
            let sid = format!("m-w2b-short-{i:03}");
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body, body_complete, date_source, from_display_name, from_address)
                 VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?3, ?4, 's', 'Alice <alice@example.invalid>', '[]', '[]', ?5, ?6, ?7, 1, 'header', 'Alice', 'alice@example.invalid')",
                params![
                    sid,
                    400 + i,
                    format!("th-{sid}"),
                    format!("Short {i}"),
                    format!("2026-06-04T{:02}:{:02}:00Z", i / 60, i % 60),
                    1_780_300_000_000_i64 + i * 1000,
                    format!("Short update {i}: confirm Friday invoice approval and reply if schedule changed.")
                ],
            )
            .unwrap();
            short_100_sel.push(json!({ "accountId": "acct-1", "messageId": sid, "phase": "main" }));
        }
        drop(conn);

        let mut host = SecretMapHost {
            profile: profile.0.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        let ctx = handle_prepare(
            &mut host,
            &json!({
                "contextOnly": true,
                "selection": { "messages": [mod_sel[0].clone()], "expandThreads": false },
                "options": { "title": "W2bCtx", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let ctx_tok = ctx["manifestToken"].clone();

        // 1. Over-call-count 25-msg case is rejected cleanly at prepare (0 AI calls).
        let prep_calls = handle_prepare(
            &mut host,
            &json!({
                "manifestToken": ctx_tok,
                "selection": { "messages": big_sel, "expandThreads": false },
                "options": { "title": "W2bCalls", "language": "en", "displayTimezone": "UTC", "mode": "case" }
            }),
        )
        .unwrap();
        assert_eq!(
            prep_calls["processing"]["planned"], false,
            "prep_calls={prep_calls}"
        );
        assert_eq!(prep_calls["budget"]["kind"], "call-count");
        assert_eq!(prep_calls["budget"]["actual"], CALLS_LIMIT + 1);
        let gen_calls_err = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_calls["manifestToken"],
                "optionsDigest": prep_calls["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true
            }),
        )
        .unwrap_err();
        assert_eq!(gen_calls_err.code, "timeline-budget");
        assert_eq!(req_count.load(Ordering::SeqCst), 0);

        // 2. Over-token 25-msg CJK case is rejected cleanly at prepare (0 AI calls).
        let prep_tokens = handle_prepare(
            &mut host,
            &json!({
                "manifestToken": prep_calls["manifestToken"],
                "selection": { "messages": cjk_sel, "expandThreads": false },
                "options": { "title": "W2bTokens", "language": "zh-Hant", "displayTimezone": "UTC", "mode": "case" }
            }),
        )
        .unwrap();
        assert_eq!(
            prep_tokens["processing"]["planned"], false,
            "prep_tokens={prep_tokens}"
        );
        assert_eq!(prep_tokens["budget"]["kind"], "input-tokens");
        let gen_tok_err = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_tokens["manifestToken"],
                "optionsDigest": prep_tokens["optionsDigest"],
                "acceptPartial": true,
                "reviewed": true
            }),
        )
        .unwrap_err();
        assert_eq!(gen_tok_err.code, "timeline-budget");
        assert_eq!(req_count.load(Ordering::SeqCst), 0);

        // 3. Passing 25-msg case runs Map-Reduce (5 leaves + 1 reduce = 6 case calls <= 6 reserved) to completion.
        let prep_ok = handle_prepare(
            &mut host,
            &json!({
                "manifestToken": prep_tokens["manifestToken"],
                "selection": { "messages": mod_sel, "expandThreads": false },
                "options": { "title": "W2bOk", "language": "en", "displayTimezone": "UTC", "mode": "case" }
            }),
        )
        .unwrap();
        assert_eq!(prep_ok["processing"]["planned"], true, "prep_ok={prep_ok}");
        assert!(prep_ok.get("budget").is_none());
        let reserved_case = {
            let st = state_for_profile(Some(&profile.0)).unwrap();
            let lock = st.lock().unwrap();
            let entry = lock
                .manifests
                .get(prep_ok["manifestToken"].as_str().unwrap())
                .unwrap();
            crate::extract::est_case_calls_for_sources(&entry.sources)
        };
        let gen_ok = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_ok["manifestToken"],
                "optionsDigest": prep_ok["optionsDigest"],
                "acceptPartial": false,
                "reviewed": true
            }),
        )
        .unwrap();
        let ev_ok = wait_job_terminal(&mut host, gen_ok["jobId"].as_str().unwrap());
        assert_eq!(ev_ok["phase"], "completed", "ev_ok={ev_ok}");
        let actual_case = case_calls.load(Ordering::SeqCst);
        assert!(
            (4..=reserved_case).contains(&actual_case),
            "expected actual case calls in 4..={reserved_case}, got {actual_case}"
        );
        assert!(ev_ok["calls"].as_u64().unwrap() <= CALLS_LIMIT as u64);

        // 4. 100 short messages in Case mode preserve high capacity (no false call/token rejection).
        case_calls.store(0, Ordering::SeqCst);
        let prep_short = handle_prepare(
            &mut host,
            &json!({
                "manifestToken": prep_ok["manifestToken"],
                "selection": { "messages": short_100_sel, "expandThreads": false },
                "options": { "title": "W2bShort100", "language": "en", "displayTimezone": "UTC", "mode": "case" }
            }),
        )
        .unwrap();
        assert_eq!(
            prep_short["processing"]["planned"], true,
            "prep_short={prep_short}"
        );
        assert!(prep_short.get("budget").is_none());
        let reserved_short = {
            let st = state_for_profile(Some(&profile.0)).unwrap();
            let lock = st.lock().unwrap();
            let entry = lock
                .manifests
                .get(prep_short["manifestToken"].as_str().unwrap())
                .unwrap();
            crate::extract::est_case_calls_for_sources(&entry.sources)
        };
        assert!(
            reserved_short <= 6,
            "expected <=6 case calls for 100 short messages, got {reserved_short}"
        );
        let gen_short = handle_generate(
            &mut host,
            &json!({
                "manifestToken": prep_short["manifestToken"],
                "optionsDigest": prep_short["optionsDigest"],
                "acceptPartial": false,
                "reviewed": true
            }),
        )
        .unwrap();
        let ev_short = wait_job_terminal(&mut host, gen_short["jobId"].as_str().unwrap());
        assert_eq!(ev_short["phase"], "completed", "ev_short={ev_short}");
        assert!(case_calls.load(Ordering::SeqCst) <= reserved_short);
        assert!(ev_short["calls"].as_u64().unwrap() <= 12);

        stop_concurrent_http_test_server(addr, &stop, server);
    }

    #[test]
    fn pending_events_ring_buffer_caps_at_256_and_retains_newest() {
        let profile = TestProfile::new();
        let st = state_for_profile(Some(&profile.0)).unwrap();
        let events_buf = {
            let lock = st.lock().unwrap();
            Arc::clone(&lock.pending_events)
        };
        let total = MAX_PENDING_EVENTS + 44;
        for seq in 0..total {
            emit_timeline_progress_event(None, &events_buf, json!({ "seq": seq }));
        }
        {
            let q = events_buf.lock().unwrap();
            assert_eq!(q.len(), MAX_PENDING_EVENTS);
            assert_eq!(q.front().unwrap()["seq"], 44);
            assert_eq!(q.back().unwrap()["seq"], total - 1);
        }

        struct RecordingHost {
            profile: PathBuf,
            events: Vec<(String, Value)>,
        }
        impl SpokeHost for RecordingHost {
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

        let mut host = RecordingHost {
            profile: profile.0.clone(),
            events: Vec::new(),
        };
        drain_progress_events(&mut host);
        assert_eq!(host.events.len(), MAX_PENDING_EVENTS);
        assert_eq!(host.events.first().unwrap().0, "timeline:progress");
        assert_eq!(host.events.first().unwrap().1["seq"], 44);
        assert_eq!(host.events.last().unwrap().1["seq"], total - 1);
        assert!(events_buf.lock().unwrap().is_empty());
    }

    #[test]
    fn finish_job_retry_records_deferred_finish_and_recovers_stale_running_job() {
        let profile = TestProfile::new();
        let db_path = profile.0.join("mail.sqlite");
        let backup_path = profile.0.join("mail.sqlite.hidden");
        {
            let conn = Connection::open(&db_path).unwrap();
            migrate(&conn).unwrap();
            start_job(&conn, "job-stuck-1", 1, "2026-12-25T00:00:00Z").unwrap();
        }
        let st = state_for_profile(Some(&profile.0)).unwrap();

        // Hide mail.sqlite so finish_job fails across all retry attempts.
        std::fs::rename(&db_path, &backup_path).unwrap();
        let ok = finish_job_with_retry_delays(
            None,
            &profile.0,
            &st,
            "job-stuck-1",
            "completed",
            7,
            &[0, 1, 1],
        );
        assert!(!ok, "expected finish_job_with_retry_delays to return false when DB unavailable");
        {
            let lock = st.lock().unwrap();
            assert_eq!(lock.pending_job_finishes.len(), 1);
            assert_eq!(lock.pending_job_finishes[0].job_id, "job-stuck-1");
            assert_eq!(lock.pending_job_finishes[0].state, "completed");
            assert_eq!(lock.pending_job_finishes[0].calls, 7);
        }

        // Restore mail.sqlite and verify deferred flush updates the stuck running row accurately.
        std::fs::rename(&backup_path, &db_path).unwrap();
        let conn = open_timeline_db(&profile.0).unwrap();
        // Reset row back to running (migrate marks running -> interrupted) to verify deferred flush directly.
        conn.execute(
            "UPDATE main.timeline_jobs SET state = 'running', calls = 0 WHERE id = 'job-stuck-1'",
            [],
        )
        .unwrap();
        {
            let mut lock = st.lock().unwrap();
            let applied = flush_pending_job_finishes_on_conn(&conn, &mut lock.pending_job_finishes);
            assert_eq!(applied, 1);
            assert!(lock.pending_job_finishes.is_empty());
        }
        let (state_row, calls_row): (String, i64) = conn
            .query_row(
                "SELECT state, calls FROM main.timeline_jobs WHERE id = 'job-stuck-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_row, "completed");
        assert_eq!(calls_row, 7);
    }
}
