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
            let snap = brain_handlers::snapshot(&ai_dir, &cfg, Some(&profile_dir));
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
        "emailBrain:addCategoryViaPrompt" => brain_handlers::add_category_via_prompt(&cfg, params),
        "emailBrain:fixCategory" => brain_handlers::fix_category(&cfg, params),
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
            brain_handlers::confirm_proposal(&ai_dir, &profile_dir, params)
        }
        "emailBrain:dismissProposal" => brain_handlers::dismiss_proposal(&ai_dir, params),
        "emailBrain:getAiDraftEditLog"
        | "emailBrain:recordAiDraftEdit"
        | "emailBrain:setLearningToastSilenced"
        | "emailBrain:previewRuleMatches"
        | "emailBrain:setSkillAutoExecute" => brain_handlers::on_demand_refusal(),

        "nativeAgent:home" | "nativeAgent:home:todosCached" | "nativeAgent:getTriage" => {
            brain_handlers::ok(agent_handlers::home_payload(
                &ai_dir,
                &profile_dir,
                &cfg,
                None,
            ))
        }
        "nativeAgent:home:skills" => agent_handlers::home_skills(&ai_dir),
        "nativeAgent:home:librarySkills" => agent_handlers::home_library_skills(&ai_dir),
        "nativeAgent:home:refreshTaxonomy" => {
            agent_handlers::refresh_taxonomy(&ai_dir, &profile_dir, &cfg)
        }
        "nativeAgent:home:todoUpdate" => {
            agent_handlers::todo_update(host, &ai_dir, &profile_dir, &cfg, params)
        }
        "nativeAgent:home:replyTarget" => {
            agent_handlers::reply_target(&ai_dir, &profile_dir, params)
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
            match learning::observe(&ai_dir, Some(&profile_dir), params) {
                Some(view) => brain_handlers::ok(view),
                None => brain_handlers::fail("ai-error", "Learned patterns could not be read."),
            }
        }
        "nativeAgent:learning:moveCategory" => {
            agent_handlers::move_category(host, &ai_dir, &profile_dir, &cfg, params)
        }
        "nativeAgent:triage" => agent_handlers::triage(host, &ai_dir, &profile_dir, &cfg, params),
        "nativeAgent:history" => agent_handlers::history(&ai_dir),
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

                        let content = if req_text.contains("personaMode") {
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
        let confirmed = dispatch(
            &mut host,
            "emailBrain:confirmProposal",
            &json!({ "proposalId": prop_id }),
        )
        .unwrap();
        assert_eq!(confirmed["value"]["data"]["accepted"], json!(false));
        let dismissed = dispatch(
            &mut host,
            "emailBrain:dismissProposal",
            &json!({ "proposalId": prop_id }),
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
}
