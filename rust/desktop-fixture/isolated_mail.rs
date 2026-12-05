use super::cached_mail::{self, sender_preview, MessageScope, Thread};
use crate::dev_profile;
use rusqlite::{params, Connection, OptionalExtension, Row, MAIN_DB};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fmt::Write as _,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

#[path = "snapshot_people.rs"]
mod snapshot_people;
const DB: &str = "mail.sqlite";
const PENDING: &str =
    "Cannot open the mail snapshot. The mail journal needs replay before the mailbox can be read.";
const UNSAFE: &str = "Cannot open the mail snapshot. Use a stable, checkpointed synthetic mailbox in the temporary profile.";

pub(super) struct IsolatedMail {
    directory: Option<PathBuf>,
    snapshot: Result<Vec<u8>, &'static str>,
}

fn check_sidecars(directory: &Path) -> Result<(), &'static str> {
    for (suffix, journal) in [
        (".journal", true),
        (".journal.pending", true),
        (".live", false),
        (".tmp", false),
        ("-journal", false),
        ("-wal", false),
        ("-shm", false),
    ] {
        match dev_profile::open_profile_file(directory, &format!("{DB}{suffix}")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(file) if journal && file.metadata().map_err(|_| UNSAFE)?.len() == 0 => {}
            Ok(_) if journal => return Err(PENDING),
            _ => return Err(UNSAFE),
        }
    }
    Ok(())
}

fn read(directory: &Path) -> Result<Vec<u8>, &'static str> {
    check_sidecars(directory)?;
    let snapshot = dev_profile::read_sqlite_snapshot(directory, DB)
        .map_err(|_| UNSAFE)?
        .ok_or(UNSAFE)?;
    check_sidecars(directory)?;
    Ok(snapshot)
}

impl IsolatedMail {
    pub(super) fn new(directory: PathBuf) -> Self {
        let snapshot = read(&directory);
        Self {
            directory: Some(directory),
            snapshot,
        }
    }

    pub(super) fn from_writer(mut input: impl Read, mut receipt: impl Write) -> io::Result<Self> {
        const MAX_PACKET: usize = 8 * 1024 * 1024;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid synthetic writer snapshot",
            )
        };
        let mut length = [0; 4];
        input.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length) as usize;
        if !(1..=MAX_PACKET).contains(&length) {
            return Err(invalid());
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body)?;
        let packet: WriterPacket = serde_json::from_slice(&body).map_err(|_| invalid())?;
        let snapshot = packet.into_snapshot().map_err(|_| invalid())?;
        receipt.write_all(b"Snapshot prepared\n")?;
        receipt.flush()?;
        // EOF before commit means cancelled. Extra bytes also invalidate the frame.
        let mut commit = [0; 2];
        if input.read(&mut commit[..1])? != 1 || commit[0] != 1 || input.read(&mut commit)? != 0 {
            return Err(invalid());
        }
        Ok(Self {
            directory: None,
            snapshot: Ok(snapshot),
        })
    }

    pub(super) fn is_checkpoint(&self) -> bool {
        self.directory.is_some()
    }

    pub(super) fn invoke(&self, channel: &str, payload: &Value) -> Result<Value, &'static str> {
        let original = self.snapshot.as_ref().map_err(|message| *message)?;
        if let Some(directory) = &self.directory {
            let current = read(directory)?;
            if original != &current || current != read(directory)? {
                return Err(UNSAFE);
            }
        }
        let db = cached_mail::open_snapshot(original).map_err(|_| UNSAFE)?;
        let valid: bool = db.query_row(
            "SELECT (SELECT count(*) FROM pragma_table_list WHERE schema = 'main'
                      AND type = 'table' AND name IN ('accounts','folders','messages','morrow_storage')) = 4
                    AND EXISTS (SELECT 1 FROM main.morrow_storage
                                WHERE id = 1 AND typeof(sequence) = 'integer' AND sequence >= 0 AND length(generation) = 36)",
            [], |row| row.get(0),
        ).map_err(|_| UNSAFE)?;
        if !valid {
            return Err(UNSAFE);
        }
        let mut query = db
            .prepare(
                "SELECT a.id, a.email FROM main.accounts a
             WHERE a.email COLLATE BINARY = a.id || '@example.invalid'
               AND EXISTS (SELECT 1 FROM main.folders f WHERE f.account_id COLLATE BINARY = a.id
                 AND f.path COLLATE BINARY = 'INBOX' AND f.well_known COLLATE BINARY = 'inbox')
             ORDER BY a.id",
            )
            .map_err(|_| UNSAFE)?;
        let accounts = query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| UNSAFE)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| UNSAFE)?;
        if accounts.is_empty() {
            return Err(UNSAFE);
        }
        if channel == "mail:listAccounts" {
            let mut folders = db.prepare(
                "SELECT path, name, well_known FROM main.folders WHERE account_id COLLATE BINARY = ?1
                 ORDER BY (path COLLATE BINARY = 'INBOX') DESC, path COLLATE BINARY",
            ).map_err(|_| UNSAFE)?;
            let mut result = Vec::new();
            for (id, email) in accounts {
                let primary = folders
                    .query_map([&id], |row| {
                        Ok(json!({
                            "id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?,
                            "wellKnownName": row.get::<_, Option<String>>(2)?,
                        }))
                    })
                    .map_err(|_| UNSAFE)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|_| UNSAFE)?;
                result.push(json!({ "id": id, "email": email, "profile": "custom",
                    "folders": { "primary": primary } }));
            }
            return Ok(json!(result));
        }

        if channel == "mail:readCachedBody" && self.is_checkpoint() {
            return read_cached_body(&db, payload, &accounts);
        }
        if matches!(channel, "mail:searchSender" | "mail:suggestRecipients") {
            if !self.is_checkpoint() {
                return Err("Unsupported channel");
            }
            return Ok(snapshot_people::invoke(&db, channel, payload, &accounts));
        }

        if !payload["accountId"].is_null() && !payload["accountId"].is_string() {
            return Err("Unknown synthetic mailbox");
        }
        if !payload["folderId"].is_null() && !payload["folderId"].is_string() {
            return Err("Unknown synthetic folder");
        }
        let account = payload["accountId"].as_str().filter(|id| !id.is_empty());
        let folder = payload["folderId"].as_str().filter(|id| !id.is_empty());
        if account.is_some_and(|id| !accounts.iter().any(|(entry, _)| entry == id)) {
            return Err("Unknown synthetic mailbox");
        }
        if let Some(folder) = folder {
            let known: bool = db
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM main.folders
                  WHERE account_id COLLATE BINARY = ?1 AND path COLLATE BINARY = ?2)",
                    params![account, folder],
                    |row| row.get(0),
                )
                .map_err(|_| UNSAFE)?;
            if !known {
                return Err("Unknown synthetic folder");
            }
        }
        if matches!(channel, "mail:search" | "mail:searchLocal") {
            if self.directory.is_none() {
                return Err("Unsupported channel");
            }
            if payload["filterToMe"] == true
                || ["dateFrom", "dateThrough"].iter().any(|key| {
                    payload
                        .get(key)
                        .is_some_and(|value| !value.is_null() && value != "")
                })
            {
                return Err("Unsupported cached mail search filter");
            }
            return search(&db, payload, account, folder, &accounts)
                .map_err(|_| "Invalid cached mail search index");
        }

        let account = account.ok_or("Unknown synthetic mailbox")?;
        if channel == "mail:listFromCache" {
            let folder = folder.ok_or("Unknown synthetic folder")?;
            let mut page = cached_mail::page(original, payload)?;
            if self.is_checkpoint() {
                let emails = page["emails"].as_array_mut().ok_or(UNSAFE)?;
                format_page_senders(&db, emails, account, folder).map_err(|_| UNSAFE)?;
            }
            return Ok(page);
        }
        if channel == "mail:listThreadMessages" && self.is_checkpoint() {
            let query = Thread {
                account_id: account.into(),
                thread_id: payload["threadId"].as_str().unwrap_or_default().into(),
                email_id: payload["emailId"].as_str().unwrap_or_default().into(),
                headers_only: payload["headersOnly"] == true,
            };
            if query.thread_id.is_empty() {
                return Ok(json!([]));
            }
            return cached_mail::thread(&db, &query, MessageScope::Conversation)
                .map(|members| json!(members))
                .map_err(|_| UNSAFE);
        }
        if channel != "mail:openEmail" {
            return Err("Unsupported channel");
        }
        let id = payload["emailId"]
            .as_str()
            .ok_or("Unknown synthetic message")?;
        if !self.is_checkpoint() {
            return cached_mail::body(original, account, id, false, true)
                .map_err(|_| UNSAFE)?
                .ok_or("The message body is unavailable in this snapshot.");
        }

        let mut query = Thread {
            account_id: account.into(),
            email_id: id.into(),
            ..Thread::default()
        };
        let mut email = cached_mail::thread(&db, &query, MessageScope::Selected(folder))
            .map_err(|_| UNSAFE)?
            .pop()
            .ok_or("Unknown synthetic message")?;
        let mut members = Vec::new();
        let thread_id = email["threadId"].as_str().unwrap_or_default();
        if payload["includeThread"] != false && !thread_id.is_empty() {
            query.thread_id = thread_id.into();
            query.headers_only = true;
            members =
                cached_mail::thread(&db, &query, MessageScope::Conversation).map_err(|_| UNSAFE)?;
        }
        if payload["cacheOnly"] == true
            && email["bodyComplete"] == false
            && email["bodyWarning"] == ""
        {
            email["bodyWarning"] = json!(
                "Only downloaded content is shown. Use Retry download for the complete message."
            );
        }
        Ok(json!({ "email": email, "isThread": members.len() > 1, "threadMessages": members }))
    }
}

fn read_cached_body(
    db: &Connection,
    payload: &Value,
    accounts: &[(String, String)],
) -> Result<Value, &'static str> {
    let fail = |code, message| json!({ "success": false, "error": { "code": code, "message": message, "status": 0, "retryable": false } });
    let gone = || fail("email-gone", "That message is no longer in this mailbox.");
    if payload.get("contextOwners").is_some() {
        return Ok(fail(
            "invalid_context",
            "This reviewed message action is invalid. Close it and review the messages again.",
        ));
    }
    let account = payload["accountId"]
        .as_str()
        .filter(|id| accounts.iter().any(|(entry, _)| entry == id));
    let id = payload["emailId"].as_str().filter(|id| !id.is_empty());
    let (Some(account), Some(id)) = (account, id) else {
        return Ok(gone());
    };
    let metadata = db
        .query_row(
            "SELECT id, account_id, folder_path, rfc_message_id, thread_id, in_reply_to, subject,
                    from_addr, to_json, cc_json, bcc_json, html_body, text_body, attachments_json,
                    date_iso, disposition_json, from_display_name, from_address, draft_pending,
                    is_draft, has_attachments, recipient_headers_json FROM main.messages
             WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2",
            params![account, id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>("rfc_message_id")?,
                    row.get::<_, Option<String>>("in_reply_to")?,
                    row.get::<_, Option<String>>("recipient_headers_json")?,
                    row.get::<_, i64>("has_attachments")? == 1,
                    row.get::<_, String>("attachments_json")?,
                    cached_draft(row)?,
                ))
            },
        )
        .optional()
        .map_err(|_| UNSAFE)?;
    let Some((message_id, in_reply_to, recipient_headers, attachment_bit, files, draft)) = metadata
    else {
        return Ok(gone());
    };
    // The immutable checkpoint has no live account connection or epoch changes.
    if payload["bodyEpoch"].as_f64() != Some(0.0) {
        return Ok(fail(
            "message_changed",
            "The mailbox connection changed. Reopen the message.",
        ));
    }

    let query = Thread {
        account_id: account.into(),
        email_id: id.into(),
        ..Thread::default()
    };
    let mut email = cached_mail::thread(db, &query, MessageScope::Selected(None))
        .map_err(|_| UNSAFE)?
        .pop()
        .ok_or(UNSAFE)?;
    let recipient_headers = recipient_headers
        .as_deref()
        .filter(|headers| !headers.is_empty());
    let mut headers: serde_json::Map<String, Value> =
        serde_json::from_str(recipient_headers.unwrap_or("{}")).map_err(|_| UNSAFE)?;
    if email["received"].is_null() {
        if let Some(received) = headers
            .get("followupReply")
            .filter(|proof| proof["kind"] == "ordinary")
            .and_then(|proof| proof["receivedAt"].as_i64())
            .filter(|received| (1..=9_007_199_254_740_991).contains(received))
        {
            email["received"] = json!(received);
            email["headerTimes"]["received"] = json!(received);
        }
    }
    for private_header in [
        "followupReply",
        "followupConfirmedRecipient",
        "followupUnprovenAdoption",
    ] {
        headers.remove(private_header);
    }
    email["messageId"] = json!(message_id.filter(|header| !header.is_empty()));
    email["inReplyTo"] = json!(in_reply_to.filter(|header| !header.is_empty()));
    email["replyTo"] = headers
        .get("replyTo")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or(json!([]));
    email["recipientHeaders"] = json!(headers);

    let files: Vec<Value> = serde_json::from_str(&files).unwrap_or_default();
    let attachments: Vec<_> = files.iter().map(public_attachment).collect();
    email["hasAttachments"] = json!(
        attachment_bit
            && (attachments.is_empty()
                || attachments
                    .iter()
                    .any(|file| file.get("storageUrl").is_none() || file["contentId"].is_null()))
    );
    email["attachments"] = json!(attachments);
    if let Some(draft) = draft {
        email["isDraft"] = json!(draft.is_draft);
        email["draftRevision"] = json!(draft.revision);
        email["draftPending"] = json!(draft.pending);
        email["fromDisplayName"] = json!(draft.display_name);
    }

    Ok(json!({ "success": true, "data": { "email": email } }))
}

fn public_attachment(file: &Value) -> Value {
    let nonempty = |key| {
        file.get(key).filter(|value| match value {
            Value::Null | Value::Bool(false) => false,
            Value::String(text) => !text.is_empty(),
            Value::Number(number) => number.as_f64() != Some(0.0),
            _ => true,
        })
    };
    let mut public = json!({
        "size": nonempty("size").cloned().unwrap_or(json!(0)),
        "contentId": nonempty("contentId"),
        "isInlineFromApi": file["isInlineFromApi"] == true,
    });
    for key in ["id", "filename", "mimeType"] {
        if let Some(value) = file.get(key) {
            public[key] = value.clone();
        }
    }
    if let Some(url) = file["storageUrl"]
        .as_str()
        .filter(|url| url.starts_with("local:"))
    {
        public["storageUrl"] = json!(url);
    }
    public
}

struct CachedDraft {
    is_draft: bool,
    revision: String,
    pending: bool,
    display_name: String,
}

fn cached_draft(row: &Row<'_>) -> rusqlite::Result<Option<CachedDraft>> {
    let draft: i64 = row.get("is_draft")?;
    if draft == 0 {
        return Ok(None);
    }
    // Match db.draftRevision using the stored strings before any presentation or filtering.
    let mut content = (0..15)
        .map(|index| row.get::<_, Option<String>>(index))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if let Some(disposition) = row
        .get::<_, Option<String>>("disposition_json")?
        .filter(|value| !value.is_empty())
    {
        content.push(Some(disposition));
    }
    let raw: String = row.get("from_addr")?;
    let address: Option<String> = row.get("from_address")?;
    let name: Option<String> = row.get("from_display_name")?;
    // shortcut: use synthetic Name <address> labels, use a header parser for general RFC From fields.
    let parsed = raw
        .trim()
        .strip_suffix('>')
        .and_then(|header| header.rsplit_once('<'));
    let legacy_name = parsed.map_or("", |(label, _)| label.trim().trim_matches('"'));
    if let Some(name) = name.as_deref().filter(|name| !name.is_empty()) {
        let cached_name = address.as_deref().is_some_and(|address| {
            raw.strip_prefix(name)
                .is_some_and(|suffix| suffix.to_lowercase() == format!(" <{address}>"))
        });
        let parsed_name = parsed.is_some_and(|(_, parsed_address)| {
            legacy_name == name
                && address
                    .as_deref()
                    .is_none_or(|address| parsed_address.trim().to_lowercase() == address)
        });
        if !cached_name && !parsed_name {
            content.push(Some(name.into()));
        }
    }
    let mut revision = String::with_capacity(64);
    for byte in Sha256::digest(json!(content).to_string()) {
        write!(revision, "{byte:02x}").expect("writing to a String cannot fail");
    }
    let name = name.as_deref().unwrap_or(legacy_name);
    let display_name = if name.encode_utf16().count() <= 200
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        name.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
    } else {
        ""
    };
    Ok(Some(CachedDraft {
        is_draft: draft == 1,
        revision,
        pending: row.get::<_, i64>("draft_pending")? != 0,
        display_name: display_name.into(),
    }))
}

fn format_page_senders(
    db: &Connection,
    emails: &mut [Value],
    account: &str,
    folder: &str,
) -> rusqlite::Result<()> {
    if emails.is_empty() {
        return Ok(());
    }
    let has_column = |name: &str| {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_xinfo('messages', 'main') WHERE name = ?1)",
            [name],
            |row| row.get::<_, bool>(0),
        )
    };
    if !has_column("from_display_name")? {
        return Ok(());
    }
    let address = if has_column("from_address")? {
        "from_address"
    } else {
        "NULL"
    };
    let ids = json!(emails.iter().map(|row| &row["id"]).collect::<Vec<_>>()).to_string();
    let mut statement = db.prepare(&format!(
        "SELECT id, from_addr, {address}, from_display_name FROM main.messages
         WHERE account_id COLLATE BINARY = ?1 AND folder_path COLLATE BINARY = ?2
           AND id COLLATE BINARY IN (SELECT value FROM json_each(?3))"
    ))?;
    let mut senders = statement
        .query_map(params![account, folder, ids], |row| {
            Ok((
                row.get::<_, String>(0)?,
                sender_preview(row.get(1)?, row.get(2)?, row.get(3)?),
            ))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    for row in emails {
        if let Some(sender) = row["id"].as_str().and_then(|id| senders.remove(id)) {
            row["from"] = json!(sender);
        }
    }
    Ok(())
}

fn search(
    db: &Connection,
    payload: &Value,
    account: Option<&str>,
    folder: Option<&str>,
    accounts: &[(String, String)],
) -> rusqlite::Result<Value> {
    // Preserve token boundaries for code points unassigned in Electron's Unicode version.
    let compatible: String = payload["query"]
        .as_str()
        .unwrap_or_default()
        .nfkc()
        .map(|ch| match ch.general_category() {
            GeneralCategory::Unassigned => ' ',
            _ => ch,
        })
        .collect();
    let mut lowercase = compatible.to_lowercase();
    if compatible.contains('Σ') && compatible.contains(['ʕ', '\u{1171e}']) {
        // For final sigma, Unicode 15.1 treats ʕ as cased and the Ahom mark as case-ignorable.
        let context = compatible
            .replace('ʕ', "a")
            .replace('\u{1171e}', "\u{0301}");
        lowercase = lowercase
            .chars()
            .zip(context.to_lowercase().chars())
            .map(|(original, adjusted)| match original {
                'σ' | 'ς' => adjusted,
                _ => original,
            })
            .collect();
    }
    let query: String = lowercase
        .nfd()
        .filter(|&ch| !is_combining_mark(ch))
        .collect();
    let mut ranges = Vec::new();
    for token in query.split(|ch: char| {
        !matches!(
            ch.general_category_group(),
            GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
        )
    }) {
        if token.is_empty()
            || token.encode_utf16().count() > 80
            || ranges.iter().any(|(term, _)| *term == token)
        {
            continue;
        }
        let (prefix, last) = token.split_at(token.char_indices().next_back().unwrap().0);
        let next = (last.chars().next().unwrap() as u32 + 1..)
            .find_map(char::from_u32)
            .unwrap();
        ranges.push((token, format!("{prefix}{next}")));
        if ranges.len() == 16 {
            break;
        }
    }
    if ranges.is_empty() {
        return Ok(json!([]));
    }
    let ordinary: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list('message_fts')
                        WHERE schema = 'main' AND type = 'table')",
        [],
        |row| row.get(0),
    )?;
    if !ordinary {
        return Err(rusqlite::Error::InvalidQuery);
    }

    let sort_by = payload["sortBy"].as_str().filter(|value| !value.is_empty());
    let sort_key = match sort_by {
        Some("sender") => {
            "COALESCE(NULLIF(m.from_display_name, ''), m.from_addr, '') COLLATE NOCASE"
        }
        Some("subject") => "COALESCE(m.subject, '') COLLATE NOCASE",
        Some("recipient") => "COALESCE(json_extract(m.to_json, '$[0]'), '') COLLATE NOCASE",
        _ => "m.list_sort_ts",
    };
    let direction = if sort_by.is_some() && payload["sortDirection"] == "asc" {
        "ASC"
    } else {
        "DESC"
    };
    let relevance = if sort_by.is_none() {
        "sum(p.weight) DESC, "
    } else {
        ""
    };
    let limit = payload["limit"].as_f64().unwrap_or(100.0).clamp(1.0, 100.0) as i64;
    let allowed = json!(accounts.iter().map(|(id, _)| id).collect::<Vec<_>>()).to_string();
    let mut statement = db.prepare(&format!(
        "WITH postings AS (
           SELECT t.key, f.message_id, MAX(CASE f.field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) AS weight
           FROM json_each(?1) t CROSS JOIN main.message_fts f
             ON f.term COLLATE BINARY >= json_extract(t.value, '$[0]')
            AND f.term COLLATE BINARY < json_extract(t.value, '$[1]')
           GROUP BY t.key, f.message_id
         )
         SELECT m.id, m.account_id, m.folder_path, m.subject, m.from_addr, m.date_iso,
                m.unread, m.has_body, m.thread_id, m.snippet, m.list_sort_ts, m.from_address, m.from_display_name
         FROM postings p JOIN main.messages m ON m.id COLLATE BINARY = p.message_id
         WHERE m.account_id COLLATE BINARY IN (SELECT value FROM json_each(?2))
           AND (?3 IS NULL OR m.account_id COLLATE BINARY = ?3)
           AND (?4 IS NULL OR m.folder_path COLLATE BINARY = ?4)
         GROUP BY m.id HAVING count(*) = ?5
         ORDER BY {relevance}{sort_key} {direction}, m.id COLLATE BINARY {direction} LIMIT ?6"
    ))?;
    let rows = statement.query_map(
        params![json!(ranges).to_string(), allowed, account, folder, ranges.len() as i64, limit],
        |row| Ok(json!({
            "id": row.get::<_, String>(0)?, "accountId": row.get::<_, String>(1)?,
            "folderId": row.get::<_, String>(2)?, "subject": row.get::<_, String>(3)?,
            "from": sender_preview(row.get(4)?, row.get(11)?, row.get(12)?), "date": row.get::<_, String>(5)?,
            "unread": row.get::<_, bool>(6)?, "hasBody": row.get::<_, bool>(7)?,
            "threadId": row.get::<_, Option<String>>(8)?, "snippet": row.get::<_, String>(9)?,
            "listSortTs": row.get::<_, i64>(10)?,
        })),
    )?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!(rows))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WriterPacket {
    version: u32,
    generation: String,
    sequence: i64,
    account_id: String,
    folder_path: String,
    name: String,
    rows: Vec<WriterRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriterRow {
    id: String,
    subject: String,
    from_addr: String,
    from_display_name: Option<String>,
    date_iso: String,
    list_sort_ts: i64,
    unread: u8,
    text_body: Option<String>,
}

impl WriterPacket {
    fn into_snapshot(self) -> rusqlite::Result<Vec<u8>> {
        let generation = self.generation.as_bytes();
        if self.version != 1
            || !(0..=9_007_199_254_740_991).contains(&self.sequence)
            || generation.len() != 36
            || !generation.iter().enumerate().all(|(i, byte)| {
                if [8, 13, 18, 23].contains(&i) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
            || !(1..=64).contains(&self.account_id.len())
            || !self
                .account_id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || self.folder_path != "INBOX"
            || self.name.is_empty()
            || self.name.len() > 256
            || self.rows.len() > 256
        {
            return Err(rusqlite::Error::InvalidQuery);
        }

        let mut db = Connection::open_in_memory()?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE accounts (id TEXT, email TEXT);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT,
               subject TEXT, from_addr TEXT, from_display_name TEXT, date_iso TEXT,
               list_sort_ts INTEGER, unread INTEGER, has_body INTEGER, body_complete INTEGER, text_body TEXT);",
        )?;
        tx.execute(
            "INSERT INTO accounts VALUES (?1, ?1 || '@example.invalid')",
            [&self.account_id],
        )?;
        tx.execute(
            "INSERT INTO folders VALUES (?1, 'INBOX', ?2, 'inbox')",
            [&self.account_id, &self.name],
        )?;
        tx.execute(
            "INSERT INTO morrow_storage VALUES (1, ?1, ?2)",
            params![self.generation, self.sequence],
        )?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO messages VALUES
                (?1, ?2, 'INBOX', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
            )?;
            for row in self.rows {
                if row.id.is_empty() || row.unread > 1 {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                insert.execute(params![
                    row.id,
                    self.account_id,
                    row.subject,
                    row.from_addr,
                    row.from_display_name,
                    row.date_iso,
                    row.list_sort_ts,
                    row.unread,
                    row.text_body.is_some(),
                    row.text_body
                ])?;
            }
        }
        tx.commit()?;
        let data = db.serialize(MAIN_DB)?;
        Ok(data.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn writer_requires_a_complete_scoped_packet_and_commit() {
        let packet = json!({
            "version": 1, "generation": "01234567-89ab-cdef-0123-456789abcdef",
            "sequence": 7, "accountId": "synthetic", "folderPath": "INBOX", "name": "Inbox", "rows": [],
        });
        let read = |packet: &Value, tail: &[u8]| {
            let body = serde_json::to_vec(packet).unwrap();
            let mut input = (body.len() as u32).to_le_bytes().to_vec();
            input.extend(body);
            input.extend(tail);
            let mut receipt = Vec::new();
            let result = IsolatedMail::from_writer(input.as_slice(), &mut receipt);
            (result, receipt)
        };
        let (mail, receipt) = read(&packet, &[1]);
        assert_eq!(receipt, b"Snapshot prepared\n");
        assert_eq!(
            mail.unwrap()
                .invoke("mail:listAccounts", &Value::Null)
                .unwrap()[0]["id"],
            "synthetic"
        );

        for tail in [&[][..], &[0], &[1, 1]] {
            let (mail, receipt) = read(&packet, tail);
            assert!(mail.is_err());
            assert_eq!(receipt, b"Snapshot prepared\n");
        }
        let mut other = packet;
        other["folderPath"] = json!("Archive");
        let (mail, receipt) = read(&other, &[1]);
        assert!(mail.is_err());
        assert!(receipt.is_empty());
        assert!(IsolatedMail::from_writer(&[255; 4][..], io::sink()).is_err());
    }

    #[test]
    fn checks_both_journals_without_consuming_the_checkpoint() -> io::Result<()> {
        let profile = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()?;
        let dir = profile.path();
        fs::write(dir.join(DB), b"checkpoint")?;
        assert_eq!(read(dir), Ok(b"checkpoint".to_vec()));
        let mail = IsolatedMail::new(dir.to_owned());
        for suffix in [".journal", ".journal.pending"] {
            let journal = dir.join(format!("{DB}{suffix}"));
            fs::write(&journal, b"pending")?;
            assert_eq!(mail.invoke("mail:listAccounts", &Value::Null), Err(PENDING));
            assert_eq!(fs::read(&journal)?, b"pending");
            fs::remove_file(journal)?;
        }
        assert_eq!(fs::read(dir.join(DB))?, b"checkpoint");
        fs::write(dir.join(DB), b"replaced checkpoint")?;
        assert_eq!(mail.invoke("mail:listAccounts", &Value::Null), Err(UNSAFE));
        Ok(())
    }
}
