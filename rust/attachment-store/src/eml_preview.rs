use std::collections::HashMap;

use base64::{engine::general_purpose::STANDARD as B64_STD, Engine};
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
    let head_latin1 = bytes_to_latin1(head_bytes);
    if !has_primary_mail_header(&head_latin1) {
        return Err(invalid());
    }
    let (_, full_body) = split_header_body(raw).ok_or_else(invalid)?;
    let top_headers = parse_headers(&head_latin1);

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
    collect_part(&top_headers, full_body, 0, &mut collector)?;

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
    let files_over = collector.total_attachments > MAX_ATTACHMENTS;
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
        "truncated": html_over || text_over || files_over,
    }))
}

#[derive(Default)]
struct PreviewCollector {
    html: String,
    text: String,
    files: Vec<String>,
    total_attachments: usize,
    parts_visited: usize,
}

fn collect_part(
    headers: &HashMap<String, String>,
    body: &[u8],
    depth: usize,
    out: &mut PreviewCollector,
) -> Result<(), Error> {
    if depth > MAX_DEPTH || out.parts_visited >= MAX_PARTS {
        return Ok(());
    }
    out.parts_visited += 1;

    let (ct_raw, ct_params) = parse_header_params(
        headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("text/plain"),
    );
    let ct = if ct_raw.is_empty() {
        "text/plain"
    } else {
        ct_raw.as_str()
    };

    if ct.starts_with("multipart/") {
        if let Some(boundary) = ct_params
            .get("boundary")
            .filter(|b| !b.is_empty() && b.len() <= MAX_BOUNDARY)
        {
            for part_bytes in split_multipart(body, boundary) {
                if let Some((part_head_bytes, part_body)) = split_header_body(part_bytes) {
                    let part_headers = parse_headers(&bytes_to_latin1(part_head_bytes));
                    collect_part(&part_headers, part_body, depth + 1, out)?;
                }
            }
            return Ok(());
        }
        return Err(invalid());
    }

    let (disp_raw, disp_params) = parse_header_params(
        headers
            .get("content-disposition")
            .map(String::as_str)
            .unwrap_or(""),
    );
    let has_content_id = headers.contains_key("content-id");
    let filename = disp_params
        .get("filename")
        .or_else(|| ct_params.get("name"))
        .map(|s| decode_rfc2047(s))
        .filter(|s| !s.is_empty());

    let is_inline_related = disp_raw == "inline" && has_content_id;
    let is_attachment = disp_raw == "attachment"
        || (filename.is_some() && !is_inline_related && !matches!(ct, "text/plain" | "text/html"));

    if is_attachment {
        out.total_attachments += 1;
        if out.files.len() < MAX_ATTACHMENTS {
            let name = filename.unwrap_or_else(|| "Unnamed attachment".to_string());
            out.files.push(clip_chars(&name, 512));
        }
        return Ok(());
    }

    if ct == "text/html" || ct == "text/plain" {
        let cte = headers
            .get("content-transfer-encoding")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let decoded = decode_transfer_encoding(body, &cte);
        let text = decode_charset(&decoded, ct_params.get("charset").map(String::as_str));
        if ct == "text/html" && out.html.is_empty() {
            out.html = text;
        } else if ct == "text/plain" && out.text.is_empty() {
            out.text = text;
        }
    }
    Ok(())
}

fn split_header_body(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut i = 0;
    while i < bytes.len() {
        if i + 3 < bytes.len() && &bytes[i..i + 4] == b"\r\n\r\n" {
            return Some((&bytes[..i], &bytes[i + 4..]));
        }
        if i + 1 < bytes.len() && &bytes[i..i + 2] == b"\n\n" {
            return Some((&bytes[..i], &bytes[i + 2..]));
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
    let text = bytes_to_latin1(raw);
    text.split('\n')
        .any(|line| line.trim_end_matches(['\r', ' ', '\t']) == closing)
}

fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let delim = format!("--{boundary}");
    let close = format!("--{boundary}--");
    let mut parts = Vec::new();
    let mut offset = 0usize;
    let mut current_start: Option<usize> = None;

    for raw_line in body.split_inclusive(|&b| b == b'\n') {
        let next_offset = offset + raw_line.len();
        let trimmed = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        if trimmed == close.as_bytes() {
            if let Some(start) = current_start {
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
            let compact: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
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

fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    let cs = charset.unwrap_or("utf-8").trim().to_ascii_lowercase();
    if matches!(cs.as_str(), "iso-8859-1" | "latin1" | "latin-1") {
        bytes_to_latin1(bytes)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn decode_rfc2047(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find("=?") {
        let before = &rest[..start];
        // Collapse inter-encoded-word whitespace per RFC 2047.
        if !before.trim().is_empty() || out.is_empty() {
            out.push_str(before);
        }
        let after_prefix = &rest[start + 2..];
        let Some(q1) = after_prefix.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let charset = &after_prefix[..q1];
        let after_cs = &after_prefix[q1 + 1..];
        let Some(q2) = after_cs.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let enc = &after_cs[..q2];
        let after_enc = &after_cs[q2 + 1..];
        let Some(end) = after_enc.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let encoded_payload = &after_enc[..end];
        let decoded_bytes = match enc.to_ascii_uppercase().as_str() {
            "B" => B64_STD.decode(encoded_payload.as_bytes()).ok(),
            "Q" => {
                let replaced: Vec<u8> = encoded_payload
                    .bytes()
                    .map(|b| if b == b'_' { b' ' } else { b })
                    .collect();
                Some(decode_quoted_printable(&replaced))
            }
            _ => None,
        };
        if let Some(bytes) = decoded_bytes {
            out.push_str(&decode_charset(&bytes, Some(charset)));
        } else {
            out.push_str(&rest[start..start + 2 + q1 + 1 + q2 + 1 + end + 2]);
        }
        rest = &after_enc[end + 2..];
    }
    out.push_str(rest);
    out
}

fn bytes_to_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Parses standard RFC 2822 / email dates or ISO-8601 dates to `YYYY-MM-DDTHH:MM:SS.000Z`.
/// Returns `None` on invalid dates rather than substituting the current time.
pub fn parse_rfc2822_date_to_iso(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip optional "(comment)" at end
    let clean = trimmed.split('(').next().unwrap_or(trimmed).trim();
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
    if !(1900..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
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

fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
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

fn civil_from_days(z: i64) -> (i64, u32, u32) {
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
}
