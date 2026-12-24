#![forbid(unsafe_code)]

use rusqlite::{Connection, MAIN_DB};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    borrow::Cow,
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
    "dir",
];

fn has_clean_template_markup(html: &str) -> bool {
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
    parse_attrs(tag, rest, true)
}

#[cfg(test)]
fn valid_attrs(tag: &str, raw_attrs: &str) -> bool {
    parse_attrs(tag, raw_attrs, false) == Some(raw_attrs.len())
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

fn parse_attrs(tag: &str, input: &str, stop_at_gt: bool) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = 0;
    if stop_at_gt
        && (i >= bytes.len()
            || (!bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'/' | b'>')))
    {
        return None;
    }
    let mut seen_attrs: Vec<String> = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return if stop_at_gt { None } else { Some(i) };
        }
        if stop_at_gt && bytes[i] == b'>' {
            return Some(i);
        }
        if bytes[i] == b'/' {
            if stop_at_gt {
                return if bytes.get(i + 1) == Some(&b'>') {
                    Some(i + 1)
                } else {
                    None
                };
            }
            let mut tail = i + 1;
            while tail < bytes.len() && bytes[tail].is_ascii_whitespace() {
                tail += 1;
            }
            return if tail == bytes.len() {
                Some(tail)
            } else {
                None
            };
        }
        let k_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>' | b'<' | b'"' | b'\'' | b'`')
        {
            i += 1;
        }
        let name = input[k_start..i].to_ascii_lowercase();
        if name.is_empty()
            || !TEMPLATE_ATTRS.contains(&name.as_str())
            || seen_attrs.contains(&name)
        {
            return None;
        }
        seen_attrs.push(name.clone());
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = "";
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
                val = &input[v_start..i];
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
                val = &input[v_start..i];
                if val.is_empty() || val == "/" {
                    return None;
                }
            }
        }
        if name == "href" && (tag != "a" || !is_safe_href(val)) {
            return None;
        }
        if name == "style" && has_unsafe_style(val) {
            return None;
        }
        if name == "dir" && !is_safe_dir(tag, val) {
            return None;
        }
    }
    if stop_at_gt {
        None
    } else {
        Some(i)
    }
}

fn is_safe_dir(tag: &str, val: &str) -> bool {
    if matches!(tag, "br" | "hr") {
        return false;
    }
    let decoded = decode_html_entities(val);
    matches!(
        decoded.trim().to_ascii_lowercase().as_str(),
        "ltr" | "rtl" | "auto"
    )
}

fn is_safe_href(val: &str) -> bool {
    let has_forbidden = |s: &str| {
        s.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || is_bidi_or_format_char(c)
                || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\\')
        })
    };
    if has_forbidden(val) {
        return false;
    }
    let decoded = decode_html_entities(val);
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

fn has_unsafe_style(val: &str) -> bool {
    let has_ctrl_or_bidi = |s: &str| {
        s.chars()
            .any(|c| (c.is_control() && !matches!(c, '\t' | '\n' | '\r')) || is_bidi_or_format_char(c))
    };
    if has_ctrl_or_bidi(val) {
        return true;
    }
    let decoded = decode_html_entities(val);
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

fn validate_template_value(input: &[u8]) -> Result<serde_json::Value, Box<dyn Error>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Candidate {
        name: Option<String>,
        subject: Option<String>,
        html_body: Option<String>,
    }
    const FIELDS_MSG: &str =
        "Enter a template name and keep the formatted message under 100,000 characters.";
    const MARKUP_MSG: &str = "Remove unsupported formatting and try saving again.";
    let item: Candidate = serde_json::from_slice(input)?;
    let (Some(name), Some(subject), Some(html)) = (item.name, item.subject, item.html_body) else {
        return Ok(json!({
            "success": false,
            "error": { "code": "template_fields", "message": FIELDS_MSG, "status": 0, "retryable": false }
        }));
    };
    if name.trim().is_empty()
        || name.chars().count() > 120
        || name.contains(['\r', '\n', '\0'])
        || subject.chars().count() > 998
        || subject.contains(['\r', '\n', '\0'])
        || html.chars().count() > 100_000
    {
        return Ok(json!({
            "success": false,
            "error": { "code": "template_fields", "message": FIELDS_MSG, "status": 0, "retryable": false }
        }));
    }
    if !has_clean_template_markup(&html) {
        return Ok(json!({
            "success": false,
            "error": { "code": "template_markup", "message": MARKUP_MSG, "status": 0, "retryable": false }
        }));
    }
    Ok(json!({ "success": true, "data": true }))
}

fn validate_template_input(input: &[u8]) -> Result<(), Box<dyn Error>> {
    let out = validate_template_value(input)?;
    serde_json::to_writer(io::stdout().lock(), &out)?;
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

    #[test]
    fn template_markup_filter_blocks_unquoted_attr_and_css_entity_bypasses() {
        // Unquoted attribute quote/angle-bracket desynchronization bypasses
        assert!(!has_clean_template_markup(
            "<p title=x\"><script>alert(1)</script>x=\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p title=x'><script>alert(1)</script>x='>Hello</p>"
        ));
        assert!(!has_clean_template_markup("<p title=x<script>>Hello</p>"));
        assert!(!has_clean_template_markup("<p title=x`>Hello</p>"));
        assert!(!has_clean_template_markup(
            "<p title=x><script>alert(1)</script></p>"
        ));
        assert!(!has_clean_template_markup("</p title=\"x>\">"));
        assert!(!has_clean_template_markup("<p title=/>Hello</p>"));
        assert!(!has_clean_template_markup("<p/class=\"x\">Hello</p>"));

        // CSS HTML character reference obfuscation bypasses
        assert!(!has_clean_template_markup(
            "<p style=\"background:url&#40;https://example.com&#41;\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:url&#x28;https://example.com&#x29;\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:url&#x28https://example.com&#x29\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:url&lpar;https://example.com&rpar;\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:&#117;rl&Tab;&#40;https://example.com&#41;\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:image-set&#40;https://example.com&#41;\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"width:expression&#40;alert(1)&#41;\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:&bsol;75rl(https://example.com)\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"background:u&sol;&ast;&ast;&sol;rl(https://example.com)\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<p style=\"&commat;import 'https://example.com'\">Hello</p>"
        ));
        assert!(!has_clean_template_markup(
            "<a href=\"&#106;avascript:alert(1)\">X</a>"
        ));

        // Safe formatted markup remains accepted
        assert!(has_clean_template_markup(
            "<p title=plain>Hi<br/></p><p title=\"a > b\" style=\"color: #193C34; font-family: &quot;Segoe UI&quot;, sans-serif;\"><a href=\"https://example.test/?a=1&amp;b=2\">Go</a></p>"
        ));
        assert!(valid_attrs("p", "title=plain class=\"a\""));
        assert!(!valid_attrs("p", "title=x\""));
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
        assert!(valid_attrs("p", "dir=\"rtl\""));
        assert!(!valid_attrs("p", "dir=\"invalid\""));
        assert!(!valid_attrs("br", "dir=\"ltr\""));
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
        assert!(!valid_attrs("a", "href=\"https://a.test\" href=\"https://b.test\""));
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
    fn w20_validate_template_stdin_emits_error_message_parity() {
        let missing = validate_template_value(br#"{"name":"Hi"}"#).unwrap();
        assert_eq!(missing["success"], false);
        assert_eq!(missing["error"]["code"], "template_fields");
        assert_eq!(
            missing["error"]["message"],
            "Enter a template name and keep the formatted message under 100,000 characters."
        );

        let blank_name =
            validate_template_value(br#"{"name":"  ","subject":"S","htmlBody":"<p>Hi</p>"}"#)
                .unwrap();
        assert_eq!(blank_name["success"], false);
        assert_eq!(blank_name["error"]["code"], "template_fields");
        assert_eq!(
            blank_name["error"]["message"],
            "Enter a template name and keep the formatted message under 100,000 characters."
        );

        let bad_markup = validate_template_value(
            br#"{"name":"Bad","subject":"S","htmlBody":"<a href=\"https://trusted@evil.test\">X</a>"}"#,
        )
        .unwrap();
        assert_eq!(bad_markup["success"], false);
        assert_eq!(bad_markup["error"]["code"], "template_markup");
        assert_eq!(
            bad_markup["error"]["message"],
            "Remove unsupported formatting and try saving again."
        );

        let ok_res =
            validate_template_value(br#"{"name":"Good","subject":"S","htmlBody":"<p>Hi</p>"}"#)
                .unwrap();
        assert_eq!(ok_res["success"], true);
        assert_eq!(ok_res["data"], true);
    }
}
