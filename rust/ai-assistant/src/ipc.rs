use crate::{
    agent_handlers, brain_handlers,
    consent_client::{load_ai_config, resolve_ai_dir, resolve_profile_dir},
    learning,
    store::{list_home_skills, list_library_skills, AgentStore},
};
use morrow_ipc_dispatcher::{spoke::SpokeHost, Window};
use serde_json::{json, Value};

fn param_value(payload: &Value) -> &Value {
    match payload {
        Value::Array(items) => items.first().unwrap_or(&Value::Null),
        other => other,
    }
}

fn categories_param(payload: &Value) -> &Value {
    match payload {
        Value::Array(items) => {
            if let Some(first) = items.first() {
                if first.is_array() || first.get("categories").is_some() {
                    return first;
                }
            }
            payload
        }
        other => other,
    }
}

/// Handles `emailBrain:*` (24 channels) and `nativeAgent:*` (19 channels) owned by `morrow-ai-assistant`.
/// Returns `None` when the channel belongs elsewhere.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    if !matches!(
        channel,
        "emailBrain:getCached"
            | "emailBrain:getRefreshStatus"
            | "emailBrain:refresh"
            | "emailBrain:rebuild"
            | "emailBrain:addWritingRule"
            | "emailBrain:setWritingRule"
            | "emailBrain:deleteWritingRule"
            | "emailBrain:getCategories"
            | "emailBrain:saveCategories"
            | "emailBrain:addCategoryViaPrompt"
            | "emailBrain:fixCategory"
            | "emailBrain:fixItem"
            | "emailBrain:forgetItem"
            | "emailBrain:getSkills"
            | "emailBrain:getLibrarySkills"
            | "emailBrain:installSkill"
            | "emailBrain:removeSkill"
            | "emailBrain:saveCustomSkill"
            | "emailBrain:deleteCustomSkill"
            | "emailBrain:runSkill"
            | "emailBrain:setSkillSchedule"
            | "emailBrain:setSkillTrigger"
            | "emailBrain:deleteSkillSchedule"
            | "emailBrain:confirmProposal"
            | "emailBrain:dismissProposal"
            | "emailBrain:getAiDraftEditLog"
            | "emailBrain:recordAiDraftEdit"
            | "emailBrain:setLearningToastSilenced"
            | "emailBrain:previewRuleMatches"
            | "emailBrain:setSkillAutoExecute"
            | "nativeAgent:home"
            | "nativeAgent:home:skills"
            | "nativeAgent:home:librarySkills"
            | "nativeAgent:home:todosCached"
            | "nativeAgent:home:refreshTaxonomy"
            | "nativeAgent:home:todoUpdate"
            | "nativeAgent:home:replyTarget"
            | "nativeAgent:learning:list"
            | "nativeAgent:learning:forget"
            | "nativeAgent:learning:observe"
            | "nativeAgent:learning:moveCategory"
            | "nativeAgent:getTriage"
            | "nativeAgent:triage"
            | "nativeAgent:history"
            | "nativeAgent:chat"
            | "nativeAgent:chatHistory"
            | "nativeAgent:chatShow"
            | "nativeAgent:memoryGet"
            | "nativeAgent:memorySet"
    ) {
        return None;
    }

    match host.window() {
        Window::Main => {}
        Window::Compose => {
            if !matches!(
                channel,
                "nativeAgent:home:replyTarget" | "nativeAgent:home:todoUpdate"
            ) {
                return None;
            }
        }
        Window::Reader | Window::Translate | Window::AiSetup | Window::ReceiptPdf => {
            return None;
        }
    }

    let Some(ai_dir) = resolve_ai_dir(host) else {
        return Some(json!({ "error": "Profile directory is unavailable" }));
    };
    let Some(profile_dir) = resolve_profile_dir(host) else {
        return Some(json!({ "error": "Profile directory is unavailable" }));
    };
    let cfg = load_ai_config(host, &ai_dir);
    let params = param_value(payload);

    let reply = match channel {
        "emailBrain:getCached" => {
            let snap = brain_handlers::snapshot(host, &ai_dir, &cfg, Some(&profile_dir));
            brain_handlers::ok(snap)
        }
        "emailBrain:getRefreshStatus" => {
            brain_handlers::get_refresh_status(host, &ai_dir, &profile_dir, &cfg)
        }
        "emailBrain:refresh" => {
            brain_handlers::refresh_or_rebuild(host, &ai_dir, &profile_dir, &cfg, params, "refresh")
        }
        "emailBrain:rebuild" => {
            brain_handlers::refresh_or_rebuild(host, &ai_dir, &profile_dir, &cfg, params, "rebuild")
        }
        "emailBrain:addWritingRule" => {
            brain_handlers::add_writing_rule(host, &ai_dir, &profile_dir, &cfg, params)
        }
        "emailBrain:setWritingRule" => {
            brain_handlers::set_writing_rule(host, &ai_dir, &profile_dir, &cfg, params)
        }
        "emailBrain:deleteWritingRule" | "emailBrain:forgetItem" => {
            brain_handlers::forget_or_delete_rule(host, &ai_dir, channel, params)
        }
        "emailBrain:getCategories" => brain_handlers::get_categories(&ai_dir),
        "emailBrain:saveCategories" => {
            brain_handlers::save_categories(&ai_dir, categories_param(payload))
        }
        "emailBrain:addCategoryViaPrompt" => {
            brain_handlers::add_category_via_prompt(host, &ai_dir, &cfg, params)
        }
        "emailBrain:fixCategory" => brain_handlers::fix_category(host, &ai_dir, &cfg, params),
        "emailBrain:fixItem" => brain_handlers::fix_item(host, &ai_dir, &profile_dir, &cfg, params),
        "emailBrain:getSkills" => {
            let store = AgentStore::load(&ai_dir);
            brain_handlers::ok(Value::Array(list_home_skills(&ai_dir, &store)))
        }
        "emailBrain:getLibrarySkills" => {
            let store = AgentStore::load(&ai_dir);
            brain_handlers::ok(Value::Array(list_library_skills(&ai_dir, &store)))
        }
        "emailBrain:installSkill" => brain_handlers::install_skill(&ai_dir, params),
        "emailBrain:removeSkill" => brain_handlers::remove_skill(&ai_dir, params),
        "emailBrain:saveCustomSkill" => brain_handlers::save_custom_skill(&ai_dir, params),
        "emailBrain:deleteCustomSkill" => brain_handlers::delete_custom_skill(&ai_dir, params),
        "emailBrain:runSkill" => {
            brain_handlers::run_skill(host, &ai_dir, &profile_dir, &cfg, params)
        }
        "emailBrain:setSkillSchedule" | "emailBrain:setSkillTrigger" => {
            brain_handlers::set_skill_schedule(&ai_dir, params)
        }
        "emailBrain:deleteSkillSchedule" => brain_handlers::delete_skill_schedule(&ai_dir, params),
        "emailBrain:confirmProposal" => {
            brain_handlers::confirm_proposal(host, &ai_dir, &profile_dir, params)
        }
        "emailBrain:dismissProposal" => brain_handlers::dismiss_proposal(&ai_dir, params),
        "emailBrain:getAiDraftEditLog"
        | "emailBrain:recordAiDraftEdit"
        | "emailBrain:setLearningToastSilenced"
        | "emailBrain:previewRuleMatches"
        | "emailBrain:setSkillAutoExecute" => brain_handlers::on_demand_refusal(),

        "nativeAgent:home" | "nativeAgent:home:todosCached" | "nativeAgent:getTriage" => {
            brain_handlers::ok(agent_handlers::home_payload(
                host,
                &ai_dir,
                &profile_dir,
                &cfg,
                None,
            ))
        }
        "nativeAgent:home:skills" => agent_handlers::home_skills(&ai_dir),
        "nativeAgent:home:librarySkills" => agent_handlers::home_library_skills(&ai_dir),
        "nativeAgent:home:refreshTaxonomy" => {
            agent_handlers::refresh_taxonomy(host, &ai_dir, &profile_dir, &cfg)
        }
        "nativeAgent:home:todoUpdate" => {
            agent_handlers::todo_update(host, &ai_dir, &profile_dir, &cfg, params)
        }
        "nativeAgent:home:replyTarget" => {
            agent_handlers::reply_target(host, &ai_dir, &profile_dir, params)
        }
        "nativeAgent:learning:list" => match learning::list(&ai_dir) {
            Some(view) => brain_handlers::ok(view),
            None => brain_handlers::fail("ai-error", "Learned patterns could not be read."),
        },
        "nativeAgent:learning:forget" => match learning::forget(&ai_dir, params) {
            Some(view) => brain_handlers::ok(view),
            None => brain_handlers::fail("ai-error", "Learned patterns could not be read."),
        },
        "nativeAgent:learning:observe" => {
            match learning::observe_with_host(Some(host), &ai_dir, Some(&profile_dir), params) {
                Some(view) => brain_handlers::ok(view),
                None => brain_handlers::fail("ai-error", "Learned patterns could not be read."),
            }
        }
        "nativeAgent:learning:moveCategory" => {
            agent_handlers::move_category(host, &ai_dir, &profile_dir, &cfg, params)
        }
        "nativeAgent:triage" => agent_handlers::triage(host, &ai_dir, &profile_dir, &cfg, params),
        "nativeAgent:history" => agent_handlers::history(host, &ai_dir, &profile_dir),
        "nativeAgent:chat" => agent_handlers::chat(host, &ai_dir, &profile_dir, &cfg, params),
        "nativeAgent:chatHistory" => agent_handlers::chat_history(&ai_dir),
        "nativeAgent:chatShow" => agent_handlers::chat_show(&ai_dir, params),
        "nativeAgent:memoryGet" => agent_handlers::memory_get(&ai_dir),
        "nativeAgent:memorySet" => agent_handlers::memory_set(&ai_dir, params),
        _ => return None,
    };

    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::dispatch;
    use crate::consent_client::sha256_hex;
    use crate::store::{AgentStore, BrainStore};
    use morrow_ipc_dispatcher::{spoke::SpokeHost, Window};
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use std::{
        collections::HashMap,
        io::{Read, Write},
        net::TcpListener,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };
    use tempfile::TempDir;

    struct TestHost {
        profile_dir: PathBuf,
        window: Window,
        events: Vec<(String, Value)>,
        secrets: HashMap<String, String>,
        cancellation: Option<Arc<AtomicBool>>,
    }

    impl TestHost {
        fn new(dir: &Path) -> Self {
            Self::with_window(dir, Window::Main)
        }

        fn with_window(dir: &Path, window: Window) -> Self {
            Self {
                profile_dir: dir.to_path_buf(),
                window,
                events: Vec::new(),
                secrets: HashMap::new(),
                cancellation: None,
            }
        }
    }

    impl SpokeHost for TestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile_dir)
        }

        fn window(&self) -> Window {
            self.window
        }

        fn reader_seed(&self) -> Option<&Value> {
            None
        }

        fn emit_event(&mut self, channel: &str, payload: Value) {
            self.events.push((channel.to_owned(), payload));
        }

        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.get(account).cloned())
        }

        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }

        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.remove(account).is_some())
        }

        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}

        fn active_request_cancellation(&self) -> Option<Arc<AtomicBool>> {
            self.cancellation.clone()
        }
    }

    fn seed_synthetic_mail_db(dir: &Path) {
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT);
             CREATE TABLE messages (
               id TEXT PRIMARY KEY,
               account_id TEXT,
               folder_path TEXT,
               subject TEXT,
               from_addr TEXT,
               from_address TEXT,
               from_display_name TEXT,
               date_iso TEXT,
               unread INTEGER,
               has_body INTEGER,
               body_complete INTEGER,
               body_warning TEXT,
               thread_id TEXT,
               snippet TEXT,
               list_sort_ts INTEGER,
               text_body TEXT,
               html_body TEXT,
               to_json TEXT,
               cc_json TEXT,
               bcc_json TEXT,
               attachments_json TEXT,
               is_draft INTEGER,
               draft_pending INTEGER,
               rfc_message_id TEXT,
               in_reply_to TEXT
             );
             INSERT INTO accounts (id, email, label, profile) VALUES ('acc-1', 'owner@example.test', 'Work', '{}');
             INSERT INTO folders (account_id, path, name) VALUES ('acc-1', 'INBOX', 'Inbox'), ('acc-1', 'Planning', 'Planning');
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, from_address, from_display_name, date_iso, unread, has_body, body_complete, thread_id, snippet, list_sort_ts, text_body, attachments_json, is_draft)
               VALUES ('m-1', 'acc-1', 'INBOX', 'Budget Review', 'ada@example.test', 'ada@example.test', 'Ada', '2026-12-06T01:00:00Z', 1, 1, 1, 'th-1', 'Please review Q4 notes.', 1796518800000, 'Please review Q4 notes.', '[]', 0);",
        )
        .unwrap();
    }

    fn spawn_loopback_model_server() -> (
        String,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        spawn_loopback_model_server_with(|_| None)
    }

    fn spawn_loopback_model_server_with(
        mut response: impl FnMut(&str) -> Option<String> + Send + 'static,
    ) -> (
        String,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_c = Arc::clone(&hits);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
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
                        let req_text = if let Some(h_end) = header_end {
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
                            String::from_utf8_lossy(&raw).to_string()
                        } else {
                            String::from_utf8_lossy(&raw).to_string()
                        };
                        hits_c.fetch_add(1, Ordering::SeqCst);

                        let content = if let Some(content) = response(&req_text) {
                            content
                        } else if req_text.contains("personaMode") {
                            json!({
                                "ownerName": "Owner",
                                "writing": ["Concise bullets"],
                                "sections": [{ "id": "tone", "title": "Tone", "rows": [{ "label": "Style", "value": "Direct" }] }],
                                "voiceQuotes": ["Thanks, checking now."]
                            })
                            .to_string()
                        } else if req_text.contains("categoryId")
                            && req_text.contains("Assign each message")
                        {
                            json!({
                                "items": [{
                                    "messageId": "m-1",
                                    "categoryId": "needs-you",
                                    "summary": "Ada wants Q4 review.",
                                    "followUps": [{ "messageId": "m-1", "kind": "draft", "label": "Reply to Ada", "body": "Checking Q4 now." }]
                                }]
                            })
                            .to_string()
                        } else if req_text.contains("Turn the user's sentence")
                            || req_text.contains("Rewrite one mail category")
                        {
                            json!({ "name": "Finance", "description": "Budget and invoices", "collapseView": false }).to_string()
                        } else if req_text.contains("Rewrite this profile row") {
                            "Very direct and brief".to_owned()
                        } else if req_text.contains("draftReply") {
                            json!({ "to": "ada@example.test", "subject": "Re: Budget Review", "body": "Reviewed Q4.", "summary": "Draft ready for Ada." }).to_string()
                        } else if req_text.contains("movesAllowed") {
                            json!({
                                "title": "Organize Inbox",
                                "summary": "Move Q4 mail to Planning.",
                                "sections": [{ "title": "Actions", "items": ["File m-1"] }],
                                "drafts": [{ "messageId": "m-1", "to": "ada@example.test", "subject": "Re: Budget Review", "body": "On it." }],
                                "moves": [{ "messageId": "m-1", "labelName": "Planning", "reason": "Budget work" }],
                                "followUps": [{ "messageId": "m-1", "kind": "open", "label": "Open", "body": "" }]
                            })
                            .to_string()
                        } else {
                            "Ada wrote about Budget Review.".to_owned()
                        };

                        let resp_body = json!({
                            "choices": [{ "message": { "content": content } }]
                        })
                        .to_string();
                        let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        let _ = stream.write_all(http.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{port}/v1"), hits, stop, handle)
    }

    fn write_background_consent(dir: &Path, base_url: &str, model: &str, api_key: &str) {
        let dest = format!("{base_url}/chat/completions");
        let fp = sha256_hex(
            json!(["scoped-ai-use-v1", "api_key", dest, model, "", api_key])
                .to_string()
                .as_bytes(),
        );
        std::fs::write(
            dir.join("ai-consent.json"),
            json!({
                "id": "grant-1",
                "format": "ai-background-v1",
                "background": true,
                "manual": true,
                "scopes": { "core": 1, "timeline": 1, "case": 1, "background": 1 },
                "fingerprint": fp
            })
            .to_string(),
        )
        .unwrap();
    }

    fn history_fixture_host(dir: &Path, base_url: &str) -> TestHost {
        seed_synthetic_mail_db(dir);
        std::fs::write(dir.join("ai.json"), json!({
            "authMode": "api_key", "baseUrl": base_url, "model": "history-fixture", "apiKey": "fixture-key"
        }).to_string()).unwrap();
        let mut host = TestHost::new(dir);
        history_call(
            &mut host,
            "emailBrain:setSkillSchedule",
            json!({
                "skillId": "organize-inbox", "kind": "interval", "everyMinutes": 15
            }),
        );
        host
    }

    fn history_call(host: &mut TestHost, channel: &str, params: Value) -> Value {
        let reply = dispatch(host, channel, &params).unwrap();
        assert_eq!(reply["value"]["success"], true, "{channel}: {reply}");
        reply["value"]["data"].clone()
    }

    #[test]
    fn history_projects_both_rings_and_a_precheck_cannot_replace_unreadable_history() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let mut store = AgentStore::default();
        let at = "2026-12-19T14:25:00.000Z";
        for id in 0..40 {
            store.remember_run(json!({ "id": id.to_string(), "status": "completed", "at": at }));
        }
        for n in 0..45 {
            let skill_id = format!("skill-{n}");
            store.remember_precheck_block(
                &skill_id,
                "needs_key",
                json!({
                    "skillId": skill_id, "status": "not_started", "reason": "needs_key", "at": at,
                }),
            );
        }
        store.save(path).unwrap();
        let mut host = TestHost::new(path);
        let history = history_call(&mut host, "nativeAgent:history", json!({}));
        assert_eq!(history["runs"].as_array().unwrap().len(), 80);
        assert_eq!(history["runs"][0]["skillId"], "skill-44");
        assert_eq!(history["runs"][39]["skillId"], "skill-5");
        assert_eq!(history["runs"][40]["id"], "39");
        assert_eq!(history["runs"][79]["id"], "0");
        assert_eq!(AgentStore::load(path).runs.len(), 40);

        std::fs::write(path.join("agent.json"), "{ incomplete data").unwrap();
        let refused = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "morning-brief", "source": "schedule" }),
        )
        .unwrap();
        assert_eq!(refused["value"]["success"], false);
        assert_eq!(
            std::fs::read_to_string(path.join("agent.json")).unwrap(),
            "{ incomplete data"
        );
        assert!(host.events.is_empty());
    }

    #[test]
    fn scheduled_skill_history_collapses_prechecks_and_projects_live_proposals() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let (base_url, hits, stop, server) = spawn_loopback_model_server_with(|request| {
            request
                .contains("invalid-fixture-output")
                .then(|| "invalid JSON".to_owned())
        });
        let mut host = history_fixture_host(path, &base_url);
        let fire = json!({ "skillId": "organize-inbox", "source": "schedule" });
        let mut store = AgentStore::load(path);
        store.remember_run(
            json!({ "id": "legacy", "kind": "skill", "name": "Earlier run", "accepted": true }),
        );
        store.save(path).unwrap();
        let mail_before = std::fs::read(path.join("mail.sqlite")).unwrap();

        for _ in 0..5 {
            let result = history_call(&mut host, "emailBrain:runSkill", fire.clone());
            assert_eq!(result["reason"], "consent_required");
            assert_eq!(result["status"], "not_started");
            assert_eq!(result["errorCode"], "ai-consent-required");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(host.events.is_empty());
        assert!(!AgentStore::load(path).schedules[0]["lastError"]
            .as_str()
            .unwrap()
            .is_empty());
        let blocked = history_call(&mut host, "nativeAgent:history", json!({}));
        let consent = &blocked["runs"][0];
        assert_eq!(consent["triggerSource"], "scheduled");
        assert_eq!(consent["collapsedCount"], 5);
        assert_eq!(blocked["runs"].as_array().unwrap().len(), 2);
        assert_eq!(blocked["proposals"], json!([]));
        let denied_chat = dispatch(
            &mut host,
            "nativeAgent:chatShow",
            &json!({ "runId": consent["id"] }),
        )
        .unwrap();
        assert_eq!(denied_chat["value"]["success"], false);
        assert!(!path.join("agent-chat.json").exists());

        write_background_consent(path, &base_url, "history-fixture", "fixture-key");
        let scheduled = history_call(&mut host, "emailBrain:runSkill", fire.clone());
        let manual = history_call(
            &mut host,
            "nativeAgent:chat",
            json!({ "text": "run Organize Inbox" }),
        );
        assert_eq!(manual["intent"], "skill");
        let manual = &manual["result"];
        assert_ne!(scheduled["runId"], manual["runId"]);
        assert_eq!(scheduled["triggerSource"], "scheduled");
        assert_eq!(manual["triggerSource"], "manual");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(host.events.len(), 1);
        assert_eq!(host.events[0].0, "emailBrain:scheduleFired");

        let schedule = AgentStore::load(path).schedules.remove(0);
        assert_eq!(
            schedule["lastScheduledInputHash"].as_str().unwrap().len(),
            64
        );
        for _ in 0..5 {
            let result = history_call(&mut host, "emailBrain:runSkill", fire.clone());
            assert_eq!(result["reason"], "unchanged_cache");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(host.events.len(), 1);
        assert_eq!(AgentStore::load(path).schedules[0], schedule);
        assert_eq!(
            std::fs::read(path.join("mail.sqlite")).unwrap(),
            mail_before
        );

        let history = history_call(&mut host, "nativeAgent:history", json!({}));
        assert_eq!(history["runs"][0]["collapsedCount"], 5);
        assert_eq!(history["runs"][0]["reason"], "unchanged_cache");
        let find = |id: &Value| {
            history["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| &row["id"] == id)
                .unwrap()
        };
        for result in [&scheduled, manual] {
            let run = find(&result["runId"]);
            assert_eq!(run["status"], "completed");
            assert_eq!(run["createdProposalCount"], 1);
            assert_eq!(run["pendingProposalCount"], 1);
            assert_eq!(
                run["pendingProposalIds"],
                json!([result["proposals"][0]["id"]])
            );
            assert_eq!(result["proposals"][0]["runId"], run["id"]);
        }
        assert!(find(&json!("legacy")).get("triggerSource").is_none());
        history_call(
            &mut host,
            "emailBrain:dismissProposal",
            json!({ "proposalId": scheduled["proposals"][0]["id"] }),
        );
        let home = history_call(&mut host, "nativeAgent:home", json!({}));
        let history = history_call(&mut host, "nativeAgent:history", json!({}));
        assert_eq!(home["proposals"], history["proposals"]);
        assert_eq!(home["runs"], history["runs"]);
        assert_eq!(history["proposals"].as_array().unwrap().len(), 1);
        let prior_run = history["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == scheduled["runId"])
            .unwrap();
        assert_eq!(prior_run["createdProposalCount"], 1);
        assert_eq!(prior_run["pendingProposalCount"], 0);

        assert_eq!(
            history_call(
                &mut host,
                "emailBrain:runSkill",
                json!({ "skillId": "organize-inbox", "source": "schedule", "force": true })
            )["status"],
            "completed"
        );
        history_call(
            &mut host,
            "nativeAgent:memorySet",
            json!({ "notes": "invalid-fixture-output" }),
        );
        assert_eq!(
            history_call(&mut host, "emailBrain:runSkill", fire)["status"],
            "failed"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        assert_eq!(host.events.last().unwrap().1["accepted"], false);
        let failed = history_call(&mut host, "nativeAgent:history", json!({}));
        assert_eq!(failed["runs"][0]["status"], "failed");
        assert_eq!(failed["runs"][0]["reason"], "execution_failed");
        assert_eq!(
            AgentStore::load(path).schedules[0]["lastScheduledInputHash"],
            schedule["lastScheduledInputHash"]
        );
        assert_eq!(
            std::fs::read(path.join("mail.sqlite")).unwrap(),
            mail_before
        );
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
    }

    #[test]
    fn in_flight_skill_preserves_todos_brain_and_reconfigured_schedule() {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let (started, seen) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let mut first = true;
        let (base_url, hits, stop, server) = spawn_loopback_model_server_with(move |_| {
            if std::mem::take(&mut first) {
                started.send(()).unwrap();
                paused.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            None
        });
        let mut host = history_fixture_host(path, &base_url);
        write_background_consent(path, &base_url, "history-fixture", "fixture-key");
        let fire = json!({ "skillId": "organize-inbox", "source": "schedule" });
        let first_path = path.to_path_buf();
        let attempt = fire.clone();
        let active = thread::spawn(move || {
            let mut worker = TestHost::new(&first_path);
            let result = history_call(&mut worker, "emailBrain:runSkill", attempt);
            (result, worker.events)
        });
        seen.recv_timeout(Duration::from_secs(10)).unwrap();
        let before = std::fs::read(path.join("mail.sqlite")).unwrap();
        for _ in 0..5 {
            let duplicate = history_call(&mut host, "emailBrain:runSkill", fire.clone());
            assert_eq!(duplicate["reason"], "already_running");
            assert_eq!(duplicate["errorCode"], "ai-busy");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(host.events.is_empty());
        assert!(AgentStore::load(path).proposals.is_empty());
        history_call(
            &mut host,
            "nativeAgent:home:todoUpdate",
            json!({ "messageId": "m-1", "status": "done" }),
        );
        history_call(
            &mut host,
            "emailBrain:addWritingRule",
            json!({ "text": "Use short sentences." }),
        );
        history_call(
            &mut host,
            "emailBrain:setSkillSchedule",
            json!({ "skillId": "organize-inbox", "kind": "interval", "everyMinutes": 25 }),
        );
        resume.send(()).unwrap();
        let (result, events) = active.join().unwrap();
        assert_eq!(result["status"], "completed");
        assert_eq!(events.len(), 1);
        let store = AgentStore::load(path);
        assert_eq!(store.schedules[0]["everyMinutes"], 25);
        assert!(store.schedules[0].get("lastScheduledInputHash").is_none());
        assert_eq!(store.todos["m-1"]["status"], "done");
        assert!(BrainStore::load(path)
            .writing_brief()
            .contains("Use short sentences."));
        let history = history_call(&mut host, "nativeAgent:history", json!({}));
        let duplicate = history["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["reason"] == "already_running")
            .unwrap();
        assert_eq!(duplicate["collapsedCount"], 5);
        assert_eq!(store.proposals.len(), 1);
        assert_eq!(std::fs::read(path.join("mail.sqlite")).unwrap(), before);
        assert_eq!(
            history_call(&mut host, "emailBrain:runSkill", fire)["status"],
            "completed"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
    }

    #[test]
    fn all_43_channels_consent_block_loopback_and_learning() {
        let dir = TempDir::new().unwrap();
        seed_synthetic_mail_db(dir.path());
        let (base_url, hits, stop, handle) = spawn_loopback_model_server();
        let mut host = TestHost::new(dir.path());
        let api_key = "test-key";
        let model = "synthetic-model";

        std::fs::write(
            dir.path().join("ai.json"),
            json!({ "authMode": "api_key", "baseUrl": base_url, "model": model, "apiKey": api_key })
                .to_string(),
        )
        .unwrap();

        assert!(dispatch(&mut host, "mail:listAccounts", &json!({})).is_none());

        // 1. Strict auto-processing consent block: zero HTTP calls allowed.
        for (ch, arg) in [
            ("emailBrain:refresh", json!({})),
            (
                "emailBrain:runSkill",
                json!({ "skillId": "morning-brief", "source": "schedule" }),
            ),
            ("nativeAgent:triage", json!({ "source": "open" })),
        ] {
            let res = dispatch(&mut host, ch, &arg).unwrap();
            assert_eq!(
                res["value"]["data"]["accepted"],
                json!(false),
                "expected consent block on {ch}"
            );
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "blocked calls must make zero HTTP requests"
        );

        // Grant stale model fingerprint -> still blocked!
        write_background_consent(dir.path(), &base_url, "other-model", api_key);
        let stale = dispatch(
            &mut host,
            "nativeAgent:triage",
            &json!({ "source": "open" }),
        )
        .unwrap();
        assert_eq!(stale["value"]["data"]["accepted"], json!(false));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Grant matching consent -> background + manual calls succeed against loopback stub!
        write_background_consent(dir.path(), &base_url, model, api_key);

        let rebuild = dispatch(&mut host, "emailBrain:rebuild", &json!({})).unwrap();
        assert_eq!(rebuild["value"]["data"]["accepted"], json!(true));
        assert_eq!(rebuild["value"]["data"]["cached"], json!(true));
        assert_eq!(rebuild["value"]["data"]["completed"], json!(true));
        assert!(host
            .events
            .iter()
            .any(|(c, p)| c == "emailBrain:rebuildState" && p["phase"] == "ready"));
        assert!(host.events.iter().any(|(c, _)| c == "emailBrain:updated"));

        let cached = dispatch(&mut host, "emailBrain:getCached", &json!({})).unwrap();
        assert_eq!(
            cached["value"]["data"]["persona"]["profile"]["meta"]["ownerName"],
            json!("Owner")
        );
        let status = dispatch(&mut host, "emailBrain:getRefreshStatus", &json!({})).unwrap();
        assert_eq!(status["value"]["data"]["backgroundAllowed"], json!(true));

        let auto_refresh = dispatch(&mut host, "emailBrain:refresh", &json!({})).unwrap();
        assert_eq!(auto_refresh["value"]["data"]["cached"], json!(true));
        let manual_refresh = dispatch(
            &mut host,
            "emailBrain:refresh",
            &json!({ "source": "manual" }),
        )
        .unwrap();
        assert_eq!(manual_refresh["value"]["data"]["accepted"], json!(true));
        assert_eq!(manual_refresh["value"]["data"]["cached"], json!(true));
        assert_eq!(manual_refresh["value"]["data"]["completed"], json!(true));

        let added_rule = dispatch(
            &mut host,
            "emailBrain:addWritingRule",
            &json!({ "text": "Stay crisp" }),
        )
        .unwrap();
        let rule_id = added_rule["value"]["data"]["persona"]["profile"]["sections"][0]["rows"][0]
            ["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = dispatch(
            &mut host,
            "emailBrain:setWritingRule",
            &json!({ "itemId": rule_id, "text": "Stay ultra crisp" }),
        )
        .unwrap();
        let fixed_item = dispatch(
            &mut host,
            "emailBrain:fixItem",
            &json!({ "itemId": rule_id, "value": "Stay ultra crisp", "prompt": "Shorter" }),
        )
        .unwrap();
        assert_eq!(
            fixed_item["value"]["data"]["value"],
            json!("Very direct and brief")
        );
        let _ = dispatch(
            &mut host,
            "emailBrain:forgetItem",
            &json!({ "itemId": rule_id }),
        )
        .unwrap();
        let _ = dispatch(
            &mut host,
            "emailBrain:deleteWritingRule",
            &json!({ "itemId": rule_id }),
        )
        .unwrap();

        let cats = dispatch(&mut host, "emailBrain:getCategories", &json!({})).unwrap();
        assert_eq!(
            cats["value"]["data"]["categories"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        let added_cat = dispatch(
            &mut host,
            "emailBrain:addCategoryViaPrompt",
            &json!({ "prompt": "Finance mail" }),
        )
        .unwrap();
        assert_eq!(
            added_cat["value"]["data"]["command"]["name"],
            json!("Finance")
        );
        let fixed_cat = dispatch(
            &mut host,
            "emailBrain:fixCategory",
            &json!({ "itemId": "fyi", "prompt": "Rewrite" }),
        )
        .unwrap();
        assert_eq!(fixed_cat["value"]["data"]["category"]["id"], json!("fyi"));
        let _ = dispatch(
            &mut host,
            "emailBrain:saveCategories",
            &cats["value"]["data"]["categories"],
        )
        .unwrap();

        let custom = dispatch(
            &mut host,
            "emailBrain:saveCustomSkill",
            &json!({
                "name": "Quarterly Plan",
                "description": "Summarize plans",
                "instruction": "Summarize Q4 plans.",
                "moves": true
            }),
        )
        .unwrap();
        let custom_id = custom["value"]["data"]["skill"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = dispatch(
            &mut host,
            "emailBrain:setSkillSchedule",
            &json!({ "skillId": custom_id, "kind": "interval", "everyMinutes": 15 }),
        )
        .unwrap();
        let scheduled_run = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": custom_id, "source": "schedule" }),
        )
        .unwrap();
        assert_eq!(scheduled_run["value"]["data"]["accepted"], json!(true));
        assert!(host
            .events
            .iter()
            .any(|(c, _)| c == "emailBrain:scheduleFired"));
        let _ = dispatch(
            &mut host,
            "emailBrain:deleteSkillSchedule",
            &json!({ "skillId": custom_id }),
        )
        .unwrap();

        let prop_id = scheduled_run["value"]["data"]["proposals"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let prepared = dispatch(
            &mut host,
            "emailBrain:confirmProposal",
            &json!({ "proposalId": prop_id, "phase": "prepare" }),
        )
        .unwrap();
        assert_eq!(prepared["value"]["data"]["accepted"], json!(true));
        assert_eq!(prepared["value"]["data"]["ready"], json!(true));
        assert_eq!(
            prepared["value"]["data"]["targetFolderPath"],
            json!("Planning")
        );

        let confirmed = dispatch(
            &mut host,
            "emailBrain:confirmProposal",
            &json!({ "proposalId": prop_id }),
        )
        .unwrap();
        assert_eq!(confirmed["value"]["data"]["accepted"], json!(true));
        assert_eq!(confirmed["value"]["data"]["pending"], json!(false));
        let conn = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        let moved_folder: String = conn
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(moved_folder, "Planning");
        // Move back to INBOX so a follow-up skill run + dismiss test has a valid inbox target.
        conn.execute(
            "UPDATE messages SET folder_path = 'INBOX' WHERE id = 'm-1'",
            [],
        )
        .unwrap();
        drop(conn);

        let second_run = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": custom_id }),
        )
        .unwrap();
        assert_eq!(second_run["value"]["data"]["accepted"], json!(true));
        let prop_id_2 = second_run["value"]["data"]["proposals"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let dismissed = dispatch(
            &mut host,
            "emailBrain:dismissProposal",
            &json!({ "proposalId": prop_id_2 }),
        )
        .unwrap();
        assert_eq!(dismissed["value"]["data"]["accepted"], json!(true));

        let _ = dispatch(
            &mut host,
            "emailBrain:removeSkill",
            &json!({ "skillId": "newsletter-digest" }),
        )
        .unwrap();
        let lib = dispatch(&mut host, "emailBrain:getLibrarySkills", &json!({})).unwrap();
        assert_eq!(lib["value"]["data"].as_array().unwrap().len(), 1);
        let _ = dispatch(
            &mut host,
            "emailBrain:installSkill",
            &json!({ "skillId": "newsletter-digest" }),
        )
        .unwrap();
        let _ = dispatch(&mut host, "emailBrain:getSkills", &json!({})).unwrap();
        let _ = dispatch(
            &mut host,
            "emailBrain:deleteCustomSkill",
            &json!({ "skillId": custom_id }),
        )
        .unwrap();

        // Native agent triage, home, markReadCompletesAgentTodos, learning, chat, memory
        let triage = dispatch(
            &mut host,
            "nativeAgent:triage",
            &json!({ "source": "open" }),
        )
        .unwrap();
        assert_eq!(triage["value"]["data"]["accepted"], json!(true));
        assert!(host
            .events
            .iter()
            .any(|(c, _)| c == "nativeAgent:homeUpdated"));

        let reply_before = dispatch(
            &mut host,
            "nativeAgent:home:replyTarget",
            &json!({ "messageId": "m-1" }),
        )
        .unwrap();
        assert_eq!(reply_before["value"]["data"]["messageId"], json!("m-1"));

        // markReadCompletesAgentTodos = false leaves todo open
        std::fs::write(
            dir.path().join("settings.json"),
            json!({ "markReadCompletesAgentTodos": false }).to_string(),
        )
        .unwrap();
        let _ = dispatch(
            &mut host,
            "nativeAgent:home:todoUpdate",
            &json!({ "messageId": "m-1", "source": "markRead" }),
        )
        .unwrap();
        assert_eq!(
            dispatch(
                &mut host,
                "nativeAgent:home:replyTarget",
                &json!({ "messageId": "m-1" })
            )
            .unwrap()["value"]["data"]["messageId"],
            json!("m-1")
        );

        // markReadCompletesAgentTodos = true marks todo done
        std::fs::write(
            dir.path().join("settings.json"),
            json!({ "markReadCompletesAgentTodos": true }).to_string(),
        )
        .unwrap();
        let completed = dispatch(
            &mut host,
            "nativeAgent:home:todoUpdate",
            &json!({ "messageId": "m-1", "source": "markRead" }),
        )
        .unwrap();
        assert_eq!(
            completed["value"]["data"]["sections"][0]["items"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            dispatch(
                &mut host,
                "nativeAgent:home:replyTarget",
                &json!({ "messageId": "m-1" })
            )
            .unwrap()["value"]["data"],
            Value::Null
        );

        // Learning threshold 3 + persistence + forget
        for stamp in [1001_u64, 1002, 1003] {
            let obs = dispatch(
                &mut host,
                "nativeAgent:learning:observe",
                &json!({
                    "kind": "action",
                    "action": "reply",
                    "begunAt": stamp,
                    "items": [{ "messageId": "m-1" }]
                }),
            )
            .unwrap();
            assert_eq!(obs["value"]["success"], json!(true));
        }
        let learned_list = dispatch(&mut host, "nativeAgent:learning:list", &json!({})).unwrap();
        let sender_row = learned_list["value"]["data"]["patterns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "action:reply:sender:ada%40example.test")
            .unwrap()
            .clone();
        assert_eq!(sender_row["count"], json!(3));
        assert_eq!(sender_row["learned"], json!(true));

        let moved = dispatch(
            &mut host,
            "nativeAgent:learning:moveCategory",
            &json!({
                "messageId": "m-1",
                "toCategoryId": "fyi",
                "begunAt": 2001
            }),
        )
        .unwrap();
        assert_eq!(moved["value"]["success"], json!(true));

        let _ = dispatch(
            &mut host,
            "nativeAgent:learning:forget",
            &json!({ "id": "action:reply:sender:ada%40example.test" }),
        )
        .unwrap();
        assert_eq!(
            dispatch(&mut host, "nativeAgent:home", &json!({})).unwrap()["value"]["success"],
            json!(true)
        );
        assert_eq!(
            dispatch(&mut host, "nativeAgent:home:skills", &json!({})).unwrap()["value"]["success"],
            json!(true)
        );
        assert_eq!(
            dispatch(&mut host, "nativeAgent:home:librarySkills", &json!({})).unwrap()["value"]
                ["success"],
            json!(true)
        );
        assert_eq!(
            dispatch(&mut host, "nativeAgent:home:todosCached", &json!({})).unwrap()["value"]
                ["success"],
            json!(true)
        );
        assert_eq!(
            dispatch(&mut host, "nativeAgent:home:refreshTaxonomy", &json!({})).unwrap()["value"]
                ["data"]["stale"],
            json!(true)
        );
        assert_eq!(
            dispatch(&mut host, "nativeAgent:getTriage", &json!({})).unwrap()["value"]["success"],
            json!(true)
        );

        let _ = dispatch(
            &mut host,
            "nativeAgent:memorySet",
            &json!({ "notes": "Ada owns budget." }),
        )
        .unwrap();
        assert_eq!(
            dispatch(&mut host, "nativeAgent:memoryGet", &json!({})).unwrap()["value"]["data"]
                ["notes"],
            json!("Ada owns budget.")
        );
        let chat_res = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({ "text": "Who sent budget review?" }),
        )
        .unwrap();
        assert_eq!(chat_res["value"]["data"]["intent"], json!("chat"));
        let hist = dispatch(&mut host, "nativeAgent:history", &json!({})).unwrap();
        let run_id = hist["value"]["data"]["runs"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            dispatch(
                &mut host,
                "nativeAgent:chatShow",
                &json!({ "runId": run_id })
            )
            .unwrap()["value"]["data"]["intent"],
            json!("history")
        );
        let chat_hist = dispatch(&mut host, "nativeAgent:chatHistory", &json!({})).unwrap();
        assert!(!chat_hist["value"]["data"]["turns"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(hits.load(Ordering::SeqCst) >= 7);

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn window_isolation_enforces_main_compose_and_rejects_other_windows() {
        let dir = TempDir::new().unwrap();
        for win in [
            Window::Reader,
            Window::AiSetup,
            Window::Translate,
            Window::ReceiptPdf,
        ] {
            let mut host = TestHost::with_window(dir.path(), win);
            assert!(dispatch(&mut host, "emailBrain:getCached", &json!({})).is_none());
            assert!(dispatch(&mut host, "nativeAgent:home", &json!({})).is_none());
            assert!(dispatch(&mut host, "nativeAgent:home:replyTarget", &json!({})).is_none());
            assert!(dispatch(&mut host, "nativeAgent:home:todoUpdate", &json!({})).is_none());
        }

        let mut compose = TestHost::with_window(dir.path(), Window::Compose);
        assert!(dispatch(&mut compose, "emailBrain:getCached", &json!({})).is_none());
        assert!(dispatch(&mut compose, "nativeAgent:home", &json!({})).is_none());
        assert!(dispatch(
            &mut compose,
            "nativeAgent:home:replyTarget",
            &json!({ "text": "hello" })
        )
        .is_some());
        assert!(dispatch(&mut compose, "nativeAgent:home:todoUpdate", &json!({})).is_some());
    }

    #[test]
    fn consent_fails_closed_for_fingerprint_scopes_secrets_and_chatgpt() {
        use crate::consent_client::verify_automatic_consent;

        let dir = TempDir::new().unwrap();
        let mut host = TestHost::new(dir.path());
        host.write_secret("ai:api_key", "secret-from-keychain")
            .unwrap();
        std::fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": "api_key",
                "baseUrl": "https://api.example.test/v1",
                "model": "m1",
                "apiKey": "stale-file-key"
            })
            .to_string(),
        )
        .unwrap();
        let cfg = crate::consent_client::load_ai_config(&host, dir.path());
        assert_eq!(cfg.api_key, "secret-from-keychain");

        let dest = cfg.completions_url().unwrap();
        let valid_fp = sha256_hex(
            json!([
                "scoped-ai-use-v1",
                "api_key",
                dest,
                "m1",
                "",
                "secret-from-keychain"
            ])
            .to_string()
            .as_bytes(),
        );

        // Missing fingerprint must fail closed.
        std::fs::write(
            dir.path().join("ai-consent.json"),
            json!({
                "format": "ai-background-v1",
                "background": true,
                "scopes": { "core": 1, "background": 1 }
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_automatic_consent(&host, dir.path(), &cfg).is_err());

        // Non-64-hex fingerprint must fail closed.
        std::fs::write(
            dir.path().join("ai-consent.json"),
            json!({
                "format": "ai-background-v1",
                "background": true,
                "scopes": { "core": 1, "background": 1 },
                "fingerprint": "not-64-hex"
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_automatic_consent(&host, dir.path(), &cfg).is_err());

        // Strict scope core == 1 required (2 or 0 rejected).
        std::fs::write(
            dir.path().join("ai-consent.json"),
            json!({
                "format": "ai-background-v1",
                "background": true,
                "scopes": { "core": 2, "background": 1 },
                "fingerprint": valid_fp
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_automatic_consent(&host, dir.path(), &cfg).is_err());

        // Valid api_key grant succeeds.
        std::fs::write(
            dir.path().join("ai-consent.json"),
            json!({
                "format": "ai-background-v1",
                "background": true,
                "scopes": { "core": 1, "background": 1 },
                "fingerprint": valid_fp
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_automatic_consent(&host, dir.path(), &cfg).is_ok());

        // ChatGPT mode requires ai:chatgpt_credentials matching host/chatgpt-store.js:
        // { version: 1, hostId, activeId, registrations: [{ id, connected, scopes, backgroundConsent, accessToken }] }.
        let mut cg_host = TestHost::new(dir.path());
        std::fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5"
            })
            .to_string(),
        )
        .unwrap();
        let cg_cfg = crate::consent_client::load_ai_config(&cg_host, dir.path());
        let cg_fp = sha256_hex(
            json!([
                "scoped-ai-use-v1",
                "chatgpt",
                "https://api.openai.com/v1/responses",
                "gpt-5",
                "acct-42",
                ""
            ])
            .to_string()
            .as_bytes(),
        );
        std::fs::write(
            dir.path().join("ai-consent.json"),
            json!({
                "format": "ai-background-v1",
                "background": true,
                "scopes": { "core": 1, "background": 1 },
                "fingerprint": cg_fp
            })
            .to_string(),
        )
        .unwrap();
        assert!(verify_automatic_consent(&cg_host, dir.path(), &cg_cfg).is_err());

        // Reject missing chatgpt.tokens.use.direct scope.
        cg_host
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "host-1",
                    "activeId": "acct-42",
                    "registrations": [{
                        "id": "acct-42",
                        "connected": true,
                        "scopes": ["resource.invoke"],
                        "backgroundConsent": true,
                        "accessToken": "tok-123"
                    }]
                })
                .to_string(),
            )
            .unwrap();
        assert!(verify_automatic_consent(&cg_host, dir.path(), &cg_cfg).is_err());

        // Reject backgroundConsent: false.
        cg_host
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "host-1",
                    "activeId": "acct-42",
                    "registrations": [{
                        "id": "acct-42",
                        "connected": true,
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "backgroundConsent": false,
                        "accessToken": "tok-123"
                    }]
                })
                .to_string(),
            )
            .unwrap();
        assert!(verify_automatic_consent(&cg_host, dir.path(), &cg_cfg).is_err());

        // Reject empty accessToken or mismatched activeId.
        cg_host
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "host-1",
                    "activeId": "acct-42",
                    "registrations": [{
                        "id": "acct-other",
                        "connected": true,
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "backgroundConsent": true,
                        "accessToken": "tok-123"
                    }]
                })
                .to_string(),
            )
            .unwrap();
        assert!(verify_automatic_consent(&cg_host, dir.path(), &cg_cfg).is_err());

        cg_host
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "host-1",
                    "activeId": "acct-42",
                    "registrations": [{
                        "id": "acct-42",
                        "connected": true,
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "backgroundConsent": true,
                        "accessToken": ""
                    }]
                })
                .to_string(),
            )
            .unwrap();
        assert!(verify_automatic_consent(&cg_host, dir.path(), &cg_cfg).is_err());

        // Valid registration matching activeId passes.
        cg_host
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "host-1",
                    "activeId": "acct-42",
                    "registrations": [{
                        "id": "acct-42",
                        "connected": true,
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "backgroundConsent": true,
                        "accessToken": "tok-123"
                    }]
                })
                .to_string(),
            )
            .unwrap();
        assert!(verify_automatic_consent(&cg_host, dir.path(), &cg_cfg).is_ok());
    }

    #[test]
    fn refresh_aborts_before_http_when_store_save_fails() {
        let dir = TempDir::new().unwrap();
        let (base_url, hits, stop, handle) = spawn_loopback_model_server();
        let mut host = TestHost::new(dir.path());
        let api_key = "test-key";
        let model = "synthetic-model";
        std::fs::write(
            dir.path().join("ai.json"),
            json!({ "authMode": "api_key", "baseUrl": base_url, "model": model, "apiKey": api_key })
                .to_string(),
        )
        .unwrap();
        write_background_consent(dir.path(), &base_url, model, api_key);
        // Make brain.json path a directory so BrainStore::save fails cleanly.
        std::fs::create_dir_all(dir.path().join("brain.json")).unwrap();

        let res = dispatch(&mut host, "emailBrain:refresh", &json!({})).unwrap();
        assert_eq!(res["value"]["data"]["accepted"], json!(false));
        assert_eq!(res["value"]["data"]["reason"], json!("store_save_failed"));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn mailbox_and_stores_reject_nonempty_journal_and_symlinks() {
        use crate::mailbox::has_accounts;
        #[cfg(unix)]
        use crate::store::{read_json_or, BrainStore};

        let dir = TempDir::new().unwrap();
        seed_synthetic_mail_db(dir.path());
        assert!(has_accounts(dir.path()));

        std::fs::write(dir.path().join("mail.sqlite.journal"), b"pending").unwrap();
        assert!(!has_accounts(dir.path()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_dir = TempDir::new().unwrap();
            let target_json = sym_dir.path().join("outside.json");
            std::fs::write(&target_json, r#"{"userRules":["r1"]}"#).unwrap();
            symlink(&target_json, sym_dir.path().join("brain.json")).unwrap();
            assert!(read_json_or(&sym_dir.path().join("brain.json"), json!({})).is_err());
            assert!(BrainStore::load(sym_dir.path()).user_rules.is_empty());

            symlink(
                dir.path().join("mail.sqlite"),
                sym_dir.path().join("mail.sqlite"),
            )
            .unwrap();
            assert!(!has_accounts(sym_dir.path()));
        }
    }

    #[test]
    fn chatgpt_oauth_chat_completions_uses_responses_sse_and_bearer_token() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx_req, rx_req) = std::sync::mpsc::channel::<(String, Value)>();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 32 * 1024];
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
            let _ = tx_req.send((head, req_json));

            let sse = concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"One inbox budget review awaits you.\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let dir = TempDir::new().unwrap();
        seed_synthetic_mail_db(dir.path());
        std::fs::write(
            dir.path().join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5.4",
                "chatgptEndpoint": format!("http://127.0.0.1:{port}/v1/responses")
            }))
            .unwrap(),
        )
        .unwrap();

        let mut host = TestHost::new(dir.path());
        // Manual ChatGPT action must work even when backgroundConsent is false.
        host.write_secret(
            "ai:chatgpt_credentials",
            &json!({
                "version": 1,
                "activeId": "acct-oauth-1",
                "registrations": [{
                    "id": "acct-oauth-1",
                    "connected": true,
                    "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                    "backgroundConsent": false,
                    "accessToken": "chatgpt-oauth-tok-1",
                    "expiresAt": "2099-01-01T00:00:00Z"
                }]
            })
            .to_string(),
        )
        .unwrap();

        let reply = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({ "text": "What needs review?" }),
        )
        .unwrap();
        assert_eq!(
            reply["value"]["data"]["turn"]["text"],
            json!("One inbox budget review awaits you.")
        );
        assert_eq!(reply["value"]["data"]["turn"]["error"], json!(false));

        let (head, body) = rx_req.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.starts_with("POST /v1/responses "));
        assert!(head
            .to_ascii_lowercase()
            .contains("authorization: bearer chatgpt-oauth-tok-1"));
        assert!(head
            .to_ascii_lowercase()
            .contains("accept: text/event-stream"));
        assert_eq!(body["model"], "gpt-5.4");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert!(body.get("messages").is_none());
        assert!(body.get("temperature").is_none());
        assert_eq!(body["input"][0]["role"], "developer");

        // Expired ChatGPT credentials fail closed before making network call.
        host.write_secret(
            "ai:chatgpt_credentials",
            &json!({
                "version": 1,
                "activeId": "acct-oauth-1",
                "registrations": [{
                    "id": "acct-oauth-1",
                    "connected": true,
                    "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                    "backgroundConsent": false,
                    "accessToken": "expired-tok",
                    "expiresAt": "2020-01-01T00:00:00Z"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let expired_reply = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({ "text": "Still connected?" }),
        )
        .unwrap();
        assert_eq!(expired_reply["value"]["data"]["turn"]["error"], json!(true));
        let err_txt = expired_reply["value"]["data"]["turn"]["text"]
            .as_str()
            .unwrap_or("");
        assert!(err_txt.contains("Settings -> AI"), "err={err_txt}");
        assert!(!err_txt.contains("Morrow Mail -> AI Setup"));

        let _ = server.join();
    }

    #[test]
    fn native_agent_triage_checks_ai_and_mailbox_gate_before_automatic_consent() {
        // 1. Connected mailbox, no API key / no ChatGPT login, automatic open: must report needs_key, not consent_required.
        let dir = TempDir::new().unwrap();
        seed_synthetic_mail_db(dir.path());
        let mut host = TestHost::new(dir.path());

        let no_key_res = dispatch(
            &mut host,
            "nativeAgent:triage",
            &json!({ "source": "open" }),
        )
        .unwrap();
        assert_eq!(no_key_res["value"]["data"]["accepted"], json!(false));
        assert_eq!(no_key_res["value"]["data"]["reason"], json!("needs_key"));
        let msg = no_key_res["value"]["data"]["error"].as_str().unwrap_or("");
        assert!(msg.contains("Settings -> AI"), "msg={msg}");
        assert!(!msg.contains("Automatic processing is off"));

        // 2. ChatGPT mode selected without credentials, automatic open: must also report needs_key.
        std::fs::write(
            dir.path().join("ai.json"),
            serde_json::to_vec(&json!({ "authMode": "chatgpt", "chatgptModel": "gpt-5.4" }))
                .unwrap(),
        )
        .unwrap();
        let cg_unauth_res = dispatch(
            &mut host,
            "nativeAgent:triage",
            &json!({ "source": "open" }),
        )
        .unwrap();
        assert_eq!(cg_unauth_res["value"]["data"]["reason"], json!("needs_key"));

        // 3. Configured API key, no mailbox connected, automatic open: must report needs_mailbox, not consent_required.
        let no_mail_dir = TempDir::new().unwrap();
        std::fs::write(
            no_mail_dir.path().join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": "https://api.x.ai/v1",
                "model": "grok-4.7",
                "apiKey": "k-1"
            }))
            .unwrap(),
        )
        .unwrap();
        let mut no_mail_host = TestHost::new(no_mail_dir.path());
        let no_mail_res = dispatch(
            &mut no_mail_host,
            "nativeAgent:triage",
            &json!({ "source": "open" }),
        )
        .unwrap();
        assert_eq!(
            no_mail_res["value"]["data"]["reason"],
            json!("needs_mailbox")
        );

        // 4. Both AI configured and mailbox connected, background consent off: reports consent_required.
        std::fs::write(
            dir.path().join("ai.json"),
            serde_json::to_vec(&json!({
                "authMode": "api_key",
                "baseUrl": "https://api.x.ai/v1",
                "model": "grok-4.7",
                "apiKey": "k-1"
            }))
            .unwrap(),
        )
        .unwrap();
        let consent_res = dispatch(
            &mut host,
            "nativeAgent:triage",
            &json!({ "source": "open" }),
        )
        .unwrap();
        assert_eq!(consent_res["value"]["data"]["accepted"], json!(false));
        assert_eq!(
            consent_res["value"]["data"]["reason"],
            json!("consent_required")
        );
        let consent_msg = consent_res["value"]["data"]["error"].as_str().unwrap_or("");
        assert!(
            consent_msg.contains("Run background AI"),
            "msg={consent_msg}"
        );
        assert!(consent_msg.contains("Settings -> AI"), "msg={consent_msg}");
    }

    #[test]
    fn confirm_proposal_supports_filing_receipts_and_reconciles_mail_actions() {
        let dir = TempDir::new().unwrap();
        seed_synthetic_mail_db(dir.path());
        let conn = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE mail_actions (
               id TEXT PRIMARY KEY,
               batch_id TEXT NOT NULL,
               message_id TEXT NOT NULL,
               account_id TEXT NOT NULL,
               generation INTEGER NOT NULL,
               intent_json TEXT NOT NULL,
               prior_json TEXT NOT NULL,
               prior_row_json TEXT,
               source_json TEXT NOT NULL,
               phase TEXT NOT NULL,
               receipt TEXT,
               error TEXT,
               undo_op_id TEXT,
               created_at INTEGER NOT NULL
             );
             INSERT INTO mail_actions (id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt, error, undo_op_id, created_at) VALUES
               ('act-done', 'b1', 'm-1', 'acc-1', 1, '{}', '{}', NULL, '{}', 'closed', 'completed', NULL, NULL, 1),
               ('act-sup', 'b1', 'm-1', 'acc-1', 2, '{}', '{}', NULL, '{}', 'closed', 'superseded', NULL, NULL, 2),
               ('act-unk', 'b1', 'm-1', 'acc-1', 3, '{}', '{}', NULL, '{}', 'closed', 'unknown', 'Connection lost after UID MOVE; check mailbox.', NULL, 3),
               ('act-fail', 'b1', 'm-1', 'acc-1', 4, '{}', '{}', NULL, '{}', 'closed', 'failed', 'Mailbox rejected MOVE.', NULL, 4),
               ('act-acc', 'b1', 'm-1', 'acc-1', 5, '{}', '{}', NULL, '{}', 'accepted', NULL, NULL, NULL, 5),
               ('act-pub', 'b1', 'm-1', 'acc-1', 6, '{}', '{}', NULL, '{}', 'publishing', 'completed', NULL, NULL, 6),
               ('act-closed-null', 'b1', 'm-1', 'acc-1', 7, '{}', '{}', NULL, '{}', 'closed', NULL, NULL, NULL, 7);",
        )
        .unwrap();
        drop(conn);

        assert!(crate::mailbox::lookup_mail_action(dir.path(), "act-acc").is_none());
        assert!(crate::mailbox::lookup_mail_action(dir.path(), "act-pub").is_none());
        assert!(crate::mailbox::lookup_mail_action(dir.path(), "act-closed-null").is_none());

        let mut store = crate::store::AgentStore::load(dir.path());
        store.proposals = [
            "p-commit",
            "p-pending",
            "p-sup",
            "p-unk",
            "p-fail",
            "p-acc",
            "p-pub",
        ]
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "kind": "move",
                "messageId": "m-1",
                "accountId": "acc-1",
                "labelName": "Planning",
                "status": "pending"
            })
        })
        .collect();
        store.save(dir.path()).unwrap();

        let mut host = TestHost::new(dir.path());
        let committed = dispatch(
            &mut host,
            "emailBrain:confirmProposal",
            &json!({
                "proposalId": "p-commit",
                "messageId": "m-1",
                "accountId": "acc-1",
                "labelName": "Planning",
                "filing": { "status": "completed", "actionId": "act-imap-1", "detail": "Moved to “Planning”." }
            }),
        )
        .unwrap();
        assert_eq!(committed["value"]["data"]["accepted"], json!(true));
        assert_eq!(committed["value"]["data"]["pending"], json!(false));

        for (pid, aid) in [
            ("p-pending", "act-done"),
            ("p-sup", "act-sup"),
            ("p-unk", "act-unk"),
            ("p-fail", "act-fail"),
            ("p-acc", "act-acc"),
            ("p-pub", "act-pub"),
        ] {
            let queued = dispatch(
                &mut host,
                "emailBrain:confirmProposal",
                &json!({
                    "proposalId": pid,
                    "messageId": "m-1",
                    "accountId": "acc-1",
                    "labelName": "Planning",
                    "filing": { "status": "pending", "actionId": aid }
                }),
            )
            .unwrap();
            assert_eq!(queued["value"]["data"]["accepted"], json!(false), "{pid}");
            assert_eq!(queued["value"]["data"]["pending"], json!(true), "{pid}");
        }

        // Loading home reconciles closed mail_actions while leaving accepted/publishing pending.
        let home = dispatch(&mut host, "nativeAgent:home", &json!({})).unwrap();
        let pending_props = home["value"]["data"]["proposals"].as_array().unwrap();
        assert_eq!(pending_props.len(), 5);
        let by_id = |id: &str| {
            pending_props
                .iter()
                .find(|p| p["id"].as_str() == Some(id))
                .unwrap()
        };
        assert_eq!(by_id("p-sup")["filing"]["status"], json!("unknown"));
        assert!(by_id("p-sup")["filing"]["error"]
            .as_str()
            .unwrap()
            .contains("superseded"));
        assert_eq!(by_id("p-unk")["filing"]["status"], json!("unknown"));
        assert_eq!(
            by_id("p-unk")["filing"]["error"],
            json!("Connection lost after UID MOVE; check mailbox.")
        );
        assert_eq!(by_id("p-fail")["filing"]["status"], json!("failed"));
        assert_eq!(
            by_id("p-fail")["filing"]["error"],
            json!("Mailbox rejected MOVE.")
        );
        assert_eq!(by_id("p-acc")["filing"]["status"], json!("pending"));
        assert_eq!(by_id("p-pub")["filing"]["status"], json!("pending"));

        // Superseded, unknown, and in-progress proposals refuse silent retry; failed may prepare retry.
        for (pid, expected_pending) in [
            ("p-sup", false),
            ("p-unk", false),
            ("p-acc", true),
            ("p-pub", true),
        ] {
            let retry = dispatch(
                &mut host,
                "emailBrain:confirmProposal",
                &json!({ "proposalId": pid }),
            )
            .unwrap();
            assert_eq!(retry["value"]["data"]["accepted"], json!(false), "{pid}");
            assert_eq!(
                retry["value"]["data"]["pending"],
                json!(expected_pending),
                "{pid}"
            );
        }
        let retry_fail = dispatch(
            &mut host,
            "emailBrain:confirmProposal",
            &json!({ "proposalId": "p-fail", "phase": "prepare" }),
        )
        .unwrap();
        assert_eq!(retry_fail["value"]["data"]["accepted"], json!(true));
    }

    #[test]
    fn w2_4_brain_completion_inbox_filtering_and_agent_draft_target_loopback() {
        use std::sync::Mutex;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let stop_c = Arc::clone(&stop);
        let captured_c = Arc::clone(&captured);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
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
                        let user_content = req_json["messages"]
                            .as_array()
                            .and_then(|arr| arr.last())
                            .and_then(|m| m["content"].as_str())
                            .unwrap_or("{}");
                        let user_payload: Value =
                            serde_json::from_str(user_content).unwrap_or(json!({}));
                        captured_c.lock().unwrap().push(user_payload.clone());

                        let content = if user_payload.get("personaMode").is_some() {
                            json!({
                                "ownerName": "Owner",
                                "writing": ["Short replies"],
                                "sections": [],
                                "voiceQuotes": ["Best, Owner"]
                            })
                            .to_string()
                        } else if user_payload.get("categories").is_some()
                            && user_payload.get("skill").is_none()
                        {
                            let items: Vec<Value> = user_payload["messages"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|m| {
                                    json!({
                                        "messageId": m["id"],
                                        "categoryId": "needs-you",
                                        "summary": format!("Summary for {}", m["id"].as_str().unwrap_or("")),
                                        "followUps": []
                                    })
                                })
                                .collect();
                            json!({ "items": items }).to_string()
                        } else if user_payload.get("movesAllowed").is_some() {
                            let moves: Vec<Value> = user_payload["messages"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .take(1)
                                .map(|m| {
                                    json!({
                                        "messageId": m["id"],
                                        "labelName": "Planning",
                                        "reason": "Inbox message"
                                    })
                                })
                                .collect();
                            json!({
                                "title": "Organize Inbox",
                                "summary": "Sorted inbox only.",
                                "sections": [{ "title": "Inbox", "items": ["Scanned inbox"] }],
                                "drafts": [],
                                "moves": moves,
                                "followUps": []
                            })
                            .to_string()
                        } else if user_payload["task"].as_str() == Some("draftReply") {
                            let instruction = user_payload["instruction"]
                                .as_str()
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            if instruction.contains("urgent") {
                                json!({
                                    "messageId": "msg-2",
                                    "to": "bob@example.invalid",
                                    "subject": "Re: Weekly sync",
                                    "body": "Handling the urgent sync item.",
                                    "summary": "Draft ready for Bob."
                                })
                                .to_string()
                            } else if instruction.contains("hallucinate") {
                                json!({
                                    "messageId": "msg-evil-999",
                                    "to": "carol@example.invalid",
                                    "subject": "Re: Quarterly Review",
                                    "body": "Fallback draft body.",
                                    "summary": "Draft ready."
                                })
                                .to_string()
                            } else {
                                // Intentionally omit messageId for deterministic binding tests to prove
                                // Rust backend selects target deterministically and passes target first.
                                let first = user_payload["messages"]
                                    .as_array()
                                    .and_then(|arr| arr.first())
                                    .cloned()
                                    .unwrap_or(json!({}));
                                json!({
                                    "to": first["fromAddress"].as_str().unwrap_or(""),
                                    "subject": format!("Re: {}", first["subject"].as_str().unwrap_or("")),
                                    "body": format!("Reply body for {}", first["id"].as_str().unwrap_or("")),
                                    "summary": format!("Draft ready for {}", first["id"].as_str().unwrap_or(""))
                                })
                                .to_string()
                            }
                        } else {
                            "OK".to_owned()
                        };

                        let resp_body = json!({
                            "choices": [{ "message": { "content": content } }]
                        })
                        .to_string();
                        let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        let _ = stream.write_all(http.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TempDir::new().unwrap();
        let db = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, provider_id TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL, from_addr TEXT NOT NULL, from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               thread_id TEXT NOT NULL, snippet TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               attachments_json TEXT NOT NULL DEFAULT '[]', is_draft INTEGER NOT NULL DEFAULT 0, gmail_id TEXT
             );
             INSERT INTO accounts VALUES ('acc-1', 'owner@example.invalid', 'Work', '{}', 'imap');
             INSERT INTO folders VALUES
               ('acc-1', 'INBOX', 'Inbox', 'inbox', NULL),
               ('acc-1', 'Sent', 'Sent', 'sent', NULL),
               ('acc-1', 'Archive', 'Archive', 'archive', NULL),
               ('acc-1', 'Planning', 'Planning', NULL, NULL);
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, from_address, from_display_name, date_iso, unread, thread_id, snippet, list_sort_ts) VALUES
               ('msg-1', 'acc-1', 'INBOX', 'Invoice #42', 'alice@example.invalid', 'alice@example.invalid', 'Alice', '2026-12-09T01:00:00Z', 1, 'th-1', 'Please confirm invoice #42.', 100),
               ('msg-2', 'acc-1', 'INBOX', 'Weekly sync', 'bob@example.invalid', 'bob@example.invalid', 'Bob', '2026-12-09T02:00:00Z', 1, 'th-2', 'Agenda for weekly sync.', 200),
               ('msg-3', 'acc-1', 'INBOX', 'Quarterly Review', 'carol@example.invalid', 'carol@example.invalid', 'Carol Chen', '2026-12-09T03:00:00Z', 1, 'th-3', 'Are we meeting tomorrow?', 300),
               ('msg-4', 'acc-1', 'Sent', 'Sent Proposal', 'owner@example.invalid', 'owner@example.invalid', 'Owner', '2026-12-09T04:00:00Z', 0, 'th-4', 'Already sent this.', 400),
               ('msg-5', 'acc-1', 'Archive', 'Old Archive', 'archive@example.invalid', 'archive@example.invalid', 'Archive Sender', '2026-12-09T05:00:00Z', 0, 'th-5', 'Archived note.', 500);",
        )
        .unwrap();
        drop(db);

        let base_url = format!("http://127.0.0.1:{port}/v1");
        let api_key = "test-key";
        let model = "synthetic-model";
        std::fs::write(
            dir.path().join("ai.json"),
            json!({ "authMode": "api_key", "baseUrl": base_url, "model": model, "apiKey": api_key })
                .to_string(),
        )
        .unwrap();
        write_background_consent(dir.path(), &base_url, model, api_key);

        let mut host = TestHost::new(dir.path());

        // 1. Email Brain Refresh & Rebuild return cached: true, completed: true -> no 15% hang.
        let refresh = dispatch(
            &mut host,
            "emailBrain:refresh",
            &json!({ "source": "manual" }),
        )
        .unwrap();
        assert_eq!(refresh["value"]["data"]["accepted"], json!(true));
        assert_eq!(refresh["value"]["data"]["cached"], json!(true));
        assert_eq!(refresh["value"]["data"]["completed"], json!(true));
        assert_eq!(refresh["value"]["data"]["mode"], json!("refresh"));
        assert!(
            matches!(
                host.events
                    .iter()
                    .rev()
                    .find(|(c, _)| c == "emailBrain:refreshState"),
                Some((_, p)) if p["refreshing"] == json!(false)
            ),
            "expected final refreshState refreshing=false"
        );

        let rebuild = dispatch(&mut host, "emailBrain:rebuild", &json!({})).unwrap();
        assert_eq!(rebuild["value"]["data"]["accepted"], json!(true));
        assert_eq!(rebuild["value"]["data"]["cached"], json!(true));
        assert_eq!(rebuild["value"]["data"]["completed"], json!(true));
        assert_eq!(rebuild["value"]["data"]["mode"], json!("rebuild"));
        assert!(
            matches!(
                host.events
                    .iter()
                    .rev()
                    .find(|(c, _)| c == "emailBrain:rebuildState"),
                Some((_, p)) if p["rebuilding"] == json!(false) && p["phase"] == json!("ready") && p["percent"] == json!(100)
            ),
            "expected final rebuildState rebuilding=false phase=ready percent=100"
        );

        // Brain persona distillation must still include Sent mail (msg-4).
        {
            let reqs = captured.lock().unwrap();
            let refresh_req = &reqs[0];
            assert!(refresh_req["sentCount"].as_u64().unwrap_or(0) >= 1);
            let ids: Vec<&str> = refresh_req["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["id"].as_str())
                .collect();
            assert!(
                ids.contains(&"msg-4"),
                "Brain sample must retain Sent mail: {ids:?}"
            );
        }

        // 2. Native Agent Triage & Organize Inbox strictly scan only 3 Inbox messages (exclude Sent msg-4 & Archive msg-5).
        let triage = dispatch(
            &mut host,
            "nativeAgent:triage",
            &json!({ "source": "open" }),
        )
        .unwrap();
        assert_eq!(triage["value"]["data"]["accepted"], json!(true));
        assert_eq!(
            triage["value"]["data"]["runs"][0]["summary"],
            json!("Sorted 3 inbox messages.")
        );
        let triaged_ids: Vec<&str> = triage["value"]["data"]["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["items"].as_array().into_iter().flatten())
            .filter_map(|item| item["messageId"].as_str())
            .collect();
        assert_eq!(triaged_ids.len(), 3);
        assert!(!triaged_ids.contains(&"msg-4"));
        assert!(!triaged_ids.contains(&"msg-5"));

        let organize = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "organize-inbox" }),
        )
        .unwrap();
        assert_eq!(organize["value"]["data"]["accepted"], json!(true));
        {
            let reqs = captured.lock().unwrap();
            let triage_prompt_ids: Vec<&str> = reqs[2]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["id"].as_str())
                .collect();
            assert_eq!(triage_prompt_ids, vec!["msg-3", "msg-2", "msg-1"]);
            let org_prompt_ids: Vec<&str> = reqs[3]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["id"].as_str())
                .collect();
            assert_eq!(org_prompt_ids, vec!["msg-3", "msg-2", "msg-1"]);
        }

        // 3a. Open Alice msg-1 + ask "Draft a reply to Alice about invoice #42" -> binds msg-1 (not newest msg-3).
        let alice_chat = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({
                "accountId": "acc-1",
                "text": "Draft a reply to Alice about invoice #42",
                "email": {
                    "id": "msg-1",
                    "subject": "Invoice #42",
                    "from": "alice@example.invalid",
                    "snippet": "Please confirm invoice #42."
                }
            }),
        )
        .unwrap();
        assert_eq!(alice_chat["value"]["data"]["intent"], json!("draft"));
        assert_eq!(
            alice_chat["value"]["data"]["result"]["drafts"][0]["messageId"],
            json!("msg-1")
        );
        assert_eq!(
            alice_chat["value"]["data"]["result"]["drafts"][0]["accountId"],
            json!("acc-1")
        );
        assert_eq!(
            alice_chat["value"]["data"]["result"]["drafts"][0]["to"],
            json!("alice@example.invalid")
        );

        // 3b. Open Carol msg-3, explicitly ask to reply to Alice -> overrides open msg-3 and binds msg-1.
        let conflict_chat = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({
                "accountId": "acc-1",
                "text": "Draft a reply to Alice about invoice #42",
                "email": {
                    "id": "msg-3",
                    "subject": "Quarterly Review",
                    "from": "carol@example.invalid",
                    "snippet": "Are we meeting tomorrow?"
                }
            }),
        )
        .unwrap();
        assert_eq!(
            conflict_chat["value"]["data"]["result"]["drafts"][0]["messageId"],
            json!("msg-1")
        );

        // 3c. Open Alice msg-1 with generic text sharing a snippet word ("tomorrow") from msg-3 -> stays on open msg-1.
        let open_chat = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({
                "accountId": "acc-1",
                "text": "Draft a reply saying I will review tomorrow.",
                "email": {
                    "id": "msg-1",
                    "subject": "Invoice #42",
                    "from": "alice@example.invalid",
                    "snippet": "Please confirm invoice #42."
                }
            }),
        )
        .unwrap();
        assert_eq!(
            open_chat["value"]["data"]["result"]["drafts"][0]["messageId"],
            json!("msg-1")
        );

        // 3d. Nonexistent payload.email.id ignored + falls back to contactEmail (bob@example.invalid -> msg-2).
        let contact_chat = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({
                "accountId": "acc-1",
                "text": "Draft a reply",
                "email": { "id": "msg-does-not-exist", "subject": "Fake", "from": "fake@example.invalid" },
                "contactEmail": "bob@example.invalid"
            }),
        )
        .unwrap();
        assert_eq!(
            contact_chat["value"]["data"]["result"]["drafts"][0]["messageId"],
            json!("msg-2")
        );

        // 3e. No open email/contactEmail, model picks valid candidate msg-2 -> binds msg-2.
        let model_pick_chat = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({
                "accountId": "acc-1",
                "text": "Draft a reply to the urgent one"
            }),
        )
        .unwrap();
        assert_eq!(
            model_pick_chat["value"]["data"]["result"]["drafts"][0]["messageId"],
            json!("msg-2")
        );

        // 3f. No open email/contactEmail, model returns unknown ID -> rejects hallucination and falls back to mail.first() (msg-3).
        let fallback_chat = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({
                "accountId": "acc-1",
                "text": "Draft a reply and hallucinate id"
            }),
        )
        .unwrap();
        assert_eq!(
            fallback_chat["value"]["data"]["result"]["drafts"][0]["messageId"],
            json!("msg-3")
        );

        {
            let reqs = captured.lock().unwrap();
            assert_eq!(reqs[4]["targetMessageId"], json!("msg-1"));
            assert_eq!(reqs[4]["messages"][0]["id"], json!("msg-1"));
            assert_eq!(reqs[5]["targetMessageId"], json!("msg-1"));
            assert_eq!(reqs[6]["targetMessageId"], json!("msg-1"));
            assert_eq!(reqs[7]["targetMessageId"], json!("msg-2"));
            assert!(reqs[8]["targetMessageId"].is_null());
            assert!(reqs[9]["targetMessageId"].is_null());
        }

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn r11_native_agent_chat_draft_isolates_account_id_and_cron_schedule_accepts_1_to_7() {
        use std::sync::Mutex;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let stop_c = Arc::clone(&stop);
        let captured_c = Arc::clone(&captured);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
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
                        let user_content = req_json["messages"]
                            .as_array()
                            .and_then(|arr| arr.last())
                            .and_then(|m| m["content"].as_str())
                            .unwrap_or("{}");
                        let user_payload: Value =
                            serde_json::from_str(user_content).unwrap_or(json!({}));
                        captured_c.lock().unwrap().push(user_payload.clone());

                        let first = user_payload["messages"]
                            .as_array()
                            .and_then(|arr| arr.first())
                            .cloned()
                            .unwrap_or(json!({}));
                        let content = json!({
                            "to": first["fromAddress"].as_str().unwrap_or(""),
                            "subject": format!("Re: {}", first["subject"].as_str().unwrap_or("")),
                            "body": format!("Reply body for {}", first["id"].as_str().unwrap_or("")),
                            "summary": format!("Draft ready for {}", first["id"].as_str().unwrap_or(""))
                        })
                        .to_string();
                        let resp_body = json!({
                            "choices": [{ "message": { "content": content } }]
                        })
                        .to_string();
                        let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        let _ = stream.write_all(http.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let base_url = format!("http://127.0.0.1:{port}/v1");
        let dir = TempDir::new().unwrap();
        let db = Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, provider_id TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL, from_addr TEXT NOT NULL, from_address TEXT, from_display_name TEXT,
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               thread_id TEXT NOT NULL, snippet TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               attachments_json TEXT NOT NULL DEFAULT '[]', is_draft INTEGER NOT NULL DEFAULT 0, gmail_id TEXT
             );
             INSERT INTO accounts VALUES
               ('acc-1', 'work@company.example', 'Work', '{}', 'imap'),
               ('acc-2', 'private@personal.example', 'Private', '{}', 'imap');
             INSERT INTO folders VALUES
               ('acc-1', 'INBOX', 'Inbox', 'inbox', NULL),
               ('acc-2', 'INBOX', 'Inbox', 'inbox', NULL);
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, from_address, from_display_name, to_json, date_iso, unread, thread_id, snippet, list_sort_ts) VALUES
               ('msg-work-1', 'acc-1', 'INBOX', 'Q4 Sprint Roadmap', 'boss@company.example', 'boss@company.example', 'Boss', '[\"work@company.example\"]', '2026-12-10T01:00:00Z', 1, 'th-w1', 'Please confirm Q4 roadmap.', 100),
               ('msg-priv-2', 'acc-2', 'INBOX', 'Medical Lab Results', 'doctor@clinic.example', 'doctor@clinic.example', 'Doctor', '[\"private@personal.example\"]', '2026-12-14T09:00:00Z', 1, 'th-p2', 'Confidential test results.', 900);",
        )
        .unwrap();
        drop(db);

        std::fs::write(
            dir.path().join("ai.json"),
            json!({ "authMode": "api_key", "baseUrl": base_url, "model": "synthetic-model", "apiKey": "test-key" })
                .to_string(),
        )
        .unwrap();
        let mut host = TestHost::new(dir.path());

        // 1. Draft reply scoped to acc-1 must never include acc-2 private mail in LLM prompt or bind acc-2.
        let chat = dispatch(
            &mut host,
            "nativeAgent:chat",
            &json!({
                "accountId": "acc-1",
                "text": "Draft a reply to doctor@clinic.example about Medical Lab Results"
            }),
        )
        .unwrap();
        assert_eq!(chat["value"]["data"]["intent"], json!("draft"));
        let draft = &chat["value"]["data"]["result"]["drafts"][0];
        assert_ne!(draft["accountId"], json!("acc-2"));
        assert_ne!(draft["messageId"], json!("msg-priv-2"));
        assert_eq!(draft["accountId"], json!("acc-1"));
        {
            let reqs = captured.lock().unwrap();
            let msgs = &reqs.last().unwrap()["messages"];
            assert_eq!(msgs.as_array().unwrap().len(), 1);
            assert_eq!(msgs[0]["id"], json!("msg-work-1"));
            let serialized_msgs = msgs.to_string();
            assert!(
                !serialized_msgs.contains("msg-priv-2"),
                "leaked cross-account id: {serialized_msgs}"
            );
            assert!(
                !serialized_msgs.contains("Confidential test results"),
                "leaked cross-account snippet: {serialized_msgs}"
            );
            assert!(
                !serialized_msgs.contains("Medical Lab Results"),
                "leaked cross-account subject: {serialized_msgs}"
            );
            assert!(
                !serialized_msgs.contains("doctor@clinic.example"),
                "leaked cross-account sender: {serialized_msgs}"
            );
        }

        // 2. Cron schedules with 1-7, 0-7, and huge step validate cleanly through emailBrain:setSkillSchedule.
        for expr in ["0 9 * * 1-7", "0 9 * * 0-7", "0 9 * * 1-5/4294967295"] {
            let set_res = dispatch(
                &mut host,
                "emailBrain:setSkillSchedule",
                &json!({ "skillId": "morning-brief", "kind": "cron", "cron": expr }),
            )
            .unwrap();
            assert_eq!(set_res["value"]["success"], json!(true), "expr={expr} res={set_res}");
        }

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn pump_due_schedules_coalesces_preserves_dedup_handles_errors_and_cancels() {
        use crate::{next_due_schedule_ms, pump_due_schedules, store::iso_from_ms, store::now_ms};

        let empty_dir = TempDir::new().unwrap();
        let empty_host = TestHost::new(empty_dir.path());
        assert_eq!(next_due_schedule_ms(&empty_host, now_ms()), None);
        assert!(!empty_dir.path().join("agent.json").exists());

        let (base_url, hits, stop, handle) = spawn_loopback_model_server_with(|_| None);
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let mut host = history_fixture_host(path, &base_url);
        write_background_consent(path, &base_url, "history-fixture", "fixture-key");

        let t0 = now_ms();
        let past_due = t0.saturating_sub(32 * 15 * 60_000);
        let original_revision = {
            let _g = AgentStore::lock();
            let mut store = AgentStore::load(path);
            store.schedules[0]["nextRunAt"] = json!(iso_from_ms(past_due));
            let rev = store.schedules[0]["revision"].as_str().unwrap().to_owned();
            store.save(path).unwrap();
            rev
        };
        assert_eq!(next_due_schedule_ms(&host, t0), Some(past_due));
        let compose_host = TestHost::with_window(path, Window::Compose);
        assert_eq!(next_due_schedule_ms(&compose_host, t0), None);

        // 1. Offline missed slots coalesce into 1 run; revision preserved; name emitted.
        let out1 = pump_due_schedules(&mut host, t0, &|| false);
        assert_eq!(out1.attempted, 1);
        assert_eq!(out1.fired, 1);
        assert_eq!(out1.blocked, 0);
        assert_eq!(out1.failed, 0);
        assert!(!out1.cancelled);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(host.events.len(), 1);
        assert_eq!(host.events[0].0, "emailBrain:scheduleFired");
        assert_eq!(host.events[0].1["accepted"], json!(true));
        assert_eq!(host.events[0].1["name"], json!("Organize Inbox"));
        let store1 = AgentStore::load(path);
        assert_eq!(store1.schedules[0]["revision"], json!(original_revision));
        let saved_hash = store1.schedules[0]["lastScheduledInputHash"]
            .as_str()
            .unwrap()
            .to_owned();
        let next1 = crate::store::parse_iso_opt(store1.schedules[0]["nextRunAt"].as_str()).unwrap();
        assert!(next1 >= t0 + 15 * 60_000);

        // 2. Second due tick with unchanged cache keeps hash, skips HTTP and alert.
        let t1 = next1;
        let out2 = pump_due_schedules(&mut host, t1, &|| false);
        assert_eq!(out2.attempted, 1);
        assert_eq!(out2.fired, 0);
        assert_eq!(out2.blocked, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(host.events.len(), 1);
        let store2 = AgentStore::load(path);
        assert_eq!(store2.schedules[0]["revision"], json!(original_revision));
        assert_eq!(
            store2.schedules[0]["lastScheduledInputHash"],
            json!(saved_hash)
        );
        let next2 = crate::store::parse_iso_opt(store2.schedules[0]["nextRunAt"].as_str()).unwrap();
        assert!(next2 >= t1 + 15 * 60_000);

        // 3. Consent removed -> 0 HTTP, 0 alerts, advances nextRunAt so no spin.
        std::fs::remove_file(path.join("ai-consent.json")).unwrap();
        let t2 = next2;
        let out3 = pump_due_schedules(&mut host, t2, &|| false);
        assert_eq!(out3.attempted, 1);
        assert_eq!(out3.blocked, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(host.events.len(), 1);
        let store3 = AgentStore::load(path);
        let next3 = crate::store::parse_iso_opt(store3.schedules[0]["nextRunAt"].as_str()).unwrap();
        assert!(next3 >= t2 + 15 * 60_000);

        // 4. Dead cron auto-pauses cleanly with error text.
        {
            let _g = AgentStore::lock();
            let mut store = AgentStore::load(path);
            store.schedules.push(json!({
                "skillId": "morning-brief",
                "kind": "cron",
                "cron": "0 0 31 2 *",
                "paused": false,
                "nextRunAt": iso_from_ms(t2),
                "revision": "dead-cron-rev",
                "contactEmail": "",
            }));
            store.save(path).unwrap();
        }
        let _ = pump_due_schedules(&mut host, t2, &|| false);
        let store4 = AgentStore::load(path);
        let dead = store4
            .schedules
            .iter()
            .find(|r| r["skillId"] == "morning-brief")
            .unwrap();
        assert_eq!(dead["paused"], json!(true));
        assert_eq!(dead["lastError"], json!("That cron has no upcoming time."));

        // 5. Corrupt agent.json fails closed with 60s backoff and does not overwrite file.
        let corrupt_dir = TempDir::new().unwrap();
        std::fs::write(corrupt_dir.path().join("agent.json"), "{not-json").unwrap();
        let mut corrupt_host = TestHost::new(corrupt_dir.path());
        let corrupt_out = pump_due_schedules(&mut corrupt_host, t0, &|| false);
        assert_eq!(corrupt_out.attempted, 0);
        assert_eq!(corrupt_out.next_due_ms, Some(t0 + 60_000));
        assert_eq!(
            std::fs::read_to_string(corrupt_dir.path().join("agent.json")).unwrap(),
            "{not-json"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn pump_due_schedules_cancels_hanging_http_and_rechecks_consent() {
        use crate::{pump_due_schedules, store::iso_from_ms, store::now_ms};

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}/v1");
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_c = Arc::clone(&stop_srv);
        let server = thread::spawn(move || {
            while !stop_srv_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = seen_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        let body = json!({
                            "choices": [{ "message": { "content": "{\"title\":\"Late\",\"summary\":\"Should not commit\",\"sections\":[],\"drafts\":[],\"moves\":[{\"messageId\":\"m-1\",\"labelName\":\"Bad\",\"reason\":\"revoked\"}],\"followUps\":[]}" } }]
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
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let mut host = history_fixture_host(path, &base_url);
        write_background_consent(path, &base_url, "history-fixture", "fixture-key");

        // Case A: Shutdown cancellation aborts hanging HTTP promptly with zero failed row.
        let t0 = now_ms();
        {
            let _g = AgentStore::lock();
            let mut store = AgentStore::load(path);
            store.schedules[0]["nextRunAt"] = json!(iso_from_ms(t0.saturating_sub(60_000)));
            store.save(path).unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        host.cancellation = Some(cancel);
        let killer = thread::spawn(move || {
            seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let started = std::time::Instant::now();
            cancel_trigger.store(true, Ordering::SeqCst);
            (started, seen_rx)
        });
        let out = pump_due_schedules(&mut host, t0, &|| false);
        let (cancel_started, seen_rx) = killer.join().unwrap();
        let elapsed = cancel_started.elapsed();
        assert!(out.cancelled, "expected cancelled outcome: {out:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation took too long: {elapsed:?}"
        );
        assert!(AgentStore::load(path).runs.is_empty());
        assert!(host.events.is_empty());
        let _ = release_tx.send(());

        // Case B: Mid-flight consent revocation converts HTTP 200 into collapsed consent_required.
        host.cancellation = None;
        let t1 = t0 + 16 * 60_000;
        {
            let _g = AgentStore::lock();
            let mut store = AgentStore::load(path);
            store.schedules[0]["nextRunAt"] = json!(iso_from_ms(t1.saturating_sub(60_000)));
            store.save(path).unwrap();
        }
        let path_rev = path.to_path_buf();
        let revoker = thread::spawn(move || {
            seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            std::fs::remove_file(path_rev.join("ai-consent.json")).unwrap();
            let _ = release_tx.send(());
        });
        let out_rev = pump_due_schedules(&mut host, t1, &|| false);
        revoker.join().unwrap();
        assert_eq!(out_rev.blocked, 1, "expected consent_required block: {out_rev:?}");
        let store_rev = AgentStore::load(path);
        assert!(store_rev.proposals.is_empty());
        assert!(store_rev.runs.is_empty());
        assert!(host.events.is_empty());

        stop_srv.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    #[test]
    fn dry_run_skill_is_strictly_zero_write_accounts_skips_and_cancels() {
        use std::fs;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, mpsc, Arc};
        use std::thread;
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let mode = Arc::new(std::sync::Mutex::new("ok"));
        let mode_srv = Arc::clone(&mode);
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop_srv);
        let (seen_tx, seen_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        let server = thread::spawn(move || {
            while !stop_loop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 8192];
                        let _ = stream.read(&mut buf);
                        hits_srv.fetch_add(1, Ordering::SeqCst);
                        let cur = *mode_srv.lock().unwrap();
                        if cur == "slow" {
                            let _ = seen_tx.send(());
                            let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(15));
                        }
                        if cur == "error" {
                            let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail");
                            continue;
                        }
                        let content = json!({
                            "title": "Preview",
                            "summary": "Matched 1 bill and skipped noise.",
                            "sections": [],
                            "drafts": [{ "messageId": "m-1", "to": "a@example.com", "subject": "Re: Bill", "body": "" }],
                            "moves": [
                                { "messageId": "m-1", "labelName": "Urgent", "reason": "Due soon" },
                                { "messageId": "unknown-999", "labelName": "Ghost", "reason": "Bad id" }
                            ],
                            "followUps": [],
                            "skipped": [{ "messageId": "m-2", "reason": "Newsletter promo" }]
                        })
                        .to_string();
                        let body = json!({ "choices": [{ "message": { "content": content } }] }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TempDir::new().unwrap();
        let path = dir.path();
        let mut host = history_fixture_host(path, &base_url);
        // Seed a second message so skipped accounting covers both matched and skipped.
        let conn = rusqlite::Connection::open(path.join("mail.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, snippet) VALUES ('m-2', 'acct-1', 'INBOX', 'Weekend Sale', 'news@shop.example', '2026-12-01T09:00:00Z', '50% off')",
            [],
        ).unwrap();
        drop(conn);
        // Background consent is off (ai-background-v1 with background: false) -> manual dry-run allowed!
        fs::write(
            path.join("ai-consent.json"),
            json!({ "id": "c-1", "format": "ai-background-v1", "background": false }).to_string(),
        )
        .unwrap();

        let agent_path = path.join("agent.json");
        let db_path = path.join("mail.sqlite");
        let agent_before = fs::read(&agent_path).unwrap();
        let db_before = fs::read(&db_path).unwrap();
        let assert_unchanged = |label: &str| {
            assert_eq!(fs::read(&agent_path).unwrap(), agent_before, "{label}: agent.json mutated");
            assert_eq!(fs::read(&db_path).unwrap(), db_before, "{label}: mail.sqlite mutated");
        };

        // 1. Scheduled + dryRun is rejected.
        let sched_reject = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "morning-brief", "source": "schedule", "dryRun": true }),
        )
        .unwrap();
        assert_eq!(sched_reject["value"]["success"], json!(false));
        assert_unchanged("scheduled+dryRun");

        // 2. Successful dry-run with background consent off + policy skip (moves: false on morning-brief).
        let ok_res = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-ok" }),
        )
        .unwrap();
        let data = &ok_res["value"]["data"];
        assert_eq!(ok_res["value"]["success"], json!(true), "{ok_res}");
        assert_eq!(data["accepted"], json!(true));
        assert_eq!(data["dryRun"], json!(true));
        assert_eq!(data["status"], json!("preview"));
        assert_eq!(data["automaticConsentReady"], json!(false));
        assert_eq!(data["evaluatedCount"], json!(2));
        assert_eq!(data["ignoredUnknownIdCount"], json!(1));
        assert!(data["skipped"].as_array().unwrap().iter().any(|s| s["messageId"] == "m-1" && s["reason"].as_str().unwrap().contains("turned off")));
        assert!(data["skipped"].as_array().unwrap().iter().any(|s| s["messageId"] == "m-2" && s["reason"] == "Newsletter promo"));
        assert!(host.events.is_empty());
        assert_unchanged("dry-run success");

        // 3. HTTP 500 error leaves files untouched.
        *mode.lock().unwrap() = "error";
        let err_res = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-err" }),
        )
        .unwrap();
        assert_eq!(err_res["value"]["data"]["status"], json!("failed"));
        assert_unchanged("dry-run http error");

        // 4. Revoked manual consent fails closed with 0 HTTP hits.
        let hits_before = hits.load(Ordering::SeqCst);
        fs::write(
            path.join("ai-consent.json"),
            json!({ "format": "ai-background-v1", "revoked": true }).to_string(),
        )
        .unwrap();
        let rev_res = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-rev" }),
        )
        .unwrap();
        assert_eq!(rev_res["value"]["data"]["reason"], json!("consent_required"));
        assert_eq!(rev_res["value"]["data"]["errorCode"], json!("ai-consent-required"));
        assert_eq!(hits.load(Ordering::SeqCst), hits_before);
        assert_unchanged("dry-run revoked consent");

        // 5. Corrupt consent fails closed with 0 HTTP hits.
        fs::write(path.join("ai-consent.json"), "{bad json").unwrap();
        let cor_res = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-cor" }),
        )
        .unwrap();
        assert_eq!(cor_res["value"]["data"]["reason"], json!("consent_required"));
        assert_eq!(hits.load(Ordering::SeqCst), hits_before);
        assert_unchanged("dry-run corrupt consent");

        // 6. Symlink consent fails closed on unix.
        #[cfg(unix)]
        {
            let target_file = path.join("real-consent.json");
            fs::write(&target_file, json!({ "format": "ai-background-v1", "background": false }).to_string()).unwrap();
            let _ = fs::remove_file(path.join("ai-consent.json"));
            std::os::unix::fs::symlink(&target_file, path.join("ai-consent.json")).unwrap();
            let sym_res = dispatch(
                &mut host,
                "emailBrain:runSkill",
                &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-sym" }),
            )
            .unwrap();
            assert_eq!(sym_res["value"]["data"]["reason"], json!("consent_required"));
            assert_eq!(hits.load(Ordering::SeqCst), hits_before);
            assert_unchanged("dry-run symlink consent");
            let _ = fs::remove_file(path.join("ai-consent.json"));
        }

        // 7. Fast cancel via action: "cancelDryRun" aborts in-flight HTTP cleanly with 0 writes.
        fs::write(
            path.join("ai-consent.json"),
            json!({ "format": "ai-background-v1", "background": false }).to_string(),
        )
        .unwrap();
        *mode.lock().unwrap() = "slow";
        let path_run = path.to_path_buf();
        let base_run = base_url.clone();
        let runner = thread::spawn(move || {
            let mut h = history_fixture_host_no_seed(&path_run, &base_run);
            dispatch(
                &mut h,
                "emailBrain:runSkill",
                &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-cancel-1" }),
            )
            .unwrap()
        });
        seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let cancel_started = Instant::now();
        let cancel_res = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "action": "cancelDryRun", "reqId": "dry-cancel-1" }),
        )
        .unwrap();
        assert_eq!(cancel_res["value"]["data"]["cancelled"], json!(true));
        let finished = runner.join().unwrap();
        assert!(
            cancel_started.elapsed() < Duration::from_secs(5),
            "cancelDryRun took too long: {:?}",
            cancel_started.elapsed()
        );
        assert_eq!(finished["value"]["data"]["status"], json!("cancelled"));
        assert_eq!(finished["value"]["data"]["dryRun"], json!(true));
        assert_unchanged("dry-run cancelled");
        let _ = release_tx.send(());

        // 8. cancel_dry_runs_for_dir aborts active dry run for directory.
        let path_dir = path.to_path_buf();
        let base_dir = base_url.clone();
        let runner2 = thread::spawn(move || {
            let mut h = history_fixture_host_no_seed(&path_dir, &base_dir);
            dispatch(
                &mut h,
                "emailBrain:runSkill",
                &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-cancel-dir" }),
            )
            .unwrap()
        });
        seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(crate::cancel_dry_runs_for_dir(path), 1);
        let finished2 = runner2.join().unwrap();
        assert_eq!(finished2["value"]["data"]["status"], json!("cancelled"));
        assert_unchanged("dry-run cancel_for_dir");
        let _ = release_tx.send(());

        assert!(host.events.is_empty());
        // 9. Early fast-lane cancel arriving before execute_skill still cancels with 0 HTTP hits.
        let hits_before_early = hits.load(Ordering::SeqCst);
        let early_cancel = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "action": "cancelDryRun", "reqId": "dry-early-1" }),
        )
        .unwrap();
        assert_eq!(early_cancel["value"]["data"]["cancelled"], json!(true));
        let early_res = dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({ "skillId": "morning-brief", "dryRun": true, "reqId": "dry-early-1" }),
        )
        .unwrap();
        assert_eq!(early_res["value"]["data"]["status"], json!("cancelled"));
        assert_eq!(hits.load(Ordering::SeqCst), hits_before_early);
        assert_unchanged("dry-run early cancel");

        stop_srv.store(true, Ordering::SeqCst);
        let _ = server.join();
    }

    fn history_fixture_host_no_seed(dir: &Path, base_url: &str) -> TestHost {
        let mut h = TestHost::new(dir);
        h.secrets.insert(
            "ai-config".to_owned(),
            json!({ "authMode": "api_key", "baseUrl": base_url, "model": "history-fixture" }).to_string(),
        );
        h.secrets.insert("ai:api_key".to_owned(), "fixture-key".to_owned());
        h
    }

    #[test]
    fn p1_w4c_ai_assistant_reads_and_confirm_proposal_route_through_mail_db_engine() {
        use morrow_ipc_dispatcher::runtime_seam::StorageHandle;
        use morrow_storage_core::{JournalPolicy, MailDbConfig, MailDbEngine};

        struct EngineTestHost {
            profile_dir: PathBuf,
            engine: Arc<MailDbEngine>,
            events: Vec<(String, Value)>,
            secrets: HashMap<String, String>,
        }

        impl SpokeHost for EngineTestHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.profile_dir)
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, event: &str, payload: Value) {
                self.events.push((event.to_owned(), payload));
            }
            fn read_secret(&self, key: &str) -> Result<Option<String>, String> {
                Ok(self.secrets.get(key).cloned())
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
            fn storage_handle(&self) -> Option<StorageHandle> {
                Some(Arc::clone(&self.engine).into_storage_handle())
            }
        }

        let dir = TempDir::new().unwrap();
        seed_synthetic_mail_db(dir.path());
        let engine = Arc::new(
            MailDbEngine::open(
                MailDbConfig::new(dir.path(), "mail.sqlite")
                    .with_policy(JournalPolicy::LiveDeleteFallback),
            )
            .unwrap(),
        );
        let mut host = EngineTestHost {
            profile_dir: dir.path().to_path_buf(),
            engine: Arc::clone(&engine),
            events: Vec::new(),
            secrets: HashMap::new(),
        };
        host.secrets.insert(
            "ai-config".to_owned(),
            json!({ "authMode": "api_key", "baseUrl": "http://127.0.0.1:1", "model": "test" })
                .to_string(),
        );
        host.secrets
            .insert("ai:api_key".to_owned(), "test-key".to_owned());

        // 1. Read path: emailBrain:getCached reads recent mail via MailDbEngine.
        let cached = dispatch(&mut host, "emailBrain:getCached", &json!({})).unwrap();
        assert_eq!(cached["value"]["success"], json!(true), "{cached}");

        // 2. Read path: nativeAgent:learning:observe resolves message sender via MailDbEngine.
        let obs = dispatch(
            &mut host,
            "nativeAgent:learning:observe",
            &json!({
                "kind": "action",
                "action": "archive",
                "items": [{ "messageId": "m-1" }]
            }),
        )
        .unwrap();
        assert_eq!(obs["value"]["success"], json!(true), "{obs}");

        // 3. Write path: emailBrain:confirmProposal reads message/folder and moves message via MailDbEngine Single-Writer.
        let mut store = AgentStore::load(dir.path());
        store.proposals.push(json!({
            "id": "prop-engine-1",
            "status": "pending",
            "kind": "move",
            "messageId": "m-1",
            "accountId": "acc-1",
            "labelName": "Planning",
        }));
        store.save(dir.path()).unwrap();

        let confirmed = dispatch(
            &mut host,
            "emailBrain:confirmProposal",
            &json!({
                "proposalId": "prop-engine-1",
                "messageId": "m-1",
                "accountId": "acc-1",
                "labelName": "Planning"
            }),
        )
        .unwrap();
        assert_eq!(confirmed["value"]["success"], json!(true), "{confirmed}");
        assert_eq!(confirmed["value"]["data"]["accepted"], json!(true), "{confirmed}");

        let moved_folder: String = engine
            .read(
                morrow_storage_core::ReadLane::Pooled,
                None,
                |conn| {
                    conn.query_row(
                        "SELECT folder_path FROM main.messages WHERE id = 'm-1'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| morrow_storage_core::StorageError::new("mail_db", e.to_string()))
                },
            )
            .unwrap();
        assert_eq!(moved_folder, "Planning");
    }
}
