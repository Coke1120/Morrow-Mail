//! Sender-controlled list metadata and the structural DKIM header gate.
use crate::{dot_atom, header_name, js_whitespace, valid_domain, HEADER_LIMIT};
use percent_encoding::percent_decode_str;
use regex::Regex;
use serde::Serialize;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::LazyLock,
};
use url::{Host, Url};

const MAX_URL: usize = 4096;
const MAX_URLS: usize = 8;
const ONE_CLICK: &str = "List-Unsubscribe=One-Click";
static BAD_PERCENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)%(?:25)*(?:0[a-f0-9]|1[a-f0-9]|7f|5c)").unwrap());

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    pub version: u8,
    pub urls: Vec<String>,
    pub one_click: bool,
}

fn safe_text(value: &str, max: usize) -> bool {
    value.encode_utf16().count() <= max
        && !value.chars().any(|c| {
            matches!(
                c, '\0'..='\x1f' | '\x7f'..='\u{9f}' | '\u{200b}'..='\u{200f}' |
                '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            )
        })
}

pub(crate) fn public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(matches!(a, 0 | 10 | 127 | 224..=255)
        || a == 100 && (64..=127).contains(&b)
        || a == 169 && b == 254
        || a == 172 && (16..=31).contains(&b)
        || a == 192 && (b == 0 && matches!(c, 0 | 2) || b == 168 || b == 88 && c == 99)
        || a == 198 && (matches!(b, 18 | 19) || b == 51 && c == 100)
        || a == 203 && b == 0 && c == 113)
}

pub(crate) fn public_ipv6(address: Ipv6Addr) -> bool {
    // Allow only global unicast; exclude mapped, special-use, documentation, and 6to4.
    let [a, b, ..] = address.segments();
    (0x2000..=0x3fff).contains(&a)
        && !(a == 0x2001 && (b <= 0x1ff || b == 0xdb8))
        && a != 0x2002
        && !(a == 0x3fff && b <= 0x0fff)
}

pub(crate) fn public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => public_ipv4(v4),
        IpAddr::V6(v6) => public_ipv6(v6),
    }
}

fn public_host(host: Host<&str>) -> bool {
    match host {
        Host::Ipv4(address) => public_ipv4(address),
        Host::Ipv6(address) => public_ipv6(address),
        Host::Domain(host) => {
            if let Ok(ip) = host.parse::<Ipv4Addr>() {
                return public_ipv4(ip);
            }
            let Some((_, tld)) = host.rsplit_once('.') else {
                return false;
            };
            valid_domain(host)
                && tld.len() >= 2
                && tld.starts_with(|c: char| c.is_ascii_alphabetic())
                && !matches!(
                    tld,
                    "localhost"
                        | "local"
                        | "localdomain"
                        | "internal"
                        | "intranet"
                        | "lan"
                        | "home"
                        | "corp"
                        | "test"
                        | "invalid"
                        | "example"
                        | "onion"
                        | "alt"
                        | "arpa"
                )
        }
    }
}

fn component(value: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            encoded.push(char::from(b));
        } else {
            write!(encoded, "%{b:02X}").expect("writing to a String cannot fail");
        }
    }
    encoded
}

fn mailto(value: &str) -> Option<String> {
    let (to, query) = value.split_once('?').unwrap_or((value, ""));
    let to = percent_decode_str(to).decode_utf8().ok()?;
    let (local, host) = to.split_once('@')?;
    let host = host.to_ascii_lowercase();
    if to.len() > 254 || local.len() > 64 || !dot_atom(local) || !public_host(Host::Domain(&host)) {
        return None;
    }
    let mut subject = None;
    let mut body = None;
    if !query.is_empty() {
        for field in query.split('&') {
            let (key, content) = field.split_once('=')?;
            let key = percent_decode_str(key)
                .decode_utf8()
                .ok()?
                .to_ascii_lowercase();
            let content = percent_decode_str(content).decode_utf8().ok()?;
            let (slot, max) = match key.as_str() {
                "subject" => (&mut subject, 512),
                "body" => (&mut body, 2048),
                _ => return None,
            };
            if slot.is_some() || !safe_text(&content, max) {
                return None;
            }
            *slot = Some(content);
        }
    }
    let mut url = format!("mailto:{}@{host}", component(local));
    let mut delimiter = '?';
    for (key, value) in [("subject", subject), ("body", body)] {
        if let Some(value) = value {
            url.push_str(&format!("{delimiter}{key}={}", component(&value)));
            delimiter = '&';
        }
    }
    (url.len() <= MAX_URL).then_some(url)
}

fn is_loopback_http_url(url: &Url) -> bool {
    url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "::1"))
        && url.port().is_some()
}

pub(crate) fn is_loopback_http(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .is_some_and(|url| is_loopback_http_url(&url))
}

fn safe_uri_inner(raw: &str, allow_loopback: bool) -> Option<String> {
    if !safe_text(raw, MAX_URL)
        || raw
            .chars()
            .any(|c| js_whitespace(c) || matches!(c, '\\' | '<' | '>' | '#'))
        || raw.as_bytes().iter().enumerate().any(|(i, &c)| {
            c == b'%'
                && !raw
                    .as_bytes()
                    .get(i + 1..i + 3)
                    .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        })
        || BAD_PERCENT.is_match(raw)
    {
        return None;
    }
    let (scheme, value) = raw.split_once(':')?;
    if scheme.eq_ignore_ascii_case("mailto") {
        return mailto(value);
    }
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = value.strip_prefix("//")?.split(['/', '?']).next()?;
    if authority.contains(['@', '%']) {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let loopback_http = allow_loopback && is_loopback_http_url(&url);
    if !url.username().is_empty()
        || url.password().is_some()
        || (!loopback_http && (url.port().is_some() || !public_host(url.host()?)))
        || url.as_str().encode_utf16().count() > MAX_URL
    {
        return None;
    }
    Some(url.into())
}

pub(crate) fn safe_uri(raw: &str) -> Option<String> {
    safe_uri_inner(raw, false)
}

fn list_uris(value: &str) -> Option<Vec<String>> {
    let mut clean = String::new();
    let mut depth = 0;
    let mut angle = false;
    let mut escaped = false;
    for c in value.chars() {
        if depth != 0 {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '(' {
                depth += 1;
                if depth > 5 {
                    return None;
                }
            } else if c == ')' {
                depth -= 1;
            }
            continue;
        }
        if !angle && c == '(' {
            depth = 1;
            continue;
        }
        match c {
            '<' if !angle => angle = true,
            '>' if angle => angle = false,
            '<' | '>' => return None,
            _ => {}
        }
        clean.push(c);
    }
    if depth != 0 || angle {
        return None;
    }
    let mut rest = clean.as_str();
    let mut results = Vec::new();
    while !rest.is_empty() {
        let (uri, suffix) = rest
            .trim_start_matches(js_whitespace)
            .strip_prefix('<')?
            .split_once('>')?;
        if results.len() == MAX_URLS {
            return None;
        }
        results.push(uri.into());
        let tail = suffix.trim_start_matches(js_whitespace);
        if tail.is_empty() {
            break;
        }
        rest = tail.strip_prefix(',')?;
        if rest.is_empty() {
            return None;
        }
    }
    Some(results)
}

type Fields = HashMap<String, Vec<String>>;

fn fields(header: &str, strict: bool) -> Option<Fields> {
    let mut fields = Fields::new();
    let mut current: Option<String> = None;
    for line in header.split('\n') {
        if line.starts_with([' ', '\t']) {
            if let Some(value) = current
                .as_ref()
                .and_then(|key| fields.get_mut(key))
                .and_then(|values| values.last_mut())
            {
                let continued = line.trim_matches(js_whitespace);
                if !continued.is_empty() {
                    if !value.is_empty() {
                        value.push(' ');
                    }
                    value.push_str(continued);
                }
            } else if strict {
                return None;
            }
            continue;
        }
        current = None;
        let Some((name, value)) = line.split_once(':').filter(|(name, _)| !name.is_empty()) else {
            if strict {
                return None;
            }
            continue;
        };
        if strict && !header_name(name) {
            return None;
        }
        let key = name.to_ascii_lowercase();
        if strict || matches!(key.as_str(), "list-unsubscribe" | "list-unsubscribe-post") {
            fields
                .entry(key.clone())
                .or_default()
                .push(value.trim_matches(js_whitespace).into());
            current = Some(key);
        }
    }
    Some(fields)
}

fn one<'a>(fields: &'a Fields, name: &str) -> Option<&'a str> {
    match fields.get(name)?.as_slice() {
        [value] => Some(value),
        _ => None,
    }
}

fn list_metadata(source: &[u8], allow_loopback: bool) -> Option<Metadata> {
    let prefix = String::from_utf8_lossy(&source[..source.len().min(HEADER_LIMIT + 4)]);
    let end = prefix
        .as_bytes()
        .iter()
        .enumerate()
        .find_map(|(i, &byte)| {
            let rest = &prefix.as_bytes()[i..];
            (matches!(byte, b'\n' | b'\r')
                && [b"\r\n\r\n".as_slice(), b"\r\n\n", b"\n\r\n", b"\n\n"]
                    .iter()
                    .any(|sep| rest.starts_with(sep)))
            .then_some(i)
        })?;
    if end > HEADER_LIMIT {
        return None;
    }
    let header = prefix[..end].replace("\r\n", "\n");
    if header.contains('\r') {
        return None;
    }
    let fields = fields(&header, false)?;
    let candidates = list_uris(one(&fields, "list-unsubscribe")?)?;
    let mut urls = Vec::new();
    for uri in candidates
        .iter()
        .filter_map(|v| safe_uri_inner(v, allow_loopback))
    {
        if !urls.contains(&uri) {
            urls.push(uri);
        }
    }
    let scheme = |uri: &str, expected: &str| {
        uri.split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case(expected))
    };
    let one_click = one(&fields, "list-unsubscribe-post") == Some(ONE_CLICK)
        && ((candidates.iter().filter(|v| scheme(v, "https")).count() == 1
            && !candidates.iter().any(|v| scheme(v, "http"))
            && urls.iter().any(|v| v.starts_with("https:")))
            || (allow_loopback
                && candidates.iter().filter(|v| scheme(v, "http")).count() == 1
                && !candidates.iter().any(|v| scheme(v, "https"))
                && urls.iter().any(|u| is_loopback_http(u))));
    Some(Metadata {
        version: 1,
        urls,
        one_click,
    })
}

pub fn parse_headers_with_loopback(source: &[u8], allow_loopback: bool) -> Metadata {
    list_metadata(source, allow_loopback).unwrap_or(Metadata {
        version: 1,
        urls: Vec::new(),
        one_click: false,
    })
}

/// Project safe list metadata into the redacted renderer banner descriptor
/// (`kind` + hostname/recipient `destination`, never exposing full URL path/query).
pub fn project_action(
    urls: &[String],
    one_click: bool,
    allow_loopback: bool,
) -> Option<(String, String)> {
    let valid_urls: Vec<String> = urls
        .iter()
        .filter_map(|raw| safe_uri_inner(raw, allow_loopback))
        .collect();
    if valid_urls.is_empty() {
        return None;
    }
    let is_web_uri =
        |u: &String| -> bool { u.starts_with("https:") || (allow_loopback && is_loopback_http(u)) };
    let web_label = |u: &str| -> Option<String> {
        let parsed = Url::parse(u).ok()?;
        let host = parsed.host_str()?;
        if allow_loopback && parsed.scheme() == "http" {
            if let Some(port) = parsed.port() {
                return Some(format!("{host}:{port}"));
            }
        }
        Some(host.to_owned())
    };
    if one_click {
        if let Some(label) = valid_urls
            .iter()
            .find(|u| is_web_uri(u))
            .and_then(|u| web_label(u))
        {
            return Some(("oneclick".to_owned(), label));
        }
    }
    if let Some(mailto_uri) = valid_urls.iter().find(|u| u.starts_with("mailto:")) {
        let rest = mailto_uri.strip_prefix("mailto:").unwrap_or("");
        let to_raw = rest.split('?').next().unwrap_or("");
        let decoded = percent_decode_str(to_raw).decode_utf8().ok()?;
        if !decoded.is_empty() {
            return Some(("mailto".to_owned(), decoded.into_owned()));
        }
    }
    valid_urls
        .iter()
        .find(|u| is_web_uri(u))
        .and_then(|u| web_label(u))
        .map(|label| ("web".to_owned(), label))
}

/// Extract display metadata from a complete raw header block.
pub fn parse_headers(source: &[u8]) -> Metadata {
    parse_headers_with_loopback(source, false)
}

/// Return the HTTPS candidate eligible for subsequent DKIM verification.
pub fn dkim_candidate(source: &[u8]) -> Option<String> {
    dkim_candidate_with_loopback(source, false)
}

pub(crate) fn dkim_candidate_with_loopback(source: &[u8], allow_loopback: bool) -> Option<String> {
    if source.len() > 64 * 1024 * 1024 {
        return None;
    }
    let prefix = &source[..source.len().min(HEADER_LIMIT + 4)];
    let end = prefix.windows(4).position(|part| part == b"\r\n\r\n")?;
    let header: String = prefix[..end].iter().map(|&b| char::from(b)).collect();
    if header.contains('\0')
        || header.as_bytes().iter().enumerate().any(|(i, &b)| match b {
            b'\r' => header.as_bytes().get(i + 1) != Some(&b'\n'),
            b'\n' => i == 0 || header.as_bytes()[i - 1] != b'\r',
            _ => false,
        })
    {
        return None;
    }
    let fields = fields(&header.replace("\r\n", "\n"), true)?;
    one(&fields, "from")?;
    if one(&fields, "list-unsubscribe-post")? != ONE_CLICK
        || !(1..=8).contains(&fields.get("dkim-signature")?.len())
    {
        return None;
    }
    let candidates = list_uris(one(&fields, "list-unsubscribe")?)?;
    let urls: Vec<_> = candidates
        .iter()
        .map(|uri| safe_uri_inner(uri, allow_loopback))
        .collect::<Option<_>>()?;
    let is_web =
        |url: &String| url.starts_with("https:") || (allow_loopback && is_loopback_http(url));
    match urls.as_slice() {
        [url] if is_web(url) => Some(url.clone()),
        [first, second] if is_web(first) && second.starts_with("mailto:") => Some(first.clone()),
        [first, second] if is_web(second) && first.starts_with("mailto:") => Some(second.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dkim_candidate_with_loopback_accepts_ipv6_and_rejects_non_loopback_http() {
        let ipv6_raw = b"From: list@example.com\r\nList-Unsubscribe: <http://[::1]:8080/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\nDKIM-Signature: v=1; d=example.com; s=sel1; h=from; bh=x; b=y\r\n\r\n";
        assert_eq!(
            dkim_candidate_with_loopback(ipv6_raw, true).as_deref(),
            Some("http://[::1]:8080/unsub")
        );
        assert_eq!(dkim_candidate_with_loopback(ipv6_raw, false), None);

        let public_http = b"From: list@example.com\r\nList-Unsubscribe: <http://example.com/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\nDKIM-Signature: v=1; d=example.com; s=sel1; h=from; bh=x; b=y\r\n\r\n";
        assert_eq!(dkim_candidate_with_loopback(public_http, true), None);
    }
}
