#![forbid(unsafe_code)]

use crate::forward;
use crate::identity;
use crate::storage::{
    append_morrowj1_record, fail, folder_by_well_known, get_account, get_message,
    insert_message_row, json_string_array, list_accounts, load_settings, map_message_row,
    message_select_sql, now_iso, now_ms, ok, open_local_ro, open_mail_rw, parse_timestamp_ms,
    profile_dir, random_hex, rfc_message_id, sha256_hex, strip_html_plain, table_exists,
    AccountRow, MessageRow, ATTACHMENT_CAP, LOCAL_ACCOUNT_ID,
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
    let tx = match mail_conn.transaction() {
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
        "list" => {
            reconcile_replied_sent_followups(&conn, now);
            ok(Value::Array(query_sent_followups(&conn, now)))
        }
        "overview" => {
            reconcile_replied_sent_followups(&conn, now);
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
                    record_followup_history(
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

fn followup_source_subject(conn: &Connection, src: &Value, reply: Option<&MessageRow>) -> String {
    src.get("id")
        .and_then(Value::as_str)
        .and_then(|id| get_message(conn, id))
        .map(|m| m.subject)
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
) {
    if !table_exists(conn, "sent_followup_history") {
        return;
    }
    let subject_text = if subject.trim().is_empty() {
        "(No subject)"
    } else {
        subject
    };
    let reply_raw = serde_json::to_string(reply_json).unwrap_or_else(|_| "{}".to_owned());
    let _ = conn.execute(
        "INSERT OR REPLACE INTO sent_followup_history (account_id, rfc_id, cleared_at, subject, reply_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![account_id, rfc_id, cleared_at, subject_text, reply_raw],
    );
}

fn non_reply_folders(conn: &Connection, account_id: &str) -> HashSet<String> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT path FROM folders
         WHERE account_id = ?1
           AND LOWER(COALESCE(well_known, '')) IN ('sentitems', 'sent', 'drafts', 'deleteditems', 'trash', 'junkemail', 'junk', 'spam')",
    ) else {
        return HashSet::new();
    };
    let Ok(rows) = stmt.query_map([account_id], |r| r.get::<_, String>(0)) else {
        return HashSet::new();
    };
    rows.flatten().collect()
}

fn find_confirmed_reply_for_followup(
    conn: &Connection,
    account_id: &str,
    rfc_id: &str,
    source_raw: &str,
) -> Option<(String, MessageRow, String)> {
    let account = get_account(conn, account_id)?;
    let own_email = crate::address(&account.email);
    let src: Value = serde_json::from_str(source_raw).unwrap_or_default();
    let orig_id = src.get("id").and_then(Value::as_str).unwrap_or("");
    let orig_msg = if orig_id.is_empty() {
        None
    } else {
        get_message(conn, orig_id)
    };
    let recipient = src
        .get("recipient")
        .and_then(Value::as_str)
        .map(crate::address)
        .unwrap_or_default();
    if recipient.is_empty() || recipient == own_email {
        return None;
    }
    let sent_ms = src.get("sentAt").and_then(parse_timestamp_ms).or_else(|| {
        orig_msg
            .as_ref()
            .and_then(|m| parse_timestamp_ms(&json!(m.date_iso)))
    })?;
    let sent_floor = (sent_ms / 1000) * 1000;
    let excluded = non_reply_folders(conn, account_id);

    let norm_rfc =
        normalize_message_id(Some(&json!(rfc_id))).unwrap_or_else(|| rfc_id.trim().to_owned());
    let bare_rfc = norm_rfc
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(norm_rfc.as_str());
    let sql = format!(
        "{} WHERE account_id = ?1 AND is_draft = 0 AND LOWER(TRIM(COALESCE(in_reply_to, ''))) IN (LOWER(TRIM(?2)), LOWER(TRIM(?3)))
         ORDER BY body_complete DESC, date_iso ASC, id ASC",
        message_select_sql(conn)
    );
    let mut stmt = conn.prepare(&sql).ok()?;
    let rows = stmt
        .query_map(params![account_id, &norm_rfc, bare_rfc], map_message_row)
        .ok()?;
    for row in rows.flatten() {
        if row.id == orig_id || excluded.contains(&row.folder_path) {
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
            normalize_message_id(row.in_reply_to.as_deref().map(|s| json!(s)).as_ref())
        else {
            continue;
        };
        if !reply_norm_irt.eq_ignore_ascii_case(&norm_rfc) {
            continue;
        }
        let reply_from = crate::address(if !row.from_address.is_empty() {
            &row.from_address
        } else {
            &row.from_addr
        });
        if reply_from.is_empty() || reply_from != recipient {
            continue;
        }
        let Some(reply_ms) = parse_timestamp_ms(&json!(row.date_iso)) else {
            continue;
        };
        if reply_ms < sent_floor {
            continue;
        }
        let subject = followup_source_subject(conn, &src, Some(&row));
        return Some((subject, row, reply_from));
    }
    None
}

fn reconcile_replied_sent_followups(conn: &Connection, now: i64) {
    let Ok(mut stmt) = conn.prepare("SELECT account_id, rfc_id, source_json FROM sent_followups")
    else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    }) else {
        return;
    };
    let entries: Vec<(String, String, String)> = rows.flatten().collect();
    drop(stmt);
    for (account_id, rfc_id, source_raw) in entries {
        if let Some((subject, reply_row, reply_from)) =
            find_confirmed_reply_for_followup(conn, &account_id, &rfc_id, &source_raw)
        {
            let deleted = conn
                .execute(
                    "DELETE FROM sent_followups WHERE account_id = ?1 AND rfc_id = ?2",
                    params![account_id, rfc_id],
                )
                .unwrap_or(0);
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
                );
            }
        }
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
}
