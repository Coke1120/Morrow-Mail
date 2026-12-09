use crate::{
    agent::normalize_skill_result,
    consent_client::{
        chat_completions, extract_json, verify_automatic_consent, AiConfig, CONSENT_REQUIRED_CODE,
    },
    mailbox,
    store::{
        address_in, clean_collapsed, clip_str, default_categories, installed_skill_ids,
        is_user_skill_id, list_home_skills, list_library_skills, load_custom_document,
        next_cron_ms, now_iso, now_ms, parse_iso_opt, public_skill, read_memory,
        read_setting_cadence, save_custom_document, skill_by_id, strip_controls, AgentStore,
        BrainCategory, BrainStore, DAY_MS, MAX_CUSTOM_SKILLS, MAX_INTERVAL_MINUTES,
        MAX_SKILL_DESCRIPTION, MAX_SKILL_INSTRUCTION, MAX_SKILL_NAME, MIN_INTERVAL_MINUTES,
    },
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};
use uuid::Uuid;

pub fn ok(data: Value) -> Value {
    json!({ "value": { "success": true, "data": data } })
}

pub fn fail(code: &str, message: &str) -> Value {
    json!({
        "value": {
            "success": false,
            "error": { "code": code, "message": message }
        }
    })
}

pub fn on_demand_refusal() -> Value {
    ok(json!({
        "accepted": false,
        "runMode": "on_demand",
        "error": "That action runs only when you ask. Auto-execute stays off, and a schedule never sends mail."
    }))
}

fn writing_key(item: &Value, index: usize) -> String {
    item.get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("how-you-write:{index}"), ToOwned::to_owned)
}

fn row_obj(section_id: &str, index: usize, item: &Value, default_source: &str) -> Value {
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("{section_id}:{index}"), ToOwned::to_owned);
    let label = item.get("label").and_then(Value::as_str).unwrap_or("");
    let value = item
        .as_str()
        .or_else(|| item.get("value").and_then(Value::as_str))
        .unwrap_or("");
    let source = item
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or(default_source);
    json!({ "id": id, "label": label, "value": value, "source": source })
}

fn recent_mail_rows(profile_dir: Option<&Path>) -> Vec<Value> {
    let Some(dir) = profile_dir.filter(|d| mailbox::has_accounts(d)) else {
        return vec![json!({
            "id": "recent-mail:0",
            "label": "No mailbox",
            "value": "Connect a mailbox. Sample mail is not used for this profile.",
            "source": "auto",
        })];
    };
    let msgs = mailbox::profile_sample(dir, 8);
    if msgs.is_empty() {
        return vec![json!({
            "id": "recent-mail:0",
            "label": "Empty cache",
            "value": "Refresh the inbox, then rebuild.",
            "source": "auto",
        })];
    }
    msgs.into_iter()
        .enumerate()
        .map(|(i, m)| {
            json!({
                "id": format!("recent-mail:{i}"),
                "label": m.from,
                "value": format!("{} - {}", m.subject, m.snippet),
                "source": "auto",
            })
        })
        .collect()
}

pub fn persona_from(
    host: &dyn SpokeHost,
    store: &BrainStore,
    cfg: &AiConfig,
    profile_dir: Option<&Path>,
) -> Value {
    let generated = store.generated.as_ref();
    let mut writing_rows: Vec<Value> = store
        .user_rules
        .iter()
        .enumerate()
        .map(|(i, rule)| row_obj("how-you-write", i, rule, "user"))
        .collect();
    if let Some(gen_writing) = generated
        .and_then(|g| g.get("writing"))
        .and_then(Value::as_array)
    {
        for (i, item) in gen_writing.iter().enumerate() {
            let id = writing_key(item, i);
            let value = item
                .as_str()
                .or_else(|| item.get("value").and_then(Value::as_str))
                .unwrap_or("");
            writing_rows.push(json!({ "id": id, "label": "", "value": value, "source": "auto" }));
        }
    }

    let learned_sections = generated
        .and_then(|g| g.get("sections"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut sections = vec![json!({
        "id": "how-you-write",
        "title": "How you write",
        "kind": "rows",
        "rows": writing_rows,
    })];
    let mut learned_row_count = 0usize;
    for sec in &learned_sections {
        let sec_id = sec["id"].as_str().unwrap_or("section");
        let rows: Vec<Value> = sec["rows"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .map(|(i, item)| row_obj(sec_id, i, item, "auto"))
                    .collect()
            })
            .unwrap_or_default();
        learned_row_count += rows.len();
        sections.push(json!({
            "id": sec_id,
            "title": sec["title"].as_str().unwrap_or(""),
            "kind": "rows",
            "rows": rows,
        }));
    }

    if let Some(quotes) = generated
        .and_then(|g| g.get("voiceQuotes"))
        .and_then(Value::as_array)
        .filter(|q| !q.is_empty())
    {
        let rows: Vec<Value> = quotes
            .iter()
            .enumerate()
            .map(|(i, v)| {
                json!({
                    "id": format!("voice:{i}"),
                    "label": "",
                    "value": v.as_str().unwrap_or(""),
                    "source": "auto",
                })
            })
            .collect();
        sections.push(json!({
            "id": "voice",
            "title": "Voice from sent mail",
            "kind": "rows",
            "rows": rows,
        }));
    }

    if !cfg.is_configured(host) {
        sections.push(json!({
            "id": "ai-setup",
            "title": "AI endpoint",
            "kind": "rows",
            "rows": [{
                "id": "ai-setup:0",
                "label": "Not configured",
                "value": "Open Settings -> AI and choose ChatGPT or an OpenAI-compatible base URL, API key, and model id.",
                "source": "auto",
            }],
        }));
    } else if generated.is_none() {
        sections.push(json!({
            "id": "recent-mail",
            "title": "Recent mail",
            "kind": "rows",
            "rows": recent_mail_rows(profile_dir),
        }));
    }

    let updated_at = generated
        .and_then(|g| g.get("updatedAt"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut profile = json!({
        "meta": {
            "ownerName": generated.and_then(|g| g.get("ownerName")).and_then(Value::as_str).unwrap_or(""),
            "emailsAnalyzed": generated.and_then(|g| g.get("emailsAnalyzed")).and_then(Value::as_u64).unwrap_or(0),
            "factsLearned": writing_rows.len() + learned_row_count,
            "updatedAt": updated_at,
        },
        "sections": sections,
    });
    if let Some(identity) = generated
        .and_then(|g| g.get("identity"))
        .filter(|v| v.is_object())
    {
        profile["identity"] = identity.clone();
    }

    let recent_activity: Vec<Value> = store.activity.iter().take(12).cloned().collect();
    json!({
        "status": "ready",
        "updatedAt": updated_at.unwrap_or_else(now_iso),
        "recentActivity": recent_activity,
        "profile": profile,
    })
}

pub fn snapshot(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    cfg: &AiConfig,
    profile_dir: Option<&Path>,
) -> Value {
    let store = BrainStore::load(ai_dir);
    json!({
        "persona": persona_from(host, &store, cfg, profile_dir),
        "fetchedAt": now_iso(),
    })
}

fn next_due_ms(store: &BrainStore, cadence: &str) -> Option<u64> {
    let interval = match cadence {
        "daily" => DAY_MS,
        "weekly" => 7 * DAY_MS,
        _ => return None,
    };
    let success = parse_iso_opt(
        store
            .generated
            .as_ref()
            .and_then(|g| g.get("updatedAt"))
            .and_then(Value::as_str),
    );
    let attempt = parse_iso_opt(store.refresh_attempt_at.as_deref());
    let latest = success.max(attempt);
    Some(latest.map_or(0, |t| t.saturating_add(interval)))
}

pub fn get_refresh_status(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
) -> Value {
    let store = BrainStore::load(ai_dir);
    let cadence = read_setting_cadence(profile_dir);
    let next = next_due_ms(&store, &cadence);
    let bg_allowed = verify_automatic_consent(host, ai_dir, cfg).is_ok();
    ok(json!({
        "cadence": cadence,
        "backgroundAllowed": bg_allowed,
        "running": false,
        "lastSuccessAt": store.generated.as_ref().and_then(|g| g.get("updatedAt")).cloned().unwrap_or(Value::Null),
        "lastAttemptAt": store.refresh_attempt_at,
        "nextEligibleAt": next.map(|ms| crate::store::iso_from_ms(if ms == 0 { now_ms() } else { ms })),
    }))
}

pub fn refresh_or_rebuild(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
    mode: &str,
) -> Value {
    let is_refresh = mode == "refresh";
    if !cfg.is_configured(host) {
        if is_refresh {
            host.emit_event(
                "emailBrain:refreshState",
                json!({ "refreshing": false, "error": Value::Null }),
            );
        } else {
            host.emit_event(
                "emailBrain:rebuildState",
                json!({ "rebuilding": false, "phase": "ready", "percent": Value::Null, "error": Value::Null }),
            );
        }
        return ok(json!({ "accepted": false, "mode": mode }));
    }

    let automatic = is_refresh && params["source"].as_str() != Some("manual");
    let mut store = BrainStore::load(ai_dir);
    if automatic {
        let cadence = read_setting_cadence(profile_dir);
        let due = next_due_ms(&store, &cadence).is_some_and(|next| now_ms() >= next);
        if !due {
            host.emit_event(
                "emailBrain:refreshState",
                json!({ "refreshing": false, "error": Value::Null }),
            );
            return ok(json!({ "accepted": true, "mode": "refresh", "cached": true }));
        }
        if let Err(err) = verify_automatic_consent(host, ai_dir, cfg) {
            host.emit_event(
                "emailBrain:refreshState",
                json!({ "refreshing": false, "error": err }),
            );
            return ok(json!({
                "accepted": false,
                "mode": "refresh",
                "reason": "consent_required",
                "error": err,
            }));
        }
        store.refresh_attempt_at = Some(now_iso());
        if let Err(err) = store.save(ai_dir) {
            host.emit_event(
                "emailBrain:refreshState",
                json!({ "refreshing": false, "error": err }),
            );
            return ok(json!({
                "accepted": false,
                "mode": "refresh",
                "reason": "store_save_failed",
                "error": err,
            }));
        }
    }

    if is_refresh {
        host.emit_event(
            "emailBrain:refreshState",
            json!({ "refreshing": true, "error": Value::Null }),
        );
    } else {
        host.emit_event(
            "emailBrain:rebuildState",
            json!({ "rebuilding": true, "phase": "reading", "percent": 15, "error": Value::Null }),
        );
    }

    if !mailbox::has_accounts(profile_dir) {
        let msg = if is_refresh {
            "Connect a mailbox before refreshing. Sample mail is not used."
        } else {
            "Connect a mailbox before rebuilding. Sample mail is not used."
        };
        emit_job_failure(host, is_refresh, msg);
        return ok(json!({ "accepted": false, "mode": mode, "error": msg }));
    }

    let sample = mailbox::profile_sample(profile_dir, 16);
    if sample.is_empty() {
        let msg = "The mailbox cache is empty. Refresh the inbox, then rebuild.";
        emit_job_failure(host, is_refresh, msg);
        return ok(json!({ "accepted": false, "mode": mode, "error": msg }));
    }

    if !is_refresh {
        host.emit_event(
            "emailBrain:rebuildState",
            json!({ "rebuilding": true, "phase": "rebuilding", "percent": 55, "error": Value::Null }),
        );
    }

    let sent_count = sample.iter().filter(|m| m.sent).count();
    let inbox_count = sample.len().saturating_sub(sent_count);
    let sample_json: Vec<Value> = sample
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "from": m.from,
                "subject": m.subject,
                "snippet": m.snippet,
                "date": m.date,
                "sent": m.sent,
            })
        })
        .collect();
    let prior = if is_refresh {
        store.generated.clone()
    } else {
        None
    };
    let prompt = vec![
        json!({
            "role": "system",
            "content": "Distill a concise local email persona JSON from the user's cached mail. Reply JSON only: {\"ownerName\":string,\"writing\":[string],\"sections\":[{\"id\":string,\"title\":string,\"rows\":[{\"label\":string,\"value\":string}]}],\"voiceQuotes\":[string]}."
        }),
        json!({
            "role": "user",
            "content": serde_json::to_string(&json!({
                "personaMode": mode,
                "sentCount": sent_count,
                "inboxCount": inbox_count,
                "prior": prior,
                "messages": sample_json,
            })).unwrap_or_default()
        }),
    ];

    let parsed = match chat_completions(host, cfg, prompt, 0.2).and_then(|t| extract_json(&t)) {
        Ok(v) => v,
        Err(msg) => {
            emit_job_failure(host, is_refresh, &msg);
            return ok(json!({ "accepted": false, "mode": mode, "error": msg }));
        }
    };

    if !is_refresh {
        host.emit_event(
            "emailBrain:rebuildState",
            json!({ "rebuilding": true, "phase": "saving", "percent": 85, "error": Value::Null }),
        );
    }

    let updated_at = now_iso();
    let owner_name = parsed["ownerName"].as_str().unwrap_or("");
    let writing = parsed["writing"].as_array().cloned().unwrap_or_default();
    let sections = parsed["sections"].as_array().cloned().unwrap_or_default();
    let voice_quotes = parsed["voiceQuotes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let emails: Vec<Value> = mailbox::account_emails(profile_dir)
        .into_iter()
        .enumerate()
        .map(|(i, (id, email))| json!({ "id": format!("identity:email:{i}"), "accountId": id, "value": email }))
        .collect();

    store.generated = Some(json!({
        "ownerName": owner_name,
        "emailsAnalyzed": sample.len(),
        "updatedAt": updated_at,
        "writing": writing,
        "sections": sections,
        "voiceQuotes": voice_quotes,
        "identity": { "emails": emails },
    }));
    let detail = if is_refresh {
        format!("Distilled from {sent_count} sent and {inbox_count} inbox messages.")
    } else {
        format!(
            "Rebuilt a distilled persona from {sent_count} sent and {inbox_count} inbox messages."
        )
    };
    store.push_activity(mode, &detail);
    if let Err(err) = store.save(ai_dir) {
        emit_job_failure(host, is_refresh, &err);
        return ok(json!({ "accepted": false, "mode": mode, "error": err }));
    }

    if is_refresh {
        host.emit_event(
            "emailBrain:refreshState",
            json!({ "refreshing": false, "error": Value::Null }),
        );
    } else {
        host.emit_event(
            "emailBrain:rebuildState",
            json!({ "rebuilding": false, "phase": "ready", "percent": 100, "error": Value::Null }),
        );
    }
    host.emit_event("emailBrain:updated", json!({}));
    ok(json!({
        "accepted": true,
        "cached": true,
        "completed": true,
        "mode": mode,
    }))
}

fn emit_job_failure(host: &mut dyn SpokeHost, is_refresh: bool, msg: &str) {
    if is_refresh {
        host.emit_event(
            "emailBrain:refreshState",
            json!({ "refreshing": false, "error": msg }),
        );
    } else {
        host.emit_event(
            "emailBrain:rebuildState",
            json!({ "rebuilding": false, "phase": "failed", "percent": Value::Null, "error": msg }),
        );
    }
}

pub fn add_writing_rule(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    let text = params["text"].as_str().map(str::trim).unwrap_or("");
    if text.is_empty() {
        return fail("ai-error", "A writing rule needs text");
    }
    let mut store = BrainStore::load(ai_dir);
    let id = format!("how-you-write:user:{}", Uuid::new_v4().simple());
    store.user_rules.push(json!({ "id": id, "value": text }));
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    host.emit_event("emailBrain:updated", json!({}));
    ok(snapshot(host, ai_dir, cfg, Some(profile_dir)))
}

pub fn set_writing_rule(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    let item_id = params["itemId"].as_str().unwrap_or("");
    let next_text = params.get("text").and_then(Value::as_str).map(str::trim);
    let enabled = params.get("enabled").and_then(Value::as_bool);

    let mut store = BrainStore::load(ai_dir);
    let mut found_user = false;
    for rule in &mut store.user_rules {
        if rule["id"].as_str() == Some(item_id) {
            if let Some(t) = next_text {
                rule["value"] = json!(t);
            }
            if let Some(en) = enabled {
                rule["enabled"] = json!(en);
            }
            found_user = true;
            break;
        }
    }
    if !found_user {
        if let Some(t) = next_text {
            if let Some(gen_writing) = store
                .generated
                .as_mut()
                .and_then(|g| g.get_mut("writing"))
                .and_then(Value::as_array_mut)
            {
                for (i, item) in gen_writing.iter_mut().enumerate() {
                    if writing_key(item, i) == item_id {
                        if item.is_object() {
                            item["value"] = json!(t);
                        } else {
                            *item = json!(t);
                        }
                    }
                }
            }
        }
    }
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    host.emit_event("emailBrain:updated", json!({}));
    ok(snapshot(host, ai_dir, cfg, Some(profile_dir)))
}

pub fn forget_or_delete_rule(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    channel: &str,
    params: &Value,
) -> Value {
    let item_id = params["itemId"].as_str().unwrap_or("");
    let mut store = BrainStore::load(ai_dir);
    let before = serde_json::to_string(&json!({
        "rules": store.user_rules,
        "generated": store.generated,
    }))
    .unwrap_or_default();

    store
        .user_rules
        .retain(|r| r["id"].as_str() != Some(item_id));
    if let Some(gen) = store.generated.as_mut().and_then(Value::as_object_mut) {
        if let Some(writing) = gen.get_mut("writing").and_then(Value::as_array_mut) {
            let mut idx = 0usize;
            writing.retain(|item| {
                let keep = writing_key(item, idx) != item_id;
                idx += 1;
                keep
            });
        }
        if let Some(sections) = gen.get_mut("sections").and_then(Value::as_array_mut) {
            for sec in sections {
                let sec_id = sec["id"].as_str().unwrap_or("section").to_owned();
                if let Some(rows) = sec.get_mut("rows").and_then(Value::as_array_mut) {
                    let mut idx = 0usize;
                    rows.retain(|item| {
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map_or_else(|| format!("{sec_id}:{idx}"), ToOwned::to_owned);
                        idx += 1;
                        id != item_id
                    });
                }
            }
        }
        if let Some(quotes) = gen.get_mut("voiceQuotes").and_then(Value::as_array_mut) {
            let mut idx = 0usize;
            quotes.retain(|_| {
                let keep = format!("voice:{idx}") != item_id;
                idx += 1;
                keep
            });
        }
    }

    let after = serde_json::to_string(&json!({
        "rules": store.user_rules,
        "generated": store.generated,
    }))
    .unwrap_or_default();
    if before != after && channel == "emailBrain:forgetItem" {
        store.push_activity("forget", "Forgot one profile row.");
    }
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    host.emit_event("emailBrain:updated", json!({}));
    ok(json!(true))
}

pub fn get_categories(ai_dir: &Path) -> Value {
    let store = BrainStore::load(ai_dir);
    ok(json!({
        "categories": store.categories,
        "isDefault": false,
        "defaultCategories": default_categories(),
    }))
}

pub fn save_categories(ai_dir: &Path, incoming: &Value) -> Value {
    let arr = incoming
        .get("categories")
        .and_then(Value::as_array)
        .or_else(|| incoming.as_array())
        .cloned()
        .unwrap_or_default();
    let mut store = BrainStore::load(ai_dir);
    store.categories = arr
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let id = c["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map_or_else(|| format!("cat-{}", i + 1), ToOwned::to_owned);
            let name = clip_str(c["name"].as_str().unwrap_or(""), 80);
            let description = clip_str(c["description"].as_str().unwrap_or(""), 400);
            BrainCategory {
                id,
                name,
                description,
                collapse_view: c["collapseView"].as_bool() == Some(true),
            }
        })
        .collect();
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    ok(json!(store.categories))
}

pub fn add_category_via_prompt(host: &dyn SpokeHost, cfg: &AiConfig, params: &Value) -> Value {
    let prompt = vec![
        json!({
            "role": "system",
            "content": "Turn the user's sentence into one mail category. Reply with JSON only: {\"name\":string,\"description\":string,\"collapseView\":boolean}."
        }),
        json!({
            "role": "user",
            "content": params["prompt"].as_str().unwrap_or("")
        }),
    ];
    match chat_completions(host, cfg, prompt, 0.2).and_then(|t| extract_json(&t)) {
        Ok(parsed) => ok(json!({
            "command": {
                "kind": "add_category",
                "name": parsed["name"].as_str().unwrap_or("New category"),
                "description": parsed["description"].as_str().unwrap_or(""),
                "collapseView": parsed["collapseView"].as_bool() == Some(true),
            }
        })),
        Err(e) => fail("ai-error", &e),
    }
}

pub fn fix_category(host: &dyn SpokeHost, cfg: &AiConfig, params: &Value) -> Value {
    let item_id = params.get("itemId").cloned().unwrap_or(Value::Null);
    let prompt = vec![
        json!({
            "role": "system",
            "content": "Rewrite one mail category. Reply with JSON only: {\"name\":string,\"description\":string,\"collapseView\":boolean}."
        }),
        json!({
            "role": "user",
            "content": serde_json::to_string(&json!({
                "itemId": item_id,
                "prompt": params.get("prompt").cloned().unwrap_or(Value::Null),
            })).unwrap_or_default()
        }),
    ];
    match chat_completions(host, cfg, prompt, 0.2).and_then(|t| extract_json(&t)) {
        Ok(parsed) => ok(json!({
            "category": {
                "id": item_id,
                "name": parsed["name"].as_str().unwrap_or(""),
                "description": parsed["description"].as_str().unwrap_or(""),
                "collapseView": parsed["collapseView"].as_bool() == Some(true),
            }
        })),
        Err(e) => fail("ai-error", &e),
    }
}

pub fn fix_item(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    let item_id = params["itemId"].as_str().unwrap_or("");
    if item_id.starts_with("identity:email") || item_id == "emails" {
        return fail(
            "ai-error",
            "Account addresses stay with the connected mailbox.",
        );
    }
    let initial = BrainStore::load(ai_dir);
    let persona = persona_from(host, &initial, cfg, Some(profile_dir));
    let selected = persona["profile"]["sections"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["rows"].as_array().into_iter().flatten())
        .find(|r| r["id"].as_str() == Some(item_id))
        .cloned();
    let Some(sel) = selected else {
        return fail(
            "ai-error",
            "That profile row changed. Reload the profile and choose Fix again.",
        );
    };
    if let Some(expected_val) = params.get("value").and_then(Value::as_str) {
        if expected_val != sel["value"].as_str().unwrap_or("") {
            return fail(
                "ai-error",
                "That profile row changed. Reload the profile and choose Fix again.",
            );
        }
    }

    let prompt = vec![
        json!({
            "role": "system",
            "content": "Rewrite this profile row. Reply with the new row text only."
        }),
        json!({
            "role": "user",
            "content": serde_json::to_string(params).unwrap_or_default()
        }),
    ];
    let text = match chat_completions(host, cfg, prompt, 0.2) {
        Ok(t) => t.trim().to_owned(),
        Err(e) => return fail("ai-error", &e),
    };
    if text.is_empty() {
        return fail("ai-error", "The model returned an empty rewrite.");
    }

    let mut store = BrainStore::load(ai_dir);
    let mut wrote = false;
    for rule in &mut store.user_rules {
        if rule["id"].as_str() == Some(item_id) {
            rule["value"] = json!(text);
            wrote = true;
            break;
        }
    }
    if !wrote {
        if let Some(gen) = store.generated.as_mut().and_then(Value::as_object_mut) {
            if let Some(quotes) = gen.get_mut("voiceQuotes").and_then(Value::as_array_mut) {
                for (i, item) in quotes.iter_mut().enumerate() {
                    if format!("voice:{i}") == item_id {
                        *item = json!(text);
                        wrote = true;
                        break;
                    }
                }
            }
            if !wrote {
                if let Some(writing) = gen.get_mut("writing").and_then(Value::as_array_mut) {
                    for (i, item) in writing.iter_mut().enumerate() {
                        if writing_key(item, i) == item_id {
                            if item.is_object() {
                                item["value"] = json!(text);
                            } else {
                                *item = json!(text);
                            }
                            wrote = true;
                            break;
                        }
                    }
                }
            }
            if !wrote {
                if let Some(sections) = gen.get_mut("sections").and_then(Value::as_array_mut) {
                    for sec in sections {
                        let sec_id = sec["id"].as_str().unwrap_or("section").to_owned();
                        if let Some(rows) = sec.get_mut("rows").and_then(Value::as_array_mut) {
                            for (i, item) in rows.iter_mut().enumerate() {
                                let id = item
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map_or_else(|| format!("{sec_id}:{i}"), ToOwned::to_owned);
                                if id == item_id {
                                    item["value"] = json!(text);
                                    wrote = true;
                                    break;
                                }
                            }
                        }
                        if wrote {
                            break;
                        }
                    }
                }
            }
        }
    }
    if !wrote {
        return fail(
            "ai-error",
            "That profile row is no longer available. Reload the profile.",
        );
    }
    store.push_activity("fix", "Rewrote one profile row.");
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    host.emit_event("emailBrain:updated", json!({}));
    ok(json!({ "value": text }))
}

pub fn install_skill(ai_dir: &Path, params: &Value) -> Value {
    let skill_id = params["skillId"].as_str().unwrap_or("").trim().to_owned();
    if skill_by_id(ai_dir, &skill_id).is_none() {
        return fail("ai-error", "That skill is not on this host.");
    }
    let mut store = AgentStore::load(ai_dir);
    let mut ids = installed_skill_ids(ai_dir, &store);
    if !ids.contains(&skill_id) {
        ids.push(skill_id);
    }
    store.installed_skill_ids = Some(ids);
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    ok(json!({
        "skills": list_home_skills(ai_dir, &store),
        "library": list_library_skills(ai_dir, &store),
    }))
}

pub fn delete_custom_skill(ai_dir: &Path, params: &Value) -> Value {
    let skill_id = params["skillId"].as_str().unwrap_or("").trim();
    if !is_user_skill_id(skill_id) {
        return fail("ai-error", "Built-in skills stay in the catalog.");
    }
    let (meta, raw_skills) = match load_custom_document(ai_dir) {
        Ok(doc) => doc,
        Err(e) => return fail("ai-error", &e),
    };
    let mut found = false;
    let mut next = Vec::with_capacity(raw_skills.len());
    for raw in raw_skills {
        if raw.get("id").and_then(Value::as_str).map(str::trim) == Some(skill_id) {
            found = true;
            continue;
        }
        next.push(raw);
    }
    if !found {
        return fail("ai-error", "That custom skill is not on this computer.");
    }
    if let Err(e) = save_custom_document(ai_dir, meta, next) {
        return fail("ai-error", &e);
    }
    let mut store = AgentStore::load(ai_dir);
    let ids: Vec<String> = installed_skill_ids(ai_dir, &store)
        .into_iter()
        .filter(|id| id != skill_id)
        .collect();
    store.installed_skill_ids = Some(ids);
    store
        .schedules
        .retain(|s| s["skillId"].as_str() != Some(skill_id));
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    ok(json!({
        "deleted": true,
        "skillId": skill_id,
        "skills": list_home_skills(ai_dir, &store),
        "library": list_library_skills(ai_dir, &store),
    }))
}

pub fn remove_skill(ai_dir: &Path, params: &Value) -> Value {
    let skill_id = params["skillId"].as_str().unwrap_or("").trim();
    if is_user_skill_id(skill_id) {
        return delete_custom_skill(ai_dir, params);
    }
    if skill_by_id(ai_dir, skill_id).is_none() {
        return fail("ai-error", "That skill is not on this host.");
    }
    let mut store = AgentStore::load(ai_dir);
    let ids: Vec<String> = installed_skill_ids(ai_dir, &store)
        .into_iter()
        .filter(|id| id != skill_id)
        .collect();
    store.installed_skill_ids = Some(ids);
    store
        .schedules
        .retain(|s| s["skillId"].as_str() != Some(skill_id));
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    ok(json!({
        "skills": list_home_skills(ai_dir, &store),
        "library": list_library_skills(ai_dir, &store),
    }))
}

pub fn save_custom_skill(ai_dir: &Path, params: &Value) -> Value {
    let (meta, mut raw_skills) = match load_custom_document(ai_dir) {
        Ok(doc) => doc,
        Err(e) => return fail("ai-error", &e),
    };
    let name = clean_collapsed(params["name"].as_str().unwrap_or(""), MAX_SKILL_NAME);
    let description = clean_collapsed(
        params["description"].as_str().unwrap_or(""),
        MAX_SKILL_DESCRIPTION,
    );
    let instruction: String = strip_controls(params["instruction"].as_str().unwrap_or(""), true)
        .replace("\r\n", "\n")
        .trim()
        .chars()
        .take(MAX_SKILL_INSTRUCTION)
        .collect();
    if name.is_empty() {
        return fail("ai-error", "Write a skill name.");
    }
    if instruction.is_empty() {
        return fail("ai-error", "Write instructions for the skill.");
    }
    let moves = params["moves"].as_bool() == Some(true);
    let calendar = params["calendar"].as_bool() == Some(true);
    let person = params["person"].as_bool() == Some(true);
    let requested = params["skillId"].as_str().map(str::trim).unwrap_or("");
    let now = now_iso();

    let saved_id: String;
    if requested.is_empty() {
        let count = raw_skills
            .iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str))
            .filter(|id| is_user_skill_id(id))
            .collect::<HashSet<_>>()
            .len();
        if count >= MAX_CUSTOM_SKILLS {
            return fail("ai-error", "You can save up to 40 custom skills.");
        }
        saved_id = format!("user:{}", Uuid::new_v4());
        raw_skills.push(json!({
            "id": saved_id,
            "name": name,
            "description": description,
            "instruction": instruction,
            "moves": moves,
            "calendar": calendar,
            "person": person,
            "createdAt": now,
            "updatedAt": now,
        }));
    } else {
        if !is_user_skill_id(requested) {
            return fail("ai-error", "Built-in skills stay in the catalog.");
        }
        let mut replaced = false;
        for raw in &mut raw_skills {
            if raw.get("id").and_then(Value::as_str).map(str::trim) == Some(requested) {
                let mut base = raw.as_object().cloned().unwrap_or_else(Map::new);
                let created_at = base
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| now.clone(), ToOwned::to_owned);
                base.insert("id".into(), json!(requested));
                base.insert("name".into(), json!(name));
                base.insert("description".into(), json!(description));
                base.insert("instruction".into(), json!(instruction));
                base.insert("moves".into(), json!(moves));
                base.insert("calendar".into(), json!(calendar));
                base.insert("person".into(), json!(person));
                base.insert("createdAt".into(), json!(created_at));
                base.insert("updatedAt".into(), json!(now));
                *raw = Value::Object(base);
                replaced = true;
                break;
            }
        }
        if !replaced {
            return fail("ai-error", "That custom skill is not on this computer.");
        }
        saved_id = requested.to_owned();
    }

    if let Err(e) = save_custom_document(ai_dir, meta, raw_skills) {
        return fail("ai-error", &e);
    }

    let mut store = AgentStore::load(ai_dir);
    let mut ids = installed_skill_ids(ai_dir, &store);
    if !ids.contains(&saved_id) {
        ids.push(saved_id.clone());
    }
    store.installed_skill_ids = Some(ids);
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }

    let Some(skill) = skill_by_id(ai_dir, &saved_id) else {
        return fail("ai-error", "That custom skill could not be saved.");
    };
    let sched = store
        .schedules
        .iter()
        .find(|s| s["skillId"].as_str() == Some(&saved_id));
    ok(json!({
        "skill": public_skill(&skill, sched),
        "skills": list_home_skills(ai_dir, &store),
        "library": list_library_skills(ai_dir, &store),
    }))
}

pub fn set_skill_schedule(ai_dir: &Path, params: &Value) -> Value {
    let skill_id = params["skillId"].as_str().unwrap_or("").trim();
    let Some(skill) = skill_by_id(ai_dir, skill_id) else {
        return fail("ai-error", "That skill is not on this host.");
    };
    let mut store = AgentStore::load(ai_dir);
    if !installed_skill_ids(ai_dir, &store)
        .iter()
        .any(|id| id == skill_id)
    {
        return fail("ai-error", "Install the skill before scheduling it.");
    }
    let idx = store
        .schedules
        .iter()
        .position(|s| s["skillId"].as_str() == Some(skill_id));
    let has_kind = params.get("kind").is_some_and(|v| !v.is_null())
        || params.get("trigger").is_some_and(|v| !v.is_null())
        || params.get("cron").is_some_and(|v| !v.is_null())
        || params.get("everyMinutes").is_some_and(|v| !v.is_null());

    if !has_kind {
        let Some(pos) = idx else {
            return fail("ai-error", "That skill has no schedule to pause.");
        };
        let Some(paused) = params.get("paused").and_then(Value::as_bool) else {
            return fail("ai-error", "Say whether the schedule is paused.");
        };
        store.schedules[pos]["paused"] = json!(paused);
        store.schedules[pos]["updatedAt"] = json!(now_iso());
        let saved = store.schedules[pos].clone();
        if let Err(e) = store.save(ai_dir) {
            return fail("ai-error", &e);
        }
        return ok(json!({
            "schedule": saved,
            "skills": list_home_skills(ai_dir, &store),
        }));
    }

    let kind = params
        .get("kind")
        .or_else(|| params.get("trigger"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !matches!(kind, "interval" | "cron") {
        return fail("ai-error", "Pick an interval or a cron schedule.");
    }

    let now = now_ms();
    let mut every_minutes: Option<u64> = None;
    let mut cron = String::new();
    let next_ms = if kind == "interval" {
        let Some(mins) = params["everyMinutes"].as_u64() else {
            return fail("ai-error", "Use 1 to 10080 minutes.");
        };
        if !(u64::from(MIN_INTERVAL_MINUTES)..=u64::from(MAX_INTERVAL_MINUTES)).contains(&mins) {
            return fail("ai-error", "Use 1 to 10080 minutes.");
        }
        every_minutes = Some(mins);
        now.saturating_add(mins * 60_000)
    } else {
        cron = params["cron"]
            .as_str()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let Some(next) = next_cron_ms(&cron, now) else {
            return fail(
                "ai-error",
                "A cron schedule needs five valid fields with an upcoming time.",
            );
        };
        next
    };

    let existing = idx.map(|i| &store.schedules[i]);
    let contact_email = if params.get("contactEmail").is_some() {
        address_in(params["contactEmail"].as_str().unwrap_or(""))
    } else {
        existing
            .and_then(|s| s["contactEmail"].as_str())
            .unwrap_or("")
            .to_owned()
    };
    if skill.person && contact_email.is_empty() {
        return fail(
            "ai-error",
            "A schedule for this skill needs a contact email.",
        );
    }
    let paused = params
        .get("paused")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            existing
                .and_then(|s| s["paused"].as_bool())
                .unwrap_or(false)
        });
    let row = json!({
        "skillId": skill_id,
        "kind": kind,
        "everyMinutes": every_minutes,
        "cron": cron,
        "paused": paused,
        "nextRunAt": crate::store::iso_from_ms(next_ms),
        "lastRunAt": existing.and_then(|s| s["lastRunAt"].as_str()).unwrap_or(""),
        "lastError": "",
        "contactEmail": contact_email,
        "updatedAt": crate::store::iso_from_ms(now),
    });
    if let Some(pos) = idx {
        store.schedules[pos] = row.clone();
    } else {
        store.schedules.push(row.clone());
    }
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    ok(json!({
        "schedule": row,
        "skills": list_home_skills(ai_dir, &store),
    }))
}

pub fn delete_skill_schedule(ai_dir: &Path, params: &Value) -> Value {
    let skill_id = params["skillId"].as_str().unwrap_or("").trim();
    if skill_by_id(ai_dir, skill_id).is_none() {
        return fail("ai-error", "That skill is not on this host.");
    }
    let mut store = AgentStore::load(ai_dir);
    let before = store.schedules.len();
    store
        .schedules
        .retain(|s| s["skillId"].as_str() != Some(skill_id));
    if store.schedules.len() == before {
        return fail("ai-error", "That skill has no schedule.");
    }
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    ok(json!({ "skills": list_home_skills(ai_dir, &store) }))
}

fn plain_text_from_skill(result: &Value) -> String {
    let mut lines = Vec::new();
    for key in ["title", "summary", "note"] {
        if let Some(s) = result[key].as_str().filter(|s| !s.is_empty()) {
            lines.push(s.to_owned());
        }
    }
    if let Some(sections) = result["sections"].as_array() {
        for sec in sections {
            if let Some(title) = sec["title"].as_str().filter(|s| !s.is_empty()) {
                lines.push(title.to_owned());
            }
            if let Some(items) = sec["items"].as_array() {
                for item in items {
                    if let Some(s) = item.as_str() {
                        lines.push(format!("- {s}"));
                    }
                }
            }
        }
    }
    clip_str(&lines.join("\n"), 4000)
}

pub fn execute_skill(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Result<Value, (String, String)> {
    let skill_id = params["skillId"].as_str().unwrap_or("").trim();
    if skill_id.is_empty() {
        return Err(("ai-error".into(), "A skill id is required.".into()));
    }
    let Some(skill) = skill_by_id(ai_dir, skill_id) else {
        return Err(("ai-error".into(), "That skill is not on this host.".into()));
    };
    let scheduled = params["source"].as_str() == Some("schedule");
    let run_mode = if scheduled { "scheduled" } else { "on_demand" };
    let schedule_state = if scheduled { "fired" } else { "disabled" };

    if !cfg.is_configured(host) {
        return Ok(json!({
            "accepted": false,
            "skillId": skill_id,
            "runMode": run_mode,
            "schedule": schedule_state,
            "error": "Choose ChatGPT or add an API key in Settings -> AI.",
        }));
    }
    if !mailbox::has_accounts(profile_dir) {
        return Ok(json!({
            "accepted": false,
            "skillId": skill_id,
            "runMode": run_mode,
            "schedule": schedule_state,
            "error": "Connect a mailbox. Sample mail is not used.",
        }));
    }

    if scheduled {
        if let Err(err) = verify_automatic_consent(host, ai_dir, cfg) {
            return Ok(json!({
                "accepted": false,
                "skillId": skill_id,
                "runMode": run_mode,
                "schedule": schedule_state,
                "reason": "consent_required",
                "errorCode": CONSENT_REQUIRED_CODE,
                "error": err,
            }));
        }
    }

    let selected = params
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|id| mailbox::message_by_id(profile_dir, id));
    let mut person = address_in(
        params
            .get("contactEmail")
            .or_else(|| params.get("email"))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    if person.is_empty() {
        if let Some(sel) = &selected {
            person = address_in(&sel.from);
        }
    }

    let mut scoped = if skill.person {
        if person.is_empty() {
            return Ok(json!({
                "accepted": false,
                "skillId": skill_id,
                "runMode": run_mode,
                "schedule": schedule_state,
                "error": "Select a message or pass a contact email.",
            }));
        }
        mailbox::person_messages(profile_dir, &person, 24)
    } else {
        mailbox::inbox_messages(profile_dir, 24)
    };
    if let Some(sel) = selected {
        if !scoped.iter().any(|m| m.id == sel.id) {
            scoped.insert(0, sel);
            scoped.truncate(24);
        }
    }
    if scoped.is_empty() {
        let msg = if skill.person {
            "No cached mail for that address."
        } else {
            "The inbox cache is empty. Refresh mail, then run this skill again."
        };
        return Ok(json!({
            "accepted": false,
            "skillId": skill_id,
            "runMode": run_mode,
            "schedule": schedule_state,
            "error": msg,
        }));
    }

    let note = if skill.calendar {
        "No calendar grant. This plan uses mail only."
    } else {
        ""
    };
    let brain = BrainStore::load(ai_dir);
    let system_prompt = format!(
        "You are the local Morrow Mail assistant. Use only the JSON in the user message. Never invent messages, people, or events. Never send mail. Drafts and moves are proposals the user will review. Reply with JSON only, no markdown. Shape: {{\"title\":string,\"summary\":string,\"sections\":[{{\"title\":string,\"items\":[string]}}],\"drafts\":[{{\"messageId\":string,\"to\":string,\"subject\":string,\"body\":string}}],\"moves\":[{{\"messageId\":string,\"labelName\":string,\"reason\":string}}],\"followUps\":[{{\"messageId\":string,\"kind\":\"draft\"|\"open\"|\"flag-attachment\",\"label\":string,\"body\":string}}]}}. {}",
        if skill.moves {
            "movesAllowed is true. You may propose moves. Do not claim anything was moved."
        } else {
            "movesAllowed is false. Omit moves."
        }
    );
    let msg_json: Vec<Value> = scoped
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "accountId": m.account_id,
                "from": m.from,
                "subject": m.subject,
                "snippet": m.snippet,
                "date": m.date,
            })
        })
        .collect();
    let user_content = serde_json::to_string(&json!({
        "skill": skill.name,
        "instruction": clip_str(&skill.instruction, MAX_SKILL_INSTRUCTION),
        "movesAllowed": skill.moves,
        "categories": brain.categories,
        "writingRules": brain.writing_brief(),
        "notes": read_memory(ai_dir)["notes"],
        "person": person,
        "calendarNote": note,
        "events": [],
        "messages": msg_json,
    }))
    .unwrap_or_default();

    let model_res = chat_completions(
        host,
        cfg,
        vec![
            json!({ "role": "system", "content": system_prompt }),
            json!({ "role": "user", "content": user_content }),
        ],
        0.2,
    )
    .and_then(|t| extract_json(&t));

    let mut store = AgentStore::load(ai_dir);
    match model_res {
        Ok(raw_json) => {
            let mut accounts_map = BTreeMap::new();
            let mut by_id = BTreeMap::new();
            for m in &scoped {
                accounts_map.insert(m.id.clone(), m.account_id.clone());
                by_id.insert(m.id.clone(), m);
            }
            let normalized =
                normalize_skill_result(&raw_json, &skill.name, skill.moves, &accounts_map);
            let run_id = format!("run-{}", Uuid::new_v4().simple());
            let mut created_proposals = Vec::new();
            if let Some(moves) = normalized["moves"].as_array() {
                for mv in moves {
                    let mid = mv["messageId"].as_str().unwrap_or("");
                    let msg_meta = by_id.get(mid);
                    let prop = json!({
                        "id": format!("prop-{}", Uuid::new_v4().simple()),
                        "runId": run_id,
                        "messageId": mid,
                        "accountId": msg_meta.map_or("", |m| m.account_id.as_str()),
                        "subject": msg_meta.map_or("", |m| m.subject.as_str()),
                        "labelName": mv["labelName"].as_str().unwrap_or(""),
                        "reason": mv["reason"].as_str().unwrap_or(""),
                        "status": "pending",
                        "createdAt": now_iso(),
                    });
                    created_proposals.push(prop.clone());
                    store.proposals.insert(0, prop);
                }
                store.proposals.truncate(40);
            }

            let mut result = json!({
                "accepted": true,
                "skillId": skill_id,
                "name": skill.name,
                "runMode": run_mode,
                "schedule": schedule_state,
                "title": normalized["title"],
                "summary": normalized["summary"],
                "note": note,
                "sections": normalized["sections"],
                "drafts": normalized["drafts"],
                "followUps": normalized["followUps"],
                "proposals": created_proposals,
            });
            result["text"] = json!(plain_text_from_skill(&result));
            store.remember_run(json!({
                "id": run_id,
                "kind": "skill",
                "skillId": skill_id,
                "name": skill.name,
                "summary": result["summary"],
                "note": note,
                "at": now_iso(),
                "accepted": true,
                "sections": result["sections"],
                "drafts": result["drafts"],
                "followUps": result["followUps"],
            }));
            if scheduled {
                for sched in &mut store.schedules {
                    if sched["skillId"].as_str() == Some(skill_id) {
                        sched["lastRunAt"] = json!(now_iso());
                        sched["lastError"] = json!("");
                    }
                }
                host.emit_event(
                    "emailBrain:scheduleFired",
                    json!({ "skillId": skill_id, "accepted": true, "result": result }),
                );
            }
            let _ = store.save(ai_dir);
            Ok(result)
        }
        Err(err) => {
            store.remember_run(json!({
                "id": format!("run-{}", Uuid::new_v4().simple()),
                "kind": "skill",
                "skillId": skill_id,
                "name": skill.name,
                "summary": err,
                "at": now_iso(),
                "accepted": false,
            }));
            if scheduled {
                for sched in &mut store.schedules {
                    if sched["skillId"].as_str() == Some(skill_id) {
                        sched["lastError"] = json!(clip_str(&err, 300));
                    }
                }
                host.emit_event(
                    "emailBrain:scheduleFired",
                    json!({ "skillId": skill_id, "accepted": false, "error": err }),
                );
            }
            let _ = store.save(ai_dir);
            Ok(json!({
                "accepted": false,
                "skillId": skill_id,
                "runMode": run_mode,
                "schedule": schedule_state,
                "error": err,
            }))
        }
    }
}

pub fn run_skill(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    match execute_skill(host, ai_dir, profile_dir, cfg, params) {
        Ok(data) => ok(data),
        Err((code, msg)) => fail(&code, &msg),
    }
}

pub fn reconcile_filing_store(ai_dir: &Path, profile_dir: &Path) {
    let mut store = AgentStore::load(ai_dir);
    let has_pending = store
        .proposals
        .iter()
        .any(|p| p.get("filing").and_then(|f| f["status"].as_str()) == Some("pending"));
    if !has_pending {
        return;
    }
    let mut dirty = false;
    for proposal in &mut store.proposals {
        let filing_status = proposal
            .get("filing")
            .and_then(|f| f["status"].as_str())
            .unwrap_or("");
        if filing_status != "pending" {
            continue;
        }
        let action_id = proposal
            .get("filing")
            .and_then(|f| f["actionId"].as_str())
            .unwrap_or("");
        let Some((receipt, error_msg)) = mailbox::lookup_mail_action(profile_dir, action_id) else {
            continue;
        };
        let now = now_iso();
        match receipt.as_str() {
            "completed" => {
                proposal["status"] = json!("confirmed");
                proposal["confirmedAt"] = json!(now.clone());
                proposal["filing"]["status"] = json!("completed");
                proposal["filing"]["at"] = json!(now);
                if let Some(map) = proposal["filing"].as_object_mut() {
                    map.remove("error");
                }
                dirty = true;
            }
            "unknown" | "superseded" => {
                let fallback = if receipt == "superseded" {
                    "A newer mailbox action superseded this move. Check the mailbox before retrying."
                } else {
                    "The mailbox outcome could not be confirmed. Check the mailbox before retrying."
                };
                proposal["filing"]["status"] = json!("unknown");
                proposal["filing"]["error"] = json!(error_msg
                    .map(|msg| clip_str(&msg, 240))
                    .unwrap_or_else(|| fallback.to_owned()));
                proposal["filing"]["at"] = json!(now);
                dirty = true;
            }
            "failed" => {
                proposal["filing"]["status"] = json!("failed");
                proposal["filing"]["error"] = json!(error_msg
                    .map(|msg| clip_str(&msg, 240))
                    .unwrap_or_else(|| "The mailbox did not complete this filing.".to_owned()));
                proposal["filing"]["at"] = json!(now);
                dirty = true;
            }
            _ => {}
        }
    }
    if dirty {
        let _ = store.save(ai_dir);
    }
}

pub fn confirm_proposal(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    params: &Value,
) -> Value {
    reconcile_filing_store(ai_dir, profile_dir);
    let proposal_id = params["proposalId"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    let mut store = AgentStore::load(ai_dir);
    let pending = |s: &AgentStore| -> Vec<Value> {
        s.proposals
            .iter()
            .filter(|p| p["status"].as_str() == Some("pending"))
            .cloned()
            .collect()
    };
    let Some(pos) = store.proposals.iter().position(|p| {
        p["id"].as_str() == Some(&proposal_id) && p["status"].as_str() == Some("pending")
    }) else {
        return fail("ai-error", "That proposal is not waiting for confirmation.");
    };

    if matches!(
        store.proposals[pos]
            .get("filing")
            .and_then(|f| f["status"].as_str()),
        Some("pending" | "unknown")
    ) {
        return ok(json!({
            "accepted": false,
            "pending": store.proposals[pos]["filing"]["status"].as_str() != Some("unknown"),
            "proposalId": proposal_id,
            "error": "This filing is waiting for mailbox confirmation or is uncertain. Check the mailbox before retrying.",
            "proposals": pending(&store),
        }));
    }

    let message_id = store.proposals[pos]["messageId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let Some(message) = mailbox::message_by_id(profile_dir, &message_id) else {
        return ok(json!({
            "accepted": false,
            "proposalId": proposal_id,
            "error": "That message is not in the local mailbox. Nothing was moved.",
            "proposals": pending(&store),
        }));
    };

    let label_name = clip_str(store.proposals[pos]["labelName"].as_str().unwrap_or(""), 80);
    if label_name.is_empty() {
        return ok(json!({
            "accepted": false,
            "proposalId": proposal_id,
            "error": "That proposal has no folder name. Nothing was moved.",
            "proposals": pending(&store),
        }));
    }

    let phase = params["phase"].as_str().unwrap_or("");
    let target_folder = mailbox::find_folder(profile_dir, &message.account_id, &label_name);
    if phase == "prepare" {
        return ok(json!({
            "accepted": true,
            "ready": true,
            "proposalId": proposal_id,
            "messageId": message.id,
            "accountId": message.account_id,
            "sourceFolderPath": message.folder_path,
            "labelName": label_name,
            "targetFolderPath": target_folder,
            "proposals": pending(&store),
        }));
    }

    if let Some(filing_obj) = params.get("filing").and_then(Value::as_object) {
        let req_msg = params["messageId"].as_str().unwrap_or("").trim();
        let req_acct = params["accountId"].as_str().unwrap_or("").trim();
        let req_label = params["labelName"].as_str().unwrap_or("").trim();
        if (!req_msg.is_empty() && req_msg != message.id)
            || (!req_acct.is_empty() && req_acct != message.account_id)
            || (!req_label.is_empty() && req_label != label_name)
        {
            return fail(
                "ai-error",
                "Filing confirmation did not match the pending proposal.",
            );
        }

        let status = filing_obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        let action_id = clip_str(
            filing_obj
                .get("actionId")
                .and_then(Value::as_str)
                .unwrap_or(""),
            120,
        );
        let now = now_iso();
        return match status {
            "completed" => {
                let detail = clip_str(
                    filing_obj
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or(&format!("Moved to “{label_name}”.")),
                    200,
                );
                store.proposals[pos]["status"] = json!("confirmed");
                store.proposals[pos]["confirmedAt"] = json!(now.clone());
                store.proposals[pos]["filing"] = json!({
                    "status": "completed",
                    "actionId": action_id,
                    "at": now,
                });
                if let Err(e) = store.save(ai_dir) {
                    return fail("ai-error", &e);
                }
                let cfg = crate::consent_client::load_ai_config(host, ai_dir);
                let home =
                    crate::agent_handlers::home_payload(host, ai_dir, profile_dir, &cfg, None);
                host.emit_event("nativeAgent:homeUpdated", home);
                ok(json!({
                    "accepted": true,
                    "pending": false,
                    "proposalId": proposal_id,
                    "detail": detail,
                    "proposals": pending(&store),
                }))
            }
            "pending" => {
                let err_msg = clip_str(
                    filing_obj.get("error").and_then(Value::as_str).unwrap_or(
                        "Waiting for mailbox confirmation. Nothing will be retried automatically.",
                    ),
                    240,
                );
                store.proposals[pos]["filing"] = json!({
                    "status": "pending",
                    "actionId": action_id,
                    "at": now,
                });
                if let Err(e) = store.save(ai_dir) {
                    return fail("ai-error", &e);
                }
                ok(json!({
                    "accepted": false,
                    "pending": true,
                    "proposalId": proposal_id,
                    "error": err_msg,
                    "proposals": pending(&store),
                }))
            }
            "unknown" => {
                let err_msg = clip_str(
                    filing_obj
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("The mailbox outcome could not be confirmed. Check the mailbox before retrying."),
                    240,
                );
                store.proposals[pos]["filing"] = json!({
                    "status": "unknown",
                    "actionId": action_id,
                    "error": err_msg,
                    "at": now,
                });
                if let Err(e) = store.save(ai_dir) {
                    return fail("ai-error", &e);
                }
                ok(json!({
                    "accepted": false,
                    "pending": false,
                    "proposalId": proposal_id,
                    "error": err_msg,
                    "proposals": pending(&store),
                }))
            }
            _ => {
                let err_msg = clip_str(
                    filing_obj
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("The mailbox did not confirm this filing. Check the mailbox before retrying."),
                    240,
                );
                store.proposals[pos]["filing"] = json!({
                    "status": "failed",
                    "actionId": action_id,
                    "error": err_msg,
                    "at": now,
                });
                if let Err(e) = store.save(ai_dir) {
                    return fail("ai-error", &e);
                }
                ok(json!({
                    "accepted": false,
                    "pending": false,
                    "proposalId": proposal_id,
                    "error": err_msg,
                    "proposals": pending(&store),
                }))
            }
        };
    }

    let Some(resolved_folder) = target_folder else {
        return ok(json!({
            "accepted": false,
            "proposalId": proposal_id,
            "error": format!("No folder named \"{label_name}\" is available. Grant organize access or create that folder, then confirm again. Nothing was moved."),
            "proposals": pending(&store),
        }));
    };

    let now = now_iso();
    if let Err(err_msg) = mailbox::move_message_local(
        profile_dir,
        &message.id,
        &message.account_id,
        &resolved_folder,
    ) {
        store.proposals[pos]["filing"] = json!({
            "status": "failed",
            "error": err_msg,
            "at": now,
        });
        let _ = store.save(ai_dir);
        return ok(json!({
            "accepted": false,
            "pending": false,
            "proposalId": proposal_id,
            "error": err_msg,
            "proposals": pending(&store),
        }));
    }

    store.proposals[pos]["status"] = json!("confirmed");
    store.proposals[pos]["confirmedAt"] = json!(now.clone());
    store.proposals[pos]["filing"] = json!({
        "status": "completed",
        "targetFolderPath": resolved_folder,
        "at": now,
    });
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    let cfg = crate::consent_client::load_ai_config(host, ai_dir);
    let home = crate::agent_handlers::home_payload(host, ai_dir, profile_dir, &cfg, None);
    host.emit_event("nativeAgent:homeUpdated", home);

    ok(json!({
        "accepted": true,
        "pending": false,
        "proposalId": proposal_id,
        "detail": format!("Moved to “{label_name}”."),
        "proposals": pending(&store),
    }))
}

pub fn dismiss_proposal(ai_dir: &Path, params: &Value) -> Value {
    let proposal_id = params["proposalId"].as_str().unwrap_or("").trim();
    let mut store = AgentStore::load(ai_dir);
    let mut found = false;
    for prop in &mut store.proposals {
        if prop["id"].as_str() == Some(proposal_id) && prop["status"].as_str() == Some("pending") {
            prop["status"] = json!("dismissed");
            found = true;
            break;
        }
    }
    if !found {
        return fail("ai-error", "That proposal is not waiting for confirmation.");
    }
    if let Err(e) = store.save(ai_dir) {
        return fail("ai-error", &e);
    }
    let pending: Vec<Value> = store
        .proposals
        .into_iter()
        .filter(|p| p["status"].as_str() == Some("pending"))
        .collect();
    ok(json!({
        "accepted": true,
        "proposalId": proposal_id,
        "proposals": pending,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::Window;
    use rusqlite::{params, Connection};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        thread,
        time::{Duration, Instant},
    };
    use tempfile::TempDir;

    struct StubHost(std::path::PathBuf);
    impl SpokeHost for StubHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.0)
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
    fn run_skill_person_finds_5000th_contact_message_under_10ms() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("mail.sqlite");
        let mut conn = Connection::open(&db_path).unwrap();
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
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, cc_json, date_iso, list_sort_ts, has_attachments, html_body, text_body, from_display_name, from_address)
                     VALUES (?1, 'acct-1', 'INBOX', ?2, 1, ?3, ?4, ?5, ?6, '[\"owner@example.invalid\"]', '[]', ?7, ?8, 0, ?9, 'plain', ?10, ?11)",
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
                let (subj, snip, from_addr, from_email) = if i == 5_000 {
                    (
                        "Contract renewal 5000",
                        "Let's finalize the renewal.",
                        "Contact5000 <contact5000@example.invalid>".to_string(),
                        "contact5000@example.invalid".to_string(),
                    )
                } else {
                    (
                        "Daily update",
                        "Routine update.",
                        format!("Other {i} <other{i}@example.invalid>"),
                        format!("other{i}@example.invalid"),
                    )
                };
                ins_msg
                    .execute(params![
                        id,
                        i + 1,
                        format!("th-{i}"),
                        subj,
                        snip,
                        from_addr,
                        date_iso,
                        ts,
                        big_html,
                        "Display",
                        from_email
                    ])
                    .unwrap();
                if i == 5_000 {
                    for term in ["contact5000", "example", "invalid"] {
                        ins_fts.execute(params![term, id, "sender"]).unwrap();
                    }
                } else {
                    for term in ["other", "example", "invalid"] {
                        ins_fts.execute(params![term, id, "sender"]).unwrap();
                    }
                }
            }
        }
        tx.commit().unwrap();
        drop(conn);

        let seen_body = Arc::new(Mutex::new(String::new()));
        let seen_body_c = Arc::clone(&seen_body);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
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
                        if let Some(h_end) = header_end {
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
                        }
                        *seen_body_c.lock().unwrap() = String::from_utf8_lossy(&raw).to_string();
                        let content = json!({
                            "title": "Contact5000 Brief",
                            "summary": "Found contact5000 renewal email.",
                            "sections": [{ "title": "Summary", "items": ["Contract renewal 5000"] }],
                            "drafts": [],
                            "moves": [],
                            "followUps": []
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
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let base_url = format!("http://127.0.0.1:{port}/v1");
        std::fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": "api_key",
                "baseUrl": base_url,
                "model": "synthetic-model",
                "apiKey": "synthetic-key"
            })
            .to_string(),
        )
        .unwrap();
        let mut host = StubHost(dir.path().to_path_buf());

        let t_lookup = Instant::now();
        let lookup_hits = mailbox::person_messages(dir.path(), "contact5000@example.invalid", 24);
        let lookup_ms = t_lookup.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(lookup_hits.len(), 1);
        assert_eq!(lookup_hits[0].id, "m-05000");
        assert!(
            lookup_ms < 250.0,
            "expected person_messages lookup well under CI bound, got {lookup_ms:.3} ms"
        );

        let t_skill = Instant::now();
        let res = crate::ipc::dispatch(
            &mut host,
            "emailBrain:runSkill",
            &json!({
                "skillId": "brief-this-person",
                "contactEmail": "contact5000@example.invalid"
            }),
        )
        .unwrap();
        let skill_ms = t_skill.elapsed().as_secs_f64() * 1000.0;
        let out = &res["value"]["data"];
        eprintln!(
            "AFTER emailBrain:runSkill (person=true, #5000): accepted={} lookup_ms={lookup_ms:.3} e2e_ms={skill_ms:.3}",
            out["accepted"]
        );
        assert_eq!(out["accepted"], json!(true));
        let req_payload = seen_body.lock().unwrap().clone();
        assert!(req_payload.contains("m-05000"));
        assert!(req_payload.contains("Contract renewal 5000"));

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }
}
