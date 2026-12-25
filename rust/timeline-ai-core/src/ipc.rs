use morrow_ipc_dispatcher::{domain::error_envelope, spoke::SpokeHost, Window};
use morrow_storage_core::MailDbEngine;
use serde_json::{json, Value};

#[cfg(test)]
use crate::db_store::open_timeline_db_readonly;
use crate::db_store::{
    messages_by_ids_batch, source_records, table_exists, with_timeline_db_read, CachedSchema,
};
use crate::extract::TimelineError;
use crate::service;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const MAX_TRACKED_READER_TOKENS: usize = 256;

struct ReaderTokenStore {
    entries: HashMap<String, (PathBuf, String)>,
    order: VecDeque<String>,
}

static READER_MANIFEST_TOKENS: LazyLock<Mutex<ReaderTokenStore>> = LazyLock::new(|| {
    Mutex::new(ReaderTokenStore {
        entries: HashMap::new(),
        order: VecDeque::new(),
    })
});
static READER_JOBS: LazyLock<Mutex<ReaderTokenStore>> = LazyLock::new(|| {
    Mutex::new(ReaderTokenStore {
        entries: HashMap::new(),
        order: VecDeque::new(),
    })
});

fn canonical_profile_key(profile_dir: &Path) -> PathBuf {
    std::fs::canonicalize(profile_dir).unwrap_or_else(|_| profile_dir.to_path_buf())
}

fn record_reader_token(
    store: &LazyLock<Mutex<ReaderTokenStore>>,
    profile_dir: &Path,
    token: &str,
    account_id: &str,
) {
    if token.is_empty() || account_id.is_empty() {
        return;
    }
    if let Ok(mut guard) = store.lock() {
        let key = token.to_owned();
        if !guard.entries.contains_key(&key) {
            while guard.entries.len() >= MAX_TRACKED_READER_TOKENS {
                if let Some(oldest) = guard.order.pop_front() {
                    guard.entries.remove(&oldest);
                } else {
                    guard.entries.clear();
                    break;
                }
            }
            guard.order.push_back(key.clone());
        }
        guard.entries.insert(
            key,
            (canonical_profile_key(profile_dir), account_id.to_owned()),
        );
    }
}

fn token_matches_reader(
    store: &LazyLock<Mutex<ReaderTokenStore>>,
    profile_dir: &Path,
    token: Option<&str>,
    seed_acc: &str,
) -> bool {
    let Some(tok) = token.filter(|t| !t.is_empty()) else {
        return false;
    };
    let canon = canonical_profile_key(profile_dir);
    store.lock().is_ok_and(|guard| {
        guard
            .entries
            .get(tok)
            .is_some_and(|(dir, acct)| dir == &canon && acct == seed_acc)
    })
}

fn timeline_belongs_to_account(
    host: &dyn SpokeHost,
    profile_dir: &Path,
    timeline_id: &str,
    seed_acc: &str,
) -> Result<bool, TimelineError> {
    if timeline_id.is_empty() || seed_acc.is_empty() {
        return Ok(false);
    }
    let engine = host
        .storage_handle()
        .and_then(|h| MailDbEngine::from_storage_handle(&h));
    let cancel = host.request_cancel_token();
    with_timeline_db_read(engine.as_deref(), cancel.as_ref(), profile_dir, |conn| {
        let has_sources: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'timeline_sources')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .map_err(|_| TimelineError::new("timeline-failed", "Source lookup failed."))?;
        if !has_sources {
            return Ok(false);
        }
        let records = source_records(conn, timeline_id)?;
        Ok(!records.is_empty() && records.iter().all(|(_, acct_id, _, _)| acct_id == seed_acc))
    })
}

fn reader_prepare_selection_matches(
    host: &dyn SpokeHost,
    profile_dir: &Path,
    payload: &Value,
    seed_acc: &str,
) -> Result<bool, TimelineError> {
    let Some(sel) = payload.get("selection").and_then(Value::as_object) else {
        return Ok(false);
    };
    let mut scoped = false;
    let mut msg_ids: Vec<&str> = Vec::new();
    if let Some(msgs) = sel.get("messages").and_then(Value::as_array) {
        if !msgs.is_empty() {
            for m in msgs {
                if m.get("accountId").and_then(Value::as_str) != Some(seed_acc) {
                    return Ok(false);
                }
                if let Some(mid) = m
                    .get("messageId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    msg_ids.push(mid);
                }
            }
            scoped = true;
        }
    }
    if let Some(search) = sel.get("search").filter(|v| !v.is_null()) {
        if search.get("accountId").and_then(Value::as_str) != Some(seed_acc) {
            return Ok(false);
        }
        scoped = true;
    }
    if scoped && !msg_ids.is_empty() {
        let engine = host
            .storage_handle()
            .and_then(|h| MailDbEngine::from_storage_handle(&h));
        let cancel = host.request_cancel_token();
        let all_match = with_timeline_db_read(
            engine.as_deref(),
            cancel.as_ref(),
            profile_dir,
            |conn| {
                let schema = CachedSchema::load(conn);
                let found = messages_by_ids_batch(conn, &schema, &msg_ids)?;
                Ok(!found.values().any(|row| row.account_id != seed_acc))
            },
        )?;
        if !all_match {
            return Ok(false);
        }
    }
    Ok(scoped)
}

/// Handles IPC channels owned by the `timeline-ai-core` spoke (`B3-1`).
/// Allows `Window::Main`, and `Window::Reader` for `seed_acc`-scoped channels
/// (`timeline:{check,search,source,prepare,generate,cancel,list,get,export}`).
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    let window = host.window();
    if window == Window::Reader {
        if !matches!(
            channel,
            "timeline:check"
                | "timeline:search"
                | "timeline:source"
                | "timeline:prepare"
                | "timeline:generate"
                | "timeline:cancel"
                | "timeline:list"
                | "timeline:get"
                | "timeline:export"
        ) {
            return None;
        }
    } else if window != Window::Main {
        return None;
    }

    if serde_json::to_vec(payload).map_or(true, |b| b.len() > 128_000) {
        return Some(timeline_error_reply(
            channel,
            TimelineError::new("timeline-input", "Timeline request exceeds 128 KB limit."),
        ));
    }

    let reader_seed_acc = if window == Window::Reader {
        let Some(seed) = host.reader_seed() else {
            return Some(timeline_error_reply(
                channel,
                TimelineError::new("invalid", "Reader window is not bound."),
            ));
        };
        let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
        let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
        if seed_acc.is_empty() || seed_msg.is_empty() {
            return Some(timeline_error_reply(
                channel,
                TimelineError::new("invalid", "Reader window is not bound."),
            ));
        }
        let Some(profile_dir) = host.profile_dir().map(Path::to_path_buf) else {
            return Some(timeline_error_reply(
                channel,
                TimelineError::new("timeline-failed", "Profile directory unavailable."),
            ));
        };
        let deny = || {
            timeline_error_reply(
                channel,
                TimelineError::new("invalid", "Action does not belong to this reader."),
            )
        };
        let allowed = match channel {
            "timeline:list" => true,
            "timeline:prepare" => {
                let prev_tok_ok = match payload.get("manifestToken") {
                    Some(v) => token_matches_reader(
                        &READER_MANIFEST_TOKENS,
                        &profile_dir,
                        v.as_str(),
                        seed_acc,
                    ),
                    None => true,
                };
                if prev_tok_ok {
                    match reader_prepare_selection_matches(host, &profile_dir, payload, seed_acc) {
                        Ok(ok) => ok,
                        Err(err) => return Some(timeline_error_reply(channel, err)),
                    }
                } else {
                    false
                }
            }
            "timeline:check" | "timeline:search" | "timeline:generate" => token_matches_reader(
                &READER_MANIFEST_TOKENS,
                &profile_dir,
                payload.get("manifestToken").and_then(Value::as_str),
                seed_acc,
            ),
            "timeline:cancel" => token_matches_reader(
                &READER_JOBS,
                &profile_dir,
                payload.get("jobId").and_then(Value::as_str),
                seed_acc,
            ),
            "timeline:get" | "timeline:export" => {
                if channel == "timeline:export"
                    && (payload.get("targetPath").is_some() || payload.get("path").is_some())
                    && !host.timeline_export_shell_authorized()
                {
                    return Some(timeline_error_reply(
                        channel,
                        TimelineError::new(
                            "invalid",
                            "Timeline export path requires a shell save dialog.",
                        ),
                    ));
                }
                let tid = payload.get("id").and_then(Value::as_str).unwrap_or("");
                match timeline_belongs_to_account(host, &profile_dir, tid, seed_acc) {
                    Ok(belongs) => belongs,
                    Err(err) => return Some(timeline_error_reply(channel, err)),
                }
            }
            "timeline:source" => {
                if let Some(tok_val) = payload.get("manifestToken") {
                    token_matches_reader(
                        &READER_MANIFEST_TOKENS,
                        &profile_dir,
                        tok_val.as_str(),
                        seed_acc,
                    )
                } else {
                    let tid = payload.get("id").and_then(Value::as_str).unwrap_or("");
                    match timeline_belongs_to_account(host, &profile_dir, tid, seed_acc) {
                        Ok(belongs) => belongs,
                        Err(err) => return Some(timeline_error_reply(channel, err)),
                    }
                }
            }
            _ => false,
        };
        if !allowed {
            return Some(deny());
        }
        Some((profile_dir, seed_acc.to_owned()))
    } else {
        None
    };

    let result = match channel {
        "timeline:check" => service::handle_check(host, payload),
        "timeline:search" => service::handle_search(host, payload),
        "timeline:source" => service::handle_source(host, payload),
        "timeline:prepare" => service::handle_prepare(host, payload),
        "timeline:download" => service::handle_download(host, payload),
        "timeline:generate" => service::handle_generate(host, payload),
        "timeline:cancel" => service::handle_cancel(host, payload),
        "timeline:list" => service::handle_list(host, payload),
        "timeline:get" => service::handle_get(host, payload),
        "timeline:delete" => service::handle_delete(host, payload),
        "timeline:export" => service::handle_export(host, payload),
        _ => return None,
    };

    let result = match (result, reader_seed_acc) {
        (Ok(mut data), Some((profile_dir, seed_acc))) => {
            if channel == "timeline:prepare" {
                if let Some(tok) = data.get("manifestToken").and_then(Value::as_str) {
                    record_reader_token(&READER_MANIFEST_TOKENS, &profile_dir, tok, &seed_acc);
                }
            } else if channel == "timeline:generate" {
                if let Some(job_id) = data.get("jobId").and_then(Value::as_str) {
                    record_reader_token(&READER_JOBS, &profile_dir, job_id, &seed_acc);
                }
            } else if channel == "timeline:list" {
                if let Some(items) = data.as_array_mut() {
                    let engine = host
                        .storage_handle()
                        .and_then(|h| MailDbEngine::from_storage_handle(&h));
                    let cancel = host.request_cancel_token();
                    let list_res = with_timeline_db_read(
                        engine.as_deref(),
                        cancel.as_ref(),
                        &profile_dir,
                        |conn| {
                            if !table_exists(conn, "timeline_sources") {
                                items.clear();
                                return Ok(());
                            }
                            let mut filtered = Vec::with_capacity(items.len());
                            for item in items.drain(..) {
                                let tid = item.get("id").and_then(Value::as_str).unwrap_or("");
                                if tid.is_empty() {
                                    continue;
                                }
                                let records = source_records(conn, tid)?;
                                if !records.is_empty()
                                    && records
                                        .iter()
                                        .all(|(_, acct_id, _, _)| acct_id == &seed_acc)
                                {
                                    filtered.push(item);
                                }
                            }
                            *items = filtered;
                            Ok(())
                        },
                    );
                    if let Err(err) = list_res {
                        return Some(timeline_error_reply(channel, err));
                    }
                }
            }
            Ok(data)
        }
        (res, _) => res,
    };

    Some(match result {
        Ok(data) => json!({ "value": { "success": true, "data": data } }),
        Err(err) => timeline_error_reply(channel, err),
    })
}

fn timeline_error_reply(channel: &str, err: TimelineError) -> Value {
    let mut env = serde_json::to_value(error_envelope(err.code, err.message))
        .unwrap_or_else(|_| json!({ "success": false, "error": { "code": err.code, "message": err.message, "status": 0, "retryable": false } }));
    if let Some(err_obj) = env.get_mut("error").and_then(Value::as_object_mut) {
        if let Some(b) = err.budget {
            err_obj.insert(
                "budget".into(),
                json!({ "kind": b.kind, "actual": b.actual, "limit": b.limit }),
            );
        }
        if let Some(v) = err.validation {
            err_obj.insert(
                "validation".into(),
                json!({ "stage": v.stage, "category": v.category, "attempts": v.attempts }),
            );
        }
        if matches!(
            channel,
            "timeline:prepare" | "timeline:generate" | "timeline:download"
        ) {
            err_obj.insert("calls".into(), json!(0));
        }
    }
    json!({ "value": env })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempProfile(PathBuf);
    impl TempProfile {
        fn new(tag: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("morrow-b3-1-{tag}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(fs::canonicalize(&dir).unwrap_or(dir))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct StubHost {
        profile: PathBuf,
        events: Vec<(String, Value)>,
    }

    impl StubHost {
        fn new(profile: PathBuf) -> Self {
            Self {
                profile,
                events: Vec::new(),
            }
        }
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
        fn emit_event(&mut self, channel: &str, payload: Value) {
            self.events.push((channel.to_string(), payload));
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

    fn seed_mail_db(profile: &Path, endpoint: SocketAddr) {
        let ai_cfg = json!({
            "baseUrl": format!("http://{endpoint}/v1"),
            "model": "synthetic-timeline-1",
            "apiKey": "synthetic-key-0001",
            "authMode": "api_key"
        });
        fs::write(
            profile.join("ai.json"),
            serde_json::to_vec(&ai_cfg).unwrap(),
        )
        .unwrap();

        let db = Connection::open(profile.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, thread_id TEXT,
                 subject TEXT, from_addr TEXT, from_address TEXT, from_display_name TEXT,
                 to_json TEXT, cc_json TEXT, date_iso TEXT, date_source TEXT,
                 text_body TEXT, html_body TEXT, body_complete INTEGER, body_warning TEXT,
                 attachments_json TEXT
             );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES (?1, 'acct-1', 'INBOX', 'thr-1', 'Kickoff', 'Ada <ada@example.invalid>', 'ada@example.invalid', 'Ada', '[\"owner@example.invalid\"]', '[]', '2026-07-10T09:00:00Z', 'header', 'Please deliver milestone by July 15 2026.', NULL, 1, NULL, '[{\"filename\":\"plan.pdf\"}]')",
            params!["m-1"],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES (?1, 'acct-1', 'INBOX', 'thr-1', 'Followup', 'Bob <bob@example.invalid>', 'bob@example.invalid', 'Bob', '[\"ada@example.invalid\"]', '[]', '2026-07-11T12:00:00Z', 'header', 'Confirmed receipt; payment pending.', NULL, 1, NULL, '[]')",
            params!["m-2"],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES (?1, 'acct-1', 'INBOX', 'thr-2', 'Background note', 'Ada <ada@example.invalid>', 'ada@example.invalid', 'Ada', '[\"owner@example.invalid\"]', '[]', '2026-07-01T08:00:00Z', 'header', '', NULL, 0, NULL, '[]')",
            params!["m-3"],
        )
        .unwrap();
    }

    fn spawn_mock_model_server(
        handler: impl Fn(&str) -> (String, Duration) + Send + Sync + 'static,
    ) -> (SocketAddr, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        std::thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let h = Arc::clone(&handler);
                        std::thread::spawn(move || {
                            let mut buf = [0u8; 64 * 1024];
                            let mut req = Vec::new();
                            while let Ok(n) = stream.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                req.extend_from_slice(&buf[..n]);
                                if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                                    let head = String::from_utf8_lossy(&req[..pos]);
                                    let cl: usize = head
                                        .lines()
                                        .find_map(|l| {
                                            let (k, v) = l.split_once(':')?;
                                            k.eq_ignore_ascii_case("content-length")
                                                .then(|| v.trim().parse().ok())?
                                        })
                                        .unwrap_or(0);
                                    if req.len() >= pos + 4 + cl {
                                        break;
                                    }
                                }
                            }
                            let req_str = String::from_utf8_lossy(&req);
                            let body_str = req_str.split("\r\n\r\n").nth(1).unwrap_or("");
                            let (content_json, delay) = h(body_str);
                            if !delay.is_zero() {
                                std::thread::sleep(delay);
                            }
                            let resp_json = json!({
                                "choices": [{
                                    "finish_reason": "stop",
                                    "message": { "content": content_json }
                                }],
                                "usage": { "prompt_tokens": 50, "completion_tokens": 80 }
                            })
                            .to_string();
                            let http = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                resp_json.len(),
                                resp_json
                            );
                            let _ = stream.write_all(http.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (addr, stop)
    }

    fn wait_until_terminal(host: &mut StubHost, job_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = dispatch(host, "timeline:list", &json!({}));
            if let Some(ev) = host.events.iter().find(|(ch, v)| {
                ch == "timeline:progress"
                    && v["jobId"].as_str() == Some(job_id)
                    && matches!(
                        v["phase"].as_str(),
                        Some("completed" | "failed" | "cancelled")
                    )
            }) {
                return ev.1.clone();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for job {job_id}");
    }

    #[test]
    fn thread_timeline_end_to_end_prepare_generate_list_get_source_export_delete() {
        let profile = TempProfile::new("e2e");
        let (addr, stop) = spawn_mock_model_server(|body| {
            let req: Value = serde_json::from_str(body).unwrap();
            let user_rows: Vec<Value> =
                serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
            let events: Vec<Value> = user_rows
                .iter()
                .map(|r| {
                    json!({
                        "source_token": r["source_token"],
                        "summary": format!("Entry for {}", r["subject"].as_str().unwrap_or("")),
                        "open_actions": ["Confirm receipt"],
                        "unclear": [],
                    })
                })
                .collect();
            (json!({ "events": events }).to_string(), Duration::ZERO)
        });
        seed_mail_db(profile.path(), addr);
        let mut host = StubHost::new(profile.path().to_path_buf());

        let prep = dispatch(
            &mut host,
            "timeline:prepare",
            &json!({
                "selection": {
                    "messages": [{ "accountId": "acct-1", "messageId": "m-1" }],
                    "expandThreads": true
                },
                "options": {
                    "title": "Q3 Timeline",
                    "language": "en",
                    "displayTimezone": "Asia/Hong_Kong"
                }
            }),
        )
        .unwrap();
        assert_eq!(prep["value"]["success"], true);
        let token = prep["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();
        let digest = prep["value"]["data"]["optionsDigest"]
            .as_str()
            .unwrap()
            .to_string();

        let chk = dispatch(
            &mut host,
            "timeline:check",
            &json!({ "manifestToken": &token }),
        )
        .unwrap();
        assert_eq!(chk["value"]["data"]["valid"], true);

        let gen = dispatch(
            &mut host,
            "timeline:generate",
            &json!({
                "manifestToken": &token,
                "optionsDigest": &digest,
                "acceptPartial": false
            }),
        )
        .unwrap();
        let job_id = gen["value"]["data"]["jobId"].as_str().unwrap().to_string();
        let terminal = wait_until_terminal(&mut host, &job_id);
        assert_eq!(terminal["phase"], "completed");
        let timeline_id = terminal["timelineId"].as_str().unwrap().to_string();

        let listed = dispatch(&mut host, "timeline:list", &json!({})).unwrap();
        assert_eq!(listed["value"]["data"].as_array().unwrap().len(), 1);

        let got = dispatch(&mut host, "timeline:get", &json!({ "id": &timeline_id })).unwrap();
        let first_src_id = got["value"]["data"]["document"]["events"][0]["source_message_id"]
            .as_str()
            .unwrap()
            .to_string();

        let src = dispatch(
            &mut host,
            "timeline:source",
            &json!({ "id": &timeline_id, "sourceMessageId": first_src_id }),
        )
        .unwrap();
        assert_eq!(src["value"]["success"], true);
        assert!(src["value"]["data"]["text"].as_str().unwrap().len() > 5);

        let out_md = profile.path().join("export.md");
        let exp_md = dispatch(
            &mut host,
            "timeline:export",
            &json!({
                "id": &timeline_id,
                "revision": 1,
                "format": "markdown",
                "confirmed": true,
                "targetPath": out_md,
            }),
        )
        .unwrap();
        assert_eq!(exp_md["value"]["data"]["saved"], true);
        let md_text = fs::read_to_string(&out_md).unwrap();
        assert!(md_text.starts_with("# Q3 Timeline"));

        let exp_html = dispatch(
            &mut host,
            "timeline:export",
            &json!({ "id": &timeline_id, "revision": 1, "format": "html", "confirmed": true }),
        )
        .unwrap();
        let html_str = exp_html["value"]["data"]["content"].as_str().unwrap();
        assert!(html_str.contains("script-src 'none'"));

        let exp_pdf = dispatch(
            &mut host,
            "timeline:export",
            &json!({ "id": &timeline_id, "revision": 1, "format": "pdf", "confirmed": true }),
        )
        .unwrap();
        assert!(exp_pdf["value"]["data"]["byteLength"].as_u64().unwrap() > 100);

        let del = dispatch(&mut host, "timeline:delete", &json!({ "id": &timeline_id })).unwrap();
        assert_eq!(del["value"]["data"]["deleted"], true);
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn case_mode_search_and_citation_alignment_work() {
        let profile = TempProfile::new("case-cite");
        let calls = Arc::new(Mutex::new(0usize));
        let calls_ref = Arc::clone(&calls);
        let (addr, stop) = spawn_mock_model_server(move |body| {
            let req: Value = serde_json::from_str(body).unwrap();
            let sys = req["messages"][0]["content"].as_str().unwrap();
            let user_rows: Vec<Value> =
                serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
            if sys.contains("Output language:") && sys.contains("Prepare a case overview") {
                let mut cnt = calls_ref.lock().unwrap();
                *cnt += 1;
                let msg_id = user_rows[0]["source_message_ids"][0].as_str().unwrap();
                // First attempt cites non-existent date_text -> rejected -> retry with exact substring succeeds!
                let date_text = if *cnt == 1 {
                    "Aug 30 2026 (ungrounded)"
                } else {
                    "July 15 2026"
                };
                let report = json!({
                    "current_status": [{ "text": "Milestone requested", "uncertainty": "Pending reply", "source_message_ids": [msg_id] }],
                    "follow_ups": [],
                    "gaps": [],
                    "dates": [{ "kind": "deadline", "date_text": date_text, "text": "Milestone due", "uncertainty": "Unconfirmed", "source_message_ids": [msg_id] }]
                });
                (report.to_string(), Duration::ZERO)
            } else {
                let events: Vec<Value> = user_rows
                    .iter()
                    .map(|r| json!({ "source_token": r["source_token"], "summary": "Kickoff July 15 2026", "open_actions": [], "unclear": [] }))
                    .collect();
                (json!({ "events": events }).to_string(), Duration::ZERO)
            }
        });
        seed_mail_db(profile.path(), addr);
        let mut host = StubHost::new(profile.path().to_path_buf());

        let ctx = dispatch(
            &mut host,
            "timeline:prepare",
            &json!({
                "contextOnly": true,
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-1" }], "expandThreads": false },
                "options": { "title": "CaseCtx", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let ctx_tok = ctx["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();

        let found = dispatch(
            &mut host,
            "timeline:search",
            &json!({ "manifestToken": &ctx_tok, "query": "milestone" }),
        )
        .unwrap();
        assert_eq!(
            found["value"]["data"]["messages"].as_array().unwrap().len(),
            1
        );

        let prep = dispatch(
            &mut host,
            "timeline:prepare",
            &json!({
                "manifestToken": &ctx_tok,
                "selection": {
                    "messages": [{ "accountId": "acct-1", "messageId": "m-1", "phase": "main" }],
                    "expandThreads": false
                },
                "options": { "title": "CaseReport", "language": "en", "displayTimezone": "UTC", "mode": "case" }
            }),
        )
        .unwrap();
        assert_eq!(prep["value"]["data"]["caseScope"]["search_count"], 1);
        let tok2 = prep["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();
        let dig2 = prep["value"]["data"]["optionsDigest"]
            .as_str()
            .unwrap()
            .to_string();

        let gen = dispatch(
            &mut host,
            "timeline:generate",
            &json!({ "manifestToken": &tok2, "optionsDigest": &dig2, "acceptPartial": false, "reviewed": true }),
        )
        .unwrap();
        let job_id = gen["value"]["data"]["jobId"].as_str().unwrap().to_string();
        let terminal = wait_until_terminal(&mut host, &job_id);
        assert_eq!(terminal["phase"], "completed");
        assert_eq!(
            *calls.lock().unwrap(),
            2,
            "citation alignment triggered retry once"
        );
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn budget_truncation_download_refresh_and_cancel_work() {
        let profile = TempProfile::new("cancel-dl");
        let (addr, stop) = spawn_mock_model_server(|_| {
            // Delay longer than cancel trigger so mid-flight cancellation aborts cleanly.
            (
                json!({ "events": [] }).to_string(),
                Duration::from_millis(800),
            )
        });
        seed_mail_db(profile.path(), addr);
        let mut host = StubHost::new(profile.path().to_path_buf());

        // Prepare with omitted body m-3 -> missingBodies == 1
        let prep = dispatch(
            &mut host,
            "timeline:prepare",
            &json!({
                "selection": {
                    "messages": [
                        { "accountId": "acct-1", "messageId": "m-1" },
                        { "accountId": "acct-1", "messageId": "m-3" }
                    ],
                    "expandThreads": false
                },
                "options": { "title": "Partial", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(prep["value"]["data"]["missingBodies"], 1);
        let tok = prep["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();

        // Populate m-3 in DB then call timeline:download
        let db = Connection::open(profile.path().join("mail.sqlite")).unwrap();
        db.execute(
            "UPDATE messages SET body_complete = 1, text_body = 'Downloaded m-3 body' WHERE id = 'm-3'",
            [],
        )
        .unwrap();
        let dl = dispatch(
            &mut host,
            "timeline:download",
            &json!({ "manifestToken": &tok }),
        )
        .unwrap();
        assert_eq!(dl["value"]["data"]["missingBodies"], 0);
        let dl_tok = dl["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();
        let dl_dig = dl["value"]["data"]["optionsDigest"]
            .as_str()
            .unwrap()
            .to_string();

        // Start generation -> immediately cancel
        let gen = dispatch(
            &mut host,
            "timeline:generate",
            &json!({ "manifestToken": &dl_tok, "optionsDigest": &dl_dig, "acceptPartial": false }),
        )
        .unwrap();
        let job_id = gen["value"]["data"]["jobId"].as_str().unwrap().to_string();
        let cancelled =
            dispatch(&mut host, "timeline:cancel", &json!({ "jobId": &job_id })).unwrap();
        assert_eq!(cancelled["value"]["data"]["cancelled"], true);

        let terminal = wait_until_terminal(&mut host, &job_id);
        assert_eq!(terminal["phase"], "cancelled");
        assert_eq!(terminal["code"], "timeline-cancelled");

        // Budget rejection: 80 long contactEmails pass options validation (<= 100) yet exceed 16 KB REQUEST_BYTES -> focus-bytes
        let long_emails: Vec<String> = (0..80)
            .map(|i| format!("participant-{i:03}-{}@example.invalid", "x".repeat(190)))
            .collect();
        let over_prep = dispatch(
            &mut host,
            "timeline:prepare",
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-1" }], "expandThreads": false },
                "options": { "title": "BudgetCheck", "language": "en", "displayTimezone": "UTC", "contactEmails": long_emails }
            }),
        )
        .unwrap();
        assert_eq!(over_prep["value"]["data"]["budget"]["kind"], "focus-bytes");
        let over_tok = over_prep["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();
        let over_dig = over_prep["value"]["data"]["optionsDigest"]
            .as_str()
            .unwrap()
            .to_string();
        let over_gen = dispatch(
            &mut host,
            "timeline:generate",
            &json!({ "manifestToken": &over_tok, "optionsDigest": &over_dig, "acceptPartial": false }),
        )
        .unwrap();
        assert_eq!(over_gen["value"]["success"], false);
        assert_eq!(over_gen["value"]["error"]["code"], "timeline-budget");

        stop.store(true, Ordering::SeqCst);
    }

    #[cfg(unix)]
    #[test]
    fn open_timeline_db_rejects_symlinks_and_extra_hardlinks_without_reading_file() {
        use std::os::unix::fs::symlink;
        let profile_sym = TempProfile::new("sym-db");
        let real_db = profile_sym.path().join("real.sqlite");
        fs::write(&real_db, b"not-empty").unwrap();
        symlink(&real_db, profile_sym.path().join("mail.sqlite")).unwrap();
        let mut sym_host = StubHost::new(profile_sym.path().to_path_buf());
        let sym_res = dispatch(&mut sym_host, "timeline:list", &json!({})).unwrap();
        assert_eq!(sym_res["value"]["success"], false);
        assert_eq!(sym_res["value"]["error"]["code"], "timeline-failed");

        let profile_hl = TempProfile::new("hardlink-db");
        seed_mail_db(profile_hl.path(), "127.0.0.1:9".parse().unwrap());
        let hardlink_alias = profile_hl.path().join("mail-alias.sqlite");
        fs::hard_link(profile_hl.path().join("mail.sqlite"), &hardlink_alias).unwrap();
        let mut hl_host = StubHost::new(profile_hl.path().to_path_buf());
        let hl_res = dispatch(&mut hl_host, "timeline:list", &json!({})).unwrap();
        assert_eq!(hl_res["value"]["success"], false);
        assert_eq!(hl_res["value"]["error"]["code"], "timeline-failed");
    }

    #[test]
    fn reader_window_enforces_seed_account_scope_and_blocks_download_delete() {
        let profile = TempProfile::new("reader-scope");
        let (addr, stop) = spawn_mock_model_server(|body| {
            let req: Value = serde_json::from_str(body).unwrap();
            let user_rows: Vec<Value> =
                serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
            let events: Vec<Value> = user_rows
                .iter()
                .map(|r| {
                    json!({
                        "source_token": r["source_token"],
                        "summary": "Reader timeline entry",
                        "open_actions": [],
                        "unclear": [],
                    })
                })
                .collect();
            (json!({ "events": events }).to_string(), Duration::ZERO)
        });
        seed_mail_db(profile.path(), addr);
        {
            let db = Connection::open(profile.path().join("mail.sqlite")).unwrap();
            db.execute(
                "INSERT INTO accounts VALUES ('acct-2', 'other@example.invalid', 1000)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr, from_address, from_display_name, to_json, cc_json, date_iso, date_source, text_body, html_body, body_complete, body_warning, attachments_json)
                 VALUES ('m-other', 'acct-2', 'INBOX', 'th-other', 'Other acct', 'x@ex.invalid', 'x@ex.invalid', 'X', '[]', '[]', '2026-07-11T10:00:00Z', 'header', 'Other acct body', NULL, 1, '', '[]')",
                [],
            )
            .unwrap();
        }

        struct ScopedTimelineReader {
            profile: PathBuf,
            seed: Option<Value>,
            events: Vec<(String, Value)>,
            shell_save_authorized: bool,
        }
        impl SpokeHost for ScopedTimelineReader {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.profile)
            }
            fn window(&self) -> Window {
                Window::Reader
            }
            fn reader_seed(&self) -> Option<&Value> {
                self.seed.as_ref()
            }
            fn timeline_export_shell_authorized(&self) -> bool {
                self.shell_save_authorized
            }
            fn emit_event(&mut self, channel: &str, payload: Value) {
                self.events.push((channel.to_string(), payload));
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

        // Unbound Reader fails closed; download and delete are rejected with None.
        let mut unbound = ScopedTimelineReader {
            profile: profile.path().to_path_buf(),
            seed: None,
            events: Vec::new(),
            shell_save_authorized: false,
        };
        assert!(dispatch(&mut unbound, "timeline:download", &json!({})).is_none());
        assert!(dispatch(&mut unbound, "timeline:delete", &json!({})).is_none());
        assert_eq!(
            dispatch(&mut unbound, "timeline:list", &json!({})).unwrap()["value"]["error"]["code"],
            "invalid"
        );

        // Main creates a timeline on acct-1 and acquires a Main manifestToken.
        let mut main_host = StubHost::new(profile.path().to_path_buf());
        let main_prep = dispatch(
            &mut main_host,
            "timeline:prepare",
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-1" }], "expandThreads": false },
                "options": { "title": "Main TL", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let main_tok = main_prep["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();
        let main_dig = main_prep["value"]["data"]["optionsDigest"]
            .as_str()
            .unwrap()
            .to_string();
        let main_gen = dispatch(
            &mut main_host,
            "timeline:generate",
            &json!({ "manifestToken": &main_tok, "optionsDigest": &main_dig, "acceptPartial": false }),
        )
        .unwrap();
        let main_job = main_gen["value"]["data"]["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        let main_term = wait_until_terminal(&mut main_host, &main_job);
        let acct1_tid = main_term["timelineId"].as_str().unwrap().to_string();

        // Reader bound to acct-2 cannot access acct-1 timeline, Main tokens, or acct-1 prepare.
        let mut reader_acct2 = ScopedTimelineReader {
            profile: profile.path().to_path_buf(),
            seed: Some(json!({ "accountId": "acct-2", "messageId": "m-other" })),
            events: Vec::new(),
            shell_save_authorized: false,
        };
        assert_eq!(
            dispatch(
                &mut reader_acct2,
                "timeline:prepare",
                &json!({
                    "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-1" }], "expandThreads": false },
                    "options": { "title": "Cross", "language": "en", "displayTimezone": "UTC" }
                }),
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );
        assert_eq!(
            dispatch(
                &mut reader_acct2,
                "timeline:get",
                &json!({ "id": &acct1_tid })
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );
        assert_eq!(
            dispatch(
                &mut reader_acct2,
                "timeline:check",
                &json!({ "manifestToken": &main_tok }),
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );
        assert_eq!(
            dispatch(&mut reader_acct2, "timeline:list", &json!({})).unwrap()["value"]["data"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // Reader bound to acct-1 can list/get/source/export acct-1 timeline and run its own prepare/check/search/generate/cancel.
        let mut reader_acct1 = ScopedTimelineReader {
            profile: profile.path().to_path_buf(),
            seed: Some(json!({ "accountId": "acct-1", "messageId": "m-1" })),
            events: Vec::new(),
            shell_save_authorized: false,
        };
        assert_eq!(
            dispatch(&mut reader_acct1, "timeline:list", &json!({})).unwrap()["value"]["data"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let r_get = dispatch(
            &mut reader_acct1,
            "timeline:get",
            &json!({ "id": &acct1_tid }),
        )
        .unwrap();
        assert_eq!(r_get["value"]["success"], true);
        let first_src_id = r_get["value"]["data"]["document"]["events"][0]["source_message_id"]
            .as_str()
            .unwrap()
            .to_string();
        let r_src = dispatch(
            &mut reader_acct1,
            "timeline:source",
            &json!({ "id": &acct1_tid, "sourceMessageId": first_src_id }),
        )
        .unwrap();
        assert_eq!(r_src["value"]["success"], true);

        let r_exp = dispatch(
            &mut reader_acct1,
            "timeline:export",
            &json!({ "id": &acct1_tid, "revision": 1, "format": "html", "confirmed": true }),
        )
        .unwrap();
        assert_eq!(r_exp["value"]["success"], true, "{r_exp}");

        // Direct Window::Reader export with targetPath or path without shell authorization MUST fail closed.
        let reader_unauth_target = profile.path().join("reader-unauth-target.md");
        let r_exp_target = dispatch(
            &mut reader_acct1,
            "timeline:export",
            &json!({
                "id": &acct1_tid,
                "revision": 1,
                "format": "markdown",
                "confirmed": true,
                "targetPath": &reader_unauth_target,
            }),
        )
        .unwrap();
        assert_eq!(r_exp_target["value"]["success"], false, "{r_exp_target}");
        assert_eq!(r_exp_target["value"]["error"]["code"], "invalid");
        assert!(
            !reader_unauth_target.exists(),
            "Reader export without shell authorization must not write targetPath"
        );
        let reader_unauth_path = profile.path().join("reader-unauth-path.md");
        let r_exp_path = dispatch(
            &mut reader_acct1,
            "timeline:export",
            &json!({
                "id": &acct1_tid,
                "revision": 1,
                "format": "markdown",
                "confirmed": true,
                "path": &reader_unauth_path,
            }),
        )
        .unwrap();
        assert_eq!(r_exp_path["value"]["success"], false, "{r_exp_path}");
        assert_eq!(r_exp_path["value"]["error"]["code"], "invalid");
        assert!(
            !reader_unauth_path.exists(),
            "Reader export without shell authorization must not write path"
        );
        // Shell-authorized Window::Reader export (after OS Save dialog) succeeds for matching account.
        let mut reader_acct1_auth = ScopedTimelineReader {
            profile: profile.path().to_path_buf(),
            seed: Some(json!({ "accountId": "acct-1", "messageId": "m-1" })),
            events: Vec::new(),
            shell_save_authorized: true,
        };
        let reader_auth_target = profile.path().join("reader-auth-target.md");
        let r_exp_auth = dispatch(
            &mut reader_acct1_auth,
            "timeline:export",
            &json!({
                "id": &acct1_tid,
                "revision": 1,
                "format": "markdown",
                "confirmed": true,
                "targetPath": &reader_auth_target,
            }),
        )
        .unwrap();
        assert_eq!(r_exp_auth["value"]["success"], true, "{r_exp_auth}");
        assert_eq!(r_exp_auth["value"]["data"]["saved"], true);
        assert!(fs::read_to_string(&reader_auth_target)
            .unwrap()
            .starts_with("# Main TL"));
        // Even with shell authorization, cross-account Reader export still fails closed.
        let mut reader_acct2_auth = ScopedTimelineReader {
            profile: profile.path().to_path_buf(),
            seed: Some(json!({ "accountId": "acct-2", "messageId": "m-other" })),
            events: Vec::new(),
            shell_save_authorized: true,
        };
        let reader_cross_target = profile.path().join("reader-cross-target.md");
        let r_exp_cross = dispatch(
            &mut reader_acct2_auth,
            "timeline:export",
            &json!({
                "id": &acct1_tid,
                "revision": 1,
                "format": "markdown",
                "confirmed": true,
                "targetPath": &reader_cross_target,
            }),
        )
        .unwrap();
        assert_eq!(r_exp_cross["value"]["error"]["code"], "invalid");
        assert!(!reader_cross_target.exists());
        assert_eq!(
            dispatch(
                &mut reader_acct2,
                "timeline:export",
                &json!({ "id": &acct1_tid, "revision": 1, "format": "html", "confirmed": true }),
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );

        let empty_tl_profile = TempProfile::new("reader-no-timeline-table");
        let empty_conn = Connection::open(empty_tl_profile.path().join("mail.sqlite")).unwrap();
        empty_conn
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, display_name TEXT);
                 INSERT INTO accounts VALUES ('acct-1', 'u@x.test', 'U');",
            )
            .unwrap();
        drop(empty_conn);
        let mut reader_empty_tl = ScopedTimelineReader {
            profile: empty_tl_profile.path().to_path_buf(),
            seed: Some(json!({ "accountId": "acct-1", "messageId": "m-1" })),
            events: Vec::new(),
            shell_save_authorized: false,
        };
        assert_eq!(
            dispatch(
                &mut reader_empty_tl,
                "timeline:get",
                &json!({ "id": "missing" })
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );

        // Tampered DB lookup: claimed accountId='acct-1' pointing to a messageId owned by 'acct-2' in mail.sqlite.
        let spoof_db = Connection::open(profile.path().join("mail.sqlite")).unwrap();
        spoof_db
            .execute(
                "INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr, from_address, from_display_name, to_json, cc_json, date_iso, date_source, text_body, html_body, body_complete, body_warning, attachments_json)
                 VALUES ('m-acct2-real', 'acct-2', 'INBOX', 'thr-2', 'Secret', 'b@x.test', 'b@x.test', 'B', '[]', '[]', '2026-12-09T00:00:00Z', 'header', 'Secret', NULL, 1, NULL, '[]')",
                [],
            )
            .unwrap();
        drop(spoof_db);
        assert_eq!(
            dispatch(
                &mut reader_acct1,
                "timeline:prepare",
                &json!({
                    "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-acct2-real" }], "expandThreads": false },
                    "options": { "title": "Spoof", "language": "en", "displayTimezone": "UTC" }
                }),
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );

        let r_prep = dispatch(
            &mut reader_acct1,
            "timeline:prepare",
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-1" }], "expandThreads": false },
                "options": { "title": "Reader Scope", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(r_prep["value"]["success"], true, "{r_prep}");
        let r_tok = r_prep["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();
        let r_dig = r_prep["value"]["data"]["optionsDigest"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            dispatch(
                &mut reader_acct1,
                "timeline:check",
                &json!({ "manifestToken": &r_tok }),
            )
            .unwrap()["value"]["data"]["valid"],
            true
        );
        // Searching via Reader requires the prepared contextOnly/case search flow; verify invalid token fails on check while own token succeeds.
        assert_eq!(
            dispatch(
                &mut reader_acct1,
                "timeline:check",
                &json!({ "manifestToken": &main_tok }),
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );
        let r_gen = dispatch(
            &mut reader_acct1,
            "timeline:generate",
            &json!({ "manifestToken": &r_tok, "optionsDigest": &r_dig, "acceptPartial": false }),
        )
        .unwrap();
        assert_eq!(r_gen["value"]["success"], true, "{r_gen}");
        let r_job = r_gen["value"]["data"]["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        let r_cancel = dispatch(
            &mut reader_acct1,
            "timeline:cancel",
            &json!({ "jobId": &r_job }),
        )
        .unwrap();
        assert_eq!(r_cancel["value"]["data"]["cancelled"], true);
        let _ = wait_until_terminal(&mut main_host, &r_job);
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn slice_a_t5_batch_db_data_version_liveness_and_reader_batch_calls() {
        let profile = TempProfile::new("t5-batch-dv");
        let (addr, stop) = spawn_mock_model_server(|body| {
            let req: Value = serde_json::from_str(body).unwrap();
            let user_rows: Vec<Value> =
                serde_json::from_str(req["messages"][1]["content"].as_str().unwrap()).unwrap();
            let events: Vec<Value> = user_rows
                .iter()
                .map(|r| {
                    json!({
                        "source_token": r["source_token"],
                        "summary": "Entry completed",
                        "open_actions": [],
                        "unclear": [],
                    })
                })
                .collect();
            (
                json!({ "events": events }).to_string(),
                Duration::from_millis(300),
            )
        });
        seed_mail_db(profile.path(), addr);

        {
            let mut db = Connection::open(profile.path().join("mail.sqlite")).unwrap();
            db.execute(
                "INSERT INTO accounts VALUES ('acct-2', 'other@example.invalid', 2000)",
                [],
            )
            .unwrap();
            let tx = db.transaction().unwrap();
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr, from_address, from_display_name, to_json, cc_json, date_iso, date_source, text_body, html_body, body_complete, body_warning, attachments_json)
                         VALUES (?1, 'acct-1', 'INBOX', 'thr-1k', ?2, 'Ada <ada@example.invalid>', 'ada@example.invalid', 'Ada', '[]', '[]', ?3, 'header', ?4, NULL, 1, NULL, '[]')",
                    )
                    .unwrap();
                for i in 0..1000_i64 {
                    stmt.execute(params![
                        format!("m-1k-{i:04}"),
                        format!("Short {i}"),
                        format!("2026-07-10T{:02}:{:02}:00Z", (i / 60) % 24, i % 60),
                        format!("Short body #{i} confirmed ok.")
                    ])
                    .unwrap();
                }
            }
            tx.commit().unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr, from_address, from_display_name, to_json, cc_json, date_iso, date_source, text_body, html_body, body_complete, body_warning, attachments_json)
                 VALUES ('m-spoof-300', 'acct-2', 'INBOX', 'thr-s', 'Spoof', 'b@ex.invalid', 'b@ex.invalid', 'B', '[]', '[]', '2026-07-11T00:00:00Z', 'header', 'Secret', NULL, 1, NULL, '[]')",
                [],
            )
            .unwrap();
        }

        // 1. Batched reader_prepare_selection_matches rejects spoofed acct-2 message at index 299 (>250 batch boundary) with calls == 0.
        struct ReaderHost {
            profile: PathBuf,
        }
        impl SpokeHost for ReaderHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.profile)
            }
            fn window(&self) -> Window {
                Window::Reader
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
        struct BoundReader {
            inner: ReaderHost,
            seed: Value,
        }
        impl SpokeHost for BoundReader {
            fn profile_dir(&self) -> Option<&Path> {
                self.inner.profile_dir()
            }
            fn window(&self) -> Window {
                Window::Reader
            }
            fn reader_seed(&self) -> Option<&Value> {
                Some(&self.seed)
            }
            fn emit_event(&mut self, channel: &str, payload: Value) {
                self.inner.emit_event(channel, payload)
            }
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                self.inner.read_secret(account)
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.inner.write_secret(account, secret_json)
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                self.inner.delete_secret(account)
            }
            fn diagnostics_note(&mut self, stage: &str, message: &str) {
                self.inner.diagnostics_note(stage, message)
            }
        }
        let mut reader = BoundReader {
            inner: ReaderHost {
                profile: profile.path().to_path_buf(),
            },
            seed: json!({ "accountId": "acct-1", "messageId": "m-1k-0000" }),
        };
        let mut spoof_sel: Vec<Value> = (0..299)
            .map(|i| json!({ "accountId": "acct-1", "messageId": format!("m-1k-{i:04}") }))
            .collect();
        spoof_sel.push(json!({ "accountId": "acct-1", "messageId": "m-spoof-300" }));
        let spoof_res = dispatch(
            &mut reader,
            "timeline:prepare",
            &json!({
                "selection": { "messages": spoof_sel, "expandThreads": false },
                "options": { "title": "Spoof 300", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(spoof_res["value"]["success"], false);
        assert_eq!(spoof_res["value"]["error"]["code"], "invalid");
        assert_eq!(spoof_res["value"]["error"]["calls"], 0);

        // 2. 1,000-message LiveManifestGuard 32x liveness check < 50 ms + external mutation caught immediately.
        let mut main_host = StubHost::new(profile.path().to_path_buf());
        let prep_1k = dispatch(
            &mut main_host,
            "timeline:prepare",
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-1k-0000" }], "expandThreads": true },
                "options": { "title": "1K Liveness", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        assert_eq!(prep_1k["value"]["success"], true, "{prep_1k}");
        let tok_1k = prep_1k["value"]["data"]["manifestToken"]
            .as_str()
            .unwrap()
            .to_string();
        let mut guard = service::TestLiveGuard::open(profile.path(), &tok_1k).unwrap();
        assert_eq!(guard.record_count(), 1000);

        let t0 = Instant::now();
        for _ in 0..32 {
            guard.check_live().unwrap();
        }
        let check32_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            check32_ms < 50.0,
            "expected 32x PRAGMA data_version liveness check < 50 ms on 1,000 messages, got {check32_ms:.2} ms"
        );

        let ext_conn = Connection::open(profile.path().join("mail.sqlite")).unwrap();
        ext_conn
            .execute(
                "UPDATE messages SET text_body = 'Tampered externally!' WHERE id = 'm-1k-0999'",
                [],
            )
            .unwrap();
        drop(ext_conn);
        let changed_err = guard.check_live().unwrap_err();
        assert_eq!(changed_err.code, "timeline-source-changed");

        // 3. Running job state is NOT overwritten to 'interrupted' during timeline:list / timeline:check polling.
        let prep_run = dispatch(
            &mut main_host,
            "timeline:prepare",
            &json!({
                "selection": { "messages": [{ "accountId": "acct-1", "messageId": "m-1" }], "expandThreads": false },
                "options": { "title": "Running State Check", "language": "en", "displayTimezone": "UTC" }
            }),
        )
        .unwrap();
        let tok_run = prep_run["value"]["data"]["manifestToken"].as_str().unwrap();
        let dig_run = prep_run["value"]["data"]["optionsDigest"].as_str().unwrap();
        let gen_run = dispatch(
            &mut main_host,
            "timeline:generate",
            &json!({ "manifestToken": tok_run, "optionsDigest": dig_run, "acceptPartial": false }),
        )
        .unwrap();
        let job_id = gen_run["value"]["data"]["jobId"]
            .as_str()
            .unwrap()
            .to_string();

        // Poll timeline:list and timeline:check while worker is sleeping 300 ms.
        let _ = dispatch(&mut main_host, "timeline:list", &json!({})).unwrap();
        let _ = dispatch(
            &mut main_host,
            "timeline:check",
            &json!({ "manifestToken": tok_run }),
        )
        .unwrap();
        let ro_check = open_timeline_db_readonly(profile.path()).unwrap();
        let in_flight_state: String = ro_check
            .query_row(
                "SELECT state FROM main.timeline_jobs WHERE id = ?1",
                [&job_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            in_flight_state, "running",
            "timeline_jobs.state must remain 'running' while active"
        );
        drop(ro_check);

        let terminal = wait_until_terminal(&mut main_host, &job_id);
        assert_eq!(terminal["phase"], "completed");
        stop.store(true, Ordering::SeqCst);
    }
}
