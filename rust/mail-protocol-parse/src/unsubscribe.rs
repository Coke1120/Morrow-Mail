//! RFC 8058 One-Click unsubscribe verification and credential-free HTTP POST transport.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::list::{self, Metadata};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const ONE_CLICK_BODY: &str = "List-Unsubscribe=One-Click";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceRecord {
    pub account_id: String,
    pub email_id: String,
    pub account_email: String,
    pub sender: String,
    pub identity: String,
    #[serde(default)]
    pub raw_message: Option<String>,
    #[serde(default)]
    pub raw_path: Option<String>,
    #[serde(default)]
    pub dkim_verify_endpoint: Option<String>,
    #[serde(default)]
    pub now_epoch_secs: Option<u64>,
    #[serde(default)]
    pub metadata: Option<StoredMetadata>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoredMetadata {
    pub version: u8,
    pub urls: Vec<String>,
    pub one_click: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsubscribeError {
    Invalid(&'static str),
    Unavailable(&'static str),
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && !value
            .chars()
            .any(|c| matches!(c, '\0'..='\x1f' | '\x7f'..='\u{9f}' | '/' | '\\'))
        && !value.contains("..")
}

fn safe_text(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.encode_utf16().count() <= max
        && !value.chars().any(|c| {
            matches!(
                c,
                '\0'..='\x1f'
                    | '\x7f'..='\u{9f}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
        })
}

pub fn load_source(
    profile_dir: &Path,
    account_id: &str,
    email_id: &str,
) -> Result<SourceRecord, UnsubscribeError> {
    if !valid_id(account_id) || !valid_id(email_id) {
        return Err(UnsubscribeError::Unavailable(
            "Select a message in its owning mailbox.",
        ));
    }
    let dir = profile_dir.join("unsubscribe-sources");
    let path = dir.join(format!("{email_id}.json"));
    let Ok(bytes) = fs::read(&path) else {
        return Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ));
    };
    let Ok(record) = serde_json::from_slice::<SourceRecord>(&bytes) else {
        return Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ));
    };
    if record.account_id != account_id
        || record.email_id != email_id
        || record.identity.is_empty()
        || record.identity.len() > 16384
        || !safe_text(&record.account_email, 320)
        || !safe_text(&record.sender, 1024)
    {
        return Err(UnsubscribeError::Unavailable(
            "Select a message in its owning mailbox.",
        ));
    }
    Ok(record)
}

fn resolve_raw_bytes(profile_dir: &Path, record: &SourceRecord) -> Option<Vec<u8>> {
    if let Some(raw) = &record.raw_message {
        let bytes = raw.as_bytes();
        return (bytes.len() <= MAX_SOURCE_BYTES).then(|| bytes.to_vec());
    }
    let rel = record.raw_path.as_deref()?;
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        })
    {
        return None;
    }
    let base: PathBuf = profile_dir.canonicalize().ok()?;
    let candidate = profile_dir.join(rel_path).canonicalize().ok()?;
    if !candidate.starts_with(&base) {
        return None;
    }
    let meta = fs::metadata(&candidate).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SOURCE_BYTES {
        return None;
    }
    fs::read(&candidate).ok()
}

pub fn source_stamp(record: &SourceRecord) -> String {
    json!({
        "accountId": record.account_id,
        "emailId": record.email_id,
        "accountEmail": record.account_email,
        "sender": record.sender,
        "identity": record.identity,
        "rawMessage": record.raw_message,
        "rawPath": record.raw_path,
        "metadata": record.metadata,
    })
    .to_string()
}

/// Validates RFC 5322 message framing, DKIM-Signature fields (v=1, sha256 algo, no l=, not expired,
/// covering from:list-unsubscribe:list-unsubscribe-post), and exact SHA-256 `bh=` body hash.
/// Never reads or trusts `Authentication-Results`.
pub fn verify_one_click_bytes(
    raw: &[u8],
    now_secs: u64,
    dkim_verify_endpoint: Option<&str>,
    allow_loopback_url: bool,
) -> Option<(String, String)> {
    if raw.is_empty() || raw.len() > MAX_SOURCE_BYTES {
        return None;
    }
    for line in raw.split(|&b| b == b'\n') {
        if line.len() + 1 > MAX_LINE_BYTES {
            return None;
        }
    }
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    if header_end > MAX_HEADER_BYTES {
        return None;
    }
    let url = if allow_loopback_url {
        list::dkim_candidate_with_loopback(raw, true)?
    } else {
        list::dkim_candidate(raw)?
    };
    let header_bytes = &raw[..header_end];
    let body_bytes = &raw[header_end + 4..];

    let header_str = std::str::from_utf8(header_bytes).ok()?;
    let mut dkim_headers = Vec::new();
    let mut current: Option<String> = None;
    for raw_line in header_str.split("\r\n") {
        if raw_line.starts_with([' ', '\t']) {
            if let Some(buf) = &mut current {
                buf.push(' ');
                buf.push_str(raw_line.trim());
            }
            continue;
        }
        if let Some(prev) = current.take() {
            dkim_headers.push(prev);
        }
        if let Some((name, val)) = raw_line.split_once(':') {
            if name.eq_ignore_ascii_case("dkim-signature") {
                current = Some(val.trim().to_string());
            }
        }
    }
    if let Some(last) = current.take() {
        dkim_headers.push(last);
    }

    for dkim in dkim_headers {
        if let Some(domain) = verify_single_dkim(
            &dkim,
            header_bytes,
            body_bytes,
            now_secs,
            dkim_verify_endpoint,
        ) {
            return Some((url, domain));
        }
    }
    None
}

fn verify_single_dkim(
    dkim_val: &str,
    header_bytes: &[u8],
    body_bytes: &[u8],
    now_secs: u64,
    dkim_verify_endpoint: Option<&str>,
) -> Option<String> {
    let mut version = None;
    let mut algo = None;
    let mut domain = None;
    let mut selector = None;
    let mut canon = "simple/simple";
    let mut signed_headers = None;
    let mut bh = None;
    let mut sig = None;
    let mut exp = None;

    for part in dkim_val.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=')?;
        let key = k.trim();
        let val = v.trim();
        match key {
            "v" => version = Some(val),
            "a" => algo = Some(val),
            "d" => domain = Some(val),
            "s" => selector = Some(val),
            "c" => canon = val,
            "h" => signed_headers = Some(val),
            "bh" => bh = Some(val.replace([' ', '\t', '\r', '\n'], "")),
            "b" => sig = Some(val.replace([' ', '\t', '\r', '\n'], "")),
            "l" => return None, // Never allow canonBodyLengthLimited signatures
            "x" => exp = val.parse::<u64>().ok(),
            _ => {}
        }
    }

    if version != Some("1") {
        return None;
    }
    let algo = algo?;
    if !matches!(algo, "rsa-sha256" | "ed25519-sha256") {
        return None;
    }
    let domain = domain.filter(|d| !d.is_empty())?;
    let selector = selector.filter(|s| !s.is_empty())?;
    if exp.is_some_and(|x| x <= now_secs) {
        return None;
    }
    let covered: Vec<String> = signed_headers?
        .split(':')
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    if !covered.iter().any(|h| h == "from")
        || !covered.iter().any(|h| h == "list-unsubscribe")
        || !covered.iter().any(|h| h == "list-unsubscribe-post")
    {
        return None;
    }

    let body_canon = canon.split('/').nth(1).unwrap_or("simple");
    let canonical_body = canonicalize_body(body_bytes, body_canon)?;
    let computed_bh = sha256_digest(&canonical_body);
    let expected_bh = bh.as_deref().and_then(base64_decode)?;
    if expected_bh.len() != 32 || !constant_time_eq(&computed_bh, &expected_bh) {
        return None;
    }

    let sig_b64 = sig.filter(|s| !s.is_empty())?;
    // Asymmetric verification requires host-configured loopback/TXT DKIM verifier proof.
    let endpoint = dkim_verify_endpoint?;
    if !is_loopback_http(endpoint) {
        return None;
    }
    let header_hash_hex = hex_lower(&sha256_digest(header_bytes));
    let body_hash_hex = hex_lower(&computed_bh);
    verify_signature_loopback(
        endpoint,
        domain,
        selector,
        algo,
        &sig_b64,
        &body_hash_hex,
        &header_hash_hex,
    )
    .then(|| domain.to_string())
}

fn canonicalize_body(body: &[u8], mode: &str) -> Option<Vec<u8>> {
    match mode {
        "simple" => {
            let mut trimmed = body;
            while trimmed.ends_with(b"\r\n") {
                trimmed = &trimmed[..trimmed.len() - 2];
            }
            let mut out = trimmed.to_vec();
            out.extend_from_slice(b"\r\n");
            Some(out)
        }
        "relaxed" => {
            let text = std::str::from_utf8(body).ok()?;
            let mut lines: Vec<String> = Vec::new();
            for raw_line in text.split("\r\n") {
                let mut collapsed = String::with_capacity(raw_line.len());
                let mut prev_ws = false;
                for ch in raw_line.trim_end_matches([' ', '\t']).chars() {
                    if matches!(ch, ' ' | '\t') {
                        if !prev_ws {
                            collapsed.push(' ');
                            prev_ws = true;
                        }
                    } else {
                        collapsed.push(ch);
                        prev_ws = false;
                    }
                }
                lines.push(collapsed);
            }
            while lines.last().is_some_and(|l| l.is_empty()) {
                lines.pop();
            }
            if lines.is_empty() {
                return Some(Vec::new());
            }
            let mut out = lines.join("\r\n").into_bytes();
            out.extend_from_slice(b"\r\n");
            Some(out)
        }
        _ => None,
    }
}

fn verify_signature_loopback(
    endpoint: &str,
    domain: &str,
    selector: &str,
    algo: &str,
    sig_b64: &str,
    bh_hex: &str,
    header_hash_hex: &str,
) -> bool {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()
    else {
        return false;
    };
    let payload = serde_json::to_vec(&json!({
        "domain": domain,
        "selector": selector,
        "algo": algo,
        "signature": sig_b64,
        "bhSha256": bh_hex,
        "headerSha256": header_hash_hex,
    }));
    let Ok(body) = payload else {
        return false;
    };
    rt.block_on(async move {
        let Ok(resp) = client
            .post(endpoint)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
        else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        let Ok(bytes) = resp.bytes().await else {
            return false;
        };
        if bytes.len() > MAX_RESPONSE_BYTES {
            return false;
        }
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("valid").and_then(Value::as_bool))
            == Some(true)
    })
}

pub fn post_one_click(
    url: &str,
    allow_loopback_url: bool,
    check_current: impl Fn() -> bool,
) -> Value {
    let safe = if allow_loopback_url {
        url.starts_with("http://127.0.0.1:") || url.starts_with("https:")
    } else {
        list::safe_uri(url).is_some() && url.starts_with("https:")
    };
    if !safe {
        return json!({
            "status": "error",
            "issued": false,
            "reason": "unsafe-destination",
            "message": "The request was stopped before it was sent. Reopen the message to review again."
        });
    }
    if !check_current() {
        return json!({
            "status": "stale",
            "issued": false,
            "reason": "stale",
            "message": "The mailbox or message changed. Reopen it before trying again."
        });
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return json!({
            "status": "error",
            "issued": false,
            "message": "Could not initialize HTTP runtime."
        });
    };
    let Ok(client) = reqwest::Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .no_proxy()
        .build()
    else {
        return json!({
            "status": "error",
            "issued": false,
            "message": "Could not build HTTP client."
        });
    };

    if !check_current() {
        return json!({
            "status": "stale",
            "issued": false,
            "reason": "stale",
            "message": "The mailbox or message changed. Reopen it before trying again."
        });
    }

    // One single POST, no redirects, no cookies, no credentials, zero retries.
    rt.block_on(async move {
        match client
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "*/*")
            .body(ONE_CLICK_BODY)
            .send()
            .await
        {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let bytes = match resp.bytes().await {
                    Ok(b) if b.len() <= MAX_RESPONSE_BYTES => b,
                    _ => {
                        return json!({
                            "status": "uncertain",
                            "issued": true,
                            "message": "The request may have reached the sender. No retry or fallback was made; removal is not confirmed."
                        });
                    }
                };
                let _ = bytes;
                if (200..300).contains(&code) {
                    json!({
                        "status": "requested",
                        "issued": true,
                        "httpStatus": code,
                        "message": "The sender accepted the unsubscribe request. Removal may take time and is not independently confirmed."
                    })
                } else {
                    let reason = if (300..400).contains(&code) {
                        "redirect-refused"
                    } else {
                        "http-refused"
                    };
                    json!({
                        "status": "rejected",
                        "issued": true,
                        "reason": reason,
                        "httpStatus": code,
                        "message": "The sender did not accept the request. No redirect, retry or fallback was attempted."
                    })
                }
            }
            Err(_) => json!({
                "status": "uncertain",
                "issued": true,
                "message": "The request may have reached the sender. No retry or fallback was made; removal is not confirmed."
            }),
        }
    })
}

pub fn execute_unsubscribe(
    profile_dir: &Path,
    account_id: &str,
    email_id: &str,
    confirmed: bool,
    allow_loopback_url: bool,
    open_external: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<Value, UnsubscribeError> {
    let initial = load_source(profile_dir, account_id, email_id)?;
    let initial_raw = resolve_raw_bytes(profile_dir, &initial);
    let parsed_meta = initial_raw
        .as_deref()
        .map(|raw| list::parse_headers_with_loopback(raw, allow_loopback_url))
        .or_else(|| {
            initial.metadata.as_ref().map(|m| Metadata {
                version: m.version,
                urls: m.urls.clone(),
                one_click: m.one_click,
            })
        });
    let Some(meta) = parsed_meta else {
        return Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ));
    };
    if meta.urls.is_empty() {
        return Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ));
    }
    if !confirmed {
        return Ok(json!({ "status": "cancelled" }));
    }

    let stamp = source_stamp(&initial);
    let check_current = || {
        load_source(profile_dir, account_id, email_id)
            .ok()
            .is_some_and(|latest| source_stamp(&latest) == stamp)
    };

    let now_secs = initial.now_epoch_secs.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });

    let mut fallback_reason: Option<&'static str> = None;
    let has_https_one_click = meta.one_click
        && meta.urls.iter().any(|u| {
            u.starts_with("https:") || (allow_loopback_url && u.starts_with("http://127.0.0.1:"))
        });
    if has_https_one_click {
        let verified = initial_raw.as_deref().and_then(|raw| {
            verify_one_click_bytes(
                raw,
                now_secs,
                initial.dkim_verify_endpoint.as_deref(),
                allow_loopback_url,
            )
        });
        if !check_current() {
            return Ok(json!({ "status": "stale", "issued": false }));
        }
        if let Some((verified_url, _domain)) = verified {
            return Ok(post_one_click(
                &verified_url,
                allow_loopback_url,
                check_current,
            ));
        }
        fallback_reason = Some(
            "One-click authenticity could not be verified from the complete original message. No POST was sent. Review this separate manual option instead.",
        );
    }

    // Fallback selection: prefer mailto over web URI when one-click didn't run.
    let mailto_choice = meta.urls.iter().find(|u| u.starts_with("mailto:"));
    if let Some(mailto_url) = mailto_choice {
        let (to, subject, text) = parse_mailto_fields(mailto_url);
        return Ok(json!({
            "status": "draft",
            "draft": {
                "accountId": initial.account_id,
                "sourceMessageId": initial.email_id,
                "to": to,
                "subject": subject,
                "text": text,
            },
            "fallbackReason": fallback_reason,
            "message": "Review the unsubscribe draft, then choose Send if you want to send it."
        }));
    }

    let web_url = meta
        .urls
        .iter()
        .find(|u| u.starts_with("https:") || u.starts_with("http:"))
        .ok_or(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ))?;
    if open_external(web_url).is_err() {
        return Ok(json!({
            "status": "uncertain",
            "url": web_url,
            "secure": web_url.starts_with("https:"),
            "fallbackReason": fallback_reason,
            "message": "The browser may have opened. Check it before trying again; unsubscribe completion is not confirmed."
        }));
    }
    Ok(json!({
        "status": "opened",
        "url": web_url,
        "secure": web_url.starts_with("https:"),
        "fallbackReason": fallback_reason,
        "message": "Opened the unsubscribe website. It may require more steps or may not support manual unsubscribe. Completion is not confirmed."
    }))
}

fn parse_mailto_fields(mailto: &str) -> (String, String, String) {
    let rest = mailto.strip_prefix("mailto:").unwrap_or(mailto);
    let (to_raw, query) = rest.split_once('?').unwrap_or((rest, ""));
    let to = percent_encoding::percent_decode_str(to_raw)
        .decode_utf8_lossy()
        .into_owned();
    let mut subject = String::from("Unsubscribe");
    let mut body = String::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            let val = percent_encoding::percent_decode_str(v)
                .decode_utf8_lossy()
                .into_owned();
            if k.eq_ignore_ascii_case("subject") {
                subject = val;
            } else if k.eq_ignore_ascii_case("body") {
                body = val;
            }
        }
    }
    (to, subject, body)
}

fn is_loopback_http(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:") || url.starts_with("http://[::1]:")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = input.bytes().filter(|&b| b != b'=').collect();
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    for chunk in bytes.chunks(4) {
        match chunk.len() {
            1 => return None,
            2 => {
                let a = val(chunk[0])?;
                let b = val(chunk[1])?;
                out.push((a << 2) | (b >> 4));
            }
            3 => {
                let a = val(chunk[0])?;
                let b = val(chunk[1])?;
                let c = val(chunk[2])?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            }
            4 => {
                let a = val(chunk[0])?;
                let b = val(chunk[1])?;
                let c = val(chunk[2])?;
                let d = val(chunk[3])?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
            _ => unreachable!(),
        }
    }
    Some(out)
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation (avoids adding external crypto deps).
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut digest = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}
