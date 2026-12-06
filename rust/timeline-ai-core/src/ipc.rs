use morrow_ipc_dispatcher::{domain::error_envelope, spoke::SpokeHost, Window};
use serde_json::{json, Value};

use crate::extract::TimelineError;
use crate::service;

/// Handles IPC channels owned by the `timeline-ai-core` spoke (`B3-1`).
/// Returns `None` when the channel belongs elsewhere or the window is not `Main`.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if host.window() != Window::Main {
        return None;
    }

    if serde_json::to_vec(payload).map_or(true, |b| b.len() > 128_000) {
        return Some(timeline_error_reply(
            channel,
            TimelineError::new("timeline-input", "Timeline request exceeds 128 KB limit."),
        ));
    }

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
        if matches!(channel, "timeline:prepare" | "timeline:generate") {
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
}
