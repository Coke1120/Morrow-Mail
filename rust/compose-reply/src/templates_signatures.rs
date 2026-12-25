#![forbid(unsafe_code)]

use crate::identity;
use crate::storage::{
    fail, new_uuid, now_ms, ok, open_templates_rw_if_present, profile_dir, random_hex,
    table_exists, with_mail_read_if_present, with_mail_write,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_storage_core::WritePriority;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::borrow::Cow;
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
    "dir",
];

const MAX_TEMPLATES_PER_ACCOUNT: i64 = 50;
const MAX_SIGNATURES_PER_ACCOUNT: i64 = 100;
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
/// CSS expression/url escapes matching `rust/template-list/src/main.rs`.
pub fn has_clean_template_markup(html: &str) -> bool {
    if html.contains('\0') {
        return false;
    }
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!") {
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
        if closing {
            let mut pos = cursor;
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if pos >= bytes.len() || bytes[pos] != b'>' {
                return false;
            }
            i = pos + 1;
            continue;
        }
        let Some(end) = scan_open_tag_end(&tag, &html[cursor..]) else {
            return false;
        };
        i = cursor + end + 1;
    }
    true
}

fn scan_open_tag_end(tag: &str, rest: &str) -> Option<usize> {
    parse_attrs(tag, rest)
}

fn is_bidi_or_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

fn parse_attrs(tag: &str, input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = 0;
    if i >= bytes.len() || (!bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'/' | b'>')) {
        return None;
    }
    let mut seen_attrs: Vec<String> = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        if bytes[i] == b'>' {
            return Some(i);
        }
        if bytes[i] == b'/' {
            return if bytes.get(i + 1) == Some(&b'>') {
                Some(i + 1)
            } else {
                None
            };
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>' | b'<' | b'"' | b'\'' | b'`')
        {
            i += 1;
        }
        let attr_name = input[key_start..i].to_ascii_lowercase();
        if attr_name.is_empty()
            || !TEMPLATE_ATTRS.contains(&attr_name.as_str())
            || seen_attrs.contains(&attr_name)
        {
            return None;
        }
        seen_attrs.push(attr_name.clone());
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut attr_val = "";
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                attr_val = &input[v_start..i];
                i += 1;
                if i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'/' | b'>')
                {
                    return None;
                }
            } else {
                let v_start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'>')
                {
                    if matches!(bytes[i], b'"' | b'\'' | b'<' | b'`') {
                        return None;
                    }
                    i += 1;
                }
                attr_val = &input[v_start..i];
                if attr_val.is_empty() || attr_val == "/" {
                    return None;
                }
            }
        }
        if attr_name == "href" && (tag != "a" || !is_safe_href(attr_val)) {
            return None;
        }
        if attr_name == "style" && has_unsafe_style(attr_val) {
            return None;
        }
        if attr_name == "dir" && !is_safe_dir(tag, attr_val) {
            return None;
        }
    }
    None
}

fn is_safe_dir(tag: &str, value: &str) -> bool {
    if matches!(tag, "br" | "hr") {
        return false;
    }
    let decoded = decode_html_entities(value);
    matches!(
        decoded.trim().to_ascii_lowercase().as_str(),
        "ltr" | "rtl" | "auto"
    )
}

fn is_safe_href(value: &str) -> bool {
    let has_forbidden = |s: &str| {
        s.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || is_bidi_or_format_char(c)
                || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\\')
        })
    };
    if has_forbidden(value) {
        return false;
    }
    let decoded = decode_html_entities(value);
    if has_forbidden(&decoded) || decoded.len() > 2000 {
        return false;
    }
    let lower = decoded.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        return !authority.is_empty()
            && !authority.contains('@')
            && !authority.trim_matches('.').is_empty();
    }
    if let Some(rest) = lower.strip_prefix("mailto:") {
        return !rest.is_empty() && decoded.len() <= 500;
    }
    false
}

fn has_unsafe_style(value: &str) -> bool {
    let has_ctrl_or_bidi = |s: &str| {
        s.chars()
            .any(|c| (c.is_control() && !matches!(c, '\t' | '\n' | '\r')) || is_bidi_or_format_char(c))
    };
    if has_ctrl_or_bidi(value) {
        return true;
    }
    let decoded = decode_html_entities(value);
    if has_ctrl_or_bidi(&decoded) {
        return true;
    }
    let lower = decoded.to_ascii_lowercase();
    if lower.contains('\\') || lower.contains("/*") || lower.contains('@') {
        return true;
    }
    for kw in ["url", "image-set", "expression"] {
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

fn decode_html_entities(input: &str) -> Cow<'_, str> {
    if !input.contains('&') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'&' {
                i += 1;
            }
            out.push_str(&input[start..i]);
            continue;
        }
        if let Some((ch, next_idx)) = decode_entity_at(input, i) {
            out.push(ch);
            i = next_idx;
        } else {
            out.push('&');
            i += 1;
        }
    }
    Cow::Owned(out)
}

fn decode_entity_at(input: &str, start: usize) -> Option<(char, usize)> {
    let bytes = input.as_bytes();
    let after_amp = start + 1;
    if after_amp >= bytes.len() {
        return None;
    }
    if bytes[after_amp] == b'#' {
        let mut idx = after_amp + 1;
        if idx >= bytes.len() {
            return None;
        }
        let (radix, digit_start) = if matches!(bytes[idx], b'x' | b'X') {
            idx += 1;
            (16u32, idx)
        } else {
            (10u32, idx)
        };
        let mut cp: u32 = 0;
        let mut count = 0usize;
        while idx < bytes.len() {
            let d = match radix {
                16 if bytes[idx].is_ascii_hexdigit() => (bytes[idx] as char).to_digit(16)?,
                10 if bytes[idx].is_ascii_digit() => u32::from(bytes[idx] - b'0'),
                _ => break,
            };
            cp = cp.saturating_mul(radix).saturating_add(d).min(0x11_0000);
            count += 1;
            idx += 1;
        }
        if count == 0 || idx == digit_start {
            return None;
        }
        if idx < bytes.len() && bytes[idx] == b';' {
            idx += 1;
        }
        let ch = if cp == 0 || (0xD800..=0xDFFF).contains(&cp) || cp > 0x10_FFFF {
            '\u{FFFD}'
        } else {
            char::from_u32(cp).unwrap_or('\u{FFFD}')
        };
        return Some((ch, idx));
    }

    let mut idx = after_amp;
    while idx < bytes.len() && bytes[idx].is_ascii_alphanumeric() && idx - after_amp < 24 {
        idx += 1;
    }
    let name = &input[after_amp..idx];
    if name.is_empty() {
        return None;
    }
    if idx < bytes.len() && bytes[idx] == b';' {
        if let Some(ch) = named_ascii_entity(name) {
            return Some((ch, idx + 1));
        }
    }
    // HTML5 legacy attribute entities without ';' are ignored if followed by '=' or alphanumeric.
    let next_blocks_legacy =
        idx < bytes.len() && (bytes[idx] == b'=' || bytes[idx].is_ascii_alphanumeric());
    if !next_blocks_legacy {
        let ch = match name {
            "AMP" | "amp" => '&',
            "LT" | "lt" => '<',
            "GT" | "gt" => '>',
            "QUOT" | "quot" => '"',
            _ => return None,
        };
        return Some((ch, idx));
    }
    None
}

fn named_ascii_entity(name: &str) -> Option<char> {
    Some(match name {
        "AMP" | "amp" => '&',
        "LT" | "lt" => '<',
        "GT" | "gt" => '>',
        "QUOT" | "quot" => '"',
        "apos" => '\'',
        "Tab" => '\t',
        "NewLine" => '\n',
        "excl" => '!',
        "num" => '#',
        "dollar" => '$',
        "percnt" => '%',
        "lpar" => '(',
        "rpar" => ')',
        "ast" | "midast" => '*',
        "plus" => '+',
        "comma" => ',',
        "period" => '.',
        "sol" => '/',
        "colon" => ':',
        "semi" => ';',
        "equals" => '=',
        "quest" => '?',
        "commat" => '@',
        "lbrack" | "lsqb" => '[',
        "bsol" => '\\',
        "rbrack" | "rsqb" => ']',
        "Hat" => '^',
        "lowbar" | "UnderBar" => '_',
        "grave" | "DiacriticalGrave" => '`',
        "lbrace" | "lcub" => '{',
        "verbar" | "vert" | "VerticalLine" => '|',
        "rbrace" | "rcub" => '}',
        _ => return None,
    })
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

fn account_exists(conn: &Connection, account_id: &str) -> bool {
    if account_id.is_empty() || account_id.encode_utf16().count() > 256 {
        return false;
    }
    if !table_exists(conn, "accounts") {
        return false;
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id COLLATE BINARY = ?1)",
        [account_id],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

pub fn handle_list_templates(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    match with_mail_read_if_present(host, |conn| {
        let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
            return Ok(fail(
                "template_mailbox",
                "Choose a connected mailbox for templates.",
            ));
        };
        if !account_exists(conn, account_id) {
            return Ok(fail(
                "template_mailbox",
                "Choose a connected mailbox for templates.",
            ));
        }
        if !table_exists(conn, "mail_templates") {
            return Ok(ok(json!([])));
        }
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, name, subject, html_body FROM mail_templates
             WHERE account_id COLLATE BINARY = ?1 ORDER BY name COLLATE NOCASE, id",
        ) else {
            return Ok(fail("mail_db", "Templates query failed."));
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
        Ok(match rows {
            Ok(items) => ok(json!(items)),
            Err(_) => fail("mail_db", "Templates query failed."),
        })
    }) {
        Ok(Some(v)) => v,
        Ok(None) => fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ),
        Err(err) => err,
    }
}

pub fn handle_save_template(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let profile = match profile_dir(host) {
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |conn| {
        handle_save_template_inner(conn, &payload_owned)
    }) {
        Ok((account_id, saved)) => {
            sync_templates_snapshot_save(&profile, &account_id, &saved);
            ok(saved)
        }
        Err(err) => err,
    }
}

fn handle_save_template_inner(
    conn: &mut Connection,
    payload: &Value,
) -> Result<(String, Value), Value> {
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return Err(fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ));
    };
    if !account_exists(conn, account_id) {
        return Err(fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ));
    }
    let id = match payload.get("id") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        _ => return Err(fail("template_id", "Invalid template ID.")),
    };
    if !id.is_empty() && !is_valid_uuid_lower(id) {
        return Err(fail("template_id", "Invalid template ID."));
    }
    let (Some(name), Some(subject), Some(html_body)) = (
        payload.get("name").and_then(Value::as_str),
        payload.get("subject").and_then(Value::as_str),
        payload.get("htmlBody").and_then(Value::as_str),
    ) else {
        return Err(fail(
            "template_fields",
            "Enter a template name and keep the formatted message under 100,000 characters.",
        ));
    };
    let trimmed_name = name.trim();
    if trimmed_name.is_empty()
        || name.chars().count() > 120
        || name.contains(['\r', '\n', '\0'])
        || subject.chars().count() > 998
        || subject.contains(['\r', '\n', '\0'])
        || html_body.chars().count() > MAX_HTML_LEN
    {
        return Err(fail(
            "template_fields",
            "Enter a template name and keep the formatted message under 100,000 characters.",
        ));
    }
    if !has_clean_template_markup(html_body) {
        return Err(fail(
            "template_markup",
            "Remove unsupported formatting and try saving again.",
        ));
    }
    let saved = save_template_tx(conn, account_id, id, trimmed_name, subject, html_body)?;
    Ok((account_id.to_owned(), saved))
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
        .transaction_with_behavior(TransactionBehavior::Immediate)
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
        Ok(p) => p.to_path_buf(),
        Err(err) => return err,
    };
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |conn| {
        handle_delete_template_inner(conn, &payload_owned)
    }) {
        Ok((account_id, id)) => {
            sync_templates_snapshot_delete(&profile, &account_id, &id);
            ok(json!(true))
        }
        Err(err) => err,
    }
}

fn handle_delete_template_inner(
    conn: &mut Connection,
    payload: &Value,
) -> Result<(String, String), Value> {
    let Some(account_id) = payload.get("accountId").and_then(Value::as_str) else {
        return Err(fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ));
    };
    if !account_exists(conn, account_id) {
        return Err(fail(
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ));
    }
    let id = match payload.get("id") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        _ => return Err(fail("template_id", "Invalid template ID.")),
    };
    if id.is_empty() || !is_valid_uuid_lower(id) {
        return Err(fail(
            "template_id",
            if id.is_empty() {
                "Choose a template to delete."
            } else {
                "Invalid template ID."
            },
        ));
    }
    let deleted = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .and_then(|tx| {
        ensure_mail_templates_table(&tx)?;
        tx.execute(
            "DELETE FROM mail_templates WHERE account_id = ?1 AND id = ?2",
            params![account_id, id],
        )?;
        tx.commit()
    });
    if deleted.is_err() {
        return Err(fail("template_write", "Could not delete template."));
    }
    Ok((account_id.to_owned(), id.to_owned()))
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

fn optional_str_field<'a>(payload: &'a Value, key: &str) -> Result<&'a str, ()> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(_) => Err(()),
    }
}

pub fn handle_list_signatures(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    if let Err(err) = profile_dir(host) {
        return err;
    }
    let Ok(account_id) = optional_str_field(payload, "accountId") else {
        return fail("invalid", "Invalid account ID.");
    };
    if account_id.encode_utf16().count() > 256 {
        return fail("invalid", "Invalid account ID.");
    }
    let account_id = account_id.to_owned();
    match with_mail_read_if_present(host, |conn| {
        let has_signatures = table_exists(conn, "signatures");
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
        if table_exists(conn, "signature_domains") {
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
        Ok(ok(json!({
            "signatures": rows.iter().map(public_signature).collect::<Vec<_>>(),
            "defaultSignatureId": default_id,
            "defaultSignaturePerAccount": per,
            "signatureByDomainPerAccount": by_domain,
        })))
    }) {
        Ok(Some(v)) => v,
        Ok(None) => empty_signatures_pack(),
        Err(err) => err,
    }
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
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |conn| {
        Ok(handle_upsert_signature_inner(conn, &payload_owned))
    }) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_upsert_signature_inner(conn: &mut Connection, payload: &Value) -> Value {
    let Ok(requested_acct) = optional_str_field(payload, "accountId") else {
        return fail("invalid", "Invalid account ID.");
    };
    if requested_acct.encode_utf16().count() > 256 {
        return fail("invalid", "Invalid account ID.");
    }
    let Ok(id) = optional_str_field(payload, "id") else {
        return fail("invalid", "Invalid signature ID.");
    };
    if id.len() > 128
        || id
            .chars()
            .any(|c| c.is_control() || is_bidi_or_format_char(c))
    {
        return fail("invalid", "Invalid signature ID.");
    }
    let Ok(raw_name) = optional_str_field(payload, "name") else {
        return fail("invalid", "Invalid signature name.");
    };
    let Ok(raw_text) = optional_str_field(payload, "text") else {
        return fail("invalid", "Invalid signature text.");
    };
    let Ok(raw_html) = optional_str_field(payload, "html") else {
        return fail("invalid", "Invalid signature HTML.");
    };
    let name = raw_name.trim();
    if name.is_empty() {
        return fail("invalid", "Add a name.");
    }
    if raw_name.chars().count() > 120 || raw_name.contains(['\r', '\n', '\0']) {
        return fail(
            "invalid",
            "Use a signature name of at most 120 characters without line breaks.",
        );
    }
    if raw_text.contains('\0')
        || raw_text.chars().count() > MAX_HTML_LEN
        || raw_html.contains('\0')
        || raw_html.chars().count() > MAX_HTML_LEN
    {
        return fail(
            "invalid",
            "Keep the signature under 100,000 characters without null bytes.",
        );
    }
    let text = raw_text.trim();
    let html = raw_html.trim();
    if text.is_empty() && html.is_empty() {
        return fail("invalid", "Add signature text.");
    }
    let domains = match payload.get("domains") {
        None | Some(Value::Null) => None,
        Some(v) => match normalize_domain_keys(v) {
            Ok(list) => Some(list),
            Err(msg) => return fail("invalid", msg),
        },
    };
    let is_default = match payload.get("isDefault") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return fail("invalid", "Expected true or false for default signature."),
    };
    let now = now_ms();
    let body_text = if html.is_empty() { Some(text) } else { None };
    let body_html = if html.is_empty() { None } else { Some(html) };

    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(_) => return fail("invalid", "Could not start signature transaction."),
    };
    let existing = if !id.is_empty() && table_exists(&tx, "signatures") {
        query_signature_by_id(&tx, id)
    } else {
        None
    };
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
    if !account_exists(&tx, &owner) {
        return fail("not-found", "Connect an account before saving a signature.");
    }
    if existing.as_ref().is_some_and(|s| s.account_id != owner) {
        return fail("not-found", "That signature is gone.");
    }
    if ensure_signatures_tables(&tx).is_err() {
        return fail("invalid", "Could not prepare signatures table.");
    }
    if existing.is_none() {
        let count: i64 = match tx.query_row(
            "SELECT COUNT(*) FROM signatures WHERE account_id = ?1",
            [&owner],
            |row| row.get(0),
        ) {
            Ok(c) => c,
            Err(_) => return fail("invalid", "Could not count signatures."),
        };
        if count >= MAX_SIGNATURES_PER_ACCOUNT {
            return fail(
                "invalid",
                "This mailbox has reached its limit of 100 signatures.",
            );
        }
    }
    let sig_id = existing
        .as_ref()
        .map_or_else(|| format!("sig-{}", random_hex(8)), |row| row.id.clone());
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
    let saved = query_signature_by_id(&tx, &sig_id);
    if tx.commit().is_err() {
        return fail("invalid", "Could not save signature.");
    }
    match saved {
        Some(row) => ok(public_signature(&row)),
        None => fail("not-found", "That signature is gone."),
    }
}

pub fn handle_delete_signature(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let payload_owned = payload.clone();
    match with_mail_write(host, WritePriority::Foreground, move |conn| {
        Ok(handle_delete_signature_inner(conn, &payload_owned))
    }) {
        Ok(v) | Err(v) => v,
    }
}

fn handle_delete_signature_inner(conn: &mut Connection, payload: &Value) -> Value {
    let Ok(id) = optional_str_field(payload, "id") else {
        return fail("invalid", "Invalid signature ID.");
    };
    let Ok(account_id) = optional_str_field(payload, "accountId") else {
        return fail("invalid", "Invalid account ID.");
    };
    if account_id.encode_utf16().count() > 256 {
        return fail("invalid", "Invalid account ID.");
    }
    if id.is_empty() {
        return fail("not-found", "That signature is gone.");
    }
    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(_) => return fail("mail_db", "Could not delete signature."),
    };
    if !table_exists(&tx, "signatures") {
        return fail("not-found", "That signature is gone.");
    }
    let Some(existing) = query_signature_by_id(&tx, id) else {
        return fail("not-found", "That signature is gone.");
    };
    if !account_id.is_empty() && existing.account_id != account_id {
        return fail("not-found", "That signature is gone.");
    }
    if table_exists(&tx, "signature_domains")
        && tx
            .execute("DELETE FROM signature_domains WHERE signature_id = ?1", [id])
            .is_err()
    {
        return fail("mail_db", "Could not delete signature.");
    }
    if tx
        .execute("DELETE FROM signatures WHERE id = ?1", [id])
        .is_err()
        || tx.commit().is_err()
    {
        return fail("mail_db", "Could not delete signature.");
    }
    ok(json!(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w2b_template_markup_filter_blocks_unquoted_attr_and_css_entity_bypasses() {
        for bad in [
            "<p title=x\"><script>alert(1)</script>x=\">Hello</p>",
            "<p title=x'><script>alert(1)</script>x='>Hello</p>",
            "<p title=x<script>>Hello</p>",
            "<p title=x`>Hello</p>",
            "<p title=x><script>alert(1)</script></p>",
            "</p title=\"x>\">",
            "<p title=/>Hello</p>",
            "<p/class=\"x\">Hello</p>",
            "<p style=\"background:url&#40;https://example.com&#41;\">Hello</p>",
            "<p style=\"background:url&#x28;https://example.com&#x29;\">Hello</p>",
            "<p style=\"background:url&#x28https://example.com&#x29\">Hello</p>",
            "<p style=\"background:url&lpar;https://example.com&rpar;\">Hello</p>",
            "<p style=\"background:&#117;rl&Tab;&#40;https://example.com&#41;\">Hello</p>",
            "<p style=\"background:image-set&#40;https://example.com&#41;\">Hello</p>",
            "<p style=\"width:expression&#40;alert(1)&#41;\">Hello</p>",
            "<p style=\"background:&bsol;75rl(https://example.com)\">Hello</p>",
            "<p style=\"background:u&sol;&ast;&ast;&sol;rl(https://example.com)\">Hello</p>",
            "<p style=\"&commat;import 'https://example.com'\">Hello</p>",
            "<a href=\"&#106;avascript:alert(1)\">X</a>",
        ] {
            assert!(!has_clean_template_markup(bad), "expected rejection: {bad}");
        }

        assert!(has_clean_template_markup(
            "<p title=plain>Hi<br/></p><p title=\"a > b\" style=\"color: #193C34; font-family: &quot;Segoe UI&quot;, sans-serif;\"><a href=\"https://example.test/?a=1&amp;b=2\">Go</a></p>"
        ));
    }

    #[test]
    fn template_markup_filter_allows_safe_dir_and_rejects_invalid_dir() {
        for good in [
            "<p dir=\"ltr\">Hello</p>",
            "<div dir=\"rtl\">שלום</div>",
            "<span dir=\"auto\">Hi</span>",
            "<p dir=\" RTL \">Case</p>",
        ] {
            assert!(
                has_clean_template_markup(good),
                "expected acceptance: {good}"
            );
        }
        for bad in [
            "<p dir=\"\">Empty</p>",
            "<p dir>Valueless</p>",
            "<p dir=\"left\">Invalid</p>",
            "<p dir=\"ltr rtl\">Multiple</p>",
            "<br dir=\"rtl\"/>",
            "<hr dir=\"ltr\"/>",
        ] {
            assert!(!has_clean_template_markup(bad), "expected rejection: {bad}");
        }
    }

    struct SigTestHost {
        dir: std::path::PathBuf,
    }

    impl SigTestHost {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "morrow-w20-ts-{label}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn seed_accounts(&self, account_ids: &[&str]) {
            let conn = Connection::open(self.dir.join("mail.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS accounts (
                    id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL,
                    profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL,
                    imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL,
                    smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/',
                    auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT,
                    label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap'
                );",
            )
            .unwrap();
            for (idx, id) in account_ids.iter().enumerate() {
                conn.execute(
                    "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at)
                     VALUES (?1, ?2, ?2, 'custom', 'imap.example.invalid', 993, 1, 'smtp.example.invalid', 587, 1, 1000)",
                    params![id, format!("user{idx}@example.invalid")],
                )
                .unwrap();
            }
        }
    }

    impl Drop for SigTestHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl SpokeHost for SigTestHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn window(&self) -> morrow_ipc_dispatcher::Window {
            morrow_ipc_dispatcher::Window::Main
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
    fn w20_template_markup_blocks_bidi_c1_userinfo_backslash_and_duplicate_attrs() {
        let long_https = format!("<a href=\"https://example.test/{}\">L</a>", "a".repeat(2000));
        let long_mailto = format!(
            "<a href=\"mailto:{}@example.test\">M</a>",
            "a".repeat(500)
        );
        for bad in [
            "<a href=\"https://trusted.bank.com@evil.example/login\">Pay</a>",
            "<a href=\"http://user:pass@evil.example/path\">Pay</a>",
            "<a href=\"https://evil.example\\@trusted.example/\">Pay</a>",
            "<a href=\"https://evil.example/`tick\">Pay</a>",
            "<a href=\"https:///missing-host\">Pay</a>",
            "<a href=\"https://.../\">Dots</a>",
            "<a href=\"https://example.test/\u{202e}fdp.exe\">BiDi</a>",
            "<a href=\"https://example.test/&#x202e;fdp.exe\">BiDiEnt</a>",
            "<a href=\"https://example.test/\u{061c}x\">ALM</a>",
            "<a href=\"https://example.test/\u{2066}x\">LRI</a>",
            "<a href=\"https://example.test/\u{feff}x\">BOM</a>",
            "<p style=\"color: red;\u{0085}x\">C1</p>",
            "<p style=\"color: red;&#x85;x\">C1Ent</p>",
            "<p style=\"color: red;\u{202e}x\">StyleBiDi</p>",
            "<a href=\"https://a.test\" href=\"https://b.test\">Dup</a>",
            "<p dir=\"ltr\" dir=\"rtl\">DupDir</p>",
            "<p class=\"a\" CLASS=\"b\">DupCase</p>",
            long_https.as_str(),
            long_mailto.as_str(),
        ] {
            assert!(!has_clean_template_markup(bad), "expected rejection: {bad}");
        }
        for good in [
            "<a href=\"https://example.test/path?q=1#frag\">OK</a>",
            "<a href=\"http://sub.example.test:8080/a\">OK</a>",
            "<a href=\"mailto:alice@example.test?subject=Hi\">Mail</a>",
        ] {
            assert!(
                has_clean_template_markup(good),
                "expected acceptance: {good}"
            );
        }
    }

    #[test]
    fn w20_templates_utf16_account_id_and_signature_hardening() {
        let mut host = SigTestHost::new("utf16-sig");
        // 100 CJK chars = 300 UTF-8 bytes (>256) but 100 UTF-16 code units (<=256).
        let cjk_acct = "郵".repeat(100);
        let over_utf16_acct = "a".repeat(257);
        host.seed_accounts(&[&cjk_acct, "acc-1"]);

        // Template save/list/delete work for 100-CJK-char account ID (<=256 UTF-16).
        let saved_tpl = handle_save_template(
            &mut host,
            &json!({
                "accountId": cjk_acct,
                "name": "Greeting",
                "subject": "Hello",
                "htmlBody": "<p>Hi</p>"
            }),
        );
        assert_eq!(saved_tpl["value"]["success"], true, "{saved_tpl}");
        let tpl_id = saved_tpl["value"]["data"]["id"].as_str().unwrap().to_owned();
        let listed = handle_list_templates(&mut host, &json!({ "accountId": cjk_acct }));
        assert_eq!(listed["value"]["success"], true);
        assert_eq!(listed["value"]["data"].as_array().unwrap().len(), 1);
        let deleted = handle_delete_template(
            &mut host,
            &json!({ "accountId": cjk_acct, "id": tpl_id }),
        );
        assert_eq!(deleted["value"]["success"], true);

        // Over-256 UTF-16 accountId rejected in list_signatures & delete_signature.
        let bad_list = handle_list_signatures(&mut host, &json!({ "accountId": over_utf16_acct }));
        assert_eq!(bad_list["value"]["success"], false);
        assert_eq!(bad_list["value"]["error"]["code"], "invalid");

        // Deleting on empty DB (before signatures table exists) returns not-found cleanly.
        let missing_del = handle_delete_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "id": "sig-missing" }),
        );
        assert_eq!(missing_del["value"]["success"], false);
        assert_eq!(missing_del["value"]["error"]["code"], "not-found");

        // Signature strict type & bounds checks.
        let bad_domains = handle_upsert_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "name": "S", "text": "Body", "domains": "example.com" }),
        );
        assert_eq!(bad_domains["value"]["success"], false);
        assert_eq!(
            bad_domains["value"]["error"]["message"],
            "Expected a list of signature domains."
        );

        let bad_default = handle_upsert_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "name": "S", "text": "Body", "isDefault": "false" }),
        );
        assert_eq!(bad_default["value"]["success"], false);
        assert_eq!(bad_default["value"]["error"]["code"], "invalid");

        let bad_name_len = handle_upsert_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "name": "x".repeat(121), "text": "Body" }),
        );
        assert_eq!(bad_name_len["value"]["success"], false);

        let bad_name_nl = handle_upsert_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "name": "Line1\nLine2", "text": "Body" }),
        );
        assert_eq!(bad_name_nl["value"]["success"], false);

        let bad_html_nul = handle_upsert_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "name": "Nul", "html": "<p>a\0b</p>" }),
        );
        assert_eq!(bad_html_nul["value"]["success"], false);

        let bad_id_ctrl = handle_upsert_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "id": "sig-\u{202e}1", "name": "B", "text": "Body" }),
        );
        assert_eq!(bad_id_ctrl["value"]["success"], false);
        assert_eq!(bad_id_ctrl["value"]["error"]["code"], "invalid");

        // Legitimate editor-readback data:image/* <img> signature remains accepted.
        let data_img_sig = handle_upsert_signature(
            &mut host,
            &json!({
                "accountId": "acc-1",
                "name": "Brand",
                "html": "<p>Best,<br><img src=\"data:image/png;base64,iVBORw0KGgo=\" alt=\"logo\"></p>"
            }),
        );
        assert_eq!(data_img_sig["value"]["success"], true, "{data_img_sig}");
        let first_id = data_img_sig["value"]["data"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Fill up to 100 signatures for acc-1; 101st insert rejected, update still allowed.
        for i in 1..100 {
            let res = handle_upsert_signature(
                &mut host,
                &json!({ "accountId": "acc-1", "name": format!("Sig {i}"), "text": "Hello" }),
            );
            assert_eq!(res["value"]["success"], true, "sig {i} failed: {res}");
        }
        let over_cap = handle_upsert_signature(
            &mut host,
            &json!({ "accountId": "acc-1", "name": "Sig 101", "text": "Too many" }),
        );
        assert_eq!(over_cap["value"]["success"], false);
        assert_eq!(over_cap["value"]["error"]["code"], "invalid");

        let update_at_cap = handle_upsert_signature(
            &mut host,
            &json!({
                "accountId": "acc-1",
                "id": first_id,
                "name": "Brand Updated",
                "html": "<p><img src=\"data:image/png;base64,iVBORw0KGgo=\" alt=\"logo\"></p>"
            }),
        );
        assert_eq!(update_at_cap["value"]["success"], true, "{update_at_cap}");
    }

    #[test]
    fn wal_template_and_signature_writes_acquire_immediate_lock_upfront() {
        let host = SigTestHost::new("wal-immediate");
        host.seed_accounts(&["acc-1"]);
        let db_path = host.dir.join("mail.sqlite");

        let wal_setup = Connection::open(&db_path).unwrap();
        wal_setup.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        drop(wal_setup);

        let blocker = Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let mut conn = Connection::open(&db_path).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();

        // save_template_tx must fail at BEGIN IMMEDIATE before reading or creating tables.
        let save_err = save_template_tx(&mut conn, "acc-1", "", "T1", "Subj", "<p>Body</p>")
            .expect_err("locked WAL must reject save_template_tx");
        assert_eq!(save_err["value"]["error"]["code"], "template_write");
        assert_eq!(
            save_err["value"]["error"]["message"],
            "Could not start template transaction."
        );

        // handle_delete_template_inner must fail at BEGIN IMMEDIATE.
        let del_tpl_err = handle_delete_template_inner(
            &mut conn,
            &json!({ "accountId": "acc-1", "id": "00000000-0000-4000-8000-000000000001" }),
        )
        .expect_err("locked WAL must reject handle_delete_template_inner");
        assert_eq!(del_tpl_err["value"]["error"]["code"], "template_write");

        // handle_upsert_signature_inner with a nonexistent ID would return not-found under DEFERRED;
        // IMMEDIATE must fail immediately at transaction start with "Could not start signature transaction.".
        let upsert_err = handle_upsert_signature_inner(
            &mut conn,
            &json!({ "accountId": "acc-1", "id": "sig-missing", "name": "S", "text": "Hi" }),
        );
        assert_eq!(upsert_err["value"]["success"], false, "{upsert_err}");
        assert_eq!(
            upsert_err["value"]["error"]["message"],
            "Could not start signature transaction."
        );

        // handle_delete_signature_inner with a nonexistent ID would return not-found under DEFERRED;
        // IMMEDIATE must fail immediately at transaction start with mail_db.
        let del_sig_err = handle_delete_signature_inner(
            &mut conn,
            &json!({ "accountId": "acc-1", "id": "sig-missing" }),
        );
        assert_eq!(del_sig_err["value"]["success"], false, "{del_sig_err}");
        assert_eq!(del_sig_err["value"]["error"]["code"], "mail_db", "{del_sig_err}");

        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(blocker);

        // After lock release, template and signature write paths succeed cleanly.
        let saved_tpl = save_template_tx(&mut conn, "acc-1", "", "T1", "Subj", "<p>Body</p>")
            .expect("save_template_tx should succeed once lock released");
        let tpl_id = saved_tpl["id"].as_str().unwrap().to_owned();
        assert!(handle_delete_template_inner(
            &mut conn,
            &json!({ "accountId": "acc-1", "id": tpl_id }),
        )
        .is_ok());

        let saved_sig = handle_upsert_signature_inner(
            &mut conn,
            &json!({ "accountId": "acc-1", "name": "Work", "text": "Regards" }),
        );
        assert_eq!(saved_sig["value"]["success"], true, "{saved_sig}");
        let sig_id = saved_sig["value"]["data"]["id"].as_str().unwrap().to_owned();
        let del_sig_ok = handle_delete_signature_inner(
            &mut conn,
            &json!({ "accountId": "acc-1", "id": sig_id }),
        );
        assert_eq!(del_sig_ok["value"]["success"], true, "{del_sig_ok}");
    }
}
