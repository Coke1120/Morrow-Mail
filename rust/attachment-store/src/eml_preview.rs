use std::borrow::Cow;
use std::collections::HashMap;

use base64::{
    engine::general_purpose::{STANDARD as B64_STD, STANDARD_NO_PAD as B64_STD_NO_PAD},
    Engine,
};
use serde_json::{json, Value};

use crate::{js, Error};

pub const MAX_BYTES: usize = 4 * 1024 * 1024;
pub const BODY_CHARS: usize = 256 * 1024;
pub const MAX_ATTACHMENTS: usize = 256;
const MAX_BOUNDARY: usize = 200;
const MAX_PARTS: usize = 128;
const MAX_DEPTH: usize = 8;

const fn invalid() -> Error {
    Error::new(
        "invalid-message-preview",
        "This attachment could not be read as an email message.",
    )
}

pub const fn too_large() -> Error {
    Error::new(
        "too-large",
        "This attached message exceeds the 4 MiB preview limit. Save it to keep the original.",
    )
}

/// Mirrors `shared/attached-message-preview.js`: matches `message/rfc822` or `.eml` filenames.
pub fn matches(file: &Value) -> bool {
    let mime = file
        .get("mimeType")
        .or_else(|| file.get("contentType"))
        .map(js::string_or_empty)
        .unwrap_or_default();
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime == "message/rfc822" {
        return true;
    }
    let name = file
        .get("filename")
        .or_else(|| file.get("name"))
        .map(js::string_or_empty)
        .unwrap_or_default();
    name.trim_end().to_ascii_lowercase().ends_with(".eml")
}

pub fn parse(raw: &[u8]) -> Result<Value, Error> {
    if raw.len() > MAX_BYTES {
        return Err(too_large());
    }
    let header_slice = &raw[..raw.len().min(BODY_CHARS)];
    let (head_bytes, _) = split_header_body(header_slice).ok_or_else(invalid)?;
    let head_text = decode_header_bytes(head_bytes);
    if !has_primary_mail_header(&head_text) {
        return Err(invalid());
    }
    let (_, full_body) = split_header_body(raw).ok_or_else(invalid)?;
    let top_headers = parse_headers(&head_text);

    let (top_ct, top_params) = parse_header_params(
        top_headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or(""),
    );
    if top_ct.starts_with("multipart/") {
        let boundary = top_params.get("boundary").map(String::as_str).unwrap_or("");
        if boundary.is_empty()
            || boundary.len() > MAX_BOUNDARY
            || !has_closing_boundary(raw, boundary)
        {
            return Err(invalid());
        }
    }

    let mut collector = PreviewCollector::default();
    collect_part(&top_headers, full_body, 0, "text/plain", &mut collector)?;

    let from = clip_chars(
        &decode_rfc2047(top_headers.get("from").map(String::as_str).unwrap_or("")),
        1024,
    );
    let subject = clip_chars(
        &decode_rfc2047(top_headers.get("subject").map(String::as_str).unwrap_or("")),
        1024,
    );
    let date = top_headers
        .get("date")
        .and_then(|raw_date| parse_rfc2822_date_to_iso(raw_date));

    let html_over = collector.html.chars().count() > BODY_CHARS;
    let text_over = collector.text.chars().count() > BODY_CHARS;
    let html_body = if html_over {
        String::new()
    } else {
        collector.html
    };
    let text_body = clip_chars(&collector.text, BODY_CHARS);

    Ok(json!({
        "from": from,
        "subject": subject,
        "date": date,
        "htmlBody": html_body,
        "textBody": text_body,
        "files": collector.files,
        "truncated": html_over || text_over || collector.truncated,
    }))
}

#[derive(Default)]
struct PreviewCollector {
    html: String,
    text: String,
    files: Vec<String>,
    truncated: bool,
    parts_visited: usize,
    #[cfg(test)]
    decoded_body_parts: usize,
}

fn fallback_attachment_name(ct: &str) -> String {
    match ct {
        "message/rfc822" => "message.eml",
        "application/pdf" => "attachment.pdf",
        "application/zip" | "application/x-zip-compressed" => "attachment.zip",
        "image/png" => "image.png",
        "image/jpeg" => "image.jpg",
        "image/gif" => "image.gif",
        "image/webp" => "image.webp",
        "text/calendar" => "invite.ics",
        "text/csv" => "attachment.csv",
        _ => "Unnamed attachment",
    }
    .to_string()
}

fn collect_part(
    headers: &HashMap<String, String>,
    body: &[u8],
    depth: usize,
    default_ct: &str,
    out: &mut PreviewCollector,
) -> Result<(), Error> {
    if depth > MAX_DEPTH || out.parts_visited >= MAX_PARTS {
        out.truncated = true;
        return Ok(());
    }
    out.parts_visited += 1;

    let (ct_raw, ct_params) = parse_header_params(
        headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or(default_ct),
    );
    let ct = if ct_raw.is_empty() {
        default_ct
    } else {
        ct_raw.as_str()
    };

    if ct.starts_with("multipart/") {
        if let Some(boundary) = ct_params
            .get("boundary")
            .filter(|b| !b.is_empty() && b.len() <= MAX_BOUNDARY)
        {
            let child_default_ct = if ct == "multipart/digest" {
                "message/rfc822"
            } else {
                "text/plain"
            };
            for part_bytes in split_multipart(body, boundary) {
                if let Some((part_head_bytes, part_body)) = split_header_body(part_bytes) {
                    let part_head = decode_header_bytes(part_head_bytes);
                    let part_headers = parse_headers(&part_head);
                    collect_part(&part_headers, part_body, depth + 1, child_default_ct, out)?;
                }
            }
            return Ok(());
        }
        if depth == 0 {
            return Err(invalid());
        }
        return Ok(());
    }

    let (disp_raw, disp_params) = parse_header_params(
        headers
            .get("content-disposition")
            .map(String::as_str)
            .unwrap_or(""),
    );
    let has_content_id = headers
        .get("content-id")
        .is_some_and(|value| !value.trim().is_empty());
    let filename = extract_param_name(&disp_params, "filename")
        .or_else(|| extract_param_name(&ct_params, "name"))
        .filter(|s| !s.is_empty());

    let is_inline_cid_image =
        has_content_id && disp_raw != "attachment" && ct.starts_with("image/");
    let is_inline_related = (disp_raw == "inline" && has_content_id) || is_inline_cid_image;
    let is_nested_rfc822 = depth > 0 && ct == "message/rfc822";
    let is_non_body_part = !matches!(ct, "text/plain" | "text/html") && !is_inline_related;
    let is_attachment = disp_raw == "attachment"
        || is_nested_rfc822
        || (filename.is_some() && !is_inline_related)
        || is_non_body_part;

    if is_attachment {
        if out.files.len() < MAX_ATTACHMENTS {
            let name = filename.unwrap_or_else(|| fallback_attachment_name(ct));
            out.files.push(clip_chars(&name, 512));
        } else {
            out.truncated = true;
        }
        return Ok(());
    }

    if ct == "text/html" || ct == "text/plain" {
        if (ct == "text/html" && !out.html.is_empty())
            || (ct == "text/plain" && !out.text.is_empty())
        {
            return Ok(());
        }
        #[cfg(test)]
        {
            out.decoded_body_parts += 1;
        }
        let cte = headers
            .get("content-transfer-encoding")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let decoded = decode_transfer_encoding(body, &cte);
        let text = decode_charset(&decoded, ct_params.get("charset").map(String::as_str));
        if ct == "text/html" {
            out.html = text;
        } else {
            out.text = text;
        }
    }
    Ok(())
}

fn split_header_body(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if let Some(rest) = bytes.strip_prefix(b"\r\n") {
        return Some((&[], rest));
    }
    if let Some(rest) = bytes.strip_prefix(b"\n") {
        return Some((&[], rest));
    }
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && &bytes[i..i + 2] == b"\n\n" {
            return Some((&bytes[..i], &bytes[i + 2..]));
        }
        if i + 2 < bytes.len() && &bytes[i..i + 3] == b"\n\r\n" {
            return Some((&bytes[..i], &bytes[i + 3..]));
        }
        if i + 3 < bytes.len() && &bytes[i..i + 4] == b"\r\n\r\n" {
            return Some((&bytes[..i], &bytes[i + 4..]));
        }
        i += 1;
    }
    None
}

fn has_primary_mail_header(head: &str) -> bool {
    head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        ["from:", "to:", "subject:", "date:", "message-id:"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    })
}

fn has_closing_boundary(raw: &[u8], boundary: &str) -> bool {
    let closing = format!("--{boundary}--");
    raw.split(|&b| b == b'\n')
        .any(|line| trim_boundary_line(line) == closing.as_bytes())
}

fn trim_boundary_line(line: &[u8]) -> &[u8] {
    let mut trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    while let Some((&last, rest)) = trimmed.split_last() {
        if matches!(last, b'\r' | b' ' | b'\t') {
            trimmed = rest;
        } else {
            break;
        }
    }
    trimmed
}

fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let delim = format!("--{boundary}");
    let close = format!("--{boundary}--");
    let mut parts = Vec::new();
    let mut offset = 0usize;
    let mut current_start: Option<usize> = None;

    for raw_line in body.split_inclusive(|&b| b == b'\n') {
        let next_offset = offset + raw_line.len();
        let trimmed = trim_boundary_line(raw_line);
        if trimmed == close.as_bytes() {
            if let Some(start) = current_start.take() {
                parts.push(trim_trailing_crlf(&body[start..offset]));
            }
            break;
        }
        if trimmed == delim.as_bytes() {
            if let Some(start) = current_start {
                parts.push(trim_trailing_crlf(&body[start..offset]));
            }
            current_start = Some(next_offset);
        }
        offset = next_offset;
    }
    // Preserve unclosed nested multipart tail parts when outer entity closes first.
    if let Some(start) = current_start {
        if start < body.len() {
            parts.push(trim_trailing_crlf(&body[start..]));
        }
    }
    parts
}

fn trim_trailing_crlf(slice: &[u8]) -> &[u8] {
    if let Some(s) = slice.strip_suffix(b"\r\n") {
        s
    } else if let Some(s) = slice.strip_suffix(b"\n") {
        s
    } else {
        slice
    }
}

fn parse_headers(head: &str) -> HashMap<String, String> {
    let mut unfolded = Vec::<String>::new();
    for raw_line in head.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with([' ', '\t']) {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(line.trim_start_matches([' ', '\t']));
            }
        } else if !line.is_empty() {
            unfolded.push(line.to_string());
        }
    }
    let mut map = HashMap::new();
    for entry in unfolded {
        if let Some((name, val)) = entry.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            map.entry(key).or_insert_with(|| val.trim().to_string());
        }
    }
    map
}

fn parse_header_params(raw: &str) -> (String, HashMap<String, String>) {
    let mut parts = split_header_semicolons(raw);
    let main = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let mut params = HashMap::new();
    for segment in parts {
        if let Some((k, v)) = segment.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            let val = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                &val[1..val.len() - 1]
            } else {
                val
            };
            params.insert(key, val.to_string());
        }
    }
    (main, params)
}

fn split_header_semicolons(raw: &str) -> std::vec::IntoIter<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            buf.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            buf.push(ch);
            continue;
        }
        if ch == ';' && !in_quotes {
            out.push(std::mem::take(&mut buf));
        } else {
            buf.push(ch);
        }
    }
    out.push(buf);
    out.into_iter()
}

fn decode_transfer_encoding(body: &[u8], cte: &str) -> Vec<u8> {
    match cte {
        "base64" => {
            let mut compact: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            match compact.len() % 4 {
                2 => compact.extend_from_slice(b"=="),
                3 => compact.push(b'='),
                _ => {}
            }
            B64_STD.decode(&compact).unwrap_or_else(|_| body.to_vec())
        }
        "quoted-printable" => decode_quoted_printable(body),
        _ => body.to_vec(),
    }
}

fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'=' {
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 2 < input.len() {
                if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn bytes_to_windows1252(bytes: &[u8]) -> String {
    const EXTENDED: [char; 32] = [
        '€', '\u{fffd}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{fffd}', 'Ž',
        '\u{fffd}', '\u{fffd}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ',
        '\u{fffd}', 'ž', 'Ÿ',
    ];
    bytes
        .iter()
        .map(|&byte| match byte {
            0x80..=0x9f => EXTENDED[(byte - 0x80) as usize],
            _ => char::from(byte),
        })
        .collect()
}

fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    let cs = charset.unwrap_or("utf-8").trim().to_ascii_lowercase();
    match cs.as_str() {
        "windows-1252" | "cp1252" | "windows_1252" | "x-cp1252" => bytes_to_windows1252(bytes),
        "iso-8859-1" | "latin1" | "latin-1" | "iso_8859-1" => bytes_to_latin1(bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn canonical_rfc2047_charset(charset: &str) -> String {
    let base = charset.split('*').next().unwrap_or(charset);
    match base.trim().to_ascii_lowercase().as_str() {
        "" | "utf-8" | "utf8" | "utf_8" => "utf-8".to_owned(),
        "us-ascii" | "ascii" => "us-ascii".to_owned(),
        "iso-8859-1" | "latin1" | "latin-1" | "iso_8859-1" => "iso-8859-1".to_owned(),
        "windows-1252" | "cp1252" | "windows_1252" | "x-cp1252" => "windows-1252".to_owned(),
        other => other.to_owned(),
    }
}

fn parse_rfc2047_word(input: &str) -> Option<(&str, Vec<u8>, &str)> {
    let after_start = input.strip_prefix("=?")?;
    let (charset, rest) = after_start.split_once('?')?;
    if charset.is_empty() || charset.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let (enc, rest) = rest.split_once('?')?;
    let transfer = match enc.as_bytes() {
        [b'B' | b'b'] => b'B',
        [b'Q' | b'q'] => b'Q',
        _ => return None,
    };
    let (payload, tail) = rest.split_once("?=")?;
    if payload.contains('?') || payload.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let bytes = if transfer == b'B' {
        if !payload
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        {
            return None;
        }
        if payload.contains('=') {
            B64_STD.decode(payload.as_bytes()).ok()?
        } else {
            B64_STD_NO_PAD.decode(payload.as_bytes()).ok()?
        }
    } else {
        let replaced: Vec<u8> = payload
            .bytes()
            .map(|b| if b == b'_' { b' ' } else { b })
            .collect();
        decode_quoted_printable(&replaced)
    };
    Some((charset, bytes, tail))
}

fn decode_rfc2047(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("=?") {
        let Some((cur_charset, mut bytes, mut tail)) = parse_rfc2047_word(&rest[start..]) else {
            out.push_str(&rest[..start + 2]);
            rest = &rest[start + 2..];
            continue;
        };
        out.push_str(&rest[..start]);
        let mut cur_key = canonical_rfc2047_charset(cur_charset);
        loop {
            let next = tail.trim_start_matches([' ', '\t', '\r', '\n']);
            if !next.starts_with("=?") {
                break;
            }
            let Some((next_charset, next_bytes, next_tail)) = parse_rfc2047_word(next) else {
                break;
            };
            let next_key = canonical_rfc2047_charset(next_charset);
            if next_key == cur_key {
                bytes.extend_from_slice(&next_bytes);
            } else {
                out.push_str(&decode_charset(&bytes, Some(&cur_key)));
                cur_key = next_key;
                bytes = next_bytes;
            }
            tail = next_tail;
        }
        out.push_str(&decode_charset(&bytes, Some(&cur_key)));
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn bytes_to_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn decode_header_bytes(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.split_inclusive(|&b| b == b'\n') {
        match std::str::from_utf8(chunk) {
            Ok(s) => out.push_str(s),
            Err(_) => out.push_str(&bytes_to_latin1(chunk)),
        }
    }
    Cow::Owned(out)
}

fn percent_decode_into(input: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
}

fn parse_rfc2231_ext_prefix(raw: &str) -> Option<(&str, &str)> {
    let (charset, rest) = raw.split_once('\'')?;
    let (_lang, value) = rest.split_once('\'')?;
    Some((charset, value))
}

fn decode_rfc2231_ext(charset: &str, chunks: &[(&[u8], bool)]) -> String {
    let total_len: usize = chunks.iter().map(|(bytes, _)| bytes.len()).sum();
    let mut raw_bytes = Vec::with_capacity(total_len);
    for &(chunk, is_pct_encoded) in chunks {
        if is_pct_encoded {
            percent_decode_into(chunk, &mut raw_bytes);
        } else {
            raw_bytes.extend_from_slice(chunk);
        }
    }
    let normalized = canonical_rfc2047_charset(charset);
    decode_charset(&raw_bytes, Some(&normalized))
}

fn extract_param_name(params: &HashMap<String, String>, base: &str) -> Option<String> {
    const MAX_CONTINUATIONS: usize = 1024;
    if let Some(raw) = params.get(&format!("{base}*")) {
        if let Some((charset, value)) = parse_rfc2231_ext_prefix(raw) {
            let decoded = decode_rfc2231_ext(charset, &[(value.as_bytes(), true)]);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    if let Some(first) = params.get(&format!("{base}*0*")) {
        if let Some((charset, first_val)) = parse_rfc2231_ext_prefix(first) {
            let mut chunks: Vec<(&[u8], bool)> = vec![(first_val.as_bytes(), true)];
            for idx in 1..MAX_CONTINUATIONS {
                if let Some(seg) = params.get(&format!("{base}*{idx}*")) {
                    chunks.push((seg.as_bytes(), true));
                } else if let Some(seg) = params.get(&format!("{base}*{idx}")) {
                    chunks.push((seg.as_bytes(), false));
                } else {
                    break;
                }
            }
            let decoded = decode_rfc2231_ext(charset, &chunks);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    if let Some(plain) = params.get(base) {
        let decoded = decode_rfc2047(plain);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }
    if let Some(first) = params.get(&format!("{base}*0")) {
        let mut combined = first.clone();
        for idx in 1..MAX_CONTINUATIONS {
            if let Some(seg) = params.get(&format!("{base}*{idx}")) {
                combined.push_str(seg);
            } else {
                break;
            }
        }
        let decoded = decode_rfc2047(&combined);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }
    None
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn strip_rfc2822_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    let mut escaped = false;
    for ch in input.chars() {
        if depth > 0 {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
        } else if ch == '(' {
            depth = 1;
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parses standard RFC 2822 / email dates or ISO-8601 dates to `YYYY-MM-DDTHH:MM:SS.000Z`.
/// Returns `None` on invalid dates rather than substituting the current time.
pub fn parse_rfc2822_date_to_iso(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip RFC 2822 parenthesized comments without discarding trailing timezone tokens.
    let stripped = strip_rfc2822_comments(trimmed);
    let clean = stripped.trim();
    // Strip optional weekday prefix "Mon,"
    let no_day = if let Some((prefix, rest)) = clean.split_once(',') {
        if prefix.trim().len() <= 9 && prefix.trim().chars().all(|c| c.is_ascii_alphabetic()) {
            rest.trim()
        } else {
            clean
        }
    } else {
        clean
    };
    let tokens: Vec<&str> = no_day.split_whitespace().collect();
    if tokens.len() < 4 {
        return None;
    }
    let day: u32 = tokens[0].parse().ok()?;
    let month: u32 = match tokens[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year_raw: i64 = tokens[2].parse().ok()?;
    let year: i64 = if tokens[2].len() <= 2 {
        if year_raw < 50 {
            2000 + year_raw
        } else {
            1900 + year_raw
        }
    } else {
        year_raw
    };
    if !(1900..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)?
    {
        return None;
    }
    let time_parts: Vec<&str> = tokens[3].split(':').collect();
    if time_parts.len() < 2 || time_parts.len() > 3 {
        return None;
    }
    let hour: u32 = time_parts[0].parse().ok()?;
    let minute: u32 = time_parts[1].parse().ok()?;
    let second: u32 = if time_parts.len() == 3 {
        time_parts[2].parse().ok()?
    } else {
        0
    };
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let sec_clamped = second.min(59);

    let tz_offset_secs: i64 = if let Some(&tz) = tokens.get(4) {
        parse_tz_offset(tz)?
    } else {
        0
    };

    let days = days_from_civil(year, month, day)?;
    let unix_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(sec_clamped))?
        .checked_sub(tz_offset_secs)?;
    Some(format_unix_iso(unix_secs))
}

fn parse_tz_offset(tz: &str) -> Option<i64> {
    let bytes = tz.as_bytes();
    if bytes.len() == 5
        && (bytes[0] == b'+' || bytes[0] == b'-')
        && bytes[1..].iter().all(u8::is_ascii_digit)
    {
        let sign = if bytes[0] == b'-' { -1 } else { 1 };
        let hh: i64 = tz.get(1..3)?.parse().ok()?;
        let mm: i64 = tz.get(3..5)?.parse().ok()?;
        if hh > 23 || mm > 59 {
            return None;
        }
        return Some(sign * (hh * 3600 + mm * 60));
    }
    match tz.to_ascii_uppercase().as_str() {
        "UTC" | "UT" | "GMT" | "Z" => Some(0),
        "EST" | "CDT" => Some(-5 * 3600),
        "EDT" => Some(-4 * 3600),
        "CST" | "MDT" => Some(-6 * 3600),
        "MST" | "PDT" => Some(-7 * 3600),
        "PST" => Some(-8 * 3600),
        _ => None,
    }
}

pub(crate) fn days_in_month(year: i64, month: u32) -> Option<u32> {
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    Some(match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    })
}

pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m)? {
        return None;
    }
    let y = y.checked_sub(i64::from(m <= 2))?;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn format_unix_iso(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.000Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_marks_truncation_only_when_parts_are_omitted() {
        let mut raw = String::from(
            "From: sender@example.invalid\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/plain\r\n\r\nBody\r\n",
        );
        for index in 0..127 {
            raw.push_str(&format!(
                "--b\r\nContent-Type: text/csv\r\n\
                 Content-Disposition: attachment; filename=file-{index}.csv\r\n\r\nX\r\n"
            ));
            if index >= 125 {
                let preview = parse(format!("{raw}--b--\r\n").as_bytes()).unwrap();
                let files = preview["files"].as_array().unwrap();
                assert_eq!(files.len(), 126);
                assert_eq!(files.last().unwrap(), "file-125.csv");
                assert_eq!(preview["truncated"], index == 126);
            }
        }
    }

    #[test]
    fn w1b_parse_tz_offset_handles_non_ascii_without_panic() {
        assert_eq!(parse_tz_offset("+1\u{e9}0"), None);
        assert_eq!(parse_tz_offset("+1\u{80}0"), None);
        assert_eq!(parse_tz_offset("+12\u{e9}0"), None);
        assert_eq!(parse_tz_offset("+0800"), Some(8 * 3600));
        assert_eq!(
            parse_rfc2822_date_to_iso("Tue, 08 Dec 2026 10:00:00 +1\u{e9}0"),
            None
        );
        let eml = b"From: a@b.test\r\nDate: Tue, 08 Dec 2026 10:00:00 +1\xe90\r\n\r\nhi";
        let parsed = parse(eml).unwrap();
        assert!(parsed["date"].is_null());
    }

    #[test]
    fn r10_days_from_civil_and_rfc2822_reject_overflow() {
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil((i64::MAX / 400) * 400, 1, 1), None);
        assert_eq!(
            parse_rfc2822_date_to_iso("Thu, 01 Jan 999999999999999 00:00:00 +0000"),
            None
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Tue, 08 Dec 2026 10:00:00 +0000"),
            Some("2026-12-08T10:00:00.000Z".to_owned())
        );
    }

    #[test]
    fn r11_split_multipart_handles_trailing_lwsp_and_unclosed_nested_multipart() {
        let eml = concat!(
            "From: a@b.test\r\n",
            "Subject: Nested\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n",
            "--outer  \t\r\n",
            "Content-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n",
            "--inner\t \r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Plain line\r\n",
            "--inner  \r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>Tail HTML</p>\r\n",
            "--outer\t \r\n",
            "Content-Type: multipart/mixed; boundary=\"closed\"\r\n\r\n",
            "--closed \r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"once.pdf\"\r\n\r\n",
            "PDF\r\n",
            "--closed--\t\r\n",
            "--outer--\t \r\n"
        );
        let parsed = parse(eml.as_bytes()).unwrap();
        assert_eq!(parsed["textBody"], "Plain line");
        assert_eq!(parsed["htmlBody"], "<p>Tail HTML</p>");
        assert_eq!(parsed["files"], json!(["once.pdf"]));

        let top_unclosed = concat!(
            "From: a@b.test\r\n",
            "Content-Type: multipart/mixed; boundary=\"open\"\r\n\r\n",
            "--open  \r\n",
            "Content-Type: text/plain\r\n\r\n",
            "hi\r\n"
        );
        assert!(parse(top_unclosed.as_bytes()).is_err());
    }

    #[test]
    fn r11_collects_unnamed_nested_message_rfc822_with_default_eml_name() {
        let eml = concat!(
            "From: a@b.test\r\n",
            "Subject: Forward\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "See attached\r\n",
            "--b1\r\n",
            "Content-Type: message/rfc822\r\n\r\n",
            "From: inner@b.test\r\nSubject: Inner 1\r\n\r\nHello\r\n",
            "--b1\r\n",
            "Content-Type: message/rfc822\r\n",
            "Content-Disposition: inline\r\n",
            "Content-ID: <fwd-inline>\r\n\r\n",
            "From: inner2@b.test\r\nSubject: Inner 2\r\n\r\nWorld\r\n",
            "--b1\r\n",
            "Content-Type: message/rfc822\r\n",
            "Content-Disposition: attachment\r\n\r\n",
            "From: inner3@b.test\r\nSubject: Inner 3\r\n\r\nBody3\r\n",
            "--b1\r\n",
            "Content-Type: message/rfc822; name=\"custom.eml\"\r\n\r\n",
            "From: inner4@b.test\r\nSubject: Inner 4\r\n\r\nBody4\r\n",
            "--b1\r\n",
            "Content-Type: image/png\r\n",
            "Content-Disposition: inline; filename=\"logo.png\"\r\n",
            "Content-ID: <cid-logo>\r\n\r\n",
            "PNG\r\n",
            "--b1--\r\n"
        );
        let parsed = parse(eml.as_bytes()).unwrap();
        assert_eq!(
            parsed["files"],
            json!(["message.eml", "message.eml", "message.eml", "custom.eml"])
        );
    }

    #[test]
    fn r11_decode_rfc2047_merges_split_utf8_and_preserves_literal_whitespace() {
        // Split 3-byte UTF-8 character '中' (E4 B8 AD) across two encoded-words (Q, B, and mixed)
        assert_eq!(decode_rfc2047("=?UTF-8?Q?=E4=B8?= =?UTF-8?Q?=AD?="), "中");
        assert_eq!(decode_rfc2047("=?utf-8?B?5Lg=?= =?UTF-8?B?rQ==?="), "中");
        assert_eq!(decode_rfc2047("=?utf8?B?5Lg=?=\r\n\t=?UTF-8?Q?=AD?="), "中");
        // Adjacent different charsets collapse whitespace cleanly
        assert_eq!(decode_rfc2047("=?UTF-8?Q?A?=   =?ISO-8859-1?Q?=E9?="), "Aé");
        // Preserves whitespace before/around literal or invalid '=?' and plain text
        assert_eq!(decode_rfc2047("   =?UTF-8?Q?Hi?="), "   Hi");
        assert_eq!(
            decode_rfc2047("=?UTF-8?Q?Hi?=   plain   =?UTF-8?Q?There?="),
            "Hi   plain   There"
        );
        assert_eq!(
            decode_rfc2047("=?UTF-8?Q?Hi?=   =?not valid?="),
            "Hi   =?not valid?="
        );
        assert_eq!(
            decode_rfc2047("=?UTF-8?Q?Hi?=   =?unclosed"),
            "Hi   =?unclosed"
        );
        assert_eq!(
            decode_rfc2047("=?UTF-8?Q?Hi?=   =?UTF-8?B?bad!?="),
            "Hi   =?UTF-8?B?bad!?="
        );
        assert_eq!(
            decode_rfc2047("prefix =?a b?Q?c?= =?UTF-8?Q?ok?="),
            "prefix =?a b?Q?c?= ok"
        );
        assert_eq!(
            decode_rfc2047("Check =?foo =?UTF-8?Q?ok?="),
            "Check =?foo ok"
        );
    }
    #[test]
    fn r13_rfc2231_filename_and_continuations_decode_safely() {
        let eml_only_ext = concat!(
            "From: a@b.test\r\n",
            "Subject: RFC 2231\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Body\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''%E5%A0%B1%E8%A1%A8.pdf\r\n\r\n",
            "PDF1\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"____.pdf\"; filename*=UTF-8''%E5%A0%B1%E8%A1%A82.pdf\r\n\r\n",
            "PDF2\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf; name=\"fallback.pdf\"; name*=utf-8'zh-TW'%E5%90%8D%E7%A8%B1.pdf\r\n\r\n",
            "PDF3\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename*1*=%B1%E8%A1%A8; filename*0*=UTF-8''%E5%A0; filename*2=\"-2026%20.pdf\"\r\n\r\n",
            "PDF4\r\n",
            "--b1\r\n",
            "Content-Type: text/plain\r\n",
            "Content-Disposition: attachment; filename*=iso-8859-1''caf%E9.txt\r\n\r\n",
            "TXT\r\n",
            "--b1--\r\n"
        );
        let parsed = parse(eml_only_ext.as_bytes()).unwrap();
        assert_eq!(
            parsed["files"],
            json!([
                "報表.pdf",
                "報表2.pdf",
                "名稱.pdf",
                "報表-2026%20.pdf",
                "café.txt"
            ])
        );

        // Negative/malformed RFC 2231 edge cases never panic and fall back safely
        let eml_malformed = concat!(
            "From: a@b.test\r\n",
            "Subject: Malformed RFC 2231\r\n",
            "Content-Type: multipart/mixed; boundary=\"b2\"\r\n\r\n",
            "--b2\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''bad%ZZ%\r\n\r\n",
            "A\r\n",
            "--b2\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''%FF%FE.bin\r\n\r\n",
            "B\r\n",
            "--b2\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename*=not-rfc2231; filename=\"safe.pdf\"\r\n\r\n",
            "C\r\n",
            "--b2--\r\n"
        );
        let malformed = parse(eml_malformed.as_bytes()).unwrap();
        assert_eq!(
            malformed["files"],
            json!(["bad%ZZ%", "\u{fffd}\u{fffd}.bin", "safe.pdf"])
        );
    }

    #[test]
    fn r13_raw_utf8_headers_and_mixed_latin1_fallback() {
        let raw_utf8 = concat!(
            "From: 寄件人 <sender@example.test>\r\n",
            "Subject: 測試郵件\r\n",
            "Content-Type: multipart/mixed; boundary=\"u1\"\r\n\r\n",
            "--u1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "內文\r\n",
            "--u1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"報表.pdf\"\r\n\r\n",
            "PDF\r\n",
            "--u1--\r\n"
        );
        let parsed = parse(raw_utf8.as_bytes()).unwrap();
        assert_eq!(parsed["from"], "寄件人 <sender@example.test>");
        assert_eq!(parsed["subject"], "測試郵件");
        assert_eq!(parsed["files"], json!(["報表.pdf"]));

        // Negative: invalid UTF-8 bytes fall back to Latin-1 cleanly without corrupting UTF-8 lines
        let mut mixed_raw = b"From: Jos\xe9 <j@example.test>\r\nSubject: ".to_vec();
        mixed_raw.extend_from_slice("測試郵件".as_bytes());
        mixed_raw.extend_from_slice(b"\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHi");
        let mixed = parse(&mixed_raw).unwrap();
        assert_eq!(mixed["from"], "José <j@example.test>");
        assert_eq!(mixed["subject"], "測試郵件");
    }

    #[test]
    fn r13_split_header_body_supports_lf_crlf_divider_and_rejects_missing_divider() {
        let mixed_eml = concat!(
            "From: a@b.test\n",
            "Subject: Mixed divider\n",
            "Content-Type: multipart/mixed; boundary=\"m1\"\n\r\n",
            "--m1\r\n",
            "Content-Type: text/plain; charset=utf-8\n\r\n",
            "Body text\r\n",
            "--m1\n",
            "Content-Type: application/pdf\n",
            "Content-Disposition: attachment; filename=\"doc.pdf\"\n\r\n",
            "PDF\n",
            "--m1--\n"
        );
        let parsed = parse(mixed_eml.as_bytes()).unwrap();
        assert_eq!(parsed["subject"], "Mixed divider");
        assert_eq!(parsed["textBody"], "Body text");
        assert_eq!(parsed["files"], json!(["doc.pdf"]));

        let no_divider = b"From: a@b.test\r\nSubject: No blank line\r\nBody";
        assert!(parse(no_divider).is_err());
    }

    #[test]
    fn r13_collect_part_text_attachments_nested_missing_boundary_and_unpadded_base64() {
        let eml = concat!(
            "From: a@b.test\r\n",
            "Subject: Edge cases\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n",
            "--outer\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "SGVsbG8\r\n",
            "--outer\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Disposition: inline; filename=\"notes.txt\"\r\n\r\n",
            "Notes content\r\n",
            "--outer\r\n",
            "Content-Type: text/html; name=\"clip.html\"\r\n\r\n",
            "<p>Clip</p>\r\n",
            "--outer\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Disposition: inline; filename=\"inline.txt\"\r\n",
            "Content-ID: <cid-inline-txt>\r\n\r\n",
            "Inline cid text\r\n",
            "--outer\r\n",
            "Content-Type: multipart/alternative\r\n\r\n",
            "Ignored nested multipart without boundary\r\n",
            "--outer\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename=\"a.bin\"\r\n\r\n",
            "BIN\r\n",
            "--outer--\r\n"
        );
        let parsed = parse(eml.as_bytes()).unwrap();
        assert_eq!(parsed["textBody"], "Hello");
        assert_eq!(parsed["files"], json!(["notes.txt", "clip.html", "a.bin"]));

        // Unpadded 2-char mod-4 base64 ("YQ" -> "a") and invalid base64 fallback
        assert_eq!(decode_transfer_encoding(b"YQ", "base64"), b"a");
        assert_eq!(decode_transfer_encoding(b"A", "base64"), b"A");
        assert_eq!(decode_transfer_encoding(b"bad!b64", "base64"), b"bad!b64");

        // Negative: top-level multipart missing boundary must still fail
        let top_missing_boundary = b"From: a@b.test
Content-Type: multipart/mixed

Body";
        assert!(parse(top_missing_boundary).is_err());
    }

    #[test]
    fn r18_w2a_headerless_multipart_parts_preserve_body_and_prevent_header_spoof() {
        let single_crlf = concat!(
            "From: a@b.test\r\n",
            "Subject: Headerless single\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "\r\n",
            "Hello from headerless part\r\n",
            "--b1--\r\n"
        );
        let parsed_single = parse(single_crlf.as_bytes()).unwrap();
        assert_eq!(parsed_single["textBody"], "Hello from headerless part");
        assert_eq!(parsed_single["files"], json!([]));

        let single_lf = concat!(
            "From: a@b.test\n",
            "Subject: Headerless LF\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\n\n",
            "--b1\n",
            "\n",
            "LF headerless body\n",
            "--b1--\n"
        );
        let parsed_lf = parse(single_lf.as_bytes()).unwrap();
        assert_eq!(parsed_lf["textBody"], "LF headerless body");

        let multi_para = concat!(
            "From: a@b.test\r\n",
            "Subject: Headerless multi\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "\r\n",
            "First paragraph kept\r\n",
            "\r\n",
            "Second paragraph kept\r\n",
            "--b1--\r\n"
        );
        let parsed_multi = parse(multi_para.as_bytes()).unwrap();
        assert_eq!(
            parsed_multi["textBody"],
            "First paragraph kept\r\n\r\nSecond paragraph kept"
        );

        let spoof_body = concat!(
            "From: a@b.test\r\n",
            "Subject: Headerless spoof\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "\r\n",
            "Content-Disposition: attachment; filename=\"spoofed.pdf\"\r\n",
            "\r\n",
            "Actual body text\r\n",
            "--b1--\r\n"
        );
        let parsed_spoof = parse(spoof_body.as_bytes()).unwrap();
        assert_eq!(parsed_spoof["files"], json!([]));
        assert_eq!(
            parsed_spoof["textBody"],
            "Content-Disposition: attachment; filename=\"spoofed.pdf\"\r\n\r\nActual body text"
        );

        // Negative: top-level message starting with blank line still fails (missing primary mail header)
        let top_blank = b"\r\nFrom: a@b.test\r\nSubject: Hi\r\n\r\nBody";
        assert!(parse(top_blank).is_err());
    }

    #[test]
    fn r18_w2a_inline_cid_images_and_unnamed_non_text_attachments() {
        let eml = concat!(
            "From: a@b.test\r\n",
            "Subject: CID and unnamed\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Main body\r\n",
            "--b1\r\n",
            "Content-Type: image/png; name=\"logo.png\"\r\n",
            "Content-ID: <logo@example.com>\r\n\r\n",
            "INLINEPNG\r\n",
            "--b1\r\n",
            "Content-Type: image/png\r\n",
            "Content-Disposition: attachment; filename=\"explicit.png\"\r\n",
            "Content-ID: <explicit@example.com>\r\n\r\n",
            "ATTACHPNG\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf\r\n\r\n",
            "%PDF-1.4\r\n",
            "--b1\r\n",
            "Content-Type: application/octet-stream\r\n\r\n",
            "RAWBIN\r\n",
            "--b1\r\n",
            "Content-Type: image/jpeg\r\n\r\n",
            "NO_CID_JPG\r\n",
            "--b1--\r\n"
        );
        let parsed = parse(eml.as_bytes()).unwrap();
        assert_eq!(parsed["textBody"], "Main body");
        assert_eq!(
            parsed["files"],
            json!([
                "explicit.png",
                "attachment.pdf",
                "Unnamed attachment",
                "image.jpg"
            ])
        );
    }

    #[test]
    fn r18_w2a_multipart_digest_defaults_children_to_message_rfc822() {
        let eml = concat!(
            "From: list@b.test\r\n",
            "Subject: Daily digest\r\n",
            "Content-Type: multipart/digest; boundary=\"d1\"\r\n\r\n",
            "--d1\r\n",
            "Content-Description: Message 1\r\n\r\n",
            "From: alice@b.test\r\nSubject: Inner 1\r\n\r\nHello 1\r\n",
            "--d1\r\n",
            "\r\n",
            "From: bob@b.test\r\nSubject: Inner 2\r\n\r\nHello 2\r\n",
            "--d1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Digest footer\r\n",
            "--d1--\r\n"
        );
        let parsed = parse(eml.as_bytes()).unwrap();
        assert_eq!(parsed["files"], json!(["message.eml", "message.eml"]));
        assert_eq!(parsed["textBody"], "Digest footer");
    }

    #[test]
    fn r18_w2a_windows1252_and_unpadded_rfc2047_b_words() {
        // Windows-1252 in RFC 2047 header, RFC 2231 filename, and body
        let eml = concat!(
            "From: a@b.test\r\n",
            "Subject: =?UTF-8?B?SGVsbG8?= =?windows-1252?Q?_Caf=E9_=80?= =?cp1252?Q?_=93ok=94?=\r\n",
            "Content-Type: multipart/mixed; boundary=\"w1\"\r\n\r\n",
            "--w1\r\n",
            "Content-Type: text/plain; charset=windows-1252\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
            "Price: =80100 Caf=E9 =97 done\r\n",
            "--w1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename*=windows-1252''caf%E9_%80.pdf\r\n\r\n",
            "PDF\r\n",
            "--w1--\r\n"
        );
        let parsed = parse(eml.as_bytes()).unwrap();
        assert_eq!(parsed["subject"], "Hello Café € “ok”");
        assert_eq!(parsed["textBody"], "Price: €100 Café — done");
        assert_eq!(parsed["files"], json!(["café_€.pdf"]));

        // Adjacent unpadded + padded B-words decode cleanly without bit leakage
        assert_eq!(decode_rfc2047("=?UTF-8?B?YWI?= =?UTF-8?B?Yw==?="), "abc");
        assert_eq!(decode_rfc2047("=?UTF-8?B?YQ?="), "a");
        assert_eq!(decode_rfc2047("=?utf-8?Q?=E4=B8?= =?utf_8?Q?=AD?="), "中");

        // Negative: B-words with whitespace, invalid chars, bad length or stray '=' stay literal
        assert_eq!(
            decode_rfc2047("=?UTF-8?B?SGVs bG8=?="),
            "=?UTF-8?B?SGVs bG8=?="
        );
        assert_eq!(
            decode_rfc2047("=?UTF-8?B?bad word?="),
            "=?UTF-8?B?bad word?="
        );
        assert_eq!(decode_rfc2047("=?UTF-8?B?A?="), "=?UTF-8?B?A?=");
        assert_eq!(decode_rfc2047("=?UTF-8?B?YQ=a?="), "=?UTF-8?B?YQ=a?=");
        assert_eq!(
            decode_rfc2047("=?UTF-8?B?bad!chars?="),
            "=?UTF-8?B?bad!chars?="
        );
    }

    #[test]
    fn r18_w2a_rfc2822_date_validates_calendar_days_and_leap_years() {
        // Invalid calendar dates must return None rather than rolling over
        assert_eq!(
            parse_rfc2822_date_to_iso("Sat, 31 Feb 2026 10:00:00 +0000"),
            None
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Sun, 29 Feb 2026 10:00:00 +0000"),
            None
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Thu, 29 Feb 1900 10:00:00 +0000"),
            None
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Fri, 31 Apr 2026 10:00:00 +0000"),
            None
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Fri, 00 Jan 2026 10:00:00 +0000"),
            None
        );
        assert_eq!(days_from_civil(2026, 2, 31), None);
        assert_eq!(days_from_civil(1900, 2, 29), None);

        // Valid leap-year & month-end dates continue to parse
        assert_eq!(
            parse_rfc2822_date_to_iso("Thu, 29 Feb 2024 10:00:00 +0000"),
            Some("2024-02-29T10:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Tue, 29 Feb 2000 10:00:00 +0000"),
            Some("2000-02-29T10:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Thu, 30 Apr 2026 10:00:00 +0000"),
            Some("2026-04-30T10:00:00.000Z".to_owned())
        );
    }

    #[test]
    fn rfc2822_date_strips_comments_without_dropping_timezone() {
        assert_eq!(
            parse_rfc2822_date_to_iso("Mon, 20 Dec 2026 12:00:00 (HKT) +0800"),
            Some("2026-12-20T04:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Mon, 20 Dec 2026 12:00:00(HKT)+0800"),
            Some("2026-12-20T04:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Mon, 20 Dec 2026 12:00:00 (outer (inner \\) text)) -0500"),
            Some("2026-12-20T17:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_iso("Mon, (note) 20 Dec 2026 12:00:00 +0800 (HKT)"),
            Some("2026-12-20T04:00:00.000Z".to_owned())
        );
    }

    #[test]
    fn w13_collect_part_skips_decoding_duplicate_body_parts() {
        let eml = concat!(
            "From: a@b.test\r\n",
            "Subject: Duplicate bodies\r\n",
            "Content-Type: multipart/mixed; boundary=\"dup\"\r\n\r\n",
            "--dup\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "First plain\r\n",
            "--dup\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "U2Vjb25kIHBsYWlu\r\n",
            "--dup\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>First html</p>\r\n",
            "--dup\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
            "<p>Second=20html</p>\r\n",
            "--dup--\r\n"
        );
        let (head_bytes, full_body) = split_header_body(eml.as_bytes()).unwrap();
        let top_headers = parse_headers(&decode_header_bytes(head_bytes));
        let mut collector = PreviewCollector::default();
        collect_part(&top_headers, full_body, 0, "text/plain", &mut collector).unwrap();
        assert_eq!(collector.text, "First plain");
        assert_eq!(collector.html, "<p>First html</p>");
        assert_eq!(
            collector.decoded_body_parts, 2,
            "duplicate text/plain and text/html parts must skip transfer/charset decode"
        );

        // Empty first part still falls back to second non-empty part
        let empty_first = concat!(
            "From: a@b.test\r\n",
            "Subject: Empty first\r\n",
            "Content-Type: multipart/mixed; boundary=\"ef\"\r\n\r\n",
            "--ef\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "\r\n",
            "--ef\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Fallback plain\r\n",
            "--ef--\r\n"
        );
        let parsed_fallback = parse(empty_first.as_bytes()).unwrap();
        assert_eq!(parsed_fallback["textBody"], "Fallback plain");
    }
}
