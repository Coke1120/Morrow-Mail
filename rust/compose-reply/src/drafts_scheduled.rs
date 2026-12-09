#![forbid(unsafe_code)]

use crate::identity;
use crate::reply;
use crate::storage::{
    append_morrowj1_record, draft_revision, fail, folder_by_well_known, format_iso_utc,
    get_account, get_message, insert_message_row, json_string_array, load_settings, message_detail,
    now_iso, now_ms, ok, open_mail_ro_if_present, open_mail_rw, outgoing_has_file_attachments,
    parse_timestamp_ms, profile_dir, random_hex, rfc_message_id, sha256_hex, strip_html_plain,
    table_has_column, AccountRow, ATTACHMENT_CAP,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_rules::confirmed_writes::MutationState;
use morrow_mail_rules::queue::{Enqueue, Queue};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};

const MAX_WORDING_BYTES: usize = 500_000;
const MAX_OUTBOX_DELAY_MS: i64 = 31_000;

fn address_strings(input: Option<&Value>) -> Vec<String> {
    let Some(val) = input else {
        return Vec::new();
    };
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(str::trim)
                    .or_else(|| v.get("address").and_then(Value::as_str).map(str::trim))
            })
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return vec![trimmed.to_owned()];
        }
    }
    Vec::new()
}

fn draft_recipient_list(input: Option<&Value>) -> Result<Vec<String>, Value> {
    let Some(val) = input else {
        return Ok(Vec::new());
    };
    let items: Vec<&Value> = if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else if !val.is_null() {
        vec![val]
    } else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(s) = item.as_str() {
            if s.contains(['\r', '\n', '\0']) {
                return Err(fail(
                    "invalid",
                    "Recipients cannot contain control characters.",
                ));
            }
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_addr = obj
            .get("address")
            .or_else(|| obj.get("email"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let raw_name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        if raw_addr.contains(['\r', '\n', '\0']) || raw_name.contains(['\r', '\n', '\0']) {
            return Err(fail(
                "invalid",
                "Recipients cannot contain control characters.",
            ));
        }
        let addr = raw_addr.trim();
        if addr.is_empty() {
            continue;
        }
        let name = raw_name.trim();
        let quoted;
        let label = if name.contains(['"', '<', '>', ',', ';']) {
            quoted = format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
            &quoted
        } else {
            name
        };
        out.push(crate::sender_preview(addr, label));
    }
    Ok(out)
}

fn has_any_recipient(to: &Value, cc: &Value, bcc: &Value) -> bool {
    !address_strings(Some(to)).is_empty()
        || !address_strings(Some(cc)).is_empty()
        || !address_strings(Some(bcc)).is_empty()
}

fn stored_address_value(input: Option<&Value>) -> Value {
    match input {
        Some(Value::Array(arr)) => json!(arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()),
        Some(Value::String(s)) => json!(s.trim()),
        _ => json!(""),
    }
}

fn resolve_attachments(
    conn: &Connection,
    attachments: Option<&Value>,
    hydrate_missing: bool,
) -> Result<(Vec<Value>, u64), Value> {
    let Some(items) = attachments.and_then(Value::as_array) else {
        return Ok((Vec::new(), 0));
    };
    if items.len() > 25 {
        return Err(fail("invalid", "Attach at most 25 files per message."));
    }
    let mut resolved = Vec::with_capacity(items.len());
    let mut total: u64 = 0;
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(fail("invalid", "Each attachment must be an object."));
        };
        let storage_url = obj.get("storageUrl").and_then(Value::as_str).unwrap_or("");
        let mut entry = Value::Object(obj.clone());
        let size = if let Some(blob_id) = storage_url.strip_prefix("local:") {
            let blob_len: Option<i64> = conn
                .query_row(
                    "SELECT length(data) FROM blobs WHERE id = ?1",
                    [blob_id],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten();
            match blob_len {
                Some(len) if len > 0 => {
                    let len_u = u64::try_from(len).unwrap_or(0);
                    entry["size"] = json!(len_u);
                    len_u
                }
                Some(_) => {
                    return Err(fail(
                        "invalid",
                        "An attachment file is empty. Reattach the file before continuing.",
                    ));
                }
                None => {
                    return Err(fail(
                        "attachment_missing",
                        "An attachment file could not be found in local storage. Reopen the draft to retry.",
                    ));
                }
            }
        } else if hydrate_missing {
            let data_bytes: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT data FROM blobs WHERE id = ?1",
                    [obj.get("id").and_then(Value::as_str).unwrap_or("")],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten();
            let Some(bytes) = data_bytes.filter(|b| !b.is_empty()) else {
                return Err(fail(
                    "draft_prepare",
                    "A draft attachment is unavailable locally. Reload the draft to retry.",
                ));
            };
            let new_id = random_hex(9);
            let filename = obj
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("attachment");
            let mime = obj
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream");
            conn.execute(
                "INSERT INTO blobs (id, filename, mime, data) VALUES (?1, ?2, ?3, ?4)",
                params![new_id, filename, mime, bytes],
            )
            .map_err(|_| fail("mail_db", "Could not stage attachment blob."))?;
            let len_u = bytes.len() as u64;
            entry["id"] = json!(new_id);
            entry["storageUrl"] = json!(format!("local:{new_id}"));
            entry["size"] = json!(len_u);
            len_u
        } else {
            let stated = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
            if stated == 0 {
                return Err(fail(
                    "invalid",
                    "An attachment has invalid metadata. Reattach it before saving.",
                ));
            }
            stated
        };
        total = total.saturating_add(size);
        if total > ATTACHMENT_CAP {
            return Err(fail(
                "attachment_limit",
                "Attachments exceed the 25 MiB outgoing limit.",
            ));
        }
        resolved.push(entry);
    }
    Ok((resolved, total))
}

fn validate_outgoing_identity(
    account: &AccountRow,
    settings: &Value,
    payload: &Value,
) -> Result<(String, String), Value> {
    let requested_from = payload
        .get("fromAddress")
        .and_then(Value::as_str)
        .unwrap_or("");
    let requested_name = payload.get("fromDisplayName").filter(|v| !v.is_null());
    if let Some(name_val) = requested_name {
        let Some(name_str) = name_val.as_str() else {
            return Err(fail(
                "invalid_from",
                "Use text on one line for your sender name.",
            ));
        };
        if let Err(msg) = identity::display_name(name_str) {
            return Err(fail("invalid_from", msg));
        }
    }
    let resolved = identity::outgoing_identity(
        &account.to_identity_input(),
        settings,
        requested_from,
        requested_name,
    )
    .map_err(|msg| fail("invalid_from", msg))?;
    Ok((
        resolved["fromAddress"].as_str().unwrap_or("").to_owned(),
        resolved["fromDisplayName"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
    ))
}

pub fn handle_get_compose_context(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail("not-found", "Choose a connected mailbox.");
    };
    let Some(account) = get_account(&conn, account_id) else {
        return fail("not-found", "Choose a connected mailbox.");
    };
    let settings = load_settings(profile);
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("new");
    let explicit_from = payload
        .get("fromAddress")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !explicit_from.is_empty() {
        if let Err(err) = identity::outgoing_identity(
            &account.to_identity_input(),
            &settings,
            explicit_from,
            None,
        ) {
            return fail("invalid_from", err);
        }
    }
    let message = match payload.get("sourceMessageId").and_then(Value::as_str) {
        Some(source_id) if !source_id.is_empty() => {
            let Some(row) = get_message(&conn, source_id) else {
                return fail(
                    "invalid",
                    "The source message does not belong to this mailbox.",
                );
            };
            if row.account_id != account.id {
                return fail(
                    "invalid",
                    "The source message does not belong to this mailbox.",
                );
            }
            if matches!(kind, "reply" | "all") {
                let rh: Value = row
                    .recipient_headers_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| json!({}));
                if !rh.get("replyTo").is_some_and(Value::is_array) {
                    return fail(
                        "read",
                        "Reply headers could not be downloaded. Reopen the message to retry before replying.",
                    );
                }
            }
            Some(message_detail(&row))
        }
        _ => None,
    };
    let msg_val = message.clone().unwrap_or(Value::Null);
    let mut resolved = identity::resolve(
        &account.to_view_value(),
        &msg_val,
        &settings,
        kind,
        explicit_from,
    );
    if let Some(msg) = message {
        resolved["replyTo"] = msg["replyTo"].clone();
        if matches!(kind, "reply" | "all" | "forward") {
            let seed = reply::seed(&msg, kind, &resolved["selfAddresses"]);
            resolved["seed"] = seed;
        }
    }
    resolved["settings"] = settings;
    ok(resolved)
}

pub fn handle_prepare_draft(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(email_id) = payload.get("emailId").and_then(Value::as_str) else {
        return fail("draft_prepare", "That draft is no longer available.");
    };
    let Some(row) = get_message(&conn, email_id) else {
        return fail("draft_prepare", "That draft is no longer available.");
    };
    if row.is_draft == 0
        || row.body_complete != 1
        || row.body_warning.as_deref().is_some_and(|w| !w.is_empty())
    {
        return fail(
            "draft_prepare",
            "The complete draft body could not be downloaded. Reopen it to retry. The saved draft was retained. Retry from Drafts; nothing was sent.",
        );
    }
    let revision = draft_revision(&row);
    if payload.get("draftRevision").and_then(Value::as_str) != Some(revision.as_str()) {
        return fail(
            "draft_prepare",
            "This draft changed. Reopen the current revision before editing.",
        );
    }
    let raw_attachments = Value::Array(json_string_array(&row.attachments_json));
    let attachments = match resolve_attachments(&conn, Some(&raw_attachments), true) {
        Ok((list, _)) => list,
        Err(err) => return err,
    };
    let mut detail = message_detail(&row);
    detail["attachments"] = Value::Array(attachments);
    ok(json!({ "email": detail }))
}

pub fn handle_upsert_draft(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let mut conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail("not-found", "Choose an account before saving a draft.");
    };
    let Some(account) = get_account(&conn, account_id) else {
        return fail("not-found", "Choose an account before saving a draft.");
    };
    let settings = load_settings(profile);
    let (from_address, from_display_name) =
        match validate_outgoing_identity(&account, &settings, payload) {
            Ok(pair) => pair,
            Err(err) => return err,
        };
    let Some(drafts_path) = folder_by_well_known(&conn, &account.id, "drafts") else {
        return fail("not-found", "This account has no Drafts folder.");
    };
    let email_id = payload
        .get("emailId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("m-draft-{}", random_hex(9)), str::to_owned);
    let existing = get_message(&conn, &email_id);
    if let Some(ref row) = existing {
        if row.account_id != account.id || row.is_draft == 0 {
            return fail("invalid", "That draft does not belong to this mailbox.");
        }
        if let Some(req_rev) = payload
            .get("draftRevision")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if req_rev != draft_revision(row) {
                return fail(
                    "draft_conflict",
                    "This draft changed in another window. Your text is still here; keep a copy before reopening the saved draft.",
                );
            }
        }
    }

    let (attachments, _) = match resolve_attachments(&conn, payload.get("attachments"), false) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let subject = payload
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if subject.contains(['\r', '\n', '\0']) {
        return fail("invalid", "Subject cannot contain control characters.");
    }
    let html = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let text = strip_html_plain(&html);
    let snippet: String = text.chars().take(180).collect();
    let to_list = match draft_recipient_list(payload.get("to")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let cc_list = match draft_recipient_list(payload.get("cc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let bcc_list = match draft_recipient_list(payload.get("bcc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let date_iso = now_iso();
    let sort_ts = now_ms();
    let message_id = rfc_message_id(&account.email);
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&email_id)
        .to_owned();
    let in_reply_to = payload
        .get("inReplyTo")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let attachments_json = serde_json::to_string(&attachments).unwrap_or_else(|_| "[]".to_owned());
    let to_json = serde_json::to_string(&to_list).unwrap_or_else(|_| "[]".to_owned());
    let cc_json = serde_json::to_string(&cc_list).unwrap_or_else(|_| "[]".to_owned());
    let bcc_json = serde_json::to_string(&bcc_list).unwrap_or_else(|_| "[]".to_owned());
    let has_attachments = outgoing_has_file_attachments(&attachments);

    let intent_payload = serde_json::to_vec(&json!({
        "emailId": email_id,
        "fromAddress": from_address,
        "to": to_list,
        "cc": cc_list,
        "bcc": bcc_list,
        "subject": subject,
        "messageId": message_id,
    }))
    .unwrap_or_default();
    if let Err(err) = append_morrowj1_record(
        profile,
        &format!("draft:{email_id}:{message_id}"),
        &account.id,
        "mail.upsertDraft",
        &intent_payload,
        MutationState::IntentLogged,
        None,
    ) {
        return err;
    }

    let detached_gmail = existing
        .as_ref()
        .is_some_and(|row| account.mail_transport == "gmail_api" && row.uid > 0);
    if let Some(ref _row) = existing {
        let res = update_existing_draft(
            &mut conn,
            &DraftSaveParams {
                email_id: &email_id,
                drafts_path: &drafts_path,
                thread_id: &thread_id,
                subject: &subject,
                snippet: &snippet,
                from_address: &from_address,
                from_display_name: &from_display_name,
                message_id: &message_id,
                to_json: &to_json,
                cc_json: &cc_json,
                bcc_json: &bcc_json,
                date_iso: &date_iso,
                sort_ts,
                has_attachments,
                attachments_json: &attachments_json,
                html: &html,
                text: &text,
                in_reply_to: in_reply_to.as_deref(),
                detached_gmail,
            },
        );
        if let Err(err) = res {
            return err;
        }
    } else {
        let rec = json!({
            "id": email_id,
            "accountId": account.id,
            "folderPath": drafts_path,
            "uid": 0,
            "uidValidity": 0,
            "threadId": thread_id,
            "rfcMessageId": message_id,
            "inReplyTo": in_reply_to,
            "subject": subject,
            "snippet": snippet,
            "from": from_address,
            "fromDisplayName": from_display_name,
            "toJson": to_json,
            "ccJson": cc_json,
            "bccJson": bcc_json,
            "date": date_iso,
            "listSortTs": sort_ts,
            "unread": false,
            "starred": false,
            "isDraft": true,
            "draftPending": true,
            "hasAttachments": has_attachments,
            "htmlBody": html,
            "textBody": text,
            "attachmentsJson": attachments_json,
            "bodyComplete": true,
        });
        if let Err(err) = insert_message_row(&conn, &rec) {
            return err;
        }
    }

    let updated = match get_message(&conn, &email_id) {
        Some(row) => row,
        None => return fail("mail_db", "Saved draft could not be read back."),
    };
    let revision = draft_revision(&updated);
    let _ = append_morrowj1_record(
        profile,
        &format!("draft:{email_id}:{message_id}"),
        &account.id,
        "mail.upsertDraft",
        &intent_payload,
        MutationState::Confirmed,
        Some(revision.clone()),
    );
    host.emit_event(
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": drafts_path }),
    );
    ok(json!({
        "emailId": email_id,
        "draftId": email_id,
        "draftRevision": revision,
        "fromAddress": from_address,
        "fromDisplayName": from_display_name,
        "remoteSaved": false,
        "warning": if detached_gmail {
            "The earlier Gmail draft could not be linked safely and was retained on the server. This Save creates a new server copy."
        } else {
            ""
        }
    }))
}

struct DraftSaveParams<'a> {
    email_id: &'a str,
    drafts_path: &'a str,
    thread_id: &'a str,
    subject: &'a str,
    snippet: &'a str,
    from_address: &'a str,
    from_display_name: &'a str,
    message_id: &'a str,
    to_json: &'a str,
    cc_json: &'a str,
    bcc_json: &'a str,
    date_iso: &'a str,
    sort_ts: i64,
    has_attachments: bool,
    attachments_json: &'a str,
    html: &'a str,
    text: &'a str,
    in_reply_to: Option<&'a str>,
    detached_gmail: bool,
}

fn update_existing_draft(conn: &mut Connection, p: &DraftSaveParams<'_>) -> Result<(), Value> {
    let tx = conn
        .transaction()
        .map_err(|_| fail("mail_db", "Could not start draft transaction."))?;
    tx.execute(
        "UPDATE messages SET
           folder_path = ?1, thread_id = ?2, subject = ?3, snippet = ?4,
           from_addr = ?5, rfc_message_id = ?6, to_json = ?7, cc_json = ?8,
           bcc_json = ?9, date_iso = ?10, list_sort_ts = ?11, is_draft = 1,
           has_attachments = ?12, attachments_json = ?13, html_body = ?14,
           text_body = ?15, body_complete = 1, in_reply_to = ?16
         WHERE id = ?17",
        params![
            p.drafts_path,
            p.thread_id,
            p.subject,
            p.snippet,
            p.from_address,
            p.message_id,
            p.to_json,
            p.cc_json,
            p.bcc_json,
            p.date_iso,
            p.sort_ts,
            i64::from(p.has_attachments),
            p.attachments_json,
            p.html,
            p.text,
            p.in_reply_to,
            p.email_id,
        ],
    )
    .map_err(|_| fail("mail_db", "Failed updating local draft."))?;
    if table_has_column(&tx, "messages", "from_address") {
        let _ = tx.execute(
            "UPDATE messages SET from_address = ?1, from_display_name = ?2 WHERE id = ?3",
            params![p.from_address, p.from_display_name, p.email_id],
        );
    }
    if table_has_column(&tx, "messages", "draft_pending") {
        let _ = tx.execute(
            "UPDATE messages SET draft_pending = 1 WHERE id = ?1",
            [p.email_id],
        );
    }
    if p.detached_gmail {
        let _ = tx.execute(
            "UPDATE messages SET uid = 0, uid_validity = 0 WHERE id = ?1",
            [p.email_id],
        );
    }
    tx.commit()
        .map_err(|_| fail("mail_db", "Could not commit draft update."))?;
    Ok(())
}

pub fn handle_read_draft_wording(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let email_id = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(row) = get_message(&conn, email_id) else {
        return fail(
            "draft_unavailable",
            "That draft is no longer available in this mailbox.",
        );
    };
    let drafts_path = folder_by_well_known(&conn, &row.account_id, "drafts").unwrap_or_default();
    if row.is_draft == 0
        || row.account_id != account_id
        || get_account(&conn, account_id).is_none()
        || row.folder_path != drafts_path
    {
        return fail(
            "draft_unavailable",
            "That draft is no longer available in this mailbox.",
        );
    }
    let body_epoch = payload
        .get("bodyEpoch")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if row.body_complete != 1 || row.body_warning.as_deref().is_some_and(|w| !w.is_empty()) {
        return fail(
            "draft_unavailable",
            "The complete wording is not available on this computer. Open the draft to finish downloading it.",
        );
    }
    let revision = draft_revision(&row);
    let purpose = payload.get("purpose").and_then(Value::as_str).unwrap_or("");
    match purpose {
        "compare" => {
            let req_rev = payload
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or("");
            let valid_hex = req_rev.len() == 64
                && req_rev
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !valid_hex || req_rev == revision {
                return fail(
                    "draft_unavailable",
                    "A newer saved draft is no longer available for comparison.",
                );
            }
        }
        "reuse" => {
            let own_root = row
                .rfc_message_id
                .as_deref()
                .map(|id| {
                    id.replace(['<', '>'], "")
                        .split_whitespace()
                        .collect::<String>()
                })
                .unwrap_or_default();
            let ordinary_thread = row.thread_id.is_empty()
                || row.thread_id == row.id
                || (!own_root.is_empty() && row.thread_id == format!("thr:{own_root}"));
            if !ordinary_thread
                || row.in_reply_to.as_deref().is_some_and(|s| !s.is_empty())
                || row
                    .dsn_redraft_json
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
                || row
                    .disposition_json
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
            {
                return fail(
                    "draft_unavailable",
                    "Only ordinary new-message drafts can be reused. Copy the wording manually.",
                );
            }
        }
        _ => return fail("invalid", "Choose how to read the draft."),
    }

    let total_len = row.subject.len()
        + row.text_body.as_deref().map_or(0, str::len)
        + row.html_body.as_deref().map_or(0, str::len)
        + row.to_json.len()
        + row.cc_json.len()
        + row.bcc_json.len();
    if total_len > MAX_WORDING_BYTES {
        return fail(
            "draft_unavailable",
            "This draft is too large for this action. Copy the wording manually.",
        );
    }

    let mut wording = json!({
        "id": row.id,
        "accountId": row.account_id,
        "bodyEpoch": body_epoch,
        "revision": revision,
        "subject": row.subject,
        "textBody": row.text_body.as_deref().unwrap_or(""),
        "htmlBody": row.html_body.as_deref().unwrap_or(""),
    });
    if purpose == "compare" {
        let join_addrs = |raw: &str| {
            json_string_array(raw)
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        wording["to"] = json!(join_addrs(&row.to_json));
        wording["cc"] = json!(join_addrs(&row.cc_json));
        wording["bcc"] = json!(join_addrs(&row.bcc_json));
    } else {
        let has_embedded = json_string_array(&row.attachments_json).iter().any(|item| {
            item.get("contentId").is_some_and(|v| !v.is_null())
                || item.get("inline").and_then(Value::as_bool) == Some(true)
        });
        wording["hasEmbeddedContent"] = json!(has_embedded);
    }
    ok(wording)
}

#[derive(Debug, Clone)]
struct ScheduledRow {
    id: String,
    account_id: String,
    payload_json: String,
    send_at: i64,
    status: String,
    error: Option<String>,
    message_id: Option<String>,
    receipt_json: Option<String>,
    created_at: i64,
}

fn map_scheduled(row: &Row<'_>) -> rusqlite::Result<ScheduledRow> {
    Ok(ScheduledRow {
        id: row.get(0)?,
        account_id: row.get(1)?,
        payload_json: row.get(2)?,
        send_at: row.get(3)?,
        status: row.get(4)?,
        error: row.get(5)?,
        message_id: row.get(6)?,
        receipt_json: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn query_scheduled(conn: &Connection, id: &str) -> Option<ScheduledRow> {
    conn.query_row(
        "SELECT id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at
         FROM scheduled_sends WHERE id = ?1",
        [id],
        map_scheduled,
    )
    .optional()
    .ok()
    .flatten()
}

fn scheduled_snapshot(row: &ScheduledRow) -> Value {
    let normalized_status = match row.status.as_str() {
        "failed" | "unknown" | "sent" | "partial" => row.status.as_str(),
        "sending" => "unknown",
        _ => "pending",
    };
    json!({
        "id": row.id,
        "accountId": row.account_id,
        "payloadJson": row.payload_json,
        "sendAt": row.send_at,
        "status": normalized_status,
        "messageId": row.message_id,
        "receiptJson": row.receipt_json,
        "error": row.error.as_deref().unwrap_or(""),
        "createdAt": row.created_at,
    })
}

fn public_scheduled(row: &ScheduledRow) -> Value {
    let payload: Value = serde_json::from_str(&row.payload_json).unwrap_or_default();
    let attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(|arr| outgoing_has_file_attachments(arr))
        .or_else(|| payload.get("hasFileAttachments").and_then(Value::as_bool))
        .unwrap_or(false);
    json!({
        "id": row.id,
        "accountId": row.account_id,
        "to": payload.get("to").cloned().unwrap_or_else(|| json!([])),
        "cc": payload.get("cc").cloned().unwrap_or_else(|| json!([])),
        "bcc": payload.get("bcc").cloned().unwrap_or_else(|| json!([])),
        "subject": payload.get("subject").and_then(Value::as_str).unwrap_or(""),
        "fromAddress": payload.get("fromAddress").and_then(Value::as_str).unwrap_or(""),
        "fromDisplayName": payload.get("fromDisplayName").and_then(Value::as_str).unwrap_or(""),
        "sendAt": format_iso_utc(row.send_at),
        "sendAtMs": row.send_at,
        "status": row.status,
        "error": row.error,
        "messageId": row.message_id,
        "outbox": payload.get("outbox").and_then(Value::as_bool).unwrap_or(false),
        "hasFileAttachments": attachments,
        "createdAt": row.created_at,
    })
}

fn scheduled_list_item(row: &ScheduledRow, include_body: bool) -> Value {
    let mut item = public_scheduled(row);
    if !include_body {
        return item;
    }
    let payload: Value = serde_json::from_str(&row.payload_json).unwrap_or_default();
    if let Some(obj) = item.as_object_mut() {
        let html_body = payload.get("body").and_then(Value::as_str).unwrap_or("");
        obj.insert("htmlBody".to_owned(), json!(html_body));
        let has_file = obj
            .get("hasFileAttachments")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        obj.insert("hasAttachments".to_owned(), json!(has_file));
        if let Some(atts) = payload.get("attachments").filter(|v| v.is_array()) {
            obj.insert("attachments".to_owned(), atts.clone());
        }
        for key in [
            "draftId",
            "draftRevision",
            "sourceMessageId",
            "kind",
            "inReplyTo",
            "threadId",
        ] {
            if let Some(val) = payload.get(key).filter(|v| !v.is_null()) {
                obj.insert(key.to_owned(), val.clone());
            }
        }
    }
    item
}

fn is_active_outbox_row(row: &ScheduledRow) -> bool {
    if !matches!(row.status.as_str(), "pending" | "sending") {
        return false;
    }
    serde_json::from_str::<Value>(&row.payload_json)
        .ok()
        .and_then(|v| v.get("outbox").and_then(Value::as_bool))
        == Some(true)
}

fn has_scheduled_sends_table(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list('scheduled_sends') WHERE schema = 'main' AND type = 'table')",
        [],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn empty_list_scheduled_reply(summary_mode: bool) -> Value {
    if summary_mode {
        ok(json!({
            "rows": [],
            "outboxTotal": 0,
            "reviewCount": 0,
            "hasMore": false,
            "selected": Value::Null,
        }))
    } else {
        ok(json!([]))
    }
}

pub fn handle_list_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let summary_mode = payload.get("summary").and_then(Value::as_bool) == Some(true);
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_ro_if_present(profile) {
        Ok(Some(c)) => c,
        Ok(None) => return empty_list_scheduled_reply(summary_mode),
        Err(err) => return err,
    };
    if !has_scheduled_sends_table(&conn) {
        return empty_list_scheduled_reply(summary_mode);
    }

    if !summary_mode {
        let filter_id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let filter_acct = payload
            .get("accountId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at
             FROM scheduled_sends
             WHERE (?1 IS NULL OR id = ?1)
               AND (?2 IS NULL OR account_id = ?2)
             ORDER BY send_at ASC, created_at ASC, id ASC",
        ) else {
            return fail("mail_db", "Could not query scheduled sends.");
        };
        let Ok(rows) = stmt.query_map(params![filter_id, filter_acct], map_scheduled) else {
            return fail("mail_db", "Could not query scheduled sends.");
        };
        let items: Vec<Value> = rows
            .flatten()
            .map(|row| scheduled_list_item(&row, true))
            .collect();
        return ok(Value::Array(items));
    }

    let outbox_only = payload.get("outbox").and_then(Value::as_bool) == Some(true);
    let include_rows = payload.get("includeRows").and_then(Value::as_bool) == Some(true);
    let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(200)
        .clamp(1, 500) as usize;
    let selected_id = payload
        .get("selectedId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let has_summary_col = table_has_column(&conn, "scheduled_sends", "summary_json");
    let json_col = if has_summary_col && !outbox_only {
        "COALESCE(NULLIF(summary_json, ''), payload_json)"
    } else {
        "payload_json"
    };
    let sql = format!(
        "SELECT id, account_id, {json_col}, send_at, status, error, message_id, receipt_json, created_at
         FROM scheduled_sends
         ORDER BY send_at ASC, created_at ASC, id ASC"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return fail("mail_db", "Could not query scheduled sends.");
    };
    let Ok(mapped) = stmt.query_map([], map_scheduled) else {
        return fail("mail_db", "Could not query scheduled sends.");
    };
    let all_rows: Vec<ScheduledRow> = mapped.flatten().collect();

    let mut outbox_total = 0usize;
    let mut review_count = 0usize;
    let mut matching_indices = Vec::new();
    for (idx, row) in all_rows.iter().enumerate() {
        let active_outbox = is_active_outbox_row(row);
        if active_outbox {
            outbox_total += 1;
        } else if matches!(row.status.as_str(), "unknown" | "sent" | "partial") {
            review_count += 1;
        }
        if include_rows && ((outbox_only && active_outbox) || (!outbox_only && !active_outbox)) {
            matching_indices.push(idx);
        }
    }

    let mut rows_out = Vec::new();
    let mut has_more = false;
    if include_rows && offset < matching_indices.len() {
        let end = offset.saturating_add(limit).min(matching_indices.len());
        has_more = end < matching_indices.len();
        for &idx in &matching_indices[offset..end] {
            rows_out.push(scheduled_list_item(&all_rows[idx], outbox_only));
        }
    }

    let selected = selected_id
        .and_then(|sel_id| query_scheduled(&conn, sel_id))
        .map(|row| scheduled_list_item(&row, true))
        .unwrap_or(Value::Null);

    ok(json!({
        "rows": rows_out,
        "outboxTotal": outbox_total,
        "reviewCount": review_count,
        "hasMore": has_more,
        "selected": selected,
    }))
}

fn scheduled_summary_json(raw: &str) -> String {
    let Ok(mut payload) = serde_json::from_str::<Value>(raw) else {
        return "{}".to_owned();
    };
    let attachments = payload.get("attachments").cloned();
    if let Some(obj) = payload.as_object_mut() {
        obj.remove("body");
        obj.remove("attachments");
        if obj.get("outbox").and_then(Value::as_bool) == Some(true) {
            let has_files = attachments
                .as_ref()
                .and_then(Value::as_array)
                .is_some_and(|a| outgoing_has_file_attachments(a));
            obj.insert("hasFileAttachments".to_owned(), json!(has_files));
        }
    }
    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
}

pub fn handle_schedule_send(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail("not-found", "Choose an account before scheduling.");
    };
    let Some(account) = get_account(&conn, account_id) else {
        return fail("not-found", "Choose an account before scheduling.");
    };
    let settings = load_settings(profile);
    let (from_address, from_display_name) =
        match validate_outgoing_identity(&account, &settings, payload) {
            Ok(pair) => pair,
            Err(err) => return err,
        };
    let to = stored_address_value(payload.get("to"));
    let cc = stored_address_value(payload.get("cc"));
    let bcc = stored_address_value(payload.get("bcc"));
    if !has_any_recipient(&to, &cc, &bcc) {
        return fail("invalid", "Add a recipient.");
    }

    let outbox = payload.get("outbox").and_then(Value::as_bool) == Some(true);
    let Some(send_at) = payload.get("sendAt").and_then(parse_timestamp_ms) else {
        return fail(
            "send_at_in_past",
            if outbox {
                "Undo send could not be queued."
            } else {
                "Pick a time in the future."
            },
        );
    };
    let now = now_ms();
    if outbox {
        if send_at < now {
            return fail("send_at_in_past", "Undo send could not be queued.");
        }
        if send_at > now + MAX_OUTBOX_DELAY_MS {
            return fail("invalid", "Undo send waits at most 30 seconds.");
        }
    } else if send_at <= now + 1000 {
        return fail("send_at_in_past", "Pick a time in the future.");
    }

    let (attachments, _) = match resolve_attachments(&conn, payload.get("attachments"), false) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let subject = payload
        .get("subject")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    if subject.contains(['\r', '\n', '\0']) {
        return fail("invalid", "Subject cannot contain control characters.");
    }
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
    let mut stored_payload = json!({
        "sourceMessageId": payload.get("sourceMessageId").cloned().unwrap_or(Value::Null),
        "kind": payload.get("kind").cloned().unwrap_or(Value::Null),
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "subject": subject,
        "body": body,
        "fromAddress": from_address,
        "fromDisplayName": from_display_name,
    });
    for opt_key in [
        "draftId",
        "emailId",
        "draftRevision",
        "inReplyTo",
        "threadId",
        "references",
    ] {
        if let Some(v) = payload.get(opt_key).filter(|v| !v.is_null()) {
            stored_payload[opt_key] = v.clone();
        }
    }
    if outbox {
        stored_payload["outbox"] = json!(true);
    }
    if !attachments.is_empty() {
        stored_payload["attachments"] = Value::Array(attachments);
    }

    let sched_id = format!("sched-{}", random_hex(8));
    let payload_json = serde_json::to_string(&stored_payload).unwrap_or_else(|_| "{}".to_owned());
    let summary_json = scheduled_summary_json(&payload_json);

    // Validate scheduled enqueue invariant via shared `morrow-mail-rules::queue`.
    let mut rules_queue = Queue::default();
    if let Err(err) = rules_queue.enqueue(Enqueue {
        caller: "compose-reply".to_owned(),
        id: sched_id.clone(),
        account_id: account.id.clone(),
        idempotency_key: sha256_hex(payload_json.as_bytes()),
        payload_json: payload_json.clone(),
        send_at,
        created_at: now,
    }) {
        return fail(&err.code.to_ascii_lowercase(), err.message);
    }

    if let Err(err) = append_morrowj1_record(
        profile,
        &sched_id,
        &account.id,
        "mail.scheduleSend",
        payload_json.as_bytes(),
        MutationState::IntentLogged,
        None,
    ) {
        return err;
    }

    let has_summary = table_has_column(&conn, "scheduled_sends", "summary_json");
    let inserted = if has_summary {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, summary_json, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5, ?6)",
            params![sched_id, account.id, payload_json, send_at, summary_json, now],
        )
    } else {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5)",
            params![sched_id, account.id, payload_json, send_at, now],
        )
    };
    if inserted.is_err() {
        return fail("mail_db", "Could not persist scheduled send.");
    }
    let _ = append_morrowj1_record(
        profile,
        &sched_id,
        &account.id,
        "mail.scheduleSend",
        payload_json.as_bytes(),
        MutationState::Confirmed,
        Some(sched_id.clone()),
    );
    if outbox {
        host.emit_event("mail:accountsUpdated", json!({ "scheduledUpdated": true }));
    }
    match query_scheduled(&conn, &sched_id) {
        Some(row) => ok(public_scheduled(&row)),
        None => fail("mail_db", "Scheduled send could not be read back."),
    }
}

pub fn handle_cancel_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let Some(row) = query_scheduled(&conn, id) else {
        return fail("not-found", "That scheduled send is gone.");
    };
    if row.status == "sending" {
        return fail(
            "sending",
            "Delivery has started. It can no longer be canceled or edited. Check Sent before retrying.",
        );
    }
    let snapshot = scheduled_snapshot(&row);
    if payload.get("recoverDraft").and_then(Value::as_bool) == Some(true) {
        let recovered = handle_edit_scheduled(host, payload);
        if recovered["value"]["success"] != true {
            return recovered;
        }
        let mut combined = recovered["value"]["data"].clone();
        if let Some(obj) = combined.as_object_mut() {
            obj.insert("id".to_owned(), json!(id));
            obj.insert("snapshot".to_owned(), snapshot);
        }
        return ok(combined);
    }
    let changes = conn
        .execute(
            "DELETE FROM scheduled_sends WHERE id = ?1 AND status <> 'sending'",
            [id],
        )
        .unwrap_or(0);
    if changes == 0 {
        return fail("not-found", "That scheduled send is gone.");
    }
    let parsed: Value = serde_json::from_str(&row.payload_json).unwrap_or_default();
    if parsed.get("outbox").and_then(Value::as_bool) == Some(true) {
        host.emit_event("mail:accountsUpdated", json!({ "scheduledUpdated": true }));
    }
    ok(json!({ "id": id, "snapshot": snapshot }))
}

fn is_valid_sched_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub fn handle_restore_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(snap) = payload.get("snapshot").filter(|v| v.is_object()) else {
        return fail("invalid", "That scheduled send cannot be restored.");
    };
    let id = snap.get("id").and_then(Value::as_str).unwrap_or("");
    if !is_valid_sched_id(id) {
        return fail("invalid", "That scheduled send cannot be restored.");
    }
    let account_id = snap.get("accountId").and_then(Value::as_str).unwrap_or("");
    if get_account(&conn, account_id).is_none() {
        return fail("not-found", "That mailbox is no longer connected.");
    }
    if query_scheduled(&conn, id).is_some() {
        return fail("conflict", "That scheduled send is already queued.");
    }
    let raw = snap
        .get("payloadJson")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(parsed_payload) = serde_json::from_str::<Value>(raw) else {
        return fail("invalid", "That scheduled send cannot be restored.");
    };
    if !parsed_payload.is_object() {
        return fail("invalid", "That scheduled send cannot be restored.");
    }
    if !has_any_recipient(
        &parsed_payload["to"],
        &parsed_payload["cc"],
        &parsed_payload["bcc"],
    ) {
        return fail("invalid", "That scheduled send cannot be restored.");
    }
    let Some(send_at) = snap.get("sendAt").and_then(parse_timestamp_ms) else {
        return fail("invalid", "That scheduled send cannot be restored.");
    };
    let status = match snap.get("status").and_then(Value::as_str).unwrap_or("") {
        "failed" | "unknown" | "sent" | "partial" => snap["status"].as_str().unwrap_or("pending"),
        "sending" => "unknown",
        _ => "pending",
    };
    let error = if status != "pending" {
        Some(
            snap.get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Check Sent before recovering this delivery."),
        )
    } else {
        None
    };
    let created_at = snap
        .get("createdAt")
        .and_then(Value::as_i64)
        .unwrap_or_else(now_ms);
    let message_id = snap.get("messageId").and_then(Value::as_str);
    let receipt_json = snap.get("receiptJson").and_then(Value::as_str);
    let summary_json = scheduled_summary_json(raw);

    if let Err(err) = append_morrowj1_record(
        profile,
        id,
        account_id,
        "mail.restoreScheduled",
        raw.as_bytes(),
        MutationState::IntentLogged,
        None,
    ) {
        return err;
    }

    let has_summary = table_has_column(&conn, "scheduled_sends", "summary_json");
    let inserted = if has_summary {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, summary_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                account_id,
                raw,
                send_at,
                status,
                error,
                message_id,
                receipt_json,
                summary_json,
                created_at
            ],
        )
    } else {
        conn.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, error, message_id, receipt_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                account_id,
                raw,
                send_at,
                status,
                error,
                message_id,
                receipt_json,
                created_at
            ],
        )
    };
    if inserted.is_err() {
        return fail("mail_db", "Could not restore scheduled send.");
    }
    let _ = append_morrowj1_record(
        profile,
        id,
        account_id,
        "mail.restoreScheduled",
        raw.as_bytes(),
        MutationState::Confirmed,
        Some(id.to_owned()),
    );
    match query_scheduled(&conn, id) {
        Some(row) => ok(public_scheduled(&row)),
        None => fail("mail_db", "Restored scheduled send missing."),
    }
}

pub fn handle_edit_scheduled(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let mut conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let Some(row) = query_scheduled(&conn, id) else {
        return fail(
            "not-found",
            "That scheduled send is gone. Refresh the queue and check Sent.",
        );
    };
    if row.status == "sending" {
        return fail(
            "sending",
            "Delivery has started. Check Sent before retrying.",
        );
    }
    let needs_review = matches!(row.status.as_str(), "unknown" | "sent" | "partial");
    if needs_review && payload.get("acknowledgeDelivery").and_then(Value::as_bool) != Some(true) {
        return fail(
            "delivery_review",
            "Check Sent first. Recovering this copy and sending it may duplicate an earlier delivery.",
        );
    }
    let Some(account) = get_account(&conn, &row.account_id) else {
        return fail(
            "not-found",
            "This mailbox has no Drafts folder. The queued message is unchanged.",
        );
    };
    let Some(drafts_path) = folder_by_well_known(&conn, &account.id, "drafts") else {
        return fail(
            "not-found",
            "This mailbox has no Drafts folder. The queued message is unchanged.",
        );
    };
    let Ok(mut parsed_payload) = serde_json::from_str::<Value>(&row.payload_json) else {
        return fail(
            "invalid",
            "The queued content cannot be read. It has not been changed.",
        );
    };
    let mut partial_warning = "";
    if row.status == "partial" {
        partial_warning = "This draft includes only verified rejected recipients; accepted recipients were removed. Review before explicitly sending.";
        if let Some(receipt) = row
            .receipt_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        {
            if let Some(rejected) = receipt.get("rejected").and_then(Value::as_array) {
                parsed_payload["to"] = Value::Array(rejected.clone());
                parsed_payload["cc"] = json!([]);
                parsed_payload["bcc"] = json!([]);
            }
        }
    }
    let (attachments, _) =
        match resolve_attachments(&conn, parsed_payload.get("attachments"), false) {
            Ok(v) => v,
            Err(err) => return err,
        };
    let subject = parsed_payload
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("");
    let html = parsed_payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = strip_html_plain(html);
    let snippet: String = text.chars().take(180).collect();
    let email_id = format!("m-sched-draft-{}", random_hex(8));
    let from = parsed_payload
        .get("fromAddress")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&account.email);
    let from_name = parsed_payload
        .get("fromDisplayName")
        .and_then(Value::as_str)
        .unwrap_or("");
    let date_iso = now_iso();
    let sort_ts = now_ms();
    let to_list = match draft_recipient_list(parsed_payload.get("to")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let cc_list = match draft_recipient_list(parsed_payload.get("cc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let bcc_list = match draft_recipient_list(parsed_payload.get("bcc")) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let attachments_json = serde_json::to_string(&attachments).unwrap_or_else(|_| "[]".to_owned());

    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(_) => return fail("mail_db", "Could not recover scheduled draft."),
    };
    let rec = json!({
        "id": email_id,
        "accountId": account.id,
        "folderPath": drafts_path,
        "uid": 0,
        "uidValidity": 0,
        "threadId": parsed_payload.get("threadId").and_then(Value::as_str).unwrap_or(&email_id),
        "rfcMessageId": rfc_message_id(&account.email),
        "inReplyTo": parsed_payload.get("inReplyTo").cloned().unwrap_or(Value::Null),
        "subject": subject,
        "snippet": snippet,
        "from": from,
        "fromDisplayName": from_name,
        "toJson": serde_json::to_string(&to_list).unwrap_or_else(|_| "[]".to_owned()),
        "ccJson": serde_json::to_string(&cc_list).unwrap_or_else(|_| "[]".to_owned()),
        "bccJson": serde_json::to_string(&bcc_list).unwrap_or_else(|_| "[]".to_owned()),
        "date": date_iso,
        "listSortTs": sort_ts,
        "unread": false,
        "starred": false,
        "isDraft": true,
        "hasAttachments": outgoing_has_file_attachments(&attachments),
        "htmlBody": html,
        "textBody": text,
        "attachmentsJson": attachments_json,
        "bodyComplete": true,
    });
    if let Err(err) = insert_message_row(&tx, &rec) {
        return err;
    }
    if tx
        .execute(
            "DELETE FROM scheduled_sends WHERE id = ?1 AND status <> 'sending'",
            [id],
        )
        .unwrap_or(0)
        == 0
    {
        return fail(
            "sending",
            "Delivery has started. Check Sent before retrying.",
        );
    }
    if tx.commit().is_err() {
        return fail("mail_db", "Could not commit scheduled recovery.");
    }
    host.emit_event(
        "mail:emailsUpdated",
        json!({ "accountId": account.id, "folderId": drafts_path }),
    );
    let warning = if !partial_warning.is_empty() {
        partial_warning
    } else if matches!(row.status.as_str(), "unknown" | "sent") {
        "This message may already have been delivered. Check Sent before explicitly sending or scheduling this recovered draft."
    } else {
        ""
    };
    ok(json!({
        "emailId": email_id,
        "accountId": account.id,
        "sendAt": format_iso_utc(row.send_at),
        "warning": warning,
    }))
}
