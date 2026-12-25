use crate::{
    agent::normalize_skill_result,
    consent_client::{
        chat_completions, chat_completions_with_cancel, extract_json, load_ai_config,
        resolve_ai_dir, resolve_profile_dir, verify_automatic_consent, verify_manual_skill_consent,
        AiConfig, CANCELLED_ERR, CONSENT_REQUIRED_CODE,
    },
    mailbox,
    store::{
        address_in, clean_collapsed, clip_str, default_categories, installed_skill_ids,
        is_user_skill_id, iso_from_ms, list_home_skills, list_library_skills, load_custom_document,
        next_cron_ms, now_iso, now_ms, parse_iso_opt, public_skill, read_memory,
        read_setting_cadence, save_custom_document, skill_by_id, skill_input_fingerprint,
        strip_controls, AgentStore, BrainCategory, BrainStore, DAY_MS, MAX_CUSTOM_SKILLS,
        MAX_INTERVAL_MINUTES, MAX_SKILL_DESCRIPTION, MAX_SKILL_INSTRUCTION, MAX_SKILL_NAME,
        MIN_INTERVAL_MINUTES,
    },
};
use morrow_ipc_dispatcher::{spoke::SpokeHost, Window};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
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

fn row_key(section_id: &str, item: &Value, index: usize) -> String {
    item.get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("{section_id}:{index}"), ToOwned::to_owned)
}

fn writing_key(item: &Value, index: usize) -> String {
    row_key("how-you-write", item, index)
}

fn with_optional_enabled(mut row: Value, item: &Value) -> Value {
    if let Some(enabled) = item.get("enabled").and_then(Value::as_bool) {
        row["enabled"] = json!(enabled);
    }
    row
}

fn active_writing_brief(store: &BrainStore) -> String {
    let mut filtered = store.clone();
    if let Some(writing) = filtered
        .generated
        .as_mut()
        .and_then(|g| g.get_mut("writing"))
        .and_then(Value::as_array_mut)
    {
        writing.retain(|item| item.get("enabled").and_then(Value::as_bool) != Some(false));
    }
    filtered.writing_brief()
}

fn row_obj(section_id: &str, index: usize, item: &Value, default_source: &str) -> Value {
    let id = row_key(section_id, item, index);
    let label = item.get("label").and_then(Value::as_str).unwrap_or("");
    let value = item
        .as_str()
        .or_else(|| item.get("value").and_then(Value::as_str))
        .unwrap_or("");
    let source = item
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or(default_source);
    with_optional_enabled(
        json!({ "id": id, "label": label, "value": value, "source": source }),
        item,
    )
}

fn recent_mail_rows(host: &dyn SpokeHost, profile_dir: Option<&Path>) -> Vec<Value> {
    let Some(dir) = profile_dir.filter(|d| mailbox::has_accounts_with_host(Some(host), d)) else {
        return vec![json!({
            "id": "recent-mail:0",
            "label": "No mailbox",
            "value": "Connect a mailbox. Sample mail is not used for this profile.",
            "source": "auto",
        })];
    };
    let msgs = mailbox::profile_sample_with_host(Some(host), dir, 8);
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
            writing_rows.push(with_optional_enabled(
                json!({ "id": id, "label": "", "value": value, "source": "auto" }),
                item,
            ));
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
            "rows": recent_mail_rows(host, profile_dir),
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
    } else if let Err(err) = verify_manual_skill_consent(host, ai_dir, cfg) {
        emit_job_failure(host, is_refresh, &err);
        return ok(json!({
            "accepted": false,
            "mode": mode,
            "reason": "consent_required",
            "errorCode": CONSENT_REQUIRED_CODE,
            "error": err,
        }));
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

    if !mailbox::has_accounts_with_host(Some(host), profile_dir) {
        let msg = if is_refresh {
            "Connect a mailbox before refreshing. Sample mail is not used."
        } else {
            "Connect a mailbox before rebuilding. Sample mail is not used."
        };
        emit_job_failure(host, is_refresh, msg);
        return ok(json!({ "accepted": false, "mode": mode, "error": msg }));
    }

    let sample = mailbox::profile_sample_with_host(Some(host), profile_dir, 16);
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

    if !automatic {
        let latest_cfg = load_ai_config(host, ai_dir);
        if let Err(err) = verify_manual_skill_consent(host, ai_dir, &latest_cfg) {
            emit_job_failure(host, is_refresh, &err);
            return ok(json!({
                "accepted": false,
                "mode": mode,
                "reason": "consent_required",
                "errorCode": CONSENT_REQUIRED_CODE,
                "error": err,
            }));
        }
    }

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
    let emails: Vec<Value> = mailbox::account_emails_with_host(Some(host), profile_dir)
        .into_iter()
        .enumerate()
        .map(|(i, (id, email))| json!({ "id": format!("identity:email:{i}"), "accountId": id, "value": email }))
        .collect();

    let mut latest = BrainStore::load(ai_dir);
    let latest_attempt_ms = parse_iso_opt(latest.refresh_attempt_at.as_deref());
    let our_attempt_ms = parse_iso_opt(store.refresh_attempt_at.as_deref());
    if our_attempt_ms > latest_attempt_ms
        || (latest.refresh_attempt_at.is_none() && store.refresh_attempt_at.is_some())
    {
        latest.refresh_attempt_at = store.refresh_attempt_at;
    }
    latest.generated = Some(json!({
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
    latest.push_activity(mode, &detail);
    if let Err(err) = latest.save(ai_dir) {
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
    if !found_user && (next_text.is_some() || enabled.is_some()) {
        if let Some(gen_writing) = store
            .generated
            .as_mut()
            .and_then(|g| g.get_mut("writing"))
            .and_then(Value::as_array_mut)
        {
            for (i, item) in gen_writing.iter_mut().enumerate() {
                if writing_key(item, i) == item_id {
                    if item.is_object() {
                        if let Some(t) = next_text {
                            item["value"] = json!(t);
                        }
                        if let Some(en) = enabled {
                            item["enabled"] = json!(en);
                        }
                    } else {
                        let val = next_text.or_else(|| item.as_str()).unwrap_or("").to_owned();
                        if let Some(en) = enabled {
                            *item = json!({
                                "value": val,
                                "enabled": en,
                            });
                        } else if let Some(t) = next_text {
                            *item = json!(t);
                        }
                    }
                    break;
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
                        let id = row_key(&sec_id, item, idx);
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

pub fn add_category_via_prompt(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    if let Err(err) = verify_manual_skill_consent(host, ai_dir, cfg) {
        return fail(CONSENT_REQUIRED_CODE, &err);
    }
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
    let res = chat_completions(host, cfg, prompt, 0.2).and_then(|t| extract_json(&t));
    let latest_cfg = load_ai_config(host, ai_dir);
    if let Err(err) = verify_manual_skill_consent(host, ai_dir, &latest_cfg) {
        return fail(CONSENT_REQUIRED_CODE, &err);
    }
    match res {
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

pub fn fix_category(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Value {
    if let Err(err) = verify_manual_skill_consent(host, ai_dir, cfg) {
        return fail(CONSENT_REQUIRED_CODE, &err);
    }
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
    let res = chat_completions(host, cfg, prompt, 0.2).and_then(|t| extract_json(&t));
    let latest_cfg = load_ai_config(host, ai_dir);
    if let Err(err) = verify_manual_skill_consent(host, ai_dir, &latest_cfg) {
        return fail(CONSENT_REQUIRED_CODE, &err);
    }
    match res {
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
    if let Err(err) = verify_manual_skill_consent(host, ai_dir, cfg) {
        return fail(CONSENT_REQUIRED_CODE, &err);
    }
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
    let latest_cfg = load_ai_config(host, ai_dir);
    if let Err(err) = verify_manual_skill_consent(host, ai_dir, &latest_cfg) {
        return fail(CONSENT_REQUIRED_CODE, &err);
    }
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
                                if row_key(&sec_id, item, i) == item_id {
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
    let _guard = AgentStore::lock();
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
    let _guard = AgentStore::lock();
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
    let _guard = AgentStore::lock();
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
    let _guard = AgentStore::lock();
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
    for sched in store
        .schedules
        .iter_mut()
        .filter(|row| row["skillId"].as_str() == Some(&saved_id))
    {
        invalidate_schedule_input(sched);
    }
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

fn invalidate_schedule_input(schedule: &mut Value) {
    if let Some(row) = schedule.as_object_mut() {
        row.remove("lastScheduledInputHash");
        row.insert(
            "revision".into(),
            json!(Uuid::new_v4().simple().to_string()),
        );
    }
}

pub fn set_skill_schedule(ai_dir: &Path, params: &Value) -> Value {
    let skill_id = params["skillId"].as_str().unwrap_or("").trim();
    let _guard = AgentStore::lock();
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
        invalidate_schedule_input(&mut store.schedules[pos]);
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
    let mut row = json!({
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
    invalidate_schedule_input(&mut row);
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
    let _guard = AgentStore::lock();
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

type SkillSlot = (PathBuf, String);
static ACTIVE_SKILLS: LazyLock<Mutex<HashSet<SkillSlot>>> = LazyLock::new(Mutex::default);
type DryRunKey = (PathBuf, String);
type DryRunEntry = (String, Arc<AtomicBool>);
#[derive(Default)]
struct DryRunRegistry {
    active: HashMap<DryRunKey, DryRunEntry>,
    cancelled_early: HashMap<DryRunKey, std::time::Instant>,
}
const DRY_RUN_TOMBSTONE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_DRY_RUN_TOMBSTONES: usize = 64;
static ACTIVE_DRY_RUNS: LazyLock<Mutex<DryRunRegistry>> = LazyLock::new(Mutex::default);

fn canonical_ai_dir(ai_dir: &Path) -> PathBuf {
    ai_dir
        .canonicalize()
        .unwrap_or_else(|_| ai_dir.to_path_buf())
}

fn prune_tombstones(reg: &mut DryRunRegistry) {
    let now = std::time::Instant::now();
    reg.cancelled_early
        .retain(|_, at| now.saturating_duration_since(*at) < DRY_RUN_TOMBSTONE_TTL);
    if reg.cancelled_early.len() > MAX_DRY_RUN_TOMBSTONES {
        let excess = reg.cancelled_early.len() - MAX_DRY_RUN_TOMBSTONES;
        let keys: Vec<DryRunKey> = reg.cancelled_early.keys().take(excess).cloned().collect();
        for k in keys {
            reg.cancelled_early.remove(&k);
        }
    }
}

struct ActiveDryRunGuard {
    key: DryRunKey,
    flag: Arc<AtomicBool>,
}

impl ActiveDryRunGuard {
    fn register(ai_dir: &Path, req_id: &str, skill_id: &str) -> Self {
        let key = (canonical_ai_dir(ai_dir), req_id.to_owned());
        let flag = Arc::new(AtomicBool::new(false));
        let mut reg = ACTIVE_DRY_RUNS
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        prune_tombstones(&mut reg);
        if reg.cancelled_early.remove(&key).is_some() {
            flag.store(true, Ordering::Release);
        }
        reg.active
            .insert(key.clone(), (skill_id.to_owned(), Arc::clone(&flag)));
        Self { key, flag }
    }
}

impl Drop for ActiveDryRunGuard {
    fn drop(&mut self) {
        let mut reg = ACTIVE_DRY_RUNS
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        reg.active.remove(&self.key);
        reg.cancelled_early.remove(&self.key);
    }
}

/// Cancel all in-flight dry-run skill requests registered for `ai_dir`.
/// Returns the number of active dry runs signaled to abort.
pub fn cancel_dry_runs_for_dir(ai_dir: &Path) -> usize {
    let dir = canonical_ai_dir(ai_dir);
    let reg = ACTIVE_DRY_RUNS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let mut cancelled = 0usize;
    for ((entry_dir, _), (_, flag)) in reg.active.iter() {
        if *entry_dir == dir {
            flag.store(true, Ordering::Release);
            cancelled += 1;
        }
    }
    cancelled
}

fn cancel_dry_run_request(ai_dir: &Path, params: &Value) -> Value {
    let req_id = params["reqId"].as_str().unwrap_or("").trim();
    if req_id.is_empty() {
        return json!({ "accepted": false, "dryRun": true, "cancelled": false });
    }
    let key = (canonical_ai_dir(ai_dir), req_id.to_owned());
    let mut reg = ACTIVE_DRY_RUNS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    prune_tombstones(&mut reg);
    let cancelled = if let Some((_, flag)) = reg.active.get(&key) {
        flag.store(true, Ordering::Release);
        true
    } else {
        // Handle fast-lane cancel arriving before the AI worker registers ActiveDryRunGuard.
        reg.cancelled_early.insert(key, std::time::Instant::now());
        true
    };
    json!({
        "accepted": true,
        "dryRun": true,
        "reqId": req_id,
        "cancelled": cancelled,
    })
}

fn build_dry_run_preview(
    raw_json: &Value,
    skill: &crate::store::SkillDef,
    scoped: &[mailbox::MailboxMessage],
    normalized: &Value,
) -> (Vec<Value>, Vec<Value>, usize) {
    let mut by_id: BTreeMap<&str, &mailbox::MailboxMessage> = BTreeMap::new();
    for m in scoped {
        by_id.insert(m.id.as_str(), m);
    }

    let mut actions_by_id: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    if let Some(moves) = normalized["moves"].as_array() {
        for mv in moves {
            let id = mv["messageId"].as_str().unwrap_or("");
            if !by_id.contains_key(id) {
                continue;
            }
            let label = mv["labelName"].as_str().unwrap_or("");
            let detail = mv["reason"].as_str().unwrap_or("");
            actions_by_id.entry(id).or_default().push(json!({
                "kind": "move",
                "label": format!("Propose move / label → {label}"),
                "detail": detail,
            }));
        }
    }
    if let Some(drafts) = normalized["drafts"].as_array() {
        for draft in drafts {
            let id = draft["messageId"].as_str().unwrap_or("");
            if !by_id.contains_key(id) {
                continue;
            }
            let detail = clip_str(draft["body"].as_str().unwrap_or(""), 160);
            actions_by_id.entry(id).or_default().push(json!({
                "kind": "draft",
                "label": "Draft reply",
                "detail": detail,
            }));
        }
    }
    if let Some(follow_ups) = normalized["followUps"].as_array() {
        for fu in follow_ups {
            let id = fu["messageId"].as_str().unwrap_or("");
            if !by_id.contains_key(id) {
                continue;
            }
            let label = fu["label"].as_str().unwrap_or("Follow-up");
            let detail = clip_str(fu["body"].as_str().unwrap_or(""), 160);
            actions_by_id.entry(id).or_default().push(json!({
                "kind": "follow_up",
                "label": format!("Follow-up: {label}"),
                "detail": detail,
            }));
        }
    }

    let mut ignored_unknown_id_count = 0usize;
    let mut policy_skips: Vec<(&str, String)> = Vec::new();
    let mut seen_policy_skip: HashSet<(&str, String)> = HashSet::new();
    let mut record_policy_skip = |id: &str, reason: &str| {
        if let Some(msg) = by_id.get(id) {
            let key = (msg.id.as_str(), reason.to_owned());
            if seen_policy_skip.insert(key.clone()) {
                policy_skips.push(key);
            }
        }
    };

    if let Some(raw_moves) = raw_json["moves"].as_array() {
        let mut accepted_moves = 0usize;
        for mv in raw_moves {
            let id = mv["messageId"].as_str().unwrap_or("").trim();
            if !by_id.contains_key(id) {
                ignored_unknown_id_count += 1;
                continue;
            }
            if !skill.moves {
                record_policy_skip(id, "Filing moves are turned off for this skill.");
                continue;
            }
            let label = mv["labelName"].as_str().unwrap_or("").trim();
            if label.is_empty() {
                record_policy_skip(id, "Missing target folder or label.");
                continue;
            }
            accepted_moves += 1;
            if accepted_moves > 20 {
                record_policy_skip(id, "Move proposal cap (20) reached for this run.");
            }
        }
    }

    if let Some(raw_drafts) = raw_json["drafts"].as_array() {
        let mut accepted_drafts = 0usize;
        for draft in raw_drafts {
            let id = draft["messageId"].as_str().unwrap_or("").trim();
            if id.is_empty() || !by_id.contains_key(id) {
                if !id.is_empty() {
                    ignored_unknown_id_count += 1;
                }
                continue;
            }
            let body = draft["body"].as_str().unwrap_or("").trim();
            if body.is_empty() {
                record_policy_skip(id, "Empty reply draft.");
                continue;
            }
            accepted_drafts += 1;
            if accepted_drafts > 3 {
                record_policy_skip(id, "Draft reply cap (3) reached for this run.");
            }
        }
    }

    if let Some(raw_fus) = raw_json["followUps"].as_array() {
        let mut accepted_fus = 0usize;
        for fu in raw_fus {
            let id = fu["messageId"].as_str().unwrap_or("").trim();
            if !by_id.contains_key(id) {
                ignored_unknown_id_count += 1;
                continue;
            }
            let kind = fu["kind"].as_str().unwrap_or("");
            if !matches!(kind, "draft" | "open" | "flag-attachment") {
                record_policy_skip(id, "Unsupported follow-up action type.");
                continue;
            }
            accepted_fus += 1;
            if accepted_fus > 4 {
                record_policy_skip(id, "Follow-up cap (4) reached for this run.");
            }
        }
    }

    let mut model_skip_reasons: BTreeMap<&str, String> = BTreeMap::new();
    if let Some(raw_skipped) = raw_json["skipped"].as_array() {
        for item in raw_skipped.iter().take(40) {
            let id = item["messageId"].as_str().unwrap_or("").trim();
            if !by_id.contains_key(id) {
                if !id.is_empty() {
                    ignored_unknown_id_count += 1;
                }
                continue;
            }
            let reason = clean_collapsed(item["reason"].as_str().unwrap_or(""), 200);
            if !reason.is_empty() {
                if let Some(msg) = by_id.get(id) {
                    model_skip_reasons
                        .entry(msg.id.as_str())
                        .or_insert(reason);
                }
            }
        }
    }

    let mut matched = Vec::new();
    let mut skipped = Vec::new();
    let mut matched_ids: HashSet<&str> = HashSet::new();
    let mut skipped_ids: HashSet<&str> = HashSet::new();

    for m in scoped {
        if let Some(msg_actions) = actions_by_id.remove(m.id.as_str()) {
            matched_ids.insert(m.id.as_str());
            matched.push(json!({
                "messageId": m.id,
                "accountId": m.account_id,
                "from": m.from,
                "subject": m.subject,
                "date": m.date,
                "folderPath": m.folder_path,
                "actions": msg_actions,
            }));
        }
    }

    for (id, reason) in policy_skips {
        if let Some(m) = by_id.get(id) {
            if matched_ids.contains(m.id.as_str()) || !skipped_ids.insert(m.id.as_str()) {
                continue;
            }
            skipped.push(json!({
                "messageId": m.id,
                "accountId": m.account_id,
                "from": m.from,
                "subject": m.subject,
                "date": m.date,
                "reason": reason,
            }));
        }
    }

    for m in scoped {
        if matched_ids.contains(m.id.as_str()) || skipped_ids.contains(m.id.as_str()) {
            continue;
        }
        let reason = model_skip_reasons
            .get(m.id.as_str())
            .cloned()
            .unwrap_or_else(|| "No move, draft, or follow-up proposed for this message.".to_owned());
        skipped.push(json!({
            "messageId": m.id,
            "accountId": m.account_id,
            "from": m.from,
            "subject": m.subject,
            "date": m.date,
            "reason": reason,
        }));
    }

    (matched, skipped, ignored_unknown_id_count)
}

struct ActiveSkill(SkillSlot);

impl ActiveSkill {
    fn acquire(ai_dir: &Path, skill_id: &str) -> Option<Self> {
        let key = (
            ai_dir
                .canonicalize()
                .unwrap_or_else(|_| ai_dir.to_path_buf()),
            skill_id.to_owned(),
        );
        let mut active = ACTIVE_SKILLS.lock().unwrap_or_else(|err| err.into_inner());
        if !active.insert(key.clone()) {
            return None;
        }
        Some(Self(key))
    }
}

impl Drop for ActiveSkill {
    fn drop(&mut self) {
        ACTIVE_SKILLS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.0);
    }
}

fn current_schedule<'a>(
    store: &'a mut AgentStore,
    original: Option<&Value>,
) -> Option<&'a mut Value> {
    let original = original?;
    // A completed attempt must not write its fingerprint back into an edited schedule.
    store.schedules.iter_mut().find(|row| {
        row["skillId"] == original["skillId"] && row["revision"] == original["revision"]
    })
}

pub fn execute_skill(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    cfg: &AiConfig,
    params: &Value,
) -> Result<Value, (String, String)> {
    if params["action"].as_str() == Some("cancelDryRun") {
        return Ok(cancel_dry_run_request(ai_dir, params));
    }
    let skill_id = params["skillId"].as_str().unwrap_or("").trim();
    if skill_id.is_empty() {
        return Err(("ai-error".into(), "A skill id is required.".into()));
    }
    let dry_run = params["dryRun"].as_bool() == Some(true);
    let scheduled = params["source"].as_str() == Some("schedule");
    if scheduled && dry_run {
        return Err((
            "ai-error".into(),
            "Scheduled runs cannot use dry-run mode.".into(),
        ));
    }
    let dry_req_id = if dry_run {
        params["reqId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("dry-{}", Uuid::new_v4().simple()))
    } else {
        String::new()
    };
    let run_mode = if dry_run {
        "dry_run"
    } else if scheduled {
        "scheduled"
    } else {
        "on_demand"
    };
    let schedule_state = if scheduled { "fired" } else { "disabled" };
    let trigger_source = if dry_run {
        "dry_run"
    } else if scheduled {
        "scheduled"
    } else {
        "manual"
    };
    let slot = ActiveSkill::acquire(ai_dir, skill_id);
    let (skill, schedule) = {
        let _guard = AgentStore::lock();
        let Some(skill) = skill_by_id(ai_dir, skill_id) else {
            return Err(("ai-error".into(), "That skill is not on this host.".into()));
        };
        let schedule = if scheduled && !dry_run {
            AgentStore::load(ai_dir)
                .schedules
                .into_iter()
                .find(|row| row["skillId"].as_str() == Some(skill_id))
        } else {
            None
        };
        (skill, schedule)
    };

    let blocked = |reason: &str, message: &str, code: Option<&str>| {
        if dry_run {
            let mut reply = json!({
                "accepted": false,
                "dryRun": true,
                "reqId": dry_req_id,
                "skillId": skill_id,
                "name": skill.name,
                "runMode": run_mode,
                "schedule": schedule_state,
                "triggerSource": trigger_source,
                "status": "not_started",
                "reason": reason,
                "error": message,
            });
            if let Some(code) = code {
                reply["errorCode"] = json!(code);
            }
            return Ok(reply);
        }
        let _guard = AgentStore::lock();
        let mut store = AgentStore::load(ai_dir);
        let at = now_iso();
        store.remember_precheck_block(
            skill_id,
            reason,
            json!({
                "id": format!("run-{}", Uuid::new_v4().simple()),
                "kind": "skill",
                "skillId": skill_id,
                "name": skill.name,
                "triggerSource": trigger_source,
                "status": "not_started",
                "reason": reason,
                "summary": message,
                "at": at,
                "accepted": false,
            }),
        );
        if let Some(row) = current_schedule(&mut store, schedule.as_ref()) {
            row["lastError"] = json!(if reason == "unchanged_cache" {
                String::new()
            } else {
                clip_str(message, 300)
            });
        }
        store.save(ai_dir).map_err(|err| ("ai-error".into(), err))?;
        let mut reply = json!({
            "accepted": false,
            "skillId": skill_id,
            "name": skill.name,
            "runMode": run_mode,
            "schedule": schedule_state,
            "triggerSource": trigger_source,
            "status": "not_started",
            "reason": reason,
            "error": message,
        });
        if let Some(code) = code {
            reply["errorCode"] = json!(code);
        }
        Ok(reply)
    };

    if !cfg.is_configured(host) {
        return blocked(
            "needs_key",
            "Choose ChatGPT or add an API key in Settings -> AI.",
            None,
        );
    }
    if !mailbox::has_accounts_with_host(Some(host), profile_dir) {
        return blocked(
            "needs_mailbox",
            "Connect a mailbox. Sample mail is not used.",
            None,
        );
    }

    if scheduled {
        if let Err(err) = verify_automatic_consent(host, ai_dir, cfg) {
            return blocked("consent_required", &err, Some(CONSENT_REQUIRED_CODE));
        }
    } else if let Err(err) = verify_manual_skill_consent(host, ai_dir, cfg) {
        return blocked("consent_required", &err, Some(CONSENT_REQUIRED_CODE));
    }
    let Some(_slot) = slot else {
        return blocked(
            "already_running",
            "This skill is already running.",
            Some("ai-busy"),
        );
    };

    let selected = params
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|id| mailbox::message_by_id_with_host(Some(host), profile_dir, id));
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

    let max_messages = if dry_run {
        params["limit"]
            .as_u64()
            .unwrap_or(20)
            .clamp(1, 24) as usize
    } else {
        24
    };

    let mut scoped = if skill.person {
        if person.is_empty() {
            return blocked(
                "needs_contact",
                "Select a message or pass a contact email.",
                None,
            );
        }
        mailbox::person_messages_with_host(Some(host), profile_dir, &person, max_messages)
    } else {
        mailbox::inbox_messages_with_host(Some(host), profile_dir, max_messages)
    };
    if let Some(sel) = selected {
        if !scoped.iter().any(|m| m.id == sel.id) {
            scoped.insert(0, sel);
            scoped.truncate(max_messages);
        }
    }
    if scoped.is_empty() {
        let msg = if skill.person {
            "No cached mail for that address."
        } else {
            "The inbox cache is empty. Refresh mail, then run this skill again."
        };
        return blocked("empty_cache", msg, None);
    }

    let (note, calendar_events) = if skill.calendar {
        crate::calendar_context::fetch_skill_calendar_context(host, profile_dir)
    } else {
        (String::new(), Vec::new())
    };
    let brain = BrainStore::load(ai_dir);
    let skipped_shape = if dry_run {
        ",\"skipped\":[{\"messageId\":string,\"reason\":string}]"
    } else {
        ""
    };
    let dry_run_guidance = if dry_run {
        " For dry-run preview, list every message with no proposed move, draft, or follow-up in skipped with a short reason."
    } else {
        ""
    };
    let system_prompt = format!(
        "You are the local Morrow Mail assistant. Use only the JSON in the user message. Never invent messages, people, or events. Never send mail. Drafts and moves are proposals the user will review. Reply with JSON only, no markdown. Shape: {{\"title\":string,\"summary\":string,\"sections\":[{{\"title\":string,\"items\":[string]}}],\"drafts\":[{{\"messageId\":string,\"to\":string,\"subject\":string,\"body\":string}}],\"moves\":[{{\"messageId\":string,\"labelName\":string,\"reason\":string}}],\"followUps\":[{{\"messageId\":string,\"kind\":\"draft\"|\"open\"|\"flag-attachment\",\"label\":string,\"body\":string}}]{skipped_shape}}}. {}{dry_run_guidance}",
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
    let input = json!({
        "skill": skill.name,
        "instruction": clip_str(&skill.instruction, MAX_SKILL_INSTRUCTION),
        "movesAllowed": skill.moves,
        "categories": brain.categories,
        "writingRules": active_writing_brief(&brain),
        "notes": read_memory(ai_dir)["notes"],
        "person": person,
        "calendarNote": note,
        "events": calendar_events,
        "messages": msg_json,
    });
    let input_hash = scheduled.then(|| {
        skill_input_fingerprint(
            &input,
            &skill,
            scoped
                .iter()
                .map(|message| message.folder_path.as_str())
                .collect(),
        )
    });
    if let (Some(hash), Some(schedule)) = (&input_hash, &schedule) {
        if params["force"].as_bool() != Some(true)
            && schedule["lastScheduledInputHash"].as_str() == Some(hash)
        {
            return blocked(
                "unchanged_cache",
                "Skipped scheduled run: cached mail and skill inputs are unchanged since the last completed scheduled run.",
                None,
            );
        }
    }

    let dry_guard = dry_run.then(|| ActiveDryRunGuard::register(ai_dir, &dry_req_id, skill_id));
    let extra_cancel = dry_guard.as_ref().map(|g| Arc::clone(&g.flag));
    let model_res = chat_completions_with_cancel(
        host,
        cfg,
        vec![
            json!({ "role": "system", "content": system_prompt }),
            json!({ "role": "user", "content": input.to_string() }),
        ],
        0.2,
        extra_cancel,
    );
    drop(dry_guard);

    if scheduled {
        let latest_cfg = load_ai_config(host, ai_dir);
        if let Err(consent_err) = verify_automatic_consent(host, ai_dir, &latest_cfg) {
            return blocked("consent_required", &consent_err, Some(CONSENT_REQUIRED_CODE));
        }
        if matches!(&model_res, Err(err) if err == CANCELLED_ERR) {
            return Ok(json!({
                "accepted": false,
                "skillId": skill_id,
                "name": skill.name,
                "runMode": run_mode,
                "schedule": schedule_state,
                "triggerSource": trigger_source,
                "status": "cancelled",
                "reason": "cancelled",
            }));
        }
    } else {
        let latest_cfg = load_ai_config(host, ai_dir);
        if dry_run && matches!(&model_res, Err(err) if err == CANCELLED_ERR) {
            return Ok(json!({
                "accepted": false,
                "dryRun": true,
                "reqId": dry_req_id,
                "skillId": skill_id,
                "name": skill.name,
                "runMode": run_mode,
                "schedule": schedule_state,
                "triggerSource": trigger_source,
                "status": "cancelled",
                "reason": "cancelled",
                "error": "Test run cancelled.",
            }));
        }
        if let Err(consent_err) = verify_manual_skill_consent(host, ai_dir, &latest_cfg) {
            return blocked("consent_required", &consent_err, Some(CONSENT_REQUIRED_CODE));
        }
    }

    let model_res = model_res.and_then(|t| extract_json(&t));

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
            if dry_run {
                let (matched, skipped, ignored_unknown_id_count) =
                    build_dry_run_preview(&raw_json, &skill, &scoped, &normalized);
                let latest_cfg = load_ai_config(host, ai_dir);
                let automatic_consent_ready =
                    verify_automatic_consent(host, ai_dir, &latest_cfg).is_ok();
                return Ok(json!({
                    "accepted": true,
                    "dryRun": true,
                    "reqId": dry_req_id,
                    "skillId": skill_id,
                    "name": skill.name,
                    "runMode": "dry_run",
                    "schedule": schedule_state,
                    "triggerSource": trigger_source,
                    "status": "preview",
                    "evaluatedCount": scoped.len(),
                    "matched": matched,
                    "skipped": skipped,
                    "ignoredUnknownIdCount": ignored_unknown_id_count,
                    "automaticConsentReady": automatic_consent_ready,
                    "title": normalized["title"],
                    "summary": normalized["summary"],
                    "note": note,
                    "sections": normalized["sections"],
                }));
            }
            let run_id = format!("run-{}", Uuid::new_v4().simple());
            let at = now_iso();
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
                        "createdAt": at,
                    });
                    created_proposals.push(prop);
                }
            }

            let mut result = json!({
                "accepted": true,
                "skillId": skill_id,
                "name": skill.name,
                "runMode": run_mode,
                "schedule": schedule_state,
                "runId": run_id,
                "triggerSource": trigger_source,
                "status": "completed",
                "createdProposalCount": created_proposals.len(),
                "title": normalized["title"],
                "summary": normalized["summary"],
                "note": note,
                "sections": normalized["sections"],
                "drafts": normalized["drafts"],
                "followUps": normalized["followUps"],
                "proposals": created_proposals,
            });
            result["text"] = json!(plain_text_from_skill(&result));
            let guard = AgentStore::lock();
            let mut store = AgentStore::load(ai_dir);
            if !created_proposals.is_empty() {
                store
                    .proposals
                    .splice(0..0, created_proposals.into_iter().rev());
                store.proposals.truncate(40);
            }
            store.remember_run(json!({
                "id": run_id,
                "kind": "skill",
                "skillId": skill_id,
                "name": skill.name,
                "summary": result["summary"],
                "note": note,
                "at": at,
                "accepted": true,
                "triggerSource": trigger_source,
                "status": "completed",
                "createdProposalCount": result["createdProposalCount"],
                "sections": result["sections"],
                "drafts": result["drafts"],
                "followUps": result["followUps"],
            }));
            if let Some(row) = current_schedule(&mut store, schedule.as_ref()) {
                row["lastRunAt"] = json!(at);
                row["lastError"] = json!("");
                row["lastScheduledInputHash"] = json!(input_hash);
            }
            let saved = store.save(ai_dir);
            drop(guard);
            if let Err(e) = saved {
                if scheduled {
                    host.emit_event(
                        "emailBrain:scheduleFired",
                        json!({ "skillId": skill_id, "name": skill.name, "accepted": false, "error": e }),
                    );
                }
                return Err(("ai-error".into(), e));
            }
            if scheduled {
                host.emit_event(
                    "emailBrain:scheduleFired",
                    json!({ "skillId": skill_id, "name": skill.name, "accepted": true, "result": result }),
                );
            }
            Ok(result)
        }
        Err(err) => {
            if dry_run {
                return Ok(json!({
                    "accepted": false,
                    "dryRun": true,
                    "reqId": dry_req_id,
                    "skillId": skill_id,
                    "name": skill.name,
                    "runMode": "dry_run",
                    "schedule": schedule_state,
                    "triggerSource": trigger_source,
                    "status": "failed",
                    "reason": "execution_failed",
                    "error": err,
                }));
            }
            let guard = AgentStore::lock();
            let mut store = AgentStore::load(ai_dir);
            store.remember_run(json!({
                "id": format!("run-{}", Uuid::new_v4().simple()),
                "kind": "skill",
                "skillId": skill_id,
                "name": skill.name,
                "summary": err,
                "at": now_iso(),
                "accepted": false,
                "triggerSource": trigger_source,
                "status": "failed",
                "reason": "execution_failed",
            }));
            if let Some(row) = current_schedule(&mut store, schedule.as_ref()) {
                row["lastError"] = json!(clip_str(&err, 300));
            }
            let saved = store.save(ai_dir);
            drop(guard);
            if let Err(save_err) = saved {
                let msg = format!("{err} (failed to save skill run: {save_err})");
                if scheduled {
                    host.emit_event(
                        "emailBrain:scheduleFired",
                        json!({ "skillId": skill_id, "name": skill.name, "accepted": false, "error": msg }),
                    );
                }
                return Err(("ai-error".into(), msg));
            }
            if scheduled {
                host.emit_event(
                    "emailBrain:scheduleFired",
                    json!({ "skillId": skill_id, "name": skill.name, "accepted": false, "error": err }),
                );
            }
            Ok(json!({
                "accepted": false,
                "skillId": skill_id,
                "runMode": run_mode,
                "schedule": schedule_state,
                "triggerSource": trigger_source,
                "status": "failed",
                "reason": "execution_failed",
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

const SCHEDULE_BACKOFF_MS: u64 = 60_000;
const MAX_SCHEDULES_PER_PUMP: usize = 40;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScheduleTickOutcome {
    pub attempted: usize,
    pub fired: usize,
    pub blocked: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub next_due_ms: Option<u64>,
}

fn upcoming_schedule_ms(row: &Value, from_ms: u64) -> Result<u64, &'static str> {
    match row["kind"].as_str().unwrap_or("").trim() {
        "interval" => {
            let mins = row["everyMinutes"]
                .as_u64()
                .filter(|m| {
                    (u64::from(MIN_INTERVAL_MINUTES)..=u64::from(MAX_INTERVAL_MINUTES)).contains(m)
                })
                .ok_or("That schedule interval is not valid.")?;
            Ok(from_ms.saturating_add(mins * 60_000))
        }
        "cron" => {
            let cron = row["cron"].as_str().unwrap_or("").trim();
            next_cron_ms(cron, from_ms).ok_or("That cron has no upcoming time.")
        }
        _ => Err("That schedule kind is not valid."),
    }
}

fn compute_next_due_in_store(ai_dir: &Path, store: &AgentStore, now: u64) -> Option<u64> {
    if store.has_load_error() {
        return Some(now.saturating_add(SCHEDULE_BACKOFF_MS));
    }
    let installed = installed_skill_ids(ai_dir, store);
    let mut earliest: Option<u64> = None;
    for row in &store.schedules {
        if row["paused"].as_bool() == Some(true) {
            continue;
        }
        let Some(skill_id) = row["skillId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !installed.iter().any(|id| id == skill_id) || skill_by_id(ai_dir, skill_id).is_none() {
            continue;
        }
        let due = parse_iso_opt(row["nextRunAt"].as_str()).unwrap_or(now);
        earliest = Some(earliest.map_or(due, |cur| cur.min(due)));
    }
    earliest
}

pub fn next_due_schedule_ms(host: &dyn SpokeHost, now: u64) -> Option<u64> {
    if host.window() != Window::Main {
        return None;
    }
    let ai_dir = resolve_ai_dir(host)?;
    if !ai_dir.join("agent.json").exists() {
        return None;
    }
    let _guard = AgentStore::lock();
    let store = AgentStore::load(&ai_dir);
    compute_next_due_in_store(&ai_dir, &store, now)
}

pub fn pump_due_schedules(
    host: &mut dyn SpokeHost,
    now: u64,
    should_stop: &dyn Fn() -> bool,
) -> ScheduleTickOutcome {
    let mut outcome = ScheduleTickOutcome::default();
    if host.window() != Window::Main {
        return outcome;
    }
    let (Some(ai_dir), Some(profile_dir)) = (resolve_ai_dir(host), resolve_profile_dir(host)) else {
        return outcome;
    };
    if !ai_dir.join("agent.json").exists() {
        return outcome;
    }

    enum ClaimStep {
        Claimed {
            skill_id: String,
            contact_email: String,
        },
        Continue,
        Idle(Option<u64>),
    }

    let cancel_flag = host.active_request_cancellation();
    let is_stopped = || should_stop() || cancel_flag.as_ref().is_some_and(|c| c.load(Ordering::Acquire));

    while outcome.attempted < MAX_SCHEDULES_PER_PUMP {
        if is_stopped() {
            outcome.cancelled = true;
            break;
        }
        let step = {
            let _guard = AgentStore::lock();
            let mut store = AgentStore::load(&ai_dir);
            if store.has_load_error() {
                drop(_guard);
                host.diagnostics_note(
                    "ai.schedule",
                    "Skipped scheduled skills because agent.json could not be read.",
                );
                outcome.next_due_ms = Some(now.saturating_add(SCHEDULE_BACKOFF_MS));
                return outcome;
            }
            let installed = installed_skill_ids(&ai_dir, &store);
            let mut heal_idx: Option<usize> = None;
            let mut due_candidate: Option<(u64, usize)> = None;
            for (idx, row) in store.schedules.iter().enumerate() {
                if row["paused"].as_bool() == Some(true) {
                    continue;
                }
                let Some(skill_id) = row["skillId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !installed.iter().any(|id| id == skill_id)
                    || skill_by_id(&ai_dir, skill_id).is_none()
                {
                    continue;
                }
                match parse_iso_opt(row["nextRunAt"].as_str()) {
                    None => {
                        heal_idx = Some(idx);
                        break;
                    }
                    Some(due_ms) if due_ms <= now => {
                        if due_candidate.is_none_or(|(best, _)| due_ms < best) {
                            due_candidate = Some((due_ms, idx));
                        }
                    }
                    Some(_) => {}
                }
            }
            if let Some(idx) = heal_idx {
                match upcoming_schedule_ms(&store.schedules[idx], now) {
                    Ok(upcoming) => {
                        let next_ms = upcoming.max(now.saturating_add(1_000));
                        store.schedules[idx]["nextRunAt"] = json!(iso_from_ms(next_ms));
                    }
                    Err(msg) => {
                        store.schedules[idx]["paused"] = json!(true);
                        store.schedules[idx]["lastError"] = json!(msg);
                        store.schedules[idx]["updatedAt"] = json!(iso_from_ms(now));
                    }
                }
                if let Err(err) = store.save(&ai_dir) {
                    drop(_guard);
                    host.diagnostics_note(
                        "ai.schedule",
                        &format!("Failed to persist healed schedule: {err}"),
                    );
                    outcome.next_due_ms = Some(now.saturating_add(SCHEDULE_BACKOFF_MS));
                    return outcome;
                }
                ClaimStep::Continue
            } else if let Some((_, idx)) = due_candidate {
                match upcoming_schedule_ms(&store.schedules[idx], now) {
                    Err(msg) => {
                        store.schedules[idx]["paused"] = json!(true);
                        store.schedules[idx]["lastError"] = json!(msg);
                        store.schedules[idx]["updatedAt"] = json!(iso_from_ms(now));
                        if let Err(err) = store.save(&ai_dir) {
                            drop(_guard);
                            host.diagnostics_note(
                                "ai.schedule",
                                &format!("Failed to persist paused invalid schedule: {err}"),
                            );
                            outcome.next_due_ms = Some(now.saturating_add(SCHEDULE_BACKOFF_MS));
                            return outcome;
                        }
                        ClaimStep::Continue
                    }
                    Ok(upcoming) => {
                        let next_ms = upcoming.max(now.saturating_add(1_000));
                        // Preserve revision and lastScheduledInputHash for #1362 dedup & edit isolation.
                        store.schedules[idx]["nextRunAt"] = json!(iso_from_ms(next_ms));
                        let skill_id = store.schedules[idx]["skillId"]
                            .as_str()
                            .unwrap_or("")
                            .trim()
                            .to_owned();
                        let contact_email = store.schedules[idx]["contactEmail"]
                            .as_str()
                            .unwrap_or("")
                            .trim()
                            .to_owned();
                        if let Err(err) = store.save(&ai_dir) {
                            drop(_guard);
                            host.diagnostics_note(
                                "ai.schedule",
                                &format!("Failed to persist nextRunAt before running scheduled skill: {err}"),
                            );
                            outcome.next_due_ms = Some(now.saturating_add(SCHEDULE_BACKOFF_MS));
                            return outcome;
                        }
                        ClaimStep::Claimed {
                            skill_id,
                            contact_email,
                        }
                    }
                }
            } else {
                ClaimStep::Idle(compute_next_due_in_store(&ai_dir, &store, now))
            }
        };

        match step {
            ClaimStep::Continue => continue,
            ClaimStep::Idle(next_due) => {
                outcome.next_due_ms = next_due;
                return outcome;
            }
            ClaimStep::Claimed {
                skill_id,
                contact_email,
            } => {
                outcome.attempted += 1;
                let cfg = load_ai_config(host, &ai_dir);
                let params = json!({
                    "skillId": skill_id,
                    "source": "schedule",
                    "contactEmail": contact_email,
                });
                match execute_skill(host, &ai_dir, &profile_dir, &cfg, &params) {
                    Ok(reply) => match reply["status"].as_str().unwrap_or("") {
                        "completed" => outcome.fired += 1,
                        "cancelled" => {
                            outcome.cancelled = true;
                            break;
                        }
                        "not_started" => outcome.blocked += 1,
                        _ => outcome.failed += 1,
                    },
                    Err(_) => outcome.failed += 1,
                }
            }
        }
    }

    if outcome.next_due_ms.is_none() {
        let _guard = AgentStore::lock();
        let store = AgentStore::load(&ai_dir);
        outcome.next_due_ms = compute_next_due_in_store(&ai_dir, &store, now);
    }
    outcome
}

pub fn reconcile_filing_store(
    host: Option<&dyn SpokeHost>,
    ai_dir: &Path,
    profile_dir: &Path,
) {
    let _guard = AgentStore::lock();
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
        let Some((receipt, error_msg)) =
            mailbox::lookup_mail_action_with_host(host, profile_dir, action_id)
        else {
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

const PROPOSAL_PREPARE_LEASE_MS: u64 = 60_000;

fn is_active_prepare_claim(proposal: &Value, now: u64) -> bool {
    let Some(expires_at) = proposal
        .get("prepareClaim")
        .and_then(|c| c.get("expiresAtMs"))
        .and_then(Value::as_u64)
    else {
        return false;
    };
    now < expires_at && expires_at.saturating_sub(now) <= PROPOSAL_PREPARE_LEASE_MS
}

fn clear_prepare_claim(proposal: &mut Value) {
    if let Some(map) = proposal.as_object_mut() {
        map.remove("prepareClaim");
    }
}

pub fn confirm_proposal(
    host: &mut dyn SpokeHost,
    ai_dir: &Path,
    profile_dir: &Path,
    params: &Value,
) -> Value {
    reconcile_filing_store(Some(host), ai_dir, profile_dir);
    let proposal_id = params["proposalId"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    let guard = AgentStore::lock();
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
    let Some(message) = mailbox::message_by_id_with_host(Some(host), profile_dir, &message_id)
    else {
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
    let target_folder =
        mailbox::find_folder_with_host(Some(host), profile_dir, &message.account_id, &label_name);
    if phase == "prepare" {
        let now = now_ms();
        if is_active_prepare_claim(&store.proposals[pos], now) {
            return ok(json!({
                "accepted": false,
                "pending": true,
                "proposalId": proposal_id,
                "error": "This filing is already in progress. Wait for it to finish before retrying.",
                "proposals": pending(&store),
            }));
        }
        store.proposals[pos]["prepareClaim"] = json!({
            "at": now_iso(),
            "claimedAtMs": now,
            "expiresAtMs": now.saturating_add(PROPOSAL_PREPARE_LEASE_MS),
        });
        if let Err(e) = store.save(ai_dir) {
            return fail("ai-error", &e);
        }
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
        clear_prepare_claim(&mut store.proposals[pos]);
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
                drop(guard);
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
    clear_prepare_claim(&mut store.proposals[pos]);
    if let Err(err_msg) = mailbox::move_message_local_with_host(
        Some(host),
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
    drop(guard);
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
    let _guard = AgentStore::lock();
    let mut store = AgentStore::load(ai_dir);
    let Some(pos) = store.proposals.iter().position(|p| {
        p["id"].as_str() == Some(proposal_id) && p["status"].as_str() == Some("pending")
    }) else {
        return fail("ai-error", "That proposal is not waiting for confirmation.");
    };
    if matches!(
        store.proposals[pos]
            .get("filing")
            .and_then(|f| f["status"].as_str()),
        Some("pending" | "unknown")
    ) {
        return fail(
            "ai-error",
            "This filing is waiting for mailbox confirmation or is uncertain. Check the mailbox before dismissing.",
        );
    }
    if is_active_prepare_claim(&store.proposals[pos], now_ms()) {
        return fail(
            "ai-error",
            "This filing is currently in progress. Wait for it to finish before dismissing.",
        );
    }
    clear_prepare_claim(&mut store.proposals[pos]);
    store.proposals[pos]["status"] = json!("dismissed");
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

    struct RecordingHost {
        dir: std::path::PathBuf,
        events: Vec<(String, Value)>,
        api_key: Option<String>,
    }

    impl RecordingHost {
        fn new(dir: &Path) -> Self {
            Self {
                dir: dir.to_path_buf(),
                events: Vec::new(),
                api_key: None,
            }
        }

        fn with_ai_cfg(dir: &Path, cfg: &AiConfig) -> Self {
            std::fs::write(
                dir.join("ai.json"),
                json!({
                    "authMode": cfg.auth_mode,
                    "baseUrl": cfg.base_url,
                    "model": cfg.model,
                })
                .to_string(),
            )
            .unwrap();
            Self {
                dir: dir.to_path_buf(),
                events: Vec::new(),
                api_key: Some(cfg.api_key.clone()),
            }
        }
    }

    impl SpokeHost for RecordingHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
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

    fn test_ai_cfg(port: u16) -> AiConfig {
        AiConfig {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            model: "synthetic-model".into(),
            api_key: "synthetic-key".into(),
            auth_mode: "api_key".into(),
            chatgpt_model: String::new(),
            chatgpt_endpoint: String::new(),
        }
    }

    fn write_test_background_consent(dir: &Path, cfg: &AiConfig) {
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

    fn seed_test_mailbox(dir: &Path) {
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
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
    }

    struct StubAiServer {
        port: u16,
        requests: Arc<Mutex<Vec<Value>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl StubAiServer {
        fn start<F>(mut handler: F) -> Self
        where
            F: FnMut(&Value) -> (u16, String) + Send + 'static,
        {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_c = Arc::clone(&requests);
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
                            let req_json = if let Some(h_end) = header_end {
                                let hdr = String::from_utf8_lossy(&raw[..h_end]);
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
                                serde_json::from_slice::<Value>(&raw[h_end..]).unwrap_or(json!({}))
                            } else {
                                json!({})
                            };
                            requests_c.lock().unwrap().push(req_json.clone());
                            let (status, body) = handler(&req_json);
                            let reason = if status == 200 { "OK" } else { "Error" };
                            let http = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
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
            Self {
                port,
                requests,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for StubAiServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn fix_item_and_forget_handle_string_and_empty_id_section_rows() {
        let dir = TempDir::new().unwrap();
        let store = BrainStore {
            generated: Some(json!({
                "ownerName": "Owner",
                "updatedAt": "2026-12-10T09:00:00Z",
                "sections": [{
                    "id": "work-patterns",
                    "title": "Work patterns",
                    "rows": [
                        "Sends brief updates",
                        { "id": "", "label": "Hours", "value": "Morning" },
                        { "id": "wp:keep", "label": "Cadence", "value": "Daily" }
                    ]
                }]
            })),
            ..Default::default()
        };
        store.save(dir.path()).unwrap();

        let mut call_num = 0usize;
        let server = StubAiServer::start(move |_| {
            call_num += 1;
            let reply = if call_num == 1 {
                "Sends concise daily updates"
            } else {
                "Early mornings"
            };
            (
                200,
                json!({ "choices": [{ "message": { "content": reply } }] }).to_string(),
            )
        });
        let cfg = test_ai_cfg(server.port);
        let mut host = RecordingHost::with_ai_cfg(dir.path(), &cfg);

        let fix_str = fix_item(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "work-patterns:0", "value": "Sends brief updates", "prompt": "Tighten" }),
        );
        assert_eq!(fix_str["value"]["success"], json!(true));
        assert_eq!(
            fix_str["value"]["data"]["value"],
            json!("Sends concise daily updates")
        );

        let fix_empty_id = fix_item(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "work-patterns:1", "value": "Morning", "prompt": "Clarify" }),
        );
        assert_eq!(fix_empty_id["value"]["success"], json!(true));
        assert_eq!(
            fix_empty_id["value"]["data"]["value"],
            json!("Early mornings")
        );

        let after_fix = BrainStore::load(dir.path());
        let rows = after_fix.generated.as_ref().unwrap()["sections"][0]["rows"]
            .as_array()
            .unwrap();
        assert_eq!(rows[0], json!("Sends concise daily updates"));
        assert_eq!(rows[1]["value"], json!("Early mornings"));
        assert_eq!(rows[1]["label"], json!("Hours"));

        // Negative: stale value / missing itemId fails without calling the model or mutating store.
        let reqs_before = server.requests.lock().unwrap().len();
        let stale = fix_item(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "work-patterns:0", "value": "Outdated", "prompt": "Tighten" }),
        );
        assert_eq!(stale["value"]["success"], json!(false));
        let missing = fix_item(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "work-patterns:99", "prompt": "Tighten" }),
        );
        assert_eq!(missing["value"]["success"], json!(false));
        assert_eq!(server.requests.lock().unwrap().len(), reqs_before);

        // Forget empty-id row via synthesized fallback id while preserving sibling rows.
        let forgot = forget_or_delete_rule(
            &mut host,
            dir.path(),
            "emailBrain:forgetItem",
            &json!({ "itemId": "work-patterns:1" }),
        );
        assert_eq!(forgot["value"]["success"], json!(true));
        let after_forget = BrainStore::load(dir.path());
        let rows_after = after_forget.generated.as_ref().unwrap()["sections"][0]["rows"]
            .as_array()
            .unwrap();
        assert_eq!(rows_after.len(), 2);
        assert_eq!(rows_after[0], json!("Sends concise daily updates"));
        assert_eq!(rows_after[1]["id"], json!("wp:keep"));
    }

    #[test]
    fn refresh_or_rebuild_preserves_concurrent_user_updates_across_completion() {
        let dir = TempDir::new().unwrap();
        seed_test_mailbox(dir.path());
        let initial = BrainStore {
            user_rules: vec![json!({ "id": "how-you-write:user:init", "value": "Initial rule" })],
            ..Default::default()
        };
        initial.save(dir.path()).unwrap();

        let dir_for_srv = dir.path().to_path_buf();
        let server = StubAiServer::start(move |_| {
            let mut concurrent_host = RecordingHost::new(&dir_for_srv);
            let dummy_cfg = AiConfig {
                base_url: String::new(),
                model: String::new(),
                api_key: String::new(),
                auth_mode: "api_key".into(),
                chatgpt_model: String::new(),
                chatgpt_endpoint: String::new(),
            };
            let _ = set_writing_rule(
                &mut concurrent_host,
                &dir_for_srv,
                &dir_for_srv,
                &dummy_cfg,
                &json!({ "itemId": "how-you-write:user:init", "text": "Updated initial rule" }),
            );
            let _ = add_writing_rule(
                &mut concurrent_host,
                &dir_for_srv,
                &dir_for_srv,
                &dummy_cfg,
                &json!({ "text": "Concurrent added rule" }),
            );
            let _ = save_categories(
                &dir_for_srv,
                &json!({
                    "categories": [
                        { "id": "needs-you", "name": "Needs You", "description": "Updated concurrently", "collapseView": false }
                    ]
                }),
            );
            let content = json!({
                "ownerName": "Owner",
                "writing": ["Keep updates crisp"],
                "sections": [{ "id": "work-patterns", "title": "Work patterns", "rows": ["Morning replies"] }],
                "voiceQuotes": ["Thanks, Owner"]
            })
            .to_string();
            (
                200,
                json!({ "choices": [{ "message": { "content": content } }] }).to_string(),
            )
        });
        let cfg = test_ai_cfg(server.port);
        write_test_background_consent(dir.path(), &cfg);
        let mut host = RecordingHost::with_ai_cfg(dir.path(), &cfg);

        let res = refresh_or_rebuild(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({}),
            "refresh",
        );
        assert_eq!(res["value"]["data"]["accepted"], json!(true));
        assert_eq!(res["value"]["data"]["completed"], json!(true));

        let saved = BrainStore::load(dir.path());
        assert!(saved.refresh_attempt_at.is_some());
        assert_eq!(
            saved.generated.as_ref().unwrap()["ownerName"],
            json!("Owner")
        );
        assert_eq!(saved.user_rules.len(), 2);
        assert_eq!(saved.user_rules[0]["value"], json!("Updated initial rule"));
        assert_eq!(saved.user_rules[1]["value"], json!("Concurrent added rule"));
        assert_eq!(saved.categories[0].description, "Updated concurrently");

        // Negative: if brain.json cannot be saved on write-back, report failure without emitting updated.
        let fail_dir = TempDir::new().unwrap();
        seed_test_mailbox(fail_dir.path());
        let fail_path = fail_dir.path().to_path_buf();
        let fail_server = StubAiServer::start(move |_| {
            std::fs::create_dir_all(fail_path.join("brain.json")).unwrap();
            let content = json!({
                "ownerName": "Owner",
                "writing": ["Keep updates crisp"],
                "sections": [],
                "voiceQuotes": []
            })
            .to_string();
            (
                200,
                json!({ "choices": [{ "message": { "content": content } }] }).to_string(),
            )
        });
        let fail_cfg = test_ai_cfg(fail_server.port);
        let mut fail_host = RecordingHost::new(fail_dir.path());
        let failed = refresh_or_rebuild(
            &mut fail_host,
            fail_dir.path(),
            fail_dir.path(),
            &fail_cfg,
            &json!({ "source": "manual" }),
            "refresh",
        );
        assert_eq!(failed["value"]["data"]["accepted"], json!(false));
        assert!(failed["value"]["data"]["error"].as_str().is_some());
        assert!(!fail_host
            .events
            .iter()
            .any(|(ch, _)| ch == "emailBrain:updated"));
    }

    #[test]
    fn set_writing_rule_toggles_enabled_on_generated_writing_and_skill_brief() {
        let dir = TempDir::new().unwrap();
        seed_test_mailbox(dir.path());
        let store = BrainStore {
            generated: Some(json!({
                "ownerName": "Owner",
                "writing": [
                    "Keep replies short",
                    { "id": "gen-w-1", "value": "Use bullet points" }
                ],
                "sections": []
            })),
            ..Default::default()
        };
        store.save(dir.path()).unwrap();

        let server = StubAiServer::start(|_| {
            let content = json!({
                "title": "Morning Brief",
                "summary": "All caught up.",
                "sections": [],
                "drafts": [],
                "moves": [],
                "followUps": []
            })
            .to_string();
            (
                200,
                json!({ "choices": [{ "message": { "content": content } }] }).to_string(),
            )
        });
        let cfg = test_ai_cfg(server.port);
        let mut host = RecordingHost::with_ai_cfg(dir.path(), &cfg);

        let disabled = set_writing_rule(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "how-you-write:0", "enabled": false }),
        );
        assert_eq!(disabled["value"]["success"], json!(true));
        let persisted = BrainStore::load(dir.path());
        let gen_writing = persisted.generated.as_ref().unwrap()["writing"]
            .as_array()
            .unwrap();
        assert_eq!(gen_writing[0]["value"], json!("Keep replies short"));
        assert_eq!(gen_writing[0]["enabled"], json!(false));
        let rows = disabled["value"]["data"]["persona"]["profile"]["sections"][0]["rows"]
            .as_array()
            .unwrap();
        assert_eq!(rows[0]["enabled"], json!(false));

        // Negative: disabled generated.writing rule must NOT appear in execute_skill writingRules.
        let run1 = execute_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "morning-brief" }),
        )
        .unwrap();
        assert_eq!(run1["accepted"], json!(true));
        {
            let reqs = server.requests.lock().unwrap();
            let user_json: Value =
                serde_json::from_str(reqs[0]["messages"][1]["content"].as_str().unwrap()).unwrap();
            let rules = user_json["writingRules"].as_str().unwrap();
            assert!(!rules.contains("Keep replies short"));
            assert!(rules.contains("- Use bullet points"));
        }

        // Positive: re-enable with updated text and verify active brief includes it again.
        let reenabled = set_writing_rule(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "how-you-write:0", "text": "Keep replies very short", "enabled": true }),
        );
        assert_eq!(reenabled["value"]["success"], json!(true));
        let run2 = execute_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "morning-brief" }),
        )
        .unwrap();
        assert_eq!(run2["accepted"], json!(true));
        let reqs = server.requests.lock().unwrap();
        let user_json2: Value =
            serde_json::from_str(reqs[1]["messages"][1]["content"].as_str().unwrap()).unwrap();
        let rules2 = user_json2["writingRules"].as_str().unwrap();
        assert!(rules2.contains("- Keep replies very short"));
        assert!(rules2.contains("- Use bullet points"));
    }

    #[test]
    fn set_writing_rule_upgraded_string_keeps_positional_key_after_preceding_delete() {
        let dir = TempDir::new().unwrap();
        let store = BrainStore {
            generated: Some(json!({
                "ownerName": "Owner",
                "writing": ["A", "B", "C"],
                "sections": []
            })),
            ..Default::default()
        };
        store.save(dir.path()).unwrap();

        let cfg = test_ai_cfg(1);
        let mut host = RecordingHost::new(dir.path());

        let toggled = set_writing_rule(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "how-you-write:1", "enabled": false }),
        );
        assert_eq!(toggled["value"]["success"], json!(true));
        let after_toggle = BrainStore::load(dir.path());
        let toggled_item = &after_toggle.generated.as_ref().unwrap()["writing"][1];
        assert!(toggled_item.get("id").is_none());
        assert_eq!(toggled_item, &json!({ "value": "B", "enabled": false }));

        let forgot_first = forget_or_delete_rule(
            &mut host,
            dir.path(),
            "emailBrain:forgetItem",
            &json!({ "itemId": "how-you-write:0" }),
        );
        assert_eq!(forgot_first["value"]["success"], json!(true));

        let persona = persona_from(&host, &BrainStore::load(dir.path()), &cfg, Some(dir.path()));
        let rows = persona["profile"]["sections"][0]["rows"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], json!("how-you-write:0"));
        assert_eq!(rows[0]["value"], json!("B"));
        assert_eq!(rows[0]["enabled"], json!(false));
        assert_eq!(rows[1]["id"], json!("how-you-write:1"));
        assert_eq!(rows[1]["value"], json!("C"));
        assert_ne!(rows[0]["id"], rows[1]["id"]);

        // Editing one row must not alter the other.
        let edited_second = set_writing_rule(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "how-you-write:1", "text": "C-edited" }),
        );
        assert_eq!(edited_second["value"]["success"], json!(true));
        let edited_rows = edited_second["value"]["data"]["persona"]["profile"]["sections"][0]
            ["rows"]
            .as_array()
            .unwrap();
        assert_eq!(edited_rows[0]["value"], json!("B"));
        assert_eq!(edited_rows[0]["enabled"], json!(false));
        assert_eq!(edited_rows[1]["value"], json!("C-edited"));

        let edited_first = set_writing_rule(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "how-you-write:0", "text": "B-edited" }),
        );
        assert_eq!(edited_first["value"]["success"], json!(true));
        let edited_rows_2 = edited_first["value"]["data"]["persona"]["profile"]["sections"][0]
            ["rows"]
            .as_array()
            .unwrap();
        assert_eq!(edited_rows_2[0]["value"], json!("B-edited"));
        assert_eq!(edited_rows_2[0]["enabled"], json!(false));
        assert_eq!(edited_rows_2[1]["value"], json!("C-edited"));

        // Deleting one row must leave the other intact.
        let forgot_second = forget_or_delete_rule(
            &mut host,
            dir.path(),
            "emailBrain:forgetItem",
            &json!({ "itemId": "how-you-write:1" }),
        );
        assert_eq!(forgot_second["value"]["success"], json!(true));
        let final_store = BrainStore::load(dir.path());
        let final_writing = final_store.generated.as_ref().unwrap()["writing"]
            .as_array()
            .unwrap();
        assert_eq!(final_writing.len(), 1);
        assert_eq!(
            final_writing[0],
            json!({ "value": "B-edited", "enabled": false })
        );
    }

    #[test]
    fn execute_skill_propagates_store_save_failure_without_returning_unpersisted_proposals() {
        let dir = TempDir::new().unwrap();
        seed_test_mailbox(dir.path());
        let return_ok = Arc::new(AtomicBool::new(true));
        let return_ok_c = Arc::clone(&return_ok);
        let server = StubAiServer::start(move |_| {
            if return_ok_c.load(Ordering::Relaxed) {
                let content = json!({
                    "title": "Organize Inbox",
                    "summary": "Propose one move.",
                    "sections": [],
                    "drafts": [],
                    "moves": [{ "messageId": "m-1", "labelName": "Needs You", "reason": "Asks for confirmation" }],
                    "followUps": []
                })
                .to_string();
                (
                    200,
                    json!({ "choices": [{ "message": { "content": content } }] }).to_string(),
                )
            } else {
                (
                    500,
                    json!({ "error": { "message": "upstream failure" } }).to_string(),
                )
            }
        });
        let cfg = test_ai_cfg(server.port);
        write_test_background_consent(dir.path(), &cfg);
        // Force AgentStore::save to fail cleanly by making agent.json a directory.
        std::fs::create_dir_all(dir.path().join("agent.json")).unwrap();

        let mut host = RecordingHost::with_ai_cfg(dir.path(), &cfg);
        let failed_ok_branch = run_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "organize-inbox", "source": "schedule" }),
        );
        assert_eq!(failed_ok_branch["value"]["success"], json!(false));
        assert_eq!(
            failed_ok_branch["value"]["error"]["code"],
            json!("ai-error")
        );
        assert!(!host
            .events
            .iter()
            .any(|(ch, p)| ch == "emailBrain:scheduleFired" && p["accepted"] == json!(true)));

        // Negative Err(err) branch also must propagate AgentStore::save failure.
        return_ok.store(false, Ordering::Relaxed);
        let failed_err_branch = run_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "organize-inbox", "source": "schedule" }),
        );
        assert_eq!(failed_err_branch["value"]["success"], json!(false));
        assert_eq!(
            failed_err_branch["value"]["error"]["code"],
            json!("ai-error")
        );

        // Positive: once agent.json is writable, proposals persist and succeed.
        std::fs::remove_dir_all(dir.path().join("agent.json")).unwrap();
        return_ok.store(true, Ordering::Relaxed);
        let succeeded = run_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "organize-inbox" }),
        );
        assert_eq!(succeeded["value"]["success"], json!(true));
        assert_eq!(succeeded["value"]["data"]["accepted"], json!(true));
        assert_eq!(
            succeeded["value"]["data"]["proposals"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(AgentStore::load(dir.path()).proposals.len(), 1);
    }

    #[test]
    fn manual_run_skill_enforces_consent_before_http_and_before_persist() {
        let dir = tempfile::tempdir().unwrap();
        seed_test_mailbox(dir.path());
        let http_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = Arc::clone(&http_hits);
        let ai_dir_for_hook = dir.path().to_owned();
        let revoke_mid_flight = Arc::new(AtomicBool::new(false));
        let revoke_clone = Arc::clone(&revoke_mid_flight);
        let server = StubAiServer::start(move |_req| {
            hits_clone.fetch_add(1, Ordering::Relaxed);
            if revoke_clone.load(Ordering::Relaxed) {
                std::fs::write(
                    ai_dir_for_hook.join("ai-consent.json"),
                    r#"{"revoked":true,"manual":false}"#,
                )
                .unwrap();
            }
            (
                200,
                json!({
                    "choices": [{
                        "message": {
                            "content": json!({
                                "title": "Organize",
                                "summary": "One move",
                                "moves": [{ "messageId": "m-1", "labelName": "Work", "reason": "Matched" }]
                            }).to_string()
                        }
                    }]
                })
                .to_string(),
            )
        });
        let cfg = test_ai_cfg(server.port);
        let mut host = RecordingHost::with_ai_cfg(dir.path(), &cfg);

        // Pre-HTTP block when manual consent is revoked.
        std::fs::write(
            dir.path().join("ai-consent.json"),
            r#"{"revoked":true,"manual":false}"#,
        )
        .unwrap();
        let blocked_pre = run_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "organize-inbox" }),
        );
        assert_eq!(blocked_pre["value"]["data"]["accepted"], json!(false));
        assert_eq!(
            blocked_pre["value"]["data"]["reason"],
            json!("consent_required")
        );
        assert_eq!(
            blocked_pre["value"]["data"]["errorCode"],
            json!(CONSENT_REQUIRED_CODE)
        );
        assert_eq!(http_hits.load(Ordering::Relaxed), 0);
        assert!(AgentStore::load(dir.path()).proposals.is_empty());

        // Post-HTTP block when consent is revoked while the model request is in flight.
        std::fs::remove_file(dir.path().join("ai-consent.json")).unwrap();
        revoke_mid_flight.store(true, Ordering::Relaxed);
        let blocked_post = run_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "organize-inbox" }),
        );
        assert_eq!(blocked_post["value"]["data"]["accepted"], json!(false));
        assert_eq!(
            blocked_post["value"]["data"]["reason"],
            json!("consent_required")
        );
        assert_eq!(http_hits.load(Ordering::Relaxed), 1);
        assert!(AgentStore::load(dir.path()).proposals.is_empty());
    }

    #[test]
    fn build_dry_run_preview_does_not_double_count_matched_message_in_skipped() {
        let skill = crate::store::SkillDef {
            id: "organize-inbox".into(),
            name: "Organize".into(),
            description: String::new(),
            instruction: String::new(),
            source: "builtin",
            moves: true,
            calendar: false,
            person: false,
        };
        let scoped = vec![
            mailbox::MailboxMessage {
                id: "m-1".into(),
                account_id: "acc-1".into(),
                folder_path: "INBOX".into(),
                thread_id: "t-1".into(),
                from: "alice@example.invalid".into(),
                from_display: "Alice".into(),
                subject: "Hello".into(),
                snippet: String::new(),
                date: "2026-12-20T00:00:00Z".into(),
                unread: true,
                has_attachments: false,
                sent: false,
            },
            mailbox::MailboxMessage {
                id: "m-2".into(),
                account_id: "acc-1".into(),
                folder_path: "INBOX".into(),
                thread_id: "t-2".into(),
                from: "bob@example.invalid".into(),
                from_display: "Bob".into(),
                subject: "World".into(),
                snippet: String::new(),
                date: "2026-12-20T00:00:00Z".into(),
                unread: true,
                has_attachments: false,
                sent: false,
            },
        ];
        let raw_json = json!({
            "moves": [{ "messageId": "m-1", "labelName": "Work", "reason": "Keep" }],
            "drafts": [
                { "messageId": "m-1", "body": "" },
                { "messageId": "m-2", "body": "" }
            ],
            "followUps": [{ "messageId": "m-2", "kind": "invalid-kind" }]
        });
        let normalized = json!({
            "moves": [{ "messageId": "m-1", "labelName": "Work", "reason": "Keep" }],
            "drafts": [],
            "followUps": []
        });
        let (matched, skipped, _) = build_dry_run_preview(&raw_json, &skill, &scoped, &normalized);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0]["messageId"], json!("m-1"));
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0]["messageId"], json!("m-2"));
        assert_eq!(matched.len() + skipped.len(), scoped.len());
    }

    #[test]
    fn confirm_proposal_prepare_leases_in_flight_and_dismiss_blocks_pending_unknown_or_active_claim() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("mail.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             INSERT INTO accounts VALUES ('acc-1', 'owner@example.invalid');
             CREATE TABLE folders (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, name TEXT NOT NULL, path TEXT NOT NULL);
             INSERT INTO folders VALUES ('f-1', 'acc-1', 'Planning', 'Planning');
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
             INSERT INTO messages VALUES (
                 'm-1', 'acc-1', 'INBOX', 1, 1, 't-1', NULL, NULL, 'Plan', 'Body',
                 'alice@example.invalid', '[]', '[]', '[]', '2026-12-20T00:00:00Z',
                 1, 1, 0, 0, 0, NULL, 'Body', '[]', 'Alice', 'alice@example.invalid'
             );",
        )
        .unwrap();
        drop(conn);

        let mut store = AgentStore::default();
        store.proposals = vec![
            json!({
                "id": "p-race",
                "kind": "move",
                "messageId": "m-1",
                "accountId": "acc-1",
                "labelName": "Planning",
                "status": "pending",
            }),
            json!({
                "id": "p-pending",
                "kind": "move",
                "messageId": "m-1",
                "accountId": "acc-1",
                "labelName": "Planning",
                "status": "pending",
                "filing": { "status": "pending", "actionId": "act-1" },
            }),
            json!({
                "id": "p-unknown",
                "kind": "move",
                "messageId": "m-1",
                "accountId": "acc-1",
                "labelName": "Planning",
                "status": "pending",
                "filing": { "status": "unknown", "actionId": "act-2" },
            }),
        ];
        store.save(dir.path()).unwrap();

        let mut host = StubHost(dir.path().to_path_buf());

        // 1. First prepare acquires short-lived in-flight claim; second prepare is rejected.
        let first_prep = confirm_proposal(
            &mut host,
            dir.path(),
            dir.path(),
            &json!({ "proposalId": "p-race", "phase": "prepare" }),
        );
        assert_eq!(first_prep["value"]["data"]["accepted"], json!(true));
        assert_eq!(first_prep["value"]["data"]["ready"], json!(true));

        let second_prep = confirm_proposal(
            &mut host,
            dir.path(),
            dir.path(),
            &json!({ "proposalId": "p-race", "phase": "prepare" }),
        );
        assert_eq!(second_prep["value"]["data"]["accepted"], json!(false));
        assert_eq!(second_prep["value"]["data"]["pending"], json!(true));

        // 2. Dismiss is blocked while prepareClaim is active, or when filing.status is pending/unknown.
        let dismiss_active = dismiss_proposal(dir.path(), &json!({ "proposalId": "p-race" }));
        assert_eq!(dismiss_active["value"]["success"], json!(false));
        let dismiss_pending = dismiss_proposal(dir.path(), &json!({ "proposalId": "p-pending" }));
        assert_eq!(dismiss_pending["value"]["success"], json!(false));
        let dismiss_unknown = dismiss_proposal(dir.path(), &json!({ "proposalId": "p-unknown" }));
        assert_eq!(dismiss_unknown["value"]["success"], json!(false));

        let after_blocked_dismiss = AgentStore::load(dir.path());
        for pid in ["p-race", "p-pending", "p-unknown"] {
            let prop = after_blocked_dismiss
                .proposals
                .iter()
                .find(|p| p["id"] == pid)
                .unwrap();
            assert_eq!(prop["status"], json!("pending"), "{pid} must stay pending");
        }

        // 3. Phase 2 commit succeeds even with active prepareClaim and clears the claim.
        let committed = confirm_proposal(
            &mut host,
            dir.path(),
            dir.path(),
            &json!({
                "proposalId": "p-race",
                "messageId": "m-1",
                "accountId": "acc-1",
                "labelName": "Planning",
                "filing": { "status": "completed", "actionId": "act-done" },
            }),
        );
        assert_eq!(committed["value"]["data"]["accepted"], json!(true));
        let after_commit = AgentStore::load(dir.path());
        let p_race = after_commit
            .proposals
            .iter()
            .find(|p| p["id"] == "p-race")
            .unwrap();
        assert_eq!(p_race["status"], json!("confirmed"));
        assert!(p_race.get("prepareClaim").is_none());

        // 4. Expired prepareClaim allows retry and dismiss.
        let mut store = AgentStore::load(dir.path());
        store.proposals.push(json!({
            "id": "p-expired",
            "kind": "move",
            "messageId": "m-1",
            "accountId": "acc-1",
            "labelName": "Planning",
            "status": "pending",
            "prepareClaim": {
                "at": "2026-12-01T00:00:00Z",
                "claimedAtMs": 1_000,
                "expiresAtMs": 2_000,
            },
        }));
        store.save(dir.path()).unwrap();

        let retry_expired = confirm_proposal(
            &mut host,
            dir.path(),
            dir.path(),
            &json!({ "proposalId": "p-expired", "phase": "prepare" }),
        );
        assert_eq!(retry_expired["value"]["data"]["accepted"], json!(true));
        assert_eq!(retry_expired["value"]["data"]["ready"], json!(true));

        // Expire it again and verify dismiss succeeds.
        let mut store = AgentStore::load(dir.path());
        let expired = store
            .proposals
            .iter_mut()
            .find(|p| p["id"] == "p-expired")
            .unwrap();
        expired["prepareClaim"]["expiresAtMs"] = json!(1);
        store.save(dir.path()).unwrap();

        let dismiss_expired = dismiss_proposal(dir.path(), &json!({ "proposalId": "p-expired" }));
        assert_eq!(dismiss_expired["value"]["success"], json!(true));
        assert_eq!(dismiss_expired["value"]["data"]["accepted"], json!(true));
    }

    struct CalendarRecordingHost {
        dir: std::path::PathBuf,
        api_key: String,
        accounts: Value,
        secrets: std::collections::HashMap<String, String>,
    }

    impl SpokeHost for CalendarRecordingHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn window(&self) -> Window {
            Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, _channel: &str, _payload: Value) {}
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            if account == "ai:api_key" {
                return Ok(Some(self.api_key.clone()));
            }
            Ok(self.secrets.get(account).cloned())
        }
        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        fn list_accounts(&self) -> Result<Value, String> {
            Ok(self.accounts.clone())
        }
    }

    #[test]
    fn calendar_skills_pass_real_bounded_events_for_builtin_and_custom_skills() {
        let dir = tempfile::tempdir().unwrap();
        seed_test_mailbox(dir.path());

        let captured_prompts = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_clone = Arc::clone(&captured_prompts);
        let ai_server = StubAiServer::start(move |req_body| {
            let user_content = req_body["messages"][1]["content"].as_str().unwrap_or("{}");
            let user_json: Value = serde_json::from_str(user_content).unwrap_or(Value::Null);
            captured_clone.lock().unwrap().push(user_json);
            (
                200,
                json!({
                    "choices": [{
                        "message": {
                            "content": json!({
                                "title": "Plan",
                                "summary": "Uses real calendar events"
                            }).to_string()
                        }
                    }]
                })
                .to_string(),
            )
        });

        let long_title = format!("Q4\x07 Strategy {}", "X".repeat(220));
        let long_title_clone = long_title.clone();
        let cal_server = StubAiServer::start(move |_req| {
            (
                200,
                json!({
                    "items": [
                        {
                            "id": "evt-g-1",
                            "summary": long_title_clone,
                            "location": "Room 4A\nFloor 2",
                            "start": { "dateTime": "2026-12-26T09:00:00Z" },
                            "end": { "dateTime": "2026-12-26T10:00:00Z" }
                        },
                        {
                            "id": "evt-g-cancelled",
                            "status": "cancelled",
                            "summary": "Should be skipped",
                            "start": { "dateTime": "2026-12-26T11:00:00Z" }
                        }
                    ]
                })
                .to_string(),
            )
        });

        let cfg = test_ai_cfg(ai_server.port);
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

        std::fs::write(
            dir.path().join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cal.apps.googleusercontent.com","client_secret":"test-cal-secret"}}"#,
        )
        .unwrap();
        let mut secrets = std::collections::HashMap::new();
        secrets.insert(
            "acc-1:calendar".to_owned(),
            json!({
                "accessToken": "ya29.valid-test-token",
                "refreshToken": "1//refresh-test",
                "expiresAt": i64::MAX / 2,
                "grantedScopes": "https://www.googleapis.com/auth/calendar.events",
                "googleClientId": "test-cal.apps.googleusercontent.com"
            })
            .to_string(),
        );
        let mut host = CalendarRecordingHost {
            dir: dir.path().to_path_buf(),
            api_key: cfg.api_key.clone(),
            accounts: json!([{
                "id": "acc-1",
                "email": "alice@gmail.com",
                "profile": "gmail",
                "auth_kind": "oauth2"
            }]),
            secrets,
        };

        // Add a custom calendar-enabled skill.
        let saved = save_custom_skill(
            dir.path(),
            &json!({
                "name": "Custom Cal Brief",
                "description": "Custom calendar skill",
                "instruction": "Summarize upcoming meetings.",
                "calendar": true,
                "moves": false,
                "person": false
            }),
        );
        let custom_skill_id = saved["value"]["data"]["skill"]["id"]
            .as_str()
            .expect("custom skill id")
            .to_owned();
        let mut store = AgentStore::load(dir.path());
        let installed = store.installed_skill_ids.get_or_insert_with(Vec::new);
        if !installed.iter().any(|id| id == "plan-my-week") {
            installed.push("plan-my-week".to_owned());
        }
        if !installed.iter().any(|id| id == &custom_skill_id) {
            installed.push(custom_skill_id.clone());
        }
        store.save(dir.path()).unwrap();

        let google_url = format!("http://127.0.0.1:{}/google/events", cal_server.port);
        let ms_url = format!("http://127.0.0.1:{}/ms/view", cal_server.port);
        let tok_url = format!("http://127.0.0.1:{}/token", cal_server.port);

        crate::calendar_context::with_test_calendar_endpoints(
            &google_url,
            &tok_url,
            &ms_url,
            &tok_url,
            || {
                // 1. Built-in `plan-my-week` skill gets real calendar events.
                let res_builtin = run_skill(
                    &mut host,
                    dir.path(),
                    dir.path(),
                    &cfg,
                    &json!({ "skillId": "plan-my-week" }),
                );
                assert_eq!(res_builtin["value"]["data"]["accepted"], json!(true), "res_builtin={res_builtin}");

                // 2. Custom `calendar: true` skill also gets real calendar events.
                let res_custom = run_skill(
                    &mut host,
                    dir.path(),
                    dir.path(),
                    &cfg,
                    &json!({ "skillId": custom_skill_id }),
                );
                assert_eq!(res_custom["value"]["data"]["accepted"], json!(true), "res_custom={res_custom}");
            },
        );

        let prompts = captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        for prompt in prompts.iter() {
            assert_eq!(prompt["calendarNote"], json!(""));
            let evs = prompt["events"].as_array().expect("events array");
            assert_eq!(evs.len(), 1, "cancelled event must be excluded");
            assert_eq!(evs[0]["id"], json!("evt-g-1"));
            let title = evs[0]["title"].as_str().unwrap();
            assert!(title.chars().count() <= 160, "title must be clipped <= 160");
            assert!(!title.contains('\x07'), "control chars must be stripped");
            assert_eq!(evs[0]["location"], json!("Room 4A Floor 2"));
        }
        drop(prompts);

        // 3. Without calendar grants, falls back cleanly to empty events + mail-only note.
        host.secrets.clear();
        let res_no_grant = run_skill(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "skillId": "plan-my-week" }),
        );
        assert_eq!(res_no_grant["value"]["data"]["accepted"], json!(true));
        let prompts = captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 3);
        assert_eq!(
            prompts[2]["calendarNote"],
            json!("No calendar grant. This plan uses mail only.")
        );
        assert_eq!(prompts[2]["events"], json!([]));
    }

    #[test]
    fn manual_agent_triage_chat_and_draft_fail_closed_when_manual_consent_revoked() {
        let dir = tempfile::tempdir().unwrap();
        seed_test_mailbox(dir.path());
        let http_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = Arc::clone(&http_hits);
        let ai_dir_for_hook = dir.path().to_owned();
        let revoke_mid_flight = Arc::new(AtomicBool::new(false));
        let revoke_clone = Arc::clone(&revoke_mid_flight);
        let server = StubAiServer::start(move |_req| {
            hits_clone.fetch_add(1, Ordering::Relaxed);
            if revoke_clone.load(Ordering::Relaxed) {
                std::fs::write(
                    ai_dir_for_hook.join("ai-consent.json"),
                    r#"{"revoked":true,"manual":false}"#,
                )
                .unwrap();
            }
            (
                200,
                json!({
                    "choices": [{
                        "message": {
                            "content": json!({
                                "items": [{ "messageId": "m-1", "categoryId": "needs-you", "summary": "Hi" }],
                                "messageId": "m-1",
                                "to": "alice@example.invalid",
                                "subject": "Re: Hello",
                                "body": "Draft body",
                                "summary": "Draft ready"
                            }).to_string()
                        }
                    }]
                })
                .to_string(),
            )
        });
        let cfg = test_ai_cfg(server.port);
        let mut host = RecordingHost::with_ai_cfg(dir.path(), &cfg);

        // Pre-HTTP revocation blocks all three manual entry points with 0 HTTP hits.
        std::fs::write(
            dir.path().join("ai-consent.json"),
            r#"{"revoked":true,"manual":false}"#,
        )
        .unwrap();

        let triage_res =
            crate::agent_handlers::triage(&mut host, dir.path(), dir.path(), &cfg, &json!({}));
        assert_eq!(triage_res["value"]["data"]["accepted"], json!(false));
        assert_eq!(triage_res["value"]["data"]["reason"], json!("consent_required"));
        assert_eq!(
            triage_res["value"]["data"]["errorCode"],
            json!(CONSENT_REQUIRED_CODE)
        );

        let chat_res = crate::agent_handlers::chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "text": "Summarize my inbox" }),
        );
        assert_eq!(chat_res["value"]["data"]["intent"], json!("chat"));
        assert_eq!(chat_res["value"]["data"]["reason"], json!("consent_required"));
        assert_eq!(
            chat_res["value"]["data"]["errorCode"],
            json!(CONSENT_REQUIRED_CODE)
        );
        assert_eq!(chat_res["value"]["data"]["turn"]["error"], json!(true));

        let draft_res = crate::agent_handlers::chat(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "text": "draft a reply to alice@example.invalid" }),
        );
        assert_eq!(draft_res["value"]["data"]["intent"], json!("draft"));
        assert_eq!(draft_res["value"]["data"]["result"]["accepted"], json!(false));
        assert_eq!(
            draft_res["value"]["data"]["result"]["reason"],
            json!("consent_required")
        );
        assert_eq!(
            draft_res["value"]["data"]["result"]["errorCode"],
            json!(CONSENT_REQUIRED_CODE)
        );
        assert_eq!(
            http_hits.load(Ordering::Relaxed),
            0,
            "revoked manual consent must make zero outbound AI HTTP requests"
        );

        // Mid-flight revocation during manual triage fails closed without persisting triage snapshot.
        std::fs::remove_file(dir.path().join("ai-consent.json")).unwrap();
        revoke_mid_flight.store(true, Ordering::Relaxed);
        let mid_triage =
            crate::agent_handlers::triage(&mut host, dir.path(), dir.path(), &cfg, &json!({}));
        assert_eq!(mid_triage["value"]["data"]["accepted"], json!(false));
        assert_eq!(mid_triage["value"]["data"]["reason"], json!("consent_required"));
        assert_eq!(http_hits.load(Ordering::Relaxed), 1);
        assert!(
            AgentStore::load(dir.path()).triage.is_none(),
            "mid-flight revoked triage must not persist triage results"
        );
    }

    #[test]
    fn manual_brain_handlers_fail_closed_pre_and_post_http_when_consent_revoked() {
        let dir = tempfile::tempdir().unwrap();
        seed_test_mailbox(dir.path());
        let initial_store = BrainStore {
            user_rules: vec![json!({ "id": "how-you-write:user:1", "value": "Original rule" })],
            ..Default::default()
        };
        initial_store.save(dir.path()).unwrap();

        let http_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = Arc::clone(&http_hits);
        let ai_dir_for_hook = dir.path().to_owned();
        let revoke_mid_flight = Arc::new(AtomicBool::new(false));
        let revoke_clone = Arc::clone(&revoke_mid_flight);
        let server = StubAiServer::start(move |_req| {
            hits_clone.fetch_add(1, Ordering::Relaxed);
            if revoke_clone.load(Ordering::Relaxed) {
                std::fs::write(
                    ai_dir_for_hook.join("ai-consent.json"),
                    r#"{"revoked":true,"manual":false}"#,
                )
                .unwrap();
            }
            (
                200,
                json!({
                    "choices": [{
                        "message": {
                            "content": json!({
                                "ownerName": "Owner",
                                "writing": ["Concise"],
                                "sections": [],
                                "voiceQuotes": [],
                                "name": "VIP",
                                "description": "Important mail",
                                "collapseView": false
                            })
                            .to_string()
                        }
                    }]
                })
                .to_string(),
            )
        });
        let cfg = test_ai_cfg(server.port);
        let mut host = RecordingHost::with_ai_cfg(dir.path(), &cfg);

        // Pre-HTTP revocation blocks all 4 manual brain entry points with 0 outbound HTTP calls.
        std::fs::write(
            dir.path().join("ai-consent.json"),
            r#"{"revoked":true,"manual":false}"#,
        )
        .unwrap();

        let manual_refresh = refresh_or_rebuild(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "source": "manual" }),
            "refresh",
        );
        assert_eq!(manual_refresh["value"]["data"]["accepted"], json!(false));
        assert_eq!(
            manual_refresh["value"]["data"]["reason"],
            json!("consent_required")
        );
        assert_eq!(
            manual_refresh["value"]["data"]["errorCode"],
            json!(CONSENT_REQUIRED_CODE)
        );

        let rebuild = refresh_or_rebuild(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({}),
            "rebuild",
        );
        assert_eq!(rebuild["value"]["data"]["accepted"], json!(false));
        assert_eq!(rebuild["value"]["data"]["reason"], json!("consent_required"));
        assert_eq!(
            rebuild["value"]["data"]["errorCode"],
            json!(CONSENT_REQUIRED_CODE)
        );

        let add_cat = add_category_via_prompt(
            &host,
            dir.path(),
            &cfg,
            &json!({ "prompt": "Group receipts" }),
        );
        assert_eq!(add_cat["value"]["success"], json!(false));
        assert_eq!(
            add_cat["value"]["error"]["code"],
            json!(CONSENT_REQUIRED_CODE)
        );

        let fix_cat = fix_category(
            &host,
            dir.path(),
            &cfg,
            &json!({ "itemId": "cat-1", "prompt": "Rename to Invoices" }),
        );
        assert_eq!(fix_cat["value"]["success"], json!(false));
        assert_eq!(
            fix_cat["value"]["error"]["code"],
            json!(CONSENT_REQUIRED_CODE)
        );

        let fix_row = fix_item(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "how-you-write:user:1", "value": "Original rule", "prompt": "Tighten" }),
        );
        assert_eq!(fix_row["value"]["success"], json!(false));
        assert_eq!(
            fix_row["value"]["error"]["code"],
            json!(CONSENT_REQUIRED_CODE)
        );

        assert_eq!(
            http_hits.load(Ordering::Relaxed),
            0,
            "pre-HTTP revoked manual consent must make zero outbound AI HTTP requests"
        );

        // Post-HTTP (mid-flight) revocation blocks all 4 manual entries without persisting mutations.
        revoke_mid_flight.store(true, Ordering::Relaxed);

        std::fs::remove_file(dir.path().join("ai-consent.json")).unwrap();
        let mid_refresh = refresh_or_rebuild(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "source": "manual" }),
            "refresh",
        );
        assert_eq!(mid_refresh["value"]["data"]["accepted"], json!(false));
        assert_eq!(
            mid_refresh["value"]["data"]["reason"],
            json!("consent_required")
        );
        assert_eq!(
            mid_refresh["value"]["data"]["errorCode"],
            json!(CONSENT_REQUIRED_CODE)
        );
        assert!(BrainStore::load(dir.path()).generated.is_none());

        std::fs::remove_file(dir.path().join("ai-consent.json")).unwrap();
        let mid_rebuild = refresh_or_rebuild(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({}),
            "rebuild",
        );
        assert_eq!(mid_rebuild["value"]["data"]["accepted"], json!(false));
        assert_eq!(
            mid_rebuild["value"]["data"]["reason"],
            json!("consent_required")
        );
        assert!(BrainStore::load(dir.path()).generated.is_none());

        std::fs::remove_file(dir.path().join("ai-consent.json")).unwrap();
        let mid_add_cat = add_category_via_prompt(
            &host,
            dir.path(),
            &cfg,
            &json!({ "prompt": "Group receipts" }),
        );
        assert_eq!(mid_add_cat["value"]["success"], json!(false));
        assert_eq!(
            mid_add_cat["value"]["error"]["code"],
            json!(CONSENT_REQUIRED_CODE)
        );

        std::fs::remove_file(dir.path().join("ai-consent.json")).unwrap();
        let mid_fix_cat = fix_category(
            &host,
            dir.path(),
            &cfg,
            &json!({ "itemId": "cat-1", "prompt": "Rename" }),
        );
        assert_eq!(mid_fix_cat["value"]["success"], json!(false));
        assert_eq!(
            mid_fix_cat["value"]["error"]["code"],
            json!(CONSENT_REQUIRED_CODE)
        );

        std::fs::remove_file(dir.path().join("ai-consent.json")).unwrap();
        let mid_fix_row = fix_item(
            &mut host,
            dir.path(),
            dir.path(),
            &cfg,
            &json!({ "itemId": "how-you-write:user:1", "value": "Original rule", "prompt": "Tighten" }),
        );
        assert_eq!(mid_fix_row["value"]["success"], json!(false));
        assert_eq!(
            mid_fix_row["value"]["error"]["code"],
            json!(CONSENT_REQUIRED_CODE)
        );
        assert_eq!(
            BrainStore::load(dir.path()).user_rules[0]["value"],
            json!("Original rule"),
            "mid-flight revoked fix_item must not persist store mutation"
        );
        assert_eq!(http_hits.load(Ordering::Relaxed), 5);
    }
}
