use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat};
use morrow_ipc_dispatcher::{
    spoke::{AsyncEventSink, SpokeHost},
    Window,
};
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::crypto::{is_valid_uuid, new_uuid_v4, write_atomic_nofollow};
use crate::db_store::{
    account_by_id, delete_timeline, finish_job, get_timeline, inspect_search_tokens,
    list_timelines, load_ai_status, message_by_id, namespace, open_timeline_db,
    open_timeline_db_readonly, public_identity, save_timeline, search_messages, source_records,
    start_job, thread_messages, AiEndpointConfig, MailRow,
};
use crate::export::{export_html, export_json, export_markdown, export_pdf_bytes};
use crate::extract::{
    build_case_request, build_request, hash_json, is_valid_iana_timezone, language_name,
    limits_json, parse_model_json, plan_chunks, prepare_plan, reduce_repeated_quotes,
    validate_candidates, validate_case_report, PreparedPlan, SourceItem, TimelineError,
    CALLS_LIMIT, CAPTURE_BYTES, INPUT_BYTES, INPUT_TOKENS, JOB_MS, MESSAGES_LIMIT, OUTPUT_PER_CALL,
    OUTPUT_TOKENS, PROMPT_VERSION, REQUEST_BYTES, REQUEST_MS, SOURCE_BYTES, THREADS_LIMIT,
};
use crate::timeline::{case_evidence, date_evidence, merge_parts, sort_events, Candidate, Event};

const MAX_MANIFESTS: usize = 8;
const MANIFEST_TTL: Duration = Duration::from_secs(300);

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
    blocked: Option<crate::extract::BudgetDetail>,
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

struct ProfileTimelineState {
    session_nonce: String,
    manifests: HashMap<String, ManifestEntry>,
    jobs: HashMap<String, ActiveJob>,
    pending_events: Arc<Mutex<Vec<Value>>>,
}

impl ProfileTimelineState {
    fn try_new() -> Result<Self, TimelineError> {
        Ok(Self {
            session_nonce: new_uuid_v4()
                .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?,
            manifests: HashMap::new(),
            jobs: HashMap::new(),
            pending_events: Arc::new(Mutex::new(Vec::new())),
        })
    }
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
    let events: Vec<Value> = {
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

fn account_stamp(account: &crate::db_store::AccountRow) -> String {
    hash_json(&json!([account.id, account.email, account.created_at]))
}

fn assert_manifest_live(conn: &Connection, entry: &ManifestEntry) -> Result<(), TimelineError> {
    if Instant::now() > entry.expires_at {
        return Err(TimelineError::new(
            "timeline-manifest",
            "Timeline preparation expired. Review the selection again.",
        ));
    }
    for (acct_id, stamp, _) in &entry.account_stamps {
        let acct = account_by_id(conn, acct_id)?
            .ok_or_else(|| TimelineError::new("timeline-source-changed", "Mailbox changed."))?;
        if &account_stamp(&acct) != stamp {
            return Err(TimelineError::new(
                "timeline-source-changed",
                "Mailbox changed.",
            ));
        }
    }
    for rec in &entry.records {
        let row = message_by_id(conn, &rec.id)?.ok_or_else(|| {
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
    let conn = open_timeline_db(&profile_dir)?;

    let st = state_for_profile(Some(&profile_dir))?;
    let secret_reader = |acct: &str| host.read_secret(acct);
    let session_nonce = {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        lock.session_nonce.clone()
    };
    let ai_status = load_ai_status(Some(&profile_dir), &secret_reader, &session_nonce)?;

    let prev_tok = obj
        .get("manifestToken")
        .map(|tok_val| validate_token_str(Some(tok_val)))
        .transpose()?;
    let prev_entry = if let Some(tok) = prev_tok.as_deref() {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        Some(get_live_manifest(&conn, &lock.manifests, tok)?.clone())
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
        for r in ref_msgs {
            let mid = r["messageId"].as_str().unwrap_or("");
            let acct = r["accountId"].as_str().unwrap_or("");
            let row = message_by_id(&conn, mid)?.ok_or_else(|| {
                TimelineError::new("timeline-source-changed", "Selected message not found.")
            })?;
            if row.account_id != acct {
                return Err(TimelineError::new(
                    "timeline-source-changed",
                    "Message account mismatch.",
                ));
            }
            seeds.push((row, false));
        }
    }

    let mut matched = 0usize;
    let expand = sel["expandThreads"].as_bool().unwrap_or(false);
    if let Some(search_val) = sel.get("search").filter(|v| !v.is_null()) {
        let q = search_val["query"].as_str().unwrap_or("");
        let acct = search_val.get("accountId").and_then(Value::as_str);
        let toks = inspect_search_tokens(q)?;
        let found = search_messages(&conn, acct, &toks)?;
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
            thread_messages(&conn, &seed.account_id, &seed.thread_id)?
        } else if from_search {
            match message_by_id(&conn, &seed.id)? {
                Some(full) => vec![full],
                None => vec![seed],
            }
        } else {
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

    let rows = dedupe_rows(collected.into_values().collect());
    let mut account_map: HashMap<String, crate::db_store::AccountRow> = HashMap::new();
    let mut account_order: Vec<String> = Vec::new();
    let mut source_thread_counts: HashMap<String, usize> = HashMap::new();
    let mut source_thread_order: Vec<String> = Vec::new();
    let mut records = Vec::with_capacity(rows.len());
    let mut sources = Vec::new();
    let mut omitted = Vec::new();
    let mut missing_bodies = 0usize;
    let mut invalid_metadata = 0usize;
    let mut body_bytes = 0usize;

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

    for selected in &rows {
        let row = message_by_id(&conn, &selected.id)?.ok_or_else(|| {
            TimelineError::new("timeline-source-changed", "Message changed during capture.")
        })?;
        if !account_map.contains_key(&row.account_id) {
            let acct = account_by_id(&conn, &row.account_id)?
                .ok_or_else(|| TimelineError::new("timeline-source-changed", "Account changed."))?;
            account_order.push(acct.id.clone());
            account_map.insert(acct.id.clone(), acct);
        }
        let acct = &account_map[&row.account_id];
        let raw_tid = if row.thread_id.is_empty() {
            row.id.as_str()
        } else {
            row.thread_id.as_str()
        };
        let thread_pub_id = public_identity(&conn, acct, "thread", raw_tid)?;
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
        if context_only {
            continue;
        }

        let text = row.plain_text();
        let complete = row.body_complete == 1
            && !text.trim().is_empty()
            && row.body_warning.as_deref().unwrap_or("").is_empty();
        if !complete {
            missing_bodies += 1;
            omitted.push((row.account_id.clone(), row.id.clone()));
            continue;
        }

        let to_list = match parse_mailboxes(&row.to_json) {
            Ok(v) => v,
            Err(_) => {
                invalid_metadata += 1;
                continue;
            }
        };
        let cc_list = match parse_mailboxes(&row.cc_json) {
            Ok(v) => v,
            Err(_) => {
                invalid_metadata += 1;
                continue;
            }
        };
        if row.subject.chars().count() > 500 {
            invalid_metadata += 1;
            continue;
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
        let msg_pub_id = public_identity(
            &conn,
            acct,
            if is_provider {
                "provider-message"
            } else {
                "local-message"
            },
            if is_provider {
                row.gmail_id.as_deref().unwrap_or("")
            } else {
                row.id.as_str()
            },
        )?;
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

        body_bytes += text.len();
        if body_bytes > CAPTURE_BYTES {
            return Err(TimelineError::budget(
                "capture-bytes",
                body_bytes,
                CAPTURE_BYTES,
            ));
        }

        sources.push(SourceItem {
            event_id: new_uuid_v4()
                .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?,
            source_thread_id: thread_pub_id,
            source_message_id: msg_pub_id,
            occurred_at: ev_date.date,
            date_source: date_source_str,
            from: from_val,
            to: to_list,
            cc: cc_list,
            via_alias: None,
            attachments,
            phase,
            subject: row.subject.clone(),
            text,
            extraction_text: None,
            repeated_quote_blocks: 0,
        });
    }

    if body_bytes > SOURCE_BYTES {
        sources = reduce_repeated_quotes(&sources);
        let lit: usize = sources
            .iter()
            .map(|s| s.extraction_text.as_ref().map_or(s.text.len(), String::len))
            .sum();
        if lit > SOURCE_BYTES {
            return Err(TimelineError::budget("source-bytes", lit, SOURCE_BYTES));
        }
    }

    let coverage = json!({
        "selected_message_count": rows.len(),
        "included_message_count": sources.len(),
        "omitted_message_count": rows.len().saturating_sub(sources.len()),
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

    let mut plan: Option<PreparedPlan> = None;
    let mut blocked: Option<crate::extract::BudgetDetail> = None;
    if !context_only && !sources.is_empty() {
        match prepare_plan(&sources, language, Some(&focus), mode == "case") {
            Ok(p) => plan = Some(p),
            Err(e) if e.budget.is_some() => blocked = e.budget,
            Err(e) => return Err(e),
        }
    }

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
        json!({
            "planned": false,
            "sourceBytes": body_bytes,
            "omittedRepeatBlocks": sources.iter().map(|s| s.repeated_quote_blocks).sum::<usize>(),
            "messages": sources.iter().map(|s| json!({
                "subject": s.subject,
                "from": s.from,
                "occurredAt": s.occurred_at,
                "bodyBytes": s.text.len(),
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
    let conn = open_timeline_db(profile_dir)?;
    let st = state_for_profile(Some(profile_dir))?;
    let lock = st.lock().unwrap_or_else(|e| e.into_inner());
    let _ = get_live_manifest(&conn, &lock.manifests, &tok)?;
    Ok(json!({ "valid": true }))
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
    let conn = open_timeline_db_readonly(profile_dir)?;
    let st = state_for_profile(Some(profile_dir))?;
    let root_account_id = {
        let lock = st.lock().unwrap_or_else(|e| e.into_inner());
        let entry = get_live_manifest(&conn, &lock.manifests, &tok)?;
        entry.root_account_id.clone().ok_or_else(|| {
            TimelineError::new("timeline-query", "Case search requires one mailbox.")
        })?
    };

    let found = search_messages(&conn, Some(&root_account_id), &toks)?;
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
    let conn = open_timeline_db(profile_dir)?;
    let st = state_for_profile(Some(profile_dir))?;

    let row = if let Some(tok_val) = obj.get("manifestToken") {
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
            let entry = get_live_manifest(&conn, &lock.manifests, &tok)?;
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
        let row = message_by_id(&conn, &mid)?.ok_or_else(|| {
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
        row
    } else {
        if obj.contains_key("messageId") {
            return Err(TimelineError::new(
                "timeline-input",
                "Unexpected messageId.",
            ));
        }
        let id = validate_token_str(obj.get("id"))?;
        let src_id = validate_token_str(obj.get("sourceMessageId"))?;
        let (doc, _) = get_timeline(&conn, &id)?;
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
        let mut found: Option<MailRow> = None;
        for (rec_msg_id, rec_acct_id, _, rec_fp) in source_records(&conn, &id)? {
            let Some(candidate) = message_by_id(&conn, &rec_msg_id)? else {
                continue;
            };
            let Some(acct) = account_by_id(&conn, &rec_acct_id)? else {
                continue;
            };
            if candidate.account_id != rec_acct_id || candidate.fingerprint() != rec_fp {
                continue;
            }
            let is_provider = candidate.draft_pending == 0
                && candidate.gmail_id.as_deref().is_some_and(|g| !g.is_empty());
            let pub_id = public_identity(
                &conn,
                &acct,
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
            )?;
            if pub_id == src_id {
                found = Some(candidate);
                break;
            }
        }
        found.ok_or_else(|| {
            TimelineError::new("timeline-source-changed", "Original source changed.")
        })?
    };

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
    let conn = open_timeline_db(profile_dir)?;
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

    for (acct_id, stamp, _) in &entry.account_stamps {
        let acct = account_by_id(&conn, acct_id)?
            .ok_or_else(|| TimelineError::new("timeline-source-changed", "Mailbox changed."))?;
        if &account_stamp(&acct) != stamp {
            return Err(TimelineError::new(
                "timeline-source-changed",
                "Mailbox changed.",
            ));
        }
    }

    let omitted_ids: HashSet<&str> = entry.omitted.iter().map(|(_, mid)| mid.as_str()).collect();
    for rec in &entry.records {
        if omitted_ids.contains(rec.id.as_str()) {
            continue;
        }
        let row = message_by_id(&conn, &rec.id)?.ok_or_else(|| {
            TimelineError::new("timeline-source-changed", "Selected message changed.")
        })?;
        if row.account_id != rec.account_id || row.fingerprint() != rec.fingerprint {
            return Err(TimelineError::new(
                "timeline-source-changed",
                "Selected message changed.",
            ));
        }
    }

    let mut refreshed_records = entry.records.clone();
    for (acct_id, msg_id) in &entry.omitted {
        let row = message_by_id(&conn, msg_id)?.ok_or_else(|| {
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
        if let Some(rec) = refreshed_records.iter_mut().find(|r| r.id == row.id) {
            rec.fingerprint = row.fingerprint();
        }
    }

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
    let conn = open_timeline_db(&profile_dir)?;
    let secret_reader = |acct: &str| host.read_secret(acct);
    let st = state_for_profile(Some(&profile_dir))?;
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

    let (entry, ns, focus, plan, job_id, cancelled, notify, events_buf) = {
        let mut lock = st.lock().unwrap_or_else(|e| e.into_inner());
        let active_entry = get_live_manifest(&conn, &lock.manifests, &tok)?;
        if active_entry.context_only
            || active_entry.consumed
            || active_entry.options_digest != opts_digest
        {
            return Err(TimelineError::new(
                "timeline-manifest",
                "Prepare the timeline again.",
            ));
        }
        if active_entry.options.get("mode").and_then(Value::as_str) == Some("case") && !reviewed {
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
        if active_entry.consent_token != ai_status.token {
            return Err(TimelineError::new(
                "ai-consent-required",
                "AI consent changed.",
            ));
        }

        let ns = namespace(&conn)?;
        let lang = active_entry.options["language"]
            .as_str()
            .unwrap_or("en")
            .to_string();
        let focus = json!({
            "keywords": active_entry.options.get("keywords").and_then(Value::as_str).unwrap_or(""),
            "contact_emails": active_entry.options.get("contactEmails").cloned().unwrap_or_else(|| json!([])),
        });
        let case_mode = active_entry.case_scope.is_some();
        let plan = plan_chunks(&active_entry.sources, &lang, Some(&focus), case_mode)?;

        let job_id = new_uuid_v4()
            .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?;
        start_job(&conn, &job_id, 1, &now_iso_utc())?;

        let cloned = {
            let m = lock.manifests.get_mut(&tok).expect("checked");
            m.consumed = true;
            m.expires_at = Instant::now() + Duration::from_millis(JOB_MS + 300_000);
            m.clone()
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        lock.jobs.insert(
            job_id.clone(),
            ActiveJob {
                manifest_token: tok.clone(),
                cancelled: Arc::clone(&cancelled),
                notify: Arc::clone(&notify),
            },
        );
        let events_buf = Arc::clone(&lock.pending_events);
        (cloned, ns, focus, plan, job_id, cancelled, notify, events_buf)
    };
    let async_sink = host.async_event_sink();
    let start_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_bg = Arc::clone(&start_gate);
    let st_bg = Arc::clone(&st);
    let tok_bg = tok.clone();
    let job_id_bg = job_id.clone();
    if std::thread::Builder::new()
        .name("timeline-ai-worker".to_owned())
        .spawn(move || {
            run_generation_worker(
                profile_dir,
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
            );
        })
        .is_err()
    {
        finish_job(&conn, &job_id, "failed", 0);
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
            "total": plan.len(),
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
    events_buf: &Mutex<Vec<Value>>,
    val: Value,
) {
    if let Some(sink) = async_sink {
        sink("timeline:progress", val);
    } else {
        let mut q = events_buf.lock().unwrap_or_else(|e| e.into_inner());
        q.push(val);
    }
}

#[allow(clippy::too_many_arguments)]
struct ActiveJobGuard {
    profile_dir: PathBuf,
    st: Arc<Mutex<ProfileTimelineState>>,
    manifest_token: String,
    job_id: String,
    async_sink: Option<AsyncEventSink>,
    events_buf: Arc<Mutex<Vec<Value>>>,
    calls: usize,
    finished: bool,
}

impl ActiveJobGuard {
    fn finish(&mut self, state_str: &str, calls: usize) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.calls = calls;
        if let Ok(conn) = open_timeline_db(&self.profile_dir) {
            finish_job(&conn, &self.job_id, state_str, calls);
        }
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
            self.finish("failed", self.calls);
            emit_timeline_progress_event(
                self.async_sink.as_ref(),
                &self.events_buf,
                json!({
                    "jobId": self.job_id,
                    "phase": "failed",
                    "code": "timeline-failed",
                    "calls": self.calls,
                }),
            );
        }
    }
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
    events_buf: Arc<Mutex<Vec<Value>>>,
    async_sink: Option<AsyncEventSink>,
    start_gate: Arc<(Mutex<bool>, Condvar)>,
) {
    let mut job_guard = ActiveJobGuard {
        profile_dir: profile_dir.clone(),
        st: Arc::clone(&st),
        manifest_token: manifest_token.clone(),
        job_id: job_id.clone(),
        async_sink: async_sink.clone(),
        events_buf: Arc::clone(&events_buf),
        calls: 0,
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

    let push_event = |val: Value| emit_timeline_progress_event(async_sink.as_ref(), &events_buf, val);

    let mut calls = 0usize;
    let outcome: Result<String, TimelineError> = (|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| TimelineError::new("timeline-failed", "Async runtime error."))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| TimelineError::new("timeline-failed", "HTTP client error."))?;

        let language = entry.options["language"].as_str().unwrap_or("en");
        let case_mode = entry.case_scope.is_some();
        let chunks = plan_chunks(&entry.sources, language, Some(&focus), case_mode)?;
        let mut usage = ExtractionUsage::default();
        let started = Instant::now();

        let source_texts: HashMap<String, String> = entry
            .sources
            .iter()
            .map(|s| (s.source_message_id.clone(), s.text.clone()))
            .collect();

        let mut all_candidates: Vec<Candidate> = Vec::new();
        for (idx, chunk) in chunks.iter().enumerate() {
            if cancelled.load(Ordering::SeqCst) {
                return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
            }
            push_event(json!({
                "jobId": job_id,
                "phase": "extracting",
                "completed": idx,
                "total": chunks.len(),
                "calls": usage.calls,
            }));
            let comp = crate::extract::compact_quotes(chunk);
            let expected_tokens: Vec<String> = comp
                .rows
                .iter()
                .filter_map(|r| {
                    r.get("source_token")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .collect();
            let parsed = rt.block_on(call_model_with_retry(
                &client,
                &ai_cfg,
                &profile_dir,
                &entry,
                &cancelled,
                &notify,
                &mut usage,
                started,
                "extraction",
                |retry, cat| build_request(&comp.rows, language, Some(&focus), false, retry, cat),
                |parsed| validate_candidates(&parsed, &expected_tokens),
            ))?;
            all_candidates.extend(parsed);
        }

        let mut events: Vec<Event> = Vec::with_capacity(entry.sources.len());

        for (m_idx, src) in entry.sources.iter().enumerate() {
            let item = merge_parts(&src.source_message_id, &all_candidates)
                .map_err(|code| TimelineError::new(code, "Missing extraction result."))?;
            let mut summary = item.summary;
            let mut open_actions: Vec<String> =
                item.open_actions.into_iter().map(str::to_owned).collect();
            let mut unclear: Vec<String> = item.unclear.into_iter().map(str::to_owned).collect();

            if summary.chars().count() > 500 || open_actions.len() > 25 || unclear.len() > 25 {
                push_event(json!({
                    "jobId": job_id,
                    "phase": "merging",
                    "completed": m_idx,
                    "total": entry.sources.len(),
                    "calls": usage.calls,
                }));
                let part_objs: Vec<Value> = item
                    .parts
                    .iter()
                    .map(|p| json!({ "summary": p.summary, "open_actions": p.open_actions, "unclear": p.unclear }))
                    .collect();
                let cons_rows = vec![json!({
                    "source_token": src.source_message_id,
                    "text": serde_json::to_string(&part_objs).unwrap_or_else(|_| "[]".into()),
                })];
                let expected = vec![src.source_message_id.clone()];
                let consolidated = rt.block_on(call_model_with_retry(
                    &client,
                    &ai_cfg,
                    &profile_dir,
                    &entry,
                    &cancelled,
                    &notify,
                    &mut usage,
                    started,
                    "consolidation",
                    |retry, cat| {
                        build_request(&cons_rows, language, Some(&focus), true, retry, cat)
                    },
                    |parsed| validate_candidates(&parsed, &expected),
                ))?;
                let first = consolidated
                    .into_iter()
                    .next()
                    .ok_or_else(|| TimelineError::validation("consolidation", "reference", 2))?;
                summary = first.summary;
                open_actions = first.open_actions;
                unclear = first.unclear;
            }

            let ds = match src.date_source.as_str() {
                "header" => crate::timeline::SourceDate::Header,
                "received" => crate::timeline::SourceDate::Received,
                "cached_unknown" => crate::timeline::SourceDate::CachedUnknown,
                _ => crate::timeline::SourceDate::Unknown,
            };
            events.push(Event {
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

        sort_events(&mut events);

        let schema_version = if case_mode { "1.1.0" } else { "1.0.0" };
        let timeline_id = new_uuid_v4()
            .map_err(|_| TimelineError::new("timeline-failed", "System CSPRNG unavailable."))?;
        let events_json: Vec<Value> = entry
            .sources
            .iter()
            .filter_map(|src| {
                events
                    .iter()
                    .find(|e| e.source_message_id == src.source_message_id)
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
            let ev_rows = case_evidence(&events);
            let serialized_rows: Vec<Value> = ev_rows
                .into_iter()
                .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
                .collect();
            let lang_full = language_name(language).unwrap_or("English");
            let allowed_ids: HashSet<String> =
                events.iter().map(|e| e.source_message_id.clone()).collect();
            let report = rt.block_on(call_model_with_retry(
                &client,
                &ai_cfg,
                &profile_dir,
                &entry,
                &cancelled,
                &notify,
                &mut usage,
                started,
                "case",
                |retry, cat| Ok(build_case_request(&serialized_rows, lang_full, retry, cat)),
                |parsed| validate_case_report(&parsed, &allowed_ids, Some(&source_texts)),
            ))?;
            Some(report)
        } else {
            None
        };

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

        let conn = open_timeline_db(&profile_dir)?;
        assert_manifest_live(&conn, &entry)?;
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
        let usage_val = json!({
            "calls": usage.calls,
            "inputBytes": usage.input_bytes,
            "outputTokens": usage.output_tokens,
            "reportedInputTokens": usage.reported_input_tokens,
            "reportedOutputTokens": usage.reported_output_tokens,
        });
        save_timeline(
            &conn,
            &doc,
            &rec_tuples,
            &entry.snapshot_digest,
            PROMPT_VERSION,
            &usage_val,
        )?;
        calls = usage.calls;
        Ok(timeline_id)
    })();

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
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, TimelineError> {
    let mut out = Vec::new();
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
        }
        let next_chunk = tokio::select! {
            _ = notify.notified() => {
                return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
            }
            res = resp.chunk() => {
                if cancelled.load(Ordering::SeqCst) {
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

#[derive(Default)]
struct ExtractionUsage {
    calls: usize,
    input_bytes: usize,
    output_tokens: usize,
    reported_input_tokens: usize,
    reported_output_tokens: usize,
}

#[allow(clippy::too_many_arguments)]
async fn call_model_with_retry<T>(
    client: &reqwest::Client,
    ai_cfg: &AiEndpointConfig,
    profile_dir: &Path,
    entry: &ManifestEntry,
    cancelled: &Arc<AtomicBool>,
    notify: &Arc<tokio::sync::Notify>,
    usage: &mut ExtractionUsage,
    started: Instant,
    stage: &'static str,
    build_msgs: impl Fn(bool, Option<&str>) -> Result<Vec<Value>, TimelineError>,
    validate_fn: impl Fn(Value) -> Result<T, &'static str>,
) -> Result<T, TimelineError> {
    let mut retry_cat: Option<&'static str> = None;
    for attempt in 0..2 {
        if cancelled.load(Ordering::SeqCst) {
            return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
        }
        {
            let conn = open_timeline_db(profile_dir)?;
            assert_manifest_live(&conn, entry)?;
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if elapsed_ms >= JOB_MS {
            return Err(TimelineError::budget(
                "duration-ms",
                elapsed_ms as usize,
                JOB_MS as usize,
            ));
        }
        if usage.calls >= CALLS_LIMIT {
            return Err(TimelineError::budget(
                "call-count",
                usage.calls.saturating_add(1),
                CALLS_LIMIT,
            ));
        }

        let messages = build_msgs(attempt > 0, retry_cat)?;
        let input_bytes = serde_json::to_vec(&messages).map_or(0, |b| b.len());
        let output_limit = OUTPUT_PER_CALL.min(OUTPUT_TOKENS.saturating_sub(usage.output_tokens));
        if input_bytes > REQUEST_BYTES {
            let kind = if stage == "extraction" {
                "request-bytes"
            } else {
                "consolidation-bytes"
            };
            return Err(TimelineError::budget(kind, input_bytes, REQUEST_BYTES));
        }
        let next_input_bytes = usage.input_bytes.saturating_add(input_bytes);
        if next_input_bytes > INPUT_BYTES {
            return Err(TimelineError::budget(
                "input-bytes",
                next_input_bytes,
                INPUT_BYTES,
            ));
        }
        if output_limit < 512 {
            return Err(TimelineError::budget(
                "output-tokens",
                usage.output_tokens.saturating_add(512),
                OUTPUT_TOKENS,
            ));
        }
        usage.calls = usage.calls.saturating_add(1);
        usage.input_bytes = next_input_bytes;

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

        let resp = tokio::select! {
            _ = notify.notified() => {
                return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
            }
            res = req_fut => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(TimelineError::new("timeline-cancelled", "Cancelled."));
                }
                res.map_err(|_| TimelineError::new("timeline-failed", "AI request failed."))?
            }
        };

        if !resp.status().is_success() {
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

        let body_bytes =
            read_timeline_bounded_bytes(resp, max_wire_bytes, notify, cancelled).await?;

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
        if text_owned.len() > 160 * 1024 {
            return Err(TimelineError::new(
                "timeline-failed",
                "AI response exceeds output limit.",
            ));
        }
        if comp_toks > output_limit {
            return Err(TimelineError::budget(
                "output-tokens",
                comp_toks,
                output_limit,
            ));
        }
        usage.output_tokens = usage.output_tokens.saturating_add(if comp_toks > 0 {
            comp_toks
        } else {
            output_limit
        });
        usage.reported_input_tokens = usage.reported_input_tokens.saturating_add(prompt_toks);
        usage.reported_output_tokens = usage.reported_output_tokens.saturating_add(comp_toks);
        if usage.output_tokens > OUTPUT_TOKENS {
            return Err(TimelineError::budget(
                "output-tokens",
                usage.output_tokens,
                OUTPUT_TOKENS,
            ));
        }
        if usage.reported_input_tokens > INPUT_TOKENS {
            return Err(TimelineError::budget(
                "input-tokens",
                usage.reported_input_tokens,
                INPUT_TOKENS,
            ));
        }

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
    let conn = open_timeline_db(profile_dir)?;
    list_timelines(&conn)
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
    let conn = open_timeline_db(profile_dir)?;
    let (doc, rev) = get_timeline(&conn, &id)?;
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
        .ok_or_else(|| TimelineError::new("timeline-failed", "Profile directory unavailable."))?;
    let conn = open_timeline_db(profile_dir)?;
    delete_timeline(&conn, &id)?;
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
    let conn = open_timeline_db(profile_dir)?;
    let (doc, current_rev) = get_timeline(&conn, &id)?;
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
        let (_, latest_rev) = get_timeline(&conn, &id)?;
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
mod tests {
    use super::*;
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
                st: st_bg,
                manifest_token: tok_bg,
                job_id: job_bg,
                async_sink: None,
                events_buf: events_bg,
                calls: 2,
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
}
