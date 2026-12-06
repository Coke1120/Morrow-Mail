#![forbid(unsafe_code)]

use rusqlite::{Connection, MAIN_DB};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    error::Error,
    io::{self, Read},
    time::Duration,
};

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_DATABASE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Snapshot {
    ready: bool,
    rows: Option<Vec<Template>>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Template {
    id: String,
    name: String,
    subject: String,
    html_body: String,
}

fn read_development_snapshot(mut input: &[u8]) -> Result<Snapshot, Box<dyn Error>> {
    let separator = input
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or("missing mailbox")?;
    let account: Option<String> = serde_json::from_slice(&input[..separator])?;
    input = &input[separator + 1..];
    // SQLite never receives a database path or access to a journal.
    if input.len() > MAX_DATABASE_BYTES || input.get(18..20) != Some(&[1, 1]) {
        return Err("expected a standalone development SQLite snapshot".into());
    }
    let mut db = Connection::open_in_memory()?;
    db.deserialize_read_exact(MAIN_DB, input, input.len(), true)?;
    db.busy_timeout(Duration::ZERO)?;
    db.pragma_update(None, "temp_store", "MEMORY")?;
    db.pragma_update(None, "trusted_schema", false)?;
    let mut snapshot = Snapshot {
        ready: true,
        rows: None,
    };
    let Some(account) = account.filter(|id| id.encode_utf16().count() <= 256) else {
        return Ok(snapshot);
    };
    let known = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id COLLATE BINARY = ?1)",
        [&account],
        |row| row.get::<_, bool>(0),
    )?;
    if known {
        let mut statement = db.prepare(
            "SELECT id, name, subject, html_body FROM mail_templates
             WHERE account_id COLLATE BINARY = ?1 ORDER BY name COLLATE NOCASE, id",
        )?;
        let rows = statement.query_map([&account], |row| {
            Ok(Template {
                id: row.get(0)?,
                name: row.get(1)?,
                subject: row.get(2)?,
                html_body: row.get(3)?,
            })
        })?;
        snapshot.rows = Some(rows.collect::<rusqlite::Result<_>>()?);
    }
    Ok(snapshot)
}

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

fn has_clean_template_markup(html: &str) -> bool {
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
        let closing = cursor < bytes.len() && bytes[cursor] == b'/';
        if closing {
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
        let mut quote = None;
        let mut end = None;
        let mut pos = cursor;
        while pos < bytes.len() {
            match quote {
                Some(q) if bytes[pos] == q => quote = None,
                Some(_) => {}
                None if bytes[pos] == b'"' || bytes[pos] == b'\'' => quote = Some(bytes[pos]),
                None if bytes[pos] == b'>' => {
                    end = Some(pos);
                    break;
                }
                None => {}
            }
            pos += 1;
        }
        let Some(end) = end else {
            return false;
        };
        if !closing && !valid_attrs(&tag, &html[cursor..end]) {
            return false;
        }
        i = end + 1;
    }
    true
}

fn valid_attrs(tag: &str, raw_attrs: &str) -> bool {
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
        let k_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = rest[k_start..i].to_ascii_lowercase();
        if name.is_empty() || !TEMPLATE_ATTRS.contains(&name.as_str()) {
            return false;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = "";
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
                val = &rest[v_start..i];
                i += 1;
            } else {
                let v_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                val = &rest[v_start..i];
            }
        }
        if name == "href" {
            let lower = val.to_ascii_lowercase();
            let ok_scheme = lower.starts_with("https://")
                || lower.starts_with("http://")
                || lower.starts_with("mailto:");
            if tag != "a"
                || !ok_scheme
                || val
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            {
                return false;
            }
        }
        if name == "style" {
            let lower = val.to_ascii_lowercase();
            if lower.contains('\\')
                || lower.contains("/*")
                || lower.contains('@')
                || lower.contains("url(")
                || lower.contains("image-set(")
            {
                return false;
            }
        }
    }
    true
}

fn validate_template_input(input: &[u8]) -> Result<(), Box<dyn Error>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Candidate {
        name: Option<String>,
        subject: Option<String>,
        html_body: Option<String>,
    }
    let item: Candidate = serde_json::from_slice(input)?;
    let (Some(name), Some(subject), Some(html)) = (item.name, item.subject, item.html_body) else {
        serde_json::to_writer(
            io::stdout().lock(),
            &json!({ "success": false, "error": { "code": "template_fields", "status": 0, "retryable": false } }),
        )?;
        return Ok(());
    };
    if name.trim().is_empty()
        || name.chars().count() > 120
        || name.contains(['\r', '\n', '\0'])
        || subject.chars().count() > 998
        || subject.contains(['\r', '\n', '\0'])
        || html.chars().count() > 100_000
    {
        serde_json::to_writer(
            io::stdout().lock(),
            &json!({ "success": false, "error": { "code": "template_fields", "status": 0, "retryable": false } }),
        )?;
        return Ok(());
    }
    if !has_clean_template_markup(&html) {
        serde_json::to_writer(
            io::stdout().lock(),
            &json!({ "success": false, "error": { "code": "template_markup", "status": 0, "retryable": false } }),
        )?;
        return Ok(());
    }
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({ "success": true, "data": true }),
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let arg = std::env::args_os().nth(1);
    if arg
        .as_deref()
        .is_some_and(|a| a == "--validate-template-stdin")
    {
        let mut input = Vec::new();
        io::stdin()
            .lock()
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut input)?;
        if input.len() > MAX_BYTES {
            return Err("template validation request is too large".into());
        }
        return validate_template_input(&input);
    }
    let sqlite = arg.is_some_and(|arg| arg == "--dev-snapshot-stdin");
    let limit = if sqlite {
        MAX_DATABASE_BYTES + 4096
    } else {
        MAX_BYTES
    };
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take((limit + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > limit {
        return Err("template list request is too large".into());
    }

    let snapshot: Snapshot = if sqlite {
        read_development_snapshot(&input)?
    } else {
        serde_json::from_slice(&input)?
    };
    let (code, message) = match (snapshot.ready, snapshot.rows) {
        (false, None) => (
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ),
        (true, None) => (
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ),
        (true, Some(rows)) => {
            serde_json::to_writer(
                io::stdout().lock(),
                &json!({ "success": true, "data": rows }),
            )?;
            return Ok(());
        }
        _ => return Err("invalid template list request".into()),
    };
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({ "success": false, "error": { "code": code, "message": message, "status": 0, "retryable": false } }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_markup_filter_blocks_active_content_and_allows_safe_formatting() {
        assert!(has_clean_template_markup(
            "<p><strong>Hello</strong> <a href=\"https://example.test\">Link</a></p>"
        ));
        assert!(!has_clean_template_markup("<p onclick=\"alert(1)\">Hi</p>"));
        assert!(!has_clean_template_markup("<script>alert(1)</script>"));
        assert!(!has_clean_template_markup(
            "<a href=\"javascript:alert(1)\">X</a>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:url(https://evil.invalid)\">X</p>"
        ));
    }
}
