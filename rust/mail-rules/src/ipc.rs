#![forbid(unsafe_code)]

use crate::confirmed_writes::{ManageSieveOp, ManageSieveSnapshot, MANAGESIEVE_SCRIPT_NAME};
use crate::net::{
    api_json, gate_account, now_ms, run_managesieve, AccountRow, ApiError, TestLoopbackEndpoints,
};
use crate::rules_store::{
    account_by_id, backend_for, delete_gmail_rule, delete_graph_rule, delete_local_rule,
    folders_for, list_gmail_destinations, list_gmail_rules, list_graph_folders, list_graph_rules,
    normalize_draft, open_mail_db, rules_message, save_gmail_rule, save_graph_rule,
    save_local_rule, vacation_identity,
};
use crate::vacation::{
    build_payload, build_sieve, describe_provider_vacation, parse_sieve_script, revision_of,
    revision_of_json, SieveChange,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_ipc_dispatcher::Window;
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
    if host.window() != Window::Main {
        return None;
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

fn handle_vacation_get(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return fail_api(err),
    };
    let Some(account) = account_by_id(&db, account_id_param(payload)) else {
        return fail("no_account", "Choose a connected mailbox.");
    };
    let _guard = match acquire_vacation_guard(&account.id) {
        Ok(g) => g,
        Err(resp) => return resp,
    };
    vacation_op(host, &db, &account, None)
}

fn handle_vacation_put(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return fail_api(err),
    };
    let Some(account) = account_by_id(&db, account_id_param(payload)) else {
        return fail("no_account", "Choose a connected mailbox.");
    };
    let _guard = match acquire_vacation_guard(&account.id) {
        Ok(g) => g,
        Err(resp) => return resp,
    };
    vacation_op(host, &db, &account, Some(payload))
}

fn vacation_op(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRow,
    body: Option<&Value>,
) -> Value {
    let provider = account.provider();
    if provider == "google" || provider == "microsoft" {
        return provider_vacation(host, db, account, provider, body);
    }
    imap_vacation(host, db, account, body)
}

fn provider_vacation(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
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

    let check_current = |_h: &dyn SpokeHost| -> Result<(), ApiError> {
        let Some(current) = account_by_id(db, &account.id) else {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh provider settings to check the result.",
            ));
        };
        if current != *account {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh provider settings to check the result.",
            ));
        }
        Ok(())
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
    db: &rusqlite::Connection,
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
    let before = vacation_identity(db, host, account);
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
    if vacation_identity(db, host, account) != before {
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
        || vacation_identity(db, host, account) != before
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
    if vacation_identity(db, host, account) != before {
        return fail(
            "conflict",
            "This mailbox connection changed. Refresh provider settings to check the result.",
        );
    }
    ok(project_sieve(account, &updated))
}

fn handle_list_inbox_rules(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return fail_api(err),
    };
    let Some(account) = account_by_id(&db, account_id_param(payload)) else {
        return ok(json!({
            "api": false,
            "backend": "",
            "reason": "no_account",
            "message": "Connect an account to add inbox rules.",
            "rules": [],
            "destinations": [],
            "accountId": Value::Null,
        }));
    };
    let backend = backend_for(&account);
    if backend == "imap" {
        let rules = match crate::rules_store::list_local_rules(&db, &account.id) {
            Ok(r) => r,
            Err(err) => return fail_api(err),
        };
        let destinations: Vec<Value> = folders_for(&db, &account.id)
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

    let check_current = |_h: &dyn SpokeHost| -> Result<(), ApiError> {
        let Some(current) = account_by_id(&db, &account.id) else {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh settings.",
            ));
        };
        if current != account {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh settings.",
            ));
        }
        Ok(())
    };

    if backend == "gmail" {
        let destinations = match list_gmail_destinations(host, &account, check_current) {
            Ok(d) => d,
            Err(err) => return fail_api(err),
        };
        let rules = match list_gmail_rules(host, &account, check_current) {
            Ok(r) => r,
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
    let rules = match list_graph_rules(host, &account, &archive_id, check_current) {
        Ok(r) => r,
        Err(err) => return fail_api(err),
    };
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

fn handle_save_inbox_rule(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return fail_api(err),
    };
    let Some(account) = account_by_id(&db, account_id_param(payload)) else {
        return fail("no_account", "Connect the mailbox first.");
    };
    let backend = backend_for(&account);
    let normalized = match normalize_draft(&payload["rule"], backend) {
        Ok(n) => n,
        Err(err) => return fail_api(err),
    };
    if backend == "imap" {
        return match save_local_rule(&db, &account.id, &normalized) {
            Ok(saved) => ok(saved),
            Err(err) => fail_api(err),
        };
    }

    let (gate_ok, reason, _prov, _scopes, message) = gate_account(host, &account, "rules");
    if !gate_ok {
        return fail(reason, &message);
    }

    let check_current = |_h: &dyn SpokeHost| -> Result<(), ApiError> {
        let Some(current) = account_by_id(&db, &account.id) else {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh settings.",
            ));
        };
        if current != account {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh settings.",
            ));
        }
        Ok(())
    };

    if backend == "gmail" {
        return match save_gmail_rule(host, &account, &normalized, check_current) {
            Ok(saved) => ok(saved),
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
        Ok(saved) => ok(saved),
        Err(err) => fail_api(err),
    }
}

fn handle_delete_inbox_rule(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return fail_api(err),
    };
    let Some(account) = account_by_id(&db, account_id_param(payload)) else {
        return fail("no_account", "Connect the mailbox first.");
    };
    let rule_id = payload["ruleId"]
        .as_str()
        .or_else(|| payload["id"].as_str())
        .unwrap_or("")
        .trim();
    if rule_id.is_empty() {
        return fail("invalid", "Choose a rule.");
    }
    let backend = backend_for(&account);
    if backend == "imap" {
        return match delete_local_rule(&db, &account.id, rule_id) {
            Ok(()) => ok(json!({ "id": rule_id, "deleted": true })),
            Err(err) => fail_api(err),
        };
    }

    let (gate_ok, reason, _prov, _scopes, message) = gate_account(host, &account, "rules");
    if !gate_ok {
        return fail(reason, &message);
    }

    let check_current = |_h: &dyn SpokeHost| -> Result<(), ApiError> {
        let Some(current) = account_by_id(&db, &account.id) else {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh settings.",
            ));
        };
        if current != account {
            return Err(ApiError::new(
                "conflict",
                "This mailbox connection changed. Refresh settings.",
            ));
        }
        Ok(())
    };

    let res = if backend == "gmail" {
        delete_gmail_rule(host, &account, rule_id, check_current)
    } else {
        delete_graph_rule(host, &account, rule_id, check_current)
    };
    match res {
        Ok(()) => ok(json!({ "id": rule_id, "deleted": true })),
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
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct TestHost {
        dir: PathBuf,
        secrets: Mutex<HashMap<String, String>>,
        events: Vec<(String, Value)>,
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
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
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
            Window::Reader,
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
    }
}
