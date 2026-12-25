#![forbid(unsafe_code)]

use crate::confirmed_writes::{ManageSieveOp, ManageSieveSnapshot, MANAGESIEVE_SCRIPT_NAME};
use crate::net::{
    api_json, gate_account, now_ms, run_managesieve, AccountRow, ApiError, TestLoopbackEndpoints,
};
use crate::rules_store::{
    account_by_id, annotate_rule_kinds, assert_not_self_block, backend_for, clean_rule_id,
    create_graph_rule_with_sequence, delete_blocked_sender_rule, delete_gmail_rule,
    delete_graph_rule, delete_local_rule, enable_local_rule, folders_for,
    is_equivalent_block_sender_rule, list_blocked_sender_rules_map, list_gmail_destinations,
    list_gmail_rules, list_graph_folders, list_graph_rules, list_local_rules,
    normalize_block_sender_email, normalize_draft, prune_stale_blocked_sender_rules,
    rules_message, save_gmail_rule, save_graph_rule, save_local_rule, upsert_blocked_sender_rule,
    vacation_identity, with_mail_db_read, with_mail_db_write, NormalizedRule,
    BLOCKED_SENDER_PREFIX,
};
use crate::vacation::{
    build_payload, build_sieve, describe_provider_vacation, parse_sieve_script, revision_of,
    revision_of_json, SieveChange,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_ipc_dispatcher::Window;
use morrow_storage_core::WritePriority;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

static VACATION_BUSY: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn ok(data: Value) -> Value {
    json!({ "value": { "success": true, "data": data } })
}

fn fail(code: &str, message: &str) -> Value {
    json!({
        "value": {
            "success": false,
            "error": {
                "code": code,
                "message": message,
                "status": 0,
                "retryable": false
            }
        }
    })
}

fn fail_api(err: ApiError) -> Value {
    json!({
        "value": {
            "success": false,
            "error": {
                "code": err.code,
                "message": err.message,
                "status": err.status,
                "retryable": err.retryable
            }
        }
    })
}

fn fail_crate(err: crate::Error) -> Value {
    json!({
        "value": {
            "success": false,
            "error": {
                "code": err.code,
                "message": err.message,
                "status": err.status,
                "retryable": err.retryable
            }
        }
    })
}

/// Handles the 5 Wave 2 B4-2 IPC channels owned by `morrow-mail-rules`:
/// `mail:vacationGet`, `mail:vacationPut`, `mail:listInboxRules`,
/// `mail:saveInboxRule`, and `mail:deleteInboxRule`.
pub fn dispatch(host: &mut dyn SpokeHost, channel: &str, payload: &Value) -> Option<Value> {
    match host.window() {
        Window::Main => {}
        Window::Reader => {
            if !matches!(
                channel,
                "mail:listInboxRules" | "mail:saveInboxRule" | "mail:deleteInboxRule"
            ) {
                return None;
            }
            let Some(seed) = host.reader_seed() else {
                return Some(fail("invalid", "Reader window is not bound."));
            };
            let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
            let req_acc = account_id_param(payload);
            if seed_acc.is_empty() || req_acc != seed_acc {
                return Some(fail("invalid", "Action does not belong to this reader."));
            }
        }
        Window::Compose | Window::Translate | Window::AiSetup | Window::ReceiptPdf => {
            return None;
        }
    }
    let reply = match channel {
        "mail:vacationGet" => handle_vacation_get(host, payload),
        "mail:vacationPut" => handle_vacation_put(host, payload),
        "mail:listInboxRules" => handle_list_inbox_rules(host, payload),
        "mail:saveInboxRule" => handle_save_inbox_rule(host, payload),
        "mail:deleteInboxRule" => handle_delete_inbox_rule(host, payload),
        _ => return None,
    };
    Some(reply)
}

fn account_id_param(payload: &Value) -> &str {
    payload["accountId"]
        .as_str()
        .or_else(|| payload["id"].as_str())
        .unwrap_or("")
}

struct VacationGuard {
    account_id: String,
}

impl Drop for VacationGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = VACATION_BUSY.lock() {
            set.remove(&self.account_id);
        }
    }
}

fn acquire_vacation_guard(account_id: &str) -> Result<VacationGuard, Value> {
    let mut set = VACATION_BUSY.lock().map_err(|_| {
        fail(
            "conflict",
            "Automatic reply settings are already being saved. Wait for that to finish.",
        )
    })?;
    if !set.insert(account_id.to_owned()) {
        return Err(fail(
            "conflict",
            "Automatic reply settings are already being saved. Wait for that to finish.",
        ));
    }
    Ok(VacationGuard {
        account_id: account_id.to_owned(),
    })
}

fn empty_vacation_settings() -> Value {
    json!({
        "mode": "disabled",
        "start": "",
        "end": "",
        "subject": "",
        "message": "",
        "externalMessage": "",
        "audience": "all",
        "restrictToDomain": false,
    })
}

fn vacation_view(account: &AccountRow, overrides: Value) -> Value {
    let provider = account.provider();
    let provider_label = if provider.is_empty() {
        "imap"
    } else {
        provider
    };
    let mut obj = serde_json::Map::new();
    obj.insert("accountId".into(), json!(account.id));
    obj.insert("email".into(), json!(account.email));
    obj.insert("provider".into(), json!(provider_label));
    obj.insert("transport".into(), json!("imap"));
    obj.insert("supported".into(), json!(false));
    obj.insert("canRead".into(), json!(false));
    obj.insert("canWrite".into(), json!(false));
    obj.insert("requiresReconnect".into(), json!(false));
    obj.insert("blocked".into(), json!(false));
    obj.insert("activeScript".into(), json!(""));
    obj.insert("extensions".into(), json!([]));
    obj.insert("revision".into(), json!(""));
    obj.insert("detail".into(), json!(""));
    obj.insert("scheduleWarning".into(), json!(""));
    obj.insert("settings".into(), empty_vacation_settings());
    if let Value::Object(map) = overrides {
        for (k, v) in map {
            obj.insert(k, v);
        }
    }
    Value::Object(obj)
}

fn project_sieve(account: &AccountRow, snap: &ManageSieveSnapshot) -> Value {
    let blocked = !snap.active.is_empty() && snap.active != MANAGESIEVE_SCRIPT_NAME;
    let parsed = if snap.script.is_empty() {
        None
    } else {
        parse_sieve_script(&snap.script)
    };
    let schedule_warning = if !snap.script.is_empty() && parsed.is_none() {
        "The server has a vacation script Morrow cannot edit safely. Disable remains available."
    } else {
        ""
    };
    let settings = if let Some(ref p) = parsed {
        json!({
            "mode": if snap.active == MANAGESIEVE_SCRIPT_NAME { p.mode } else { "disabled" },
            "start": p.start,
            "end": p.end,
            "subject": p.subject,
            "message": p.message,
            "externalMessage": "",
            "audience": "all",
            "restrictToDomain": false,
        })
    } else {
        empty_vacation_settings()
    };
    vacation_view(
        account,
        json!({
            "supported": true,
            "canRead": true,
            "canWrite": !blocked,
            "transport": "sieve",
            "blocked": blocked,
            "activeScript": snap.active,
            "extensions": snap.extensions,
            "revision": revision_of(&snap.script),
            "detail": if blocked {
                "This IMAP server already has an active Sieve script. Morrow will not replace it."
            } else {
                "Best-effort ManageSieve vacation. Replies continue while Morrow is closed. IMAP dates use whole UTC days, and every sender can receive a reply."
            },
            "scheduleWarning": schedule_warning,
            "settings": settings,
        }),
    )
}

fn is_valid_revision_hex(rev: Option<&str>) -> bool {
    rev.is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn check_account_current(
    host: &dyn SpokeHost,
    account: &AccountRow,
    conflict_msg: &str,
) -> Result<(), ApiError> {
    let current = with_mail_db_read(host, |db| Ok(account_by_id(db, &account.id)))?;
    let Some(current) = current else {
        return Err(ApiError::new("conflict", conflict_msg));
    };
    if current != *account {
        return Err(ApiError::new("conflict", conflict_msg));
    }
    Ok(())
}

fn vacation_identity_for_host(
    host: &dyn SpokeHost,
    account: &AccountRow,
) -> Result<Option<String>, ApiError> {
    with_mail_db_read(host, |db| Ok(vacation_identity(db, host, account)))
}

fn handle_vacation_get(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let acct_id = account_id_param(payload).to_owned();
    let account = match with_mail_db_read(host, |db| Ok(account_by_id(db, &acct_id))) {
        Ok(Some(a)) => a,
        Ok(None) => return fail("no_account", "Choose a connected mailbox."),
        Err(err) => return fail_api(err),
    };
    let _guard = match acquire_vacation_guard(&account.id) {
        Ok(g) => g,
        Err(resp) => return resp,
    };
    vacation_op(host, &account, None)
}

fn handle_vacation_put(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let acct_id = account_id_param(payload).to_owned();
    let account = match with_mail_db_read(host, |db| Ok(account_by_id(db, &acct_id))) {
        Ok(Some(a)) => a,
        Ok(None) => return fail("no_account", "Choose a connected mailbox."),
        Err(err) => return fail_api(err),
    };
    let _guard = match acquire_vacation_guard(&account.id) {
        Ok(g) => g,
        Err(resp) => return resp,
    };
    vacation_op(host, &account, Some(payload))
}

fn vacation_op(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    body: Option<&Value>,
) -> Value {
    let provider = account.provider();
    if provider == "google" || provider == "microsoft" {
        return provider_vacation(host, account, provider, body);
    }
    imap_vacation(host, account, body)
}

fn provider_vacation(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    provider: &str,
    body: Option<&Value>,
) -> Value {
    let (gate_ok, reason, _prov, _scopes, message) = gate_account(host, account, "vacation");
    if !gate_ok {
        if body.is_some() {
            return fail(reason, &message);
        }
        return ok(vacation_view(
            account,
            json!({
                "supported": true,
                "requiresReconnect": reason == "scope_missing" || reason == "google_client_changed",
                "detail": message,
            }),
        ));
    }

    let check_current = |h: &dyn SpokeHost| -> Result<(), ApiError> {
        check_account_current(
            h,
            account,
            "This mailbox connection changed. Refresh provider settings to check the result.",
        )
    };

    let overrides = TestLoopbackEndpoints::from_env();
    let read_url = if provider == "google" {
        crate::rules_store::gmail_vacation_url(&overrides)
    } else {
        crate::rules_store::graph_vacation_read_url(&overrides)
    };
    let write_url = if provider == "google" {
        crate::rules_store::gmail_vacation_url(&overrides)
    } else {
        crate::rules_store::graph_vacation_write_url(&overrides)
    };

    let described = if let Some(req_body) = body {
        if !is_valid_revision_hex(req_body["revision"].as_str()) {
            return fail("conflict", "Refresh provider settings before saving.");
        }
        let now = now_ms(&overrides);
        let mut out_payload = match build_payload(provider, req_body, now) {
            Ok(p) => p,
            Err(err) => return fail_crate(err),
        };
        let first = match api_json(
            host,
            account,
            "vacation",
            &read_url,
            "GET",
            None,
            check_current,
        ) {
            Ok(v) => v,
            Err(err) => return fail_api(err),
        };
        let first_rev = revision_of_json(&first);
        if first_rev != req_body["revision"].as_str().unwrap_or("") {
            return fail(
                "conflict",
                "Provider settings changed since you opened this page. Refresh and review them before saving.",
            );
        }
        let latest = match api_json(
            host,
            account,
            "vacation",
            &read_url,
            "GET",
            None,
            check_current,
        ) {
            Ok(v) => v,
            Err(err) => return fail_api(err),
        };
        if revision_of_json(&latest) != first_rev {
            return fail(
                "conflict",
                "Provider settings changed while you were saving. Refresh and review them before trying again.",
            );
        }
        if req_body["action"].as_str() == Some("disable") && provider == "google" {
            if let (Some(dst), Some(src)) = (out_payload.as_object_mut(), latest.as_object()) {
                for key in [
                    "responseSubject",
                    "responseBodyPlainText",
                    "responseBodyHtml",
                    "restrictToContacts",
                    "restrictToDomain",
                    "startTime",
                    "endTime",
                ] {
                    if let Some(val) = src.get(key) {
                        dst.insert(key.to_owned(), val.clone());
                    }
                }
            }
        }
        let method = if provider == "google" { "PUT" } else { "PATCH" };
        let written = match api_json(
            host,
            account,
            "vacation",
            &write_url,
            method,
            Some(&out_payload),
            check_current,
        ) {
            Ok(v) => v,
            Err(err) => {
                if err.code == "scope_missing" || err.code == "conflict" {
                    return fail_api(err);
                }
                return fail(
                    "provider",
                    "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                );
            }
        };
        let normalized =
            if provider == "microsoft" && written.get("automaticRepliesSetting").is_some() {
                &written["automaticRepliesSetting"]
            } else {
                &written
            };
        match describe_provider_vacation(provider, normalized) {
            Ok(d) => d,
            Err(err) => return fail_crate(err),
        }
    } else {
        let current = match api_json(
            host,
            account,
            "vacation",
            &read_url,
            "GET",
            None,
            check_current,
        ) {
            Ok(v) => v,
            Err(err) => return fail_api(err),
        };
        match describe_provider_vacation(provider, &current) {
            Ok(d) => d,
            Err(err) => return fail_crate(err),
        }
    };

    if let Err(err) = check_current(host) {
        return fail_api(err);
    }
    let transport = if provider == "google" {
        "gmail"
    } else {
        "graph"
    };
    ok(vacation_view(
        account,
        json!({
            "supported": true,
            "canRead": true,
            "canWrite": true,
            "transport": transport,
            "revision": described["revision"],
            "scheduleWarning": described["scheduleWarning"],
            "settings": described["settings"],
        }),
    ))
}

fn imap_vacation(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    body: Option<&Value>,
) -> Value {
    let password = host
        .read_secret(&account.id)
        .ok()
        .flatten()
        .unwrap_or_default();
    if password.is_empty() {
        let msg = "This mailbox has no password Morrow can use for a vacation script. Morrow will not send local automatic replies.";
        if body.is_some() {
            return fail("provider", msg);
        }
        return ok(vacation_view(
            account,
            json!({ "supported": false, "detail": msg }),
        ));
    }
    let before = match vacation_identity_for_host(host, account) {
        Ok(id) => id,
        Err(err) => return fail_api(err),
    };
    let current = match run_managesieve(account, &password, ManageSieveOp::Read) {
        Ok(s) => s,
        Err(err) => {
            if body.is_some() {
                return fail_api(err);
            }
            return ok(vacation_view(
                account,
                json!({ "supported": false, "detail": err.message }),
            ));
        }
    };
    if vacation_identity_for_host(host, account).ok() != Some(before.clone()) {
        return fail(
            "conflict",
            "This mailbox connection changed. Refresh settings.",
        );
    }
    let viewed = project_sieve(account, &current);
    let Some(req_body) = body else {
        return ok(viewed);
    };
    if !is_valid_revision_hex(req_body["revision"].as_str()) {
        return fail("conflict", "Refresh provider settings before saving.");
    }
    if revision_of(&current.script) != req_body["revision"].as_str().unwrap_or("") {
        return fail(
            "conflict",
            "Provider settings changed since you opened this page. Refresh and review them before saving.",
        );
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let change = match build_sieve(req_body, &current.extensions, now_ms(&overrides)) {
        Ok(c) => c,
        Err(err) => return fail_crate(err),
    };
    if !matches!(change, SieveChange::Disable) && viewed["canWrite"].as_bool() != Some(true) {
        return fail(
            "conflict",
            viewed["detail"].as_str().unwrap_or(
                "This IMAP server already has an active Sieve script. Morrow will not replace it.",
            ),
        );
    }
    let again = match run_managesieve(account, &password, ManageSieveOp::Read) {
        Ok(s) => s,
        Err(err) => return fail_api(err),
    };
    if revision_of(&again.script) != req_body["revision"].as_str().unwrap_or("")
        || vacation_identity_for_host(host, account).ok() != Some(before.clone())
    {
        return fail(
            "conflict",
            "Provider settings changed while you were saving. Refresh and review them before trying again.",
        );
    }
    let updated = match change {
        SieveChange::Disable => run_managesieve(account, &password, ManageSieveOp::Disable),
        SieveChange::Put { ref script } => run_managesieve(
            account,
            &password,
            ManageSieveOp::Put {
                script_body: script,
            },
        ),
    };
    let updated = match updated {
        Ok(s) => s,
        Err(err) => return fail_api(err),
    };
    if vacation_identity_for_host(host, account).ok() != Some(before) {
        return fail(
            "conflict",
            "This mailbox connection changed. Refresh provider settings to check the result.",
        );
    }
    ok(project_sieve(account, &updated))
}

fn handle_list_inbox_rules(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let acct_id = account_id_param(payload).to_owned();
    let account = match with_mail_db_read(host, |db| Ok(account_by_id(db, &acct_id))) {
        Ok(Some(a)) => a,
        Ok(None) => {
            return ok(json!({
                "api": false,
                "backend": "",
                "reason": "no_account",
                "message": "Connect an account to add inbox rules.",
                "rules": [],
                "destinations": [],
                "accountId": Value::Null,
            }));
        }
        Err(err) => return fail_api(err),
    };
    let backend = backend_for(&account);
    if backend == "imap" {
        let (rules, destinations) = match with_mail_db_read(host, |db| {
            let rules = list_local_rules(db, &account.id)?;
            let destinations: Vec<Value> = folders_for(db, &account.id)
                .into_iter()
                .filter(|f| !f.path.is_empty() && f.well_known != "inbox")
                .map(|f| {
                    json!({
                        "id": f.path,
                        "name": if f.name.is_empty() { f.path } else { f.name },
                        "wellKnown": f.well_known,
                    })
                })
                .collect();
            Ok((rules, destinations))
        }) {
            Ok(pair) => pair,
            Err(err) => return fail_api(err),
        };
        return ok(json!({
            "api": true,
            "backend": backend,
            "reason": "",
            "message": rules_message(backend),
            "rules": rules,
            "destinations": destinations,
            "accountId": account.id,
        }));
    }

    let (gate_ok, reason, _prov, granted_scopes, message) = gate_account(host, &account, "rules");
    if !gate_ok {
        return ok(json!({
            "api": false,
            "backend": backend,
            "reason": reason,
            "message": message,
            "rules": [],
            "destinations": [],
            "accountId": account.id,
            "grantedScopes": granted_scopes,
        }));
    }

    let check_current = |h: &dyn SpokeHost| -> Result<(), ApiError> {
        check_account_current(
            h,
            &account,
            "This mailbox connection changed. Refresh settings.",
        )
    };

    if backend == "gmail" {
        let destinations = match list_gmail_destinations(host, &account, check_current) {
            Ok(d) => d,
            Err(err) => return fail_api(err),
        };
        let mut rules = match list_gmail_rules(host, &account, check_current) {
            Ok(r) => r,
            Err(err) => return fail_api(err),
        };
        if let Err(err) = check_current(host) {
            return fail_api(err);
        }
        let acct_for_prune = account.id.clone();
        let rules_for_prune = rules.clone();
        let _ = with_mail_db_write(host, WritePriority::Background, move |db| {
            let _ = prune_stale_blocked_sender_rules(db, &acct_for_prune, &rules_for_prune);
            Ok(())
        });
        let blocked_map = match with_mail_db_read(host, |db| {
            list_blocked_sender_rules_map(db, &account.id)
        }) {
            Ok(m) => m,
            Err(err) => return fail_api(err),
        };
        annotate_rule_kinds(&mut rules, backend, &blocked_map);
        return ok(json!({
            "api": true,
            "backend": backend,
            "reason": "",
            "message": rules_message(backend),
            "rules": rules,
            "destinations": destinations,
            "accountId": account.id,
            "grantedScopes": granted_scopes,
        }));
    }

    let folders = match list_graph_folders(host, &account, check_current) {
        Ok(f) => f,
        Err(err) => return fail_api(err),
    };
    let archive_id = folders
        .iter()
        .find(|f| f["wellKnown"].as_str() == Some("archive"))
        .and_then(|f| f["id"].as_str())
        .unwrap_or("")
        .to_owned();
    let mut rules = match list_graph_rules(host, &account, &archive_id, check_current) {
        Ok(r) => r,
        Err(err) => return fail_api(err),
    };
    if let Err(err) = check_current(host) {
        return fail_api(err);
    }
    let acct_for_prune = account.id.clone();
    let rules_for_prune = rules.clone();
    let _ = with_mail_db_write(host, WritePriority::Background, move |db| {
        let _ = prune_stale_blocked_sender_rules(db, &acct_for_prune, &rules_for_prune);
        Ok(())
    });
    let blocked_map = match with_mail_db_read(host, |db| {
        list_blocked_sender_rules_map(db, &account.id)
    }) {
        Ok(m) => m,
        Err(err) => return fail_api(err),
    };
    annotate_rule_kinds(&mut rules, backend, &blocked_map);
    let destinations: Vec<Value> = folders
        .into_iter()
        .filter(|f| f["wellKnown"].as_str() != Some("inbox"))
        .collect();
    ok(json!({
        "api": true,
        "backend": backend,
        "reason": "",
        "message": rules_message(backend),
        "rules": rules,
        "destinations": destinations,
        "accountId": account.id,
        "grantedScopes": granted_scopes,
    }))
}

fn mark_block_sender_reply(mut rule: Value, addr: &str, deduplicated: bool) -> Value {
    if let Some(obj) = rule.as_object_mut() {
        obj.insert("kind".into(), json!("block_sender"));
        obj.insert("blockedSender".into(), json!(addr));
        obj.insert("deduplicated".into(), json!(deduplicated));
    }
    rule
}

fn handle_save_block_sender_rule(
    host: &mut dyn SpokeHost,
    account: &AccountRow,
    backend: &str,
    rule_input: &Value,
) -> Value {
    if rule_input
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return fail(
            "invalid",
            "Blocked sender rules cannot be edited. Unblock and add a new one.",
        );
    }
    let match_src = &rule_input["match"];
    if !match_src["to"].as_str().unwrap_or("").trim().is_empty()
        || !match_src["subject"]
            .as_str()
            .unwrap_or("")
            .trim()
            .is_empty()
        || !match_src["text"].as_str().unwrap_or("").trim().is_empty()
        || !matches!(match_src.get("hasAttachment"), None | Some(Value::Null))
            && match_src["hasAttachment"].as_str() != Some("")
    {
        return fail(
            "invalid",
            "Blocked sender rules can only match a single sender email address.",
        );
    }
    let raw_from = match_src["from"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| rule_input["senderEmail"].as_str())
        .or_else(|| rule_input["blockedSender"].as_str())
        .unwrap_or("");
    let addr = match normalize_block_sender_email(raw_from) {
        Ok(a) => a,
        Err(err) => return fail_api(err),
    };
    if let Err(err) = with_mail_db_read(host, |db| assert_not_self_block(db, &addr)) {
        return fail_api(err);
    }

    if backend == "imap" {
        let acct_id = account.id.clone();
        let addr_owned = addr.clone();
        let outcome = with_mail_db_write(host, WritePriority::Foreground, move |db| {
            let folders = folders_for(db, &acct_id);
            let junk_path = folders
                .iter()
                .find(|f| !f.path.is_empty() && f.well_known.eq_ignore_ascii_case("junkemail"))
                .map(|f| f.path.clone());
            let has_trash = folders
                .iter()
                .any(|f| !f.path.is_empty() && f.well_known.eq_ignore_ascii_case("deleteditems"));
            if junk_path.is_none() && !has_trash {
                return Err(ApiError::new(
                    "invalid",
                    "This IMAP server has no Junk or Trash folder. Create a “Junk” folder first.",
                ));
            }
            let existing = list_local_rules(db, &acct_id)?;
            let junk_ref = junk_path.as_deref().unwrap_or("");
            let found = existing
                .iter()
                .find(|r| {
                    r["kind"].as_str() == Some("block_sender")
                        && is_equivalent_block_sender_rule(r, &addr_owned, "imap", junk_ref, false)
                })
                .or_else(|| {
                    existing
                        .iter()
                        .find(|r| is_equivalent_block_sender_rule(r, &addr_owned, "imap", junk_ref, false))
                })
                .cloned();
            if let Some(existing_rule) = found {
                let rule_id = existing_rule["id"].as_str().unwrap_or("").to_owned();
                let updated = if existing_rule["enabled"].as_bool() == Some(false) {
                    enable_local_rule(db, &acct_id, &rule_id)?
                } else {
                    existing_rule
                };
                upsert_blocked_sender_rule(db, &acct_id, &rule_id, &addr_owned)?;
                return Ok(mark_block_sender_reply(updated, &addr_owned, true));
            }

            let norm = NormalizedRule {
                id: String::new(),
                name: format!("{BLOCKED_SENDER_PREFIX}{addr_owned}"),
                enabled: true,
                from: addr_owned.clone(),
                to: String::new(),
                subject: String::new(),
                text: String::new(),
                has_attachment: None,
                mark_read: true,
                star: false,
                archive: false,
                trash: junk_path.is_none(),
                move_to_id: junk_path.unwrap_or_default(),
                add_label_ids: Vec::new(),
                stop_processing: true,
            };
            let saved = save_local_rule(db, &acct_id, &norm)?;
            let rule_id = saved["id"].as_str().unwrap_or("").to_owned();
            upsert_blocked_sender_rule(db, &acct_id, &rule_id, &addr_owned)?;
            Ok(mark_block_sender_reply(saved, &addr_owned, false))
        });
        return match outcome {
            Ok(val) => ok(val),
            Err(err) => fail_api(err),
        };
    }

    let (gate_ok, reason, _prov, _scopes, message) = gate_account(host, account, "rules");
    if !gate_ok {
        return fail(reason, &message);
    }
    let check_current = |h: &dyn SpokeHost| -> Result<(), ApiError> {
        check_account_current(
            h,
            account,
            "This mailbox connection changed. Refresh settings.",
        )
    };

    if backend == "gmail" {
        let existing = match list_gmail_rules(host, account, check_current) {
            Ok(r) => r,
            Err(err) => return fail_api(err),
        };
        if let Some(found) = existing
            .into_iter()
            .find(|r| is_equivalent_block_sender_rule(r, &addr, "gmail", "", true))
        {
            if let Err(err) = check_current(host) {
                return fail_api(err);
            }
            let rule_id = found["id"].as_str().unwrap_or("").to_owned();
            let acct_id = account.id.clone();
            let addr_owned = addr.clone();
            if let Err(err) = with_mail_db_write(host, WritePriority::Foreground, move |db| {
                upsert_blocked_sender_rule(db, &acct_id, &rule_id, &addr_owned)
            }) {
                return fail_api(err);
            }
            return ok(mark_block_sender_reply(found, &addr, true));
        }
        let norm = NormalizedRule {
            id: String::new(),
            name: String::new(),
            enabled: true,
            from: addr.clone(),
            to: String::new(),
            subject: String::new(),
            text: String::new(),
            has_attachment: None,
            mark_read: true,
            star: false,
            archive: false,
            trash: true,
            move_to_id: String::new(),
            add_label_ids: Vec::new(),
            stop_processing: false,
        };
        let created = match save_gmail_rule(host, account, &norm, check_current) {
            Ok(c) => c,
            Err(err) => return fail_api(err),
        };
        if let Err(err) = check_current(host) {
            return fail_api(err);
        }
        let rule_id = created["id"].as_str().unwrap_or("").to_owned();
        let acct_id = account.id.clone();
        let addr_owned = addr.clone();
        if let Err(err) = with_mail_db_write(host, WritePriority::Foreground, move |db| {
            upsert_blocked_sender_rule(db, &acct_id, &rule_id, &addr_owned)
        }) {
            return fail_api(err);
        }
        return ok(mark_block_sender_reply(created, &addr, false));
    }

    let folders = match list_graph_folders(host, account, check_current) {
        Ok(f) => f,
        Err(err) => return fail_api(err),
    };
    let archive_id = folders
        .iter()
        .find(|f| f["wellKnown"].as_str() == Some("archive"))
        .and_then(|f| f["id"].as_str())
        .unwrap_or("")
        .to_owned();
    let junk_id = folders
        .iter()
        .find(|f| f["wellKnown"].as_str() == Some("junkemail"))
        .and_then(|f| f["id"].as_str())
        .unwrap_or("")
        .to_owned();
    let existing = match list_graph_rules(host, account, &archive_id, check_current) {
        Ok(r) => r,
        Err(err) => return fail_api(err),
    };
    if let Some(found) = existing
        .iter()
        .find(|r| is_equivalent_block_sender_rule(r, &addr, "microsoft", &junk_id, true))
        .cloned()
    {
        if let Err(err) = check_current(host) {
            return fail_api(err);
        }
        let rule_id = found["id"].as_str().unwrap_or("").to_owned();
        let acct_id = account.id.clone();
        let addr_owned = addr.clone();
        if let Err(err) = with_mail_db_write(host, WritePriority::Foreground, move |db| {
            upsert_blocked_sender_rule(db, &acct_id, &rule_id, &addr_owned)
        }) {
            return fail_api(err);
        }
        return ok(mark_block_sender_reply(found, &addr, true));
    }

    let sequence = existing
        .iter()
        .filter_map(|r| r["sequence"].as_i64())
        .max()
        .unwrap_or(0)
        + 1;
    let norm = NormalizedRule {
        id: String::new(),
        name: format!("{BLOCKED_SENDER_PREFIX}{addr}"),
        enabled: true,
        from: addr.clone(),
        to: String::new(),
        subject: String::new(),
        text: String::new(),
        has_attachment: None,
        mark_read: true,
        star: false,
        archive: false,
        trash: junk_id.is_empty(),
        move_to_id: junk_id,
        add_label_ids: Vec::new(),
        stop_processing: true,
    };
    let created = match create_graph_rule_with_sequence(
        host,
        account,
        &norm,
        sequence,
        &archive_id,
        check_current,
    ) {
        Ok(c) => c,
        Err(err) => return fail_api(err),
    };
    if let Err(err) = check_current(host) {
        return fail_api(err);
    }
    let rule_id = created["id"].as_str().unwrap_or("").to_owned();
    let acct_id = account.id.clone();
    let addr_owned = addr.clone();
    if let Err(err) = with_mail_db_write(host, WritePriority::Foreground, move |db| {
        upsert_blocked_sender_rule(db, &acct_id, &rule_id, &addr_owned)
    }) {
        return fail_api(err);
    }
    ok(mark_block_sender_reply(created, &addr, false))
}

fn cleanup_blocked_sender_rule_best_effort(
    host: &mut dyn SpokeHost,
    op: &str,
    backend: &str,
    account_id: &str,
    rule_id: &str,
) {
    let acct_id = account_id.to_owned();
    let rid = rule_id.to_owned();
    if let Err(err) = with_mail_db_write(host, WritePriority::Foreground, move |db| {
        delete_blocked_sender_rule(db, &acct_id, &rid)
    }) {
        host.diagnostics_note(
            "mail_rules.blocked_sender_cleanup",
            &format!(
                "warning: {op} ({backend}) committed remotely, but local blocked_sender_rules cleanup failed ({}): {}",
                err.code, err.message
            ),
        );
    }
}

fn handle_save_inbox_rule(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let acct_id = account_id_param(payload).to_owned();
    let account = match with_mail_db_read(host, |db| Ok(account_by_id(db, &acct_id))) {
        Ok(Some(a)) => a,
        Ok(None) => return fail("no_account", "Connect the mailbox first."),
        Err(err) => return fail_api(err),
    };
    let backend = backend_for(&account);
    match payload["rule"].get("kind") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.is_empty() || s == "general" => {}
        Some(Value::String(s)) if s == "block_sender" => {
            return handle_save_block_sender_rule(host, &account, backend, &payload["rule"]);
        }
        _ => return fail("invalid", "Unsupported rule kind."),
    }
    let normalized = match normalize_draft(&payload["rule"], backend) {
        Ok(n) => n,
        Err(err) => return fail_api(err),
    };
    if backend == "imap" {
        let acct_id = account.id.clone();
        return match with_mail_db_write(host, WritePriority::Foreground, move |db| {
            save_local_rule(db, &acct_id, &normalized)
        }) {
            Ok(saved) => ok(saved),
            Err(err) => fail_api(err),
        };
    }

    let (gate_ok, reason, _prov, _scopes, message) = gate_account(host, &account, "rules");
    if !gate_ok {
        return fail(reason, &message);
    }

    let check_current = |h: &dyn SpokeHost| -> Result<(), ApiError> {
        check_account_current(
            h,
            &account,
            "This mailbox connection changed. Refresh settings.",
        )
    };

    if backend == "gmail" {
        return match save_gmail_rule(host, &account, &normalized, check_current) {
            Ok(saved) => {
                if !normalized.id.is_empty() {
                    cleanup_blocked_sender_rule_best_effort(
                        host,
                        "mail:saveInboxRule",
                        backend,
                        &account.id,
                        &normalized.id,
                    );
                }
                ok(saved)
            }
            Err(err) => fail_api(err),
        };
    }
    let folders = match list_graph_folders(host, &account, check_current) {
        Ok(f) => f,
        Err(err) => return fail_api(err),
    };
    let archive_id = folders
        .iter()
        .find(|f| f["wellKnown"].as_str() == Some("archive"))
        .and_then(|f| f["id"].as_str())
        .unwrap_or("")
        .to_owned();
    match save_graph_rule(host, &account, &normalized, &archive_id, check_current) {
        Ok(saved) => {
            if !normalized.id.is_empty() {
                cleanup_blocked_sender_rule_best_effort(
                    host,
                    "mail:saveInboxRule",
                    backend,
                    &account.id,
                    &normalized.id,
                );
            }
            ok(saved)
        }
        Err(err) => fail_api(err),
    }
}

fn handle_delete_inbox_rule(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let acct_id = account_id_param(payload).to_owned();
    let account = match with_mail_db_read(host, |db| Ok(account_by_id(db, &acct_id))) {
        Ok(Some(a)) => a,
        Ok(None) => return fail("no_account", "Connect the mailbox first."),
        Err(err) => return fail_api(err),
    };
    let raw_rule_id = payload["ruleId"]
        .as_str()
        .or_else(|| payload["id"].as_str())
        .unwrap_or("");
    if raw_rule_id.trim().is_empty() {
        return fail("invalid", "Choose a rule.");
    }
    let rule_id = clean_rule_id(raw_rule_id);
    if rule_id.is_empty() {
        return fail("invalid", "That rule id is not valid.");
    }
    let backend = backend_for(&account);
    if backend == "imap" {
        let acct_id = account.id.clone();
        let rid = rule_id.clone();
        return match with_mail_db_write(host, WritePriority::Foreground, move |db| {
            delete_local_rule(db, &acct_id, &rid)
        }) {
            Ok(()) => ok(json!({ "id": rule_id, "deleted": true })),
            Err(err) => fail_api(err),
        };
    }

    let (gate_ok, reason, _prov, _scopes, message) = gate_account(host, &account, "rules");
    if !gate_ok {
        return fail(reason, &message);
    }

    let check_current = |h: &dyn SpokeHost| -> Result<(), ApiError> {
        check_account_current(
            h,
            &account,
            "This mailbox connection changed. Refresh settings.",
        )
    };

    let res = if backend == "gmail" {
        delete_gmail_rule(host, &account, &rule_id, check_current)
    } else {
        delete_graph_rule(host, &account, &rule_id, check_current)
    };
    match res {
        Ok(()) => {
            cleanup_blocked_sender_rule_best_effort(
                host,
                "mail:deleteInboxRule",
                backend,
                &account.id,
                &rule_id,
            );
            ok(json!({ "id": rule_id, "deleted": true }))
        }
        Err(err) => fail_api(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::net::tests::ENV_LOCK;

    struct TestHost {
        dir: PathBuf,
        secrets: Mutex<HashMap<String, String>>,
        events: Vec<(String, Value)>,
        diagnostics: Vec<(String, String)>,
        window: Window,
    }

    impl TestHost {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("morrow-b42-rules-{name}-{nanos}"));
            std::fs::create_dir_all(&dir).unwrap();
            let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                    id TEXT PRIMARY KEY,
                    email TEXT NOT NULL,
                    username TEXT NOT NULL,
                    profile TEXT NOT NULL,
                    imap_host TEXT NOT NULL,
                    imap_port INTEGER NOT NULL,
                    imap_tls INTEGER NOT NULL,
                    smtp_host TEXT NOT NULL,
                    smtp_port INTEGER NOT NULL,
                    smtp_tls INTEGER NOT NULL,
                    delimiter TEXT NOT NULL DEFAULT '/',
                    auth_error TEXT,
                    created_at INTEGER NOT NULL,
                    display_name TEXT,
                    label TEXT,
                    auth_kind TEXT NOT NULL DEFAULT 'password',
                    mail_transport TEXT NOT NULL DEFAULT 'imap',
                    gmail_generation INTEGER
                 );
                 CREATE TABLE folders (
                    account_id TEXT NOT NULL,
                    path TEXT NOT NULL,
                    name TEXT NOT NULL,
                    well_known TEXT,
                    uid_validity INTEGER,
                    unread INTEGER NOT NULL DEFAULT 0,
                    total INTEGER NOT NULL DEFAULT 0,
                    synced_at INTEGER,
                    uid_cursor INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (account_id, path)
                 );",
            )
            .unwrap();
            Self {
                dir,
                secrets: Mutex::new(HashMap::new()),
                events: Vec::new(),
                diagnostics: Vec::new(),
                window: Window::Main,
            }
        }
    }

    impl Drop for TestHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl SpokeHost for TestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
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
            Ok(self.secrets.lock().unwrap().get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .lock()
                .unwrap()
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.lock().unwrap().remove(account).is_some())
        }
        fn diagnostics_note(&mut self, stage: &str, message: &str) {
            self.diagnostics.push((stage.to_owned(), message.to_owned()));
        }
    }

    #[test]
    fn imap_inbox_rules_crud_and_unknown_channel() {
        let mut host = TestHost::new("imap-rules");
        assert!(dispatch(&mut host, "mail:unknownChannel", &json!({})).is_none());

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
             VALUES ('imap-1', 'ada@example.test', 'ada@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 465, 1, 100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders (account_id, path, name, well_known, uid_cursor) VALUES
             ('imap-1', 'INBOX', 'Inbox', 'inbox', 42),
             ('imap-1', 'Archive', 'Archive', 'archive', 0),
             ('imap-1', 'Work', 'Work', NULL, 0),
             ('imap-1', 'Trash', 'Trash', 'deleteditems', 0)",
            [],
        )
        .unwrap();
        drop(db);

        let listed = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "imap-1" }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true);
        assert_eq!(listed["value"]["data"]["backend"], "imap");
        assert_eq!(
            listed["value"]["data"]["destinations"]
                .as_array()
                .unwrap()
                .len(),
            3
        );

        let saved = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-1",
                "rule": {
                    "name": "Move work",
                    "match": { "from": "boss@example.test" },
                    "actions": { "markRead": true, "moveToId": "Work" }
                }
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true);
        assert_eq!(saved["value"]["data"]["sinceUid"], 42);
        let rule_id = saved["value"]["data"]["id"].as_str().unwrap().to_owned();

        let deleted = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "imap-1", "ruleId": rule_id }),
        )
        .unwrap();
        assert_eq!(deleted["value"]["success"], true);
        assert_eq!(deleted["value"]["data"]["deleted"], true);
    }

    #[test]
    fn managesieve_vacation_get_put_disable_and_conflict() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let mut host = TestHost::new("sieve-ipc");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
             VALUES ('imap-2', 'ada@example.test', 'ada@example.test', 'custom', '127.0.0.1', 993, 1, '127.0.0.1', 465, 1, 100)",
            [],
        )
        .unwrap();
        drop(db);
        host.write_secret("imap-2", "s3cr3t").unwrap();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let stored = std::sync::Arc::new(Mutex::new((String::new(), String::new())));
            for conn_idx in 0..7 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                sock.write_all(b"\"IMPLEMENTATION\" \"TestSieve\"\r\n\"STARTTLS\"\r\nOK\r\n")
                    .unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    if cmd == "STARTTLS" {
                        sock.write_all(b"OK \"Begin TLS\"\r\n\"SIEVE\" \"vacation date relational\"\r\n\"SASL\" \"PLAIN\"\r\nOK\r\n").unwrap();
                    } else if cmd.starts_with("AUTHENTICATE ") {
                        sock.write_all(b"OK\r\n").unwrap();
                    } else if cmd == "LISTSCRIPTS" {
                        let st = stored.lock().unwrap();
                        if !st.1.is_empty() {
                            sock.write_all(format!("\"{}\" ACTIVE\r\n", st.1).as_bytes())
                                .unwrap();
                        } else if !st.0.is_empty() {
                            sock.write_all(b"\"morrow-vacation\"\r\n").unwrap();
                        }
                        sock.write_all(b"OK\r\n").unwrap();
                    } else if cmd.starts_with("GETSCRIPT ") {
                        let body = stored.lock().unwrap().0.clone();
                        sock.write_all(
                            format!("{{{}}}\r\n{}\r\nOK\r\n", body.len(), body).as_bytes(),
                        )
                        .unwrap();
                    } else if cmd.starts_with("PUTSCRIPT ") {
                        let l_start = cmd.rfind('{').unwrap() + 1;
                        let l_end = cmd.rfind('+').unwrap();
                        let len: usize = cmd[l_start..l_end].parse().unwrap();
                        let mut buf = vec![0u8; len];
                        reader.read_exact(&mut buf).unwrap();
                        let mut crlf = String::new();
                        reader.read_line(&mut crlf).unwrap();
                        stored.lock().unwrap().0 = String::from_utf8(buf).unwrap();
                        sock.write_all(b"OK\r\n").unwrap();
                    } else if cmd.starts_with("SETACTIVE ") {
                        let name = cmd
                            .trim_start_matches("SETACTIVE ")
                            .trim()
                            .trim_matches('"')
                            .to_owned();
                        stored.lock().unwrap().1 = name;
                        sock.write_all(b"OK\r\n").unwrap();
                    } else if cmd.starts_with("DELETESCRIPT ") {
                        stored.lock().unwrap().0.clear();
                        sock.write_all(b"OK\r\n").unwrap();
                    } else if cmd == "LOGOUT" {
                        sock.write_all(b"OK\r\n").unwrap();
                        break;
                    }
                }
                let _ = conn_idx;
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "sievePort": port }).to_string(),
        );

        let get1 = dispatch(
            &mut host,
            "mail:vacationGet",
            &json!({ "accountId": "imap-2" }),
        )
        .unwrap();
        assert_eq!(get1["value"]["success"], true);
        assert_eq!(get1["value"]["data"]["supported"], true);
        assert_eq!(get1["value"]["data"]["canWrite"], true);
        let rev1 = get1["value"]["data"]["revision"]
            .as_str()
            .unwrap()
            .to_owned();

        let put1 = dispatch(
            &mut host,
            "mail:vacationPut",
            &json!({
                "accountId": "imap-2",
                "confirmed": true,
                "action": "save",
                "mode": "always",
                "subject": "Away",
                "message": "Back Monday",
                "externalMessage": "",
                "audience": "all",
                "restrictToDomain": false,
                "revision": rev1,
            }),
        )
        .unwrap();
        assert_eq!(put1["value"]["success"], true);
        assert_eq!(put1["value"]["data"]["settings"]["mode"], "always");
        assert_eq!(put1["value"]["data"]["settings"]["subject"], "Away");
        assert_eq!(put1["value"]["data"]["settings"]["message"], "Back Monday");
        let rev2 = put1["value"]["data"]["revision"]
            .as_str()
            .unwrap()
            .to_owned();

        let put2 = dispatch(
            &mut host,
            "mail:vacationPut",
            &json!({
                "accountId": "imap-2",
                "confirmed": true,
                "action": "disable",
                "revision": rev2,
            }),
        )
        .unwrap();
        assert_eq!(put2["value"]["success"], true);
        assert_eq!(put2["value"]["data"]["settings"]["mode"], "disabled");

        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        server.join().unwrap();
    }

    #[test]
    fn gmail_and_graph_vacation_and_rules_ipc_with_token_refresh() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let mut host = TestHost::new("remote-rules");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES
             ('g-1', 'ada@gmail.com', 'ada@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'gmail_api'),
             ('m-1', 'bob@outlook.com', 'bob@outlook.com', 'outlook', 'outlook.office365.com', 993, 1, 'smtp.office365.com', 587, 1, 200, 'oauth2', 'imap')",
            [],
        )
        .unwrap();
        drop(db);

        let cid = "test-client.apps.googleusercontent.com";
        let g_grant = json!({
            "provider": "google",
            "purpose": "imap",
            "accessToken": "stale-g",
            "refreshToken": "rt-g",
            "expiresAtMs": 1_000,
            "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic",
            "googleClientId": cid,
        });
        host.write_secret("g-1", &g_grant.to_string()).unwrap();

        let m_grant = json!({
            "provider": "microsoft",
            "purpose": "bundle",
            "accessToken": "fresh-m",
            "refreshToken": "rt-m",
            "expiresAtMs": 9_999_999_999_999i64,
            "grantedScopes": "offline_access User.Read Mail.ReadWrite MailboxSettings.ReadWrite",
        });
        host.write_secret("m-1:bundle", &m_grant.to_string())
            .unwrap();

        let token_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let token_port = token_srv.local_addr().unwrap().port();
        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();

        let t_handle = thread::spawn(move || {
            let (mut s, _) = token_srv.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let body = r#"{"access_token":"fresh-g","expires_in":3600}"#;
            s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });

        let a_handle = thread::spawn(move || {
            for _ in 0..7 {
                let (mut s, _) = api_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = rest.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_bytes = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body_bytes).unwrap();
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let method = req_line.split_whitespace().next().unwrap_or("");
                let resp_body = match (method, target) {
                    ("GET", "/gmail/v1/users/me/settings/vacation") => {
                        r#"{"enableAutoReply":false,"responseSubject":"","responseBodyPlainText":""}"#.to_owned()
                    }
                    ("GET", "/gmail/v1/users/me/labels") => {
                        r#"{"labels":[{"id":"Label_1","name":"VIP","type":"user","editable":true}]}"#.to_owned()
                    }
                    ("GET", "/gmail/v1/users/me/settings/filters") => {
                        r#"{"filter":[{"id":"f1","criteria":{"from":"alerts@example.test"},"action":{"addLabelIds":["STARRED"]}}]}"#.to_owned()
                    }
                    ("POST", "/gmail/v1/users/me/settings/filters") => {
                        r#"{"id":"f2","criteria":{"from":"news@example.test"},"action":{"removeLabelIds":["UNREAD"]}}"#.to_owned()
                    }
                    ("GET", "/v1.0/me/mailFolders?$top=100") => {
                        r#"{"value":[{"id":"arch-1","displayName":"Archive","wellKnownName":"archive"},{"id":"inbox-1","displayName":"Inbox","wellKnownName":"inbox"}]}"#.to_owned()
                    }
                    ("GET", "/v1.0/me/mailFolders/inbox/messageRules") => {
                        r#"{"value":[{"id":"mr1","displayName":"Archiver","sequence":1,"isEnabled":true,"conditions":{"senderContains":["boss@example.test"]},"actions":{"moveToFolder":"arch-1","stopProcessingRules":true}}]}"#.to_owned()
                    }
                    ("DELETE", "/v1.0/me/mailFolders/inbox/messageRules/mr1") => String::new(),
                    _ => r#"{"error":"unexpected"}"#.to_owned(),
                };
                let status = if method == "DELETE" {
                    "204 No Content"
                } else {
                    "200 OK"
                };
                s.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{resp_body}",
                        resp_body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": cid, "client_secret": "g-sec" } }).to_string(),
        );
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "tokenPort": token_port, "gmailPort": api_port, "graphPort": api_port, "nowMs": 10_000 }).to_string(),
        );

        let g_vac = dispatch(
            &mut host,
            "mail:vacationGet",
            &json!({ "accountId": "g-1" }),
        )
        .unwrap();
        assert_eq!(g_vac["value"]["success"], true);
        assert_eq!(g_vac["value"]["data"]["transport"], "gmail");
        // Token refresh persisted fresh-g
        assert!(host
            .read_secret("g-1")
            .unwrap()
            .unwrap()
            .contains("fresh-g"));

        let g_rules = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "g-1" }),
        )
        .unwrap();
        assert_eq!(g_rules["value"]["success"], true);
        assert_eq!(g_rules["value"]["data"]["rules"][0]["id"], "f1");

        let g_save = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "g-1",
                "rule": { "match": { "from": "news@example.test" }, "actions": { "markRead": true } }
            }),
        )
        .unwrap();
        assert_eq!(g_save["value"]["success"], true);
        assert_eq!(g_save["value"]["data"]["id"], "f2");

        let m_rules = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "m-1" }),
        )
        .unwrap();
        assert_eq!(m_rules["value"]["success"], true);
        assert_eq!(
            m_rules["value"]["data"]["rules"][0]["actions"]["archive"],
            true
        );

        let m_del = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "m-1", "ruleId": "mr1" }),
        )
        .unwrap();
        assert_eq!(m_del["value"]["success"], true);

        std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        t_handle.join().unwrap();
        a_handle.join().unwrap();
    }

    #[test]
    fn non_main_windows_are_rejected() {
        const CHANNELS: [&str; 5] = [
            "mail:vacationGet",
            "mail:vacationPut",
            "mail:listInboxRules",
            "mail:saveInboxRule",
            "mail:deleteInboxRule",
        ];

        let mut host = TestHost::new("window-guard");
        for blocked in [
            Window::Compose,
            Window::AiSetup,
            Window::Translate,
            Window::ReceiptPdf,
        ] {
            host.window = blocked;
            for ch in CHANNELS {
                assert!(
                    dispatch(&mut host, ch, &json!({})).is_none(),
                    "{blocked:?} must reject {ch}"
                );
            }
        }

        host.window = Window::Reader;
        for blocked_reader in ["mail:vacationGet", "mail:vacationPut"] {
            assert!(
                dispatch(&mut host, blocked_reader, &json!({ "accountId": "acct-1" })).is_none(),
                "Reader without inbox-rule channel must reject {blocked_reader}"
            );
        }
        // Unbound reader or cross-account inbox-rule calls fail closed.
        assert_eq!(
            dispatch(
                &mut host,
                "mail:listInboxRules",
                &json!({ "accountId": "acct-1" })
            )
            .unwrap()["value"]["success"],
            false
        );

        struct ScopedRulesReader<'a> {
            dir: &'a Path,
            seed: Option<Value>,
        }
        impl SpokeHost for ScopedRulesReader<'_> {
            fn profile_dir(&self) -> Option<&Path> {
                Some(self.dir)
            }
            fn window(&self) -> Window {
                Window::Reader
            }
            fn reader_seed(&self) -> Option<&Value> {
                self.seed.as_ref()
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
        let seed_host = TestHost::new("reader-rules-seed");
        let db = Connection::open(seed_host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
             VALUES ('imap-1', 'ada@example.test', 'ada@example.test', 'custom', '127.0.0.1', 993, 1, '127.0.0.1', 465, 1, 100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders (account_id, path, name, well_known, uid_cursor) VALUES ('imap-1', 'Work', 'Work', '', 42)",
            [],
        )
        .unwrap();
        drop(db);
        let mut rhost = ScopedRulesReader {
            dir: &seed_host.dir,
            seed: Some(json!({ "accountId": "imap-1", "messageId": "m-1" })),
        };
        assert_eq!(
            dispatch(
                &mut rhost,
                "mail:listInboxRules",
                &json!({ "accountId": "acct-other" })
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );
        assert_eq!(
            dispatch(
                &mut rhost,
                "mail:saveInboxRule",
                &json!({ "accountId": "acct-other" })
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );
        assert_eq!(
            dispatch(
                &mut rhost,
                "mail:deleteInboxRule",
                &json!({ "accountId": "acct-other" })
            )
            .unwrap()["value"]["error"]["code"],
            "invalid"
        );
        let listed = dispatch(
            &mut rhost,
            "mail:listInboxRules",
            &json!({ "accountId": "imap-1" }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true);
        let saved = dispatch(
            &mut rhost,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-1",
                "rule": {
                    "name": "Reader Rule",
                    "match": { "from": "news@example.test" },
                    "actions": { "markRead": true }
                }
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true);
        let rule_id = saved["value"]["data"]["id"].as_str().unwrap().to_owned();
        let deleted = dispatch(
            &mut rhost,
            "mail:deleteInboxRule",
            &json!({ "accountId": "imap-1", "ruleId": rule_id }),
        )
        .unwrap();
        assert_eq!(deleted["value"]["success"], true);
    }

    #[test]
    fn block_sender_normalization_and_self_block_guard() {
        assert_eq!(
            normalize_block_sender_email("  HR Dept <HR@Example.COM> ").unwrap(),
            "hr@example.com"
        );
        assert_eq!(
            normalize_block_sender_email("<Promo+Tag@sub.example.test>").unwrap(),
            "promo+tag@sub.example.test"
        );
        for bad in [
            "",
            "not-an-email",
            "a@b.com OR c@d.com",
            "a@b.com, c@d.com",
            "\"a\"@b.com",
            "a(comment)@b.com",
            "from:a@b.com",
            "alice@x.com <bob@y.com>",
            "a@b",
            "a@b..com",
            "a@b.com\nBcc: c@d.com",
        ] {
            assert!(
                normalize_block_sender_email(bad).is_err(),
                "expected invalid for {bad:?}"
            );
        }

        let mut host = TestHost::new("self-block");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute("ALTER TABLE accounts ADD COLUMN send_as_json TEXT", [])
            .unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, send_as_json)
             VALUES
             ('a1', 'Primary@Example.com', 'login-alias@example.com', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 465, 1, 100, ?1),
             ('a2', 'second@example.test', 'second-user', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 465, 1, 200, NULL)",
            [json!({
                "identities": [{ "email": "SendAs.Alias@Example.COM" }],
                "aliases": [{ "address": "team-alias@example.com" }]
            })
            .to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders (account_id, path, name, well_known, uid_cursor)
             VALUES ('a2', 'Junk', 'Junk', 'junkemail', 0)",
            [],
        )
        .unwrap();
        drop(db);

        for own in [
            "primary@example.com",
            "LOGIN-ALIAS@example.com",
            "SendAs.Alias@example.com",
            "Team Alias <team-alias@example.com>",
            "second@example.test",
        ] {
            let reply = dispatch(
                &mut host,
                "mail:saveInboxRule",
                &json!({
                    "accountId": "a2",
                    "rule": { "kind": "block_sender", "match": { "from": own } }
                }),
            )
            .unwrap();
            assert_eq!(reply["value"]["success"], false);
            assert_eq!(
                reply["value"]["error"]["code"], "self_block",
                "expected self_block for {own}"
            );
        }
    }

    #[test]
    fn imap_block_sender_destination_dedup_isolation_and_delete() {
        let mut host = TestHost::new("imap-block-sender");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
             VALUES
             ('imap-junk', 'u1@example.test', 'u1@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 465, 1, 100),
             ('imap-trash', 'u2@example.test', 'u2@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 465, 1, 200),
             ('imap-none', 'u3@example.test', 'u3@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 465, 1, 300)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders (account_id, path, name, well_known, uid_cursor) VALUES
             ('imap-junk', 'INBOX', 'Inbox', 'inbox', 77),
             ('imap-junk', 'SpamFolder', 'SpamFolder', 'junkemail', 0),
             ('imap-trash', 'INBOX', 'Inbox', 'inbox', 12),
             ('imap-trash', 'Trash', 'Trash', 'deleteditems', 0),
             ('imap-none', 'INBOX', 'Inbox', 'inbox', 5)",
            [],
        )
        .unwrap();
        drop(db);

        // Missing both Junk and Trash fails cleanly.
        let no_dest = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-none",
                "rule": { "kind": "block_sender", "match": { "from": "spam@cold.test" } }
            }),
        )
        .unwrap();
        assert_eq!(no_dest["value"]["success"], false);
        assert_eq!(no_dest["value"]["error"]["code"], "invalid");

        // Fallback to Trash when Junk is absent.
        let trash_save = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-trash",
                "rule": { "kind": "block_sender", "match": { "from": "spam@cold.test" } }
            }),
        )
        .unwrap();
        assert_eq!(trash_save["value"]["success"], true);
        assert_eq!(trash_save["value"]["data"]["actions"]["trash"], true);
        assert_eq!(trash_save["value"]["data"]["sinceUid"], 12);
        assert_eq!(trash_save["value"]["data"]["kind"], "block_sender");

        // Save a general rule and a block_sender rule on imap-junk.
        let general_save = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-junk",
                "rule": {
                    "name": "Custom Junk Rule",
                    "match": { "from": "news@partner.test" },
                    "actions": { "markRead": true, "moveToId": "SpamFolder" }
                }
            }),
        )
        .unwrap();
        assert_eq!(general_save["value"]["data"]["kind"], "general");

        let blk_save = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-junk",
                "rule": { "kind": "block_sender", "match": { "from": "Promo <PROMO@ColdLeads.Test>" } }
            }),
        )
        .unwrap();
        assert_eq!(blk_save["value"]["success"], true);
        assert_eq!(blk_save["value"]["data"]["kind"], "block_sender");
        assert_eq!(blk_save["value"]["data"]["deduplicated"], false);
        assert_eq!(
            blk_save["value"]["data"]["blockedSender"],
            "promo@coldleads.test"
        );
        assert_eq!(
            blk_save["value"]["data"]["name"],
            "Blocked sender: promo@coldleads.test"
        );
        assert_eq!(
            blk_save["value"]["data"]["actions"]["moveToId"],
            "SpamFolder"
        );
        assert_eq!(blk_save["value"]["data"]["sinceUid"], 77);
        let blk_id = blk_save["value"]["data"]["id"].as_str().unwrap().to_owned();

        // Disable in SQLite, then re-save to verify dedup re-enables and reuses rule_id.
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "UPDATE inbox_rules SET enabled = 0 WHERE account_id = 'imap-junk' AND id = ?1",
            [&blk_id],
        )
        .unwrap();
        drop(db);

        let dedup = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-junk",
                "rule": { "kind": "block_sender", "match": { "from": "promo@coldleads.test" } }
            }),
        )
        .unwrap();
        assert_eq!(dedup["value"]["success"], true);
        assert_eq!(dedup["value"]["data"]["id"], blk_id);
        assert_eq!(dedup["value"]["data"]["enabled"], true);
        assert_eq!(dedup["value"]["data"]["deduplicated"], true);

        let listed = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "imap-junk" }),
        )
        .unwrap();
        let rules = listed["value"]["data"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0]["kind"], "general");
        assert_eq!(rules[1]["kind"], "block_sender");

        // Unblock cleans up both inbox_rules and blocked_sender_rules.
        let del = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "imap-junk", "ruleId": blk_id }),
        )
        .unwrap();
        assert_eq!(del["value"]["success"], true);

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let remaining: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM blocked_sender_rules WHERE account_id = 'imap-junk'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);

        // Re-create a block_sender rule, then update it to kind="general": must clear blocked_sender_rules and reclassify.
        let blk2 = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-junk",
                "rule": { "kind": "block_sender", "match": { "from": "promo@coldleads.test" } }
            }),
        )
        .unwrap();
        let blk2_id = blk2["value"]["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(blk2["value"]["data"]["kind"], "block_sender");

        let converted = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-junk",
                "rule": {
                    "id": blk2_id,
                    "kind": "general",
                    "name": "Cold leads domain",
                    "enabled": true,
                    "match": { "from": "coldleads.test" },
                    "actions": { "markRead": true, "moveToId": "SpamFolder", "stopProcessing": true }
                }
            }),
        )
        .unwrap();
        assert_eq!(converted["value"]["success"], true);
        assert_eq!(converted["value"]["data"]["kind"], "general");
        assert!(converted["value"]["data"].get("blockedSender").is_none());

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let tracked_after: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM blocked_sender_rules WHERE account_id = 'imap-junk' AND rule_id = ?1",
                [&blk2_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tracked_after, 0);

        let listed_after = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "imap-junk" }),
        )
        .unwrap();
        let converted_listed = listed_after["value"]["data"]["rules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == blk2_id)
            .unwrap()
            .clone();
        assert_eq!(converted_listed["kind"], "general");
        assert!(converted_listed.get("blockedSender").is_none());

        let converted_rules = json!([converted_listed]);
        let steps = crate::imap::plan_imap(
            &converted_rules,
            &json!([{ "uid": 80, "from": "Other <other@coldleads.test>" }]),
        );
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].rule_id.and_then(Value::as_str), Some(blk2_id.as_str()));

        // Shape check in annotate_rule_kinds rejects stale blocked_map entries whose rule shape is general.
        let mut stale_general = vec![json!({
            "id": "r-stale",
            "name": "Blocked sender: promo@coldleads.test",
            "editable": true,
            "match": { "from": "promo@coldleads.test", "subject": "Weekly" },
            "actions": { "trash": true }
        })];
        let mut stale_map = HashMap::new();
        stale_map.insert("r-stale".to_owned(), "promo@coldleads.test".to_owned());
        annotate_rule_kinds(&mut stale_general, "imap", &stale_map);
        assert_eq!(stale_general[0]["kind"], "general");
        assert!(stale_general[0].get("blockedSender").is_none());
    }

    #[test]
    fn gmail_and_graph_block_sender_provenance_dedup_and_delete_loopback() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let mut host = TestHost::new("remote-block-sender");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES
             ('g-blk', 'ada@gmail.com', 'ada@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'gmail_api'),
             ('m-blk', 'bob@outlook.com', 'bob@outlook.com', 'outlook', 'outlook.office365.com', 993, 1, 'smtp.office365.com', 587, 1, 200, 'oauth2', 'imap')",
            [],
        )
        .unwrap();
        drop(db);

        let cid = "test-client.apps.googleusercontent.com";
        host.write_secret(
            "g-blk",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "fresh-g",
                "refreshToken": "rt-g",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic",
                "googleClientId": cid,
            })
            .to_string(),
        )
        .unwrap();
        host.write_secret(
            "m-blk:bundle",
            &json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "fresh-m",
                "refreshToken": "rt-m",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "offline_access User.Read Mail.ReadWrite MailboxSettings.ReadWrite",
            })
            .to_string(),
        )
        .unwrap();

        #[derive(Default)]
        struct MockState {
            gmail_filters: Vec<Value>,
            gmail_posts: usize,
            graph_rules: Vec<Value>,
            graph_posts: usize,
        }

        let state = std::sync::Arc::new(Mutex::new(MockState {
            gmail_filters: vec![json!({
                "id": "gf-user-trash",
                "criteria": { "from": "receipts@shop.example", "excludeChats": true },
                "action": { "addLabelIds": ["TRASH"], "removeLabelIds": ["UNREAD"] }
            })],
            gmail_posts: 0,
            graph_rules: vec![json!({
                "id": "mr-general-junk",
                "displayName": "Custom shop rule",
                "sequence": 1,
                "isEnabled": true,
                "conditions": { "senderContains": ["ads@shop.example"] },
                "actions": { "moveToFolder": "junk-id", "stopProcessingRules": true }
            })],
            graph_posts: 0,
        }));

        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();
        let srv_state = std::sync::Arc::clone(&state);

        // Expect exact sequence of HTTP calls across Gmail + Graph scenarios:
        // Gmail: save1 (GET + POST) + save2 dedup (GET) + list (GET labels + GET filters) + delete (DELETE) + list (GET labels + GET filters) = 8
        // Graph: save1 (GET folders + GET rules + POST) + save2 dedup (GET folders + GET rules) + list (GET folders + GET rules) + delete (DELETE) = 8
        let a_handle = thread::spawn(move || {
            for _ in 0..16 {
                let (mut s, _) = api_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = rest.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_bytes = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body_bytes).unwrap();
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let mut st = srv_state.lock().unwrap();
                let (status, resp_body) = match (method, target) {
                    ("GET", "/gmail/v1/users/me/labels") => (
                        "200 OK",
                        r#"{"labels":[]}"#.to_owned(),
                    ),
                    ("GET", "/gmail/v1/users/me/settings/filters") => (
                        "200 OK",
                        json!({ "filter": st.gmail_filters }).to_string(),
                    ),
                    ("POST", "/gmail/v1/users/me/settings/filters") => {
                        st.gmail_posts += 1;
                        let req_json: Value = serde_json::from_slice(&body_bytes).unwrap();
                        let created = json!({
                            "id": format!("gf-blk-{}", st.gmail_posts),
                            "criteria": req_json["criteria"],
                            "action": req_json["action"],
                        });
                        st.gmail_filters.push(created.clone());
                        ("200 OK", created.to_string())
                    }
                    ("DELETE", path) if path.starts_with("/gmail/v1/users/me/settings/filters/") => {
                        let id = path.trim_start_matches("/gmail/v1/users/me/settings/filters/");
                        st.gmail_filters.retain(|f| f["id"].as_str() != Some(id));
                        ("204 No Content", String::new())
                    }
                    ("GET", "/v1.0/me/mailFolders?$top=100") => (
                        "200 OK",
                        r#"{"value":[{"id":"inbox-id","displayName":"Inbox","wellKnownName":"inbox"},{"id":"junk-id","displayName":"Junk Email","wellKnownName":"junkemail"}]}"#.to_owned(),
                    ),
                    ("GET", "/v1.0/me/mailFolders/inbox/messageRules") => (
                        "200 OK",
                        json!({ "value": st.graph_rules }).to_string(),
                    ),
                    ("POST", "/v1.0/me/mailFolders/inbox/messageRules") => {
                        st.graph_posts += 1;
                        let mut req_json: Value = serde_json::from_slice(&body_bytes).unwrap();
                        let id = format!("mr-blk-{}", st.graph_posts);
                        req_json["id"] = json!(id);
                        st.graph_rules.push(req_json.clone());
                        ("200 OK", req_json.to_string())
                    }
                    ("DELETE", path)
                        if path.starts_with("/v1.0/me/mailFolders/inbox/messageRules/") =>
                    {
                        let id = path.trim_start_matches("/v1.0/me/mailFolders/inbox/messageRules/");
                        st.graph_rules.retain(|r| r["id"].as_str() != Some(id));
                        ("204 No Content", String::new())
                    }
                    _ => ("404 Not Found", r#"{"error":"unexpected"}"#.to_owned()),
                };
                s.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{resp_body}",
                        resp_body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": cid, "client_secret": "g-sec" } }).to_string(),
        );
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": api_port, "graphPort": api_port, "nowMs": 10_000 }).to_string(),
        );

        // Gmail: 1st save creates filter gf-blk-1; 2nd save deduplicates with 0 extra POSTs.
        let g1 = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "g-blk",
                "rule": { "kind": "block_sender", "match": { "from": "promo@coldleads.example" } }
            }),
        )
        .unwrap();
        assert_eq!(g1["value"]["success"], true);
        assert_eq!(g1["value"]["data"]["id"], "gf-blk-1");
        assert_eq!(g1["value"]["data"]["kind"], "block_sender");
        assert_eq!(g1["value"]["data"]["deduplicated"], false);

        let g2 = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "g-blk",
                "rule": { "kind": "block_sender", "match": { "from": "PROMO@ColdLeads.Example" } }
            }),
        )
        .unwrap();
        assert_eq!(g2["value"]["success"], true);
        assert_eq!(g2["value"]["data"]["id"], "gf-blk-1");
        assert_eq!(g2["value"]["data"]["deduplicated"], true);

        let g_list = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "g-blk" }),
        )
        .unwrap();
        let g_rules = g_list["value"]["data"]["rules"].as_array().unwrap();
        assert_eq!(g_rules.len(), 2);
        assert_eq!(g_rules[0]["id"], "gf-user-trash");
        assert_eq!(g_rules[0]["kind"], "general");
        assert_eq!(g_rules[1]["id"], "gf-blk-1");
        assert_eq!(g_rules[1]["kind"], "block_sender");

        let g_del = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "g-blk", "ruleId": "gf-blk-1" }),
        )
        .unwrap();
        assert_eq!(g_del["value"]["success"], true);

        let g_after = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "g-blk" }),
        )
        .unwrap();
        assert_eq!(
            g_after["value"]["data"]["rules"].as_array().unwrap().len(),
            1
        );
        assert_eq!(g_after["value"]["data"]["rules"][0]["id"], "gf-user-trash");

        // Graph: 1st save creates mr-blk-1 targeting junk-id; 2nd save deduplicates; list isolates general vs block_sender; delete cleans DB.
        let m1 = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "m-blk",
                "rule": { "kind": "block_sender", "match": { "from": "spam@coldleads.example" } }
            }),
        )
        .unwrap();
        assert_eq!(m1["value"]["success"], true);
        assert_eq!(m1["value"]["data"]["id"], "mr-blk-1");
        assert_eq!(m1["value"]["data"]["kind"], "block_sender");
        assert_eq!(m1["value"]["data"]["deduplicated"], false);
        assert_eq!(m1["value"]["data"]["actions"]["moveToId"], "junk-id");
        assert_eq!(m1["value"]["data"]["actions"]["markRead"], true);

        let m2 = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "m-blk",
                "rule": { "kind": "block_sender", "match": { "from": "Spam <spam@coldleads.example>" } }
            }),
        )
        .unwrap();
        assert_eq!(m2["value"]["success"], true);
        assert_eq!(m2["value"]["data"]["id"], "mr-blk-1");
        assert_eq!(m2["value"]["data"]["deduplicated"], true);

        let m_list = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "m-blk" }),
        )
        .unwrap();
        let m_rules = m_list["value"]["data"]["rules"].as_array().unwrap();
        assert_eq!(m_rules.len(), 2);
        assert_eq!(m_rules[0]["id"], "mr-general-junk");
        assert_eq!(m_rules[0]["kind"], "general");
        assert_eq!(m_rules[1]["id"], "mr-blk-1");
        assert_eq!(m_rules[1]["kind"], "block_sender");

        let m_del = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "m-blk", "ruleId": "mr-blk-1" }),
        )
        .unwrap();
        assert_eq!(m_del["value"]["success"], true);

        std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        a_handle.join().unwrap();

        let st = state.lock().unwrap();
        assert_eq!(st.gmail_posts, 1);
        assert_eq!(st.graph_posts, 1);
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let tracked: i64 = db
            .query_row("SELECT COUNT(*) FROM blocked_sender_rules", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(tracked, 0);
    }

    #[test]
    fn gmail_reuses_existing_equivalent_filter_and_graph_falls_back_to_delete() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let mut host = TestHost::new("remote-fallback-reuse");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
             VALUES
             ('g-re', 'ada@gmail.com', 'ada@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'gmail_api'),
             ('m-fb', 'bob@outlook.com', 'bob@outlook.com', 'outlook', 'outlook.office365.com', 993, 1, 'smtp.office365.com', 587, 1, 200, 'oauth2', 'imap')",
            [],
        )
        .unwrap();
        drop(db);

        let cid = "test-client.apps.googleusercontent.com";
        host.write_secret(
            "g-re",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "fresh-g",
                "refreshToken": "rt-g",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic",
                "googleClientId": cid,
            })
            .to_string(),
        )
        .unwrap();
        host.write_secret(
            "m-fb:bundle",
            &json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "fresh-m",
                "refreshToken": "rt-m",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "offline_access User.Read Mail.ReadWrite MailboxSettings.ReadWrite",
            })
            .to_string(),
        )
        .unwrap();

        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();
        let posted_graph = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
        let posted_graph_srv = std::sync::Arc::clone(&posted_graph);

        // Expect 4 requests:
        // 1: Gmail GET /settings/filters (returns existing trash filter -> 0 POSTs!)
        // 2: Graph GET /mailFolders?$top=100 (no junkemail)
        // 3: Graph GET /mailFolders/inbox/messageRules
        // 4: Graph POST /mailFolders/inbox/messageRules (delete: true)
        let a_handle = thread::spawn(move || {
            for _ in 0..4 {
                let (mut s, _) = api_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = rest.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_bytes = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body_bytes).unwrap();
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let resp_body = match (method, target) {
                    ("GET", "/gmail/v1/users/me/settings/filters") => {
                        r#"{"filter":[{"id":"gf-existing","criteria":{"from":"existing@spam.example","excludeChats":true},"action":{"addLabelIds":["TRASH"]}}]}"#.to_owned()
                    }
                    ("GET", "/v1.0/me/mailFolders?$top=100") => {
                        r#"{"value":[{"id":"inbox-id","displayName":"Inbox","wellKnownName":"inbox"}]}"#.to_owned()
                    }
                    ("GET", "/v1.0/me/mailFolders/inbox/messageRules") => {
                        r#"{"value":[]}"#.to_owned()
                    }
                    ("POST", "/v1.0/me/mailFolders/inbox/messageRules") => {
                        let mut req_json: Value = serde_json::from_slice(&body_bytes).unwrap();
                        posted_graph_srv.lock().unwrap().push(req_json.clone());
                        req_json["id"] = json!("mr-fallback-del");
                        req_json.to_string()
                    }
                    _ => panic!("unexpected HTTP request: {method} {target}"),
                };
                s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{resp_body}",
                        resp_body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": cid, "client_secret": "g-sec" } }).to_string(),
        );
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": api_port, "graphPort": api_port, "nowMs": 10_000 }).to_string(),
        );

        let g_reused = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "g-re",
                "rule": { "kind": "block_sender", "match": { "from": "existing@spam.example" } }
            }),
        )
        .unwrap();
        assert_eq!(g_reused["value"]["success"], true);
        assert_eq!(g_reused["value"]["data"]["id"], "gf-existing");
        assert_eq!(g_reused["value"]["data"]["deduplicated"], true);
        assert_eq!(g_reused["value"]["data"]["kind"], "block_sender");

        let m_fallback = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "m-fb",
                "rule": { "kind": "block_sender", "match": { "from": "fallback@spam.example" } }
            }),
        )
        .unwrap();
        assert_eq!(m_fallback["value"]["success"], true);
        assert_eq!(m_fallback["value"]["data"]["id"], "mr-fallback-del");
        assert_eq!(m_fallback["value"]["data"]["actions"]["trash"], true);
        assert_eq!(m_fallback["value"]["data"]["actions"]["markRead"], true);
        assert_eq!(m_fallback["value"]["data"]["deduplicated"], false);

        std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        a_handle.join().unwrap();

        let posted = posted_graph.lock().unwrap();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0]["actions"]["delete"], true);
        assert_eq!(posted[0]["actions"]["markAsRead"], true);
        assert_eq!(
            posted[0]["displayName"],
            "Blocked sender: fallback@spam.example"
        );
    }

    #[test]
    fn delete_inbox_rule_rejects_path_traversal_and_request_splitting_without_outbound_http() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut host = TestHost::new("delete-rule-id-sec");
        {
            let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
                 VALUES ('g-sec', 'ada@gmail.com', 'ada@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'gmail_api')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
                 VALUES ('m-sec', 'bob@outlook.com', 'bob@outlook.com', 'outlook', 'outlook.office365.com', 993, 1, 'smtp.office365.com', 587, 1, 100, 'oauth2', 'imap')",
                [],
            )
            .unwrap();
        }
        let cid = "sec-client.apps.googleusercontent.com";
        host.write_secret(
            "g-sec",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-g",
                "refreshToken": "rt-g",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "https://www.googleapis.com/auth/gmail.settings.basic https://www.googleapis.com/auth/gmail.modify",
                "googleClientId": cid,
            })
            .to_string(),
        )
        .unwrap();
        host.write_secret(
            "m-sec:bundle",
            &json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "at-m",
                "refreshToken": "rt-m",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "offline_access User.Read Mail.ReadWrite MailboxSettings.ReadWrite",
            })
            .to_string(),
        )
        .unwrap();

        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();
        api_srv.set_nonblocking(true).unwrap();
        let seen_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_requests);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let a_handle = thread::spawn(move || {
            while !stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut s, _)) = api_srv.accept() else {
                    thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                seen_srv
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
            }
        });

        std::fs::write(
            host.dir.join("google-oauth.json"),
            json!({ "installed": { "client_id": cid, "client_secret": "g-sec" } }).to_string(),
        )
        .unwrap();
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": api_port, "graphPort": api_port, "nowMs": 10_000 }).to_string(),
        );

        let malicious_ids = [
            "../messages/msg-1",
            "r1/sub",
            "r1\\sub",
            "..",
            ".",
            "%2e%2e",
            "r1?alt=json",
            "r1#frag",
            "r1 HTTP/1.1\r\nX-Injected: 1",
            "r1\nInjected",
            "r1\tTab",
            "r1 ",
            " r1",
            "r1\u{7f}",
            "r1\u{85}",
        ];
        for acct in ["g-sec", "m-sec"] {
            for bad in malicious_ids {
                let res = dispatch(
                    &mut host,
                    "mail:deleteInboxRule",
                    &json!({ "accountId": acct, "ruleId": bad }),
                )
                .unwrap();
                assert_eq!(
                    res["value"]["success"], false,
                    "expected reject for account={acct} ruleId={bad:?}, got {res}"
                );
                assert_eq!(
                    res["value"]["error"]["code"], "invalid",
                    "expected invalid code for account={acct} ruleId={bad:?}, got {res}"
                );

                let save_res = dispatch(
                    &mut host,
                    "mail:saveInboxRule",
                    &json!({
                        "accountId": acct,
                        "rule": {
                            "id": bad,
                            "name": "Bad ID Rule",
                            "match": { "from": "a@example.test" },
                            "actions": { "markRead": true }
                        }
                    }),
                )
                .unwrap();
                assert_eq!(
                    save_res["value"]["success"], false,
                    "expected save reject for account={acct} rule.id={bad:?}, got {save_res}"
                );
                assert_eq!(save_res["value"]["error"]["code"], "invalid");
            }
        }

        // Direct store helpers also reject unsafe rule IDs before outbound HTTP.
        let g_acct = AccountRow {
            id: "g-sec".to_owned(),
            email: "ada@gmail.com".to_owned(),
            username: "ada@gmail.com".to_owned(),
            profile: "gmail".to_owned(),
            auth_kind: "oauth2".to_owned(),
            mail_transport: "gmail_api".to_owned(),
            imap_host: "imap.gmail.com".to_owned(),
            imap_port: 993,
            imap_tls: true,
            created_at: 100,
            gmail_generation: Some(1),
        };
        assert_eq!(
            delete_gmail_rule(&mut host, &g_acct, "../evil", |_| Ok(()))
                .unwrap_err()
                .code,
            "invalid"
        );
        assert_eq!(
            delete_graph_rule(&mut host, &g_acct, "r1\r\nHost: evil", |_| Ok(()))
                .unwrap_err()
                .code,
            "invalid"
        );

        // IMAP folder move destinations with '/' and spaces still validate cleanly.
        {
            let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
                 VALUES ('imap-slash', 'u@example.test', 'u@example.test', 'custom', '127.0.0.1', 993, 1, '127.0.0.1', 465, 1, 100)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO folders (account_id, path, name, well_known, uid_cursor)
                 VALUES ('imap-slash', 'Archive/2026', '2026', '', 1)",
                [],
            )
            .unwrap();
        }
        let imap_save = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-slash",
                "rule": {
                    "name": "Nested Folder Rule",
                    "match": { "from": "a@example.test" },
                    "actions": { "moveToId": "Archive/2026" }
                }
            }),
        )
        .unwrap();
        assert_eq!(imap_save["value"]["success"], true, "{imap_save}");

        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        a_handle.join().unwrap();
        assert!(
            seen_requests.lock().unwrap().is_empty(),
            "malicious ruleId must not issue outbound HTTP requests: {:?}",
            *seen_requests.lock().unwrap()
        );
    }

    #[test]
    fn p1_w4c_mail_db_engine_fresh_db_list_save_delete_inbox_rules() {
        use morrow_ipc_dispatcher::runtime_seam::StorageHandle;
        use morrow_storage_core::{JournalPolicy, MailDbConfig, MailDbEngine};

        struct EngineHost {
            dir: PathBuf,
            engine: Arc<MailDbEngine>,
        }

        impl SpokeHost for EngineHost {
            fn profile_dir(&self) -> Option<&Path> {
                Some(&self.dir)
            }
            fn window(&self) -> Window {
                Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _event: &str, _payload: Value) {}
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
            fn storage_handle(&self) -> Option<StorageHandle> {
                Some(Arc::clone(&self.engine).into_storage_handle())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "morrow-mail-rules-engine-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let db = Connection::open(&db_path).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (
                    id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT,
                    imap_host TEXT, imap_port INTEGER, imap_tls INTEGER,
                    smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER,
                    created_at INTEGER
                 );
                 CREATE TABLE folders (
                    account_id TEXT, path TEXT, name TEXT, well_known TEXT, uid_cursor INTEGER
                 );
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
                 VALUES ('imap-fresh', 'u@example.test', 'u@example.test', 'custom', '127.0.0.1', 993, 1, '127.0.0.1', 465, 1, 100);
                 INSERT INTO folders (account_id, path, name, well_known, uid_cursor)
                 VALUES ('imap-fresh', 'Archive', 'Archive', 'archive', 1);",
            )
            .unwrap();
        }
        let engine = Arc::new(
            MailDbEngine::open(
                MailDbConfig::new(&dir, "mail.sqlite")
                    .with_policy(JournalPolicy::LiveDeleteFallback),
            )
            .unwrap(),
        );
        let mut host = EngineHost {
            dir: dir.clone(),
            engine,
        };

        // Listing rules on a fresh DB without inbox_rules/blocked_sender_rules tables must succeed via readonly MailDbEngine.
        let listed = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "imap-fresh" }),
        )
        .unwrap();
        assert_eq!(listed["value"]["success"], true, "{listed}");
        assert_eq!(listed["value"]["data"]["api"], true, "{listed}");
        assert_eq!(listed["value"]["data"]["rules"].as_array().unwrap().len(), 0);

        // Save rule via MailDbEngine writer creates the table and persists the rule.
        let saved = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "imap-fresh",
                "rule": {
                    "name": "Archive News",
                    "match": { "from": "news@example.test" },
                    "actions": { "moveToId": "Archive" }
                }
            }),
        )
        .unwrap();
        assert_eq!(saved["value"]["success"], true, "{saved}");
        let rule_id = saved["value"]["data"]["id"].as_str().unwrap().to_owned();

        let listed2 = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "imap-fresh" }),
        )
        .unwrap();
        assert_eq!(
            listed2["value"]["data"]["rules"].as_array().unwrap().len(),
            1
        );

        // Delete rule via MailDbEngine writer removes it cleanly.
        let deleted = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "imap-fresh", "ruleId": rule_id }),
        )
        .unwrap();
        assert_eq!(deleted["value"]["success"], true, "{deleted}");

        let listed3 = dispatch(
            &mut host,
            "mail:listInboxRules",
            &json!({ "accountId": "imap-fresh" }),
        )
        .unwrap();
        assert_eq!(
            listed3["value"]["data"]["rules"].as_array().unwrap().len(),
            0
        );

        drop(host);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_save_and_delete_preserve_success_when_local_blocked_cleanup_fails() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let mut host = TestHost::new("remote-best-effort-cleanup");
        {
            let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
                 VALUES ('g-clean', 'ada@gmail.com', 'ada@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 100, 'oauth2', 'gmail_api');
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, auth_kind, mail_transport)
                 VALUES ('m-clean', 'bob@outlook.com', 'bob@outlook.com', 'outlook', 'outlook.office365.com', 993, 1, 'smtp.office365.com', 587, 1, 100, 'oauth2', 'imap');
                 CREATE TABLE blocked_sender_rules (
                    account_id TEXT NOT NULL,
                    rule_id TEXT NOT NULL,
                    sender_email TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    PRIMARY KEY (account_id, rule_id)
                 );
                 INSERT INTO blocked_sender_rules (account_id, rule_id, sender_email, created_at) VALUES
                    ('g-clean', 'f1', 'spam@example.test', '2026-01-01T00:00:00Z'),
                    ('m-clean', 'mr1', 'spam@example.test', '2026-01-01T00:00:00Z');
                 CREATE TRIGGER fail_blocked_sender_delete
                 BEFORE DELETE ON blocked_sender_rules
                 BEGIN
                    SELECT RAISE(ABORT, 'simulated local cleanup failure');
                 END;",
            )
            .unwrap();
        }
        let cid = "clean-client.apps.googleusercontent.com";
        host.write_secret(
            "g-clean",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-g",
                "refreshToken": "rt-g",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "https://www.googleapis.com/auth/gmail.settings.basic https://www.googleapis.com/auth/gmail.modify",
                "googleClientId": cid,
            })
            .to_string(),
        )
        .unwrap();
        host.write_secret(
            "m-clean:bundle",
            &json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "at-m",
                "refreshToken": "rt-m",
                "expiresAtMs": 9_999_999_999_999i64,
                "grantedScopes": "offline_access User.Read Mail.ReadWrite MailboxSettings.ReadWrite",
            })
            .to_string(),
        )
        .unwrap();

        let api_srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let api_port = api_srv.local_addr().unwrap().port();
        // Requests:
        // 1-3: Gmail save edit (GET f1, POST filters, DELETE f1)
        // 4-7: Graph save edit (GET mailFolders, GET mr1, POST messageRules, DELETE mr1)
        // 8: Gmail delete (DELETE f1)
        // 9: Graph delete (DELETE mr1)
        let a_handle = thread::spawn(move || {
            for _ in 0..9 {
                let (mut s, _) = api_srv.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = rest.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_bytes = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body_bytes).unwrap();
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let method = req_line.split_whitespace().next().unwrap_or("");
                let (status, resp_body) = match (method, target) {
                    ("GET", "/gmail/v1/users/me/settings/filters/f1") => (
                        "200 OK",
                        r#"{"id":"f1","criteria":{"from":"spam@example.test"},"action":{"removeLabelIds":["UNREAD"]}}"#,
                    ),
                    ("POST", "/gmail/v1/users/me/settings/filters") => (
                        "200 OK",
                        r#"{"id":"f2","criteria":{"from":"news@example.test"},"action":{"removeLabelIds":["UNREAD"]}}"#,
                    ),
                    ("DELETE", "/gmail/v1/users/me/settings/filters/f1") => ("204 No Content", ""),
                    ("GET", "/v1.0/me/mailFolders?$top=100") => (
                        "200 OK",
                        r#"{"value":[{"id":"arch-1","displayName":"Archive","wellKnownName":"archive"},{"id":"inbox-1","displayName":"Inbox","wellKnownName":"inbox"}]}"#,
                    ),
                    ("GET", "/v1.0/me/mailFolders/inbox/messageRules/mr1") => (
                        "200 OK",
                        r#"{"id":"mr1","displayName":"Old","sequence":1,"isEnabled":true,"conditions":{"senderContains":["spam@example.test"]},"actions":{"markAsRead":true,"stopProcessingRules":true}}"#,
                    ),
                    ("POST", "/v1.0/me/mailFolders/inbox/messageRules") => (
                        "201 Created",
                        r#"{"id":"mr2","displayName":"Updated","sequence":1,"isEnabled":true,"conditions":{"senderContains":["news@example.test"]},"actions":{"markAsRead":true,"stopProcessingRules":true}}"#,
                    ),
                    ("DELETE", "/v1.0/me/mailFolders/inbox/messageRules/mr1") => {
                        ("204 No Content", "")
                    }
                    _ => panic!("unexpected loopback request: {method} {target}"),
                };
                s.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{resp_body}",
                        resp_body.len()
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });

        std::fs::write(
            host.dir.join("google-oauth.json"),
            json!({ "installed": { "client_id": cid, "client_secret": "g-sec" } }).to_string(),
        )
        .unwrap();
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": api_port, "graphPort": api_port, "nowMs": 10_000 }).to_string(),
        );

        let g_save = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "g-clean",
                "rule": {
                    "id": "f1",
                    "match": { "from": "news@example.test" },
                    "actions": { "markRead": true }
                }
            }),
        )
        .unwrap();
        assert_eq!(g_save["value"]["success"], true, "{g_save}");
        assert_eq!(g_save["value"]["data"]["id"], "f2");

        let m_save = dispatch(
            &mut host,
            "mail:saveInboxRule",
            &json!({
                "accountId": "m-clean",
                "rule": {
                    "id": "mr1",
                    "name": "Updated",
                    "match": { "from": "news@example.test" },
                    "actions": { "markRead": true }
                }
            }),
        )
        .unwrap();
        assert_eq!(m_save["value"]["success"], true, "{m_save}");
        assert_eq!(m_save["value"]["data"]["id"], "mr2");

        let g_del = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "g-clean", "ruleId": "f1" }),
        )
        .unwrap();
        assert_eq!(g_del["value"]["success"], true, "{g_del}");
        assert_eq!(g_del["value"]["data"]["deleted"], true);

        let m_del = dispatch(
            &mut host,
            "mail:deleteInboxRule",
            &json!({ "accountId": "m-clean", "ruleId": "mr1" }),
        )
        .unwrap();
        assert_eq!(m_del["value"]["success"], true, "{m_del}");
        assert_eq!(m_del["value"]["data"]["deleted"], true);

        std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
        a_handle.join().unwrap();

        assert_eq!(
            host.diagnostics.len(),
            4,
            "expected 4 best-effort cleanup warnings, got {:?}",
            host.diagnostics
        );
        for (stage, msg) in &host.diagnostics {
            assert_eq!(stage, "mail_rules.blocked_sender_cleanup");
            assert!(msg.contains("warning:"), "{msg}");
            assert!(msg.contains("mail_db"), "{msg}");
        }
    }
}
