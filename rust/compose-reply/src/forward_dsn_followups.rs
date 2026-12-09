#![forbid(unsafe_code)]

use crate::forward;
use crate::identity;
use crate::storage::{
    append_morrowj1_record, fail, folder_by_well_known, get_account, get_message,
    insert_message_row, json_string_array, list_accounts, load_settings, map_message_row,
    message_select_sql, now_iso, now_ms, ok, open_local_ro, open_mail_rw, profile_dir, random_hex,
    rfc_message_id, sha256_hex, strip_html_plain, AccountRow, MessageRow, ATTACHMENT_CAP,
    LOCAL_ACCOUNT_ID,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_rules::confirmed_writes::MutationState;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const MAX_REMINDERS: usize = 200;
const RECEIPT_AGE_MS: i64 = 14 * 86_400_000;

fn load_local_metadata(
    local_conn: &Connection,
    sources: &Value,
) -> Result<HashMap<String, Value>, Value> {
    let Some(items) = sources.as_array() else {
        return Err(fail("invalid", "Choose at least two messages."));
    };
    let mut map = HashMap::with_capacity(items.len());
    let mut stmt = local_conn
        .prepare("SELECT id, folder_id, info, raw_sha, raw_size FROM messages WHERE id = ?1")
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
    if let Err(err) = open_mail_rw(profile) {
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
    let proof = payload.get("proof").and_then(Value::as_str).unwrap_or("");
    let mut mail_conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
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

    let tx = match mail_conn.transaction() {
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
        Ok(p) => p,
        Err(err) => return err,
    };
    let mut mail_conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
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
        let Some(row) = get_message(&mail_conn, email_id) else {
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
    let tx = match mail_conn.transaction() {
        Ok(t) => t,
        Err(_) => return fail("mail_db", "Could not start forward attachment transaction."),
    };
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
            tx.query_row("SELECT data FROM blobs WHERE id = ?1", [blob_id], |r| {
                r.get(0)
            })
            .optional()
            .ok()
            .flatten()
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
            tx.query_row("SELECT data FROM blobs WHERE id = ?1", [file_id], |r| {
                r.get(0)
            })
            .optional()
            .ok()
            .flatten()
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
        if !storage_url.starts_with("local:") {
            let new_id = random_hex(9);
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
        }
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
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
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

    let Some(account) = get_account(&conn, account_id) else {
        return manual("This report is no longer available in the original Inbox. Reopen it after syncing the mailbox.");
    };
    let Some(report) = get_message(&conn, email_id) else {
        return manual("This report is no longer available in the original Inbox. Reopen it after syncing the mailbox.");
    };
    let inbox_path =
        folder_by_well_known(&conn, &account.id, "inbox").unwrap_or_else(|| "INBOX".to_owned());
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

    let Some(sent_path) = folder_by_well_known(&conn, &account.id, "sentitems")
        .or_else(|| folder_by_well_known(&conn, &account.id, "sent"))
    else {
        return manual("A unique original could not be verified in this mailbox’s Sent folder. Sync Sent or review the report manually.");
    };
    let originals = find_sent_by_rfc(&conn, &account.id, &sent_path, orig_rfc_id);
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
    let Some(drafts_path) = folder_by_well_known(&conn, &account.id, "drafts") else {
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

    if let Some(existing) = get_message(&conn, &draft_id) {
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
    if insert_message_row(&conn, &rec).is_err() {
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
    host.emit_event(
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": drafts_path }),
    );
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
    let Ok(mut stmt) = conn.prepare(&sql) else {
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

pub(crate) fn normalize_message_id(raw: Option<&Value>) -> Option<String> {
    let s = raw.and_then(Value::as_str)?.trim();
    if s.is_empty() || s.len() > 512 || s.contains(['\r', '\n', '\0']) {
        return None;
    }
    let bare = s.trim_matches(['<', '>']);
    if !bare.contains('@') {
        return None;
    }
    Some(format!("<{bare}>"))
}

pub fn handle_sent_followups(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let now = now_ms();
    match action {
        "list" => ok(Value::Array(query_sent_followups(&conn, now))),
        "overview" => {
            let accounts: Vec<Value> = list_accounts(&conn)
                .into_iter()
                .filter(|a| a.auth_error.as_deref().is_none_or(str::is_empty))
                .map(|a| json!({ "id": a.id, "label": mailbox_label(Some(&a)) }))
                .collect();
            let sent = query_sent_followups(&conn, now);
            let personal = query_personal_followups(&conn, now);
            let history = query_followup_history(&conn, now - RECEIPT_AGE_MS);
            ok(json!({
                "accounts": accounts,
                "sent": sent,
                "personal": personal,
                "history": history,
            }))
        }
        _ => handle_account_followup_action(&conn, action, payload, now),
    }
}

fn handle_account_followup_action(
    conn: &Connection,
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
            if saved.is_some() {
                let _ = conn.execute(
                    "DELETE FROM sent_followups WHERE account_id = ?1 AND rfc_id = ?2",
                    params![account.id, rfc_id],
                );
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
                let Some(recipient) = single_recipient(&row) else {
                    return fail(
                        "sent_followup",
                        "Choose a confirmed Sent message to one recipient.",
                    );
                };
                serde_json::to_string(&json!({
                    "id": row.id,
                    "rfcId": rfc_id,
                    "recipient": recipient,
                    "sentAt": row.date_iso,
                    "folderPath": row.folder_path,
                }))
                .unwrap_or_else(|_| "{}".to_owned())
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

fn query_sent_followups(conn: &Connection, now: i64) -> Vec<Value> {
    let Ok(mut stmt) = conn.prepare(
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
    rows.flatten()
        .map(|(account_id, rfc_id, due_at, source_raw)| {
            let acct = get_account(conn, &account_id);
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
    let Ok(mut stmt) = conn.prepare(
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
    rows.flatten()
        .map(|(account_id, message_id, due_at, label, _)| {
            let acct = get_account(conn, &account_id);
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
    let Ok(mut stmt) = conn.prepare(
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
    rows.flatten()
        .map(|(account_id, rfc_id, cleared_at, subject, reply_raw)| {
            let acct = get_account(conn, &account_id);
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
