#![forbid(unsafe_code)]

use crate::forward;
use crate::identity;
use crate::storage::{
    append_morrowj1_record, fail, folder_by_well_known, get_account, get_message,
    insert_message_row, json_string_array, list_accounts, load_settings, map_message_row,
    message_select_sql, now_iso, now_ms, ok, open_local_ro, parse_timestamp_ms,
    profile_dir, random_hex, rfc_message_id, sha256_hex, strip_html_plain, table_exists,
    try_table_exists, with_mail_read, with_mail_write, AccountRow, MessageRow, ATTACHMENT_CAP,
    LOCAL_ACCOUNT_ID,
};
use crate::storage::{
    col_or_null, followup_message_select_sql, get_followup_message, get_message_date_and_subject,
    load_followup_settings, save_followup_settings, FollowupSettings,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_rules::confirmed_writes::MutationState;
use morrow_storage_core::WritePriority;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

const MAX_REMINDERS: usize = 200;
const RECEIPT_AGE_MS: i64 = 14 * 86_400_000;

#[cfg(test)]
thread_local! {
    static MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn load_local_metadata(
    local_conn: &Connection,
    sources: &Value,
) -> Result<HashMap<String, Value>, Value> {
    let Some(items) = sources.as_array() else {
        return Err(fail("invalid", "Choose at least two messages."));
    };
    let mut map = HashMap::with_capacity(items.len());
    let mut stmt = local_conn
        .prepare_cached("SELECT id, folder_id, info, raw_sha, raw_size FROM messages WHERE id = ?1")
        .map_err(|_| fail("local_archive", "Local archive metadata query failed."))?;
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        if map.contains_key(id) {
            continue;
        }
        let row: Option<(String, String, String, String, i64)> = stmt
            .query_row([id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()
            .map_err(|_| fail("local_archive", "Local archive metadata query failed."))?;
        if let Some((msg_id, folder_id, info_raw, raw_sha, raw_size)) = row {
            let info: Value = serde_json::from_str(&info_raw).unwrap_or_default();
            map.insert(
                msg_id,
                json!({
                    "folderId": folder_id,
                    "from": info.get("from").and_then(Value::as_str).unwrap_or(""),
                    "subject": info.get("subject").and_then(Value::as_str).unwrap_or(""),
                    "date": info.get("date").cloned().unwrap_or(Value::Null),
                    "rawSha": raw_sha,
                    "size": raw_size,
                }),
            );
        }
    }
    Ok(map)
}

pub fn handle_review_forward_originals(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    if payload.get("accountId").and_then(Value::as_str) != Some(LOCAL_ACCOUNT_ID) {
        return fail("invalid", "Choose messages from Local Folders.");
    }
    let Some(sources) = payload
        .get("sources")
        .filter(|v| v.as_array().is_some_and(|a| a.len() >= 2))
    else {
        return fail("invalid", "Choose at least two messages.");
    };
    if let Err(err) = with_mail_read(host, |_| Ok(())) {
        return err;
    }
    let local_conn = match open_local_ro(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let metadata = match load_local_metadata(&local_conn, sources) {
        Ok(m) => m,
        Err(err) => return err,
    };
    match forward::review(sources, |id| metadata.get(id), ATTACHMENT_CAP as f64) {
        Ok(reviewed) => ok(reviewed),
        Err(msg) => fail("local_archive", msg),
    }
}

pub fn handle_stage_forward_originals(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    if payload.get("accountId").and_then(Value::as_str) != Some(LOCAL_ACCOUNT_ID) {
        return fail("invalid", "Choose messages from Local Folders.");
    }
    if payload
        .get("sources")
        .is_none_or(|v| !v.as_array().is_some_and(|a| a.len() >= 2))
    {
        return fail("invalid", "Choose at least two messages.");
    }
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |mail_conn| {
        Ok(handle_stage_forward_originals_inner(
            &profile,
            mail_conn,
            &payload_owned,
        ))
    }) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_stage_forward_originals_inner(
    profile: &Path,
    mail_conn: &mut Connection,
    payload: &Value,
) -> Value {
    let Some(sources) = payload
        .get("sources")
        .filter(|v| v.as_array().is_some_and(|a| a.len() >= 2))
    else {
        return fail("invalid", "Choose at least two messages.");
    };
    let proof = payload.get("proof").and_then(Value::as_str).unwrap_or("");
    let local_conn = match open_local_ro(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let metadata = match load_local_metadata(&local_conn, sources) {
        Ok(m) => m,
        Err(err) => return err,
    };
    let selected = match forward::verify_selection(
        sources,
        |id| metadata.get(id),
        proof,
        ATTACHMENT_CAP as f64,
    ) {
        Ok(list) => list,
        Err(msg) => return fail("local_archive", msg),
    };

    let mut staged_parts: Vec<(String, String, Vec<u8>)> = Vec::with_capacity(selected.len());
    for item in &selected {
        let raw_bytes: Option<Vec<u8>> = local_conn
            .query_row("SELECT raw FROM messages WHERE id = ?1", [item.id], |r| {
                r.get(0)
            })
            .optional()
            .ok()
            .flatten();
        if let Err(msg) = item.verify_bytes(raw_bytes.as_deref()) {
            return fail("local_archive", msg);
        }
        staged_parts.push((
            item.filename.clone(),
            forward::MIME_TYPE.to_owned(),
            raw_bytes.unwrap_or_default(),
        ));
    }

    let tx = match mail_conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(_) => return fail("mail_db", "Could not start forward staging transaction."),
    };
    let mut attachments = Vec::with_capacity(staged_parts.len());
    for (filename, mime_type, bytes) in staged_parts {
        let blob_id = random_hex(9);
        if tx
            .execute(
                "INSERT INTO blobs (id, filename, mime, data) VALUES (?1, ?2, ?3, ?4)",
                params![blob_id, filename, mime_type, bytes],
            )
            .is_err()
        {
            return fail("mail_db", "Could not persist staged forward original.");
        }
        attachments.push(json!({
            "id": blob_id,
            "filename": filename,
            "mimeType": mime_type,
            "size": bytes.len(),
            "storageUrl": format!("local:{blob_id}"),
        }));
    }
    if tx.commit().is_err() {
        return fail("mail_db", "Could not commit staged forward originals.");
    }
    ok(json!({ "attachments": attachments }))
}

pub fn handle_prepare_forward(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |mail_conn| {
        Ok(handle_prepare_forward_inner(&profile, mail_conn, &payload_owned))
    }) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_prepare_forward_inner(
    profile: &Path,
    mail_conn: &mut Connection,
    payload: &Value,
) -> Value {
    let email_id = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
    if email_id.is_empty() {
        return fail(
            "forward_prepare",
            "That message is no longer available. The forward was not opened. Retry from the original message; nothing was sent.",
        );
    }

    let (source_account_id, files, is_local): (String, Vec<Value>, bool) = if email_id
        .starts_with("local-message:")
    {
        let local_conn = match open_local_ro(profile) {
                Ok(c) => c,
                Err(_) => {
                    return fail(
                        "forward_prepare",
                        "That message is no longer available. The forward was not opened. Retry from the original message; nothing was sent.",
                    )
                }
            };
        let info_raw: Option<String> = local_conn
            .query_row("SELECT info FROM messages WHERE id = ?1", [email_id], |r| {
                r.get(0)
            })
            .optional()
            .ok()
            .flatten();
        let Some(raw) = info_raw else {
            return fail(
                    "forward_prepare",
                    "That message is no longer available. The forward was not opened. Retry from the original message; nothing was sent.",
                );
        };
        let info: Value = serde_json::from_str(&raw).unwrap_or_default();
        let list = info
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        (LOCAL_ACCOUNT_ID.to_owned(), list, true)
    } else {
        let Some(row) = get_message(mail_conn, email_id) else {
            return fail(
                    "forward_prepare",
                    "That message is no longer available. The forward was not opened. Retry from the original message; nothing was sent.",
                );
        };
        let list = json_string_array(&row.attachments_json);
        if list.is_empty() && row.has_attachments != 0 {
            return fail(
                    "forward_prepare",
                    "The original attachments changed. Reopen the message before forwarding. The forward was not opened. Retry from the original message; nothing was sent.",
                );
        }
        (row.account_id, list, false)
    };

    if let Some(req_acc) = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if req_acc != source_account_id {
            return fail(
                "forward_prepare",
                "That message is no longer available. The forward was not opened. Retry from the original message; nothing was sent.",
            );
        }
    }

    let expected_ids: Vec<String> = files
        .iter()
        .filter_map(|f| f.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let req_ids: Option<Vec<String>> =
        payload
            .get("attachmentIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
    let unique_count: HashSet<&str> = expected_ids.iter().map(String::as_str).collect();
    if expected_ids.len() != files.len()
        || unique_count.len() != files.len()
        || req_ids.as_ref() != Some(&expected_ids)
    {
        return fail(
            "forward_prepare",
            "The original attachments changed. Reopen the message before forwarding. The forward was not opened. Retry from the original message; nothing was sent.",
        );
    }

    let local_conn = if is_local {
        open_local_ro(profile).ok()
    } else {
        None
    };

    let mut total_size: u64 = 0;
    let mut result_attachments = Vec::with_capacity(files.len());
    let tx = match mail_conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(_) => return fail("mail_db", "Could not start forward attachment transaction."),
    };
    let has_attachment_bytes = table_exists(&tx, "attachment_bytes");
    let mut has_blobs = table_exists(&tx, "blobs");
    for file in &files {
        let file_id = file.get("id").and_then(Value::as_str).unwrap_or("");
        let storage_url = file.get("storageUrl").and_then(Value::as_str).unwrap_or("");
        let filename = file
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("attachment");
        let mime_type = file
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        let bytes: Option<Vec<u8>> = if let Some(blob_id) = storage_url.strip_prefix("local:") {
            if has_blobs {
                tx.query_row("SELECT data FROM blobs WHERE id = ?1", [blob_id], |r| {
                    r.get(0)
                })
                .optional()
                .ok()
                .flatten()
            } else {
                None
            }
        } else if let Some(ref lconn) = local_conn {
            lconn
                .query_row(
                    "SELECT data FROM attachments WHERE message_id = ?1 AND id = ?2",
                    params![email_id, file_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten()
        } else {
            let cached: Option<Vec<u8>> = if has_attachment_bytes && !file_id.is_empty() {
                tx.query_row(
                    "SELECT data FROM main.attachment_bytes
                     WHERE account_id COLLATE BINARY = ?1
                       AND email_id COLLATE BINARY = ?2
                       AND attachment_id COLLATE BINARY = ?3
                     LIMIT 1",
                    params![source_account_id, email_id, file_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten()
            } else {
                None
            };
            cached.filter(|b| !b.is_empty()).or_else(|| {
                if has_blobs {
                    tx.query_row("SELECT data FROM blobs WHERE id = ?1", [file_id], |r| {
                        r.get(0)
                    })
                    .optional()
                    .ok()
                    .flatten()
                } else {
                    None
                }
            })
        };
        let Some(data) = bytes.filter(|b| !b.is_empty()) else {
            return fail(
                "forward_prepare",
                "An original file is empty or unavailable locally. The forward was not opened. Retry from the original message; nothing was sent.",
            );
        };
        total_size = total_size.saturating_add(data.len() as u64);
        if total_size > ATTACHMENT_CAP {
            return fail(
                "forward_prepare",
                "The original files exceed the 25 MiB outgoing attachment limit. The forward was not opened. Retry from the original message; nothing was sent.",
            );
        }
        let mut out_file = file.clone();
        let new_id = random_hex(9);
        if !has_blobs {
            if tx
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
                )
                .is_err()
            {
                return fail("mail_db", "Could not persist forward attachment blob.");
            }
            has_blobs = true;
        }
        if tx
            .execute(
                "INSERT INTO blobs (id, filename, mime, data) VALUES (?1, ?2, ?3, ?4)",
                params![new_id, filename, mime_type, data],
            )
            .is_err()
        {
            return fail("mail_db", "Could not persist forward attachment blob.");
        }
        out_file["id"] = json!(new_id);
        out_file["storageUrl"] = json!(format!("local:{new_id}"));
        out_file["size"] = json!(data.len());
        result_attachments.push(out_file);
    }
    if tx.commit().is_err() {
        return fail("mail_db", "Could not commit forward attachments.");
    }
    ok(json!({
        "emailId": email_id,
        "accountId": source_account_id,
        "attachments": result_attachments,
    }))
}

fn valid_dsn_key(val: Option<&Value>) -> Option<&str> {
    let s = val.and_then(Value::as_str)?;
    if !s.is_empty() && s.len() <= 200 {
        Some(s)
    } else {
        None
    }
}

fn has_control_chars(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

pub fn handle_dsn_redraft(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    let (reply, event) = match with_mail_write(host, WritePriority::Foreground, move |conn| {
        Ok(handle_dsn_redraft_inner(&profile, conn, &payload_owned))
    }) {
        Ok(res) => res,
        Err(err) => return err,
    };
    if let Some((channel, event_payload)) = event {
        host.emit_event(channel, event_payload);
    }
    reply
}

fn handle_dsn_redraft_inner(
    profile: &Path,
    conn: &mut Connection,
    payload: &Value,
) -> (Value, Option<(&'static str, Value)>) {
    let mut emitted = None;
    let reply = handle_dsn_redraft_body(profile, conn, payload, &mut emitted);
    (reply, emitted)
}

fn handle_dsn_redraft_body(
    profile: &Path,
    conn: &Connection,
    payload: &Value,
    emitted: &mut Option<(&'static str, Value)>,
) -> Value {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let saving = action == "save";
    let (Some(account_id), Some(email_id)) = (
        valid_dsn_key(payload.get("accountId")),
        valid_dsn_key(payload.get("emailId")),
    ) else {
        return fail(
            "invalid",
            "Open the report in the Inbox reader to start a new review.",
        );
    };
    if !saving && action != "review" {
        return fail(
            "invalid",
            "Open the report in the Inbox reader to start a new review.",
        );
    }
    let manual = |msg: &str| fail("dsn_manual", msg);

    let Some(account) = get_account(conn, account_id) else {
        return manual("This report is no longer available in the original Inbox. Reopen it after syncing the mailbox.");
    };
    let Some(report) = get_message(conn, email_id) else {
        return manual("This report is no longer available in the original Inbox. Reopen it after syncing the mailbox.");
    };
    let inbox_path =
        folder_by_well_known(conn, &account.id, "inbox").unwrap_or_else(|| "INBOX".to_owned());
    let evidence: Value = report
        .dsn_redraft_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    if report.account_id != account.id
        || report.folder_path != inbox_path
        || evidence.get("kind").and_then(Value::as_str) != Some("report")
    {
        return manual("This report is no longer available in the original Inbox. Reopen it after syncing the mailbox.");
    }
    let settings = load_settings(profile);
    if report.body_complete != 1
        || report
            .body_warning
            .as_deref()
            .is_some_and(|w| !w.is_empty())
    {
        return manual("The report does not establish one permanent invalid address and one original Message-ID. If its download is incomplete, retry it. Otherwise, review the delivery failure manually.");
    }
    if evidence.get("delayed").and_then(Value::as_bool) == Some(true) {
        let notified = evidence
            .get("notified")
            .and_then(Value::as_str)
            .unwrap_or("");
        if identity::outgoing_identity(&account.to_identity_input(), &settings, notified, None)
            .is_err()
        {
            return manual("The report was addressed to a different mailbox. Review it manually.");
        }
        return fail(
            "dsn_delayed",
            "Delivery is delayed. The mail service may retry. Wait for a final delivery report.",
        );
    }

    let orig_rfc_id = evidence.get("id").and_then(Value::as_str).unwrap_or("");
    let failed_addr = evidence.get("failed").and_then(Value::as_str).unwrap_or("");
    let notified_addr = evidence
        .get("notified")
        .and_then(Value::as_str)
        .unwrap_or("");
    if crate::address(failed_addr).is_empty()
        || crate::address(notified_addr).is_empty()
        || orig_rfc_id.trim().is_empty()
    {
        return manual("The report does not establish one permanent invalid address and one original Message-ID. If its download is incomplete, retry it. Otherwise, review the delivery failure manually.");
    }

    let Some(sent_path) = folder_by_well_known(conn, &account.id, "sentitems")
        .or_else(|| folder_by_well_known(conn, &account.id, "sent"))
    else {
        return manual("A unique original could not be verified in this mailbox’s Sent folder. Sync Sent or review the report manually.");
    };
    let originals = find_sent_by_rfc(conn, &account.id, &sent_path, orig_rfc_id);
    if originals.len() != 1 {
        return manual("A unique original could not be verified in this mailbox’s Sent folder. Sync Sent or review the report manually.");
    }
    let original = &originals[0];
    let source: Value = original
        .dsn_redraft_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    if original.has_attachments != 0 || original.attachments_json != "[]" {
        return manual("The original has attachments or its file list is unavailable. Review the original and prepare any replacement manually.");
    }
    let body_mode = source.get("body").and_then(Value::as_str).unwrap_or("text");
    let expects_html = matches!(body_mode, "html" | "both");
    let has_plain = matches!(body_mode, "text" | "both");
    let html_body = if expects_html {
        original.html_body.as_deref()
    } else {
        None
    };
    let plain_fallback = html_body.map(strip_html_plain);
    let body = if has_plain {
        original.text_body.as_deref().unwrap_or("")
    } else {
        plain_fallback.as_deref().unwrap_or("")
    };
    let old_lower = failed_addr.trim().to_ascii_lowercase();
    let recipient_match = source
        .get("recipients")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|r| r.eq_ignore_ascii_case(&old_lower))
        });
    let orig_date_ok = original
        .date_source
        .as_deref()
        .is_none_or(|s| matches!(s, "header" | "local"));
    let rep_date_ok = report
        .date_source
        .as_deref()
        .is_none_or(|s| matches!(s, "header" | "received"));
    if source.get("kind").and_then(Value::as_str) != Some("original")
        || !orig_date_ok
        || !rep_date_ok
        || !recipient_match
        || original.body_complete != 1
        || original
            .body_warning
            .as_deref()
            .is_some_and(|w| !w.is_empty())
        || body.trim().is_empty()
        || (expects_html && html_body.is_none_or(|h| h.trim().is_empty()))
    {
        return manual("The original’s complete content could not be verified. Reload it in Sent, then reopen this review.");
    }

    let from_bare = crate::address(&original.from_address);
    if from_bare.is_empty() || has_control_chars(&original.from_display_name) {
        return manual("The original From identity is unavailable for this mailbox. Review the Sent message and its sender manually.");
    }
    let identity_val = match identity::outgoing_identity(
        &account.to_identity_input(),
        &settings,
        &from_bare,
        Some(&json!(original.from_display_name)),
    ) {
        Ok(id) => id,
        Err(_) => {
            return manual("The original From identity is unavailable for this mailbox. Review the Sent message and its sender manually.");
        }
    };
    let from_address = identity_val["fromAddress"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let from_display_name = identity_val["fromDisplayName"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    if !notified_addr.eq_ignore_ascii_case(&account.email)
        && !notified_addr.eq_ignore_ascii_case(&from_address)
    {
        return manual("The report was addressed to a different mailbox. Review the delivery failure manually.");
    }
    let Some(drafts_path) = folder_by_well_known(conn, &account.id, "drafts") else {
        return manual(
            "This mailbox has no verified Drafts folder. Sync its folders before trying again.",
        );
    };
    if has_control_chars(&original.subject) {
        return manual(
            "The original subject could not be verified. Review the Sent message manually.",
        );
    }

    let key_seed = if account.mail_transport == "gmail_api" {
        json!([account.id, account.created_at, [report.gmail_id]])
    } else {
        json!([
            account.id,
            account.created_at,
            [report.folder_path, report.uid, report.uid_validity]
        ])
    };
    let draft_id = format!(
        "m-dsn-{}",
        &sha256_hex(&serde_json::to_vec(&key_seed).unwrap_or_default())[..32]
    );
    let review_proof = sha256_hex(
        &serde_json::to_vec(&json!([
            account.id,
            report.id,
            original.id,
            drafts_path,
            from_address,
            from_display_name,
            original.subject,
            body,
            html_body,
        ]))
        .unwrap_or_default(),
    );

    if let Some(existing) = get_message(conn, &draft_id) {
        if existing.account_id != account.id
            || existing.folder_path != drafts_path
            || existing.is_draft == 0
        {
            return manual(
                "The earlier corrected draft is no longer in Drafts. Review it manually.",
            );
        }
        return ok(json!({
            "accountId": account.id,
            "draftId": draft_id,
            "alreadySaved": true,
        }));
    }

    if !saving {
        return ok(json!({
            "review": review_proof,
            "mailbox": account.email,
            "fromAddress": from_address,
            "fromDisplayName": from_display_name,
            "date": original.date_iso,
            "subject": original.subject,
            "body": body,
            "htmlBody": html_body,
            "failedAddress": failed_addr,
        }));
    }

    if payload.get("review").and_then(Value::as_str) != Some(review_proof.as_str()) {
        return fail(
            "dsn_changed",
            "The mailbox, report or original changed. Close this review and open it again.",
        );
    }
    let raw_to = payload
        .get("to")
        .and_then(Value::as_str)
        .map(|s| s.trim_matches(' '))
        .unwrap_or("");
    let normalized_to = crate::address(raw_to);
    if payload.get("confirmed").and_then(Value::as_bool) != Some(true)
        || normalized_to.is_empty()
        || normalized_to.eq_ignore_ascii_case(&old_lower)
    {
        return fail(
            "invalid_recipient",
            "Enter one different email address and confirm that you checked it in an independent directory.",
        );
    }

    let snippet: String = body
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(180)
        .collect();
    let rec = json!({
        "id": draft_id,
        "accountId": account.id,
        "folderPath": drafts_path,
        "uid": 0,
        "uidValidity": 0,
        "threadId": draft_id,
        "rfcMessageId": rfc_message_id(&account.email),
        "inReplyTo": Value::Null,
        "subject": original.subject,
        "snippet": snippet,
        "from": from_address,
        "fromDisplayName": from_display_name,
        "toJson": serde_json::to_string(&vec![normalized_to]).unwrap_or_else(|_| "[]".to_owned()),
        "ccJson": "[]",
        "bccJson": "[]",
        "date": now_iso(),
        "listSortTs": now_ms(),
        "unread": false,
        "starred": false,
        "isDraft": true,
        "draftPending": true,
        "hasAttachments": false,
        "htmlBody": html_body,
        "textBody": body,
        "attachmentsJson": "[]",
        "bodyComplete": true,
        "dsnRedraftJson": "{\"kind\":\"draft\"}",
    });
    if let Err(err) = append_morrowj1_record(
        profile,
        &format!("dsn:{draft_id}"),
        &account.id,
        "mail.dsnRedraft",
        draft_id.as_bytes(),
        MutationState::IntentLogged,
        None,
    ) {
        return err;
    }
    if insert_message_row(conn, &rec).is_err() {
        return fail(
            "dsn_save",
            "The corrected draft could not be saved on this computer. Try again from the Inbox reader.",
        );
    }
    let _ = append_morrowj1_record(
        profile,
        &format!("dsn:{draft_id}"),
        &account.id,
        "mail.dsnRedraft",
        draft_id.as_bytes(),
        MutationState::Confirmed,
        Some(draft_id.clone()),
    );
    *emitted = Some((
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": drafts_path }),
    ));
    ok(json!({ "accountId": account.id, "draftId": draft_id }))
}

fn find_sent_by_rfc(
    conn: &Connection,
    account_id: &str,
    sent_path: &str,
    rfc_id: &str,
) -> Vec<MessageRow> {
    let sql = format!(
        "{} WHERE account_id = ?1 AND folder_path = ?2 AND LOWER(TRIM(COALESCE(rfc_message_id, ''))) = LOWER(TRIM(?3))",
        message_select_sql(conn)
    );
    let Ok(mut stmt) = conn.prepare_cached(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![account_id, sent_path, rfc_id], map_message_row) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn mailbox_label(account: Option<&AccountRow>) -> String {
    account.map_or_else(
        || "(Removed mailbox)".to_owned(),
        |a| {
            a.label
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&a.email)
                .to_owned()
        },
    )
}

fn normalize_message_id_str(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 512 || s.contains(['\r', '\n', '\0']) {
        return None;
    }
    let bare = s.trim_matches(['<', '>']);
    if !bare.contains('@') {
        return None;
    }
    Some(format!("<{bare}>"))
}

pub(crate) fn normalize_message_id(raw: Option<&Value>) -> Option<String> {
    normalize_message_id_str(raw.and_then(Value::as_str)?)
}

fn save_followup_settings_from_ipc(profile: &Path, patch: &Value) -> Result<FollowupSettings, Value> {
    static SAVES: Mutex<()> = Mutex::new(());
    let _guard = SAVES.lock().unwrap_or_else(|err| err.into_inner());
    let current = load_followup_settings(profile).proactive_notifications;
    let notice = &patch["proactiveNotifications"];
    let quiet_enabled = notice["quietHoursEnabled"].as_bool().unwrap_or(current.quiet_hours_enabled);
    let start = notice["quietHoursStart"].as_str().unwrap_or(&current.quiet_hours_start);
    let end = notice["quietHoursEnd"].as_str().unwrap_or(&current.quiet_hours_end);
    if notice.get("dailyCap").is_some_and(|cap| cap.as_u64().is_none_or(|cap| cap > 5))
        || (quiet_enabled && start == end)
    {
        return Err(fail("followup_settings", "Choose valid follow-up settings."));
    }
    save_followup_settings(profile, patch)
}

pub fn handle_sent_followups(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "getSettings" => return ok(json!(load_followup_settings(&profile))),
        "saveSettings" => {
            return match save_followup_settings_from_ipc(&profile, &payload["settings"]) {
                Ok(settings) => ok(json!(settings)),
                Err(error) => error,
            }
        }
        _ => {}
    }
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |conn| {
        Ok(handle_sent_followups_inner(&profile, conn, &payload_owned))
    }) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_sent_followups_inner(
    profile: &Path,
    conn: &mut Connection,
    payload: &Value,
) -> Value {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let now = now_ms();
    if matches!(action, "list" | "overview")
        && conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .and_then(|tx| {
                reconcile_replied_sent_followups(&tx, now)?;
                tx.commit()
            })
            .is_err()
    {
        return fail("mail_db", "Could not reconcile follow-up reminders.");
    }
    match action {
        "list" => {
            let sent = query_sent_followups(conn, now);
            if payload["includePersonal"] == true {
                ok(json!({ "sent": sent, "personal": query_personal_followups(conn, now) }))
            } else {
                ok(Value::Array(sent))
            }
        }
        "overview" => {
            let accounts: Vec<Value> = list_accounts(conn)
                .into_iter()
                .filter(connected)
                .map(|a| json!({ "id": a.id, "label": mailbox_label(Some(&a)) }))
                .collect();
            let sent = query_sent_followups(conn, now);
            let personal = query_personal_followups(conn, now);
            let history = query_followup_history(conn, now - RECEIPT_AGE_MS);
            let settings = load_followup_settings(profile);
            let mut data = json!({
                "accounts": accounts, "sent": sent, "personal": personal, "history": history,
            });
            update_followup_ownership(conn, profile, &settings, now, None, &mut data);
            ok(data)
        }
        "closeThread" => close_followup_thread(conn, profile, payload, now),
        "openThread" | "inspectThread" => inspect_followup_thread(conn, profile, action, payload),
        _ => handle_account_followup_action(conn, profile, action, payload, now),
    }
}

fn handle_account_followup_action(
    conn: &Connection,
    profile: &Path,
    action: &str,
    payload: &Value,
    now: i64,
) -> Value {
    let Some(account_id) = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
    else {
        return fail("sent_followup", "That mailbox is no longer connected.");
    };
    let Some(account) = get_account(conn, account_id) else {
        return fail("sent_followup", "That mailbox is no longer connected.");
    };

    if matches!(
        action,
        "inspectPersonal" | "savePersonal" | "openPersonal" | "completePersonal"
    ) {
        return handle_personal_followup(conn, &account, action, payload, now);
    }

    if action == "openReceipt" {
        let Some(rfc_id) = normalize_message_id(payload.get("messageId")) else {
            return fail(
                "sent_followup",
                "The exact reply is unavailable in this mailbox cache.",
            );
        };
        let expected_cleared = payload.get("expectedClearedAt").and_then(Value::as_i64);
        let row_meta: Option<(i64, String)> = conn
            .query_row(
                "SELECT cleared_at, reply_json FROM sent_followup_history WHERE account_id = ?1 AND rfc_id = ?2",
                params![account.id, rfc_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((cleared_at, reply_raw)) = row_meta else {
            return fail(
                "sent_followup",
                "The exact reply is unavailable in this mailbox cache.",
            );
        };
        let reply_json: Value = serde_json::from_str(&reply_raw).unwrap_or_default();
        let target_id = reply_json
            .pointer("/identity/0")
            .and_then(Value::as_str)
            .unwrap_or("");
        let target_row = get_message(conn, target_id)
            .filter(|m| m.account_id == account.id && m.body_complete == 1);
        let Some(target_row) = target_row
            .filter(|_| cleared_at >= now - RECEIPT_AGE_MS && Some(cleared_at) == expected_cleared)
        else {
            return fail(
                "sent_followup",
                "The exact reply is unavailable in this mailbox cache.",
            );
        };
        return ok(json!({
            "accountId": account.id,
            "emailId": target_id,
            "email": followup_open_email(&target_row),
        }));
    }

    if action == "inspect" {
        let Some(email_id) = payload.get("emailId").and_then(Value::as_str) else {
            return ok(Value::Null);
        };
        let Some(row) = get_message(conn, email_id).filter(|m| m.account_id == account.id) else {
            return ok(Value::Null);
        };
        let Some(rfc_id) =
            normalize_message_id(row.rfc_message_id.as_deref().map(|s| json!(s)).as_ref())
        else {
            return ok(Value::Null);
        };
        let recipient = single_recipient(&row);
        let Some(recipient_addr) = recipient else {
            return ok(Value::Null);
        };
        let saved_due: Option<i64> = conn
            .query_row(
                "SELECT due_at FROM sent_followups WHERE account_id = ?1 AND rfc_id = ?2",
                params![account.id, rfc_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        return ok(json!({
            "accountId": account.id,
            "messageId": rfc_id,
            "emailId": row.id,
            "recipient": recipient_addr,
            "subject": if row.subject.is_empty() { "(No subject)" } else { &row.subject },
            "dueAt": saved_due,
        }));
    }

    let Some(rfc_id) = normalize_message_id(payload.get("messageId")) else {
        return fail("sent_followup", "Choose an exact Sent message.");
    };
    let saved: Option<(i64, String)> = conn
        .query_row(
            "SELECT due_at, source_json FROM sent_followups WHERE account_id = ?1 AND rfc_id = ?2",
            params![account.id, rfc_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten();
    let existing_due = saved.as_ref().map(|(d, _)| *d);
    let expected_due = payload.get("expectedDueAt").and_then(Value::as_i64);
    if expected_due != existing_due {
        return fail(
            "sent_followup",
            "That reminder changed. Reopen it before trying again.",
        );
    }

    match action {
        "open" => {
            if saved.is_none() {
                return fail(
                    "sent_followup",
                    "The original Sent message could not be verified.",
                );
            }
            let sent_path = folder_by_well_known(conn, &account.id, "sentitems")
                .or_else(|| folder_by_well_known(conn, &account.id, "sent"))
                .unwrap_or_default();
            let candidates = find_sent_by_rfc(conn, &account.id, &sent_path, &rfc_id);
            let Some(row) = candidates.into_iter().next() else {
                return fail(
                    "sent_followup",
                    "The original Sent message could not be verified.",
                );
            };
            if row.body_complete != 1 {
                return fail("sent_followup", "Download the complete Sent message first.");
            }
            ok(json!({
                "accountId": account.id,
                "emailId": row.id,
                "folderId": row.folder_path,
                "email": followup_open_email(&row),
            }))
        }
        "dismiss" => {
            if let Some((_, source_json)) = saved {
                let deleted = conn
                    .execute(
                        "DELETE FROM sent_followups WHERE account_id = ?1 AND rfc_id = ?2",
                        params![account.id, rfc_id],
                    )
                    .unwrap_or(0);
                if deleted > 0 {
                    let src: Value = serde_json::from_str(&source_json).unwrap_or_default();
                    let subject = followup_source_subject(conn, &src, None);
                    let _ = record_followup_history(
                        conn,
                        &account.id,
                        &rfc_id,
                        now,
                        &subject,
                        &json!({ "identity": [], "clearedBy": "dismiss" }),
                    );
                }
            }
            ok(json!(true))
        }
        "save" => {
            let Some(due_at) = payload.get("dueAt").and_then(Value::as_i64) else {
                return fail("sent_followup", "Choose a future date and time.");
            };
            if due_at <= now {
                return fail("sent_followup", "Choose a future date and time.");
            }
            let source_json = if let Some((_, existing_source)) = saved {
                existing_source
            } else {
                let total: i64 = conn
                    .query_row("SELECT COUNT(*) FROM sent_followups", [], |r| r.get(0))
                    .unwrap_or(0);
                if usize::try_from(total).unwrap_or(usize::MAX) >= MAX_REMINDERS {
                    return fail(
                        "sent_followup",
                        "Dismiss an existing follow-up reminder before adding another.",
                    );
                }
                let email_id = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
                let Some(row) = get_message(conn, email_id).filter(|m| m.account_id == account.id)
                else {
                    return fail(
                        "sent_followup",
                        "Choose a confirmed Sent message to one recipient.",
                    );
                };
                let source = if payload["threadReminder"] == true {
                    let Some(sent) = get_followup_message(conn, &account.id, &row.id) else {
                        return fail("sent_followup", "Choose a confirmed Sent message.");
                    };
                    let Some(sender) =
                        FollowupAccount::load(conn, account.clone(), &load_settings(profile))
                    else {
                        return fail("sent_followup", "That mailbox is no longer connected.");
                    };
                    let entries = chronology(&sender, std::slice::from_ref(&sent));
                    let Some(entry) = entries.first().filter(|entry| {
                        entry.own
                            && entry.role == FolderRole::Sent
                            && normalize_message_id(
                                sent.rfc_message_id.as_deref().map(|id| json!(id)).as_ref(),
                            )
                            .as_deref()
                                == Some(&rfc_id)
                    }) else {
                        return fail("sent_followup", "Choose a confirmed Sent message.");
                    };
                    let mut recipients: Vec<_> = entry
                        .to
                        .iter()
                        .chain(&entry.cc)
                        .filter(|email| !sender.own.contains(*email))
                        .collect();
                    recipients.sort_unstable();
                    recipients.dedup();
                    if recipients.is_empty() || recipients.len() > 100 {
                        return fail(
                            "sent_followup",
                            "Choose a Sent message with confirmed recipients.",
                        );
                    }
                    json!({ "recipient": recipients.iter().map(|email| email.as_str()).collect::<Vec<_>>().join(", "),
                        "recipients": recipients, "sentAt": effective_ts(&sent) })
                } else {
                    let Some(recipient) = single_recipient(&row) else {
                        return fail(
                            "sent_followup",
                            "Choose a confirmed Sent message to one recipient.",
                        );
                    };
                    json!({ "recipient": recipient, "sentAt": row.date_iso })
                };
                let mut source = source;
                source["id"] = json!(row.id);
                source["rfcId"] = json!(rfc_id);
                source["folderPath"] = json!(row.folder_path);
                source.to_string()
            };
            if conn
                .execute(
                    "INSERT OR REPLACE INTO sent_followups (account_id, rfc_id, due_at, source_json) VALUES (?1, ?2, ?3, ?4)",
                    params![account.id, rfc_id, due_at, source_json],
                )
                .is_err()
            {
                return fail("mail_db", "Could not save follow-up reminder.");
            }
            ok(json!(true))
        }
        _ => fail("sent_followup", "Unsupported follow-up action."),
    }
}

fn single_recipient(row: &MessageRow) -> Option<String> {
    let mut addrs = Vec::new();
    for raw in [&row.to_json, &row.cc_json, &row.bcc_json] {
        addrs.extend(crate::addresses(
            &serde_json::from_str(raw).unwrap_or(Value::Null),
        ));
    }
    let unique: HashSet<String> = addrs.into_iter().collect();
    if unique.len() == 1 {
        unique.into_iter().next()
    } else {
        None
    }
}

fn followup_open_email(row: &MessageRow) -> Value {
    json!({
        "id": row.id,
        "accountId": row.account_id,
        "folderId": row.folder_path,
        "subject": row.subject,
        "from": row.from_addr,
        "fromAddress": row.from_address,
        "fromDisplayName": row.from_display_name,
        "to": crate::storage::json_string_array(&row.to_json),
        "cc": crate::storage::json_string_array(&row.cc_json),
        "date": row.date_iso,
        "textBody": row.text_body,
        "htmlBody": row.html_body,
        "bodyComplete": true,
    })
}

fn handle_personal_followup(
    conn: &Connection,
    account: &AccountRow,
    action: &str,
    payload: &Value,
    now: i64,
) -> Value {
    let Some(email_id) = payload
        .get("emailId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
    else {
        return fail("sent_followup", "Choose an exact incoming message.");
    };
    let row = get_message(conn, email_id).filter(|m| m.account_id == account.id);
    let saved: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT due_at, label, source_json FROM personal_followups WHERE account_id = ?1 AND message_id = ?2",
            params![account.id, email_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten();
    if action == "inspectPersonal" {
        let Some(msg) = row else {
            return ok(Value::Null);
        };
        return ok(json!({
            "accountId": account.id,
            "emailId": email_id,
            "subject": if msg.subject.is_empty() { "(No subject)" } else { &msg.subject },
            "dueAt": saved.as_ref().map(|(d, _, _)| *d),
            "label": saved.as_ref().map_or("", |(_, l, _)| l.as_str()),
        }));
    }
    let existing_due = saved.as_ref().map(|(d, _, _)| *d);
    let existing_label = saved.as_ref().map_or("", |(_, l, _)| l.as_str());
    let expected_due = payload.get("expectedDueAt").and_then(Value::as_i64);
    let expected_label = payload
        .get("expectedLabel")
        .and_then(Value::as_str)
        .unwrap_or("");
    if expected_due != existing_due || expected_label != existing_label {
        return fail(
            "sent_followup",
            "That follow-up changed. Reopen it before trying again.",
        );
    }
    match action {
        "openPersonal" => {
            let Some(target_row) = row.as_ref().filter(|m| {
                saved.is_some()
                    && m.body_complete == 1
                    && m.body_warning.as_deref().is_none_or(str::is_empty)
            }) else {
                return fail(
                    "sent_followup",
                    "The complete original is unavailable in this mailbox cache.",
                );
            };
            ok(json!({
                "accountId": account.id,
                "emailId": email_id,
                "email": followup_open_email(target_row),
            }))
        }
        "completePersonal" => {
            if saved.is_none() {
                return fail("sent_followup", "That follow-up is no longer available.");
            }
            let _ = conn.execute(
                "DELETE FROM personal_followups WHERE account_id = ?1 AND message_id = ?2",
                params![account.id, email_id],
            );
            ok(json!(true))
        }
        "savePersonal" => {
            let label = payload
                .get("label")
                .and_then(Value::as_str)
                .map_or("", str::trim);
            if label.chars().count() > 120 || has_control_chars(label) {
                return fail(
                    "sent_followup",
                    "Use a label of at most 120 characters on one line.",
                );
            }
            let Some(due_at) = payload
                .get("dueAt")
                .and_then(Value::as_i64)
                .filter(|d| *d > now)
            else {
                return fail("sent_followup", "Choose a future date and time.");
            };
            let Some(msg) = row else {
                return fail(
                    "sent_followup",
                    "The original incoming message could not be verified.",
                );
            };
            if saved.is_none() {
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM personal_followups", [], |r| r.get(0))
                    .unwrap_or(0);
                if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_REMINDERS {
                    return fail(
                        "sent_followup",
                        "Complete an existing follow-up before adding another.",
                    );
                }
            }
            let source_json = saved.map_or_else(
                || {
                    serde_json::to_string(&json!({
                        "binding": account.id,
                        "identity": [msg.id, msg.folder_path, msg.uid, msg.uid_validity],
                    }))
                    .unwrap_or_else(|_| "{}".to_owned())
                },
                |(_, _, src)| src,
            );
            if conn
                .execute(
                    "INSERT OR REPLACE INTO personal_followups (account_id, message_id, due_at, label, source_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![account.id, email_id, due_at, label, source_json],
                )
                .is_err()
            {
                return fail("mail_db", "Could not save personal follow-up.");
            }
            ok(json!(true))
        }
        _ => fail("sent_followup", "Unsupported personal follow-up action."),
    }
}

fn followup_source_subject(conn: &Connection, src: &Value, reply: Option<&MessageRow>) -> String {
    src.get("id")
        .and_then(Value::as_str)
        .and_then(|id| get_message_date_and_subject(conn, id))
        .map(|(_, subject)| subject)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            src.get("subject")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            reply
                .map(|r| r.subject.clone())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "(No subject)".to_owned())
}

fn record_followup_history(
    conn: &Connection,
    account_id: &str,
    rfc_id: &str,
    cleared_at: i64,
    subject: &str,
    reply_json: &Value,
) -> rusqlite::Result<()> {
    if !table_exists(conn, "sent_followup_history") {
        return Ok(());
    }
    let subject_text = if subject.trim().is_empty() {
        "(No subject)"
    } else {
        subject
    };
    let reply_raw = serde_json::to_string(reply_json).unwrap_or_else(|_| "{}".to_owned());
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO sent_followup_history (account_id, rfc_id, cleared_at, subject, reply_json) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    stmt.execute(params![account_id, rfc_id, cleared_at, subject_text, reply_raw])?;
    Ok(())
}

fn non_reply_folders(conn: &Connection, account_id: &str) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path FROM folders
         WHERE account_id = ?1
           AND LOWER(COALESCE(well_known, '')) IN ('sentitems', 'sent', 'drafts', 'deleteditems', 'trash', 'junkemail', 'junk', 'spam')",
    )?;
    let rows = stmt.query_map([account_id], |r| r.get::<_, String>(0))?;
    rows.collect()
}

fn load_sent_followup_entries(
    conn: &Connection,
) -> rusqlite::Result<Vec<(String, String, String)>> {
    let mut stmt =
        conn.prepare_cached("SELECT account_id, rfc_id, source_json FROM main.sent_followups")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    rows.collect()
}

fn table_has_any_row(conn: &Connection, exists_sql: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare_cached(exists_sql)?;
    stmt.query_row([], |r| r.get::<_, bool>(0))
}

struct PreparedSentFollowup<'a> {
    rfc_id: &'a str,
    src: Value,
    orig_id: String,
    thread_reminder: bool,
    recipients: HashSet<String>,
    sent_floor: i64,
    norm_rfc: String,
}

type MatchedSentReply = (String, String, String, MessageRow, String);

fn scan_confirmed_replies_for_sent_followups(
    conn: &Connection,
    entries: &[(String, String, String)],
    stop_on_first: bool,
) -> rusqlite::Result<Vec<MatchedSentReply>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut grouped_order: Vec<&str> = Vec::new();
    let mut grouped: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, (account_id, _, _)) in entries.iter().enumerate() {
        grouped
            .entry(account_id.as_str())
            .or_insert_with(|| {
                grouped_order.push(account_id.as_str());
                Vec::new()
            })
            .push(idx);
    }

    let mut matched = Vec::new();
    for account_id in grouped_order {
        let Some(account) = get_account(conn, account_id) else {
            continue;
        };
        let own_email = crate::address(&account.email);
        let mut targets: Vec<PreparedSentFollowup<'_>> = Vec::new();
        let mut by_bare_lower: HashMap<String, Vec<usize>> = HashMap::new();

        for &entry_idx in &grouped[account_id] {
            let (_, ref rfc_id, ref source_raw) = entries[entry_idx];
            let src: Value = serde_json::from_str(source_raw).unwrap_or_default();
            let orig_id = src
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let thread_reminder = src["recipients"].is_array();
            let recipients: HashSet<_> = if thread_reminder {
                crate::addresses(&src["recipients"]).into_iter().collect()
            } else {
                src["recipient"]
                    .as_str()
                    .map(crate::address)
                    .filter(|email| !email.is_empty())
                    .into_iter()
                    .collect()
            };
            if recipients.is_empty() || recipients.iter().all(|recipient| *recipient == own_email) {
                continue;
            }
            let Some(sent_ms) = src.get("sentAt").and_then(parse_timestamp_ms).or_else(|| {
                if orig_id.is_empty() {
                    None
                } else {
                    get_message_date_and_subject(conn, &orig_id)
                        .and_then(|(date_iso, _)| parse_timestamp_ms(&json!(date_iso)))
                }
            }) else {
                continue;
            };
            let Some(norm_rfc) = normalize_message_id_str(rfc_id) else {
                continue;
            };
            let bare_lower = norm_rfc
                .strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))
                .unwrap_or(norm_rfc.as_str())
                .to_ascii_lowercase();
            let target_idx = targets.len();
            targets.push(PreparedSentFollowup {
                rfc_id: rfc_id.as_str(),
                src,
                orig_id,
                thread_reminder,
                recipients,
                sent_floor: (sent_ms / 1000) * 1000,
                norm_rfc,
            });
            by_bare_lower
                .entry(bare_lower)
                .or_default()
                .push(target_idx);
        }

        if targets.is_empty() {
            continue;
        }
        let excluded = non_reply_folders(conn, account_id)?;
        let mut candidate_ids: Vec<Vec<String>> = vec![Vec::new(); targets.len()];
        {
            let mut stmt = conn.prepare_cached(
                "SELECT id, folder_path, in_reply_to
                 FROM messages
                 WHERE account_id = ?1
                   AND is_draft = 0
                   AND in_reply_to IS NOT NULL
                   AND TRIM(in_reply_to) != ''",
            )?;
            let mut rows = stmt.query([account_id])?;
            while let Some(row) = rows.next()? {
                let folder_path: String = row.get(1)?;
                if excluded.contains(&folder_path) {
                    continue;
                }
                let irt_raw: String = row.get(2)?;
                let trimmed = irt_raw.trim();
                if trimmed.is_empty() || trimmed.len() > 512 || trimmed.contains(['\r', '\n', '\0']) {
                    continue;
                }
                let bare = trimmed
                    .strip_prefix('<')
                    .and_then(|s| s.strip_suffix('>'))
                    .unwrap_or(trimmed);
                if !bare.contains('@') {
                    continue;
                }
                if let Some(target_indices) = by_bare_lower.get(&bare.to_ascii_lowercase()) {
                    let msg_id: String = row.get(0)?;
                    for &ti in target_indices {
                        candidate_ids[ti].push(msg_id.clone());
                    }
                }
            }
        }

        let mut loaded_candidates: HashMap<String, Option<MessageRow>> = HashMap::new();
        for (ti, target) in targets.iter().enumerate() {
            if candidate_ids[ti].is_empty() {
                continue;
            }
            let mut rows: Vec<MessageRow> = Vec::with_capacity(candidate_ids[ti].len());
            for msg_id in &candidate_ids[ti] {
                let loaded = loaded_candidates
                    .entry(msg_id.clone())
                    .or_insert_with(|| get_followup_message(conn, account_id, msg_id));
                if let Some(row) = loaded.as_ref() {
                    rows.push(row.clone());
                }
            }
            rows.sort_by(|a, b| {
                b.body_complete
                    .cmp(&a.body_complete)
                    .then_with(|| a.date_iso.cmp(&b.date_iso))
                    .then_with(|| a.id.cmp(&b.id))
            });
            for row in rows {
                if row.id == target.orig_id || excluded.contains(&row.folder_path) {
                    continue;
                }
                if row
                    .dsn_redraft_json
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    continue;
                }
                let Some(reply_norm_irt) =
                    row.in_reply_to.as_deref().and_then(normalize_message_id_str)
                else {
                    continue;
                };
                if !reply_norm_irt.eq_ignore_ascii_case(&target.norm_rfc) {
                    continue;
                }
                let reply_from = crate::address(if !row.from_address.is_empty() {
                    &row.from_address
                } else {
                    &row.from_addr
                });
                if reply_from == own_email
                    || !target.recipients.contains(&reply_from)
                    || (target.thread_reminder
                        && noise(
                            row.dsn_redraft_json.as_deref(),
                            row.list_unsubscribe_json.as_deref(),
                            &reply_from,
                            &row_headers(row.recipient_headers_json.as_deref()),
                        ))
                {
                    continue;
                }
                let Some(reply_ms) = parse_timestamp_ms(&json!(row.date_iso)) else {
                    continue;
                };
                if reply_ms < target.sent_floor {
                    continue;
                }
                let subject = followup_source_subject(conn, &target.src, Some(&row));
                matched.push((
                    account_id.to_owned(),
                    target.rfc_id.to_owned(),
                    subject,
                    row,
                    reply_from,
                ));
                if stop_on_first {
                    return Ok(matched);
                }
                break;
            }
        }
    }
    Ok(matched)
}

fn reconcile_replied_sent_followups(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    if !try_table_exists(conn, "sent_followups")? {
        return Ok(());
    }
    let entries = load_sent_followup_entries(conn)?;
    if entries.is_empty() {
        return Ok(());
    }
    let matched = scan_confirmed_replies_for_sent_followups(conn, &entries, false)?;
    for (account_id, rfc_id, subject, reply_row, reply_from) in matched {
        let deleted = conn
            .prepare_cached("DELETE FROM sent_followups WHERE account_id = ?1 AND rfc_id = ?2")?
            .execute(params![account_id, rfc_id])?;
        if deleted > 0 {
            record_followup_history(
                conn,
                &account_id,
                &rfc_id,
                now,
                &subject,
                &json!({
                    "identity": [reply_row.id, reply_row.folder_path, reply_row.uid, reply_row.uid_validity],
                    "from": reply_from,
                    "date": reply_row.date_iso,
                    "clearedBy": "reply",
                }),
            )?;
        }
    }
    Ok(())
}

#[derive(Debug)]
pub struct DueManualFollowup {
    pub account_id: String,
    pub item_key: String,
    pub due_ms: i64,
    pub email_id: String,
    pub folder_id: String,
    pub participant: String,
    pub subject: String,
    pub sent: bool,
}

type MailboxFollowupState = Option<(
    FollowupAccount,
    HashSet<String>,
    HashMap<String, (i64, String)>,
)>;

struct RawManualFollowupRow {
    account_id: String,
    item_key: String,
    due_ms: i64,
    source_raw: String,
}

fn build_due_manual_followup_row(
    conn: &Connection,
    now_ms: i64,
    sent: bool,
    raw: RawManualFollowupRow,
    mailboxes: &mut HashMap<String, MailboxFollowupState>,
) -> rusqlite::Result<Option<DueManualFollowup>> {
    let RawManualFollowupRow {
        account_id,
        item_key,
        due_ms,
        source_raw,
    } = raw;
    let entry = match mailboxes.entry(account_id.clone()) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(slot) => {
            let loaded = match get_account(conn, &account_id) {
                None => None,
                Some(row) => match FollowupAccount::try_load(conn, row, &Value::Null)? {
                    None => None,
                    Some(account) => Some((
                        account,
                        try_active_snoozes(conn, &account_id, now_ms)?,
                        try_read_closures(conn, &account_id)?,
                    )),
                },
            };
            slot.insert(loaded)
        }
    };
    let Some((account, snoozes, closures)) = entry.as_ref() else {
        return Ok(None);
    };
    let source: Value = serde_json::from_str(&source_raw).unwrap_or_default();
    let Some(email_id) = (if sent {
        source["id"].as_str()
    } else {
        Some(item_key.as_str())
    }) else {
        return Ok(None);
    };
    let Some(message) = get_followup_message(conn, &account_id, email_id) else {
        return Ok(None);
    };
    let folder = account.role(&message);
    if message.is_draft != 0
        || message.draft_pending != 0
        || folder == FolderRole::Excluded
        || snoozes.contains(thread_key(&message))
        || closures.contains_key(thread_key(&message))
        || (sent
            && (folder != FolderRole::Sent
                || !message.rfc_message_id.as_deref().is_some_and(|id| {
                    id.trim()
                        .trim_matches(['<', '>'])
                        .eq_ignore_ascii_case(item_key.trim_matches(['<', '>']))
                })))
    {
        return Ok(None);
    }
    let participant = if sent {
        let Some(recipient) = source["recipient"].as_str().filter(|s| !s.trim().is_empty()) else {
            return Ok(None);
        };
        if source.get("sentAt").and_then(parse_timestamp_ms).is_none()
            && parse_timestamp_ms(&json!(message.date_iso)).is_none()
        {
            return Ok(None);
        }
        recipient.to_owned()
    } else {
        message.from_addr
    };
    Ok(Some(DueManualFollowup {
        account_id,
        item_key,
        due_ms,
        email_id: message.id,
        folder_id: message.folder_path,
        participant,
        subject: message.subject,
        sent,
    }))
}

fn collect_due_manual_followups_read_only(
    conn: &Connection,
    now_ms: i64,
    include_sent: bool,
    include_personal: bool,
) -> rusqlite::Result<(Vec<DueManualFollowup>, Option<i64>)> {
    let mut due = Vec::new();
    let mut next: Option<i64> = None;
    let mut mailboxes = HashMap::new();
    let tables = [
        (
            include_sent,
            true,
            "SELECT account_id, rfc_id, due_at, source_json FROM main.sent_followups WHERE due_at <= ?1",
            "SELECT account_id, rfc_id, due_at, source_json FROM main.sent_followups WHERE due_at > ?1 ORDER BY due_at ASC",
        ),
        (
            include_personal,
            false,
            "SELECT account_id, message_id, due_at, source_json FROM main.personal_followups WHERE due_at <= ?1",
            "SELECT account_id, message_id, due_at, source_json FROM main.personal_followups WHERE due_at > ?1 ORDER BY due_at ASC",
        ),
    ];

    for (enabled, sent, due_sql, future_sql) in tables {
        if !enabled {
            continue;
        }
        {
            let mut stmt = conn.prepare_cached(due_sql)?;
            let mut rows = stmt.query([now_ms])?;
            while let Some(row) = rows.next()? {
                let raw = RawManualFollowupRow {
                    account_id: row.get(0)?,
                    item_key: row.get(1)?,
                    due_ms: row.get(2)?,
                    source_raw: row.get(3)?,
                };
                if let Some(item) =
                    build_due_manual_followup_row(conn, now_ms, sent, raw, &mut mailboxes)?
                {
                    due.push(item);
                }
            }
        }
        {
            let mut stmt = conn.prepare_cached(future_sql)?;
            let mut rows = stmt.query([now_ms])?;
            while let Some(row) = rows.next()? {
                let due_ms = row.get::<_, i64>(2)?;
                if next.is_some_and(|earliest| due_ms >= earliest) {
                    break;
                }
                let raw = RawManualFollowupRow {
                    account_id: row.get(0)?,
                    item_key: row.get(1)?,
                    due_ms,
                    source_raw: row.get(3)?,
                };
                if build_due_manual_followup_row(conn, now_ms, sent, raw, &mut mailboxes)?
                    .is_some()
                {
                    next = Some(due_ms);
                    break;
                }
            }
        }
    }
    Ok((due, next))
}

fn try_list_due_manual_followups_in_tx(
    conn: &Connection,
    now_ms: i64,
) -> rusqlite::Result<(Vec<DueManualFollowup>, Option<i64>)> {
    reconcile_replied_sent_followups(conn, now_ms)?;
    let has_sent = try_table_exists(conn, "sent_followups")?;
    let has_personal = try_table_exists(conn, "personal_followups")?;
    collect_due_manual_followups_read_only(conn, now_ms, has_sent, has_personal)
}

pub fn list_due_manual_followups(
    conn: &Connection,
    now_ms: i64,
) -> (Vec<DueManualFollowup>, Option<i64>) {
    try_list_due_manual_followups(conn, now_ms).unwrap_or_default()
}

/// The notification host needs errors to abort its reservation transaction.
pub fn try_list_due_manual_followups(
    conn: &Connection,
    now_ms: i64,
) -> rusqlite::Result<(Vec<DueManualFollowup>, Option<i64>)> {
    if conn.is_autocommit() {
        // Read-only DEFERRED snapshot pre-scan: acquires 0 write locks when idle
        // or when no sent_followups have received a confirmed reply.
        let read_tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
        let has_sent_table = try_table_exists(&read_tx, "sent_followups")?;
        let has_personal_table = try_table_exists(&read_tx, "personal_followups")?;
        let sent_entries = if has_sent_table {
            load_sent_followup_entries(&read_tx)?
        } else {
            Vec::new()
        };
        let has_personal_rows = if has_personal_table {
            table_has_any_row(
                &read_tx,
                "SELECT EXISTS (SELECT 1 FROM main.personal_followups)",
            )?
        } else {
            false
        };
        if sent_entries.is_empty() && !has_personal_rows {
            drop(read_tx);
            return Ok((Vec::new(), None));
        }
        let needs_write_reconcile = !sent_entries.is_empty()
            && !scan_confirmed_replies_for_sent_followups(&read_tx, &sent_entries, true)?
                .is_empty();
        if !needs_write_reconcile {
            let result = collect_due_manual_followups_read_only(
                &read_tx,
                now_ms,
                !sent_entries.is_empty(),
                has_personal_rows,
            )?;
            drop(read_tx);
            return Ok(result);
        }
        // Release the read snapshot before acquiring IMMEDIATE to avoid WAL lock-upgrade errors.
        drop(read_tx);

        #[cfg(test)]
        MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|count| count.set(count.get() + 1));
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let result = try_list_due_manual_followups_in_tx(&tx, now_ms)?;
        tx.commit()?;
        return Ok(result);
    }
    try_list_due_manual_followups_in_tx(conn, now_ms)
}

fn query_sent_followups(conn: &Connection, now: i64) -> Vec<Value> {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT account_id, rfc_id, due_at, source_json FROM sent_followups ORDER BY due_at ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut accounts: HashMap<String, Option<AccountRow>> = HashMap::new();
    rows.flatten()
        .map(|(account_id, rfc_id, due_at, source_raw)| {
            let acct = accounts
                .entry(account_id.clone())
                .or_insert_with(|| get_account(conn, &account_id));
            let src: Value = serde_json::from_str(&source_raw).unwrap_or_default();
            let msg = src
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| get_message(conn, id));
            let subject = msg
                .as_ref()
                .map(|m| m.subject.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("(Sent message unavailable)");
            let can_open = msg.as_ref().is_some_and(|m| m.body_complete == 1);
            json!({
                "accountId": account_id,
                "mailbox": mailbox_label(acct.as_ref()),
                "messageId": rfc_id,
                "dueAt": due_at,
                "subject": subject,
                "recipient": src.get("recipient").and_then(Value::as_str).unwrap_or(""),
                "canOpen": can_open,
                "state": if due_at > now { "waiting" } else { "due" },
            })
        })
        .collect()
}

fn query_personal_followups(conn: &Connection, now: i64) -> Vec<Value> {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT account_id, message_id, due_at, label, source_json FROM personal_followups ORDER BY due_at ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut accounts: HashMap<String, Option<AccountRow>> = HashMap::new();
    rows.flatten()
        .map(|(account_id, message_id, due_at, label, _)| {
            let acct = accounts
                .entry(account_id.clone())
                .or_insert_with(|| get_account(conn, &account_id));
            let msg = get_message(conn, &message_id).filter(|m| m.account_id == account_id);
            let subject = msg
                .as_ref()
                .map(|m| m.subject.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("(Incoming message unavailable)");
            let can_open = msg.as_ref().is_some_and(|m| {
                m.body_complete == 1 && m.body_warning.as_deref().is_none_or(str::is_empty)
            });
            json!({
                "accountId": account_id,
                "mailbox": mailbox_label(acct.as_ref()),
                "emailId": message_id,
                "dueAt": due_at,
                "label": label,
                "subject": subject,
                "state": if due_at <= now { "due" } else { "waiting" },
                "canOpen": can_open,
                "canEdit": msg.is_some(),
            })
        })
        .collect()
}

fn query_followup_history(conn: &Connection, min_cleared: i64) -> Vec<Value> {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT account_id, rfc_id, cleared_at, subject, reply_json
         FROM sent_followup_history WHERE cleared_at >= ?1 ORDER BY cleared_at DESC LIMIT 20",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([min_cleared], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut accounts: HashMap<String, Option<AccountRow>> = HashMap::new();
    rows.flatten()
        .map(|(account_id, rfc_id, cleared_at, subject, reply_raw)| {
            let acct = accounts
                .entry(account_id.clone())
                .or_insert_with(|| get_account(conn, &account_id));
            let proof: Value = serde_json::from_str(&reply_raw).unwrap_or_default();
            let target_id = proof
                .pointer("/identity/0")
                .and_then(Value::as_str)
                .unwrap_or("");
            let can_open = !target_id.is_empty()
                && get_message(conn, target_id)
                    .is_some_and(|m| m.account_id == account_id && m.body_complete == 1);
            json!({
                "accountId": account_id,
                "mailbox": mailbox_label(acct.as_ref()),
                "messageId": rfc_id,
                "subject": subject,
                "clearedAt": cleared_at,
                "canOpen": can_open,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::Window;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempProfile(PathBuf);
    impl TempProfile {
        fn new(label: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-compose-followups-{}-{}-{n}",
                std::process::id(),
                label
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct FollowupHost(PathBuf);
    impl SpokeHost for FollowupHost {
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

    fn seed_followup_db(dir: &Path, include_history_table: bool) -> Connection {
        let conn = Connection::open(dir.join("mail.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
             CREATE TABLE sent_followups (account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, due_at INTEGER NOT NULL, source_json TEXT NOT NULL, PRIMARY KEY (account_id, rfc_id));
             CREATE TABLE personal_followups (account_id TEXT NOT NULL, message_id TEXT NOT NULL, due_at INTEGER NOT NULL, label TEXT NOT NULL, source_json TEXT NOT NULL, PRIMARY KEY (account_id, message_id));
             INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name)
             VALUES ('acct-1', 'owner@example.test', 'owner@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 1000, 'Owner');
             INSERT INTO folders (account_id, path, name, well_known)
             VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox'), ('acct-1', 'Sent', 'Sent', 'sentitems');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, text_body, body_complete)
             VALUES ('sent-1', 'acct-1', 'Sent', 10, 1, 'thr-1', '<orig-1@example.test>', 'Contract Review', 'owner@example.test', 'owner@example.test', '[\"bob@example.test\"]', '2026-01-01T10:00:00Z', 1000, 'Please review.', 1),
                    ('sent-2', 'acct-1', 'Sent', 11, 1, 'thr-2', '<orig-2@example.test>', 'Budget Draft', 'owner@example.test', 'owner@example.test', '[\"carol@example.test\"]', '2026-01-01T11:00:00Z', 1100, 'Budget attached.', 1);",
        )
        .unwrap();
        if include_history_table {
            conn.execute_batch(
                "CREATE TABLE sent_followup_history (account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, cleared_at INTEGER NOT NULL, subject TEXT NOT NULL, reply_json TEXT NOT NULL, PRIMARY KEY (account_id, rfc_id));",
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn due_reminder_manual_items_preserve_legacy_list_shape() {
        let profile = TempProfile::new("due-reminder");
        let conn = seed_followup_db(&profile.0, true);
        let now = now_ms();
        conn.execute(
            "INSERT INTO sent_followups VALUES
             ('acct-1', '<orig-1@example.test>', ?1, '{\"id\":\"sent-1\",\"recipient\":\"bob@example.test\"}'),
             ('acct-1', '<orig-2@example.test>', ?1 + 60000, '{\"id\":\"sent-2\",\"recipient\":\"carol@example.test\"}')",
            [now],
        ).unwrap();
        conn.execute_batch(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'Bin', 'Bin', 'deleteditems');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id,
                 subject, from_addr, date_iso, list_sort_ts, in_reply_to) VALUES
               ('reply', 'acct-1', 'INBOX', 12, 1, 'thr-1', 'Reply', 'bob@example.test',
                '2026-01-01T14:00:00Z', 1200, '<orig-1@example.test>'),
               ('bill', 'acct-1', 'INBOX', 13, 1, 'bill', 'Bill', 'billing@example.test',
                '2026-01-01T14:00:00Z', 1200, NULL),
               ('snoozed', 'acct-1', 'INBOX', 14, 1, 'snoozed', 'Snoozed', '',
                '2026-01-01T14:00:00Z', 1200, NULL),
               ('trashed', 'acct-1', 'Bin', 15, 1, 'trashed', 'Trashed', '',
                '2026-01-01T14:00:00Z', 1200, NULL),
               ('closed', 'acct-1', 'INBOX', 16, 1, 'closed', 'Closed', '',
                '2026-01-01T14:00:00Z', 1200, NULL);
             CREATE TABLE snooze (account_id TEXT, thread_id TEXT, until_iso TEXT);
             INSERT INTO snooze VALUES ('acct-1', 'snoozed', '2099-01-01T00:00:00.000Z');
             CREATE TABLE followup_thread_closures (account_id TEXT, thread_key TEXT, closed_last_ts INTEGER, closed_message_id TEXT);
             INSERT INTO followup_thread_closures VALUES ('acct-1', 'closed', 1200, 'closed');",
        ).unwrap();
        for id in ["bill", "snoozed", "trashed", "closed"] {
            conn.execute(
                "INSERT INTO personal_followups VALUES ('acct-1', ?1, ?2, '', '{}')",
                params![id, now],
            ).unwrap();
        }
        let (due, next) = list_due_manual_followups(&conn, now);
        assert_eq!(next, Some(now + 60_000));
        assert_eq!(due.len(), 1, "{due:?}");
        assert_eq!(due[0].email_id, "bill");
        assert!(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sent_followup_history WHERE rfc_id = '<orig-1@example.test>')",
            [], |row| row.get::<_, bool>(0)
        ).unwrap());
        let mut host = FollowupHost(profile.0.clone());
        let legacy = handle_sent_followups(&mut host, &json!({ "action": "list" }));
        let opt_in = handle_sent_followups(&mut host, &json!({ "action": "list", "includePersonal": true }));
        let sent = &legacy["value"]["data"];
        assert_eq!(sent.as_array().unwrap().len(), 1, "{legacy}");
        assert_eq!(opt_in["value"]["data"]["sent"], *sent);
        assert!(opt_in["value"]["data"]["personal"].as_array().unwrap()
            .iter().any(|row| row["emailId"] == "bill" && row["state"] == "due"));
    }

    #[test]
    fn sent_followup_reply_clear_and_dismiss_populate_history_safely() {
        let profile = TempProfile::new("history");
        let conn = seed_followup_db(&profile.0, true);
        let mut host = FollowupHost(profile.0.clone());
        let future = now_ms() + 300_000;

        for (email_id, msg_id) in [
            ("sent-1", "<orig-1@example.test>"),
            ("sent-2", "<orig-2@example.test>"),
        ] {
            let saved = handle_sent_followups(
                &mut host,
                &json!({
                    "action": "save",
                    "accountId": "acct-1",
                    "emailId": email_id,
                    "messageId": msg_id,
                    "dueAt": future,
                    "expectedDueAt": null,
                }),
            );
            assert_eq!(saved["value"]["success"], true, "{saved}");
        }

        // Unrelated / invalid replies (wrong sender, draft, DSN report, earlier date) must NOT clear sent-1.
        conn.execute_batch(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, text_body, is_draft, body_complete, dsn_redraft_json)
             VALUES
               ('bad-sender', 'acct-1', 'INBOX', 20, 1, 'thr-1', '<r1@example.test>', '<orig-1@example.test>', 'Re: Contract Review', 'mallory@example.test', 'mallory@example.test', '[\"owner@example.test\"]', '2026-01-02T10:00:00Z', 2000, 'Spoof', 0, 1, NULL),
               ('draft-reply', 'acct-1', 'INBOX', 21, 1, 'thr-1', '<r2@example.test>', '<orig-1@example.test>', 'Re: Contract Review', 'bob@example.test', 'bob@example.test', '[\"owner@example.test\"]', '2026-01-02T10:00:00Z', 2001, 'Draft', 1, 1, NULL),
               ('dsn-reply', 'acct-1', 'INBOX', 22, 1, 'thr-1', '<r3@example.test>', '<orig-1@example.test>', 'Bounce', 'bob@example.test', 'bob@example.test', '[\"owner@example.test\"]', '2026-01-02T10:00:00Z', 2002, 'Bounce', 0, 1, '{\"kind\":\"report\"}'),
               ('early-reply', 'acct-1', 'INBOX', 23, 1, 'thr-1', '<r4@example.test>', '<orig-1@example.test>', 'Re: Contract Review', 'bob@example.test', 'bob@example.test', '[\"owner@example.test\"]', '2025-12-31T00:00:00Z', 500, 'Too early', 0, 1, NULL);",
        )
        .unwrap();

        let before = handle_sent_followups(&mut host, &json!({ "action": "overview" }));
        assert_eq!(before["value"]["data"]["sent"].as_array().unwrap().len(), 2);
        assert_eq!(
            before["value"]["data"]["history"].as_array().unwrap().len(),
            0
        );

        // Confirmed reply from bob@example.test after send clears sent-1 and populates sent_followup_history.
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, text_body, is_draft, body_complete)
             VALUES ('good-reply', 'acct-1', 'INBOX', 24, 1, 'thr-1', '<r5@example.test>', '<orig-1@example.test>', 'Re: Contract Review', 'Bob <bob@example.test>', 'bob@example.test', '[\"owner@example.test\"]', '2026-01-02T12:00:00Z', 3000, 'Approved.', 0, 1)",
            [],
        )
        .unwrap();

        let after_reply = handle_sent_followups(&mut host, &json!({ "action": "overview" }));
        let sent_rows = after_reply["value"]["data"]["sent"].as_array().unwrap();
        assert_eq!(sent_rows.len(), 1);
        assert_eq!(sent_rows[0]["messageId"], "<orig-2@example.test>");

        let hist_rows = after_reply["value"]["data"]["history"].as_array().unwrap();
        assert_eq!(hist_rows.len(), 1);
        assert_eq!(hist_rows[0]["messageId"], "<orig-1@example.test>");
        assert_eq!(hist_rows[0]["subject"], "Contract Review");
        assert_eq!(hist_rows[0]["canOpen"], true);
        let cleared_at = hist_rows[0]["clearedAt"].as_i64().unwrap();

        let receipt = handle_sent_followups(
            &mut host,
            &json!({
                "action": "openReceipt",
                "accountId": "acct-1",
                "messageId": "<orig-1@example.test>",
                "expectedClearedAt": cleared_at,
            }),
        );
        assert_eq!(receipt["value"]["success"], true, "{receipt}");
        assert_eq!(receipt["value"]["data"]["email"]["id"], "good-reply");
        assert_eq!(receipt["value"]["data"]["email"]["textBody"], "Approved.");

        // Manual dismiss on sent-2 also deletes sent_followups and records sent_followup_history.
        let dismissed = handle_sent_followups(
            &mut host,
            &json!({
                "action": "dismiss",
                "accountId": "acct-1",
                "messageId": "<orig-2@example.test>",
                "expectedDueAt": future,
            }),
        );
        assert_eq!(dismissed["value"]["success"], true, "{dismissed}");

        let after_dismiss = handle_sent_followups(&mut host, &json!({ "action": "overview" }));
        assert_eq!(
            after_dismiss["value"]["data"]["sent"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let hist_after = after_dismiss["value"]["data"]["history"]
            .as_array()
            .unwrap();
        assert_eq!(hist_after.len(), 2);
        let dismissed_row = hist_after
            .iter()
            .find(|r| r["messageId"] == "<orig-2@example.test>")
            .unwrap();
        assert_eq!(dismissed_row["subject"], "Budget Draft");
        assert_eq!(dismissed_row["canOpen"], false);
    }

    #[test]
    fn sent_followup_dismiss_is_safe_when_history_table_is_absent() {
        let profile = TempProfile::new("no-hist-table");
        let _conn = seed_followup_db(&profile.0, false);
        let mut host = FollowupHost(profile.0.clone());
        let future = now_ms() + 300_000;

        let saved = handle_sent_followups(
            &mut host,
            &json!({
                "action": "save",
                "accountId": "acct-1",
                "emailId": "sent-1",
                "messageId": "<orig-1@example.test>",
                "dueAt": future,
                "expectedDueAt": null,
            }),
        );
        assert_eq!(saved["value"]["success"], true, "{saved}");

        let dismissed = handle_sent_followups(
            &mut host,
            &json!({
                "action": "dismiss",
                "accountId": "acct-1",
                "messageId": "<orig-1@example.test>",
                "expectedDueAt": future,
            }),
        );
        assert_eq!(dismissed["value"]["success"], true, "{dismissed}");
    }

    #[test]
    fn sent_followup_reconciles_angleless_and_mixed_case_in_reply_to() {
        let profile = TempProfile::new("angleless-irt");
        let conn = seed_followup_db(&profile.0, true);
        let mut host = FollowupHost(profile.0.clone());
        let future = now_ms() + 300_000;

        let saved = handle_sent_followups(
            &mut host,
            &json!({
                "action": "save",
                "accountId": "acct-1",
                "emailId": "sent-1",
                "messageId": "<orig-1@example.test>",
                "dueAt": future,
                "expectedDueAt": null,
            }),
        );
        assert_eq!(saved["value"]["success"], true, "{saved}");

        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, text_body, is_draft, body_complete)
             VALUES ('reply-bare-irt', 'acct-1', 'INBOX', 25, 1, 'thr-1', '<r-bare@example.test>', 'ORIG-1@EXAMPLE.TEST', 'Re: Contract Review', 'Bob <bob@example.test>', 'bob@example.test', '[\"owner@example.test\"]', '2026-01-02T12:00:00Z', 3000, 'Got it.', 0, 1)",
            [],
        )
        .unwrap();

        let overview = handle_sent_followups(&mut host, &json!({ "action": "overview" }));
        assert_eq!(
            overview["value"]["data"]["sent"].as_array().unwrap().len(),
            0
        );
        let hist = overview["value"]["data"]["history"].as_array().unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["messageId"], "<orig-1@example.test>");
        assert_eq!(hist[0]["canOpen"], true);
    }
    #[test]
    fn ball_in_court_uses_full_chronology_and_canonical_closures() {
        let profile = TempProfile::new("ownership");
        let db = seed_followup_db(&profile.0, false);
        db.execute_batch(
            "DELETE FROM messages;
             UPDATE accounts SET email = 'owner@gmail.com';
             ALTER TABLE messages ADD COLUMN forwarded INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE messages ADD COLUMN list_unsubscribe_json TEXT;
             CREATE TABLE snooze (account_id TEXT, thread_id TEXT, until_iso TEXT);
             CREATE TABLE followup_thread_closures (account_id TEXT, thread_key TEXT,
                closed_reason TEXT, closed_last_ts INTEGER, closed_message_id TEXT, updated_at INTEGER,
                PRIMARY KEY (account_id, thread_key));",
        ).unwrap();
        let now = now_ms();
        let add = |id: &str, key: &str, folder: &str, from: &str, to: &str, cc: &str, age: i64| {
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id,
                rfc_message_id, subject, from_addr, to_json, cc_json, date_iso, list_sort_ts, text_body)
                VALUES (?1, 'acct-1', ?2, 1, 1, ?3, ?4, ?1, ?5, ?6, ?7, ?8, ?9, 'Synthetic')",
                params![id, folder, key, format!("<{id}@fixture.invalid>"), from,
                    json!([to]).to_string(), json!([cc]).to_string(),
                    crate::storage::format_iso_utc(now - age * HOUR_MS), now - age * HOUR_MS],
            ).unwrap();
        };
        let me = "owner@gmail.com";
        let sender = "client@fixture.invalid";
        add("request", "direct", "INBOX", sender, me, "", 30);
        add(
            "unrelated",
            "direct",
            "INBOX",
            "other@gmail.com",
            me,
            "",
            29,
        );
        add(
            "team-request",
            "team",
            "INBOX",
            sender,
            me,
            "team@work.invalid",
            30,
        );
        add(
            "team-answer",
            "team",
            "Archive",
            "team@work.invalid",
            sender,
            "",
            29,
        );
        add(
            "extra",
            "team",
            "Archive",
            "other@gmail.com",
            sender,
            "",
            28,
        );
        add(
            "cc-only",
            "cc",
            "INBOX",
            sender,
            "team@work.invalid",
            me,
            30,
        );
        add("forwarded", "forwarded", "INBOX", sender, me, "", 30);
        add("mailing", "mailing", "INBOX", sender, me, "", 30);
        add("automatic", "automatic", "INBOX", sender, me, "", 30);
        add(
            "noreply",
            "noreply",
            "INBOX",
            "no-reply@fixture.invalid",
            me,
            "",
            30,
        );
        add("trash", "trash", "Trash", sender, me, "", 30);
        add("snoozed", "snoozed", "INBOX", sender, me, "", 30);
        add(
            "sent",
            "waiting",
            "Sent",
            me,
            sender,
            "team@work.invalid",
            8 * 24,
        );
        db.execute_batch(
            r#"UPDATE messages SET forwarded = 1 WHERE id = 'forwarded';
             UPDATE messages SET list_unsubscribe_json = '{"urls":["mailto:leave@fixture.invalid"]}' WHERE id = 'mailing';
             UPDATE messages SET recipient_headers_json = '{"followupReply":{"kind":"automatic"}}' WHERE id = 'automatic';"#,
        ).unwrap();
        db.execute(
            "INSERT INTO snooze VALUES ('acct-1', 'snoozed', ?1)",
            [crate::storage::format_iso_utc(now + HOUR_MS)],
        )
        .unwrap();

        let mut host = FollowupHost(profile.0.clone());
        let overview = |host: &mut FollowupHost| {
            handle_sent_followups(host, &json!({"action":"overview"}))["value"]["data"].clone()
        };
        let data = overview(&mut host);
        assert_eq!(data["awaitingReply"].as_array().unwrap().len(), 1, "{data}");
        assert_eq!(data["awaitingReply"][0]["emailId"], "unrelated");
        assert_eq!(data["waitingOnOthers"][0]["emailId"], "sent");
        assert_eq!(data["handledByOthers"].as_array().unwrap().len(), 3);
        assert_eq!(
            list_push_eligible_unowned_threads(&db, &profile.0, now).len(),
            1
        );
        assert!(
            handle_sent_followups(&mut host, &json!({"action":"list"}))["value"]["data"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let mut close = json!({"action":"closeThread", "accountId":"acct-1", "threadKey":"direct",
            "closedMessageId":"request", "closedLastTs":now - 30 * HOUR_MS, "closedReason":"done"});
        assert_eq!(
            handle_sent_followups(&mut host, &close)["value"]["success"],
            false
        );
        close["closedMessageId"] = json!("unrelated");
        close["closedLastTs"] = json!(now - 29 * HOUR_MS);
        assert_eq!(
            handle_sent_followups(&mut host, &close)["value"]["success"],
            true
        );
        add(
            "noise-after-close",
            "direct",
            "INBOX",
            "noreply@fixture.invalid",
            me,
            "",
            28,
        );
        let mut restarted = FollowupHost(profile.0.clone());
        assert_eq!(overview(&mut restarted)["awaitingReply"], json!([]));

        add(
            "real-after-close",
            "direct",
            "INBOX",
            "other@gmail.com",
            me,
            "",
            27,
        );
        add(
            "self-after-new-inbound",
            "direct",
            "Sent",
            me,
            sender,
            "",
            26,
        );
        assert_eq!(overview(&mut restarted)["awaitingReply"], json!([]));
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM followup_thread_closures", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
        db.execute(
            "DELETE FROM messages WHERE id = 'self-after-new-inbound'",
            [],
        )
        .unwrap();
        assert_eq!(
            overview(&mut restarted)["awaitingReply"][0]["emailId"],
            "real-after-close"
        );

        save_followup_settings(&profile.0, &json!({"semanticCheckEnabled":true})).unwrap();
        assert_eq!(
            overview(&mut restarted)["awaitingReply"][0]["pushEligible"],
            false
        );
        assert!(list_push_eligible_unowned_threads(&db, &profile.0, now).is_empty());
        save_followup_settings(&profile.0, &json!({"awaitingReplyHours":48})).unwrap();
        assert_eq!(overview(&mut restarted)["awaitingReply"], json!([]));
    }

    #[test]
    fn try_list_due_manual_followups_propagates_db_errors_and_scan_limit_overflow() {
        let base_conn = || {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, auth_error TEXT);
                 INSERT INTO accounts VALUES ('acc-1', 'me@example.com', NULL);
                 CREATE TABLE folders (account_id TEXT, path TEXT, well_known TEXT);
                 CREATE TABLE personal_followups (account_id TEXT, message_id TEXT, due_at INTEGER, source_json TEXT);
                 INSERT INTO personal_followups VALUES ('acc-1', 'm1', 1, '{}');",
            )
            .unwrap();
            conn
        };

        // Missing snooze column (DB error) must return Err instead of silently skipping account.
        let conn = base_conn();
        conn.execute_batch("CREATE TABLE snooze (thread_id TEXT);")
            .unwrap();
        assert!(try_list_due_manual_followups(&conn, 100).is_err());

        // Exceeding snooze SCAN_LIMIT must return Err.
        let conn = base_conn();
        conn.execute_batch(
            "CREATE TABLE snooze (account_id TEXT, thread_id TEXT, until_iso TEXT);",
        )
        .unwrap();
        for i in 0..=SCAN_LIMIT {
            conn.execute(
                "INSERT INTO snooze VALUES ('acc-1', ?1, '2099-01-01T00:00:00.000Z')",
                [format!("t-{i}")],
            )
            .unwrap();
        }
        assert!(try_list_due_manual_followups(&conn, 100).is_err());

        // Exceeding closure SCAN_LIMIT must return Err.
        let conn = base_conn();
        conn.execute_batch(
            "CREATE TABLE followup_thread_closures (account_id TEXT, thread_key TEXT, closed_last_ts INTEGER, closed_message_id TEXT);",
        )
        .unwrap();
        for i in 0..=SCAN_LIMIT {
            conn.execute(
                "INSERT INTO followup_thread_closures VALUES ('acc-1', ?1, 1, 'm')",
                [format!("c-{i}")],
            )
            .unwrap();
        }
        assert!(try_list_due_manual_followups(&conn, 100).is_err());

        // Exceeding folder limit must return Err.
        let conn = base_conn();
        for i in 0..=1_000 {
            conn.execute(
                "INSERT INTO folders VALUES ('acc-1', ?1, '')",
                [format!("f-{i}")],
            )
            .unwrap();
        }
        assert!(try_list_due_manual_followups(&conn, 100).is_err());
    }

    #[test]
    fn try_list_due_manual_followups_propagates_sqlite_busy_under_delete_exclusive_lock() {
        let profile = TempProfile::new("perf3-delete-exclusive-busy");
        let db_path = profile.0.join("mail.sqlite");
        let conn = seed_followup_db(&profile.0, true);
        conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
        let now = 1_767_300_000_000i64;
        conn.execute(
            "INSERT INTO sent_followups VALUES
             ('acct-1', '<orig-1@example.test>', ?1, '{\"id\":\"sent-1\",\"recipient\":\"bob@example.test\"}')",
            [now],
        )
        .unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        let blocker = Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        // Cold statement cache: pragma_table_list / prepare must propagate SQLITE_BUSY
        // instead of swallowing it as table_exists == false -> Ok(([], None)).
        let err = try_list_due_manual_followups(&conn, now)
            .expect_err("DELETE-mode EXCLUSIVE lock must return Err, not Ok(([], None))");
        assert!(
            matches!(
                err,
                rusqlite::Error::SqliteFailure(e, _)
                    if e.code == rusqlite::ErrorCode::DatabaseBusy
            ),
            "expected SQLITE_BUSY, got {err:?}"
        );

        blocker.execute_batch("ROLLBACK;").unwrap();

        // Once the exclusive lock clears, the due follow-up is returned and pragma_table_list is cached.
        let (due, next) = try_list_due_manual_followups(&conn, now).unwrap();
        assert_eq!(due.len(), 1, "{due:?}");
        assert_eq!(due[0].email_id, "sent-1");
        assert_eq!(next, None);

        // Warm statement cache: cached pragma_table_list step must also propagate SQLITE_BUSY.
        blocker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let warm_err = try_list_due_manual_followups(&conn, now)
            .expect_err("warm-cache DELETE-mode EXCLUSIVE lock must still return Err");
        assert!(
            matches!(
                warm_err,
                rusqlite::Error::SqliteFailure(e, _)
                    if e.code == rusqlite::ErrorCode::DatabaseBusy
            ),
            "expected SQLITE_BUSY on warm cache, got {warm_err:?}"
        );
        blocker.execute_batch("ROLLBACK;").unwrap();
    }

    #[test]
    fn proactive_notification_settings_migrate_legacy_values_and_validate_writes() {
        let profile = TempProfile::new("proactive-notification-settings");
        let path = profile.0.join("followup-settings.json");
        std::fs::write(
            &path,
            br#"{"version":1,"proactiveNotifications":{"dailyCap":10,"quietHoursEnabled":true,
                "quietHoursStart":"08:00","quietHoursEnd":"08:00"}}"#,
        )
        .unwrap();
        let legacy = load_followup_settings(&profile.0).proactive_notifications;
        assert_eq!(legacy.daily_cap, 5);
        assert!(!legacy.quiet_hours_enabled);

        for cap in 0..=5 {
            assert_eq!(
                save_followup_settings(&profile.0, &json!({"proactiveNotifications":{"dailyCap":cap}}))
                    .unwrap().proactive_notifications.daily_cap,
                cap
            );
        }
        let off = json!({"proactiveNotifications":{"dailyCap":0}});
        save_followup_settings(&profile.0, &off).unwrap();
        for invalid in [
            json!({"dailyCap":6}),
            json!({"dailyCap":-1}),
            json!({"dailyCap":1.5}),
            json!({"quietHoursStart":"9:00"}),
            json!({"quietHoursEnabled":true}),
        ] {
            assert!(save_followup_settings(&profile.0, &json!({"proactiveNotifications":invalid})).is_err());
        }
        let saved = load_followup_settings(&profile.0);
        assert_eq!(saved.proactive_notifications.daily_cap, 0);
        assert!(!saved.proactive_notifications.quiet_hours_enabled);
    }

    #[test]
    fn ball_in_court_settings_merge_and_refuse_unsafe_paths() {
        let profile = TempProfile::new("ownership-settings");
        let snapshot = crate::storage::followup_settings_snapshot(&profile.0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                save_followup_settings(&profile.0, &json!({"awaitingReplyHours":48})).unwrap()
            });
            scope.spawn(|| {
                save_followup_settings(
                    &profile.0,
                    &json!({"proactiveNotifications":{"dailyCap":5}}),
                )
                .unwrap()
            });
        });
        let settings = load_followup_settings(&profile.0);
        assert_eq!(settings.awaiting_reply_hours, 48);
        assert_eq!(settings.proactive_notifications.daily_cap, 5);
        assert!(
            crate::storage::with_current_followup_settings(&profile.0, &snapshot, || ()).is_none()
        );
        assert!(save_followup_settings(
            &profile.0,
            &json!({"proactiveNotifications":{"quietHoursStart":"24:00"}})
        )
        .is_err());
        assert_eq!(load_followup_settings(&profile.0), settings);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path = profile.0.join("followup-settings.json");
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
            std::fs::hard_link(&path, profile.0.join("hard-link")).unwrap();
            assert_eq!(load_followup_settings(&profile.0).awaiting_reply_hours, 24);
            assert!(save_followup_settings(&profile.0, &json!({"awaitingReplyHours":72})).is_err());
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(profile.0.join("hard-link"), &path).unwrap();
            assert!(
                save_followup_settings(&profile.0, &json!({"semanticCheckEnabled":true})).is_err()
            );
            assert!(!load_followup_settings(&profile.0).semantic_check_enabled);
        }
    }
    #[test]
    fn sl_perf3_idle_and_no_reply_polls_acquire_zero_write_transactions_and_preserve_outer_tx() {
        let profile = TempProfile::new("perf3-zero-write-tx");
        let db_path = profile.0.join("mail.sqlite");
        let conn = seed_followup_db(&profile.0, true);
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let now = 1_767_300_000_000i64;

        let blocker = Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        // 1. Idle DB (empty sent_followups & personal_followups): 0 write transactions even while
        // another connection holds BEGIN IMMEDIATE and also on a READ_ONLY SQLite connection.
        MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.set(0));
        let (due, next) = try_list_due_manual_followups(&conn, now).unwrap();
        assert!(due.is_empty());
        assert_eq!(next, None);
        assert_eq!(MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.get()), 0);

        let ro_conn =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let (ro_due, ro_next) = try_list_due_manual_followups(&ro_conn, now).unwrap();
        assert!(ro_due.is_empty());
        assert_eq!(ro_next, None);

        blocker.execute_batch("ROLLBACK;").unwrap();

        // 2. Populated sent_followups + personal_followups with no confirmed replies (including
        // non-matching replies: wrong sender, draft, excluded folder): still 0 write transactions.
        conn.execute(
            "INSERT INTO sent_followups VALUES
             ('acct-1', '<orig-1@example.test>', ?1, '{\"id\":\"sent-1\",\"recipient\":\"bob@example.test\"}'),
             ('acct-1', '<orig-2@example.test>', ?1 + 60000, '{\"id\":\"sent-2\",\"recipient\":\"carol@example.test\"}')",
            [now],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'Bin', 'Bin', 'deleteditems');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id,
                 subject, from_addr, from_address, date_iso, list_sort_ts, in_reply_to, is_draft) VALUES
               ('wrong-sender', 'acct-1', 'INBOX', 20, 1, 'thr-1', 'Re: Contract', 'dave@example.test', 'dave@example.test', '2026-01-01T14:00:00Z', 1200, '<orig-1@example.test>', 0),
               ('draft-reply', 'acct-1', 'INBOX', 21, 1, 'thr-1', 'Re: Contract', 'bob@example.test', 'bob@example.test', '2026-01-01T14:00:00Z', 1201, '<orig-1@example.test>', 1),
               ('bin-reply', 'acct-1', 'Bin', 22, 1, 'thr-1', 'Re: Contract', 'bob@example.test', 'bob@example.test', '2026-01-01T14:00:00Z', 1202, '<orig-1@example.test>', 0),
               ('bill-1', 'acct-1', 'INBOX', 23, 1, 'bill-1', 'Bill', 'billing@example.test', 'billing@example.test', '2026-01-01T14:00:00Z', 1203, NULL, 0);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO personal_followups VALUES ('acct-1', 'bill-1', ?1, 'Pay', '{}')",
            [now],
        )
        .unwrap();

        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
        MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.set(0));
        let (due_nr, next_nr) = try_list_due_manual_followups(&conn, now).unwrap();
        assert_eq!(due_nr.len(), 2, "{due_nr:?}");
        assert_eq!(next_nr, Some(now + 60_000));
        assert_eq!(MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.get()), 0);
        let (ro_due_nr, ro_next_nr) = try_list_due_manual_followups(&ro_conn, now).unwrap();
        assert_eq!(ro_due_nr.len(), 2);
        assert_eq!(ro_next_nr, Some(now + 60_000));
        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(ro_conn);

        // 3. Add a confirmed reply: autocommit path acquires exactly 1 Immediate write tx.
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id,
                 subject, from_addr, from_address, date_iso, list_sort_ts, in_reply_to, is_draft, body_complete)
             VALUES ('real-reply', 'acct-1', 'INBOX', 24, 1, 'thr-1', 'Re: Contract', 'bob@example.test', 'bob@example.test', '2026-01-01T14:00:00Z', 1204, '<orig-1@example.test>', 0, 1)",
            [],
        )
        .unwrap();

        // 3a. Outer caller-owned transaction (conn.is_autocommit() == false) preserves rollback semantics
        // without opening a nested Immediate tx.
        MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.set(0));
        {
            let outer_tx =
                Transaction::new_unchecked(&conn, TransactionBehavior::Immediate).unwrap();
            let (outer_due, outer_next) = try_list_due_manual_followups(&outer_tx, now).unwrap();
            assert_eq!(outer_due.len(), 1);
            assert_eq!(outer_due[0].email_id, "bill-1");
            assert_eq!(outer_next, Some(now + 60_000));
            assert_eq!(MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.get()), 0);
            outer_tx.rollback().unwrap();
        }
        // Rollback preserved the sent_followup row.
        let remaining_after_rollback: i64 = conn
            .query_row("SELECT COUNT(*) FROM sent_followups", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_after_rollback, 2);

        // 3b. Autocommit call with confirmed reply acquires exactly 1 Immediate write tx and commits.
        MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.set(0));
        let (after_due, after_next) = try_list_due_manual_followups(&conn, now).unwrap();
        assert_eq!(MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.get()), 1);
        assert_eq!(after_due.len(), 1);
        assert_eq!(after_due[0].email_id, "bill-1");
        assert_eq!(after_next, Some(now + 60_000));
        let remaining_after_commit: i64 = conn
            .query_row("SELECT COUNT(*) FROM sent_followups", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_after_commit, 1);
        drop(blocker);
    }

    #[test]
    fn sl_perf3_reconcile_100_followups_10000_messages_benchmark() {
        let profile = TempProfile::new("perf3-100x10000");
        let db_path = profile.0.join("mail.sqlite");
        let conn = seed_followup_db(&profile.0, true);
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let now = 1_767_300_000_000i64;

        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        {
            let mut ins_msg = conn
                .prepare(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, text_body, is_draft, body_complete)
                     VALUES (?1, 'acct-1', ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?8, '[\"bob@example.test\"]', '2026-01-01T10:00:00Z', ?9, 'Body text', 0, 1)",
                )
                .unwrap();
            let mut ins_fu = conn
                .prepare(
                    "INSERT INTO sent_followups (account_id, rfc_id, due_at, source_json) VALUES ('acct-1', ?1, ?2, ?3)",
                )
                .unwrap();
            for i in 0..100i64 {
                let msg_id = format!("fu-sent-{i}");
                let rfc_id = format!("<fu-{i}@example.test>");
                let thr_id = format!("fu-thr-{i}");
                let subj = format!("Follow-up {i}");
                ins_msg
                    .execute(params![
                        msg_id,
                        "Sent",
                        1000 + i,
                        thr_id,
                        rfc_id,
                        Option::<String>::None,
                        subj,
                        "owner@example.test",
                        1000 + i
                    ])
                    .unwrap();
                let due_at = if i < 20 {
                    now - 60_000
                } else {
                    now + 60_000 * (i + 1)
                };
                let src_json = format!(
                    r#"{{"id":"{msg_id}","recipient":"bob@example.test","sentAt":1767261600000}}"#
                );
                ins_fu.execute(params![rfc_id, due_at, src_json]).unwrap();
            }
            for i in 0..9_900i64 {
                let msg_id = format!("bulk-{i}");
                let rfc_id = format!("<bulk-{i}@example.test>");
                let thr_id = format!("bulk-thr-{}", i / 5);
                let irt = if i % 4 == 0 {
                    Some(format!("<other-{i}@example.test>"))
                } else {
                    None
                };
                ins_msg
                    .execute(params![
                        msg_id,
                        "INBOX",
                        2000 + i,
                        thr_id,
                        rfc_id,
                        irt,
                        "Noise",
                        "other@example.test",
                        2000 + i
                    ])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT;").unwrap();

        // Warm statement cache + prove 0 write transactions even under concurrent WAL writer.
        let blocker = Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
        MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.set(0));
        let t0 = std::time::Instant::now();
        let (due, next) = try_list_due_manual_followups(&conn, now).unwrap();
        let elapsed_no_reply = t0.elapsed();
        assert_eq!(MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.get()), 0);
        assert_eq!(due.len(), 20);
        assert_eq!(next, Some(now + 60_000 * 21));
        eprintln!(
            "AFTER_NO_REPLY_100x10000_MS={:.2}",
            elapsed_no_reply.as_secs_f64() * 1000.0
        );
        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(blocker);

        // Insert 1 confirmed reply and verify batched reconciliation + 1 Immediate write tx.
        conn.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to, subject, from_addr, from_address, to_json, date_iso, list_sort_ts, text_body, is_draft, body_complete)
             VALUES ('reply-0', 'acct-1', 'INBOX', 99999, 1, 'fu-thr-0', '<rep-0@example.test>', '<fu-0@example.test>', 'Re: Follow-up 0', 'bob@example.test', 'bob@example.test', '[\"owner@example.test\"]', '2026-01-01T12:00:00Z', 99999, 'Replied!', 0, 1)",
            [],
        )
        .unwrap();
        MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.set(0));
        let t1 = std::time::Instant::now();
        let (due2, next2) = try_list_due_manual_followups(&conn, now).unwrap();
        let elapsed_with_reply = t1.elapsed();
        assert_eq!(MANUAL_FOLLOWUP_IMMEDIATE_TX_COUNT.with(|c| c.get()), 1);
        assert_eq!(due2.len(), 19);
        assert_eq!(next2, Some(now + 60_000 * 21));
        assert!(conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sent_followup_history WHERE rfc_id = '<fu-0@example.test>')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap());
        eprintln!(
            "AFTER_WITH_REPLY_100x10000_MS={:.2}",
            elapsed_with_reply.as_secs_f64() * 1000.0
        );
    }

}

const HOUR_MS: i64 = 60 * 60 * 1000;
const SCAN_LIMIT: usize = 2_000;
const SEMANTIC_THREAD_LIMIT: usize = 24;
const VERDICT_MAX_AGE: i64 = 24 * HOUR_MS;
const THREAD_MATCH: &str = "(thread_id = ?2 OR (thread_id = '' AND id = ?2))";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushEligibleUnownedThread {
    pub account_id: String,
    pub mailbox: String,
    pub thread_key: String,
    pub email_id: String,
    pub folder_id: String,
    pub message_id: Option<String>,
    pub subject: String,
    pub participant: String,
    pub received_at: i64,
    pub overdue_ms: i64,
    pub bucket: &'static str,
    pub ownership_reason: &'static str,
    pub verification_mode: &'static str,
    pub semantic_verdict: Option<String>,
    pub push_eligible: bool,
    pub can_open: bool,
    pub closed_last_ts: i64,
    pub closed_message_id: String,
}

type OwnershipRow = PushEligibleUnownedThread;

fn connected(account: &AccountRow) -> bool {
    account.id != LOCAL_ACCOUNT_ID
        && account.auth_error.as_deref().is_none_or(str::is_empty)
        && !crate::address(&account.email).is_empty()
}

fn thread_key(row: &MessageRow) -> &str {
    if row.thread_id.is_empty() {
        &row.id
    } else {
        &row.thread_id
    }
}

fn effective_ts(row: &MessageRow) -> i64 {
    if row.list_sort_ts > 0 {
        row.list_sort_ts
    } else {
        parse_timestamp_ms(&json!(row.date_iso)).unwrap_or_default()
    }
}

fn bounded_key(value: Option<&Value>, cap: usize) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|key| !key.trim().is_empty() && key.len() <= cap && !has_control_chars(key))
}

fn folder_role(path: &str, folders: &HashMap<String, String>) -> FolderRole {
    let name = folders
        .get(path)
        .filter(|role| !role.is_empty())
        .map_or(path, String::as_str);
    match name.to_ascii_lowercase().as_str() {
        "inbox" => FolderRole::Inbox,
        "sent" | "sentitems" | "sent items" | "[gmail]/sent mail" => FolderRole::Sent,
        "draft" | "drafts" | "[gmail]/drafts" | "deleteditems" | "deleted items" | "trash"
        | "[gmail]/trash" | "junk" | "junkemail" | "junk e-mail" | "spam" | "[gmail]/spam" => {
            FolderRole::Excluded
        }
        _ => FolderRole::Other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FolderRole {
    Inbox,
    Sent,
    Excluded,
    Other,
}

struct FollowupAccount {
    row: AccountRow,
    own: HashSet<String>,
    domain: String,
    folders: HashMap<String, String>,
}

fn scan_limit_error(message: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG),
        Some(message.to_owned()),
    )
}

impl FollowupAccount {
    fn try_load(
        conn: &Connection,
        row: AccountRow,
        identity_settings: &Value,
    ) -> rusqlite::Result<Option<Self>> {
        if !connected(&row) {
            return Ok(None);
        }
        let domain = row
            .email
            .rsplit_once('@')
            .map(|(_, d)| identity::domain(d))
            .unwrap_or_default();
        let own = identity::identities(&row.to_view_value(), identity_settings)
            .iter()
            .filter_map(|item| item["email"].as_str().map(str::to_owned))
            .collect();
        let mut stmt = conn.prepare_cached(
            "SELECT path, COALESCE(well_known, '') FROM folders WHERE account_id = ?1 LIMIT 1001",
        )?;
        let folders = stmt
            .query_map([&row.id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<HashMap<String, String>>>()?;
        if folders.len() > 1_000 {
            return Err(scan_limit_error("followup folder limit exceeded"));
        }
        Ok(Some(Self {
            row,
            own,
            domain,
            folders,
        }))
    }

    fn load(conn: &Connection, row: AccountRow, identity_settings: &Value) -> Option<Self> {
        Self::try_load(conn, row, identity_settings).ok().flatten()
    }

    fn role(&self, row: &MessageRow) -> FolderRole {
        folder_role(&row.folder_path, &self.folders)
    }

    fn colleague(&self, sender: &str) -> bool {
        !matches!(
            self.domain.as_str(),
            "" | "gmail.com"
                | "googlemail.com"
                | "outlook.com"
                | "hotmail.com"
                | "live.com"
                | "msn.com"
                | "icloud.com"
                | "me.com"
                | "mac.com"
                | "yahoo.com"
                | "ymail.com"
                | "aol.com"
                | "proton.me"
                | "protonmail.com"
                | "pm.me"
                | "gmx.com"
                | "mail.com"
                | "fastmail.com"
                | "qq.com"
                | "163.com"
                | "126.com"
                | "hey.com"
                | "yandex.com"
                | "zoho.com"
        ) && sender
            .rsplit_once('@')
            .is_some_and(|(_, domain)| domain.eq_ignore_ascii_case(&self.domain))
    }
}

fn row_headers(raw: Option<&str>) -> Value {
    raw.filter(|raw| raw.len() <= 65_536)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or(Value::Null)
}

fn noise(dsn: Option<&str>, list_unsubscribe: Option<&str>, sender: &str, headers: &Value) -> bool {
    let local = sender.split('@').next().unwrap_or("");
    let system_sender = local.split('+').next().unwrap_or("");
    dsn.is_some_and(|raw| !raw.trim().is_empty())
        || matches!(
            system_sender,
            "noreply"
                | "no-reply"
                | "no_reply"
                | "do-not-reply"
                | "donotreply"
                | "mailer-daemon"
                | "postmaster"
        )
        || headers["followupReply"]["kind"] == "automatic"
        || headers["autoSubmitted"].as_str().is_some_and(|value| {
            !value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("no")
        })
        || list_unsubscribe
            .filter(|raw| raw.len() <= 65_536)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .is_some_and(|meta| meta["urls"].as_array().is_some_and(|urls| !urls.is_empty()))
}

struct ChronologyEntry<'a> {
    row: &'a MessageRow,
    sender: String,
    role: FolderRole,
    own: bool,
    to: Vec<String>,
    cc: Vec<String>,
    headers: Value,
}

fn followup_addresses(raw: &str) -> Vec<String> {
    if raw.len() > 65_536 {
        return Vec::new();
    }
    crate::addresses(&serde_json::from_str(raw).unwrap_or(Value::Null))
}

fn chronology<'a>(account: &FollowupAccount, rows: &'a [MessageRow]) -> Vec<ChronologyEntry<'a>> {
    let mut entries: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let role = account.role(row);
            if row.is_draft != 0
                || row.draft_pending != 0
                || role == FolderRole::Excluded
                || effective_ts(row) <= 0
            {
                return None;
            }
            let sender = crate::headers::bare_address(&row.from_address);
            let sender = if sender.is_empty() {
                crate::address(&row.from_addr)
            } else {
                sender
            };
            let headers = row_headers(row.recipient_headers_json.as_deref());
            if sender.is_empty()
                || noise(
                    row.dsn_redraft_json.as_deref(),
                    row.list_unsubscribe_json.as_deref(),
                    &sender,
                    &headers,
                )
            {
                return None;
            }
            let own = account.own.contains(&sender);
            if role == FolderRole::Sent && !own {
                return None;
            }
            Some(ChronologyEntry {
                row,
                sender,
                role,
                own,
                headers,
                to: followup_addresses(&row.to_json),
                cc: followup_addresses(&row.cc_json),
            })
        })
        .collect();
    let rank = |entry: &ChronologyEntry<'_>| match (entry.own, entry.role) {
        (true, FolderRole::Sent) | (false, FolderRole::Inbox) => 2,
        _ => 1,
    };
    entries.sort_unstable_by(|a, b| {
        (effective_ts(a.row), rank(a), &a.row.id).cmp(&(effective_ts(b.row), rank(b), &b.row.id))
    });
    let mut seen = HashSet::new();
    entries.reverse();
    entries.retain(|entry| {
        let id = entry
            .row
            .gmail_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or(entry
                .row
                .rfc_message_id
                .as_deref()
                .filter(|id| !id.is_empty()));
        id.is_none_or(|id| {
            seen.insert((id.to_owned(), entry.sender.clone(), effective_ts(entry.row)))
        })
    });
    entries.reverse();
    entries
}

fn thread_rows(
    conn: &Connection,
    account_id: &str,
    key: &str,
    cap: usize,
    include_text: bool,
) -> Option<Vec<MessageRow>> {
    let sql = format!(
        "{} WHERE account_id = ?1 AND {THREAD_MATCH} LIMIT ?3",
        followup_message_select_sql(conn, include_text)
    );
    let mut stmt = conn.prepare_cached(&sql).ok()?;
    let rows = stmt
        .query_map(params![account_id, key, cap as i64 + 1], map_message_row)
        .ok()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .ok()?;
    (rows.len() <= cap).then_some(rows)
}

fn try_active_snoozes(
    conn: &Connection,
    account_id: &str,
    now: i64,
) -> rusqlite::Result<HashSet<String>> {
    if !try_table_exists(conn, "snooze")? {
        return Ok(HashSet::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT thread_id, until_iso FROM snooze WHERE account_id = ?1 AND until_iso > ?2 LIMIT 2001",
    )?;
    let rows = stmt
        .query_map(
            params![account_id, crate::storage::format_iso_utc(now)],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.len() > SCAN_LIMIT {
        return Err(scan_limit_error("followup snooze scan limit exceeded"));
    }
    Ok(rows
        .into_iter()
        .filter_map(|(key, until)| (parse_timestamp_ms(&json!(until))? > now).then_some(key))
        .collect())
}

fn active_snoozes(conn: &Connection, account_id: &str, now: i64) -> Option<HashSet<String>> {
    try_active_snoozes(conn, account_id, now).ok()
}

fn try_read_closures(
    conn: &Connection,
    account_id: &str,
) -> rusqlite::Result<HashMap<String, (i64, String)>> {
    if !try_table_exists(conn, "followup_thread_closures")? {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT thread_key, closed_last_ts, closed_message_id FROM followup_thread_closures
        WHERE account_id = ?1 LIMIT 2001",
    )?;
    let rows = stmt
        .query_map([account_id], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    if rows.len() > SCAN_LIMIT {
        return Err(scan_limit_error("followup closure scan limit exceeded"));
    }
    Ok(rows)
}

fn read_closures(conn: &Connection, account_id: &str) -> Option<HashMap<String, (i64, String)>> {
    try_read_closures(conn, account_id).ok()
}

fn manual_followups(
    conn: &Connection,
    account_id: &str,
    table: &str,
    key: &str,
) -> Option<HashSet<String>> {
    if !table_exists(conn, table) {
        return Some(HashSet::new());
    }
    let sql = match (table, key) {
        ("sent_followups", "rfc_id") => {
            "SELECT rfc_id FROM sent_followups WHERE account_id = ?1 LIMIT 201"
        }
        ("personal_followups", "message_id") => {
            "SELECT message_id FROM personal_followups WHERE account_id = ?1 LIMIT 201"
        }
        _ => return None,
    };
    let mut stmt = conn.prepare_cached(sql).ok()?;
    let ids = stmt
        .query_map([account_id], |row| row.get(0))
        .ok()?
        .collect::<rusqlite::Result<HashSet<_>>>()
        .ok()?;
    (ids.len() <= MAX_REMINDERS).then_some(ids)
}

fn request_owner<'a, 'b>(
    account: &FollowupAccount,
    entries: &'b [ChronologyEntry<'a>],
) -> Option<(&'b ChronologyEntry<'a>, bool, bool)> {
    let mut active: Option<(&ChronologyEntry<'_>, bool, bool)> = None;
    let mut participants = HashSet::new();
    let mut reply_ids = HashSet::new();
    for entry in entries {
        if entry.own {
            active = None;
            participants.clear();
            reply_ids.clear();
            continue;
        }
        let direct = entry.to.iter().any(|email| account.own.contains(email));
        let copied = entry.cc.iter().any(|email| account.own.contains(email));
        if let Some((request, direct_request, handled)) = active {
            let linked = entry.row.in_reply_to.as_deref().is_some_and(|id| {
                reply_ids.contains(id.trim_matches(['<', '>']).to_ascii_lowercase().as_str())
            }) || entry.headers["references"].as_array().is_some_and(|refs| {
                refs.iter().any(|id| {
                    id.as_str().is_some_and(|id| {
                        reply_ids
                            .contains(id.trim_matches(['<', '>']).to_ascii_lowercase().as_str())
                    })
                })
            });
            if entry.sender != request.sender
                && (linked
                    || participants.contains(entry.sender.as_str())
                    || account.colleague(&entry.sender))
                && effective_ts(entry.row) > effective_ts(request.row)
            {
                active = Some((request, direct_request, true));
                if let Some(id) = entry.row.rfc_message_id.as_deref() {
                    reply_ids.insert(id.trim_matches(['<', '>']).to_ascii_lowercase());
                }
                continue;
            }
            if !direct && !copied {
                if !handled {
                    active = None;
                }
                continue;
            }
        }
        if entry.role == FolderRole::Inbox && (direct || copied) {
            active = Some((entry, direct, false));
            participants.clear();
            participants.extend(entry.to.iter().chain(&entry.cc).map(String::as_str));
            reply_ids.clear();
            if let Some(id) = entry.row.rfc_message_id.as_deref() {
                reply_ids.insert(id.trim_matches(['<', '>']).to_ascii_lowercase());
            }
        } else {
            active = None;
        }
    }
    active
}

fn classify_thread(
    account: &FollowupAccount,
    entries: &[ChronologyEntry<'_>],
    settings: &FollowupSettings,
    now: i64,
) -> Option<OwnershipRow> {
    let latest = entries.last()?;
    let watermark = effective_ts(latest.row);
    if watermark > now {
        return None;
    }
    let (message, bucket, reason, threshold) = if latest.own {
        if latest.role != FolderRole::Sent
            || !latest
                .to
                .iter()
                .chain(&latest.cc)
                .any(|email| !account.own.contains(email))
        {
            return None;
        }
        (
            latest,
            "waiting_on_others",
            "sent_unanswered",
            i64::from(settings.waiting_on_others_days) * 24 * HOUR_MS,
        )
    } else {
        let (request, direct, handled) = request_owner(account, entries)?;
        if handled {
            (request, "handled_by_others", "participant_replied", 0)
        } else if !direct || request.row.forwarded != 0 {
            let bucket = if settings.hide_handled_and_cc {
                "handled_by_others"
            } else {
                "awaiting_reply"
            };
            (
                request,
                bucket,
                if direct { "forwarded" } else { "cc_only" },
                0,
            )
        } else {
            (
                request,
                "awaiting_reply",
                "direct_to",
                i64::from(settings.awaiting_reply_hours) * HOUR_MS,
            )
        }
    };
    let received_at = effective_ts(message.row);
    let overdue_ms = now.saturating_sub(received_at).saturating_sub(threshold);
    if overdue_ms < 0 {
        return None;
    }
    let row = message.row;
    let is_direct = reason == "direct_to";
    Some(OwnershipRow {
        account_id: account.row.id.clone(),
        mailbox: mailbox_label(Some(&account.row)),
        thread_key: thread_key(row).to_owned(),
        email_id: row.id.clone(),
        folder_id: row.folder_path.clone(),
        message_id: row.rfc_message_id.clone(),
        subject: if row.subject.is_empty() {
            "(No subject)".to_owned()
        } else {
            row.subject.chars().take(500).collect()
        },
        participant: if latest.own {
            message
                .to
                .iter()
                .chain(&message.cc)
                .find(|email| !account.own.contains(*email))
                .cloned()
                .unwrap_or_default()
        } else {
            message.sender.clone()
        },
        received_at,
        overdue_ms,
        bucket,
        ownership_reason: reason,
        verification_mode: if is_direct && settings.semantic_check_enabled {
            "ai_unavailable"
        } else {
            "rule_only"
        },
        semantic_verdict: None,
        push_eligible: is_direct && !settings.semantic_check_enabled,
        can_open: row.body_complete == 1 && row.body_warning.as_deref().is_none_or(str::is_empty),
        closed_last_ts: watermark,
        closed_message_id: latest.row.id.clone(),
    })
}

fn account_ownership(
    conn: &Connection,
    account: &FollowupAccount,
    settings: &FollowupSettings,
    now: i64,
    clear_reopened: bool,
) -> Option<Vec<OwnershipRow>> {
    let snoozes = active_snoozes(conn, &account.row.id, now)?;
    let closures = read_closures(conn, &account.row.id)?;
    let manual_sent = manual_followups(conn, &account.row.id, "sent_followups", "rfc_id")?;
    let manual_personal =
        manual_followups(conn, &account.row.id, "personal_followups", "message_id")?;
    let sort = if col_or_null(conn, "list_sort_ts", "").is_empty() {
        "date_iso"
    } else {
        "list_sort_ts"
    };
    let sql = format!(
        "{} WHERE account_id = ?1 ORDER BY {sort} DESC, id DESC LIMIT 2001",
        followup_message_select_sql(conn, false)
    );
    let mut stmt = conn.prepare_cached(&sql).ok()?;
    let mut rows = stmt
        .query_map([&account.row.id], map_message_row)
        .ok()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .ok()?;
    let cutoff = (rows.len() > SCAN_LIMIT).then(|| rows.pop()).flatten();
    let mut groups = BTreeMap::<String, Vec<MessageRow>>::new();
    for row in rows {
        if bounded_key(Some(&json!(thread_key(&row))), 512).is_some() {
            groups
                .entry(thread_key(&row).to_owned())
                .or_default()
                .push(row);
        }
    }
    let mut candidates = Vec::new();
    let mut reopened = Vec::new();
    let partial_sql = format!(
        "SELECT 1 FROM messages WHERE account_id = ?1 AND {THREAD_MATCH}
        AND ({sort}, id) <= (?3, ?4) LIMIT 1"
    );
    let mut partial = conn.prepare_cached(&partial_sql).ok()?;
    for (key, rows) in groups {
        let entries = chronology(account, &rows);
        if let Some((closed_ts, closed_id)) = closures.get(&key) {
            if !entries.iter().any(|entry| {
                !entry.own
                    && effective_ts(entry.row) > *closed_ts
                    && entry.row.id != *closed_id
                    && effective_ts(entry.row) <= now
            }) {
                continue;
            }
            reopened.push((key.clone(), *closed_ts, closed_id));
        }
        if snoozes.contains(&key)
            || rows.iter().any(|row| {
                manual_personal.contains(&row.id)
                    || normalize_message_id(
                        row.rfc_message_id.as_deref().map(|id| json!(id)).as_ref(),
                    )
                    .is_some_and(|id| manual_sent.contains(&id))
            })
        {
            continue;
        }
        let Some(candidate) = classify_thread(account, &entries, settings, now) else {
            continue;
        };
        if let Some(cutoff) = &cutoff {
            let sort_value = if sort == "date_iso" {
                rusqlite::types::Value::Text(cutoff.date_iso.clone())
            } else {
                rusqlite::types::Value::Integer(cutoff.list_sort_ts)
            };
            if partial
                .exists(params![account.row.id, key, sort_value, cutoff.id])
                .ok()?
            {
                continue;
            }
        }
        candidates.push(candidate);
    }
    if clear_reopened {
        for (key, ts, id) in reopened {
            let _ = conn.execute(
                "DELETE FROM followup_thread_closures WHERE account_id = ?1 AND thread_key = ?2
                AND closed_last_ts = ?3 AND closed_message_id = ?4",
                params![account.row.id, key, ts, id],
            );
        }
    }
    Some(candidates)
}

fn ownership_rows(
    conn: &Connection,
    profile: &Path,
    settings: &FollowupSettings,
    now: i64,
    clear_reopened: bool,
) -> Vec<OwnershipRow> {
    if !settings.proactive_enabled {
        return Vec::new();
    }
    let identity_settings = load_settings(profile);
    let mut rows: Vec<_> = list_accounts(conn)
        .into_iter()
        .filter_map(|row| FollowupAccount::load(conn, row, &identity_settings))
        .filter_map(|account| account_ownership(conn, &account, settings, now, clear_reopened))
        .flatten()
        .collect();
    rows.sort_unstable_by(|a, b| {
        (a.received_at, &a.account_id, &a.thread_key).cmp(&(
            b.received_at,
            &b.account_id,
            &b.thread_key,
        ))
    });
    rows
}

fn close_followup_thread(
    conn: &mut Connection,
    profile: &Path,
    payload: &Value,
    now: i64,
) -> Value {
    let invalid = || {
        fail(
            "sent_followup",
            "This conversation changed. Reopen Follow-ups and try again.",
        )
    };
    let (Some(account_id), Some(key), Some(id), Some(ts), Some(reason)) = (
        bounded_key(payload.get("accountId"), 256),
        bounded_key(payload.get("threadKey"), 512),
        bounded_key(payload.get("closedMessageId"), 512),
        payload["closedLastTs"].as_i64(),
        payload["closedReason"]
            .as_str()
            .filter(|reason| matches!(*reason, "done" | "handled_by_other")),
    ) else {
        return invalid();
    };
    let result = (|| {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .ok()?;
        if !table_exists(&tx, "followup_thread_closures") {
            return None;
        }
        let account =
            FollowupAccount::load(&tx, get_account(&tx, account_id)?, &load_settings(profile))?;
        let messages = thread_rows(&tx, account_id, key, SCAN_LIMIT, false)?;
        let entries = chronology(&account, &messages);
        let latest = entries.last()?;
        if latest.row.id != id || effective_ts(latest.row) != ts || ts > now {
            return None;
        }
        tx.execute(
            "INSERT INTO followup_thread_closures VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(account_id, thread_key) DO UPDATE SET closed_reason = excluded.closed_reason,
            closed_last_ts = excluded.closed_last_ts, closed_message_id = excluded.closed_message_id,
            updated_at = excluded.updated_at WHERE excluded.closed_last_ts >= closed_last_ts",
            params![account_id, key, reason, ts, id, now],
        ).ok()?;
        tx.execute(
            "DELETE FROM followup_thread_closures WHERE rowid IN (
            SELECT rowid FROM followup_thread_closures ORDER BY updated_at DESC, rowid DESC LIMIT -1 OFFSET 2000)",
            [],
        ).ok()?;
        tx.commit().ok()
    })();
    if result.is_some() {
        ok(json!({"closed": true}))
    } else {
        invalid()
    }
}

fn inspect_followup_thread(
    conn: &Connection,
    profile: &Path,
    action: &str,
    payload: &Value,
) -> Value {
    let invalid = || fail("sent_followup", "The cached conversation is unavailable.");
    let (Some(account_id), Some(id)) = (
        bounded_key(payload.get("accountId"), 256),
        bounded_key(payload.get("emailId"), 512),
    ) else {
        return invalid();
    };
    let Some(account) = get_account(conn, account_id).filter(connected) else {
        return invalid();
    };
    let Some(row) = get_followup_message(conn, account_id, id)
        .filter(|row| row.is_draft == 0 && row.draft_pending == 0)
    else {
        return invalid();
    };
    if action == "openThread" {
        let Some(row) =
            get_message(conn, id).filter(|row| row.account_id == account_id && row.is_draft == 0)
        else {
            return invalid();
        };
        if row.body_complete != 1
            || row
                .body_warning
                .as_deref()
                .is_some_and(|warning| !warning.is_empty())
        {
            return invalid();
        }
        return ok(
            json!({ "accountId": account_id, "emailId": id, "email": followup_open_email(&row) }),
        );
    }
    let Some(account) = FollowupAccount::load(conn, account, &load_settings(profile)) else {
        return invalid();
    };
    if chronology(&account, std::slice::from_ref(&row)).is_empty() {
        return invalid();
    }
    let is_sent = account.role(&row) == FolderRole::Sent;
    if !is_sent {
        return handle_personal_followup(conn, &account.row, "inspectPersonal", payload, now_ms());
    }
    let message_id =
        normalize_message_id(row.rfc_message_id.as_deref().map(|id| json!(id)).as_ref());
    let due_at = message_id.as_deref().and_then(|message_id| {
        conn.query_row(
            "SELECT due_at FROM sent_followups WHERE account_id = ?1 AND rfc_id = ?2",
            params![account_id, message_id],
            |row| row.get::<_, i64>(0),
        )
        .ok()
    });
    ok(
        json!({ "accountId": account_id, "emailId": id, "subject": row.subject,
        "messageId": message_id, "dueAt": due_at }),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub struct FollowupSemanticThread {
    pub account_id: String,
    pub thread_key: String,
    pub latest_message_id: String,
    pub messages: Vec<Value>,
    binding: String,
}

fn semantic_thread(
    conn: &Connection,
    profile: &Path,
    row: &OwnershipRow,
) -> Option<FollowupSemanticThread> {
    let account = FollowupAccount::load(
        conn,
        get_account(conn, &row.account_id)?,
        &load_settings(profile),
    )?;
    let rows = thread_rows(
        conn,
        &row.account_id,
        &row.thread_key,
        SEMANTIC_THREAD_LIMIT,
        true,
    )?;
    let entries = chronology(&account, &rows);
    let latest = entries.last()?;
    if latest.row.id != row.closed_message_id
        || effective_ts(latest.row) != row.closed_last_ts
        || latest.own
        || entries.iter().any(|entry| {
            entry.row.body_complete != 1
                || entry
                    .row
                    .body_warning
                    .as_deref()
                    .is_some_and(|warning| !warning.is_empty())
        })
    {
        return None;
    }

    let messages: Vec<_> = entries.iter().map(|entry| {
        let row = entry.row;
        let text = row.text_body.clone().or_else(|| row.html_body.as_deref().map(strip_html_plain))?;
        let text = if text.trim().is_empty() { &row.snippet } else { &text };
        Some(json!({ "from": entry.sender, "toMe": entry.to.iter().any(|email| account.own.contains(email)),
            "ccMe": entry.cc.iter().any(|email| account.own.contains(email)), "fromMe": entry.own,
            "subject": row.subject.chars().take(240).collect::<String>(),
            "text": text.chars().take(600).collect::<String>() }))
    }).collect::<Option<_>>()?;

    let account_columns = [
        "username",
        "auth_kind",
        "profile",
        "imap_host",
        "imap_port",
        "imap_tls",
        "smtp_host",
        "smtp_port",
        "smtp_tls",
        "gmail_generation",
        "credential_revision",
    ];
    let existing_account_cols = crate::storage::table_columns(conn, "accounts");
    let column_proof = account_columns
        .iter()
        .map(|col| {
            if existing_account_cols.contains(*col) {
                format!("COALESCE(CAST({col} AS TEXT), '')")
            } else {
                "''".to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let account_proof = conn
        .query_row(
            &format!("SELECT {column_proof} FROM accounts WHERE id = ?1"),
            [&row.account_id],
            |r| {
                (0..account_columns.len())
                    .map(|i| r.get::<_, String>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            },
        )
        .ok()?;
    let mut own: Vec<_> = account.own.iter().collect();
    own.sort_unstable();
    let chronology_proof: Vec<_> = entries
        .iter()
        .map(|entry| {
            let message = entry.row;
            json!([
                message.id,
                effective_ts(message),
                message.folder_path,
                message.uid,
                message.uid_validity,
                message.rfc_message_id,
                message.in_reply_to,
                message.forwarded,
                entry.to,
                entry.cc
            ])
        })
        .collect();
    let binding = sha256_hex(
        json!([
            account.row.created_at,
            account.row.email,
            account.row.mail_transport,
            account_proof,
            own,
            chronology_proof,
            messages
        ])
        .to_string()
        .as_bytes(),
    );
    Some(FollowupSemanticThread {
        account_id: row.account_id.clone(),
        thread_key: row.thread_key.clone(),
        latest_message_id: latest.row.id.clone(),
        messages,
        binding,
    })
}

fn semantic_cache_binding(thread: &FollowupSemanticThread, target: &str) -> String {
    sha256_hex(
        json!(["followup-v1", target, thread.binding])
            .to_string()
            .as_bytes(),
    )
}

fn cached_followup_verdict(
    conn: &Connection,
    thread: &FollowupSemanticThread,
    target: &str,
    now: i64,
) -> Option<String> {
    conn.query_row(
        "SELECT verdict FROM followup_semantic_cache WHERE account_id = ?1 AND thread_key = ?2
        AND latest_message_id = ?3 AND target_fp = ?4 AND evaluated_at BETWEEN ?5 AND ?6",
        params![
            thread.account_id,
            thread.thread_key,
            thread.latest_message_id,
            semantic_cache_binding(thread, target),
            now.saturating_sub(VERDICT_MAX_AGE),
            now
        ],
        |row| row.get(0),
    )
    .ok()
}

pub fn collect_followup_semantic_threads(
    conn: &Connection,
    profile: &Path,
    settings: &FollowupSettings,
    now: i64,
    target: &str,
) -> Vec<FollowupSemanticThread> {
    if !settings.semantic_check_enabled || !table_exists(conn, "followup_semantic_cache") {
        return Vec::new();
    }
    ownership_rows(conn, profile, settings, now, false)
        .iter()
        .filter(|row| row.ownership_reason == "direct_to")
        .take(8)
        .filter_map(|row| semantic_thread(conn, profile, row))
        .filter(|thread| cached_followup_verdict(conn, thread, target, now).is_none())
        .collect()
}

pub fn cache_followup_verdicts(
    conn: &mut Connection,
    profile: &Path,
    settings: &FollowupSettings,
    now: i64,
    target: &str,
    checked: &[(FollowupSemanticThread, String)],
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current = collect_followup_semantic_threads(&tx, profile, settings, now, target);
    for (thread, verdict) in checked.iter().take(8) {
        if !matches!(
            verdict.as_str(),
            "needs_you" | "handled_by_other" | "closed_polite" | "uncertain"
        ) || !current.contains(thread)
        {
            continue;
        }
        tx.execute(
            "INSERT INTO followup_semantic_cache VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(account_id, thread_key) DO UPDATE SET latest_message_id = excluded.latest_message_id,
            target_fp = excluded.target_fp, verdict = excluded.verdict, evaluated_at = excluded.evaluated_at",
            params![thread.account_id, thread.thread_key, thread.latest_message_id,
                semantic_cache_binding(thread, target), verdict, now],
        )?;
    }
    if table_exists(&tx, "followup_semantic_cache") {
        tx.execute("DELETE FROM followup_semantic_cache WHERE rowid IN (
            SELECT rowid FROM followup_semantic_cache ORDER BY evaluated_at DESC, rowid DESC LIMIT -1 OFFSET 400)", [])?;
    }
    tx.commit()
}

fn apply_followup_verdicts(
    conn: &Connection,
    profile: &Path,
    rows: &mut Vec<OwnershipRow>,
    now: i64,
    target: &str,
) -> bool {
    let fresh_keys = (|| {
        if !table_exists(conn, "followup_semantic_cache") {
            return None;
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT account_id, thread_key FROM followup_semantic_cache
            WHERE evaluated_at BETWEEN ?1 AND ?2 LIMIT 401",
            )
            .ok()?;
        let keys = stmt
            .query_map(params![now.saturating_sub(VERDICT_MAX_AGE), now], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .ok()?
            .collect::<rusqlite::Result<HashSet<(_, _)>>>()
            .ok()?;
        (keys.len() <= 400).then_some(keys)
    })();
    let Some(fresh_keys) = fresh_keys else {
        return false;
    };
    let mut checked = false;
    for row in rows.iter_mut().filter(|row| {
        row.ownership_reason == "direct_to"
            && fresh_keys.contains(&(row.account_id.clone(), row.thread_key.clone()))
    }) {
        let Some(verdict) = semantic_thread(conn, profile, row)
            .and_then(|thread| cached_followup_verdict(conn, &thread, target, now))
        else {
            continue;
        };
        match verdict.as_str() {
            "handled_by_other" => {
                row.bucket = "handled_by_others";
                row.ownership_reason = "ai_handled";
            }
            "closed_polite" => row.bucket = "closed_polite",
            "needs_you" => row.push_eligible = true,
            "uncertain" => {}
            _ => continue,
        }
        checked = true;
        row.verification_mode = "ai_checked";
        row.semantic_verdict = Some(verdict);
    }
    rows.retain(|row| row.bucket != "closed_polite");
    checked
}

pub fn update_followup_ownership(
    conn: &Connection,
    profile: &Path,
    settings: &FollowupSettings,
    now: i64,
    target: Option<&str>,
    data: &mut Value,
) {
    let read = conn.unchecked_transaction().ok();
    let scan_conn = read.as_deref().unwrap_or(conn);
    let mut rows = ownership_rows(scan_conn, profile, settings, now, target.is_none());
    let enabled = settings.proactive_enabled && settings.semantic_check_enabled;
    let has_checked = target
        .filter(|_| enabled)
        .is_some_and(|target| apply_followup_verdicts(scan_conn, profile, &mut rows, now, target));
    if let Some(read) = read {
        let _ = read.commit();
    }
    let (mode, note) = if !enabled {
        ("rule_only", "Based on local mail rules.")
    } else if has_checked {
        (
            "ai_checked",
            "AI results apply to the conversations marked AI checked.",
        )
    } else {
        (
            "ai_unavailable",
            "No current AI verdict is available. Unverified conversations stay in Follow-ups.",
        )
    };
    data["settings"] = json!(settings);
    data["semanticStatus"] = json!({ "enabled": enabled, "mode": mode, "note": note });
    for (key, bucket) in [
        ("awaitingReply", "awaiting_reply"),
        ("waitingOnOthers", "waiting_on_others"),
        ("handledByOthers", "handled_by_others"),
    ] {
        data[key] = json!(rows
            .iter()
            .filter(|row| row.bucket == bucket)
            .collect::<Vec<_>>());
    }
}

pub fn list_push_eligible_unowned_threads(
    conn: &Connection,
    profile_dir: &Path,
    now_ms: i64,
) -> Vec<PushEligibleUnownedThread> {
    list_push_eligible_unowned_threads_for_target(conn, profile_dir, now_ms, None)
}

/// Callers with a host must verify the current saved AI target before supplying its fingerprint.
pub fn list_push_eligible_unowned_threads_for_target(
    conn: &Connection,
    profile_dir: &Path,
    now_ms: i64,
    verified_target_fp: Option<&str>,
) -> Vec<PushEligibleUnownedThread> {
    let verified_target_fp = verified_target_fp.map(str::trim).filter(|fp| !fp.is_empty());
    let snapshot = crate::storage::followup_settings_snapshot(profile_dir);
    crate::storage::with_current_followup_settings(profile_dir, &snapshot, || {
        let settings = &snapshot.0;
        if !settings.proactive_enabled
            || !settings.proactive_notifications.unowned_threads_enabled
            || (settings.semantic_check_enabled && verified_target_fp.is_none())
        {
            return Vec::new();
        }
        let read = conn.unchecked_transaction().ok();
        let scan_conn = read.as_deref().unwrap_or(conn);
        let mut rows = ownership_rows(scan_conn, profile_dir, settings, now_ms, false);
        if let Some(target) = verified_target_fp.filter(|_| settings.semantic_check_enabled) {
            apply_followup_verdicts(scan_conn, profile_dir, &mut rows, now_ms, target);
        }
        rows.into_iter()
            .filter(|row| row.bucket == "awaiting_reply" && row.push_eligible)
            .collect()
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod w7_rust3_colleague_tests {
    use super::*;

    fn account_row(id: &str, email: &str) -> AccountRow {
        AccountRow {
            id: id.to_owned(),
            email: email.to_owned(),
            display_name: "Test User".to_owned(),
            send_as_json: String::new(),
            auth_error: None,
            mail_transport: "imap".to_owned(),
            label: None,
            created_at: 1,
        }
    }

    #[test]
    fn colleague_matches_corporate_domain_and_excludes_free_mail_domains() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, well_known TEXT);",
        )
        .unwrap();

        let corp = FollowupAccount::try_load(
            &conn,
            account_row("acct-corp", "Alice@Acme.Example"),
            &Value::Null,
        )
        .unwrap()
        .expect("connected corporate account should load");
        assert!(
            corp.colleague("bob@acme.example"),
            "same corporate domain should be recognized as colleague"
        );
        assert!(
            corp.colleague("Carol@ACME.EXAMPLE"),
            "corporate domain match should be case-insensitive"
        );
        assert!(!corp.colleague("bob@other.example"));
        assert!(!corp.colleague("bob@gmail.com"));
        assert!(!corp.colleague("not-an-email"));

        let free = FollowupAccount::try_load(
            &conn,
            account_row("acct-free", "alice@gmail.com"),
            &Value::Null,
        )
        .unwrap()
        .expect("connected free-mail account should load");
        assert!(
            !free.colleague("bob@gmail.com"),
            "free-mail domain must never match as colleague"
        );
        assert!(!free.colleague("bob@acme.example"));

        let invalid = FollowupAccount::try_load(
            &conn,
            account_row("acct-bad", "no-at-sign"),
            &Value::Null,
        )
        .unwrap();
        assert!(invalid.is_none());
    }

    #[test]
    fn wal_write_transactions_acquire_immediate_lock_upfront() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-fwd-immediate-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");

        let setup = Connection::open(&db_path).unwrap();
        setup
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE accounts (
                     id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL,
                     profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL,
                     imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL,
                     smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/',
                     auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT,
                     label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap'
                 );
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
                 VALUES ('acct-1', 'me@example.test', 'me@example.test', 'custom', 'imap.example.test', 993, 1, 'smtp.example.test', 587, 1, 1000);
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                     uid INTEGER DEFAULT 1, uid_validity INTEGER DEFAULT 1, thread_id TEXT DEFAULT '',
                     rfc_message_id TEXT DEFAULT '', in_reply_to TEXT DEFAULT '',
                     subject TEXT DEFAULT '', from_addr TEXT DEFAULT '',
                     to_json TEXT DEFAULT '[]', cc_json TEXT DEFAULT '[]', bcc_json TEXT DEFAULT '[]',
                     date_iso TEXT DEFAULT '', is_draft INTEGER DEFAULT 0,
                     has_attachments INTEGER DEFAULT 0, html_body TEXT DEFAULT '',
                     text_body TEXT DEFAULT '', attachments_json TEXT DEFAULT '[]',
                     body_complete INTEGER DEFAULT 1
                 );
                 INSERT INTO messages (id, account_id, folder_path, subject, from_addr, has_attachments, attachments_json)
                 VALUES ('msg-1', 'acct-1', 'INBOX', 'Hello', 'alice@example.test', 0, '[]');
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT, mime TEXT, data BLOB);",
            )
            .unwrap();
        drop(setup);

        let blocker = Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let mut conn = Connection::open(&db_path).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        // With DEFERRED, zero-attachment prepare_forward would only read and commit cleanly;
        // IMMEDIATE must fail immediately with mail_db while blocker holds the write lock.
        let prep = handle_prepare_forward_inner(
            &dir,
            &mut conn,
            &json!({ "accountId": "acct-1", "emailId": "msg-1", "attachmentIds": [] }),
        );
        assert_eq!(prep["value"]["success"], false, "{prep}");
        assert_eq!(prep["value"]["error"]["code"], "mail_db", "{prep}");

        // With DEFERRED, empty sent_followups reconcile would only read and commit cleanly;
        // IMMEDIATE must fail immediately with mail_db while blocker holds the write lock.
        let followups = handle_sent_followups_inner(&dir, &mut conn, &json!({ "action": "list" }));
        assert_eq!(followups["value"]["success"], false, "{followups}");
        assert_eq!(followups["value"]["error"]["code"], "mail_db", "{followups}");

        // Idle autocommit try_list_due_manual_followups takes the read-only fast path (0 write locks)
        // and succeeds cleanly even while another writer holds BEGIN IMMEDIATE in WAL mode.
        let (idle_due, idle_next) = try_list_due_manual_followups(&conn, 1000).unwrap();
        assert!(idle_due.is_empty());
        assert_eq!(idle_next, None);

        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(blocker);

        // After lock release, all paths succeed normally.
        let prep_ok = handle_prepare_forward_inner(
            &dir,
            &mut conn,
            &json!({ "accountId": "acct-1", "emailId": "msg-1", "attachmentIds": [] }),
        );
        assert_eq!(prep_ok["value"]["success"], true, "{prep_ok}");

        let followups_ok =
            handle_sent_followups_inner(&dir, &mut conn, &json!({ "action": "list" }));
        assert_eq!(followups_ok["value"]["success"], true, "{followups_ok}");

        assert!(try_list_due_manual_followups(&conn, 1000).is_ok());

        // When a confirmed reply exists in sent_followups, autocommit try_list_due_manual_followups
        // must acquire IMMEDIATE upfront (failing fast on SQLITE_BUSY rather than upgrading DEFERRED).
        conn.execute_batch(
            "CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, well_known TEXT, PRIMARY KEY (account_id, path));
             INSERT INTO folders VALUES ('acct-1', 'INBOX', 'inbox'), ('acct-1', 'Sent', 'sentitems');
             CREATE TABLE sent_followups (account_id TEXT NOT NULL, rfc_id TEXT NOT NULL, due_at INTEGER NOT NULL, source_json TEXT NOT NULL, PRIMARY KEY (account_id, rfc_id));
             INSERT INTO messages (id, account_id, folder_path, rfc_message_id, subject, from_addr, date_iso, body_complete)
             VALUES ('sent-wal', 'acct-1', 'Sent', '<wal-orig@example.test>', 'Ping', 'me@example.test', '2026-01-01T10:00:00Z', 1),
                    ('reply-wal', 'acct-1', 'INBOX', '<wal-rep@example.test>', 'Re: Ping', 'bob@example.test', '2026-01-01T12:00:00Z', 1);
             UPDATE messages SET in_reply_to = '<wal-orig@example.test>' WHERE id = 'reply-wal';
             INSERT INTO sent_followups VALUES ('acct-1', '<wal-orig@example.test>', 1000, '{\"id\":\"sent-wal\",\"recipient\":\"bob@example.test\"}');",
        )
        .unwrap();
        let blocker2 = Connection::open(&db_path).unwrap();
        blocker2.execute_batch("BEGIN IMMEDIATE;").unwrap();
        assert!(
            try_list_due_manual_followups(&conn, 1000).is_err(),
            "replied sent_followups reconcile must acquire IMMEDIATE upfront on SQLITE_BUSY"
        );
        blocker2.execute_batch("ROLLBACK;").unwrap();
        drop(blocker2);
        let (reconciled_due, reconciled_next) = try_list_due_manual_followups(&conn, 1000).unwrap();
        assert!(reconciled_due.is_empty());
        assert_eq!(reconciled_next, None);

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
