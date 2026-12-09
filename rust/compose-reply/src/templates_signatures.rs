#![forbid(unsafe_code)]

use crate::identity;
use crate::storage::{
    fail, get_account, new_uuid, now_ms, ok, open_mail_ro_if_present, open_mail_rw,
    open_templates_rw_if_present, profile_dir, random_hex, table_exists,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

const TEMPLATE_TAGS: &[&str] = &[
    "p",
    "div",
    "span",
    "br",
    "hr",
    "b",
    "strong",
    "i",
    "em",
    "u",
    "s",
    "small",
    "sub",
    "sup",
    "blockquote",
    "pre",
    "code",
    "ul",
    "ol",
    "li",
    "table",
    "tbody",
    "thead",
    "tfoot",
    "tr",
    "td",
    "th",
    "col",
    "colgroup",
    "caption",
    "center",
    "font",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "a",
];

const TEMPLATE_ATTRS: &[&str] = &[
    "width",
    "height",
    "align",
    "valign",
    "border",
    "cellpadding",
    "cellspacing",
    "bgcolor",
    "nowrap",
    "color",
    "face",
    "size",
    "colspan",
    "rowspan",
    "span",
    "type",
    "class",
    "id",
    "style",
    "href",
    "target",
    "rel",
    "title",
];

const MAX_TEMPLATES_PER_ACCOUNT: i64 = 50;
const MAX_HTML_LEN: usize = 100_000;
const MAX_DOMAINS: usize = 100;

const MAIL_TEMPLATES_DDL: &str = "
CREATE TABLE IF NOT EXISTS mail_templates (
    account_id TEXT NOT NULL,
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    subject TEXT NOT NULL,
    html_body TEXT NOT NULL,
    PRIMARY KEY (account_id, id)
);";

const SIGNATURES_DDL: &str = "
CREATE TABLE IF NOT EXISTS signatures (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    name TEXT NOT NULL,
    body_text TEXT,
    body_html TEXT,
    is_default INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS signatures_account ON signatures(account_id, created_at);
CREATE TABLE IF NOT EXISTS signature_domains (
    account_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    signature_id TEXT NOT NULL,
    PRIMARY KEY (account_id, domain)
);";

fn ensure_mail_templates_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(MAIL_TEMPLATES_DDL)
}

fn ensure_signatures_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SIGNATURES_DDL)
}

/// Rejects active HTML markup, disallowed tags/attributes, unsafe `href`, and
/// CSS expression/url escapes matching `host/mail/engine.js:5514-5533`.
pub fn has_clean_template_markup(html: &str) -> bool {
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") || bytes[i..].starts_with(b"<!") {
            return false;
        }
        let mut cursor = i + 1;
        let mut closing = false;
        if cursor < bytes.len() && bytes[cursor] == b'/' {
            closing = true;
            cursor += 1;
        }
        let name_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'-')
        {
            cursor += 1;
        }
        if cursor == name_start {
            return false;
        }
        let tag = html[name_start..cursor].to_ascii_lowercase();
        if !TEMPLATE_TAGS.contains(&tag.as_str()) {
            return false;
        }
        let tag_end = find_tag_end(html, cursor);
        let Some(end) = tag_end else {
            return false;
        };
        if !closing && !validate_tag_attributes(&tag, &html[cursor..end]) {
            return false;
        }
        i = end + 1;
    }
    true
}

fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        match quote {
            Some(q) if bytes[i] == q => quote = None,
            Some(_) => {}
            None if bytes[i] == b'"' || bytes[i] == b'\'' => quote = Some(bytes[i]),
            None if bytes[i] == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn validate_tag_attributes(tag: &str, raw_attrs: &str) -> bool {
    let mut rest = raw_attrs.trim();
    if let Some(stripped) = rest.strip_suffix('/') {
        rest = stripped.trim();
    }
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = rest[key_start..i].to_ascii_lowercase();
        if attr_name.is_empty() || !TEMPLATE_ATTRS.contains(&attr_name.as_str()) {
            return false;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut attr_val = "";
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                if i >= bytes.len() {
                    return false;
                }
                attr_val = &rest[v_start..i];
                i += 1;
            } else {
                let v_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                attr_val = &rest[v_start..i];
            }
        }
        if attr_name == "href" && (tag != "a" || !is_safe_href(attr_val)) {
            return false;
        }
        if attr_name == "style" && has_unsafe_style(attr_val) {
            return false;
        }
    }
    true
}

fn is_safe_href(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("mailto:") {
        r
    } else {
        return false;
    };
    !rest.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
}

fn has_unsafe_style(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.contains('\\') || lower.contains("/*") || lower.contains('@') {
        return true;
    }
    for kw in ["url", "image-set"] {
        let mut search = lower.as_str();
        while let Some(pos) = search.find(kw) {
            let after = search[pos + kw.len()..].trim_start();
            if after.starts_with('(') {
                return true;
            }
            search = &search[pos + kw.len()..];
        }
    }
    false
}

fn is_valid_uuid_lower(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(idx, b)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

pub fn handle_list_templates(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let Some(conn) = (match open_mail_ro_if_present(profile) {
        Ok(c) => c,
        Err(err) => return err,
    }) else {
        return fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        );
    };
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        );
    };
    if account_id.len() > 256 || get_account(&conn, account_id).is_none() {
        return fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        );
    }
    if !table_exists(&conn, "mail_templates") {
        return ok(json!([]));
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, name, subject, html_body FROM mail_templates
         WHERE account_id COLLATE BINARY = ?1 ORDER BY name COLLATE NOCASE, id",
    ) else {
        return fail("mail_db", "Templates query failed.");
    };
    let rows = stmt
        .query_map([account_id], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "subject": row.get::<_, String>(2)?,
                "htmlBody": row.get::<_, String>(3)?,
            }))
        })
        .and_then(|mapped| mapped.collect::<rusqlite::Result<Vec<_>>>());
    match rows {
        Ok(items) => ok(json!(items)),
        Err(_) => fail("mail_db", "Templates query failed."),
    }
}

pub fn handle_save_template(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let mut conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        );
    };
    if account_id.len() > 256 || get_account(&conn, account_id).is_none() {
        return fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        );
    }
    let id = match payload.get("id") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        _ => return fail("template_id", "Invalid template ID."),
    };
    if !id.is_empty() && !is_valid_uuid_lower(id) {
        return fail("template_id", "Invalid template ID.");
    }
    let (Some(name), Some(subject), Some(html_body)) = (
        payload.get("name").and_then(Value::as_str),
        payload.get("subject").and_then(Value::as_str),
        payload.get("htmlBody").and_then(Value::as_str),
    ) else {
        return fail(
            "template_fields",
            "Enter a template name and keep the formatted message under 100,000 characters.",
        );
    };
    let trimmed_name = name.trim();
    if trimmed_name.is_empty()
        || name.chars().count() > 120
        || name.contains(['\r', '\n', '\0'])
        || subject.chars().count() > 998
        || subject.contains(['\r', '\n', '\0'])
        || html_body.chars().count() > MAX_HTML_LEN
    {
        return fail(
            "template_fields",
            "Enter a template name and keep the formatted message under 100,000 characters.",
        );
    }
    if !has_clean_template_markup(html_body) {
        return fail(
            "template_markup",
            "Remove unsupported formatting and try saving again.",
        );
    }
    let saved = match save_template_tx(&mut conn, account_id, id, trimmed_name, subject, html_body)
    {
        Ok(v) => v,
        Err(err) => return err,
    };
    sync_templates_snapshot_save(profile, account_id, &saved);
    ok(saved)
}

fn save_template_tx(
    conn: &mut Connection,
    account_id: &str,
    id: &str,
    name: &str,
    subject: &str,
    html_body: &str,
) -> Result<Value, Value> {
    let tx = conn
        .transaction()
        .map_err(|_| fail("template_write", "Could not start template transaction."))?;
    ensure_mail_templates_table(&tx)
        .map_err(|_| fail("template_write", "Could not prepare templates table."))?;
    let final_id = if !id.is_empty() {
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM mail_templates WHERE account_id = ?1 AND id = ?2)",
                params![account_id, id],
                |row| row.get(0),
            )
            .map_err(|_| fail("template_write", "Template lookup failed."))?;
        if !exists {
            return Err(fail(
                "template_write",
                "This template is no longer available in this mailbox.",
            ));
        }
        tx.execute(
            "UPDATE mail_templates SET name = ?1, subject = ?2, html_body = ?3
             WHERE account_id = ?4 AND id = ?5",
            params![name, subject, html_body, account_id, id],
        )
        .map_err(|_| fail("template_write", "Could not update template."))?;
        id.to_owned()
    } else {
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM mail_templates WHERE account_id = ?1",
                [account_id],
                |row| row.get(0),
            )
            .map_err(|_| fail("template_write", "Could not count templates."))?;
        if count >= MAX_TEMPLATES_PER_ACCOUNT {
            return Err(fail(
                "template_write",
                "This mailbox has reached its limit of 50 templates.",
            ));
        }
        let generated = new_uuid();
        tx.execute(
            "INSERT INTO mail_templates (account_id, id, name, subject, html_body)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![account_id, generated, name, subject, html_body],
        )
        .map_err(|_| fail("template_write", "Could not save template."))?;
        generated
    };
    tx.commit()
        .map_err(|_| fail("template_write", "Could not commit template."))?;
    Ok(json!({
        "id": final_id,
        "name": name,
        "subject": subject,
        "htmlBody": html_body,
    }))
}

pub fn handle_delete_template(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let mut conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        );
    };
    if account_id.len() > 256 || get_account(&conn, account_id).is_none() {
        return fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        );
    }
    let id = match payload.get("id") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        _ => return fail("template_id", "Invalid template ID."),
    };
    if id.is_empty() || !is_valid_uuid_lower(id) {
        return fail(
            "template_id",
            if id.is_empty() {
                "Choose a template to delete."
            } else {
                "Invalid template ID."
            },
        );
    }
    let deleted = conn.transaction().and_then(|tx| {
        ensure_mail_templates_table(&tx)?;
        tx.execute(
            "DELETE FROM mail_templates WHERE account_id = ?1 AND id = ?2",
            params![account_id, id],
        )?;
        tx.commit()
    });
    if deleted.is_err() {
        return fail("template_write", "Could not delete template.");
    }
    sync_templates_snapshot_delete(profile, account_id, id);
    ok(json!(true))
}

fn sync_templates_snapshot_save(profile: &Path, account_id: &str, saved: &Value) {
    if let Some(conn) = open_templates_rw_if_present(profile) {
        if ensure_mail_templates_table(&conn).is_ok() {
            let _ = conn.execute(
                "INSERT OR REPLACE INTO mail_templates (account_id, id, name, subject, html_body)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    account_id,
                    saved["id"].as_str().unwrap_or(""),
                    saved["name"].as_str().unwrap_or(""),
                    saved["subject"].as_str().unwrap_or(""),
                    saved["htmlBody"].as_str().unwrap_or(""),
                ],
            );
        }
    }
}

fn sync_templates_snapshot_delete(profile: &Path, account_id: &str, id: &str) {
    if let Some(conn) = open_templates_rw_if_present(profile) {
        if table_exists(&conn, "mail_templates") {
            let _ = conn.execute(
                "DELETE FROM mail_templates WHERE account_id = ?1 AND id = ?2",
                params![account_id, id],
            );
        }
    }
}

#[derive(Debug, Clone)]
struct SignatureRow {
    id: String,
    account_id: String,
    name: String,
    body_text: Option<String>,
    body_html: Option<String>,
}

fn public_signature(row: &SignatureRow) -> Value {
    let mut out = json!({
        "id": row.id,
        "accountId": row.account_id,
        "name": row.name,
    });
    if let Some(html) = row.body_html.as_deref().filter(|s| !s.is_empty()) {
        out["html"] = json!(html);
    } else {
        out["text"] = json!(row.body_text.as_deref().unwrap_or(""));
    }
    out
}

fn query_signature_by_id(conn: &Connection, id: &str) -> Option<SignatureRow> {
    if id.is_empty() {
        return None;
    }
    conn.query_row(
        "SELECT id, account_id, name, body_text, body_html FROM signatures WHERE id = ?1",
        [id],
        |row| {
            Ok(SignatureRow {
                id: row.get(0)?,
                account_id: row.get(1)?,
                name: row.get(2)?,
                body_text: row.get(3)?,
                body_html: row.get(4)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn empty_signatures_pack() -> Value {
    ok(json!({
        "signatures": [],
        "defaultSignatureId": Value::Null,
        "defaultSignaturePerAccount": {},
        "signatureByDomainPerAccount": {},
    }))
}

pub fn handle_list_signatures(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let Some(conn) = (match open_mail_ro_if_present(profile) {
        Ok(c) => c,
        Err(err) => return err,
    }) else {
        return empty_signatures_pack();
    };
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let has_signatures = table_exists(&conn, "signatures");
    let rows: Vec<SignatureRow> = if !has_signatures {
        Vec::new()
    } else if account_id.is_empty() {
        conn.prepare(
            "SELECT id, account_id, name, body_text, body_html FROM signatures ORDER BY created_at ASC, id ASC",
        )
        .and_then(|mut st| {
            st.query_map([], |row| {
                Ok(SignatureRow {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    name: row.get(2)?,
                    body_text: row.get(3)?,
                    body_html: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default()
    } else {
        conn.prepare(
            "SELECT id, account_id, name, body_text, body_html FROM signatures WHERE account_id = ?1 ORDER BY created_at ASC, id ASC",
        )
        .and_then(|mut st| {
            st.query_map([&account_id], |row| {
                Ok(SignatureRow {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    name: row.get(2)?,
                    body_text: row.get(3)?,
                    body_html: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default()
    };

    let mut per = BTreeMap::<String, String>::new();
    if has_signatures {
        if let Ok(mut st) = conn.prepare(
            "SELECT id, account_id FROM signatures WHERE is_default = 1 ORDER BY account_id ASC",
        ) {
            if let Ok(mapped) = st.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                for (sig_id, acct) in mapped.flatten() {
                    per.insert(acct, sig_id);
                }
            }
        }
    }

    let mut by_domain = BTreeMap::<String, BTreeMap<String, String>>::new();
    if table_exists(&conn, "signature_domains") {
        if let Ok(mut st) = conn.prepare(
            "SELECT account_id, domain, signature_id FROM signature_domains ORDER BY account_id ASC, domain ASC",
        ) {
            if let Ok(mapped) = st.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            }) {
                for (acct, domain, sig_id) in mapped.flatten() {
                    by_domain.entry(acct).or_default().insert(domain, sig_id);
                }
            }
        }
    }

    let default_id = if account_id.is_empty() {
        Value::Null
    } else {
        per.get(&account_id).map_or(Value::Null, |id| json!(id))
    };
    ok(json!({
        "signatures": rows.iter().map(public_signature).collect::<Vec<_>>(),
        "defaultSignatureId": default_id,
        "defaultSignaturePerAccount": per,
        "signatureByDomainPerAccount": by_domain,
    }))
}

fn normalize_domain_keys(value: &Value) -> Result<Vec<String>, &'static str> {
    let Some(items) = value.as_array() else {
        return Err("Expected a list of signature domains.");
    };
    if items.len() > MAX_DOMAINS {
        return Err("Use at most 100 signature domains.");
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = identity::domain(item.as_str().unwrap_or(""));
        if name.is_empty() {
            return Err("Enter a valid signature domain.");
        }
        if !seen.insert(name.clone()) {
            return Err("Each signature domain can appear only once.");
        }
        out.push(name);
    }
    Ok(out)
}

pub fn handle_upsert_signature(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let mut conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let requested_acct = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let existing = query_signature_by_id(&conn, id);
    if !id.is_empty() && existing.is_none() {
        return fail("not-found", "That signature is gone.");
    }
    let owner = if !requested_acct.is_empty() {
        requested_acct.to_owned()
    } else {
        existing
            .as_ref()
            .map_or_else(String::new, |s| s.account_id.clone())
    };
    if owner.is_empty() || get_account(&conn, &owner).is_none() {
        return fail("not-found", "Connect an account before saving a signature.");
    }
    if existing.as_ref().is_some_and(|s| s.account_id != owner) {
        return fail("not-found", "That signature is gone.");
    }
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let html = payload
        .get("html")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    if name.is_empty() {
        return fail("invalid", "Add a name.");
    }
    if text.is_empty() && html.is_empty() {
        return fail("invalid", "Add signature text.");
    }
    let domains = match payload.get("domains") {
        Some(v) if v.is_array() => match normalize_domain_keys(v) {
            Ok(list) => Some(list),
            Err(msg) => return fail("invalid", msg),
        },
        _ => None,
    };
    let sig_id = existing
        .as_ref()
        .map_or_else(|| format!("sig-{}", random_hex(8)), |row| row.id.clone());
    let is_default = payload.get("isDefault").and_then(Value::as_bool);
    let now = now_ms();
    let body_text = if html.is_empty() { Some(text) } else { None };
    let body_html = if html.is_empty() { None } else { Some(html) };

    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(_) => return fail("invalid", "Could not start signature transaction."),
    };
    if ensure_signatures_tables(&tx).is_err() {
        return fail("invalid", "Could not prepare signatures table.");
    }
    if existing.is_some() {
        if tx
            .execute(
                "UPDATE signatures SET name = ?1, body_text = ?2, body_html = ?3, updated_at = ?4 WHERE id = ?5",
                params![name, body_text, body_html, now, sig_id],
            )
            .is_err()
        {
            return fail("invalid", "Could not update signature.");
        }
    } else if tx
        .execute(
            "INSERT INTO signatures (id, account_id, name, body_text, body_html, is_default, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7)",
            params![sig_id, owner, name, body_text, body_html, now, now],
        )
        .is_err()
    {
        return fail("invalid", "Could not create signature.");
    }
    match is_default {
        Some(true) => {
            if tx
                .execute(
                    "UPDATE signatures SET is_default = 0 WHERE account_id = ?1",
                    [&owner],
                )
                .is_err()
                || tx
                    .execute(
                        "UPDATE signatures SET is_default = 1 WHERE id = ?1",
                        [&sig_id],
                    )
                    .is_err()
            {
                return fail("invalid", "Could not update default signature.");
            }
        }
        Some(false)
            if tx
                .execute(
                    "UPDATE signatures SET is_default = 0 WHERE id = ?1 AND account_id = ?2",
                    params![sig_id, owner],
                )
                .is_err() =>
        {
            return fail("invalid", "Could not clear default signature.");
        }
        Some(false) | None => {}
    }
    if let Some(domain_list) = domains {
        if tx
            .execute(
                "DELETE FROM signature_domains WHERE signature_id = ?1",
                [&sig_id],
            )
            .is_err()
        {
            return fail("invalid", "Could not clear previous signature domains.");
        }
        for dom in domain_list {
            let clash: Option<String> = tx
                .query_row(
                    "SELECT signature_id FROM signature_domains WHERE account_id = ?1 AND domain = ?2",
                    params![owner, dom],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if let Some(other_id) = clash.filter(|s| s != &sig_id) {
                let other_name: Option<String> = tx
                    .query_row(
                        "SELECT name FROM signatures WHERE id = ?1",
                        [&other_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten();
                let label = other_name
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "another signature".to_owned());
                return fail("invalid", &format!("{dom} is already bound to {label}."));
            }
            if tx
                .execute(
                    "INSERT INTO signature_domains (account_id, domain, signature_id) VALUES (?1, ?2, ?3)",
                    params![owner, dom, sig_id],
                )
                .is_err()
            {
                return fail("invalid", "Could not assign signature domain.");
            }
        }
    }
    if tx.commit().is_err() {
        return fail("invalid", "Could not save signature.");
    }
    let saved = query_signature_by_id(&conn, &sig_id);
    match saved {
        Some(row) => ok(public_signature(&row)),
        None => fail("not-found", "That signature is gone."),
    }
}

pub fn handle_delete_signature(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let mut conn = match open_mail_rw(profile) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let Some(existing) = query_signature_by_id(&conn, id) else {
        return fail("not-found", "That signature is gone.");
    };
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !account_id.is_empty() && existing.account_id != account_id {
        return fail("not-found", "That signature is gone.");
    }
    let deleted = conn.transaction().and_then(|tx| {
        ensure_signatures_tables(&tx)?;
        tx.execute(
            "DELETE FROM signature_domains WHERE signature_id = ?1",
            [id],
        )?;
        tx.execute("DELETE FROM signatures WHERE id = ?1", [id])?;
        tx.commit()
    });
    if deleted.is_err() {
        return fail("mail_db", "Could not delete signature.");
    }
    ok(json!(true))
}
