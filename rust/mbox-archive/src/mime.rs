use crate::{HEADER_LIMIT, MESSAGE_LIMIT};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::HashSet,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_ATTACHMENTS: usize = 256;
const MAX_PARTS: usize = 1024;
pub(crate) const RAW_LIMIT: usize = 64 * 1024 * 1024;
const ENVELOPE_LINE: &[u8] = b"From - Thu Jan  1 00:00:00 1970\n";

static UUID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default)]
pub(crate) struct SourceHint {
    pub date: Option<String>,
    pub date_source: String,
    pub folder_id: String,
    pub account_email: String,
    pub replied: Option<bool>,
    pub forwarded: Option<bool>,
    pub imported_from_mbox: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MboxFlags {
    pub unread: bool,
    pub is_starred: bool,
    pub replied: Option<bool>,
    pub forwarded: Option<bool>,
    pub expunged: bool,
    pub partial: bool,
    pub original_date: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedAttachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub content_id: Option<String>,
    pub is_inline_from_api: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedArchive {
    pub raw: Vec<u8>,
    pub info: serde_json::Value,
    pub body: serde_json::Value,
    pub files: Vec<ParsedAttachment>,
    pub sort_ts: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct MimeError {
    pub code: &'static str,
    pub message: String,
}

impl MimeError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub(crate) fn new_uuid() -> String {
    let seq = UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(b"morrow-uuid-v4:");
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(now.to_le_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hasher.finalize()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

pub(crate) fn recognize_eml_headers(bytes: &[u8], complete: bool) -> bool {
    let preview = &bytes[..bytes.len().min(HEADER_LIMIT)];
    let sep = find_header_divider(preview);
    let header_end = match sep {
        Some((idx, _)) => idx,
        None if complete && preview.ends_with(b"\r\n") && preview.len() >= 2 => preview.len() - 2,
        None => return false,
    };
    let head_str = decode_latin1(&preview[..header_end]);
    let unfolded = unfold_headers(&head_str);
    let mut has_core = false;
    for line in split_crlf_or_lf(&unfolded) {
        if line.contains('\0') || line.contains('\r') {
            return false;
        }
        let Some((name, _)) = line.split_once(':') else {
            return false;
        };
        if name.is_empty() || !name.bytes().all(|b| matches!(b, b'!'..=b'~')) {
            return false;
        }
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "from" | "date" | "subject" | "message-id" | "to"
        ) {
            has_core = true;
        }
    }
    has_core
}

pub(crate) fn envelope_metadata(raw: &[u8]) -> Result<MboxFlags, MimeError> {
    let preview = &raw[..raw.len().min(HEADER_LIMIT)];
    let header_bytes = match find_header_divider(preview) {
        Some((idx, _)) => &preview[..idx],
        None => preview,
    };
    let headers = parse_header_list(header_bytes);
    let mozilla = header_value(&headers, "x-mozilla-status").unwrap_or_default();
    let trimmed = mozilla.trim();
    let flags = if trimmed.is_empty() {
        None
    } else if trimmed.len() == 4 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(u16::from_str_radix(trimmed, 16).map_err(|_| {
            MimeError::new(
                "mbox_flags",
                "Invalid Thunderbird status header; original message retained in the source snapshot.",
            )
        })?)
    } else {
        return Err(MimeError::new(
            "mbox_flags",
            "Invalid Thunderbird status header; original message retained in the source snapshot.",
        ));
    };

    let status_hdr = header_value(&headers, "status").unwrap_or_default();
    let x_status_hdr = header_value(&headers, "x-status").unwrap_or_default();
    let unread = match flags {
        Some(v) => (v & 1) == 0,
        None => !status_hdr.is_empty() && !status_hdr.contains('R'),
    };
    let is_starred = match flags {
        Some(v) => (v & 4) != 0,
        None => x_status_hdr.contains('F'),
    };
    Ok(MboxFlags {
        unread,
        is_starred,
        replied: flags.map(|v| (v & 2) != 0),
        forwarded: flags.map(|v| (v & 0x1000) != 0),
        expunged: flags.is_some_and(|v| (v & 8) != 0),
        partial: flags.is_some_and(|v| (v & 0x400) != 0),
        original_date: header_value(&headers, "date").unwrap_or_default(),
    })
}

pub(crate) fn parse_archive(raw: &[u8], source: &SourceHint) -> Result<ParsedArchive, MimeError> {
    if raw.is_empty() || raw.len() > RAW_LIMIT {
        return Err(MimeError::new(
            "local_archive",
            "A complete message within the 64 MiB local-copy limit is required.",
        ));
    }

    let (head_bytes, body_bytes) = match find_header_divider(raw) {
        Some((idx, sep_len)) => (&raw[..idx], &raw[idx + sep_len..]),
        None => (raw, &b""[..]),
    };
    let headers = parse_header_list(head_bytes);
    let content_type =
        header_value(&headers, "content-type").unwrap_or_else(|| "text/plain".into());
    let (mime_main, ct_params) = parse_header_value_params(&content_type);
    if mime_main.starts_with("multipart/") {
        let Some(boundary) = param_get(&ct_params, "boundary") else {
            return Err(MimeError::new(
                "mbox_mime",
                "MIME could not be safely parsed.",
            ));
        };
        if boundary.is_empty() || boundary.len() > 200 || !has_closing_boundary(raw, boundary) {
            return Err(MimeError::new(
                "mbox_mime",
                "MIME could not be safely parsed.",
            ));
        }
    }

    let mut collector = PartCollector::default();
    collect_entity(head_bytes, body_bytes, &mut collector, 0);

    if collector.invalid_multipart {
        return Err(MimeError::new(
            "mbox_mime",
            "MIME could not be safely parsed.",
        ));
    }

    if collector.part_limit_exceeded {
        return Err(MimeError::new(
            "mbox_mime",
            "MIME part count exceeds the import limit.",
        ));
    }

    if collector.attachment_limit_exceeded
        || collector.files.len() > MAX_ATTACHMENTS
        || collector.total_attachment_bytes > MESSAGE_LIMIT
    {
        return Err(MimeError::new(
            "mbox_mime",
            "Decoded attachments exceed the import limit (256 files / 32 MiB).",
        ));
    }

    let subject = header_value(&headers, "subject")
        .map(|s| decode_header_text(&s))
        .unwrap_or_default();
    let from_raw = header_value(&headers, "from")
        .map(|s| decode_header_text(&s))
        .unwrap_or_default();
    let from_addrs = extract_address_displays(&from_raw);
    let from = if from_addrs.is_empty() {
        from_raw.trim().to_owned()
    } else {
        from_addrs.join(", ")
    };
    let from_address = extract_bare_addresses(&from_raw)
        .into_iter()
        .next()
        .unwrap_or_default();
    let to = extract_address_displays(
        &header_value(&headers, "to")
            .map(|s| decode_header_text(&s))
            .unwrap_or_default(),
    );
    let cc = extract_address_displays(
        &header_value(&headers, "cc")
            .map(|s| decode_header_text(&s))
            .unwrap_or_default(),
    );
    let bcc = extract_address_displays(
        &header_value(&headers, "bcc")
            .map(|s| decode_header_text(&s))
            .unwrap_or_default(),
    );
    let reply_to = extract_reply_to_entries(
        &header_value(&headers, "reply-to")
            .map(|s| decode_header_text(&s))
            .unwrap_or_default(),
    );
    let recipient_headers = build_recipient_headers(&headers, &reply_to);

    let raw_date = header_value(&headers, "date").unwrap_or_default();
    let parsed_date = parse_rfc2822_date_to_utc(&raw_date);
    let (date, date_source, sort_ts) = if let Some((iso, ms)) = parsed_date {
        (Some(iso), "header".to_owned(), ms)
    } else if let Some(src_date) = &source.date {
        let ms = parse_iso8601_utc_ms(src_date).unwrap_or(0);
        (
            Some(src_date.clone()),
            if source.date_source.is_empty() {
                "unknown".to_owned()
            } else {
                source.date_source.clone()
            },
            ms,
        )
    } else {
        (
            None,
            if source.date_source.is_empty() {
                "unknown".to_owned()
            } else {
                source.date_source.clone()
            },
            0,
        )
    };

    let message_id = header_value(&headers, "message-id")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let in_reply_to = header_value(&headers, "in-reply-to")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let references = header_value(&headers, "references").unwrap_or_default();

    let text_body = collector.text_parts.join("\n");
    let html_body = if collector.html_parts.is_empty() {
        None
    } else {
        Some(collector.html_parts.join("\n"))
    };
    let snippet: String = text_body
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(180)
        .collect();

    let account_email_lower = source.account_email.trim().to_ascii_lowercase();
    let to_me = !account_email_lower.is_empty()
        && to.iter().any(|entry| {
            extract_bare_addresses(entry)
                .iter()
                .any(|addr| addr == &account_email_lower)
        });

    let attachments_meta: Vec<serde_json::Value> = collector
        .files
        .iter()
        .map(|file| {
            serde_json::json!({
                "id": file.id,
                "filename": file.filename,
                "mimeType": file.mime_type,
                "contentId": file.content_id,
                "isInlineFromApi": file.is_inline_from_api,
                "size": file.data.len(),
            })
        })
        .collect();
    let has_attachments = collector.files.iter().any(|f| !f.is_inline_from_api);

    let has_text = !text_body.is_empty();
    let has_html = html_body.is_some();
    let decoding = serde_json::json!({
        "version": 1,
        "lossy": collector.lossy,
        "unsupported": collector.unsupported,
        "uncertain": collector.uncertain,
        "htmlLossy": collector.html_lossy,
        "textLossy": collector.text_lossy,
        "textGood": has_text && !collector.text_lossy,
        "hasText": has_text,
        "hasHtml": has_html,
        "ambiguousAlternatives": false,
        "provenAlternatives": has_text && has_html,
    });

    let mut info = serde_json::json!({
        "subject": subject,
        "from": from,
        "fromAddress": from_address,
        "to": to,
        "cc": cc,
        "bcc": bcc,
        "replyTo": reply_to,
        "recipientHeaders": recipient_headers,
        "messageId": message_id,
        "inReplyTo": in_reply_to,
        "date": date,
        "dateSource": date_source,
        "listSortTs": sort_ts,
        "snippet": snippet,
        "attachments": attachments_meta,
        "hasAttachments": has_attachments,
        "isDraft": false,
        "platform": "local",
        "isLocal": true,
        "bodyComplete": true,
        "hasBody": true,
        "bodyWarning": "",
        "replied": source.replied,
        "forwarded": source.forwarded,
        "originalAccountEmail": source.account_email,
        "originalFolder": source.folder_id,
        "toMe": to_me,
        "decoding": decoding,
        "originalDate": raw_date,
        "references": references,
    });
    if source.imported_from_mbox {
        info["importedFromMbox"] = serde_json::Value::Bool(true);
    }
    let body = serde_json::json!({
        "htmlBody": html_body,
        "textBody": text_body,
    });

    Ok(ParsedArchive {
        raw: raw.to_vec(),
        info,
        body,
        files: collector.files,
        sort_ts,
    })
}

/// Frames a body into canonical Mboxrd output matching `morrow-mboxrd-frame` and `mbox-export.js`.
pub(crate) fn frame_mboxrd_message(raw: &[u8]) -> Option<Vec<u8>> {
    let (header_end, sep_len) = find_header_divider(raw)?;
    let divider_end = header_end + sep_len;
    if !raw.ends_with(b"\n") {
        return None;
    }
    let header_and_sep = &raw[..divider_end];
    let body = &raw[divider_end..];
    let framed_body = escape_mboxrd_body(body);
    let mut out =
        Vec::with_capacity(ENVELOPE_LINE.len() + header_and_sep.len() + framed_body.len());
    out.extend_from_slice(ENVELOPE_LINE);
    out.extend_from_slice(header_and_sep);
    out.extend_from_slice(&framed_body);
    Some(out)
}

pub(crate) fn escape_mboxrd_body(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut cursor = 0;
    while cursor < body.len() {
        let end = match body[cursor..].iter().position(|&b| b == b'\n') {
            Some(rel) => cursor + rel + 1,
            None => body.len(),
        };
        let line = &body[cursor..end];
        let quotes = line.iter().take_while(|&&b| b == b'>').count();
        if line[quotes..].starts_with(b"From ") {
            out.push(b'>');
        }
        out.extend_from_slice(line);
        cursor = end;
    }
    out
}

pub(crate) fn find_header_divider(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'\n' && bytes[i + 1] == b'\n' {
            return Some((i, 2));
        }
        if i + 2 < bytes.len()
            && bytes[i] == b'\n'
            && bytes[i + 1] == b'\r'
            && bytes[i + 2] == b'\n'
        {
            return Some((i, 3));
        }
        if i + 3 < bytes.len()
            && bytes[i] == b'\r'
            && bytes[i + 1] == b'\n'
            && bytes[i + 2] == b'\r'
            && bytes[i + 3] == b'\n'
        {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

fn has_closing_boundary(raw: &[u8], boundary: &str) -> bool {
    let marker = format!("--{boundary}--");
    raw.split(|&b| b == b'\n')
        .any(|line| trim_boundary_line(line) == marker.as_bytes())
}

fn trim_boundary_line(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    &line[..end]
}

#[derive(Default)]
struct PartCollector {
    text_parts: Vec<String>,
    html_parts: Vec<String>,
    files: Vec<ParsedAttachment>,
    total_attachment_bytes: usize,
    parts_seen: usize,
    attachment_limit_exceeded: bool,
    part_limit_exceeded: bool,
    invalid_multipart: bool,
    lossy: bool,
    unsupported: bool,
    uncertain: bool,
    html_lossy: bool,
    text_lossy: bool,
}

fn is_base64_data_byte(b: u8) -> bool {
    matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/')
}

fn estimate_decoded_len(body_bytes: &[u8], encoding: &str) -> usize {
    match encoding {
        "base64" => {
            let b64_chars = body_bytes
                .iter()
                .filter(|&&b| is_base64_data_byte(b))
                .count();
            (b64_chars / 4) * 3 + ((b64_chars % 4) * 3) / 4
        }
        "quoted-printable" => {
            let mut count = 0usize;
            let mut i = 0;
            while i < body_bytes.len() {
                if body_bytes[i] == b'=' {
                    if i + 2 < body_bytes.len()
                        && body_bytes[i + 1] == b'\r'
                        && body_bytes[i + 2] == b'\n'
                    {
                        i += 3;
                        continue;
                    }
                    if i + 1 < body_bytes.len() && body_bytes[i + 1] == b'\n' {
                        i += 2;
                        continue;
                    }
                    if i + 2 < body_bytes.len()
                        && hex_val(body_bytes[i + 1]).is_some()
                        && hex_val(body_bytes[i + 2]).is_some()
                    {
                        count += 1;
                        i += 3;
                        continue;
                    }
                }
                count += 1;
                i += 1;
            }
            count
        }
        _ => body_bytes.len(),
    }
}

fn collect_entity(
    head_bytes: &[u8],
    body_bytes: &[u8],
    collector: &mut PartCollector,
    depth: usize,
) {
    if depth > 16
        || collector.attachment_limit_exceeded
        || collector.part_limit_exceeded
        || collector.invalid_multipart
    {
        return;
    }
    if collector.parts_seen >= MAX_PARTS {
        collector.part_limit_exceeded = true;
        return;
    }
    collector.parts_seen += 1;

    let headers = parse_header_list(head_bytes);
    let content_type =
        header_value(&headers, "content-type").unwrap_or_else(|| "text/plain".into());
    let (mime_type, ct_params) = parse_header_value_params(&content_type);
    if mime_type.starts_with("multipart/") {
        if let Some(boundary) = param_get(&ct_params, "boundary") {
            if boundary.is_empty() || boundary.len() > 200 {
                collector.invalid_multipart = true;
                return;
            }
            for part in split_multipart(body_bytes, boundary) {
                let (part_head, part_body) = match find_header_divider(part) {
                    Some((idx, sep_len)) => (&part[..idx], &part[idx + sep_len..]),
                    None => (part, &b""[..]),
                };
                collect_entity(part_head, part_body, collector, depth + 1);
                if collector.attachment_limit_exceeded
                    || collector.part_limit_exceeded
                    || collector.invalid_multipart
                {
                    return;
                }
            }
            return;
        }
    }

    let disposition = header_value(&headers, "content-disposition").unwrap_or_default();
    let (disp_kind, disp_params) = parse_header_value_params(&disposition);
    let content_id = header_value(&headers, "content-id")
        .map(|s| s.trim().trim_matches(|c| c == '<' || c == '>').to_owned())
        .filter(|s| !s.is_empty());
    let filename = param_get_rfc2231(&disp_params, "filename")
        .or_else(|| param_get_rfc2231(&ct_params, "name"));

    let is_attachment = disp_kind == "attachment"
        || filename.is_some()
        || (disp_kind == "inline" && content_id.is_some())
        || (!matches!(mime_type.as_str(), "text/plain" | "text/html")
            && !mime_type.starts_with("multipart/"));

    let encoding = header_value(&headers, "content-transfer-encoding")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    if is_attachment {
        if collector.files.len() >= MAX_ATTACHMENTS {
            collector.attachment_limit_exceeded = true;
            return;
        }
        let estimated_len = estimate_decoded_len(body_bytes, &encoding);
        let Some(estimated_total) = collector.total_attachment_bytes.checked_add(estimated_len)
        else {
            collector.attachment_limit_exceeded = true;
            return;
        };
        if estimated_total > MESSAGE_LIMIT {
            collector.attachment_limit_exceeded = true;
            return;
        }
    }

    let decoded = match encoding.as_str() {
        "base64" => decode_base64(body_bytes),
        "quoted-printable" => decode_quoted_printable(body_bytes),
        _ => body_bytes.to_vec(),
    };

    if is_attachment {
        let Some(next_total) = collector.total_attachment_bytes.checked_add(decoded.len()) else {
            collector.attachment_limit_exceeded = true;
            return;
        };
        if collector.files.len() >= MAX_ATTACHMENTS || next_total > MESSAGE_LIMIT {
            collector.attachment_limit_exceeded = true;
            return;
        }
        collector.total_attachment_bytes = next_total;
        collector.files.push(ParsedAttachment {
            id: format!("local-attachment:{}", new_uuid()),
            filename: filename.unwrap_or_else(|| "attachment".to_owned()),
            mime_type,
            is_inline_from_api: content_id.is_some() && disp_kind == "inline",
            content_id,
            data: decoded,
        });
        return;
    }

    let charset = param_get(&ct_params, "charset").unwrap_or("utf-8");
    let (text, lossy, unsupported, uncertain) = decode_charset(&decoded, charset);
    collector.lossy |= lossy;
    collector.unsupported |= unsupported;
    collector.uncertain |= uncertain;
    if mime_type == "text/html" {
        collector.html_lossy |= lossy;
        collector.html_parts.push(text);
    } else {
        collector.text_lossy |= lossy;
        collector.text_parts.push(text);
    }
}

fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut parts = Vec::new();
    let mut boundaries = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let line_end = body[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(body.len(), |rel| pos + rel + 1);
        let line = &body[pos..line_end];
        let trimmed = trim_boundary_line(line.strip_suffix(b"\n").unwrap_or(line));
        if trimmed == delim_bytes {
            boundaries.push((pos, line_end, false));
        } else if trimmed.strip_prefix(delim_bytes) == Some(b"--") {
            boundaries.push((pos, line_end, true));
        }
        pos = line_end;
    }

    for i in 0..boundaries.len() {
        let (_, start, is_end) = boundaries[i];
        if is_end {
            break;
        }
        if i + 1 < boundaries.len() {
            let (mut end, _, _) = boundaries[i + 1];
            if end >= 2 && &body[end - 2..end] == b"\r\n" {
                end -= 2;
            } else if end >= 1 && body[end - 1] == b'\n' {
                end -= 1;
            }
            if start <= end {
                parts.push(&body[start..end]);
            }
        } else if start < body.len() {
            // Preserve unclosed nested multipart tail parts (e.g. missing --boundary--).
            let mut end = body.len();
            if end >= start + 2 && &body[end - 2..end] == b"\r\n" {
                end -= 2;
            } else if end > start && body[end - 1] == b'\n' {
                end -= 1;
            }
            parts.push(&body[start..end]);
        }
    }
    parts
}

fn push_parsed_header_line(headers: &mut Vec<(String, String)>, line: &str) {
    if let Some((name, value)) = line.split_once(':') {
        let trimmed_name = name.trim().to_ascii_lowercase();
        if !trimmed_name.is_empty() {
            headers.push((trimmed_name, value.trim().to_owned()));
        }
    }
}

fn parse_header_list(head: &[u8]) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Ok(utf8) = std::str::from_utf8(head) {
        let unfolded = unfold_headers(utf8);
        for line in split_crlf_or_lf(&unfolded) {
            push_parsed_header_line(&mut headers, line);
        }
        return headers;
    }

    let mut raw_headers: Vec<Vec<u8>> = Vec::new();
    for mut line in head.split(|&b| b == b'\n') {
        if let Some(stripped) = line.strip_suffix(b"\r") {
            line = stripped;
        }
        if matches!(line.first(), Some(b' ' | b'\t')) {
            if let Some(prev) = raw_headers.last_mut() {
                let lws_len = line
                    .iter()
                    .take_while(|&&b| matches!(b, b' ' | b'\t'))
                    .count();
                prev.push(b' ');
                prev.extend_from_slice(&line[lws_len..]);
                continue;
            }
        }
        raw_headers.push(line.to_vec());
    }
    for raw_line in raw_headers {
        let line = match std::str::from_utf8(&raw_line) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => Cow::Owned(decode_latin1(&raw_line)),
        };
        push_parsed_header_line(&mut headers, &line);
    }
    headers
}

fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

fn unquote_param_value(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn parse_header_value_params(input: &str) -> (String, Vec<(String, String)>) {
    let mut segments = split_semicolon_unquoted(input);
    let main = segments
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mut params = Vec::new();
    for seg in segments {
        if let Some((k, v)) = seg.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = unquote_param_value(v);
            if !key.is_empty() {
                params.push((key, val));
            }
        }
    }
    (main, params)
}

fn param_get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn percent_decode_bytes(input: &str, out: &mut Vec<u8>) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
}

fn decode_rfc2231_ext(first_raw: &str, rest: &[(bool, &str)]) -> Option<String> {
    let mut parts = first_raw.splitn(3, '\'');
    let charset = parts.next()?.trim();
    let _lang = parts.next()?;
    let first_encoded = parts.next()?;

    let mut bytes = Vec::with_capacity(first_encoded.len());
    let mut pending_pct = String::from(first_encoded);
    for &(is_ext, val) in rest {
        if is_ext {
            pending_pct.push_str(val);
        } else {
            if !pending_pct.is_empty() {
                percent_decode_bytes(&pending_pct, &mut bytes);
                pending_pct.clear();
            }
            bytes.extend_from_slice(val.as_bytes());
        }
    }
    if !pending_pct.is_empty() {
        percent_decode_bytes(&pending_pct, &mut bytes);
    }
    let (decoded, _, _, _) = decode_charset(&bytes, charset);
    Some(decoded).filter(|s| !s.is_empty())
}

fn param_get_rfc2231(params: &[(String, String)], base: &str) -> Option<String> {
    let ext_key = format!("{base}*");
    if let Some(ext_val) = param_get(params, &ext_key) {
        if let Some(decoded) = decode_rfc2231_ext(ext_val, &[]) {
            return Some(decoded);
        }
    }

    let mut parts: Vec<(usize, bool, &str)> = Vec::new();
    for (k, v) in params {
        let Some(suffix) = k.strip_prefix(&ext_key) else {
            continue;
        };
        if suffix.is_empty() {
            continue;
        }
        let (digits, is_ext) = match suffix.strip_suffix('*') {
            Some(d) => (d, true),
            None => (suffix, false),
        };
        if digits.is_empty()
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || (digits.len() > 1 && digits.starts_with('0'))
        {
            continue;
        }
        let Ok(idx) = digits.parse::<usize>() else {
            continue;
        };
        if idx > 1024 || parts.iter().any(|(existing, _, _)| *existing == idx) {
            continue;
        }
        parts.push((idx, is_ext, v.as_str()));
    }
    parts.sort_by_key(|(idx, _, _)| *idx);

    let contiguous_len = parts
        .iter()
        .enumerate()
        .take_while(|(expected, (idx, _, _))| idx == expected)
        .count();
    if contiguous_len > 0 {
        let first = parts[0];
        let tail: Vec<(bool, &str)> = parts[1..contiguous_len]
            .iter()
            .map(|&(_, ext, val)| (ext, val))
            .collect();
        let decoded = if first.1 {
            decode_rfc2231_ext(first.2, &tail)
        } else {
            let mut joined = String::from(first.2);
            for &(ext, val) in &tail {
                if ext {
                    break;
                }
                joined.push_str(val);
            }
            let text = decode_header_text(&joined);
            (!text.is_empty()).then_some(text)
        };
        if decoded.is_some() {
            return decoded;
        }
    }

    param_get(params, base)
        .map(decode_header_text)
        .filter(|s| !s.is_empty())
}

fn split_semicolon_unquoted(input: &str) -> impl Iterator<Item = &str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ';' && !in_quotes {
            out.push(&input[start..idx]);
            start = idx + 1;
        }
    }
    out.push(&input[start..]);
    out.into_iter()
}

fn decode_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn unfold_headers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
            let mut j = i + 2;
            if j < chars.len() && matches!(chars[j], ' ' | '\t') {
                while j < chars.len() && matches!(chars[j], ' ' | '\t') {
                    j += 1;
                }
                out.push(' ');
                i = j;
                continue;
            }
        } else if chars[i] == '\n' {
            let mut j = i + 1;
            if j < chars.len() && matches!(chars[j], ' ' | '\t') {
                while j < chars.len() && matches!(chars[j], ' ' | '\t') {
                    j += 1;
                }
                out.push(' ');
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn split_crlf_or_lf(s: &str) -> Vec<&str> {
    s.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

fn strip_charset_lang(charset: &str) -> &str {
    charset.split('*').next().unwrap_or(charset).trim()
}

fn canonical_header_charset(charset: &str) -> String {
    match strip_charset_lang(charset).to_ascii_lowercase().as_str() {
        "" | "utf-8" | "utf8" => "utf-8".to_owned(),
        "us-ascii" | "ascii" => "us-ascii".to_owned(),
        "iso-8859-1" | "latin1" | "latin-1" | "iso_8859-1" => "iso-8859-1".to_owned(),
        "windows-1252" | "cp1252" => "windows-1252".to_owned(),
        other => other.to_owned(),
    }
}

fn parse_encoded_word(input: &str) -> Option<(&str, Vec<u8>, &str)> {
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
        decode_base64_strict(payload.as_bytes())?
    } else {
        decode_q_encoding(payload.as_bytes())
    };
    Some((charset, bytes, tail))
}

fn decode_header_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("=?") {
        let Some((mut cur_charset, mut bytes, mut tail)) = parse_encoded_word(&rest[start..]) else {
            out.push_str(&rest[..start + 2]);
            rest = &rest[start + 2..];
            continue;
        };
        out.push_str(&rest[..start]);
        let mut cur_key = canonical_header_charset(cur_charset);
        loop {
            let next = tail.trim_start_matches([' ', '\t', '\r', '\n']);
            if !next.starts_with("=?") {
                break;
            }
            let Some((next_charset, next_bytes, next_tail)) = parse_encoded_word(next) else {
                break;
            };
            let next_key = canonical_header_charset(next_charset);
            if next_key == cur_key {
                bytes.extend_from_slice(&next_bytes);
            } else {
                let (text, _, _, _) = decode_charset(&bytes, cur_charset);
                out.push_str(&text);
                cur_charset = next_charset;
                cur_key = next_key;
                bytes = next_bytes;
            }
            tail = next_tail;
        }
        let (text, _, _, _) = decode_charset(&bytes, cur_charset);
        out.push_str(&text);
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn decode_q_encoding(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < input.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
                out.push(b'=');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'=' {
            if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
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

fn decode_base64_strict(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3 + 2);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    let mut pad_count: usize = 0;
    let mut data_count: usize = 0;
    for &b in input {
        if b == b'=' {
            pad_count += 1;
            if pad_count > 2 {
                return None;
            }
            continue;
        }
        if pad_count > 0 {
            return None;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        data_count += 1;
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    if data_count % 4 == 1 {
        return None;
    }
    if pad_count > 0 && !(data_count + pad_count).is_multiple_of(4) {
        return None;
    }
    Some(out)
}

fn decode_base64(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for &b in input {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => continue,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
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

fn decode_charset(bytes: &[u8], charset: &str) -> (String, bool, bool, bool) {
    let norm = strip_charset_lang(charset).to_ascii_lowercase();
    match norm.as_str() {
        "" | "utf-8" | "utf8" | "us-ascii" | "ascii" => match std::str::from_utf8(bytes) {
            Ok(s) => (s.to_owned(), false, false, false),
            Err(_) => (
                String::from_utf8_lossy(bytes).into_owned(),
                true,
                false,
                false,
            ),
        },
        "iso-8859-1" | "latin1" | "latin-1" | "iso_8859-1" => {
            (decode_latin1(bytes), false, false, false)
        }
        "windows-1252" | "cp1252" => (decode_windows_1252(bytes), false, false, false),
        _ => match std::str::from_utf8(bytes) {
            Ok(s) => (s.to_owned(), false, true, false),
            Err(_) => (
                String::from_utf8_lossy(bytes).into_owned(),
                true,
                true,
                false,
            ),
        },
    }
}

fn decode_windows_1252(bytes: &[u8]) -> String {
    const TABLE: [char; 32] = [
        '€', '\u{0081}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{008d}', 'Ž',
        '\u{008f}', '\u{0090}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ',
        '\u{009d}', 'ž', 'Ÿ',
    ];
    bytes
        .iter()
        .map(|&b| {
            if (0x80..=0x9f).contains(&b) {
                TABLE[(b - 0x80) as usize]
            } else {
                char::from(b)
            }
        })
        .collect()
}

fn split_mailbox_items(raw: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut comment_depth = 0usize;
    let mut in_angle = 0usize;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_quotes || comment_depth > 0) {
            escaped = true;
        } else if ch == '"' && comment_depth == 0 {
            in_quotes = !in_quotes;
        } else if !in_quotes && ch == '(' {
            comment_depth += 1;
        } else if !in_quotes && ch == ')' && comment_depth > 0 {
            comment_depth -= 1;
        } else if !in_quotes && comment_depth == 0 {
            if ch == '<' {
                in_angle += 1;
            } else if ch == '>' {
                in_angle = in_angle.saturating_sub(1);
            } else if ch == ',' && in_angle == 0 {
                items.push(&raw[start..idx]);
                start = idx + 1;
            }
        }
    }
    items.push(&raw[start..]);
    items
}

fn strip_mailbox_comments_checked(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut in_quotes = false;
    let mut comment_depth = 0usize;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            escaped = false;
            if comment_depth == 0 {
                out.push(ch);
            }
            continue;
        }
        if ch == '\\' && (in_quotes || comment_depth > 0) {
            escaped = true;
            if comment_depth == 0 {
                out.push(ch);
            }
        } else if ch == '"' && comment_depth == 0 {
            in_quotes = !in_quotes;
            out.push(ch);
        } else if !in_quotes && ch == '(' {
            if comment_depth == 0 {
                out.push(' ');
            }
            comment_depth += 1;
        } else if !in_quotes && ch == ')' {
            if comment_depth == 0 {
                return None;
            }
            comment_depth -= 1;
        } else if comment_depth == 0 {
            out.push(ch);
        }
    }
    if in_quotes || comment_depth != 0 || escaped {
        return None;
    }
    Some(out)
}

fn find_terminal_angle_addr(s: &str) -> Option<(usize, usize)> {
    if !s.ends_with('>') {
        return None;
    }
    let gt = s.len() - 1;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut last_lt = None;
    for (idx, ch) in s[..gt].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && ch == '<' {
            last_lt = Some(idx);
        }
    }
    last_lt.map(|lt| (lt, gt))
}

fn parse_display_name(prefix: &str) -> String {
    if prefix.is_empty() {
        return String::new();
    }
    let mut unquoted = String::with_capacity(prefix.len());
    let mut decoded = String::with_capacity(prefix.len());
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in prefix.chars() {
        if escaped {
            escaped = false;
            decoded.push(ch);
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
            unquoted.push(' ');
        } else if in_quotes {
            decoded.push(ch);
        } else {
            unquoted.push(ch);
            decoded.push(ch);
        }
    }
    let has_spoofed_email = unquoted.split_whitespace().any(|token| {
        let cleaned = token.trim_matches(|c: char| matches!(c, '<' | '>' | ',' | ';' | ':' | '\''));
        cleaned
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
    });
    if has_spoofed_email {
        return String::new();
    }
    decoded
        .replace(|c: char| c.is_control(), " ")
        .trim()
        .to_owned()
}

fn parse_mailbox_item(raw: &str) -> Option<(String, String)> {
    let stripped = strip_mailbox_comments_checked(raw)?;
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((lt, gt)) = find_terminal_angle_addr(trimmed) {
        let addr = trimmed[lt + 1..gt].trim().to_ascii_lowercase();
        if is_valid_email(&addr) {
            let name = parse_display_name(trimmed[..lt].trim());
            return Some((name, addr));
        }
    }
    let addr = trimmed
        .trim_matches(|c| matches!(c, '<' | '>' | '"' | ' '))
        .to_ascii_lowercase();
    is_valid_email(&addr).then(|| (String::new(), addr))
}

fn is_valid_email(addr: &str) -> bool {
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !addr.chars().any(char::is_whitespace)
}

fn extract_address_displays(raw: &str) -> Vec<String> {
    split_mailbox_items(raw)
        .into_iter()
        .filter_map(parse_mailbox_item)
        .map(|(name, addr)| {
            if name.is_empty() {
                addr
            } else {
                format!("{name} <{addr}>")
            }
        })
        .collect()
}

pub(crate) fn extract_bare_addresses(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in split_mailbox_items(raw) {
        if let Some((_, addr)) = parse_mailbox_item(item) {
            if seen.insert(addr.clone()) {
                out.push(addr);
            }
        }
    }
    out
}

fn extract_reply_to_entries(raw: &str) -> Vec<serde_json::Value> {
    split_mailbox_items(raw)
        .into_iter()
        .filter_map(parse_mailbox_item)
        .take(100)
        .map(|(name, address)| serde_json::json!({ "address": address, "name": name }))
        .collect()
}

fn build_recipient_headers(
    headers: &[(String, String)],
    reply_to: &[serde_json::Value],
) -> serde_json::Value {
    let mut original_to = Vec::new();
    let mut delivered_to = Vec::new();
    let mut envelope_to = Vec::new();
    for (k, v) in headers {
        match k.as_str() {
            "x-original-to" => original_to.extend(extract_bare_addresses(v)),
            "delivered-to" => delivered_to.extend(extract_bare_addresses(v)),
            "envelope-to" | "x-envelope-to" => envelope_to.extend(extract_bare_addresses(v)),
            "received" => {
                if let Some(idx) = v.to_ascii_lowercase().find(" for ") {
                    if let Some(after) = v.get(idx + 5..) {
                        let token = after.trim_start().split(';').next().unwrap_or("").trim();
                        envelope_to.extend(extract_bare_addresses(token));
                    }
                }
            }
            _ => {}
        }
    }
    let dedup = |items: Vec<String>| -> Vec<String> {
        let mut seen = HashSet::new();
        items
            .into_iter()
            .filter(|item| seen.insert(item.clone()))
            .take(100)
            .collect()
    };
    serde_json::json!({
        "originalTo": dedup(original_to),
        "deliveredTo": dedup(delivered_to),
        "envelopeTo": dedup(envelope_to),
        "replyTo": reply_to,
    })
}

fn strip_rfc2822_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    let mut escaped = false;
    for ch in input.chars() {
        if depth == 0 {
            if ch == '(' {
                depth = 1;
                out.push(' ');
            } else {
                out.push(ch);
            }
        } else if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
        }
    }
    out
}

fn is_rfc2822_weekday(day: &str) -> bool {
    matches!(
        day.to_ascii_lowercase().as_str(),
        "mon"
            | "monday"
            | "tue"
            | "tues"
            | "tuesday"
            | "wed"
            | "weds"
            | "wednesday"
            | "thu"
            | "thur"
            | "thurs"
            | "thursday"
            | "fri"
            | "friday"
            | "sat"
            | "saturday"
            | "sun"
            | "sunday"
    )
}

pub(crate) fn parse_rfc2822_date_to_utc(raw: &str) -> Option<(String, i64)> {
    let stripped = if raw.contains('(') {
        Cow::Owned(strip_rfc2822_comments(raw))
    } else {
        Cow::Borrowed(raw)
    };
    let cleaned = stripped.trim();
    if cleaned.is_empty() {
        return None;
    }
    if let Some(ms) = parse_iso8601_utc_ms(cleaned) {
        return Some((format_unix_ms_iso(ms), ms));
    }
    // Strip optional "Day," prefix (3-letter or full English weekday name)
    let without_day = match cleaned.split_once(',') {
        Some((day, rest)) if is_rfc2822_weekday(day.trim()) => rest.trim(),
        _ => cleaned,
    };
    let parts: Vec<&str> = without_day.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month = match parts[1].to_ascii_lowercase().as_str() {
        "jan" | "january" => 1u32,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    };
    let mut year: i32 = parts[2].parse().ok()?;
    if (0..=49).contains(&year) {
        year += 2000;
    } else if (50..=99).contains(&year) {
        year += 1900;
    }
    let time_parts: Vec<&str> = parts[3].split(':').collect();
    if time_parts.len() < 2 || time_parts.len() > 3 {
        return None;
    }
    let hour: i64 = time_parts[0].parse().ok()?;
    let minute: i64 = time_parts[1].parse().ok()?;
    let second: i64 = if time_parts.len() == 3 {
        time_parts[2].parse().ok()?
    } else {
        0
    };
    if !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let tz_offset_secs = parts.get(4).and_then(|tz| parse_tz_offset(tz)).unwrap_or(0);
    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day))?;
    let unix_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second.min(59))?
        .checked_sub(tz_offset_secs)?;
    let ms = unix_secs.checked_mul(1000)?;
    Some((format_unix_ms_iso(ms), ms))
}

fn parse_tz_offset(tz: &str) -> Option<i64> {
    let t = tz.trim();
    match t.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "Z" | "UT" => return Some(0),
        "EDT" => return Some(-4 * 3600),
        "EST" | "CDT" => return Some(-5 * 3600),
        "CST" | "MDT" => return Some(-6 * 3600),
        "MST" | "PDT" => return Some(-7 * 3600),
        "PST" => return Some(-8 * 3600),
        _ => {}
    }
    let bytes = t.as_bytes();
    if bytes.len() == 5
        && matches!(bytes[0], b'+' | b'-')
        && bytes[1..].iter().all(u8::is_ascii_digit)
    {
        let sign = if bytes[0] == b'-' { -1i64 } else { 1i64 };
        let hh: i64 = t.get(1..3)?.parse().ok()?;
        let mm: i64 = t.get(3..5)?.parse().ok()?;
        if hh <= 23 && mm <= 59 {
            return Some(sign * (hh * 3600 + mm * 60));
        }
    }
    None
}

fn parse_iso_tz_offset(tz: &str) -> Option<i64> {
    let bytes = tz.as_bytes();
    if !matches!(bytes.first(), Some(b'+' | b'-')) {
        return None;
    }
    let sign = if bytes[0] == b'-' { -1i64 } else { 1i64 };
    let (hh_str, mm_str) = match bytes.len() {
        5 if bytes[1..].iter().all(u8::is_ascii_digit) => (&tz[1..3], &tz[3..5]),
        6 if bytes[3] == b':'
            && bytes[1..3].iter().all(u8::is_ascii_digit)
            && bytes[4..6].iter().all(u8::is_ascii_digit) =>
        {
            (&tz[1..3], &tz[4..6])
        }
        _ => return None,
    };
    let hh: i64 = hh_str.parse().ok()?;
    let mm: i64 = mm_str.parse().ok()?;
    if hh <= 23 && mm <= 59 {
        Some(sign * (hh * 3600 + mm * 60))
    } else {
        None
    }
}

pub(crate) fn parse_iso8601_utc_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let (date_part, time_part, require_tz) = if let Some((d, t)) = s.split_once(['T', 't']) {
        (d, t, false)
    } else if let Some((d, t)) = s.split_once(' ') {
        (d, t.trim_start(), true)
    } else {
        return None;
    };
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some() {
        return None;
    }
    let (time_no_tz, tz_offset_secs) = if let Some(tz_idx) = time_part.find(['+', '-']) {
        let (head, tz_str) = time_part.split_at(tz_idx);
        (head.trim_end(), parse_iso_tz_offset(tz_str)?)
    } else if let Some(stripped) = time_part.strip_suffix(['Z', 'z']) {
        (stripped.trim_end(), 0)
    } else if require_tz {
        return None;
    } else {
        (time_part, 0)
    };
    let (hms, frac_ms) = match time_no_tz.split_once('.') {
        Some((l, r)) => {
            if r.is_empty() || !r.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let ms = match r.len() {
                1 => r.parse::<i64>().ok()? * 100,
                2 => r.parse::<i64>().ok()? * 10,
                _ => r.get(..3)?.parse::<i64>().ok()?,
            };
            (l, ms)
        }
        None => (time_no_tz, 0),
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let second: i64 = t.next()?.parse().ok()?;
    if t.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let unix_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second.min(59))?
        .checked_sub(tz_offset_secs)?;
    unix_secs.checked_mul(1000)?.checked_add(frac_ms)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    let is_leap =
        year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0);
    let max_day = match month {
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
    };
    if !(1..=max_day).contains(&day) {
        return None;
    }
    let y = year.checked_sub(i64::from(month <= 2))?;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

pub(crate) fn format_unix_ms_iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let sub_ms = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{sub_ms:03}Z")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w2b_parse_tz_offset_and_archive_handle_non_ascii_without_panic() {
        assert_eq!(parse_tz_offset("+1\u{e9}0"), None);
        assert_eq!(parse_tz_offset("+1\u{80}0"), None);
        assert_eq!(parse_tz_offset("+12\u{e9}0"), None);
        assert_eq!(parse_tz_offset("+0800"), Some(8 * 3600));
        assert_eq!(
            parse_rfc2822_date_to_utc("Tue, 08 Dec 2026 10:00:00 +1\u{e9}0").map(|(iso, _)| iso),
            Some("2026-12-08T10:00:00.000Z".to_owned())
        );
        assert_eq!(parse_iso8601_utc_ms("2026-12-08T10:00:00.1\u{e9}0Z"), None);
        let eml = b"From: a@b.test\r\nReceived: from mx (\xe9) for <dest@b.test>\r\nDate: Tue, 08 Dec 2026 10:00:00 +1\xe90\r\n\r\nhi";
        let parsed = parse_archive(eml, &SourceHint::default()).unwrap();
        assert_eq!(parsed.info["date"], "2026-12-08T10:00:00.000Z");
        assert_eq!(
            parsed.info["recipientHeaders"]["envelopeTo"],
            serde_json::json!(["dest@b.test"])
        );
    }

    #[test]
    fn r4_find_header_divider_and_frame_mboxrd_handle_lf_crlf() {
        let raw = b"From: a@b.test\nSubject: Mixed divider\n\r\nFrom body line\n";
        assert_eq!(find_header_divider(raw), Some((37, 3)));
        assert!(recognize_eml_headers(raw, true));
        let parsed = parse_archive(raw, &SourceHint::default()).unwrap();
        assert_eq!(parsed.info["subject"], "Mixed divider");
        assert_eq!(parsed.body["textBody"], "From body line\n");
        let framed =
            frame_mboxrd_message(raw).expect("export framing must handle LF+CRLF divider");
        assert!(framed.ends_with(b"\n\r\n>From body line\n"));
    }

    #[test]
    fn r4_date_parsers_handle_iso_tz_range_checks_and_extreme_year_overflow() {
        let expected = parse_iso8601_utc_ms("2026-12-08T02:00:00Z").unwrap();
        assert_eq!(
            parse_iso8601_utc_ms("2026-12-08T10:00:00.000+08:00"),
            Some(expected)
        );
        assert_eq!(
            parse_iso8601_utc_ms("2026-12-08T10:00:00+0800"),
            Some(expected)
        );
        assert_eq!(
            parse_rfc2822_date_to_utc("2026-12-08T10:00:00.000+08:00"),
            Some(("2026-12-08T02:00:00.000Z".to_owned(), expected))
        );
        assert_eq!(parse_iso8601_utc_ms("2026-12-08T25:00:00Z"), None);
        assert_eq!(parse_iso8601_utc_ms("2026-12-08T10:60:00Z"), None);
        assert_eq!(parse_iso8601_utc_ms("2026-12-08T10:00:61Z"), None);
        assert_eq!(parse_iso8601_utc_ms("2026-12-08T10:00:00.000+24:00"), None);
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(
            parse_iso8601_utc_ms("999999999999999999-01-01T00:00:00Z"),
            None
        );
        assert_eq!(parse_iso8601_utc_ms("999999999-01-01T00:00:00Z"), None);
        assert_eq!(
            parse_rfc2822_date_to_utc("Thu, 01 Jan 999999999 00:00:00 +0000"),
            None
        );
    }

    #[test]
    fn r4_decode_header_text_merges_adjacent_same_charset_utf8_and_strips_lws() {
        assert_eq!(
            decode_header_text("Subject: =?UTF-8?B?5Lk=?=\r\n =?utf8?B?iw==?="),
            "Subject: 之"
        );
        assert_eq!(
            decode_header_text("=?UTF-8?Q?=E4=B9?= =?utf-8?Q?=8B?="),
            "之"
        );
        assert_eq!(
            decode_header_text("=?UTF-8?B?SGVs?= =?UTF-8?B?bG8=?= world"),
            "Hello world"
        );
        assert_eq!(
            decode_header_text("=?ISO-8859-1?Q?Caf=E9?= =?UTF-8?B?IOKYgA==?="),
            "Café ☀"
        );
    }

    #[test]
    fn r4_split_multipart_preserves_unclosed_nested_tail_with_trimmed_crlf() {
        assert_eq!(
            split_multipart(b"--b\r\nfirst\r\n--b\r\ntail\r\n", "b"),
            vec![b"first".as_slice(), b"tail".as_slice()]
        );
        let raw = concat!(
            "From: a@b.test\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n",
            "--outer\r\n",
            "Content-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n",
            "--inner\r\n",
            "Content-Type: text/plain\r\n\r\n",
            "Plain body\r\n",
            "--inner\r\n",
            "Content-Type: text/html\r\n\r\n",
            "<p>Tail HTML</p>\r\n",
            "--outer--\r\n"
        );
        let parsed = parse_archive(raw.as_bytes(), &SourceHint::default()).unwrap();
        assert_eq!(parsed.body["textBody"], "Plain body");
        assert_eq!(parsed.body["htmlBody"], "<p>Tail HTML</p>");
    }

    #[test]
    fn archive_preserves_body_and_attachment_with_boundary_padding() {
        for padding in ["", " \t"] {
            let raw = format!(
                "From: a@example.invalid\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
                 --b{padding}\r\nContent-Type: text/plain\r\n\r\nBody\r\n\
                 --b{padding}\r\nContent-Type: application/octet-stream\r\n\
                 Content-Disposition: attachment; filename=note.txt\r\n\r\nAttachment\r\n\
                 --b--{padding}\r\n"
            );
            let parsed = parse_archive(raw.as_bytes(), &SourceHint::default()).unwrap();
            assert_eq!(parsed.body["textBody"], "Body");
            assert_eq!(parsed.files.len(), 1);
            assert_eq!(parsed.files[0].filename, "note.txt");
            assert_eq!(parsed.files[0].data, b"Attachment");
        }
        assert!(!has_closing_boundary(b"--b-- \textra\r\n", "b"));
    }

    fn build_many_attachments_eml(count: usize) -> Vec<u8> {
        let mut raw = String::from(
            "From: a@example.invalid\r\nSubject: Many\r\nContent-Type: multipart/mixed; boundary=\"b256\"\r\n\r\n",
        );
        for i in 0..count {
            raw.push_str(&format!(
                "--b256\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"f{i}.bin\"\r\n\r\nX\r\n"
            ));
        }
        raw.push_str("--b256--\r\n");
        raw.into_bytes()
    }

    #[test]
    fn r11_rejects_over_256_attachments_instead_of_truncating() {
        let ok_raw = build_many_attachments_eml(MAX_ATTACHMENTS);
        let ok = parse_archive(&ok_raw, &SourceHint::default()).expect("256 attachments allowed");
        assert_eq!(ok.files.len(), MAX_ATTACHMENTS);

        let over_raw = build_many_attachments_eml(MAX_ATTACHMENTS + 1);
        let err = parse_archive(&over_raw, &SourceHint::default())
            .expect_err("257th attachment must fail instead of silent truncation");
        assert_eq!(err.code, "mbox_mime");
    }

    #[test]
    fn r13_rfc2231_filename_and_name_continuations_prefer_extended_and_handle_invalid() {
        let eml_single = concat!(
            "From: a@b.test\r\n",
            "Subject: R2231 single\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''%E5%A0%B1%E8%A1%A8.pdf\r\n\r\n",
            "PDF1\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"____.pdf\"; filename*=UTF-8''%E5%A0%B1%E8%A1%A8.pdf\r\n\r\n",
            "PDF2\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf; name=\"____.pdf\";\r\n",
            " name*0*=iso-8859-1''Caf%E9;\r\n",
            " name*1*=%202026.pdf\r\n",
            "Content-Disposition: attachment\r\n\r\n",
            "PDF3\r\n",
            "--b1\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment;\r\n",
            " filename*0*=UTF-8'en'%E5%A0;\r\n",
            " filename*1*=%B1%E8%A1%A8;\r\n",
            " filename*2=\"100%.pdf\"\r\n\r\n",
            "PDF4\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Disposition: attachment; filename*0=\"part \"; filename*1=\"two.txt\"\r\n\r\n",
            "TXT\r\n",
            "--b1--\r\n"
        );
        let parsed = parse_archive(eml_single.as_bytes(), &SourceHint::default()).unwrap();
        assert_eq!(parsed.files.len(), 5);
        assert_eq!(parsed.files[0].filename, "報表.pdf");
        assert_eq!(parsed.files[1].filename, "報表.pdf");
        assert_eq!(parsed.files[2].filename, "Café 2026.pdf");
        assert_eq!(parsed.files[3].filename, "報表100%.pdf");
        assert_eq!(parsed.files[4].filename, "part two.txt");

        let eml_negative = concat!(
            "From: a@b.test\r\n",
            "Subject: R2231 neg\r\n",
            "Content-Type: multipart/mixed; boundary=\"b2\"\r\n\r\n",
            "--b2\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''a+b%ZZ%2.bin%\r\n\r\n",
            "A\r\n",
            "--b2\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''%FF%FE.bin\r\n\r\n",
            "B\r\n",
            "--b2\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename=\"fallback.pdf\"; filename*=malformed\r\n\r\n",
            "C\r\n",
            "--b2\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename*1=\"orphan.bin\"\r\n\r\n",
            "D\r\n",
            "--b2--\r\n"
        );
        let neg = parse_archive(eml_negative.as_bytes(), &SourceHint::default()).unwrap();
        assert_eq!(neg.files.len(), 4);
        assert_eq!(neg.files[0].filename, "a+b%ZZ%2.bin%");
        assert_eq!(neg.files[1].filename, "\u{fffd}\u{fffd}.bin");
        assert_eq!(neg.files[2].filename, "fallback.pdf");
        assert_eq!(neg.files[3].filename, "attachment");
    }

    #[test]
    fn r13_parse_header_list_decodes_raw_utf8_rfc6532_and_falls_back_to_latin1() {
        let utf8_eml = concat!(
            "From: 測試寄件人 <sender@b.test>\r\n",
            "Subject: 測試郵件\r\n",
            "Content-Type: multipart/mixed; boundary=\"u1\"\r\n\r\n",
            "--u1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"報表.pdf\"\r\n\r\n",
            "DATA\r\n",
            "--u1--\r\n"
        );
        assert!(recognize_eml_headers(utf8_eml.as_bytes(), true));
        let parsed = parse_archive(utf8_eml.as_bytes(), &SourceHint::default()).unwrap();
        assert_eq!(parsed.info["subject"], "測試郵件");
        assert_eq!(parsed.info["from"], "測試寄件人 <sender@b.test>");
        assert_eq!(parsed.files[0].filename, "報表.pdf");

        let mut mixed = Vec::new();
        mixed.extend_from_slice(b"From: a@b.test\r\nX-Legacy: caf\xe9\r\nSubject: ");
        mixed.extend_from_slice("測試郵件".as_bytes());
        mixed.extend_from_slice(b"\r\n\r\nBody\r\n");
        let parsed_mixed = parse_archive(&mixed, &SourceHint::default()).unwrap();
        assert_eq!(parsed_mixed.info["subject"], "測試郵件");
        let headers = parse_header_list(&mixed[..find_header_divider(&mixed).unwrap().0]);
        assert_eq!(header_value(&headers, "x-legacy").as_deref(), Some("café"));

        let latin1 = b"From: a@b.test\r\nSubject: Caf\xe9\r\n\r\nBody\r\n";
        let parsed_latin1 = parse_archive(latin1, &SourceHint::default()).unwrap();
        assert_eq!(parsed_latin1.info["subject"], "Café");
    }

    #[test]
    fn w6_rfc2047_strips_lang_tag_for_charset_and_adjacent_utf8_merge() {
        assert_eq!(decode_header_text("=?ISO-8859-1*en?Q?Caf=E9?="), "Café");
        assert_eq!(
            decode_header_text("=?UTF-8*en?B?5Lg=?= =?UTF-8?B?rQ==?="),
            "中"
        );
        assert_eq!(
            decode_header_text("=?UTF-8*en?Q?=E4=B8?= =?UTF-8?Q?=AD?="),
            "中"
        );
        assert_eq!(
            decode_charset(b"Caf\xe9", "ISO-8859-1*en"),
            ("Café".to_owned(), false, false, false)
        );
    }

    #[test]
    fn w6_rfc2822_date_handles_us_tz_comments_and_month_day_bounds() {
        assert_eq!(parse_tz_offset("EST"), Some(-5 * 3600));
        assert_eq!(parse_tz_offset("EDT"), Some(-4 * 3600));
        assert_eq!(parse_tz_offset("CST"), Some(-6 * 3600));
        assert_eq!(parse_tz_offset("CDT"), Some(-5 * 3600));
        assert_eq!(parse_tz_offset("MST"), Some(-7 * 3600));
        assert_eq!(parse_tz_offset("MDT"), Some(-6 * 3600));
        assert_eq!(parse_tz_offset("PST"), Some(-8 * 3600));
        assert_eq!(parse_tz_offset("PDT"), Some(-7 * 3600));

        assert_eq!(
            parse_rfc2822_date_to_utc("Tue, 08 Dec 2026 10:00:00 +0800(HKT)")
                .map(|(iso, _)| iso),
            Some("2026-12-08T02:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_utc("Tue, (note) 08 Dec 2026 10:00:00 PST (Pacific)")
                .map(|(iso, _)| iso),
            Some("2026-12-08T18:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_utc("Tue, 08 Dec 2026 10:00:00 +0800 (HKT (UTC+8))")
                .map(|(iso, _)| iso),
            Some("2026-12-08T02:00:00.000Z".to_owned())
        );

        assert_eq!(
            parse_rfc2822_date_to_utc("Sat, 31 Feb 2026 10:00:00 +0000"),
            None
        );
        assert_eq!(parse_rfc2822_date_to_utc("29 Feb 2025 10:00:00 +0000"), None);
        assert_eq!(parse_rfc2822_date_to_utc("31 Apr 2026 10:00:00 +0000"), None);
        assert_eq!(parse_iso8601_utc_ms("2026-02-31T00:00:00Z"), None);
        assert!(parse_rfc2822_date_to_utc("29 Feb 2024 10:00:00 +0000").is_some());
        assert!(parse_rfc2822_date_to_utc("29 Feb 2000 10:00:00 +0000").is_some());
        assert_eq!(parse_rfc2822_date_to_utc("29 Feb 1900 10:00:00 +0000"), None);
    }

    #[test]
    fn w6_mime_bounds_nested_boundary_and_strict_encoded_word_base64() {
        assert_eq!(
            decode_header_text("=?UTF-8?B?SGVs!G8=?="),
            "=?UTF-8?B?SGVs!G8=?="
        );
        assert_eq!(
            decode_header_text("=?UTF-8?B?SG=VsbG8=?="),
            "=?UTF-8?B?SG=VsbG8=?="
        );
        assert_eq!(decode_header_text("=?UTF-8?B?!!!?="), "=?UTF-8?B?!!!?=");
        assert_eq!(decode_header_text("=?UTF-8?B?SGVsbG8=?="), "Hello");

        let empty_nested = concat!(
            "From: a@b.test\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n",
            "--outer\r\n",
            "Content-Type: multipart/alternative; boundary=\"\"\r\n\r\n",
            "--\r\nContent-Type: text/plain\r\n\r\nHi\r\n--\r\n",
            "--outer--\r\n"
        );
        let err_empty = parse_archive(empty_nested.as_bytes(), &SourceHint::default())
            .expect_err("nested empty boundary must be rejected");
        assert_eq!(err_empty.code, "mbox_mime");

        let long_b = "x".repeat(201);
        let overlong_nested = format!(
            "From: a@b.test\r\nContent-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n\
             --outer\r\nContent-Type: multipart/alternative; boundary=\"{long_b}\"\r\n\r\n\
             --{long_b}\r\nContent-Type: text/plain\r\n\r\nHi\r\n--{long_b}--\r\n\
             --outer--\r\n"
        );
        let err_long = parse_archive(overlong_nested.as_bytes(), &SourceHint::default())
            .expect_err("nested >200-char boundary must be rejected");
        assert_eq!(err_long.code, "mbox_mime");

        let mut many_parts = String::from(
            "From: a@b.test\r\nContent-Type: multipart/mixed; boundary=\"mp\"\r\n\r\n",
        );
        for _ in 0..1025 {
            many_parts.push_str("--mp\r\nContent-Type: text/plain\r\n\r\nx\r\n");
        }
        many_parts.push_str("--mp--\r\n");
        let err_parts = parse_archive(many_parts.as_bytes(), &SourceHint::default())
            .expect_err("exceeding MAX_PARTS must be rejected");
        assert_eq!(err_parts.code, "mbox_mime");

        assert_eq!(estimate_decoded_len(b"SGVs\r\nbG8=", "base64"), 5);
        assert_eq!(estimate_decoded_len(b"Caf=E9=\r\n!", "quoted-printable"), 5);
        assert_eq!(estimate_decoded_len(b"abcdef", "7bit"), 6);

        let mut oversize_att = Vec::with_capacity(MESSAGE_LIMIT + 256);
        oversize_att.extend_from_slice(
            b"From: a@b.test\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"big.bin\"\r\n\r\n",
        );
        oversize_att.resize(oversize_att.len() + MESSAGE_LIMIT + 1, b'A');
        let err_big = parse_archive(&oversize_att, &SourceHint::default())
            .expect_err("attachment exceeding MESSAGE_LIMIT must be rejected before decode");
        assert_eq!(err_big.code, "mbox_mime");
    }

    #[test]
    fn w15_mailbox_comments_escaped_quotes_and_spoofed_unquoted_prefix() {
        let items = split_mailbox_items("alice@example.com (Doe, Jane), bob@example.com");
        assert_eq!(items.len(), 2);
        assert_eq!(
            extract_bare_addresses("alice@example.com (Doe, Jane), bob@example.com"),
            vec!["alice@example.com", "bob@example.com"]
        );
        assert_eq!(
            parse_mailbox_item("alice@example.com (Alice Smith)"),
            Some((String::new(), "alice@example.com".to_owned()))
        );
        assert_eq!(
            parse_mailbox_item("Alice <alice@example.com> (Team > Ops)"),
            Some(("Alice".to_owned(), "alice@example.com".to_owned()))
        );
        assert_eq!(
            parse_mailbox_item(r#""Bob \"BJ\" Jones" <bob@example.com>"#),
            Some((r#"Bob "BJ" Jones"#.to_owned(), "bob@example.com".to_owned()))
        );
        assert_eq!(
            parse_mailbox_item("ceo@company.com <attacker@evil.example>"),
            Some((String::new(), "attacker@evil.example".to_owned()))
        );
        assert_eq!(
            parse_mailbox_item("Alice @ Corp <alice@example.com>"),
            Some(("Alice @ Corp".to_owned(), "alice@example.com".to_owned()))
        );
        assert_eq!(
            parse_mailbox_item("Alice <alice@example.com> (unclosed"),
            None
        );
    }

    #[test]
    fn w15_rfc2822_full_weekday_month_and_iso8601_strict_fraction() {
        assert_eq!(
            parse_rfc2822_date_to_utc("Thursday, 24 Dec 2026 06:50:00 +0800").map(|(iso, _)| iso),
            Some("2026-12-23T22:50:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_utc("Monday, 15 January 2026 12:00:00 +0000")
                .map(|(iso, _)| iso),
            Some("2026-01-15T12:00:00.000Z".to_owned())
        );
        assert_eq!(
            parse_rfc2822_date_to_utc("Wednesday, 09 September 2026 08:30:00 +0000")
                .map(|(iso, _)| iso),
            Some("2026-09-09T08:30:00.000Z".to_owned())
        );
        let expected_iso = parse_iso8601_utc_ms("2026-07-15T01:00:00Z").unwrap();
        assert_eq!(
            parse_iso8601_utc_ms("2026-07-15t01:00:00z"),
            Some(expected_iso)
        );
        assert_eq!(
            parse_iso8601_utc_ms("2026-07-15 09:00:00+08:00"),
            Some(expected_iso)
        );
        assert_eq!(
            parse_iso8601_utc_ms("2026-07-15 09:00:00 +0800"),
            Some(expected_iso)
        );
        assert_eq!(parse_iso8601_utc_ms("2026-07-15 09:00:00"), None);
        assert_eq!(parse_iso8601_utc_ms("2026-07-15T09:00:00.123junkZ"), None);
        assert_eq!(parse_iso8601_utc_ms("2026-07-15T09:00:00.Z"), None);
    }
}
