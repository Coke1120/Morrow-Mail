//! Delivery-status evidence from a complete, unencoded multipart/report.
use crate::{dot_atom, header_name, horizontal, js_whitespace, valid_domain, HEADER_LIMIT};
use mailparse::{addrparse, MailAddr};
use regex::Regex;
use serde::Serialize;
use std::{collections::HashMap, sync::LazyLock};

type Fields = HashMap<String, Vec<String>>;

static PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^[ \t]*([A-Za-z0-9_-]+)[ \t]*=[ \t]*(?:"([^"]*)"|([^ \t"]+))[ \t]*$"#).unwrap()
});
static REPORTING_MTA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]+[ \t]*;[ \t]*").unwrap());

/// Evidence extracted from the report. A valid report alone cannot link it to a sent message.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Report {
    Partial {
        kind: &'static str,
        partial: bool,
    },
    Delayed {
        kind: &'static str,
        delayed: bool,
        notified: String,
    },
    Failed {
        kind: &'static str,
        id: String,
        failed: String,
        notified: String,
    },
    Unclassified {
        kind: &'static str,
    },
}

pub fn mailbox(value: &str) -> bool {
    value.len() <= 254
        && value
            .split_once('@')
            .is_some_and(|(local, host)| local.len() <= 64 && dot_atom(local) && valid_domain(host))
}

pub fn message_id(value: &str) -> bool {
    value.len() <= 998
        && value
            .strip_prefix('<')
            .and_then(|v| v.strip_suffix('>'))
            .and_then(|v| v.split_once('@'))
            .is_some_and(|(local, host)| dot_atom(local) && dot_atom(host))
}

fn parse_fields(text: &str) -> Option<Fields> {
    let mut fields = Fields::new();
    let mut current: Option<String> = None;
    for line in text.split('\n') {
        if line.chars().any(|c| matches!(c, '\0'..='\x08' | '\x0a'..='\x1f' | '\x7f'..='\u{9f}' | '\u{2028}' | '\u{2029}')) {
            return None;
        }
        if line.starts_with([' ', '\t']) {
            if let Some(value) = current
                .as_ref()
                .and_then(|key| fields.get_mut(key))
                .and_then(|values| values.last_mut())
            {
                value.push(' ');
                value.push_str(horizontal(line));
                continue;
            }
        }
        let (name, value) = line.split_once(':')?;
        if !header_name(name) {
            return None;
        }
        let key = name.to_ascii_lowercase();
        fields.entry(key.clone()).or_default().push(value.into());
        current = Some(key);
    }
    Some(fields)
}

fn one<'a>(fields: &'a Fields, key: &str) -> &'a str {
    match fields.get(key).map(Vec::as_slice) {
        Some([value]) => horizontal(value),
        _ => "",
    }
}

struct Block<'a> {
    fields: Fields,
    body: &'a [u8],
}

fn header_block(bytes: &[u8], headers_only: bool) -> Option<Block<'_>> {
    let prefix = &bytes[..bytes.len().min(HEADER_LIMIT + 4)];
    let end = prefix.iter().enumerate().find_map(|(i, &byte)| {
        let rest = &prefix[i..];
        if byte == b'\r' {
            if rest.starts_with(b"\r\n\r\n") {
                Some((i, 4))
            } else if rest.starts_with(b"\r\n\n") {
                Some((i, 3))
            } else {
                None
            }
        } else if byte == b'\n' {
            if rest.starts_with(b"\n\r\n") {
                Some((i, 3))
            } else if rest.starts_with(b"\n\n") {
                Some((i, 2))
            } else {
                None
            }
        } else {
            None
        }
    });
    let (end, separator) = match end {
        Some((i, n)) if i <= HEADER_LIMIT => (i, n),
        None if headers_only && bytes.len() <= HEADER_LIMIT => (bytes.len(), 0),
        _ => return None,
    };
    let text = String::from_utf8_lossy(&bytes[..end]).replace("\r\n", "\n");
    Some(Block {
        fields: parse_fields(text.trim_end_matches('\n'))?,
        body: &bytes[end + separator..],
    })
}

fn part_block(bytes: &[u8]) -> Option<Block<'_>> {
    if bytes.is_empty() {
        return Some(Block {
            fields: Fields::new(),
            body: b"",
        });
    }
    if let Some(body) = bytes.strip_prefix(b"\r\n") {
        return Some(Block {
            fields: Fields::new(),
            body,
        });
    }
    if let Some(body) = bytes.strip_prefix(b"\n") {
        return Some(Block {
            fields: Fields::new(),
            body,
        });
    }
    header_block(bytes, false)
}

fn report_boundary(fields: &Fields) -> Option<&str> {
    let content_type = one(fields, "content-type");
    let content_type = content_type.strip_suffix(';').unwrap_or(content_type);
    let mut parts = content_type.split(';');
    if !parts
        .next()?
        .trim_end_matches([' ', '\t'])
        .eq_ignore_ascii_case("multipart/report")
    {
        return None;
    }
    let mut params = HashMap::new();
    for param in parts {
        let captures = PARAMETER.captures(param)?;
        let key = captures.get(1)?.as_str().to_ascii_lowercase();
        let value = captures.get(2).or_else(|| captures.get(3))?.as_str();
        if params.insert(key, value).is_some() {
            return None;
        }
    }
    let boundary = *params.get("boundary")?;
    (params
        .get("report-type")?
        .eq_ignore_ascii_case("delivery-status")
        && (1..=70).contains(&boundary.len())
        && !boundary.ends_with(' ')
        && boundary
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"'()+_,./:=? -".contains(&b)))
    .then_some(boundary)
}

fn direct_parts<'a>(body: &'a [u8], boundary: &str) -> Option<Vec<Block<'a>>> {
    let mut parts = Vec::new();
    let mut start = None;
    let mut offset = 0;
    let delimiter = format!("--{boundary}");
    for wire_line in body.split_inclusive(|&b| b == b'\n') {
        let line = wire_line
            .strip_suffix(b"\n")
            .map_or(wire_line, |line| line.strip_suffix(b"\r").unwrap_or(line));
        let end = offset;
        offset += wire_line.len();
        let Some(rest) = line.strip_prefix(delimiter.as_bytes()) else {
            continue;
        };
        let closing = rest.starts_with(b"--");
        let padding = if closing { &rest[2..] } else { rest };
        if !padding.iter().all(|&c| c == b' ' || c == b'\t') {
            continue;
        }
        if let Some(begin) = start {
            if begin != end {
                let part = body.get(begin..end)?.strip_suffix(b"\n")?;
                parts.push(part_block(part.strip_suffix(b"\r").unwrap_or(part))?);
            }
        }
        if closing {
            return (parts.len() >= 2).then_some(parts);
        }
        if parts.len() == 3 {
            return None;
        }
        start = Some(offset);
    }
    None
}

fn mime_type(fields: &Fields) -> String {
    if !fields.contains_key("content-type") {
        return "text/plain".into();
    }
    one(fields, "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim_matches(js_whitespace)
        .to_ascii_lowercase()
}

fn unencoded(fields: &Fields) -> bool {
    !fields.contains_key("content-transfer-encoding")
        || matches!(
            one(fields, "content-transfer-encoding")
                .to_ascii_lowercase()
                .as_str(),
            "7bit" | "8bit" | "binary"
        )
}

enum Outcome {
    Delayed,
    Failed(String),
}

fn recipient_status(bytes: &[u8]) -> Option<Outcome> {
    if bytes.len() > HEADER_LIMIT {
        return None;
    }
    let text = String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    let mut block_slices = Vec::new();
    let mut start: Option<usize> = None;
    let mut offset = 0;
    for line in text.split('\n') {
        let end = offset + line.len();
        if line.is_empty() {
            if let Some(begin) = start.take() {
                block_slices.push(&text[begin..offset - 1]);
            }
        } else if start.is_none() {
            start = Some(offset);
        }
        offset = end + 1;
    }
    if let Some(begin) = start {
        block_slices.push(&text[begin..]);
    }
    let mut blocks = block_slices.into_iter();
    let report = parse_fields(blocks.next()?)?;
    let recipient = parse_fields(blocks.next()?)?;
    let mta = one(&report, "reporting-mta");
    let prefix = REPORTING_MTA.find(mta)?;
    if blocks.next().is_some()
        || !mta[prefix.end()..]
            .trim_start_matches([' ', '\t'])
            .chars()
            .next()
            .is_some_and(|c| !js_whitespace(c))
        || ["action", "status", "final-recipient", "original-recipient"]
            .iter()
            .any(|key| report.contains_key(*key))
        || recipient.contains_key("reporting-mta")
    {
        return None;
    }
    let address = |key| {
        let (kind, addr) = one(&recipient, key).split_once(';')?;
        let addr = addr.trim_start_matches([' ', '\t']);
        (kind
            .trim_end_matches([' ', '\t'])
            .eq_ignore_ascii_case("rfc822")
            && mailbox(addr))
        .then_some(addr)
    };
    let failed = address("final-recipient")?;
    if recipient.contains_key("original-recipient")
        && !address("original-recipient")?.eq_ignore_ascii_case(failed)
    {
        return None;
    }
    let status = one(&recipient, "status");
    let action = one(&recipient, "action");
    if action.eq_ignore_ascii_case("delayed") {
        let (a, b) = status.strip_prefix("4.")?.split_once('.')?;
        return [a, b]
            .iter()
            .all(|part| (1..=3).contains(&part.len()) && part.bytes().all(|c| c.is_ascii_digit()))
            .then_some(Outcome::Delayed);
    }
    (action.eq_ignore_ascii_case("failed") && status == "5.1.1")
        .then(|| Outcome::Failed(failed.into()))
}

fn classified(bytes: &[u8]) -> Option<Report> {
    let head = header_block(bytes, false)?;
    let boundary = report_boundary(&head.fields)?;
    if !unencoded(&head.fields) {
        return None;
    }
    let parts = direct_parts(head.body, boundary)?;
    let [explanation, status, rest @ ..] = parts.as_slice() else {
        return None;
    };
    if !matches!(
        mime_type(&explanation.fields).as_str(),
        "text/plain" | "text/html" | "multipart/alternative"
    ) || mime_type(&status.fields) != "message/delivery-status"
        || !unencoded(&status.fields)
    {
        return None;
    }
    let outcome = recipient_status(status.body)?;
    let addresses = addrparse(one(&head.fields, "to")).ok()?;
    let [MailAddr::Single(recipient)] = addresses.as_slice() else {
        return None;
    };
    if !mailbox(&recipient.addr) {
        return None;
    }
    let kind = "report";
    let notified = recipient.addr.clone();
    let Outcome::Failed(failed) = outcome else {
        return Some(Report::Delayed {
            kind,
            delayed: true,
            notified,
        });
    };
    let returned = rest.first()?;
    if !unencoded(&returned.fields) {
        return None;
    }
    let returned_type = mime_type(&returned.fields);
    let headers_only = returned_type == "text/rfc822-headers";
    if !headers_only && returned_type != "message/rfc822" {
        return None;
    }
    let original = header_block(returned.body, headers_only)?;
    if headers_only
        && original
            .body
            .iter()
            .any(|&b| !matches!(b, b'\r' | b'\n' | b' ' | b'\t'))
    {
        return None;
    }
    let id = one(&original.fields, "message-id");
    message_id(id).then(|| Report::Failed {
        kind,
        id: id.into(),
        failed,
        notified,
    })
}

pub fn from_report(bytes: &[u8], complete: bool) -> Report {
    if !complete {
        return Report::Partial {
            kind: "report",
            partial: true,
        };
    }
    classified(bytes).unwrap_or(Report::Unclassified { kind: "report" })
}
