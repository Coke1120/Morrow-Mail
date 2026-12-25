use crate::{
    brain_handlers::{execute_skill, fail, ok},
    consent_client::{
        chat_completions, extract_json, load_ai_config, verify_automatic_consent,
        verify_manual_skill_consent, AiConfig, CONSENT_REQUIRED_CODE,
    },
    learning, mailbox,
    store::{
        address_in, append_chat_turn, clip_str, list_home_skills, list_library_skills,
        mark_read_completes_agent_todos, now_iso, now_ms, parse_iso_opt, read_memory, read_turns,
        strip_controls, write_memory, AgentStore, BrainCategory, BrainStore, SCHEDULE_NOTE,
        STALE_MS,
    },
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde_json::{json, Map, Value};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};
use uuid::Uuid;

fn blank_sections(categories: &[BrainCategory]) -> Vec<Value> {
    categories
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "name": c.name,
                "description": c.description,
                "collapseView": c.collapse_view,
                "items": [],
            })
        })
        .collect()
}

fn triage_items_from_snapshot(snapshot: &Value) -> Vec<Value> {
    if let Some(items) = snapshot.get("items").and_then(Value::as_array) {
        return items.clone();
    }
    let mut out = Vec::new();
    if let Some(sections) = snapshot.get("sections").and_then(Value::as_array) {
        for sec in sections {
            let sec_id = sec["id"].as_str().unwrap_or("");
            if let Some(items) = sec.get("items").and_then(Value::as_array) {
                for item in items {
                    if item["messageId"].as_str().is_some_and(|s| !s.is_empty()) {
                        let mut cloned = item.clone();
                        if cloned["categoryId"].as_str().unwrap_or("").is_empty() {
                            cloned["categoryId"] = json!(sec_id);
                        }
                        out.push(cloned);
                    }
                }
            }
        }
    }
    out
}

fn project_sections(
    host: Option<&dyn SpokeHost>,
    categories: &[BrainCategory],
    items: &[Value],
    todos: &Map<String, Value>,
    profile_dir: Option<&Path>,
) -> Vec<Value> {
    let mut sections = blank_sections(categories);
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for (idx, sec) in sections.iter().enumerate() {
        if let Some(id) = sec["id"].as_str() {
            by_id.insert(id.to_owned(), idx);
        }
    }
    let other_idx = sections
        .iter()
        .position(|s| {
            s["id"].as_str() == Some("other")
                || s["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case("other"))
        })
        .or_else(|| sections.len().checked_sub(1));

    let cached_messages = if let Some(dir) = profile_dir {
        let lookup_ids: Vec<&str> = items
            .iter()
            .filter_map(|item| {
                let mid = item["messageId"].as_str().unwrap_or("");
                if mid.is_empty() {
                    return None;
                }
                if let Some(mark) = todos.get(mid) {
                    if matches!(mark["status"].as_str(), Some("done" | "dismissed")) {
                        return None;
                    }
                }
                Some(mid)
            })
            .collect();
        mailbox::messages_by_ids_with_host(host, dir, &lookup_ids)
    } else {
        HashMap::new()
    };

    for item in items {
        let mid = item["messageId"].as_str().unwrap_or("");
        if mid.is_empty() {
            continue;
        }
        if let Some(mark) = todos.get(mid) {
            if matches!(mark["status"].as_str(), Some("done" | "dismissed")) {
                continue;
            }
        }
        let target_idx = item["categoryId"]
            .as_str()
            .and_then(|cid| by_id.get(cid).copied())
            .or(other_idx);
        let Some(idx) = target_idx else {
            continue;
        };
        let mut projected = item.clone();
        let thread_direct = strip_controls(item["threadId"].as_str().unwrap_or(""), false);
        let thread_clipped = clip_str(&thread_direct, 120);
        let mut folder_id = String::new();
        let mut cached_thread = String::new();
        if let Some(cached) = cached_messages.get(mid) {
            let item_account = item["accountId"].as_str().unwrap_or("");
            if item_account == cached.account_id {
                folder_id = cached.folder_path.clone();
            }
            if item_account.is_empty() || item_account == cached.account_id {
                cached_thread = clip_str(&cached.thread_id, 120);
            }
        }
        projected["threadId"] = json!(if thread_clipped.is_empty() {
            cached_thread
        } else {
            thread_clipped
        });
        projected["folderId"] = json!(folder_id);
        if let Some(arr) = sections[idx]["items"].as_array_mut() {
            arr.push(projected);
        }
    }
    sections
}

fn triage_is_stale(snapshot: Option<&Value>) -> bool {
    let Some(snap) = snapshot else {
        return true;
    };
    if snap["stale"].as_bool() == Some(true) {
        return true;
    }
    let Some(at) = parse_iso_opt(snap["updatedAt"].as_str()) else {
        return true;
    };
    now_ms().saturating_sub(at) > STALE_MS
}

fn gate(
    host: &dyn SpokeHost,
    cfg: &AiConfig,
    profile_dir: &Path,
) -> Option<(&'static str, &'static str)> {
    if !cfg.is_configured(host) {
        return Some((
            "needs_key",
            "Choose ChatGPT or add an API key in Settings -> AI.",
        ));
    }
    if !mailbox::has_accounts_with_host(Some(host), profile_dir) {
        return Some((
            "needs_mailbox",
            "Connect a mailbox. Sample mail is not used.",
        ));
    }
    None
}

pub fn home_payload(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    extra: Option<Map<String, Value>>,
) -> Value {
    crate::brain_handlers::reconcile_filing_store(Some(host), ai_dir, profile_dir);
    project_home_payload(host, ai_dir, profile_dir, cfg, extra)
}

fn project_home_payload(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    extra: Option<Map<String, Value>>,
) -> Value {
    let brain = BrainStore::load(ai_dir);
    let store = AgentStore::load(ai_dir);
    let blocked = gate(host, cfg, profile_dir);
    let snapshot = if blocked.is_none() {
        store.triage.as_ref()
    } else {
        None
    };
    let sections = match snapshot {
        Some(snap) => project_sections(
            Some(host),
            &brain.categories,
            &triage_items_from_snapshot(snap),
            &store.todos,
            Some(profile_dir),
        ),
        None => blank_sections(&brain.categories),
    };
    let reason = if let Some((r, _)) = blocked {
        r
    } else {
        snapshot
            .and_then(|s| s["reason"].as_str())
            .unwrap_or("idle")
    };
    let error = blocked.map_or("", |(_, e)| e);
    let updated_at = snapshot
        .and_then(|s| s["updatedAt"].as_str())
        .map(ToOwned::to_owned);
    let stale = blocked.is_none() && triage_is_stale(snapshot);
    let (runs, proposals) = project_runs_with_proposals(&store);

    let mut payload = json!({
        "accepted": blocked.is_none(),
        "reason": reason,
        "error": error,
        "updatedAt": updated_at,
        "stale": stale,
        "runMode": "on_demand",
        "schedule": "disabled",
        "scheduleNote": SCHEDULE_NOTE,
        "sections": sections,
        "proposals": proposals,
        "runs": runs,
        "learning": learning::view_or_empty(ai_dir),
    });
    if let (Some(map), Some(ext)) = (payload.as_object_mut(), extra) {
        for (k, v) in ext {
            map.insert(k, v);
        }
    }
    payload
}

pub fn home_skills(ai_dir: &Path) -> Value {
    let store = AgentStore::load(ai_dir);
    ok(Value::Array(list_home_skills(ai_dir, &store)))
}

pub fn home_library_skills(ai_dir: &Path) -> Value {
    let store = AgentStore::load(ai_dir);
    ok(Value::Array(list_library_skills(ai_dir, &store)))
}

pub fn refresh_taxonomy(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
) -> Value {
    let guard = AgentStore::lock();
    let mut store = AgentStore::load(ai_dir);
    if let Some(triage) = store.triage.as_mut().and_then(Value::as_object_mut) {
        triage.insert("stale".into(), json!(true));
        if let Err(e) = store.save(ai_dir) {
            return fail("ai-error", &e);
        }
    }
    drop(guard);
    ok(home_payload(host, ai_dir, profile_dir, cfg, None))
}

pub fn todo_update(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    let message_id = clip_str(params["messageId"].as_str().unwrap_or(""), 120);
    let account_id = clip_str(params["accountId"].as_str().unwrap_or(""), 120);
    let explicit_status = params["status"].as_str().unwrap_or("");
    let from_mark_read = params["source"].as_str() == Some("markRead")
        || params["completeOnRead"].as_bool() == Some(true);

    let effective_status = if matches!(explicit_status, "open" | "done" | "dismissed") {
        explicit_status
    } else if from_mark_read && explicit_status.is_empty() {
        if mark_read_completes_agent_todos(profile_dir) {
            "done"
        } else {
            return ok(home_payload(host, ai_dir, profile_dir, cfg, None));
        }
    } else {
        return fail("ai-error", "That todo needs a message and a status.");
    };

    if message_id.is_empty() {
        return fail("ai-error", "That todo needs a message and a status.");
    }

    let guard = AgentStore::lock();
    let mut store = AgentStore::load(ai_dir);
    if !account_id.is_empty() {
        if let Some(snap) = store.triage.as_ref() {
            if let Some(existing) = triage_items_from_snapshot(snap)
                .into_iter()
                .find(|row| row["messageId"].as_str() == Some(&message_id))
            {
                let item_acc = clip_str(existing["accountId"].as_str().unwrap_or(""), 120);
                if !item_acc.is_empty() && item_acc != account_id {
                    drop(guard);
                    return ok(home_payload(host, ai_dir, profile_dir, cfg, None));
                }
            }
        }
    }

    if effective_status == "open" {
        store.todos.remove(&message_id);
    } else {
        store.set_todo(message_id, effective_status, now_iso());
    }
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    drop(guard);
    let payload = home_payload(host, ai_dir, profile_dir, cfg, None);
    host.emit_event("nativeAgent:homeUpdated", payload.clone());
    ok(payload)
}

pub fn reply_target(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    params: &Value,
) -> Value {
    let message_id = clip_str(params["messageId"].as_str().unwrap_or(""), 120);
    let account_id = clip_str(params["accountId"].as_str().unwrap_or(""), 120);
    if message_id.is_empty() {
        return ok(Value::Null);
    }
    let brain = BrainStore::load(ai_dir);
    let store = AgentStore::load(ai_dir);
    let Some(snap) = store.triage.as_ref() else {
        return ok(Value::Null);
    };
    let sections = project_sections(
        Some(host),
        &brain.categories,
        &triage_items_from_snapshot(snap),
        &store.todos,
        Some(profile_dir),
    );
    for sec in sections {
        let is_reply_pile = sec["id"].as_str() == Some("needs-you")
            || sec["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case("needs you"));
        if !is_reply_pile {
            continue;
        }
        if let Some(items) = sec["items"].as_array() {
            for item in items {
                if item["messageId"].as_str() != Some(&message_id) {
                    continue;
                }
                let item_acc = clip_str(item["accountId"].as_str().unwrap_or(""), 120);
                if !account_id.is_empty() && !item_acc.is_empty() && account_id != item_acc {
                    return ok(Value::Null);
                }
                return ok(json!({
                    "messageId": message_id,
                    "accountId": if item_acc.is_empty() { account_id } else { item_acc },
                }));
            }
        }
    }
    ok(Value::Null)
}

pub fn move_category(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    let message_id = clip_str(params["messageId"].as_str().unwrap_or(""), 120);
    let to_raw = params
        .get("toCategoryId")
        .or_else(|| params.get("to"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(to_id) = learning::pile_id(to_raw) else {
        return fail(
            "ai-error",
            "That move needs a message and Needs You, FYI, or Other.",
        );
    };
    if message_id.is_empty() {
        return fail(
            "ai-error",
            "That move needs a message and Needs You, FYI, or Other.",
        );
    }
    let account_id = clip_str(params["accountId"].as_str().unwrap_or(""), 120);
    let guard = AgentStore::lock();
    let mut store = AgentStore::load(ai_dir);
    let Some(triage) = store.triage.as_mut() else {
        return fail("ai-error", "That message is not in the current triage.");
    };

    let mut from_id: Option<&'static str> = None;
    let mut stored_account = String::new();
    let mut stored_from = String::new();
    let mut found = false;

    if let Some(items) = triage.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            if item["messageId"].as_str() == Some(&message_id) {
                found = true;
                if from_id.is_none() {
                    from_id = learning::pile_id(item["categoryId"].as_str().unwrap_or(""));
                }
                stored_account = clip_str(item["accountId"].as_str().unwrap_or(""), 120);
                stored_from = item["from"].as_str().unwrap_or("").to_owned();
                break;
            }
        }
    }
    if let Some(sections) = triage.get_mut("sections").and_then(Value::as_array_mut) {
        for sec in sections {
            let sec_pile = learning::pile_id(sec["id"].as_str().unwrap_or(""))
                .or_else(|| learning::pile_id(sec["name"].as_str().unwrap_or("")));
            if let Some(items) = sec.get_mut("items").and_then(Value::as_array_mut) {
                for item in items {
                    if item["messageId"].as_str() == Some(&message_id) {
                        found = true;
                        if from_id.is_none() {
                            from_id = learning::pile_id(item["categoryId"].as_str().unwrap_or(""))
                                .or(sec_pile);
                        }
                        if stored_account.is_empty() {
                            stored_account =
                                clip_str(item["accountId"].as_str().unwrap_or(""), 120);
                        }
                        if stored_from.is_empty() {
                            stored_from = item["from"].as_str().unwrap_or("").to_owned();
                        }
                    }
                }
            }
        }
    }

    let Some(from_pile) = from_id.filter(|&f| found && f != to_id) else {
        return fail("ai-error", "Move between Needs You, FYI, and Other.");
    };
    if !account_id.is_empty() && !stored_account.is_empty() && account_id != stored_account {
        drop(guard);
        return ok(home_payload(host, ai_dir, profile_dir, cfg, None));
    }

    if let Some(items) = triage.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            if item["messageId"].as_str() == Some(&message_id) {
                item["categoryId"] = json!(to_id);
            }
        }
    }
    if let Some(sections) = triage.get_mut("sections").and_then(Value::as_array_mut) {
        for sec in sections {
            if let Some(items) = sec.get_mut("items").and_then(Value::as_array_mut) {
                for item in items {
                    if item["messageId"].as_str() == Some(&message_id) {
                        item["categoryId"] = json!(to_id);
                    }
                }
            }
        }
    }
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    drop(guard);

    let from_name = clip_str(
        params["fromName"]
            .as_str()
            .unwrap_or(learning::pile_name(from_pile)),
        40,
    );
    let to_name = clip_str(
        params["toName"]
            .as_str()
            .unwrap_or(learning::pile_name(to_id)),
        40,
    );
    let _ = learning::observe_with_host(
        Some(host),
        ai_dir,
        Some(profile_dir),
        &json!({
            "kind": "category",
            "fromCategoryId": from_pile,
            "toCategoryId": to_id,
            "fromName": from_name,
            "toName": to_name,
            "begunAt": params.get("begunAt").cloned().unwrap_or(Value::Null),
            "items": [{
                "messageId": message_id,
                "accountId": stored_account,
                "from": stored_from,
            }],
        }),
    );

    let payload = home_payload(host, ai_dir, profile_dir, cfg, None);
    host.emit_event("nativeAgent:homeUpdated", payload.clone());
    ok(payload)
}

fn sanitize_follow_ups(list: Option<&Value>, message_id: &str) -> Vec<Value> {
    list.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(4)
                .filter_map(|item| {
                    let mid = clip_str(item["messageId"].as_str().unwrap_or(""), 120);
                    if mid != message_id {
                        return None;
                    }
                    let kind = item["kind"].as_str()?;
                    let default_label = match kind {
                        "draft" => "Review reply",
                        "open" => "Open",
                        "flag-attachment" => "Attachment",
                        _ => return None,
                    };
                    let raw_label = clip_str(item["label"].as_str().unwrap_or(""), 80);
                    Some(json!({
                        "messageId": mid,
                        "kind": kind,
                        "label": if raw_label.is_empty() { default_label.to_owned() } else { raw_label },
                        "body": clip_str(item["body"].as_str().unwrap_or(""), 2000),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn execute_triage(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    let automatic =
        params["source"].as_str() == Some("open") || params["automatic"].as_bool() == Some(true);
    let trigger_source = if automatic { "scheduled" } else { "manual" };
    let refusal = match gate(host, cfg, profile_dir) {
        Some((reason, message)) => Some((reason, message.to_owned())),
        None if automatic => verify_automatic_consent(host, ai_dir, cfg)
            .err()
            .map(|err| ("consent_required", err)),
        None => verify_manual_skill_consent(host, ai_dir, cfg)
            .err()
            .map(|err| ("consent_required", err)),
    };
    if let Some((reason, message)) = refusal {
        let guard = AgentStore::lock();
        let mut store = AgentStore::load(ai_dir);
        remember_triage_precheck(&mut store, trigger_source, reason, &message, &now_iso());
        let save_error = store.save(ai_dir).err();
        drop(guard);
        let mut extra = Map::new();
        extra.insert("accepted".into(), json!(false));
        extra.insert("reason".into(), json!(reason));
        extra.insert("status".into(), json!("not_started"));
        if reason == "consent_required" {
            extra.insert("errorCode".into(), json!(CONSENT_REQUIRED_CODE));
        }
        let message = save_error.map_or_else(
            || message.clone(),
            |err| format!("{message} (failed to save triage run: {err})"),
        );
        extra.insert("error".into(), json!(message));
        return project_home_payload(host, ai_dir, profile_dir, cfg, Some(extra));
    }

    let brain = BrainStore::load(ai_dir);
    let categories = &brain.categories;
    let messages = mailbox::inbox_messages_with_host(Some(host), profile_dir, 24);
    let updated_at = now_iso();

    if messages.is_empty() {
        let sections = blank_sections(categories);
        let guard = AgentStore::lock();
        let mut store = AgentStore::load(ai_dir);
        store.triage = Some(json!({
            "reason": "empty",
            "updatedAt": updated_at,
            "stale": false,
            "items": [],
            "sections": sections,
        }));
        remember_triage_precheck(
            &mut store,
            trigger_source,
            "empty_cache",
            "The inbox cache is empty.",
            &updated_at,
        );
        let _ = store.save(ai_dir);
        drop(guard);
        return project_home_payload(host, ai_dir, profile_dir, cfg, None);
    }

    let msg_json: Vec<Value> = messages
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "accountId": m.account_id,
                "threadId": m.thread_id,
                "from": m.from,
                "subject": m.subject,
                "snippet": m.snippet,
                "date": m.date,
                "unread": m.unread,
                "hasAttachments": m.has_attachments,
            })
        })
        .collect();
    let user_payload = serde_json::to_string(&json!({
        "instruction": "Assign each message to one categoryId.",
        "categories": categories,
        "writingRules": brain.writing_brief(),
        "notes": read_memory(ai_dir)["notes"],
        "messages": msg_json,
    }))
    .unwrap_or_default();
    let prompt = vec![
        json!({
            "role": "system",
            "content": "You triage cached inbox mail into categories. Reply JSON only: {\"items\":[{\"messageId\":string,\"categoryId\":string,\"summary\":string,\"followUps\":[]}]}. Never invent messageIds."
        }),
        json!({
            "role": "user",
            "content": user_payload
        }),
    ];

    let model_res = chat_completions(host, cfg, prompt, 0.2).and_then(|t| extract_json(&t));
    let latest_cfg = load_ai_config(host, ai_dir);
    let post_consent = if automatic {
        verify_automatic_consent(host, ai_dir, &latest_cfg)
    } else {
        verify_manual_skill_consent(host, ai_dir, &latest_cfg)
    };
    if let Err(err) = post_consent {
        let guard = AgentStore::lock();
        let mut store = AgentStore::load(ai_dir);
        remember_triage_precheck(&mut store, trigger_source, "consent_required", &err, &now_iso());
        let save_error = store.save(ai_dir).err();
        drop(guard);
        let mut extra = Map::new();
        extra.insert("accepted".into(), json!(false));
        extra.insert("reason".into(), json!("consent_required"));
        extra.insert("status".into(), json!("not_started"));
        extra.insert("errorCode".into(), json!(CONSENT_REQUIRED_CODE));
        let message = save_error.map_or_else(
            || err.clone(),
            |save_err| format!("{err} (failed to save triage run: {save_err})"),
        );
        extra.insert("error".into(), json!(message));
        return project_home_payload(host, ai_dir, profile_dir, &latest_cfg, Some(extra));
    }

    match model_res {
        Ok(parsed) => {
            let mut sections = blank_sections(categories);
            let mut by_cat: HashMap<String, usize> = HashMap::new();
            for (idx, sec) in sections.iter().enumerate() {
                if let Some(id) = sec["id"].as_str() {
                    by_cat.insert(id.to_owned(), idx);
                }
            }
            let other_idx = sections
                .iter()
                .position(|s| {
                    s["id"].as_str() == Some("other")
                        || s["name"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case("other"))
                })
                .unwrap_or(0);
            let msg_by_id: BTreeMap<&str, &mailbox::MailboxMessage> =
                messages.iter().map(|m| (m.id.as_str(), m)).collect();
            let mut seen = HashSet::new();
            let mut flat_items = Vec::new();

            for row in parsed["items"].as_array().into_iter().flatten() {
                let mid = row["messageId"].as_str().unwrap_or("");
                let Some(m) = msg_by_id.get(mid).copied() else {
                    continue;
                };
                if !seen.insert(m.id.clone()) {
                    continue;
                }
                let cat_idx = row["categoryId"]
                    .as_str()
                    .and_then(|cid| by_cat.get(cid).copied())
                    .unwrap_or(other_idx);
                let cat_id = sections[cat_idx]["id"]
                    .as_str()
                    .unwrap_or("other")
                    .to_owned();
                let summary_raw = clip_str(row["summary"].as_str().unwrap_or(""), 280);
                let summary = if summary_raw.is_empty() {
                    clip_str(&m.snippet, 280)
                } else {
                    summary_raw
                };
                let item = json!({
                    "messageId": m.id,
                    "accountId": m.account_id,
                    "threadId": clip_str(&m.thread_id, 120),
                    "categoryId": cat_id,
                    "from": m.from,
                    "subject": m.subject,
                    "summary": summary,
                    "date": m.date,
                    "unread": m.unread,
                    "hasAttachments": m.has_attachments,
                    "followUps": sanitize_follow_ups(row.get("followUps"), &m.id),
                });
                flat_items.push(item.clone());
                if let Some(arr) = sections[cat_idx]["items"].as_array_mut() {
                    arr.push(item);
                }
            }
            for m in &messages {
                if seen.contains(&m.id) {
                    continue;
                }
                let cat_id = sections[other_idx]["id"]
                    .as_str()
                    .unwrap_or("other")
                    .to_owned();
                let item = json!({
                    "messageId": m.id,
                    "accountId": m.account_id,
                    "threadId": clip_str(&m.thread_id, 120),
                    "categoryId": cat_id,
                    "from": m.from,
                    "subject": m.subject,
                    "summary": clip_str(&m.snippet, 280),
                    "date": m.date,
                    "unread": m.unread,
                    "hasAttachments": m.has_attachments,
                    "followUps": [],
                });
                flat_items.push(item.clone());
                if let Some(arr) = sections[other_idx]["items"].as_array_mut() {
                    arr.push(item);
                }
            }

            let guard = AgentStore::lock();
            let mut store = AgentStore::load(ai_dir);
            store.triage = Some(json!({
                "reason": "ready",
                "updatedAt": updated_at,
                "stale": false,
                "items": flat_items,
                "sections": sections,
            }));
            store.remember_run(json!({
                "id": format!("run-{}", Uuid::new_v4().simple()),
                "kind": "triage",
                "name": "Inbox triage",
                "summary": format!("Sorted {} inbox messages.", flat_items.len()),
                "at": updated_at,
                "accepted": true,
                "triggerSource": trigger_source,
                "status": "completed",
                "sections": sections,
            }));
            let _ = store.save(ai_dir);
            drop(guard);
            let payload = home_payload(host, ai_dir, profile_dir, cfg, None);
            host.emit_event("nativeAgent:homeUpdated", payload.clone());
            payload
        }
        Err(err) => {
            let guard = AgentStore::lock();
            let mut store = AgentStore::load(ai_dir);
            store.remember_run(json!({
                "id": format!("run-{}", Uuid::new_v4().simple()),
                "kind": "triage",
                "name": "Inbox triage",
                "summary": err,
                "at": now_iso(),
                "accepted": false,
                "triggerSource": trigger_source,
                "status": "failed",
                "reason": "execution_failed",
            }));
            let _ = store.save(ai_dir);
            drop(guard);
            let mut extra = Map::new();
            extra.insert("accepted".into(), json!(false));
            extra.insert("reason".into(), json!("error"));
            extra.insert("error".into(), json!(err));
            home_payload(host, ai_dir, profile_dir, cfg, Some(extra))
        }
    }
}

fn remember_triage_precheck(
    store: &mut AgentStore,
    source: &str,
    reason: &str,
    message: &str,
    at: &str,
) {
    store.remember_precheck_block(
        "triage",
        reason,
        json!({
            "id": format!("run-{}", Uuid::new_v4().simple()),
            "kind": "triage",
            "name": "Inbox triage",
            "triggerSource": source,
            "status": "not_started",
            "reason": reason,
            "summary": message,
            "at": at,
            "accepted": false,
        }),
    );
}

pub fn triage(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    ok(execute_triage(host, ai_dir, profile_dir, cfg, params))
}

fn project_runs_with_proposals(store: &AgentStore) -> (Vec<Value>, Vec<&Value>) {
    let proposals: Vec<_> = store
        .proposals
        .iter()
        .filter(|row| row["status"].as_str() == Some("pending"))
        .collect();
    let runs = store
        .recent_runs()
        .into_iter()
        .filter(|run| run.is_object())
        .cloned()
        .map(|mut run| {
            let run_id = run["id"].as_str().filter(|id| !id.is_empty());
            let ids: Vec<_> = proposals
                .iter()
                .filter(|row| run_id.is_some() && row["runId"].as_str() == run_id)
                .filter_map(|row| row["id"].as_str())
                .collect();
            run["pendingProposalCount"] = json!(ids.len());
            run["pendingProposalIds"] = json!(ids);
            run
        })
        .collect();
    (runs, proposals)
}

pub fn history(host: &dyn SpokeHost, ai_dir: &Path, profile_dir: &Path) -> Value {
    crate::brain_handlers::reconcile_filing_store(Some(host), ai_dir, profile_dir);
    let store = AgentStore::load(ai_dir);
    let (runs, proposals) = project_runs_with_proposals(&store);
    ok(json!({ "runs": runs, "proposals": proposals }))
}

fn route_chat_intent(
    text: &str,
    skills: &[Value],
) -> (&'static str, Option<String>, Option<String>) {
    let folded = text.trim().to_ascii_lowercase();
    if matches!(
        folded.as_str(),
        "triage" | "triage inbox" | "sort inbox" | "sort my inbox" | "sort the inbox"
    ) {
        return ("triage", None, None);
    }
    if folded.starts_with("draft a reply") || folded.starts_with("reply to") {
        return ("draft", None, None);
    }
    let contact = address_in(text);
    for skill in skills {
        let name = skill["name"].as_str().unwrap_or("").to_ascii_lowercase();
        let sid = skill["id"].as_str().unwrap_or("");
        if !name.is_empty() && folded.contains(&name) {
            return (
                "skill",
                Some(sid.to_owned()),
                (!contact.is_empty()).then_some(contact),
            );
        }
    }
    ("chat", None, None)
}

struct DraftCandidate {
    msg: mailbox::MailboxMessage,
    is_open: bool,
    matches_contact: bool,
    matches_account: bool,
    inbox_rank: usize,
    strong_score: i32,
    total_score: i32,
}

fn extract_draft_query_terms(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "a",
        "an",
        "and",
        "about",
        "am",
        "are",
        "as",
        "at",
        "be",
        "been",
        "but",
        "by",
        "can",
        "could",
        "did",
        "do",
        "does",
        "draft",
        "email",
        "for",
        "from",
        "had",
        "has",
        "have",
        "hello",
        "help",
        "hey",
        "hi",
        "how",
        "i",
        "if",
        "in",
        "into",
        "is",
        "it",
        "its",
        "just",
        "know",
        "later",
        "let",
        "mail",
        "me",
        "message",
        "my",
        "no",
        "not",
        "now",
        "note",
        "of",
        "on",
        "or",
        "our",
        "out",
        "please",
        "pls",
        "re",
        "regarding",
        "reply",
        "respond",
        "response",
        "say",
        "saying",
        "send",
        "so",
        "soon",
        "tell",
        "than",
        "thank",
        "thanks",
        "that",
        "the",
        "their",
        "them",
        "then",
        "there",
        "these",
        "they",
        "this",
        "to",
        "today",
        "tomorrow",
        "us",
        "was",
        "we",
        "were",
        "what",
        "when",
        "where",
        "which",
        "who",
        "why",
        "will",
        "with",
        "would",
        "write",
        "you",
        "your",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in
        text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '@' | '.' | '_' | '-' | '+'))
    {
        let tok = raw
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        if tok.contains('@') {
            let addr = address_in(&tok);
            let chosen = if addr.is_empty() { tok } else { addr };
            if seen.insert(chosen.clone()) {
                out.push(chosen);
            }
            continue;
        }
        if tok.chars().count() < 2 || STOP.contains(&tok.as_str()) {
            continue;
        }
        if seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out
}

fn tokenize_field(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.chars().count() >= 2 && seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out
}

fn sender_identity_tokens(msg: &mailbox::MailboxMessage) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let before_angle = msg.from_display.split('<').next().unwrap_or("");
    for tok in tokenize_field(before_angle) {
        if seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    let email = {
        let addr = address_in(&msg.from);
        if addr.is_empty() {
            address_in(&msg.from_display)
        } else {
            addr
        }
    };
    if let Some((local, _)) = email.split_once('@') {
        for tok in tokenize_field(local) {
            if seen.insert(tok.clone()) {
                out.push(tok);
            }
        }
    }
    out
}

fn score_field_tokens(
    field_tokens: &[String],
    query_terms: &[String],
    text_lower: &str,
    weight: i32,
) -> i32 {
    let mut score = 0;
    let mut matched = HashSet::new();
    for ft in field_tokens {
        let hit = query_terms.iter().any(|qt| qt == ft)
            || (!ft.is_ascii() && ft.chars().count() >= 2 && text_lower.contains(ft.as_str()));
        if hit && matched.insert(ft.as_str()) {
            score += weight;
        }
    }
    score
}

fn score_draft_candidate(
    msg: &mailbox::MailboxMessage,
    text_lower: &str,
    text_email: &str,
    query_terms: &[String],
) -> (i32, i32) {
    let mut strong = 0;
    let msg_email = {
        let addr = address_in(&msg.from);
        if addr.is_empty() {
            address_in(&msg.from_display)
        } else {
            addr
        }
    };
    if !msg_email.is_empty()
        && ((!text_email.is_empty() && msg_email == text_email)
            || query_terms.iter().any(|qt| qt == &msg_email))
    {
        strong += 100;
    }
    let sender_tokens = sender_identity_tokens(msg);
    strong += score_field_tokens(&sender_tokens, query_terms, text_lower, 30);
    let subject_tokens = tokenize_field(&msg.subject);
    strong += score_field_tokens(&subject_tokens, query_terms, text_lower, 15);

    let snippet_tokens = tokenize_field(&msg.snippet);
    let snippet_score = score_field_tokens(&snippet_tokens, query_terms, text_lower, 5);
    (strong, strong + snippet_score)
}

fn effective_strong_score(c: &DraftCandidate) -> i32 {
    c.strong_score + if c.is_open { 20 } else { 0 }
}

fn cmp_draft_candidates(a: &DraftCandidate, b: &DraftCandidate) -> Ordering {
    effective_strong_score(b)
        .cmp(&effective_strong_score(a))
        .then_with(|| b.strong_score.cmp(&a.strong_score))
        .then_with(|| b.total_score.cmp(&a.total_score))
        .then_with(|| b.is_open.cmp(&a.is_open))
        .then_with(|| b.matches_contact.cmp(&a.matches_contact))
        .then_with(|| b.matches_account.cmp(&a.matches_account))
        .then_with(|| (!b.msg.sent).cmp(&(!a.msg.sent)))
        .then_with(|| a.inbox_rank.cmp(&b.inbox_rank))
        .then_with(|| b.msg.date.cmp(&a.msg.date))
}

fn collect_draft_candidates(
    host: &dyn SpokeHost,
    profile_dir: &Path,
    params: &Value,
    text: &str,
    contact_email: &str,
    text_email: &str,
    query_terms: &[String],
) -> Vec<DraftCandidate> {
    let preferred_account = params
        .get("accountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let open_email_id = params
        .get("email")
        .and_then(|e| e.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut candidates: Vec<DraftCandidate> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let text_lower = text.to_ascii_lowercase();

    let mut upsert =
        |msg: mailbox::MailboxMessage, is_open: bool, matches_contact: bool, inbox_rank: usize| {
            if preferred_account.is_some_and(|acc| msg.account_id != acc) {
                return;
            }
            if let Some(&idx) = by_id.get(&msg.id) {
                let entry = &mut candidates[idx];
                entry.is_open |= is_open;
                entry.matches_contact |= matches_contact;
                if inbox_rank < entry.inbox_rank {
                    entry.inbox_rank = inbox_rank;
                }
                return;
            }
            let matches_account = preferred_account.is_some_and(|acc| msg.account_id == acc);
            let (strong_score, total_score) =
                score_draft_candidate(&msg, &text_lower, text_email, query_terms);
            let idx = candidates.len();
            by_id.insert(msg.id.clone(), idx);
            candidates.push(DraftCandidate {
                msg,
                is_open,
                matches_contact,
                matches_account,
                inbox_rank,
                strong_score,
                total_score,
            });
        };

    if let Some(open_id) = open_email_id {
        if let Some(msg) = mailbox::message_by_id_with_host(Some(host), profile_dir, open_id) {
            if preferred_account.is_none_or(|acc| msg.account_id == acc) {
                upsert(msg, true, false, usize::MAX - 1);
            }
        }
    }

    if !contact_email.is_empty() {
        for msg in mailbox::person_messages_for_account_with_host(
            Some(host),
            profile_dir,
            preferred_account,
            contact_email,
            8,
        ) {
            let from_addr = address_in(&msg.from);
            let disp_addr = address_in(&msg.from_display);
            let incoming_match =
                !msg.sent && (from_addr == contact_email || disp_addr == contact_email);
            upsert(msg, false, incoming_match, usize::MAX - 1);
        }
    }

    if !text_email.is_empty() && text_email != contact_email {
        for msg in mailbox::person_messages_for_account_with_host(
            Some(host),
            profile_dir,
            preferred_account,
            text_email,
            8,
        ) {
            upsert(msg, false, false, usize::MAX - 1);
        }
    }

    if !query_terms.is_empty() {
        for msg in mailbox::search_inbox_messages_for_account_with_host(
            Some(host),
            profile_dir,
            preferred_account,
            query_terms,
            12,
        ) {
            upsert(msg, false, false, usize::MAX - 1);
        }
    }

    for (rank, msg) in mailbox::inbox_messages_for_account_with_host(
        Some(host),
        profile_dir,
        preferred_account,
        24,
    )
        .into_iter()
        .enumerate()
    {
        upsert(msg, false, false, rank);
    }

    candidates
}

fn select_deterministic_draft_target(candidates: &[DraftCandidate]) -> Option<usize> {
    if candidates.iter().any(|c| c.strong_score > 0) {
        if let Some((idx, _)) = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.strong_score > 0 || c.is_open)
            .min_by(|(_, a), (_, b)| cmp_draft_candidates(a, b))
        {
            return Some(idx);
        }
    }
    if let Some(idx) = candidates.iter().position(|c| c.is_open) {
        return Some(idx);
    }
    if let Some((idx, _)) = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.matches_contact)
        .min_by(|(_, a), (_, b)| {
            b.matches_account
                .cmp(&a.matches_account)
                .then_with(|| (!b.msg.sent).cmp(&(!a.msg.sent)))
                .then_with(|| b.msg.date.cmp(&a.msg.date))
                .then_with(|| a.inbox_rank.cmp(&b.inbox_rank))
        })
    {
        return Some(idx);
    }
    if let Some((idx, _)) = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.total_score > 0)
        .min_by(|(_, a), (_, b)| cmp_draft_candidates(a, b))
    {
        return Some(idx);
    }
    None
}

pub fn chat(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    let text = clip_str(params["text"].as_str().unwrap_or(""), 2000);
    if text.is_empty() {
        return fail("ai-error", "Write a message first.");
    }
    let store = AgentStore::load(ai_dir);
    let skills = list_home_skills(ai_dir, &store);
    let selected_id = params["skillId"].as_str().unwrap_or("").trim();
    let selected = (!selected_id.is_empty())
        .then(|| {
            skills
                .iter()
                .find(|s| s["id"].as_str() == Some(selected_id))
                .cloned()
        })
        .flatten();
    if !selected_id.is_empty() && selected.is_none() {
        return fail(
            "ai-error",
            "That skill is no longer installed. Refresh Skills before running it.",
        );
    }

    let (intent, matched_skill_id, matched_contact) = if let Some(sel) = selected {
        ("skill", sel["id"].as_str().map(ToOwned::to_owned), None)
    } else {
        route_chat_intent(&text, &skills)
    };

    if let Err(e) = append_chat_turn(
        ai_dir,
        json!({ "role": "user", "kind": intent, "text": text }),
    ) {
        return fail("ai-error", &e);
    }

    match intent {
        "skill" => {
            let sid = matched_skill_id.unwrap_or_default();
            let mut skill_params = json!({
                "skillId": sid,
                "source": "manual",
            });
            if let Some(limit) = params.get("limit").filter(|v| v.is_u64() || v.is_i64()) {
                skill_params["limit"] = limit.clone();
            }
            if let Some(message_id) = params
                .get("messageId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                skill_params["messageId"] = json!(message_id);
            }
            if let Some(c) = matched_contact {
                skill_params["contactEmail"] = json!(c);
            } else if let Some(contact_email) = params
                .get("contactEmail")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                skill_params["contactEmail"] = json!(contact_email);
            } else if let Some(email) = params
                .get("email")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                skill_params["email"] = json!(email);
            }
            let data = execute_skill(host, ai_dir, profile_dir, cfg, &skill_params).unwrap_or_else(
                |(_, msg)| json!({ "accepted": false, "skillId": sid, "error": msg }),
            );
            let turn_payload = json!({
                "role": "agent",
                "kind": "skill",
                "text": data["text"].as_str().unwrap_or_else(|| data["error"].as_str().unwrap_or("")),
                "error": data["accepted"].as_bool() == Some(false),
                "name": data["name"].as_str().unwrap_or(""),
                "skillId": sid,
                "note": data["note"].as_str().unwrap_or(""),
                "sections": data["sections"],
                "drafts": data["drafts"],
                "followUps": data["followUps"],
                "proposals": data["proposals"],
            });
            let (turn, turns) = match append_chat_turn(ai_dir, turn_payload) {
                Ok(pair) => pair,
                Err(e) => return fail("ai-error", &e),
            };
            ok(json!({ "intent": "skill", "turn": turn, "turns": turns, "result": data }))
        }
        "triage" => {
            let triage_data = execute_triage(host, ai_dir, profile_dir, cfg, &json!({}));
            let turn_payload = json!({
                "role": "agent",
                "kind": "triage",
                "text": triage_data["error"].as_str().filter(|s| !s.is_empty()).unwrap_or("Inbox triage updated."),
                "error": triage_data["accepted"].as_bool() == Some(false),
                "triage": triage_data,
            });
            let (turn, turns) = match append_chat_turn(ai_dir, turn_payload) {
                Ok(pair) => pair,
                Err(e) => return fail("ai-error", &e),
            };
            ok(json!({ "intent": "triage", "turn": turn, "turns": turns, "triage": triage_data }))
        }
        "draft" => {
            if let Some((_, err)) = gate(host, cfg, profile_dir) {
                let (turn, turns) = append_chat_turn(
                    ai_dir,
                    json!({ "role": "agent", "kind": "draft", "text": err, "error": true }),
                )
                .map_err(|e| fail("ai-error", &e))
                .unwrap_or_else(|v| (v, Vec::new()));
                return ok(
                    json!({ "intent": "draft", "turn": turn, "turns": turns, "result": { "accepted": false, "error": err, "drafts": [] } }),
                );
            }
            if let Err(err) = verify_manual_skill_consent(host, ai_dir, cfg) {
                let (turn, turns) = match append_chat_turn(
                    ai_dir,
                    json!({ "role": "agent", "kind": "draft", "text": err, "error": true }),
                ) {
                    Ok(pair) => pair,
                    Err(e) => return fail("ai-error", &e),
                };
                return ok(json!({
                    "intent": "draft",
                    "turn": turn,
                    "turns": turns,
                    "result": {
                        "accepted": false,
                        "reason": "consent_required",
                        "errorCode": CONSENT_REQUIRED_CODE,
                        "error": err,
                        "drafts": []
                    }
                }));
            }
            let preferred_account = params
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let contact_email = address_in(
                params
                    .get("contactEmail")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let text_email = address_in(&text);
            let query_terms = extract_draft_query_terms(&text);
            let candidates = collect_draft_candidates(
                host,
                profile_dir,
                params,
                &text,
                &contact_email,
                &text_email,
                &query_terms,
            );
            let deterministic_idx = select_deterministic_draft_target(&candidates);
            let open_id = deterministic_idx
                .filter(|&i| candidates[i].is_open)
                .or_else(|| candidates.iter().position(|c| c.is_open))
                .map(|i| candidates[i].msg.id.clone());

            let mut prompt_indices: Vec<usize> = (0..candidates.len()).collect();
            prompt_indices.sort_by(|&ia, &ib| {
                (Some(ia) == deterministic_idx)
                    .cmp(&(Some(ib) == deterministic_idx))
                    .reverse()
                    .then_with(|| cmp_draft_candidates(&candidates[ia], &candidates[ib]))
            });
            prompt_indices.truncate(8);

            let prompt_messages: Vec<Value> = prompt_indices
                .iter()
                .map(|&idx| {
                    let m = &candidates[idx].msg;
                    json!({
                        "id": m.id,
                        "from": if m.from_display.is_empty() { &m.from } else { &m.from_display },
                        "fromAddress": m.from,
                        "subject": m.subject,
                        "snippet": m.snippet,
                        "date": m.date,
                    })
                })
                .collect();
            let target_id = deterministic_idx.map(|i| candidates[i].msg.id.as_str());
            let prompt = vec![
                json!({
                    "role": "system",
                    "content": "Draft a short reply for review in compose. Never claim mail was sent. Never invent messageId; choose messageId from messages (prefer targetMessageId if provided). Reply JSON only: {\"messageId\":string,\"to\":string,\"subject\":string,\"body\":string,\"summary\":string}."
                }),
                json!({
                    "role": "user",
                    "content": serde_json::to_string(&json!({
                        "task": "draftReply",
                        "instruction": text,
                        "targetMessageId": target_id,
                        "openMessageId": open_id,
                        "contactEmail": (!contact_email.is_empty()).then_some(contact_email.as_str()),
                        "messages": prompt_messages,
                    })).unwrap_or_default()
                }),
            ];
            let raw_draft_res = chat_completions(host, cfg, prompt, 0.2).and_then(|t| extract_json(&t));
            let latest_cfg = load_ai_config(host, ai_dir);
            if let Err(err) = verify_manual_skill_consent(host, ai_dir, &latest_cfg) {
                let (turn, turns) = match append_chat_turn(
                    ai_dir,
                    json!({ "role": "agent", "kind": "draft", "text": err, "error": true }),
                ) {
                    Ok(pair) => pair,
                    Err(e) => return fail("ai-error", &e),
                };
                return ok(json!({
                    "intent": "draft",
                    "turn": turn,
                    "turns": turns,
                    "result": {
                        "accepted": false,
                        "reason": "consent_required",
                        "errorCode": CONSENT_REQUIRED_CODE,
                        "error": err,
                        "drafts": []
                    }
                }));
            }
            let data = match raw_draft_res
            {
                Ok(parsed) => {
                    let body = clip_str(parsed["body"].as_str().unwrap_or(""), 2000);
                    if body.is_empty() {
                        json!({ "accepted": false, "error": "The model did not return a draft.", "drafts": [] })
                    } else {
                        let model_idx = parsed["messageId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .and_then(|mid| {
                                prompt_indices
                                    .iter()
                                    .copied()
                                    .find(|&idx| candidates[idx].msg.id == mid)
                            });
                        let inbox_first_idx = candidates
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.inbox_rank < usize::MAX - 1)
                            .min_by_key(|(_, c)| c.inbox_rank)
                            .map(|(i, _)| i)
                            .or_else(|| prompt_indices.first().copied());
                        let chosen = deterministic_idx
                            .or(model_idx)
                            .or(inbox_first_idx)
                            .map(|idx| &candidates[idx].msg);
                        let mut to = clip_str(parsed["to"].as_str().unwrap_or(""), 200);
                        if to.is_empty() {
                            if let Some(m) = chosen {
                                to = clip_str(&m.from, 200);
                            }
                        }
                        let mut subject = clip_str(parsed["subject"].as_str().unwrap_or(""), 200);
                        if subject.is_empty() {
                            if let Some(m) = chosen {
                                let raw_subj = m.subject.trim();
                                let formatted = if raw_subj.to_ascii_lowercase().starts_with("re:")
                                {
                                    raw_subj.to_owned()
                                } else if raw_subj.is_empty() {
                                    "Re:".to_owned()
                                } else {
                                    format!("Re: {raw_subj}")
                                };
                                subject = clip_str(&formatted, 200);
                            }
                        }
                        json!({
                            "accepted": true,
                            "summary": clip_str(parsed["summary"].as_str().unwrap_or("Draft ready for review in compose."), 400),
                            "drafts": [{
                                "messageId": chosen.map_or("", |m| m.id.as_str()),
                                "accountId": chosen.map_or(preferred_account.unwrap_or(""), |m| m.account_id.as_str()),
                                "to": to,
                                "subject": subject,
                                "body": body,
                            }]
                        })
                    }
                }
                Err(e) => json!({ "accepted": false, "error": e, "drafts": [] }),
            };
            let accepted = data["accepted"].as_bool() == Some(true);
            let (turn, turns) = match append_chat_turn(
                ai_dir,
                json!({
                    "role": "agent",
                    "kind": "draft",
                    "text": if accepted { data["summary"].as_str().unwrap_or("") } else { data["error"].as_str().unwrap_or("") },
                    "error": !accepted,
                    "drafts": data["drafts"],
                }),
            ) {
                Ok(pair) => pair,
                Err(e) => return fail("ai-error", &e),
            };
            ok(json!({ "intent": "draft", "turn": turn, "turns": turns, "result": data }))
        }
        _ => {
            if !cfg.is_configured(host) {
                let err = "Choose ChatGPT or add an API key in Settings -> AI.";
                let (turn, turns) = match append_chat_turn(
                    ai_dir,
                    json!({ "role": "agent", "kind": "chat", "text": err, "error": true }),
                ) {
                    Ok(pair) => pair,
                    Err(e) => return fail("ai-error", &e),
                };
                return ok(json!({ "intent": "chat", "turn": turn, "turns": turns }));
            }
            if let Err(err) = verify_manual_skill_consent(host, ai_dir, cfg) {
                let (turn, turns) = match append_chat_turn(
                    ai_dir,
                    json!({ "role": "agent", "kind": "chat", "text": err, "error": true }),
                ) {
                    Ok(pair) => pair,
                    Err(e) => return fail("ai-error", &e),
                };
                return ok(json!({
                    "intent": "chat",
                    "turn": turn,
                    "turns": turns,
                    "reason": "consent_required",
                    "errorCode": CONSENT_REQUIRED_CODE,
                }));
            }
            let preferred_account = params
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mail: Vec<Value> = mailbox::inbox_messages_for_account_with_host(
                Some(host),
                profile_dir,
                preferred_account,
                8,
            )
                .into_iter()
                .map(|m| {
                    json!({
                        "from": clip_str(&m.from, 120),
                        "subject": clip_str(&m.subject, 160),
                        "snippet": clip_str(&m.snippet, 180),
                        "date": clip_str(&m.date, 40),
                    })
                })
                .collect();
            let prompt = vec![
                json!({
                    "role": "system",
                    "content": "You are the local Morrow Mail assistant. Use only the JSON in the user message. Never invent messages, people, or events. Never send mail. Reply in plain text."
                }),
                json!({
                    "role": "user",
                    "content": serde_json::to_string(&json!({
                        "memory": read_memory(ai_dir)["notes"],
                        "question": text,
                        "messages": mail,
                    })).unwrap_or_default()
                }),
            ];
            let raw_chat_res = chat_completions(host, cfg, prompt, 0.2);
            let latest_cfg = load_ai_config(host, ai_dir);
            if let Err(err) = verify_manual_skill_consent(host, ai_dir, &latest_cfg) {
                let (turn, turns) = match append_chat_turn(
                    ai_dir,
                    json!({ "role": "agent", "kind": "chat", "text": err, "error": true }),
                ) {
                    Ok(pair) => pair,
                    Err(e) => return fail("ai-error", &e),
                };
                return ok(json!({
                    "intent": "chat",
                    "turn": turn,
                    "turns": turns,
                    "reason": "consent_required",
                    "errorCode": CONSENT_REQUIRED_CODE,
                }));
            }
            let (reply_text, is_err) = match raw_chat_res {
                Ok(t) => {
                    let c = clip_str(&t, 4000);
                    if c.is_empty() {
                        (
                            "I don't have an answer from the cached mail.".to_owned(),
                            false,
                        )
                    } else {
                        (c, false)
                    }
                }
                Err(e) => (e, true),
            };
            let (turn, turns) = match append_chat_turn(
                ai_dir,
                json!({ "role": "agent", "kind": "chat", "text": reply_text, "error": is_err }),
            ) {
                Ok(pair) => pair,
                Err(e) => return fail("ai-error", &e),
            };
            ok(json!({ "intent": "chat", "turn": turn, "turns": turns }))
        }
    }
}

pub fn chat_history(ai_dir: &Path) -> Value {
    match read_turns(ai_dir) {
        Ok(turns) => ok(json!({
            "turns": turns,
            "memory": read_memory(ai_dir),
        })),
        Err(e) => fail("ai-error", &e),
    }
}

pub fn chat_show(ai_dir: &Path, params: &Value) -> Value {
    let run_id = clip_str(params["runId"].as_str().unwrap_or(""), 80);
    let store = AgentStore::load(ai_dir);
    let Some(run) = store
        .runs
        .iter()
        .find(|r| r["id"].as_str() == Some(&run_id))
    else {
        return fail("ai-error", "That run is not in history.");
    };
    if run["status"].as_str() == Some("not_started") {
        return fail(
            "ai-error",
            "This run did not start. Review its status in Skills.",
        );
    }
    let turn_payload = json!({
        "role": "agent",
        "kind": run["kind"].as_str().unwrap_or("skill"),
        "text": run["summary"].as_str().unwrap_or(""),
        "error": run["accepted"].as_bool() == Some(false),
        "name": run["name"].as_str().unwrap_or(""),
        "skillId": run["skillId"].as_str().unwrap_or(""),
        "note": run["note"].as_str().unwrap_or(""),
        "sections": run["sections"],
        "drafts": run["drafts"],
        "followUps": run["followUps"],
    });
    match append_chat_turn(ai_dir, turn_payload) {
        Ok((turn, turns)) => ok(json!({ "intent": "history", "turn": turn, "turns": turns })),
        Err(e) => fail("ai-error", &e),
    }
}

pub fn memory_get(ai_dir: &Path) -> Value {
    ok(read_memory(ai_dir))
}

pub fn memory_set(ai_dir: &Path, params: &Value) -> Value {
    match write_memory(ai_dir, params["notes"].as_str().unwrap_or("")) {
        Ok(doc) => ok(doc),
        Err(e) => fail("ai-error", &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::AgentStore;
    use morrow_ipc_dispatcher::Window;

    struct ChatTestHost {
        profile: std::path::PathBuf,
        events: Vec<(String, Value)>,
        api_key: Option<String>,
    }

    impl SpokeHost for ChatTestHost {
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
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            if account == "ai:api_key" {
                return Ok(self.api_key.clone());
            }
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
    fn chat_skill_dispatch_allowlists_params_and_forces_manual_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = ChatTestHost {
            profile: dir.path().to_owned(),
            events: Vec::new(),
            api_key: None,
        };
        let cfg = AiConfig {
            auth_mode: "api_key".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "test-model".into(),
            api_key: "sk-test".into(),
            chatgpt_model: String::new(),
            chatgpt_endpoint: String::new(),
        };

        // Attempting to hijack chat with action=cancelDryRun must NOT return cancelled dry-run payload.
        let cancel_attempt = chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({
                "skillId": "organize-inbox",
                "text": "Run organize",
                "action": "cancelDryRun",
                "reqId": "spoofed-req",
                "source": "schedule",
                "dryRun": true,
            }),
        );
        assert_eq!(cancel_attempt["value"]["data"]["intent"], json!("skill"));
        let res = &cancel_attempt["value"]["data"]["result"];
        assert_eq!(res["triggerSource"], json!("manual"));
        assert_eq!(res["runMode"], json!("on_demand"));
        assert!(res.get("dryRun").is_none());
        assert!(res.get("cancelled").is_none());
        assert!(
            host.events
                .iter()
                .all(|(ch, _)| ch != "emailBrain:scheduleFired"),
            "chat must never emit scheduleFired"
        );
        let _ = AgentStore::load(dir.path());
    }

    #[test]
    fn chat_skill_forwards_contact_email_and_message_id_without_needs_contact() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AiConfig {
            auth_mode: "api_key".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "test-model".into(),
            api_key: "sk-test".into(),
            chatgpt_model: String::new(),
            chatgpt_endpoint: String::new(),
        };
        std::fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": cfg.auth_mode,
                "baseUrl": cfg.base_url,
                "model": cfg.model,
            })
            .to_string(),
        )
        .unwrap();
        let dest = format!("{}/chat/completions", cfg.base_url);
        let fp_input = json!([
            "scoped-ai-use-v1",
            "api_key",
            dest,
            cfg.model,
            "",
            cfg.api_key
        ])
        .to_string();
        let fp = crate::consent_client::sha256_hex(fp_input.as_bytes());
        std::fs::write(
            dir.path().join("ai-consent.json"),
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
        let conn = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid');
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
                 from_display_name TEXT, from_address TEXT
             );
             INSERT INTO messages (
                 id, account_id, folder_path, uid, uid_validity, thread_id,
                 subject, snippet, from_addr, to_json, date_iso, list_sort_ts,
                 from_display_name, from_address
             ) VALUES (
                 'm-1', 'acct-1', 'INBOX', 1, 1, 'th-1',
                 'Project timeline', 'Can we confirm Tuesday?', 'Sender <sender@example.invalid>',
                 '[\"owner@example.invalid\"]', '2026-12-10T09:00:00Z', 1765357200000,
                 'Sender', 'sender@example.invalid'
             );",
        )
        .unwrap();
        drop(conn);

        let mut host = ChatTestHost {
            profile: dir.path().to_owned(),
            events: Vec::new(),
            api_key: Some(cfg.api_key.clone()),
        };

        // 1. Caller contactEmail passes needs_contact and empty_cache while keeping source=manual.
        let by_contact = chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({
                "skillId": "brief-this-person",
                "text": "Brief this contact",
                "contactEmail": "sender@example.invalid",
                "source": "schedule",
                "action": "cancelDryRun",
                "dryRun": true,
            }),
        );
        let res_contact = &by_contact["value"]["data"]["result"];
        assert_ne!(res_contact["reason"], json!("needs_contact"));
        assert_ne!(res_contact["reason"], json!("empty_cache"));
        assert_eq!(res_contact["accepted"], json!(false));
        assert!(res_contact.get("cancelled").is_none());

        // 2. Caller messageId resolves sender without needs_contact or empty_cache.
        let by_message = chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({
                "skillId": "brief-this-person",
                "text": "Brief this message",
                "messageId": "m-1",
            }),
        );
        let res_message = &by_message["value"]["data"]["result"];
        assert_ne!(res_message["reason"], json!("needs_contact"));
        assert_ne!(res_message["reason"], json!("empty_cache"));
        assert_eq!(res_message["accepted"], json!(false));

        // 3. String email fallback works when contactEmail is blank.
        let by_email = chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({
                "skillId": "brief-this-person",
                "text": "Brief this email",
                "contactEmail": "  ",
                "email": "sender@example.invalid",
            }),
        );
        let res_email = &by_email["value"]["data"]["result"];
        assert_ne!(res_email["reason"], json!("needs_contact"));
        assert_ne!(res_email["reason"], json!("empty_cache"));
        assert_eq!(res_email["accepted"], json!(false));

        // 4. Non-string email object is ignored and still fails needs_contact.
        let non_string_email = chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({
                "skillId": "brief-this-person",
                "text": "Brief this person",
                "email": { "id": "m-1" },
            }),
        );
        assert_eq!(
            non_string_email["value"]["data"]["result"]["reason"],
            json!("needs_contact")
        );

        // 5. matched_contact from chat text takes precedence over caller contactEmail.
        let matched_wins = chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({
                "text": "Brief this person about matched@example.invalid",
                "contactEmail": "sender@example.invalid",
            }),
        );
        assert_eq!(matched_wins["value"]["data"]["intent"], json!("skill"));
        assert_eq!(
            matched_wins["value"]["data"]["result"]["reason"],
            json!("empty_cache")
        );
    }
}
